// SPDX-License-Identifier: GPL-3.0-or-later

//! Fetching and running a private TorrServer.
//!
//! TorrServer is not shipped in the installer. Like the GPU runtimes, it is
//! fetched when the viewer first enables torrents: the pinned release for
//! this platform, checked against its SHA-256, put under the data folder, and
//! started on loopback with a private port and its own database.
//!
//! Keeping it beside the app rather than in the installer has two
//! consequences worth stating. The first download is about 60 MB. And the
//! binary is not signed by us: it is TorrServer's own release, fetched over
//! HTTPS from its GitHub release page.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures::StreamExt;
use sha2::{Digest, Sha256};

const USER_AGENT: &str = concat!("AniRust/", env!("CARGO_PKG_VERSION"));

/// The TorrServer release this copy runs. Pinned: the server's own interface
/// is stable enough, but a release that has not been tried here should not
/// arrive by itself.
pub const VERSION: &str = "MatriX.152";

#[derive(Debug, Clone, Copy)]
struct Asset {
    name: &'static str,
    sha256: &'static str,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ASSET: Option<Asset> = Some(Asset {
    name: "TorrServer-linux-amd64",
    sha256: "0bb8209079ce8a4babe0ff07f3b92cea01bfe93c8741ecdc1b62d6e250e457bb",
});

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const ASSET: Option<Asset> = Some(Asset {
    name: "TorrServer-linux-arm64",
    sha256: "4c4de4e0a3f3ecf7ad1efe233cf0287043e35381f1caa8a225dfa89a46c4b7d9",
});

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const ASSET: Option<Asset> = Some(Asset {
    name: "TorrServer-darwin-amd64",
    sha256: "59ec93b885b99750e8959127bb2df6958b1f0f0832f75acaf686552ffc1601f0",
});

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const ASSET: Option<Asset> = Some(Asset {
    name: "TorrServer-darwin-arm64",
    sha256: "d1c2454355fb75382252b346782da9d0ae0681d2d570c7aa976fc5bf3a3bdf20",
});

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const ASSET: Option<Asset> = Some(Asset {
    name: "TorrServer-windows-amd64.exe",
    sha256: "aaedd084184a25356f2c2b8aaaff411a3106f63919c8ff3203dd4b52a12b3d74",
});

#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "windows", target_arch = "x86_64"),
)))]
const ASSET: Option<Asset> = None;

#[must_use]
pub fn asset() -> Option<&'static str> {
    ASSET.map(|asset| asset.name)
}

#[must_use]
pub fn download_url() -> Option<String> {
    asset().map(|name| {
        format!("https://github.com/YouROK/TorrServer/releases/download/{VERSION}/{name}")
    })
}

#[must_use]
pub fn supported() -> bool {
    ASSET.is_some()
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "torrserver.exe"
    } else {
        "torrserver"
    }
}

#[must_use]
pub fn managed_dir() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("anirust").join("torrserver"))
}

#[must_use]
pub fn binary_path() -> Option<PathBuf> {
    Some(managed_dir()?.join(binary_name()))
}

#[must_use]
pub fn data_dir() -> Option<PathBuf> {
    Some(managed_dir()?.join("data"))
}

/// Where the server should look for its helper programs, in order: its own
/// folder, the app's folder, a macOS package manager's bin, then the system's
/// `PATH`.
///
/// A window opened from the Finder does not inherit the shell's `PATH`, so a
/// Homebrew `ffprobe` is invisible without the explicit folders. On Windows
/// the installer may put a copy beside the app.
pub(crate) fn tool_paths(beside: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(parent) = beside {
        paths.push(parent.to_path_buf());
    }
    if let Ok(executable) = std::env::current_exe()
        && let Some(parent) = executable.parent()
    {
        paths.push(parent.to_path_buf());
    }
    #[cfg(target_os = "macos")]
    paths.extend(
        ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"]
            .into_iter()
            .map(PathBuf::from),
    );
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    paths
}

fn version_marker() -> Option<PathBuf> {
    Some(managed_dir()?.join(".anirust-version"))
}

/// The installed binary, when it is the pinned release and runnable.
#[must_use]
pub fn installed() -> Option<PathBuf> {
    let binary = binary_path()?;
    if !binary.is_file() {
        return None;
    }
    let version = std::fs::read_to_string(version_marker()?).ok()?;
    if version.trim() != VERSION {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&binary).ok()?.permissions().mode();
        if mode & 0o111 == 0 {
            return None;
        }
    }
    Some(binary)
}

/// How far the one-time download has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Fetching { done: u64, total: Option<u64> },
}

/// Downloads the pinned release when it is missing or from another version.
/// The staged file is checked before it replaces the installed one.
pub async fn ensure(
    http: &reqwest::Client,
    mut report: impl FnMut(Progress) + Send + 'static,
) -> Result<PathBuf, String> {
    if let Some(binary) = installed() {
        return Ok(binary);
    }
    let asset = ASSET.ok_or("TorrServer has no build for this platform")?;
    let directory = managed_dir().ok_or("there is no data folder for TorrServer")?;
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|error| format!("could not create the TorrServer folder: {error}"))?;

    // Two windows can enable torrents at the same time; only one downloads.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".lock"))
        .map_err(|error| format!("could not lock the TorrServer folder: {error}"))?;
    lock.try_lock()
        .map_err(|error| format!("another AniRust is setting up TorrServer: {error}"))?;
    if let Some(binary) = installed() {
        return Ok(binary);
    }

    let url = download_url().ok_or("TorrServer has no download for this platform")?;
    let response = http
        .get(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .timeout(Duration::from_secs(1800))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| format!("could not download TorrServer: {error}"))?;
    let total = response.content_length();
    const LIMIT: u64 = 128 * 1024 * 1024;
    if total.is_some_and(|size| size > LIMIT) {
        return Err("TorrServer download exceeds size limit".into());
    }
    let staging = tempfile::tempdir_in(&directory).map_err(|error| error.to_string())?;
    let partial = staging.path().join(binary_name());
    let mut file = tokio::fs::File::create(&partial)
        .await
        .map_err(|error| format!("could not write TorrServer: {error}"))?;
    let mut hasher = Sha256::new();
    let mut done = 0_u64;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("could not read TorrServer: {error}"))?;
        if chunk.len() as u64 > LIMIT - done {
            return Err("TorrServer download exceeds size limit".into());
        }
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .map_err(|error| format!("could not write TorrServer: {error}"))?;
        hasher.update(&chunk);
        done += chunk.len() as u64;
        report(Progress::Fetching { done, total });
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(|error| format!("could not write TorrServer: {error}"))?;
    file.sync_all()
        .await
        .map_err(|error| format!("could not finish TorrServer: {error}"))?;
    drop(file);

    let digest = hasher.finalize();
    let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if actual != asset.sha256 {
        return Err(format!(
            "the downloaded TorrServer does not match its checksum ({actual})"
        ));
    }

    let binary = binary_path().ok_or("there is no place for the TorrServer binary")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("could not make TorrServer executable: {error}"))?;
    }
    let marker = version_marker().ok_or("there is no place for the TorrServer version")?;
    let new_marker = staging.path().join("version");
    tokio::fs::write(&new_marker, VERSION)
        .await
        .map_err(|error| format!("could not record the TorrServer version: {error}"))?;
    // Keep the old binary until replacement succeeds. No cancellation point
    // between publishing the verified file and its version marker.
    std::fs::rename(&partial, &binary)
        .map_err(|error| format!("could not install TorrServer: {error}"))?;
    std::fs::rename(new_marker, marker)
        .map_err(|error| format!("could not record the TorrServer version: {error}"))?;
    tracing::info!(version = VERSION, path = %binary.display(), "TorrServer fetched");
    Ok(binary)
}

/// A TorrServer this process started and will stop.
pub struct ManagedServer {
    child: Child,
    base_url: String,
    port: u16,
}

impl ManagedServer {
    /// Starts the binary on loopback with a free port and its own database.
    /// The returned URL is what `TorrServerConfig` should point at.
    pub async fn start(http: &reqwest::Client, binary: &Path) -> Result<Self, String> {
        let data = data_dir().ok_or("there is no data folder for TorrServer")?;
        tokio::fs::create_dir_all(&data)
            .await
            .map_err(|error| format!("could not create the TorrServer data folder: {error}"))?;
        let port = free_port()?;

        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(data.join("torrserver.log"))
            .map_err(|error| format!("could not open the TorrServer log: {error}"))?;
        let log_error = log
            .try_clone()
            .map_err(|error| format!("could not open the TorrServer log: {error}"))?;

        let mut command = Command::new(binary);
        command
            .arg("--port")
            .arg(port.to_string())
            .arg("--ip")
            .arg("127.0.0.1")
            .arg("--path")
            .arg(&data)
            .current_dir(&data)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_error));

        // The server shells out to ffprobe for the track probe. A copy beside
        // the server, the app, or in a macOS package manager's folder wins
        // over the system one; the system one still works.
        if let Ok(joined) = std::env::join_paths(tool_paths(binary.parent())) {
            command.env("PATH", joined);
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Linux: take the child down with this process if it dies without
            // reaching Drop. macOS has no equivalent, and Windows uses its own
            // console flags below.
            unsafe {
                command.pre_exec(|| {
                    #[cfg(target_os = "linux")]
                    {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // A GUI app should not flash a console window for its helper.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let child = command
            .spawn()
            .map_err(|error| format!("could not start TorrServer: {error}"))?;
        let mut server = Self {
            child,
            base_url: format!("http://127.0.0.1:{port}"),
            port,
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(response) = http
                .get(format!("{}/echo", server.base_url))
                .timeout(Duration::from_secs(1))
                .send()
                .await
                && response.status().is_success()
            {
                return Ok(server);
            }
            if let Ok(Some(status)) = server.child.try_wait() {
                return Err(format!("TorrServer exited with {status}"));
            }
            if tokio::time::Instant::now() >= deadline {
                server.stop();
                return Err("TorrServer did not answer in time".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Stops the server, giving it a moment to close its database.
    pub fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ManagedServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn free_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|error| format!("could not find a port for TorrServer: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("could not read the TorrServer port: {error}"))?
        .port();
    drop(listener);
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_asset_matches_the_pinned_release() {
        if let Some(name) = asset() {
            assert!(name.contains("TorrServer-"));
            let url = download_url().unwrap();
            assert!(url.contains(VERSION));
            assert!(url.ends_with(name));
        }
    }

    #[test]
    fn every_supported_asset_has_a_sha256() {
        if let Some(asset) = ASSET {
            assert_eq!(asset.sha256.len(), 64);
            assert!(asset.sha256.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn the_binary_lives_under_the_data_folder() {
        if let Some(path) = binary_path() {
            assert!(path.ends_with(binary_name()));
            assert!(path.parent().is_some());
        }
    }

    /// Manual check: downloads the pinned release, starts it, asks `/echo`
    /// and stops it. Ignored because it is a 60 MB network download and
    /// leaves a server in the data folder.
    #[tokio::test]
    #[ignore = "downloads TorrServer from GitHub"]
    async fn a_live_download_starts_and_stops() {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap();
        let binary = ensure(&http, |progress| eprintln!("{progress:?}"))
            .await
            .expect("TorrServer downloaded");
        let mut server = ManagedServer::start(&http, &binary)
            .await
            .expect("TorrServer starts");
        assert!(server.base_url().starts_with("http://127.0.0.1:"));
        let echo = http
            .get(format!("{}/echo", server.base_url()))
            .send()
            .await
            .expect("TorrServer answers");
        assert!(echo.status().is_success());
        server.stop();
    }
}
