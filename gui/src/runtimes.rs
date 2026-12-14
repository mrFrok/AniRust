// SPDX-License-Identifier: GPL-3.0-or-later

//! Fetching a vendor's runtime for the vs-mlrt engine: NVIDIA's TensorRT-RTX
//! or Intel's OpenVINO.
//!
//! The program ships its own part of that engine — the ported plugins,
//! vsmlrt and the networks, all under open licences — but not the vendors'
//! runtimes: TensorRT-RTX is NVIDIA's and licensed by NVIDIA, and OpenVINO,
//! though Apache-2.0, is large enough to be fetched only by those who want
//! it. The person watching fetches either from its vendor when they ask. This
//! does the fetching: the vendor's archive for this platform, unpacked into
//! the data folder ([`Backend::runtime_dir`]), the archive's own top folder
//! dropped, and only the parts the runtime needs kept.
//!
//! It is written to a folder beside the final one and moved into place only
//! once whole, so an interrupted download never looks like an install.

use std::io::Read;
use std::path::{Path, PathBuf};

use anirust_player::Backend;
use futures::StreamExt;

fn release_repo(backend: Backend) -> &'static str {
    match backend {
        Backend::TensorRt => "NVIDIA/TensorRT-RTX",
        Backend::OpenVino => "openvinotoolkit/openvino",
        Backend::MigraphX => "ROCm/AMDMIGraphX",
    }
}

pub fn releases_url(backend: Backend) -> String {
    if backend == Backend::TensorRt {
        return "https://developer.nvidia.com/tensorrt-rtx".to_owned();
    }
    format!(
        "https://github.com/{}/releases/latest",
        release_repo(backend)
    )
}

#[derive(Default)]
pub enum VersionCheck {
    #[default]
    Idle,
    Checking,
    Failed,
    Latest {
        version: String,
        installed: Option<String>,
        newer: bool,
        /// The installed runtime is newer than the one the shipped plugin was
        /// built against (or its version cannot be read): it must not be used.
        mismatch: bool,
        /// Whether this copy can install that release without changing its
        /// plugin: TensorRT-RTX only the pinned build, MIGraphX through the
        /// package manager. OpenVINO is pinned to the plugin's soname.
        installable: bool,
    },
}

/// A vendor release is informational. TensorRT-RTX is pinned to the build the
/// shipped vs-mlrt plugin was compiled against — its SDK check warns on any
/// other version and the plugin is not promised to work with one. OpenVINO is
/// pinned to the soname the plugin links.
pub async fn check_version(
    backend: Backend,
    http: &reqwest::Client,
) -> Result<VersionCheck, String> {
    let (version, _) = match backend {
        // The plugin and the runtime must be the same build. Asking NVIDIA
        // for its newest release would offer a runtime this plugin cannot use.
        Backend::TensorRt => backend
            .runtime_download()
            .map(|(version, url)| (version.to_owned(), url.to_owned()))
            .ok_or("this runtime has no build for this platform")?,
        _ => latest_release(backend, http).await?,
    };
    let latest = version_parts(&version)
        .ok_or_else(|| format!("unrecognized release version: {version}"))?;

    let installed = if backend == Backend::MigraphX {
        tokio::task::spawn_blocking(installed_arch_version)
            .await
            .map_err(|error| error.to_string())?
    } else {
        installed_version(backend)
    };
    let newer = installed
        .as_deref()
        .and_then(version_parts)
        .is_some_and(|installed| latest > installed);
    // The plugin is built against one exact TensorRT-RTX build. A runtime
    // newer than that may load, but vs-mlrt only warns "fingers crossed" and
    // can hang, as 1.7.1 under a 1.3 plugin did.
    let mismatch = backend == Backend::TensorRt
        && match installed.as_deref().and_then(version_parts) {
            Some(parts) => parts > latest,
            None => installed.is_some(),
        };
    let installable = can_update(backend);
    Ok(VersionCheck::Latest {
        version: version.to_owned(),
        installed,
        newer,
        mismatch,
        installable,
    })
}

/// The runtime this copy has, from the marker the fetch leaves or the pinned
/// version an older fetch installed. `None` when nothing is installed.
#[must_use]
pub fn installed_version(backend: Backend) -> Option<String> {
    if backend == Backend::MigraphX {
        return None;
    }
    let dir = backend.runtime_dir()?;
    if !backend.is_runtime(&dir) {
        return None;
    }
    std::fs::read_to_string(dir.join(".anirust-version"))
        .ok()
        .map(|version| version.trim().to_owned())
        .filter(|version| !version.is_empty())
        .or_else(|| {
            backend
                .runtime_download()
                .map(|(version, _)| version.to_owned())
        })
}

/// Whether a newer vendor release can be installed by this copy.
#[must_use]
pub fn can_update(backend: Backend) -> bool {
    match backend {
        Backend::TensorRt => {
            backend.managed_runtime_dir().is_some() && backend.runtime_download().is_some()
        }
        Backend::OpenVino => false,
        Backend::MigraphX => can_install_migraphx(),
    }
}

async fn latest_release(
    backend: Backend,
    http: &reqwest::Client,
) -> Result<(String, String), String> {
    let tag = crate::update::latest_tag(http, release_repo(backend)).await?;
    let version = tag
        .trim_start_matches("rocm-")
        .trim_start_matches('v')
        .to_owned();
    Ok((version, releases_url(backend)))
}

fn version_parts(version: &str) -> Option<Vec<u32>> {
    let mut parts = version
        .split('.')
        .map(str::parse)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

const PACMAN: &str = "/usr/bin/pacman";
const SUDO: &str = "/usr/bin/sudo";
const TERMINALS: &[(&str, &[&str])] = &[
    ("xdg-terminal-exec", &["--hold", "--"]),
    ("kitty", &["--hold", "-e"]),
    ("alacritty", &["--hold", "-e"]),
    ("konsole", &["--hold", "-e"]),
    ("foot", &["--hold"]),
    ("gnome-terminal", &["--"]),
    ("xterm", &["-hold", "-e"]),
];

pub const MIGRAPHX_GUIDE: &str =
    "https://rocm.docs.amd.com/projects/AMDMIGraphX/en/latest/install/install-migraphx.html";

fn has_pacman() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("FLATPAK_ID").is_none()
        && Path::new(PACMAN).is_file()
}

fn installed_arch_version() -> Option<String> {
    if !has_pacman() || std::env::var_os("ROCM_PATH").is_some() {
        return None;
    }
    let result = std::process::Command::new(PACMAN)
        .args(["-Q", "migraphx"])
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&result.stdout);
    let version = line.split_whitespace().nth(1)?.rsplit(':').next()?;
    Some(version.split('-').next()?.to_owned())
}

pub fn can_install_migraphx() -> bool {
    has_pacman() && Path::new(SUDO).is_file() && std::env::var_os("ROCM_PATH").is_none()
}

/// Lets the package manager show the transaction size and ask for confirmation
/// in a terminal of its own.
pub fn open_migraphx_installer() -> Option<std::process::Child> {
    if !can_install_migraphx() {
        return None;
    }
    TERMINALS.iter().find_map(|(terminal, options)| {
        std::process::Command::new(terminal)
            .args(*options)
            .args([SUDO, PACMAN, "-S", "--needed", "--confirm", "migraphx"])
            .env_remove("LD_LIBRARY_PATH")
            .spawn()
            .ok()
    })
}

/// How far a fetch has got, for the line on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Fetching { done: u64, total: Option<u64> },
    Unpacking,
}

/// Fetches and unpacks the runtime our plugin was built against, reporting
/// along the way. Answers with the folder it is now in.
pub async fn fetch(
    http: reqwest::Client,
    backend: Backend,
    report: impl FnMut(Progress) + Send + 'static,
) -> Result<PathBuf, String> {
    let (version, url) = backend
        .runtime_download()
        .ok_or("this runtime has no build to fetch for this platform")?;
    fetch_from(http, backend, version, url, false, report).await
}

/// Replaces the runtime with the build the shipped plugin was compiled
/// against. That is what an "update" means here: the plugin owns the ABI, so
/// the runtime cannot move on its own.
pub async fn fetch_latest(
    http: reqwest::Client,
    backend: Backend,
    report: impl FnMut(Progress) + Send + 'static,
) -> Result<PathBuf, String> {
    let (version, url) = backend
        .runtime_download()
        .ok_or("this runtime has no build to fetch for this platform")?;
    fetch_from(http, backend, version, url, true, report).await
}

async fn fetch_from(
    http: reqwest::Client,
    backend: Backend,
    version: &str,
    url: &str,
    replace: bool,
    mut report: impl FnMut(Progress) + Send + 'static,
) -> Result<PathBuf, String> {
    let target = backend
        .managed_runtime_dir()
        .ok_or("the runtime directory is not managed by AniRust")?;
    let parent = target.parent().ok_or("the data folder has no parent")?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| e.to_string())?;

    let name = target.file_name().map_or_else(
        || "runtime".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    // Two windows in different AniRust processes can ask for the same
    // runtime. Keep the staging paths private to whoever holds this lock.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(format!("{name}.lock")))
        .map_err(|error| error.to_string())?;
    lock.try_lock().map_err(|error| error.to_string())?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let backup = parent.join(format!("{name}.previous"));
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    if !target.try_exists().map_err(|e| e.to_string())? && backup.is_dir() {
        std::fs::rename(&backup, &target).map_err(|e| e.to_string())?;
    }
    if !replace && backend.is_runtime(&target) && backend.runtime_supported(&target) {
        return Ok(target);
    }

    let work = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
    let archive = work.path().join(if url.ends_with(".zip") {
        format!("{name}.zip")
    } else if url.ends_with(".tar.zst") {
        format!("{name}.tar.zst")
    } else {
        format!("{name}.tar.gz")
    });

    download_archive(&http, url, &archive, &mut report).await?;

    report(Progress::Unpacking);
    // Dropping the async task does not stop a blocking worker. The worker
    // owns the staging directory until the last archive write completes.
    let work = tokio::task::spawn_blocking(move || {
        unpack(
            &archive,
            &work.path().join("unpacked"),
            backend.kept_parts(),
        )?;
        Ok::<_, String>(work)
    })
    .await
    .map_err(|e| e.to_string())??;
    let staging = work.path().join("unpacked");

    if !backend.is_runtime(&staging) {
        return Err("the archive did not hold the runtime as expected".to_owned());
    }
    tokio::fs::write(staging.join(".anirust-version"), version)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if target.try_exists().map_err(|e| e.to_string())? {
        crate::update::exchange(&staging, &target)?;
    } else {
        std::fs::rename(&staging, &target).map_err(|e| e.to_string())?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if backup.exists() {
            tokio::fs::remove_dir_all(&backup)
                .await
                .map_err(|e| e.to_string())?;
        }
        // Keep the swap synchronous: cancellation must not strand the old runtime.
        if target.try_exists().map_err(|e| e.to_string())? {
            std::fs::rename(&target, &backup).map_err(|e| e.to_string())?;
        }
        if let Err(error) = std::fs::rename(&staging, &target) {
            if backup.exists() {
                std::fs::rename(&backup, &target)
                    .map_err(|rollback| format!("{error}; rollback: {rollback}"))?;
            }
            return Err(error.to_string());
        }
        let _ = tokio::fs::remove_dir_all(&backup).await;
    }
    tracing::info!(?backend, version, dir = %target.display(), "runtime installed");
    // Engines built by an older TensorRT-RTX are not promised to load under
    // a newer one. Clearing the cache makes the first frame rebuild instead.
    if replace && backend == Backend::TensorRt {
        let engines = anirust_player::frames::engines_dir();
        match std::fs::remove_dir_all(&engines) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, dir = %engines.display(), "the engine cache was not cleared")
            }
        }
    }
    Ok(target)
}

async fn download_archive(
    http: &reqwest::Client,
    url: &str,
    archive: &Path,
    report: &mut impl FnMut(Progress),
) -> Result<(), String> {
    use sha2::Digest;
    let expected = archive_digest(url).ok_or("runtime archive has no pinned checksum")?;
    let mut hash = sha2::Sha256::new();
    // NVIDIA's link answers with a redirect to its download host; reqwest
    // follows it. No short timeout on the whole: it is a large file.
    let response = http
        .get(url)
        .timeout(std::time::Duration::from_secs(3600))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.to_string())?;
    let total = response.content_length();
    let mut file = tokio::fs::File::create(archive)
        .await
        .map_err(|e| e.to_string())?;
    let mut done = 0u64;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if done + chunk.len() as u64 > 2 * 1024 * 1024 * 1024 {
            return Err("runtime archive exceeds the download limit".into());
        }
        hash.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .map_err(|e| e.to_string())?;
        done += chunk.len() as u64;
        report(Progress::Fetching { done, total });
    }
    if digest_hex(&hash.finalize()) != expected {
        return Err("runtime archive checksum mismatch".into());
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(|e| e.to_string())
}

fn digest_hex(digest: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in digest {
        write!(hex, "{byte:02x}").expect("writing to a String");
    }
    hex
}

fn archive_digest(url: &str) -> Option<&'static str> {
    let name = url.rsplit('/').next()?;
    include_str!("../../packaging/sources.sha256")
        .lines()
        .find_map(|line| {
            let (digest, file) = line.split_once("  ")?;
            (file == name && digest.len() == 64).then_some(digest)
        })
}

/// Fetches the light upscaling network from its author's release, takes it
/// out of the archive, checks it against its digest and puts it where the
/// player looks for it. Answers with its path.
///
/// Only the playback and offline models are kept. Neither is published until
/// both have been checked, including the hashes of the extracted bytes.
pub async fn fetch_light_upscale(http: reqwest::Client) -> Result<PathBuf, String> {
    use anirust_player::frames::light_upscale;

    let target = light_upscale::path().ok_or("there is no data folder to put it in")?;
    let parent = target.parent().ok_or("the data folder has no parent")?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| e.to_string())?;
    let work = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
    let path = work.path().join("networks.7z");
    download_archive(&http, light_upscale::ARCHIVE, &path, &mut |_| {}).await?;
    let archive = std::fs::File::open(path).map_err(|e| e.to_string())?;

    let work = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut extracted = 0;
        let mut budget = 1024 * 1024 * 1024u64;
        sevenz_rust2::decompress_with_extract_fn(archive, work.path(), |entry, reader, _path| {
            budget = budget
                .checked_sub(entry.size())
                .ok_or_else(|| std::io::Error::other("network archive expands beyond limit"))?;
            let (name, expected) = match entry.name() {
                light_upscale::MEMBER => ("playback", light_upscale::SHA256),
                light_upscale::BALANCED_MEMBER => ("offline", light_upscale::BALANCED_SHA256),
                _ => {
                    // Earlier streams in a solid archive must be drained.
                    let size =
                        std::io::copy(&mut reader.take(entry.size() + 1), &mut std::io::sink())?;
                    if size != entry.size() {
                        return Err(std::io::Error::other("unexpected archive entry size").into());
                    }
                    return Ok(true);
                }
            };
            let file = std::fs::File::create_new(work.path().join(name))?;
            copy_model(reader, file, expected, entry.size().min(128 * 1024 * 1024))?;
            extracted += 1;
            Ok(extracted < 2)
        })
        .map_err(|error| error.to_string())?;
        if extracted != 2 {
            return Err("the networks are not in the archive".to_owned());
        }
        Ok(work)
    })
    .await
    .map_err(|e| e.to_string())??;

    let balanced_target =
        light_upscale::balanced_path().ok_or("there is no data folder to put it in")?;
    for (target, what) in [(&target, "playback"), (&balanced_target, "offline")] {
        let partial = work.path().join(what);
        tokio::fs::rename(&partial, target)
            .await
            .map_err(|e| e.to_string())?;
        tracing::info!(path = %target.display(), "upscaling network installed");
    }
    Ok(target)
}

fn copy_model(
    mut source: impl Read,
    mut out: impl std::io::Write,
    expected: &str,
    mut remaining: u64,
) -> std::io::Result<()> {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    let mut buf = [0; 32 * 1024];
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(n as u64)
            .ok_or_else(|| std::io::Error::other("network exceeds size limit"))?;
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    if digest_hex(&hash.finalize()) != expected {
        return Err(std::io::Error::other("unexpected network checksum"));
    }
    out.flush()
}

/// Unpacks `archive` into `into`, without the archive's own top folder, and
/// only the top folders named in `keep`.
fn unpack(archive: &Path, into: &Path, keep: &[&str]) -> Result<(), String> {
    let kept = |relative: &Path| keep.iter().any(|part| relative.starts_with(part));
    std::fs::create_dir(into).map_err(|e| e.to_string())?;
    let file = std::fs::File::open(archive).map_err(|e| e.to_string())?;

    if archive.extension().is_some_and(|ext| ext == "zip") {
        let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        let mut budget = 4 * 1024 * 1024 * 1024u64;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).map_err(|e| e.to_string())?;
            // `enclosed_name` refuses paths that would climb out of `into`.
            let Some(path) = entry.enclosed_name() else {
                continue;
            };
            let Some(relative) = without_top(&path) else {
                continue;
            };
            if !kept(&relative) {
                continue;
            }
            let out = into.join(relative);
            if entry.is_dir() {
                std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
                continue;
            }
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            if entry.size() > budget {
                return Err("runtime exceeds size limit".into());
            }
            let mut file = std::fs::File::create_new(&out).map_err(|e| e.to_string())?;
            let written = std::io::copy(&mut entry.by_ref().take(budget + 1), &mut file)
                .map_err(|e| e.to_string())?;
            budget = budget
                .checked_sub(written)
                .ok_or("runtime exceeds size limit")?;
        }
    } else {
        let reader: Box<dyn Read> = if archive.extension().is_some_and(|ext| ext == "zst") {
            Box::new(zstd::stream::read::Decoder::new(file).map_err(|e| e.to_string())?)
        } else {
            Box::new(flate2::read::GzDecoder::new(file))
        };
        unpack_tar(reader, into, kept)?;
    }
    Ok(())
}

pub(crate) fn unpack_tar(
    reader: impl Read,
    into: &Path,
    kept: impl Fn(&Path) -> bool,
) -> Result<(), String> {
    let mut tar = tar::Archive::new(reader);
    let mut budget = 4 * 1024 * 1024 * 1024u64;
    let mut links = Vec::new();
    for entry in tar.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?.into_owned();
        let Some(relative) = without_top(&path) else {
            continue;
        };
        // Only what the runtime needs; the samples and the Python wheels
        // in the archives are left behind.
        if !kept(&relative) {
            continue;
        }
        let out = into.join(&relative);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let kind = entry.header().entry_type();
        if kind.is_symlink() {
            let target = entry
                .link_name()
                .map_err(|e| e.to_string())?
                .ok_or("empty link")?
                .into_owned();
            if target.components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            }) {
                return Err("archive link leaves its directory".into());
            }
            links.push((out, target));
        } else if kind.is_file() || kind.is_dir() {
            budget = budget
                .checked_sub(entry.size())
                .ok_or("archive exceeds size limit")?;
            entry.unpack(&out).map_err(|e| e.to_string())?;
        } else {
            return Err("unsupported archive entry type".into());
        }
    }
    // Links may alias versioned libraries. Create them only after all writes.
    #[cfg(unix)]
    for (out, target) in links {
        std::os::unix::fs::symlink(target, out).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    if !links.is_empty() {
        return Err("archive links are unsupported".into());
    }
    Ok(())
}

/// `path` without its first component, or `None` for the top folder itself
/// and for anything that is not a plain path downwards — no `..`, no root —
/// so nothing can be written outside the folder it is unpacked into.
pub(crate) fn without_top(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if !matches!(components.next()?, std::path::Component::Normal(_)) {
        return None;
    }
    let rest: PathBuf = components.collect();
    let plain = rest
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)));
    (plain && !rest.as_os_str().is_empty()).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_installation_checks_actual_bytes_and_digest() {
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let mut bytes = Vec::new();
        copy_model(&b"abc"[..], &mut bytes, expected, 3).unwrap();
        assert_eq!(bytes, b"abc");
        assert!(copy_model(&b"abd"[..], std::io::sink(), expected, 3).is_err());
        assert!(copy_model(&b"abc"[..], std::io::sink(), expected, 2).is_err());
    }

    #[test]
    fn runtime_downloads_are_pinned_to_exact_archive_names() {
        for backend in [Backend::TensorRt, Backend::OpenVino] {
            if let Some((_, url)) = backend.runtime_download() {
                assert!(
                    archive_digest(url)
                        .unwrap()
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit())
                );
                assert!(archive_digest(&format!("{url}.other")).is_none());
            }
        }
    }

    #[test]
    fn unpack_refuses_links_outside_the_stage() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_link_name("../outside").unwrap();
        tar.append_data(&mut header, "top/alias", std::io::empty())
            .unwrap();
        let bytes = tar.into_inner().unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(unpack_tar(bytes.as_slice(), dir.path(), |_| true).is_err());
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn vendor_versions_are_compared_numerically_with_optional_zero_segments() {
        assert!(version_parts("1.10.0.15") > version_parts("1.9.9.99"));
        assert_eq!(version_parts("10.2.0"), version_parts("10.2"));
        assert_eq!(version_parts("2026.5.0-rc1"), None);
    }

    /// The runtime the downloader installs and the SDK the plugin is built
    /// against have to be the same build: the plugin warns about any other
    /// version and is not promised to work with it.
    #[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows)))]
    #[test]
    fn the_runtime_pin_matches_the_plugin_build() {
        let script = include_str!("../../packaging/mlrt/build-vstrt.sh");
        let (version, url) = Backend::TensorRt
            .runtime_download()
            .expect("TensorRT-RTX has a build for this platform");
        assert!(
            url.contains(&format!("TensorRT-RTX-{version}-")),
            "the pinned runtime {version} is not the SDK build-vstrt.sh compiles against"
        );
        assert!(
            script.contains(&format!("TensorRT-RTX-{version}-")),
            "build-vstrt.sh and the runtime pin disagree about {version}"
        );
    }

    #[test]
    fn the_archive_top_folder_is_dropped() {
        assert_eq!(
            without_top(Path::new("TensorRT-RTX-1.3.0.35/lib/libtensorrt_rtx.so.1")),
            Some(PathBuf::from("lib/libtensorrt_rtx.so.1"))
        );
        assert_eq!(without_top(Path::new("TensorRT-RTX-1.3.0.35/")), None);
        assert_eq!(without_top(Path::new("top/../../etc/passwd")), None);
    }

    #[test]
    fn windows_zip_only_installs_the_selected_runtime_files() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("windows.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        for path in [
            "vendor/bin/tensorrt_rtx.exe",
            "vendor/lib/runtime.dll",
            "vendor/samples/readme",
        ] {
            writer
                .start_file(path, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(path.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
        let into = dir.path().join("out");
        unpack(&archive, &into, Backend::TensorRt.kept_parts()).unwrap();
        assert_eq!(
            std::fs::read(into.join("lib/runtime.dll")).unwrap(),
            b"vendor/lib/runtime.dll"
        );
        assert!(into.join("bin/tensorrt_rtx.exe").is_file());
        #[cfg(windows)]
        assert!(Backend::TensorRt.is_runtime(&into));
        assert!(!into.join("samples").exists());
        assert!(unpack(&archive, &into, Backend::TensorRt.kept_parts()).is_err());
        assert!(into.join("lib/runtime.dll").is_file());
    }

    /// TensorRT-RTX 1.5 and newer are zstd-compressed tarballs.
    #[test]
    fn a_zstd_tarball_unpacks_too() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let archive = dir.join("t.tar.zst");
        {
            let file = std::fs::File::create(&archive).expect("archive");
            let encoder = zstd::stream::write::Encoder::new(file, 0)
                .expect("zstd")
                .auto_finish();
            let mut builder = tar::Builder::new(encoder);
            for (path, body) in [
                ("TensorRT-RTX-1.7/lib/libtensorrt_rtx.so.1", "lib"),
                ("TensorRT-RTX-1.7/bin/tensorrt_rtx", "bin"),
                ("TensorRT-RTX-1.7/samples/readme", "skip"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder
                    .append_data(&mut header, path, body.as_bytes())
                    .expect("an entry");
            }
            // AutoFinishEncoder finishes the zstd stream when dropped.
            drop(builder.into_inner().expect("tar"));
        }
        let into = dir.join("out");
        unpack(&archive, &into, Backend::TensorRt.kept_parts()).expect("unpacked");
        assert!(into.join("lib/libtensorrt_rtx.so.1").is_file());
        assert!(into.join("bin/tensorrt_rtx").is_file());
        #[cfg(not(windows))]
        assert!(Backend::TensorRt.is_runtime(&into));
        assert!(!into.join("samples").exists());
    }

    /// A small tar.gz shaped like NVIDIA's unpacks into lib/ and bin/ only.
    #[test]
    fn a_tarball_unpacks_its_runtime_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let archive = dir.join("t.tar.gz");
        {
            let file = std::fs::File::create(&archive).expect("archive");
            let gz = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(gz);
            for (path, body) in [
                ("TensorRT-RTX-1.3/lib/libtensorrt_rtx.so.1", "lib"),
                ("TensorRT-RTX-1.3/bin/tensorrt_rtx", "bin"),
                ("TensorRT-RTX-1.3/samples/readme", "skip"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder
                    .append_data(&mut header, path, body.as_bytes())
                    .expect("an entry");
            }
            builder.into_inner().expect("tar").finish().expect("gz");
        }
        let into = dir.join("out");
        unpack(&archive, &into, Backend::TensorRt.kept_parts()).expect("unpacked");
        assert!(into.join("lib/libtensorrt_rtx.so.1").is_file());
        assert!(into.join("bin/tensorrt_rtx").is_file());
        #[cfg(not(windows))]
        assert!(Backend::TensorRt.is_runtime(&into));
        assert!(!into.join("samples").exists());
    }
}
