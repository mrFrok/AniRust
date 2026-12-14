// SPDX-License-Identifier: GPL-3.0-or-later

//! Running network work without blocking the interface.
//!
//! Slint owns the main thread and its event loop; every API call and extractor
//! request is async and wants a Tokio reactor. Rather than bend one around the
//! other, a runtime lives on its own thread and results are posted back to the
//! event loop.
//!
//! The rule that makes this safe is narrow: **nothing touches the window off
//! the UI thread**. A task returns a plain value, and [`spawn`] hands it to a
//! closure that Slint runs on the event loop, where the window is legal to
//! touch again.
//!
//! The continuation runs through `slint::spawn_local`, which is what lets it
//! hold the `Rc`s the interface is built from — an ordinary cross-thread post
//! would demand `Send` of everything the screen owns.

use std::future::Future;
use std::sync::OnceLock;

use anyhow::{Context, Result};

/// The runtime every background task runs on.
///
/// One per process, created on first use. Multi-threaded because resolution
/// fans out across several hosts and a single-threaded runtime would serialise
/// waits that have no reason to be serial.
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Starts the runtime, failing loudly if the process cannot have one.
pub fn init() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("anirust-net")
        .build()
        .context("starting the async runtime")?;

    // A second call would mean two runtimes, which is a bug rather than a
    // condition to recover from.
    RUNTIME
        .set(runtime)
        .map_err(|_| anyhow::anyhow!("the async runtime was already started"))
}

fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME
        .get()
        .expect("tasks::init must run before any task is spawned")
}

/// Runs a task that lives for the whole program, with no result to hand back.
pub fn background(work: impl Future<Output = ()> + Send + 'static) {
    runtime().spawn(work);
}

/// Runs `work` in the background and hands its result to `then` on the UI
/// thread.
///
/// `then` is where the window may be touched; `work` must never do so. If the
/// event loop has already gone, the result is dropped — there is nothing left
/// to show it to.
///
/// Must be called from the UI thread, which every caller is: a task is always
/// started by something the viewer did.
pub fn spawn<T, F>(work: F, then: impl FnOnce(T) + 'static)
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let running = runtime().spawn(work);

    let posted = slint::spawn_local(async move {
        match running.await {
            Ok(value) => then(value),
            // A panic in a task is a bug in the task, not a reason to take the
            // window down with it. The screen keeps whatever it was showing.
            Err(error) => tracing::error!(%error, "a background task did not finish"),
        }
    });

    if posted.is_err() {
        tracing::debug!("no event loop; dropping a task result");
    }
}

/// Bind both the worker and its UI callback to the initiating session.
pub fn spawn_session<T, F>(
    client: &anirust_api::Client,
    work: impl FnOnce(anirust_api::Client) -> F,
    then: impl FnOnce(T) + 'static,
) where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let session = client.for_session();
    spawn(work(session.clone()), session_callback(session, then));
}

fn session_callback<T>(session: anirust_api::Client, then: impl FnOnce(T)) -> impl FnOnce(T) {
    move |value| {
        if session.is_current() {
            then(value);
        }
    }
}

/// Fetches an image and decodes it for Slint.
///
/// Decoding happens on the worker thread: a poster is a megabyte of JPEG and
/// doing that on the UI thread would drop frames in the player running behind
/// the screen.
pub async fn fetch_image(
    http: reqwest::Client,
    url: String,
) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _permit = SLOTS.acquire().await?;
    fetch_image_inner(http, &url).await
}

async fn fetch_image_inner(
    http: reqwest::Client,
    url: &str,
) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    const MAX_BYTES: usize = 12 * 1024 * 1024;
    let mut response = http
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        anyhow::ensure!(
            chunk.len() <= MAX_BYTES - bytes.len(),
            "image exceeds download limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    decode_image(bytes)
}

fn decode_image(bytes: Vec<u8>) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().context("decoding image")?.into_rgba8();

    Ok(slint::SharedPixelBuffer::clone_from_slice(
        decoded.as_raw(),
        decoded.width(),
        decoded.height(),
    ))
}

/// Loads one image and puts it on the screen, or leaves the screen alone.
///
/// Every image this client shows is decoration: a release without its poster,
/// or an account without its picture, is still entirely usable. A failure here
/// is a debug line rather than anything the viewer is told about.
pub fn fetch_into(
    window: &crate::MainWindow,
    http: reqwest::Client,
    url: String,
    apply: impl FnOnce(&crate::MainWindow, slint::Image) + 'static,
) {
    use slint::ComponentHandle;

    if url.is_empty() {
        return;
    }

    let weak = window.as_weak();
    spawn(fetch_image(http, url), move |result| {
        let Some(window) = weak.upgrade() else { return };
        match result {
            Ok(buffer) => apply(&window, slint::Image::from_rgba8(buffer)),
            Err(error) => tracing::debug!(%error, "image not loaded"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::session_callback;
    use anirust_api::Client;

    #[test]
    fn image_limits_apply_to_decoded_dimensions_even_for_tiny_downloads() {
        use image::ImageEncoder;
        for (width, height) in [(4096, 1), (4097, 1), (1, 4097)] {
            let mut png = Vec::new();
            image::codecs::png::PngEncoder::new(&mut png)
                .write_image(
                    &vec![0; (width * height * 4) as usize],
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                )
                .unwrap();
            assert!(png.len() < 32 * 1024);
            assert_eq!(
                super::decode_image(png).is_ok(),
                width <= 4096 && height <= 4096
            );
        }
    }

    #[test]
    fn late_password_change_cannot_restore_a_session_or_overwrite_the_store() {
        let client = Client::builder().token("first").build().unwrap();
        let store = std::cell::RefCell::new(None);
        let rotate = |token: &str| {
            client.set_token(Some(token.to_owned()));
            store.replace(Some(token.to_owned()));
        };
        let after_logout = session_callback(client.for_session(), rotate);
        let after_switch = session_callback(client.for_session(), rotate);
        client.set_token(None);
        after_logout("late");
        assert!(client.token().is_none());
        assert!(store.borrow().is_none());

        client.set_token(Some("second".into()));
        after_switch("late");
        assert_eq!(client.token().as_deref(), Some("second"));
        assert!(store.borrow().is_none());

        session_callback(client.for_session(), rotate)("new");
        assert_eq!(client.token().as_deref(), Some("new"));
        assert_eq!(store.borrow().as_deref(), Some("new"));
    }
}
