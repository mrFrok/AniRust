// SPDX-License-Identifier: GPL-3.0-or-later

//! Putting the downloaded stream into a container.
//!
//! Joined HLS segments are a valid elementary stream but a poor file: there is
//! no index, so seeking means scanning. ffmpeg copies the streams into an MP4
//! with one — `-c copy`, so nothing is re-encoded, nothing is lost, and the
//! whole thing takes about as long as reading the file.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[derive(Debug, thiserror::Error)]
pub enum FfmpegError {
    #[error(
        "ffmpeg was not found. Install it with your package manager \
         (Debian and Ubuntu: `ffmpeg`; Arch: `ffmpeg`), or point ANIRUST_FFMPEG at it."
    )]
    NotFound,

    #[error("ffmpeg could not be started: {0}")]
    Spawn(#[source] std::io::Error),

    #[error("ffmpeg failed: {0}")]
    Failed(String),

    #[error("cancelled")]
    Cancelled,
}

/// Where ffmpeg is, once.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    program: PathBuf,
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn failing_remux_cannot_truncate_previous_download_or_part_file() {
    use anirust_extract::{ResolvedStream, StreamKind, StreamVariant};
    use std::os::unix::fs::PermissionsExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("data"))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("mock-remux");
    std::fs::write(
        &program,
        "#!/bin/sh\nfor last do :; done\nprintf partial > \"$last\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let dest = dir.path().join("saved.mp4");
    let part = dest.with_extension("part");
    std::fs::write(&dest, "previous").unwrap();
    std::fs::write(&part, "other job").unwrap();
    let stream = ResolvedStream {
        variants: vec![StreamVariant {
            url: server.uri(),
            height: 720,
            kind: StreamKind::Progressive,
        }],
        ..Default::default()
    };
    let download = crate::Download::new(reqwest::Client::new(), Ffmpeg { program });
    let result = download.save(&stream, &dest, |_| {}).await;
    assert!(matches!(
        result,
        Err(crate::Error::Ffmpeg(FfmpegError::Failed(_)))
    ));
    assert_eq!(std::fs::read(dest).unwrap(), b"previous");
    assert_eq!(std::fs::read(part).unwrap(), b"other job");
    assert_eq!(dir.path().read_dir().unwrap().count(), 3);
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn long_diagnostics_are_drained_and_only_the_tail_is_kept() {
    let mut command = Command::new("sh");
    command.args([
        "-c",
        "head -c 1048576 /dev/zero >&2; printf 'end' >&2; exit 1",
    ]);
    let result = tokio::time::timeout(Duration::from_secs(10), Ffmpeg::run(command, None))
        .await
        .expect("draining diagnostics must not deadlock");
    let Err(FfmpegError::Failed(message)) = result else {
        panic!("expected a diagnostic");
    };
    assert!(message.ends_with("end"));
    assert!(message.len() <= 8192);
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn cancellation_interrupts_a_running_process() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let mut command = Command::new("sh");
    command
        .current_dir(dir.path())
        .args(["-c", "touch started; exec sleep 30"]);
    let stop = AtomicBool::new(false);
    let cancel = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stop.store(true, Ordering::Relaxed);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(Ffmpeg::run(command, Some(&stop)), cancel)
    })
    .await
    .expect("cancellation must not wait for normal exit");
    assert!(matches!(result, Err(FfmpegError::Cancelled)));
}

impl Ffmpeg {
    /// Finds ffmpeg on the system, or on `ANIRUST_FFMPEG`.
    ///
    /// No portable build is fetched: downloading and running a binary from the
    /// internet on the user's behalf is a bigger decision than saving an
    /// episode, and every platform this targets has a package for it.
    pub fn find() -> Result<Self, FfmpegError> {
        if let Some(from_env) = std::env::var_os("ANIRUST_FFMPEG") {
            return Ok(Self {
                program: PathBuf::from(from_env),
            });
        }

        // `-version` rather than `which`: it answers the question that
        // actually matters, which is whether it runs.
        let found = std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());

        if found {
            Ok(Self {
                program: PathBuf::from("ffmpeg"),
            })
        } else {
            Err(FfmpegError::NotFound)
        }
    }

    /// Copies the streams of `source` into an MP4 at `destination`.
    pub async fn remux(&self, source: &Path, destination: &Path) -> Result<(), FfmpegError> {
        let mut command = Command::new(&self.program);
        command
            .arg("-y")
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            // The joined segments have no container header of their own, so
            // ffmpeg is told to work it out rather than trust the extension.
            .arg("-i")
            .arg(source)
            .arg("-c")
            .arg("copy")
            // Lets a player start before the whole file is read, which matters
            // for something that will be watched off a disk.
            .arg("-movflags")
            .arg("+faststart")
            .arg(destination);
        Self::run(command, None).await
    }

    /// Puts the picture from `picture` together with every sound and
    /// subtitle track of `original`, copied as they are, into `destination`.
    ///
    /// For an episode whose picture was made again — upscaled, given more
    /// frames — and whose sound should not be touched at all.
    pub async fn merge(
        &self,
        picture: &Path,
        original: &Path,
        destination: &Path,
        fps: Option<f64>,
        stop: &AtomicBool,
    ) -> Result<(), FfmpegError> {
        let mut command = Command::new(&self.program);
        command
            .arg("-y")
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(picture)
            .arg("-i")
            .arg(original)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a?",
                "-map",
                "1:s?",
                "-map",
                "1:t?",
                "-map_metadata",
                "1",
                "-map_chapters",
                "1",
            ])
            .args(["-c", "copy"]);
        // Set the nominal rate when Matroska's millisecond packet durations
        // rounded it. Stream copy leaves the timestamps intact.
        if let Some(fps) = fps {
            command.arg("-r:v:0").arg(fps.to_string());
        }
        command.arg(destination);
        Self::run(command, Some(stop)).await
    }

    async fn run(mut command: Command, stop: Option<&AtomicBool>) -> Result<(), FfmpegError> {
        if stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(FfmpegError::Cancelled);
        }
        let mut child = command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    FfmpegError::NotFound
                } else {
                    FfmpegError::Spawn(error)
                }
            })?;

        let mut stderr = child.stderr.take().expect("ffmpeg stderr is piped");
        let diagnostics = async {
            // Drain the pipe even after reaching the limit, or ffmpeg can
            // block on a full pipe. Only the final diagnostic is displayed.
            const LIMIT: usize = 8192;
            let mut output = Vec::with_capacity(LIMIT);
            let mut buf = [0; 4096];
            loop {
                let n = stderr.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                output.drain(..(output.len() + n).saturating_sub(LIMIT));
                output.extend_from_slice(&buf[..n]);
            }
            Ok::<_, std::io::Error>(output)
        };
        let cancelled = async {
            let Some(stop) = stop else {
                return std::future::pending::<()>().await;
            };
            let mut poll = tokio::time::interval(Duration::from_millis(100));
            while !stop.load(Ordering::Relaxed) {
                poll.tick().await;
            }
        };
        let (status, stderr) = tokio::select! {
            result = async { tokio::try_join!(child.wait(), diagnostics) } => {
                result.map_err(FfmpegError::Spawn)?
            }
            () = cancelled => {
                let _ = child.kill().await;
                return Err(FfmpegError::Cancelled);
            }
        };
        if status.success() {
            return Ok(());
        }

        let message = String::from_utf8_lossy(&stderr);
        Err(FfmpegError::Failed(
            message.lines().last().unwrap_or("no output").to_owned(),
        ))
    }
}
