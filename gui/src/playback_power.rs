// SPDX-License-Identifier: GPL-3.0-or-later

//! Prevent automatic idle sleep for the lifetime of active video playback.

use std::cell::{Cell, RefCell};

#[derive(Default)]
pub struct PlaybackPower {
    requested: Cell<bool>,
    inhibitor: RefCell<Option<platform::Inhibitor>>,
    #[cfg(target_os = "linux")]
    wayland: std::cell::OnceCell<Option<crate::window_glass::IdleInhibitor>>,
}

impl PlaybackPower {
    pub fn update(&self, _window: &slint::Window, playing: bool) {
        if self.requested.replace(playing) == playing {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            use futures::FutureExt;
            use slint::winit_030::WinitWindowAccessor;

            if playing
                && self.wayland.get().is_none()
                && let Some(Ok(native)) = _window.winit_window().now_or_never()
            {
                // Keep one registry per window, across pause/resume.
                self.wayland
                    .get_or_init(|| crate::window_glass::IdleInhibitor::new(native));
            }
            if let Some(Some(wayland)) = self.wayland.get() {
                wayland.set_active(playing);
            }
        }
        *self.inhibitor.borrow_mut() = if playing {
            platform::Inhibitor::acquire()
        } else {
            None
        };
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod platform {
    use std::{collections::HashMap, time::Duration};

    use futures::{
        channel::oneshot,
        future::{Either, select},
    };
    use zbus::{
        Connection, Proxy,
        zvariant::{OwnedFd, OwnedObjectPath, Value},
    };

    const REASON: &str = "Playing video in AniRust";
    const CALL_TIMEOUT: Duration = Duration::from_secs(2);
    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    const SCREEN_SAVER: &str = "org.freedesktop.ScreenSaver";
    const PORTAL_SUSPEND: u32 = 4;
    const PORTAL_IDLE: u32 = 8;

    pub struct Inhibitor {
        // Closing the channel drops pending requests or releases their leases.
        _stop: oneshot::Sender<()>,
    }

    impl Inhibitor {
        pub fn acquire() -> Option<Self> {
            let (sender, stop) = oneshot::channel();
            crate::tasks::background(hold(stop));
            Some(Self { _stop: sender })
        }
    }

    async fn hold(stop: oneshot::Receiver<()>) {
        let acquire = async {
            futures::join!(
                tokio::time::timeout(CALL_TIMEOUT, login_idle()),
                tokio::time::timeout(2 * CALL_TIMEOUT, desktop_idle()),
            )
        };
        let Either::Left(((login, desktop), stop)) = select(std::pin::pin!(acquire), stop).await
        else {
            return;
        };
        let login = login.ok().and_then(Result::ok);
        let desktop = desktop.ok().and_then(Result::ok);
        if login.is_none() && desktop.is_none() {
            tracing::debug!("no D-Bus playback sleep inhibitor is available");
            return;
        }

        let _ = stop.await;
        drop(login);
        if let Some(desktop) = desktop {
            let _ = tokio::time::timeout(CALL_TIMEOUT, desktop.release()).await;
        }
    }

    async fn login_idle() -> zbus::Result<OwnedFd> {
        // systemd-logind and elogind share this interface. `idle` leaves
        // explicit suspension, power buttons and lid handling alone.
        let connection = Connection::system().await?;
        Proxy::new(
            &connection,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await?
        .call("Inhibit", &("idle", "AniRust", REASON, "block"))
        .await
    }

    enum DesktopLease {
        Portal(Connection, OwnedObjectPath),
        ScreenSaver(Connection, u32),
    }

    async fn desktop_idle() -> zbus::Result<DesktopLease> {
        // Keep this connection private so a disconnect also clears a request
        // cancelled while the service was still processing it.
        let connection = Connection::session().await?;
        let portal = Proxy::new(
            &connection,
            PORTAL,
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Inhibit",
        )
        .await?;
        let options = HashMap::from([("reason", Value::from(REASON))]);
        // Desktop power managers can have their own suspend timer, separate
        // from the compositor's idle protocol and logind's idle action.
        let request = tokio::time::timeout(
            CALL_TIMEOUT,
            portal.call::<_, _, OwnedObjectPath>(
                "Inhibit",
                &("", PORTAL_SUSPEND | PORTAL_IDLE, options),
            ),
        )
        .await;
        drop(portal);
        if let Ok(Ok(request)) = request {
            return Ok(DesktopLease::Portal(connection, request));
        }

        // A timed-out portal must not retain an inhibition if it later
        // succeeds. The fallback uses its own connection.
        drop(connection);
        let connection = Connection::session().await?;
        let cookie = screensaver(&connection)
            .await?
            .call("Inhibit", &("AniRust", REASON))
            .await?;
        Ok(DesktopLease::ScreenSaver(connection, cookie))
    }

    async fn screensaver(connection: &Connection) -> zbus::Result<Proxy<'_>> {
        Proxy::new(
            connection,
            SCREEN_SAVER,
            "/org/freedesktop/ScreenSaver",
            SCREEN_SAVER,
        )
        .await
    }

    impl DesktopLease {
        async fn release(self) -> zbus::Result<()> {
            match self {
                Self::Portal(connection, path) => {
                    Proxy::new(&connection, PORTAL, path, "org.freedesktop.portal.Request")
                        .await?
                        .call("Close", &())
                        .await
                }
                Self::ScreenSaver(connection, cookie) => {
                    screensaver(&connection)
                        .await?
                        .call("UnInhibit", &(cookie,))
                        .await
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::{marker::PhantomData, rc::Rc};

    use windows::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE,
        SetThreadExecutionState,
    };

    pub struct Inhibitor {
        previous: EXECUTION_STATE,
        _thread: PhantomData<Rc<()>>,
    }

    impl Inhibitor {
        pub fn acquire() -> Option<Self> {
            // SAFETY: this changes only the execution state of the UI thread.
            let previous = unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)
            };
            if previous.0 == 0 {
                tracing::debug!("Windows rejected the playback sleep inhibitor");
                return None;
            }
            Some(Self {
                previous,
                _thread: PhantomData,
            })
        }
    }

    impl Drop for Inhibitor {
        fn drop(&mut self) {
            // SAFETY: this guard cannot leave the thread that acquired it.
            unsafe { SetThreadExecutionState(self.previous | ES_CONTINUOUS) };
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use core_foundation::{
        base::TCFType,
        string::{CFString, CFStringRef},
    };

    const ASSERTION_LEVEL_ON: u32 = 255;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            level: u32,
            name: CFStringRef,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }

    pub struct Inhibitor(u32);

    impl Inhibitor {
        pub fn acquire() -> Option<Self> {
            // Keeping the display on also prevents idle system sleep.
            let kind = CFString::new("PreventUserIdleDisplaySleep");
            let name = CFString::new("Playing video in AniRust");
            let mut assertion_id = 0;
            // SAFETY: the string references and writable out pointer are valid.
            let result = unsafe {
                IOPMAssertionCreateWithName(
                    kind.as_concrete_TypeRef(),
                    ASSERTION_LEVEL_ON,
                    name.as_concrete_TypeRef(),
                    &mut assertion_id,
                )
            };
            if result != 0 {
                tracing::debug!(result, "macOS rejected the playback sleep inhibitor");
                return None;
            }
            Some(Self(assertion_id))
        }
    }

    impl Drop for Inhibitor {
        fn drop(&mut self) {
            // SAFETY: this consumes the assertion id acquired by this guard.
            unsafe { IOPMAssertionRelease(self.0) };
        }
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "windows",
    target_os = "macos"
)))]
mod platform {
    pub struct Inhibitor;
    impl Inhibitor {
        pub fn acquire() -> Option<Self> {
            None
        }
    }
}
