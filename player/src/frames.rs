// SPDX-License-Identifier: GPL-3.0-or-later

//! Neural video filters through mpv's VapourSynth filter: RIFE frame
//! generation and Real-ESRGAN upscaling.
//!
//! mpv hands each decoded frame to a VapourSynth script, which is generated
//! here, and plays what comes back. Two engines run the networks:
//!
//! - **Vulkan**: VapourSynth-RIFE-ncnn-Vulkan,
//!   <https://github.com/styler00dollar/VapourSynth-RIFE-ncnn-Vulkan>, MIT —
//!   every vendor's card. Measured on an RTX 4070 Ti SUPER, RIFE 4.6 makes 74
//!   frames a second at 720p and 46 at 1080p.
//! - **vs-mlrt**, <https://github.com/AmusementClub/vs-mlrt>,
//!   GPL-3.0, on NVIDIA's TensorRT-RTX — the tensor cores of RTX cards. On
//!   the same card RIFE 4.26 makes 150 frames a second at 720p and 66 at
//!   1080p, and Real-ESRGAN takes 720p to 1440p at 43. The plugin is vs-mlrt's
//!   vstrt ported to VapourSynth's API 4 (`packaging/mlrt/`); TensorRT-RTX is
//!   NVIDIA's, fetched by the user from NVIDIA ([`Backend::download_url`]).
//!   The same vs-mlrt runs on Intel's OpenVINO and AMD's MIGraphX, each
//!   through its own ported plugin ([`Backend`]).
//!
//! Nothing here is linked. When a part is missing the filter fails and mpv
//! plays the episode as it is — the script writes down why, and
//! [`last_error`] reads it back.
//!
//! Networks: RIFE, <https://github.com/hzwer/Practical-RIFE>, MIT; Real-ESRGAN
//! AnimeVideo v3, <https://github.com/xinntao/Real-ESRGAN>, BSD-3-Clause.

use std::path::{Path, PathBuf};

/// How many frames a second to make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetRate {
    /// Double: 24 becomes 48. The lightest.
    Double,
    /// Sixty, the rate most screens run at.
    #[default]
    Sixty,
    /// A hundred and twenty: for a fast screen, or a file made at leisure.
    HundredTwenty,
    /// The screen's own rate, as mpv reports it; sixty when it does not.
    Display,
    /// Half the screen's rate: 90 on a 180 Hz screen. Not offered as such —
    /// where the player steps down to when the full rate is too much, since
    /// every frame then lasts exactly two refreshes.
    HalfDisplay,
}

impl TargetRate {
    /// The rates a menu offers.
    pub const ALL: [Self; 4] = [
        Self::Double,
        Self::Sixty,
        Self::HundredTwenty,
        Self::Display,
    ];
}

/// Which RIFE network draws the frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RifeModel {
    /// The lighter network: RIFE 4.6 on Vulkan, 4.25 lite on TensorRT.
    #[default]
    Fast,
    /// RIFE 4.26: cleaner motion.
    Quality,
}

impl RifeModel {
    pub const ALL: [Self; 2] = [Self::Fast, Self::Quality];

    /// The model's folder under the Vulkan install's `models`.
    #[must_use]
    pub fn folder(self) -> &'static str {
        match self {
            Self::Fast => "rife-v4.6_ensembleFalse",
            Self::Quality => "rife-v4.26_ensembleFalse",
        }
    }

    /// The model's name in vsmlrt's `RIFEModel`.
    fn mlrt_name(self) -> &'static str {
        match self {
            Self::Fast => "v4_25_lite",
            Self::Quality => "v4_26",
        }
    }

    /// The multiple a picture's sides must be for the network.
    fn mlrt_alignment(self) -> u32 {
        match self {
            Self::Fast => 128,
            Self::Quality => 64,
        }
    }
}

/// The tallest source Real-ESRGAN doubles while an episode plays. Doubled,
/// 1080p is 4K, which an RTX 4070 Ti SUPER makes at 0.8 of the episode's
/// pace. Taller sources pass it by; the light network below takes them.
pub const NEURAL_UPSCALE_MAX_HEIGHT: u32 = 720;

/// The light network for playback: AnimeJaNai HD V3.1 Performance, a SPAN
/// network. On an RTX 4070 Ti SUPER it doubles 720p at 94 frames a second
/// network-only, against 59 for the compact V3 network it replaces, and its
/// lines are cleaner: the old one was barely past bicubic. Balanced, the
/// next size up, makes 52 and is kept for files improved offline.
///
/// Its licence (CC BY-NC-SA 4.0) does not go with the program's, so it is
/// not shipped: it is fetched from its author's release on first use, for
/// the viewer's own watching, and checked against the digest below.
pub mod light_upscale {
    /// The archive the author publishes the networks in: the overlay for
    /// Linux, whose networks are the same on every platform.
    pub const ARCHIVE: &str = "https://github.com/the-database/mpv-AnimeJaNai/releases/download/3.12.6/mpv-upscale-2x_animejanai-overlay-3.12.6-linux-x64.7z";
    /// The network's path inside it.
    pub const MEMBER: &str =
        "animejanai/onnx/2x_AnimeJaNai_HD_V3.1_Performance_SPANF3_b5f48_unshuffle_fp16.onnx";
    /// Its file name once fetched.
    pub const FILE: &str = "2x_AnimeJaNai_HD_V3.1_Performance_SPANF3_b5f48_unshuffle_fp16.onnx";
    /// SHA-256 of the network.
    pub const SHA256: &str = "7b804d87320f37b7269d6e27796046fbd975e95e2aa1f65d5557f52a36282716";

    /// The cleaner, slower network for improving files offline.
    pub const BALANCED_MEMBER: &str =
        "animejanai/onnx/2x_AnimeJaNai_HD_V3.1_Balanced_SPANF3_b8f64_unshuffle_fp16.onnx";
    pub const BALANCED_FILE: &str =
        "2x_AnimeJaNai_HD_V3.1_Balanced_SPANF3_b8f64_unshuffle_fp16.onnx";
    pub const BALANCED_SHA256: &str =
        "b308e93c3dda3c4f9f968295b2b7b8d1c0583a711bca53a08d51134d9d1cbd5c";

    /// The tallest source it doubles while an episode plays.
    pub const MAX_HEIGHT: u32 = 1080;

    /// Where it is kept: the data folder, beside the vendors' runtimes.
    #[must_use]
    pub fn path() -> Option<std::path::PathBuf> {
        dirs::data_dir().map(|data| data.join("anirust").join("models").join(FILE))
    }

    /// The network, when it has been fetched.
    #[must_use]
    pub fn installed() -> Option<std::path::PathBuf> {
        path().filter(|path| path.is_file())
    }

    /// Where the offline network is kept.
    #[must_use]
    pub fn balanced_path() -> Option<std::path::PathBuf> {
        dirs::data_dir().map(|data| data.join("anirust").join("models").join(BALANCED_FILE))
    }

    /// The offline network, when it has been fetched.
    #[must_use]
    pub fn balanced_installed() -> Option<std::path::PathBuf> {
        balanced_path().filter(|path| path.is_file())
    }
}

/// Which network doubles the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upscaler<'a> {
    /// Real-ESRGAN AnimeVideo, shipped: the cleaner, the heavier.
    RealEsrgan,
    /// The light network at this path, for playback.
    Light(&'a Path),
    /// The cleaner network at this path, for files improved offline.
    Balanced(&'a Path),
}

/// Which of the upscaling networks is wanted.
///
/// They are different trades rather than versions: Real-ESRGAN ships with the
/// program, runs on any of the inference backends, and is the sharper of the
/// two on line art; the AnimeJaNai network is fetched on first use, needs
/// TensorRT and is the lighter one. Automatic measures both on this machine
/// once and keeps Real-ESRGAN only where it keeps up; otherwise it uses the
/// light one. Real-ESRGAN remains the fallback wherever the fetched network
/// cannot run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpscaleNetwork {
    /// Real-ESRGAN AnimeVideo, shipped with the program.
    Esrgan,
    /// The AnimeJaNai network, where TensorRT and the download are there.
    Anime,
    /// Measured on this machine: Real-ESRGAN where it keeps up, else Anime.
    #[default]
    Auto,
}

impl UpscaleNetwork {
    pub const ALL: [Self; 3] = [Self::Esrgan, Self::Anime, Self::Auto];

    #[must_use]
    pub fn index(self) -> i32 {
        match self {
            Self::Esrgan => 0,
            Self::Anime => 1,
            Self::Auto => 2,
        }
    }

    #[must_use]
    pub fn at(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or_default()
    }
}

impl Upscaler<'_> {
    /// The tallest source it doubles while an episode plays.
    #[must_use]
    pub fn live_max_height(self) -> u32 {
        match self {
            Self::RealEsrgan => NEURAL_UPSCALE_MAX_HEIGHT,
            Self::Light(_) | Self::Balanced(_) => light_upscale::MAX_HEIGHT,
        }
    }
}

/// What to make, and from how tall a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameGeneration {
    pub rate: TargetRate,
    pub model: RifeModel,
    /// Taller sources are brought down to this before RIFE sees them; 0 runs
    /// it at the source's own size.
    pub max_height: u32,
}

impl Default for FrameGeneration {
    fn default() -> Self {
        Self {
            rate: TargetRate::default(),
            model: RifeModel::default(),
            max_height: 720,
        }
    }
}

/// What the script does to the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Enhancement {
    pub frames: Option<FrameGeneration>,
    /// Real-ESRGAN AnimeVideo v3 doubles the picture before anything else.
    /// TensorRT only; ignored on Vulkan.
    pub upscale: bool,
    /// The tallest source the network doubles; 0 takes the model's own.
    /// A card too small for 1080p doubling passes 720 here.
    pub upscale_max_height: u32,
    /// Which network does the doubling — see [`UpscaleNetwork`].
    pub network: UpscaleNetwork,
}

impl Enhancement {
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.frames.is_none() && !self.upscale
    }
}

/// The engine that runs the networks, with what it needs.
#[derive(Debug, Clone, Copy)]
pub enum Networks<'a> {
    /// RIFE through ncnn and Vulkan, on any GPU.
    Vulkan(&'a RifeInstall),
    /// vs-mlrt on the vendor's own runtime.
    Mlrt(&'a Mlrt),
}

/// Where the Vulkan RIFE plugin and its models are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RifeInstall {
    pub plugin: PathBuf,
    pub models: PathBuf,
}

/// The plugin's file name on this platform.
#[cfg(target_os = "windows")]
const PLUGIN: &str = "librife.dll";
#[cfg(target_os = "macos")]
const PLUGIN: &str = "librife.dylib";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const PLUGIN: &str = "librife.so";

/// Where a build puts a folder named `name`: `env` first, then beside the
/// executable (the Windows zip), `../name` from it (the Linux archive, whose
/// programs sit in bin/), `../lib/anirust/name` (system packages, the
/// AppImage, the Flatpak), `../Resources/name` (the macOS bundle), then the
/// user's data folder.
fn places(env: &str, name: &str) -> Vec<PathBuf> {
    let mut places: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os(env) {
        places.push(dir.into());
    }
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        places.push(exe_dir.join(name));
        places.push(exe_dir.join("..").join(name));
        places.push(exe_dir.join("../lib/anirust").join(name));
        // The macOS bundle: Contents/MacOS holds only the executable.
        places.push(exe_dir.join("../Resources").join(name));
    }
    if let Some(data) = dirs::data_dir() {
        places.push(data.join("anirust").join(name));
    }
    places
}

impl RifeInstall {
    /// The install in `dir`, if the plugin and every model are there.
    #[must_use]
    pub fn in_dir(dir: &Path) -> Option<Self> {
        let install = Self {
            plugin: dir.join(PLUGIN),
            models: dir.join("models"),
        };
        let complete = install.plugin.is_file()
            && RifeModel::ALL.iter().all(|model| {
                install
                    .models
                    .join(model.folder())
                    .join("flownet.bin")
                    .is_file()
            });
        complete.then_some(install)
    }

    /// Looks where a build puts it; `ANIRUST_RIFE_DIR` first.
    #[must_use]
    pub fn find() -> Option<Self> {
        places("ANIRUST_RIFE_DIR", "rife")
            .iter()
            .find_map(|dir| Self::in_dir(dir))
    }
}

/// Which vendor runtime vs-mlrt runs the networks on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// NVIDIA RTX tensor cores, through TensorRT-RTX.
    TensorRt,
    /// Intel GPUs' XMX engines (and any CPU), through OpenVINO.
    OpenVino,
    /// AMD GPUs, through ROCm's MIGraphX.
    MigraphX,
}

impl Backend {
    pub const ALL: [Self; 3] = [Self::TensorRt, Self::OpenVino, Self::MigraphX];

    /// The PCI vendor id of the GPUs this runtime runs on — and only on:
    /// OpenVINO cannot see an NVIDIA card, nor TensorRT an AMD one.
    #[must_use]
    pub fn gpu_vendor(self) -> u32 {
        match self {
            Self::TensorRt => 0x10de,
            Self::OpenVino => 0x8086,
            Self::MigraphX => 0x1002,
        }
    }

    /// Our ported plugin for this runtime, as built for this platform.
    #[must_use]
    pub fn plugin(self) -> &'static str {
        match (self, cfg!(windows)) {
            (Self::TensorRt, false) => "libvstrt_rtx.so",
            (Self::TensorRt, true) => "vstrt_rtx.dll",
            (Self::OpenVino, false) => "libvsov.so",
            (Self::OpenVino, true) => "vsov.dll",
            (Self::MigraphX, false) => "libvsmigx.so",
            (Self::MigraphX, true) => "vsmigx.dll",
        }
    }

    /// The variable that points at a runtime somewhere else.
    fn runtime_env(self) -> &'static str {
        match self {
            Self::TensorRt => "ANIRUST_TRT_RTX_DIR",
            Self::OpenVino => "ANIRUST_OPENVINO_DIR",
            Self::MigraphX => "ROCM_PATH",
        }
    }

    /// Where the runtime is: fetched into the data folder for TensorRT-RTX
    /// and OpenVINO, the system's ROCm for MIGraphX.
    #[must_use]
    pub fn runtime_dir(self) -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os(self.runtime_env()) {
            return Some(dir.into());
        }
        self.managed_runtime_dir()
            .or_else(|| (self == Self::MigraphX).then(|| PathBuf::from("/opt/rocm")))
    }

    /// Where AniRust can install a vendor archive. An explicit runtime path
    /// belongs to the user and must never be replaced by the downloader.
    #[must_use]
    pub fn managed_runtime_dir(self) -> Option<PathBuf> {
        if std::env::var_os(self.runtime_env()).is_some() {
            return None;
        }
        let name = match self {
            Self::TensorRt => "tensorrt-rtx",
            Self::OpenVino => "openvino",
            Self::MigraphX => return None,
        };
        dirs::data_dir().map(|data| data.join("anirust").join(name))
    }

    /// Whether `dir` holds this runtime, unpacked as its vendor packs it.
    #[must_use]
    pub fn is_runtime(self, dir: &Path) -> bool {
        match self {
            Self::TensorRt => dir
                .join("bin")
                .join(if cfg!(windows) {
                    "tensorrt_rtx.exe"
                } else {
                    "tensorrt_rtx"
                })
                .is_file(),
            Self::OpenVino => openvino_libs(dir).is_dir(),
            Self::MigraphX => dir
                .join("bin")
                .join(if cfg!(windows) {
                    "migraphx-driver.exe"
                } else {
                    "migraphx-driver"
                })
                .is_file(),
        }
    }

    /// Whether `dir` holds the exact runtime build the shipped plugin was
    /// compiled against. TensorRT-RTX checks that version itself and only
    /// warns on a mismatch — "continue but fingers crossed" — and a 1.7
    /// runtime under a 1.3 plugin has hung the filters. Such a runtime is
    /// treated as unusable rather than tried.
    #[must_use]
    pub fn runtime_supported(self, dir: &Path) -> bool {
        if self != Self::TensorRt {
            return true;
        }
        let Some((supported, _)) = self.runtime_download() else {
            return true;
        };
        let Some(expected) = version_pair(supported) else {
            return true;
        };
        let installed = std::fs::read_to_string(dir.join(".anirust-version"))
            .ok()
            .and_then(|version| version_pair(version.trim()))
            .or_else(|| self.runtime_pair_from_libraries(dir));
        match installed {
            Some(installed) => installed == expected,
            // Nothing to compare: an older install without a marker or a
            // library name we do not know. Let it through.
            None => true,
        }
    }

    /// The runtime's major.minor from the library the plugin loads, for a
    /// folder unpacked before the marker existed.
    fn runtime_pair_from_libraries(self, dir: &Path) -> Option<(u32, u32)> {
        if cfg!(windows) {
            return None;
        }
        let target = std::fs::read_link(dir.join("lib").join("libtensorrt_rtx.so.1")).ok()?;
        version_pair(
            target
                .file_name()?
                .to_str()?
                .strip_prefix("libtensorrt_rtx.so.")?,
        )
    }

    /// The vendor's archive of the runtime the plugin was built against, for
    /// the player to fetch when asked; `None` where the runtime comes from the
    /// system (ROCm) or has no build for this platform.
    #[must_use]
    pub fn runtime_download(self) -> Option<(&'static str, &'static str)> {
        if !cfg!(target_arch = "x86_64") {
            return None;
        }
        match (self, cfg!(target_os = "linux"), cfg!(target_os = "windows")) {
            (Self::TensorRt, true, _) => Some((
                "1.3.0.35",
                "https://developer.nvidia.com/downloads/trt/rtx_sdk/secure/1.3/TensorRT-RTX-1.3.0.35-Linux-x86_64-cuda-13.1-Release-external.tar.gz",
            )),
            (Self::TensorRt, _, true) => Some((
                "1.6.1.120",
                "https://developer.nvidia.com/downloads/trt/rtx_sdk/secure/1.6/TensorRT-RTX-1.6.1.120-Windows-amd64-cuda-13.4-Release-external.zip",
            )),
            (Self::OpenVino, true, _) => Some((
                "2024.6.0",
                "https://storage.openvinotoolkit.org/repositories/openvino/packages/2024.6/linux/l_openvino_toolkit_ubuntu24_2024.6.0.17404.4c0f47d2335_x86_64.tgz",
            )),
            (Self::OpenVino, _, true) => Some((
                "2024.6.0",
                "https://storage.openvinotoolkit.org/repositories/openvino/packages/2024.6/windows/w_openvino_toolkit_windows_2024.6.0.17404.4c0f47d2335_x86_64.zip",
            )),
            _ => None,
        }
    }

    #[must_use]
    pub fn download_url(self) -> Option<&'static str> {
        self.runtime_download().map(|(_, url)| url)
    }

    /// The parts of the vendor's archive the runtime needs, by top folder,
    /// so the samples and wheels in it are left behind.
    #[must_use]
    pub fn kept_parts(self) -> &'static [&'static str] {
        match self {
            Self::TensorRt => &["lib", "bin"],
            Self::OpenVino => &["runtime"],
            Self::MigraphX => &[],
        }
    }
}

/// OpenVINO's libraries inside its archive.
fn openvino_libs(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        dir.join("runtime")
            .join("bin")
            .join("intel64")
            .join("Release")
    } else {
        dir.join("runtime").join("lib").join("intel64")
    }
}

/// The major.minor of a version, enough to tell 1.3 from 1.7.
fn version_pair(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// The networks vs-mlrt runs, under `models/`.
const MLRT_MODELS: [&str; 3] = [
    "rife/rife_v4.26.onnx",
    "rife/rife_v4.25_lite.onnx",
    "RealESRGANv2/RealESRGANv2-animevideo-xsx2.onnx",
];

/// vs-mlrt on one runtime: our part — the plugin, vsmlrt.py and the networks
/// — and the vendor's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mlrt {
    pub backend: Backend,
    /// vsmlrt.py, the plugins and `models/`, shipped with the program.
    pub dir: PathBuf,
    /// The vendor's runtime.
    pub runtime: PathBuf,
}

impl Mlrt {
    /// Our part, where a build puts it (`ANIRUST_MLRT_DIR` first), if
    /// vsmlrt.py and every network are there. Only Linux and Windows.
    #[must_use]
    pub fn shipped() -> Option<PathBuf> {
        if !cfg!(any(target_os = "linux", target_os = "windows")) {
            return None;
        }
        places("ANIRUST_MLRT_DIR", "mlrt").into_iter().find(|dir| {
            dir.join("vsmlrt.py").is_file()
                && MLRT_MODELS
                    .iter()
                    .all(|model| dir.join("models").join(model).is_file())
        })
    }

    /// Whether our part carries the plugin for `backend`.
    #[must_use]
    pub fn ships(backend: Backend) -> bool {
        Self::shipped().is_some_and(|dir| dir.join(backend.plugin()).is_file())
    }

    /// `backend` with both parts there, if they are.
    #[must_use]
    pub fn find(backend: Backend) -> Option<Self> {
        let dir = Self::shipped().filter(|dir| dir.join(backend.plugin()).is_file())?;
        Self::with_runtime(backend, dir)
    }

    /// Offline jobs select their models individually and can recover from a missing model.
    pub fn for_offline(backend: Backend) -> Option<Self> {
        let dir = places("ANIRUST_MLRT_DIR", "mlrt")
            .into_iter()
            .find(|dir| dir.join("vsmlrt.py").is_file() && dir.join(backend.plugin()).is_file())?;
        Self::with_runtime(backend, dir)
    }

    fn with_runtime(backend: Backend, dir: PathBuf) -> Option<Self> {
        let runtime = backend.runtime_dir()?;
        if !backend.is_runtime(&runtime) {
            return None;
        }
        if !backend.runtime_supported(&runtime) {
            tracing::warn!(
                ?backend,
                dir = %runtime.display(),
                "the runtime does not match the build the plugin was compiled against; not using it"
            );
            return None;
        }
        Some(Self {
            backend,
            dir,
            runtime,
        })
    }

    /// The script lines that load the runtime and the plugin, import
    /// vsmlrt and set `backend` up.
    fn setup(&self, streams: Option<usize>) -> String {
        let common = format!(
            "    mlrt = {mlrt}
    runtime = {runtime}
",
            mlrt = python_string(&self.dir),
            runtime = python_string(&self.runtime),
        );
        let load = match self.backend {
            // TensorRT-RTX is where the user fetched it, not beside the
            // plugin: its libraries are loaded first, so the plugin finds
            // them by name.
            Backend::TensorRt => r#"    libs = [os.path.join(runtime, "lib"), os.path.join(runtime, "bin")]
    if sys.platform == "win32":
        on_windows_path(libs)
    else:
        for name in ("libtensorrt_rtx.so.1", "libtensorrt_onnxparser_rtx.so.1"):
            ctypes.CDLL(os.path.join(libs[0], name), mode=ctypes.RTLD_GLOBAL)
"#
            .to_owned(),
            // OpenVINO likewise, with TBB under it, which it is built on.
            Backend::OpenVino => r#"    if sys.platform == "win32":
        on_windows_path([os.path.join(runtime, "runtime", "bin", "intel64", "Release"), os.path.join(runtime, "runtime", "3rdparty", "tbb", "bin")])
    else:
        tbb = os.path.join(runtime, "runtime", "3rdparty", "tbb", "lib")
        for name in sorted(os.listdir(tbb)):
            if name.startswith(("libtbb.so.", "libtbbmalloc.so.")) and name.count(".") == 2:
                ctypes.CDLL(os.path.join(tbb, name), mode=ctypes.RTLD_GLOBAL)
        ctypes.CDLL(os.path.join(runtime, "runtime", "lib", "intel64", "libopenvino.so"), mode=ctypes.RTLD_GLOBAL)
"#
            .to_owned(),
            // ROCm is the system's. Arch puts its lib/ on the loader's path;
            // loading the two libraries the plugin needs by their full path
            // covers a ROCm elsewhere too.
            Backend::MigraphX => r#"    if sys.platform != "win32":
        for name in ("libamdhip64.so.7", "libmigraphx_c.so.3"):
            path = os.path.join(runtime, "lib", name)
            if os.path.exists(path):
                ctypes.CDLL(path, mode=ctypes.RTLD_GLOBAL)
"#
            .to_owned(),
        };
        let (namespace, backend) = match self.backend {
            Backend::TensorRt => (
                "trt_rtx",
                format!(
                    r#"    vsmlrt.tensorrt_rtx_path = os.path.join(runtime, "bin", "tensorrt_rtx.exe" if sys.platform == "win32" else "tensorrt_rtx")
    # vsmlrt starts the engine builder with nothing but what is given here:
    # the whole environment, with the runtime first on the library path.
    path_var = "PATH" if sys.platform == "win32" else "LD_LIBRARY_PATH"
    builder_env = dict(os.environ)
    builder_env[path_var] = os.pathsep.join(libs + [builder_env.get(path_var, "")])
    backend = vsmlrt.Backend.TRT_RTX(
        fp16=False,  # the weight conversion is done ahead of time; see prepare-models.py
        # Four streams: the filter keeps four frames in flight, and with the
        # plugin's runtime cache (packaging/mlrt/patch-runtime-cache.py) an
        # extra context costs about 0.1 s once, not the seconds it spent
        # compiling kernels. Measured 720p: 144 fps on one stream, 222 on two,
        # 241 on four; 1080p: 57, 82, 89.
        num_streams={streams},
        engine_folder={engines},
        custom_env=builder_env,
    )
"#,
                    streams = streams.unwrap_or(4),
                    engines = python_string(&engines_dir()),
                ),
            ),
            Backend::OpenVino => (
                "ov",
                format!(
                    "    backend = vsmlrt.Backend.OV_GPU(fp16=False, num_streams={})\n",
                    streams.unwrap_or(2)
                ),
            ),
            Backend::MigraphX => (
                "migx",
                format!(
                    r#"    vsmlrt.migraphx_driver_path = os.path.join(runtime, "bin", "migraphx-driver")
    backend = vsmlrt.Backend.MIGX(fp16=False, num_streams={}, custom_env=dict(os.environ))
"#,
                    streams.unwrap_or(1)
                ),
            ),
        };
        format!(
            r#"{common}{load}    if not hasattr(core, "{namespace}"):
        core.std.LoadPlugin(os.path.join(mlrt, {plugin}))
    if mlrt not in sys.path:
        sys.path.insert(0, mlrt)
    import vsmlrt
    # The networks are read from a copy in the cache, where what the runtime
    # compiles from them can be kept beside them; the program's own folder
    # may not be writable.
    vsmlrt.models_path = {models}
{backend}"#,
            plugin = python_string(Path::new(self.backend.plugin())),
            models = python_string(&models_cache()),
        )
    }
}

/// The cached copy of the networks: see [`copy_models`].
#[must_use]
pub fn models_cache() -> PathBuf {
    work_dir().join("models")
}

/// Copies our networks into the cache, where vs-mlrt may write what it
/// compiles from them beside them — MIGraphX does so with no say in where.
/// Files already there at the same size are left alone.
pub fn copy_models(shipped: &Path) -> std::io::Result<()> {
    copy_selected_models(shipped, MLRT_MODELS)
}

pub(crate) fn copy_offline_models(
    shipped: &Path,
    enhancement: Enhancement,
    upscaler: Upscaler<'_>,
) -> std::io::Result<()> {
    let rife = enhancement.frames.map(|frames| match frames.model {
        RifeModel::Quality => MLRT_MODELS[0],
        RifeModel::Fast => MLRT_MODELS[1],
    });
    let esrgan =
        (enhancement.upscale && upscaler == Upscaler::RealEsrgan).then_some(MLRT_MODELS[2]);
    copy_selected_models(shipped, rife.into_iter().chain(esrgan))
}

fn copy_selected_models<'a>(
    shipped: &Path,
    models: impl IntoIterator<Item = &'a str>,
) -> std::io::Result<()> {
    for model in models {
        let from = shipped.join("models").join(model);
        let to = models_cache().join(model);
        // Bytes, not just the size: a model replaced by a different one of
        // the same length would otherwise keep the cache copy and the engine
        // built from it. The files are a few megabytes and this runs when the
        // filters are applied, not per frame.
        let same =
            std::fs::read(&to).is_ok_and(|to| std::fs::read(&from).is_ok_and(|from| from == to));
        if !same {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Where compiled TensorRT engines are kept: building one takes a second or
/// two the first time a resolution is seen, and the cache makes it once. The
/// kernels TensorRT-RTX compiles at the first execution context are cached
/// beside it by the plugin (see packaging/mlrt/patch-runtime-cache.py).
#[must_use]
pub fn engines_dir() -> PathBuf {
    work_dir().join("engines")
}

/// The VapourSynth script that makes `enhancement` happen on `networks`.
///
/// mpv defines `video_in`, `container_fps` and `display_fps` before it runs —
/// but its `display_fps` comes straight from the video output, which under
/// the render API knows no rate and says 0. So the screen's rate is written
/// into the script when the caller knows it, and mpv's own, then 60, are only
/// fallbacks.
///
/// Any exception is written to `error_file` and raised again, so mpv drops
/// the filter and plays on, and the reason is not lost.
#[must_use]
pub fn script(
    networks: Networks<'_>,
    enhancement: Enhancement,
    display_fps: Option<f64>,
    error_file: &Path,
) -> String {
    let light = match (networks, enhancement.network) {
        // Asked for the shipped network: the fetched one is not a substitute.
        (_, UpscaleNetwork::Esrgan) => None,
        (Networks::Mlrt(mlrt), _) if mlrt.backend == Backend::TensorRt => {
            light_upscale::installed()
        }
        _ => None,
    };
    let upscaler = match (enhancement.network, light.as_deref()) {
        (UpscaleNetwork::Anime | UpscaleNetwork::Auto, Some(network)) => Upscaler::Light(network),
        // Real-ESRGAN asked for, or the fetched network is not there: the
        // shipped one. Automatic reaches this arm until the GUI has measured
        // the machine and resolved it to one of the two.
        _ => Upscaler::RealEsrgan,
    };
    let limit = if enhancement.upscale_max_height == 0 {
        upscaler.live_max_height()
    } else {
        enhancement
            .upscale_max_height
            .min(upscaler.live_max_height())
    };
    script_with(
        networks,
        enhancement,
        display_fps,
        error_file,
        upscaler,
        limit,
    )
}

/// [`script`], with the network that doubles the picture and the tallest
/// source it doubles given: a file improved at leisure takes the cleaner
/// network, and 1080p to 4K.
#[must_use]
pub fn script_with(
    networks: Networks<'_>,
    enhancement: Enhancement,
    display_fps: Option<f64>,
    error_file: &Path,
    upscaler: Upscaler<'_>,
    upscale_limit: u32,
) -> String {
    script_with_options(
        Some(networks),
        enhancement,
        display_fps,
        error_file,
        upscaler,
        upscale_limit,
        None,
    )
}

pub(crate) struct OfflineScript<'a> {
    pub streams: usize,
    pub target_height: Option<u32>,
    pub rate_file: &'a Path,
}

pub(crate) fn script_with_options(
    networks: Option<Networks<'_>>,
    enhancement: Enhancement,
    display_fps: Option<f64>,
    error_file: &Path,
    upscaler: Upscaler<'_>,
    upscale_limit: u32,
    offline: Option<OfflineScript<'_>>,
) -> String {
    let mut body = String::new();
    let target_height = offline.as_ref().and_then(|job| job.target_height);

    // ---- the engine ----
    match networks {
        Some(Networks::Vulkan(install)) => {
            body.push_str(&format!(
                "    if not hasattr(core, \"rife\"):\n        core.std.LoadPlugin({})\n",
                python_string(&install.plugin)
            ));
        }
        Some(Networks::Mlrt(mlrt)) => {
            body.push_str(&mlrt.setup(offline.as_ref().map(|job| job.streams)));
        }
        None => {}
    }

    // ---- the picture, in the networks' format ----
    let upscale = enhancement.upscale && matches!(networks, Some(Networks::Mlrt(_)));
    let max_height = enhancement
        .frames
        .map_or(0, |generation| generation.max_height);
    // A source the network will double stays at its size for RIFE: it is no
    // taller than RIFE's limit, and doubled, it is meant to stay large.
    if let Some(height) = target_height {
        body.push_str(&format!(
            r#"    target_height = {height}
    alignment = max(2, 1 << video_in.format.subsampling_w)
    target_width = max(alignment, round(video_in.width * target_height / video_in.height / alignment) * alignment)
"#,
        ));
    }
    body.push_str(
        r#"    source = Fraction(container_fps).limit_denominator(1001) if container_fps > 0 else Fraction(24000, 1001)
    rate = source
"#,
    );
    if enhancement.is_empty() && target_height.is_some() {
        // A plain resize stays in the original format and colour space.
        body.push_str(
            "    clip = core.resize.Spline36(video_in, width=target_width, height=target_height)\n",
        );
    } else {
        body.push_str(&format!(
            r#"    clip = video_in
    clip = core.std.AssumeFPS(clip, fpsnum=source.numerator, fpsden=source.denominator)
    original = clip.format.id
    matrix = "709" if clip.height >= 600 else "170m"
    upscale = {upscale} and clip.height <= {limit}
    max_height = {max_height}
"#,
            upscale = if upscale { "True" } else { "False" },
            limit = upscale_limit,
        ));

        // Everything that converts the picture for the networks, and back.
        // Kept apart so that a source neither network will touch can skip
        // it: on a card that doubles only up to 720p, a 1080p episode would
        // otherwise make the round trip for nothing.
        let mut work = String::new();
        // The scene changes RIFE must not interpolate across are marked on the
        // picture as decoded, before the float conversion. The marking copies
        // every frame to hang a property on it, and a frame in the source's own
        // format is a fraction of the size of the same frame in 32-bit RGB; the
        // resize that follows carries the property along.
        if let (Some(generation), Some(_)) = (enhancement.frames, networks) {
            let target = match (generation.rate, display_fps) {
            (TargetRate::Double, _) => "source * 2".to_owned(),
            (TargetRate::Sixty, _) => "Fraction(60)".to_owned(),
            (TargetRate::HundredTwenty, _) => "Fraction(120)".to_owned(),
            (TargetRate::Display, Some(fps)) => {
                format!("Fraction({fps:.3}).limit_denominator(1001)")
            }
            (TargetRate::Display, None) => {
                "Fraction(display_fps).limit_denominator(1001) if display_fps > 0 else Fraction(60)"
                    .to_owned()
            }
            (TargetRate::HalfDisplay, Some(fps)) => {
                format!("Fraction({:.3}).limit_denominator(1001)", fps / 2.0)
            }
            (TargetRate::HalfDisplay, None) => {
                "Fraction(display_fps / 2).limit_denominator(1001) if display_fps > 0 else Fraction(60)"
                    .to_owned()
            }
            };
            work.push_str(&format!(
                "    target = {target}\n    if target > source * Fraction(11, 10):\n        clip = mark_scene_changes(clip)\n"
            ));
        }

        work.push_str(
            r#"    if max_height and not upscale and clip.height > max_height:
        width = round(clip.width * max_height / clip.height / 2) * 2
        clip = core.resize.Bilinear(clip, width=width, height=max_height, format=vs.RGBS, matrix_in_s=matrix)
    else:
        clip = core.resize.Bilinear(clip, format=vs.RGBS, matrix_in_s=matrix)
"#,
        );

        if let (Some(generation), Some(networks)) = (enhancement.frames, networks) {
            work.push_str("    if target > source * Fraction(11, 10):\n");
            match networks {
            Networks::Vulkan(install) => work.push_str(&format!(
                r#"        clip = core.rife.RIFE(clip, model_path={model}, fps_num=target.numerator, fps_den=target.denominator, sc=True)
        rate = target
"#,
                model = python_string(&install.models.join(generation.model.folder())),
            )),
            Networks::Mlrt(_) => work.push_str(&format!(
                r#"        multi = target / source
        # A whole multiple runs faster in vsmlrt; one within a percent is
        # taken, and mpv's display sync absorbs the difference.
        if abs(multi - round(multi)) < multi / 100:
            multi = Fraction(round(multi))
        align = {align}
        pad_w, pad_h = -clip.width % align, -clip.height % align
        padded = core.std.AddBorders(clip, right=pad_w, bottom=pad_h) if pad_w or pad_h else clip
        out = vsmlrt.RIFE(padded, multi=multi, model=vsmlrt.RIFEModel.{model}, backend=backend, video_player=True)
        clip = core.std.Crop(out, right=pad_w, bottom=pad_h) if pad_w or pad_h else out
        rate = source * multi
"#,
                align = generation.model.mlrt_alignment(),
                model = generation.model.mlrt_name(),
            )),
        }
        }

        // Doubled after the frames are made, not before: RIFE then draws on a
        // quarter of the pixels, and the network doubles the made frames as
        // well as the drawn ones. Twice as fast as the other way round — on a
        // 4070 Ti SUPER, 720p doubled and at ×2 goes from 0.65 of the episode's
        // pace to 1.46.
        if upscale {
            work.push_str(&match upscaler {
            Upscaler::RealEsrgan => "    if upscale:\n        clip = vsmlrt.RealESRGAN(clip, model=vsmlrt.RealESRGANv2Model.animevideo_xsx2, backend=backend)\n".to_owned(),
            // The SPAN networks take and give half floats; the plugin
            // checks the clip's format against the engine's, so the
            // conversion is the script's to make. The resize at the end
            // brings either precision back to the source's.
            Upscaler::Light(network) | Upscaler::Balanced(network) => format!(
                "    if upscale:\n        clip = core.resize.Bilinear(clip, format=vs.RGBH)\n        clip = vsmlrt.inference(clip, network_path={}, backend=backend)\n",
                python_string(network)
            ),
        });
        }

        if target_height.is_some() {
            // The network has usually already reached the target size — a
            // doubled 1080p is 2160p — and resampling 2160p to 2160p is a full
            // pass over every frame for nothing. Only the format conversion is
            // owed then.
            work.push_str(
                "    if clip.width == target_width and clip.height == target_height:\n        clip = core.resize.Bilinear(clip, format=original, matrix_s=matrix)\n    else:\n        clip = core.resize.Spline36(clip, width=target_width, height=target_height, format=original, matrix_s=matrix)\n",
            );
        } else {
            work.push_str(
                "    clip = core.resize.Bilinear(clip, format=original, matrix_s=matrix)\n",
            );
        }

        // Playback with only the doubling network, and a source taller than
        // it takes: skip the conversion and hand the frame on as it came.
        if enhancement.frames.is_none() && offline.is_none() {
            body.push_str("    if upscale:\n");
            for line in work.lines() {
                body.push_str("    ");
                body.push_str(line);
                body.push('\n');
            }
            body.push_str("    else:\n        clip = video_in\n");
        } else {
            body.push_str(&work);
        }
    }
    if let Some(job) = offline {
        body.push_str(&format!(
            "    with open({}, \"w\", encoding=\"utf-8\") as f:\n        f.write(str(float(rate)))\n",
            python_string(job.rate_file)
        ));
    }
    body.push_str(
        r#"    clip = core.std.AssumeFPS(clip, fpsnum=rate.numerator, fpsden=rate.denominator)
    clip.set_output()
"#,
    );

    format!(
        r#"# Written by AniRust for mpv's VapourSynth filter. Regenerated each time.
from fractions import Fraction
import ctypes
import os
import sys
import traceback
import vapoursynth as vs

core = vs.core


def on_windows_path(dirs):
    """Puts a vendor runtime where the plugins' delay-loading finds it.

    vs-mlrt's plugins look for the runtime beside themselves first, then let
    Windows search for it — and Windows searches the process's PATH, which
    is read at the moment of loading. add_dll_directory is not enough: the
    plain LoadLibrary the plugins fall back to does not consult it."""
    dirs = [d for d in dirs if os.path.isdir(d)]
    for d in dirs:
        os.add_dll_directory(d)
    os.environ["PATH"] = os.pathsep.join(dirs + [os.environ.get("PATH", "")])


def mark_scene_changes(clip):
    """Keep the original across cuts and held drawings, on both RIFE backends."""
    matrix = "709" if clip.height >= 600 else "170m"
    # Measure the picture in RGB at a quarter size, where a cut or a held
    # drawing shows. Converting here, while the picture is still a picture,
    # keeps the measurement in full range: converting the *difference* as if
    # it were limited-range YUV reads its zeros as below black and flags
    # almost every frame.
    small = core.resize.Bilinear(
        clip,
        width=max(clip.width // 4, 16),
        height=max(clip.height // 4, 9),
        format=vs.RGBS,
        matrix_in_s=matrix,
    )
    diff = core.std.Expr([small, small[1:] + small[-1]], "x y - abs")
    # Take the difference in RGB before reducing to gray, so changes in
    # colour alone also count.
    regions = core.resize.Bilinear(diff, width=16, height=9, format=vs.GRAYS, matrix_s="709")
    stats = core.std.PlaneStats(regions)

    def mark(n, f):
        out = f[0].copy()
        average = f[1].props["PlaneStatsAverage"]
        peak = f[1].props["PlaneStatsMax"]
        out.props["_SceneChangeNext"] = int(
            out.props.get("_SceneChangeNext", False)
            # A cut: far more change than motion. The peak alone is not used:
            # one moving edge lifts it on almost every frame, which used to
            # bypass RIFE for most of an episode.
            or average > 0.12
            # A held drawing: practically the same picture, where passing the
            # original through is what RIFE would make anyway.
            or (average < 0.0001 and peak < 0.001)
        )
        return out

    return core.std.ModifyFrame(clip, [clip, stats], mark)


try:
{body}except Exception:
    with open({error_file}, "w", encoding="utf-8") as f:
        f.write(traceback.format_exc())
    raise
"#,
        error_file = python_string(error_file),
    )
}

/// A path as a Python string literal: raw strings cannot end in a backslash
/// and paths may hold quotes, so it is escaped instead.
fn python_string(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Where the script and its error note go.
#[must_use]
pub fn work_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("anirust")
}

/// Where the script and its error note go: [`work_dir`], unless
/// `ANIRUST_SCRIPT_DIR` names another. The machine test runs in a process of
/// its own and gives it one, so its scripts never overwrite the player's.
/// Engines and models stay in [`work_dir`], shared, so what the test builds
/// the player finds.
#[must_use]
pub fn script_dir() -> PathBuf {
    std::env::var_os("ANIRUST_SCRIPT_DIR").map_or_else(work_dir, PathBuf::from)
}

/// The note a failed script left, if it left one.
#[must_use]
pub fn last_error() -> Option<String> {
    std::fs::read_to_string(script_dir().join("rife-error.txt"))
        .ok()
        .filter(|text| !text.trim().is_empty())
}

/// Points libmpv at the VapourSynth the Windows package carries
/// (packaging/windows/fetch-vapoursynth.sh), in `vapoursynth` beside the
/// program.
///
/// mpv on Windows looks for VSScript.dll in two places only: the path in
/// `VSSCRIPT_PATH`, or the current folder — not where VapourSynth's installer
/// puts it, nor anywhere on PATH. So without this, frame generation and the
/// neural networks never start on Windows, VapourSynth installed or not. A
/// `VSSCRIPT_PATH` that names a file is someone's choice and is left alone.
///
/// Its Python is loaded here too, by its full path. That Python is two
/// libraries, python3.dll, which VapourSynth opens, forwarding every call to
/// python313.dll; Windows looks for the second by name, beside the program
/// and on the system's paths, never beside the first, and VapourSynth fails
/// on its first call into Python. Already loaded, the second is found by
/// name. The folder goes first on PATH as well, for the runtime libraries
/// Python's own modules load.
///
/// mpv copies the environment the first time it reads it, so this must run
/// before mpv is created.
pub fn point_at_bundled_vapoursynth() {
    #[cfg(windows)]
    {
        let chosen =
            std::env::var_os("VSSCRIPT_PATH").is_some_and(|path| Path::new(&path).is_file());
        if chosen {
            return;
        }
        let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("vapoursynth")))
            .filter(|dir| dir.join("VSScript.dll").is_file())
        else {
            return;
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(dir.clone()).chain(std::env::split_paths(&path)))
                .ok();
        // SAFETY: on Windows the environment is the system's, kept behind
        // its own lock, so writing it while other threads may read it is
        // sound; the unsafety std warns of is POSIX's getenv.
        unsafe {
            std::env::set_var("VSSCRIPT_PATH", dir.join("VSScript.dll"));
            if let Some(path) = path {
                std::env::set_var("PATH", path);
            }
        }
        let python = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                name.starts_with("python3") && name.ends_with(".dll") && name != "python3.dll"
            });
        match python.map(|entry| entry.path()) {
            // SAFETY: Python's library runs nothing when loaded but the C
            // runtime's start-up; it stays loaded for the life of the process.
            Some(python) => match unsafe { libloading::Library::new(&python) } {
                Ok(library) => std::mem::forget(library),
                Err(error) => {
                    tracing::warn!(%error, path = %python.display(), "the package's Python did not load");
                }
            },
            None => tracing::warn!(dir = %dir.display(), "no Python in the package's VapourSynth"),
        }
        tracing::info!(dir = %dir.display(), "VapourSynth from the package");
    }
}

/// Makes sure VapourSynth can be started from inside another program.
///
/// Since R73 VapourSynth needs to be told, once, which Python it belongs to:
/// `vapoursynth config` writes that down in
/// `~/.config/vapoursynth/vapoursynth.toml`, and without it every script
/// fails. When the file is missing this runs that command, which is what
/// VapourSynth's own instructions ask for. On Windows the package's own
/// VapourSynth finds its Python beside itself ([`point_at_bundled_vapoursynth`]),
/// so there is nothing to do there.
pub fn prepare_vapoursynth() {
    if cfg!(windows) {
        return;
    }
    let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".config")))
        .map(|dir| dir.join("vapoursynth").join("vapoursynth.toml"))
    else {
        return;
    };
    if config.is_file() {
        return;
    }
    match std::process::Command::new("python3")
        .args(["-m", "vapoursynth", "config"])
        .output()
    {
        Ok(output) if output.status.success() => {
            tracing::info!(path = %config.display(), "VapourSynth configured");
        }
        Ok(output) => tracing::warn!(
            stderr = %String::from_utf8_lossy(&output.stderr),
            "VapourSynth could not be configured"
        ),
        Err(error) => tracing::warn!(%error, "python3 did not run; is VapourSynth installed?"),
    }
}

/// The hardware decoders in `list`, each in its copy-back form.
///
/// VapourSynth works on frames in memory, so while it runs the decoder has to
/// hand frames back rather than keep them on the GPU. "no" stays "no".
#[must_use]
pub fn copy_back(list: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let copied = if entry == "no" || entry == "auto-copy" || entry.ends_with("-copy") {
            entry.to_owned()
        } else if entry == "auto" || entry == "yes" {
            "auto-copy".to_owned()
        } else {
            format!("{entry}-copy")
        };
        if !out.contains(&copied) {
            out.push(copied);
        }
    }
    out.join(",")
}

/// An mpv option value holding any text: `%length%text`, so that colons,
/// commas and equals signs in a path are not read as separators.
#[must_use]
pub fn mpv_quoted(text: &str) -> String {
    format!("%{}%{text}", text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_read_by_major_and_minor() {
        assert_eq!(version_pair("1.3.0.35"), Some((1, 3)));
        assert_eq!(version_pair("1.7.1"), Some((1, 7)));
        assert_eq!(version_pair("2024.6.0"), Some((2024, 6)));
        assert_eq!(version_pair("nonsense"), None);
    }

    #[test]
    fn a_tensorrt_runtime_from_another_line_is_rejected() {
        let Some((supported, _)) = Backend::TensorRt.runtime_download() else {
            return;
        };
        let (major, minor) = version_pair(supported).expect("a numeric pin");
        let dir =
            std::env::temp_dir().join(format!("anirust-runtime-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temp dir");

        std::fs::write(
            dir.join(".anirust-version"),
            format!("{major}.{}.0", minor + 1),
        )
        .expect("a marker");
        assert!(!Backend::TensorRt.runtime_supported(&dir));

        std::fs::write(dir.join(".anirust-version"), supported).expect("the pin");
        assert!(Backend::TensorRt.runtime_supported(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn vulkan() -> RifeInstall {
        RifeInstall {
            plugin: PathBuf::from("/opt/rife/librife.so"),
            models: PathBuf::from("/opt/rife/models"),
        }
    }

    fn tensorrt() -> Mlrt {
        Mlrt {
            backend: Backend::TensorRt,
            dir: PathBuf::from("/opt/mlrt"),
            runtime: PathBuf::from("/home/u/.local/share/anirust/tensorrt-rtx"),
        }
    }

    fn generation(rate: TargetRate, model: RifeModel) -> Enhancement {
        Enhancement {
            frames: Some(FrameGeneration {
                rate,
                model,
                max_height: 720,
            }),
            upscale: false,
            ..Enhancement::default()
        }
    }

    #[test]
    fn decoders_are_turned_into_their_copy_back_forms_once() {
        assert_eq!(
            copy_back("nvdec,vaapi,vulkan,nvdec-copy,vaapi-copy"),
            "nvdec-copy,vaapi-copy,vulkan-copy"
        );
        assert_eq!(copy_back("no"), "no");
        assert_eq!(copy_back("auto"), "auto-copy");
        assert_eq!(
            copy_back("d3d11va,nvdec,d3d11va-copy,dxva2-copy"),
            "d3d11va-copy,nvdec-copy,dxva2-copy"
        );
    }

    #[test]
    fn a_quoted_value_counts_bytes_not_characters() {
        assert_eq!(mpv_quoted("C:\\a,b"), "%6%C:\\a,b");
        assert_eq!(mpv_quoted("кэш"), "%6%кэш");
    }

    #[test]
    fn paths_become_python_strings_whatever_they_hold() {
        assert_eq!(
            python_string(Path::new("C:\\Users\\a \"b\"\\")),
            "\"C:\\\\Users\\\\a \\\"b\\\"\\\\\""
        );
    }

    #[test]
    fn the_vulkan_script_names_the_model_rate_and_height() {
        let install = vulkan();
        let enhancement = generation(TargetRate::Display, RifeModel::Quality);
        let script = script(
            Networks::Vulkan(&install),
            enhancement,
            None,
            Path::new("/tmp/err.txt"),
        );
        assert!(script.contains("\"/opt/rife/models/rife-v4.26_ensembleFalse\""));
        assert!(script.contains("display_fps"));
        assert!(script.contains("max_height = 720"));
        assert!(script.contains("core.std.LoadPlugin(\"/opt/rife/librife.so\")"));
        // Marked on the decoded picture, converted after, interpolated last:
        // the copy that hangs the property is on the smaller frame.
        let marked = script
            .find("clip = mark_scene_changes(clip)")
            .expect("marking");
        let converted = script
            .find("if max_height and not upscale and clip.height > max_height:")
            .expect("the float conversion");
        let rife = script.find("core.rife.RIFE").expect("frame generation");
        assert!(marked < converted && converted < rife);
        let told = super::script(
            Networks::Vulkan(&install),
            enhancement,
            Some(179.999),
            Path::new("/tmp/err.txt"),
        );
        assert!(told.contains("target = Fraction(179.999).limit_denominator(1001)"));
    }

    #[test]
    fn the_tensorrt_script_loads_the_runtime_then_vsmlrt() {
        let trt = tensorrt();
        let script = script(
            Networks::Mlrt(&trt),
            generation(TargetRate::Sixty, RifeModel::Fast),
            None,
            Path::new("/tmp/err.txt"),
        );
        let preload = script
            .find("ctypes.CDLL")
            .expect("the runtime is preloaded");
        let plugin = script.find("core.std.LoadPlugin").expect("the plugin");
        let import = script.find("import vsmlrt").expect("vsmlrt");
        assert!(preload < plugin && plugin < import);
        assert!(script.contains("RIFEModel.v4_25_lite"));
        assert!(script.contains("align = 128"));
        assert!(script.contains("video_player=True"));
        let marked = script
            .find("clip = mark_scene_changes(clip)")
            .expect("marking");
        let converted = script
            .find("if max_height and not upscale and clip.height > max_height:")
            .expect("the float conversion");
        let rife = script.find("vsmlrt.RIFE(").expect("frame generation");
        assert!(marked < converted && converted < rife);
        assert!(!script.contains("RealESRGAN("));
    }

    #[test]
    fn upscaling_runs_after_the_frames_and_keeps_the_picture_large() {
        let trt = tensorrt();
        let mut enhancement = generation(TargetRate::Sixty, RifeModel::Quality);
        enhancement.upscale = true;
        let script = script_with(
            Networks::Mlrt(&trt),
            enhancement,
            None,
            Path::new("/tmp/err.txt"),
            Upscaler::RealEsrgan,
            NEURAL_UPSCALE_MAX_HEIGHT,
        );
        let upscale = script.find("vsmlrt.RealESRGAN(").expect("upscaling");
        let rife = script.find("vsmlrt.RIFE(").expect("frame generation");
        assert!(rife < upscale);
        // Only sources it can double in time, which then keep their size.
        assert!(script.contains("upscale = True and clip.height <= 720"));
        assert!(script.contains("if max_height and not upscale and clip.height > max_height:"));
    }

    /// The script is generated Python, and a syntax error in it leaves the
    /// player with no filters at all — the failure mpv reports is a Python
    /// traceback, hours into a job if nothing checks earlier. Compiled here
    /// with whatever python3 the machine has; skipped where there is none.
    #[test]
    fn the_generated_script_is_valid_python() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let trt = tensorrt();
        let mut enhancement = generation(TargetRate::Sixty, RifeModel::Quality);
        enhancement.upscale = true;
        let rate = Path::new("/tmp/rate.txt");
        let script = script_with_options(
            Some(Networks::Mlrt(&trt)),
            enhancement,
            Some(144.0),
            Path::new("/tmp/err.txt"),
            Upscaler::Light(Path::new("/tmp/span.onnx")),
            1080,
            Some(OfflineScript {
                streams: 8,
                target_height: Some(2160),
                rate_file: rate,
            }),
        );
        let path = std::env::temp_dir().join(format!("anirust-script-{}.py", std::process::id()));
        std::fs::write(&path, script).unwrap();
        let compiled = std::process::Command::new("python3")
            .args(["-m", "py_compile"])
            .arg(&path)
            .output()
            .expect("python3 runs");
        let _ = std::fs::remove_file(&path);
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
    }

    #[test]
    fn the_light_network_runs_from_where_it_was_fetched() {
        let trt = tensorrt();
        let script = script_with(
            Networks::Mlrt(&trt),
            Enhancement {
                frames: None,
                upscale: true,
                ..Enhancement::default()
            },
            None,
            Path::new("/tmp/err.txt"),
            Upscaler::Light(Path::new("/data/models/light.onnx")),
            light_upscale::MAX_HEIGHT,
        );
        assert!(script.contains("format=vs.RGBH"));
        assert!(script.contains("vsmlrt.inference(clip, network_path=\"/data/models/light.onnx\""));
        assert!(script.contains("upscale = True and clip.height <= 1080"));
        assert!(script.contains("else:\n        clip = video_in"));
        assert!(!script.contains("RealESRGAN("));
    }

    #[test]
    fn the_offline_network_is_run_the_same_way() {
        let trt = tensorrt();
        let script = script_with(
            Networks::Mlrt(&trt),
            Enhancement {
                frames: None,
                upscale: true,
                ..Enhancement::default()
            },
            None,
            Path::new("/tmp/err.txt"),
            Upscaler::Balanced(Path::new("/data/models/balanced.onnx")),
            light_upscale::MAX_HEIGHT,
        );
        assert!(script.contains("format=vs.RGBH"));
        assert!(script.contains("network_path=\"/data/models/balanced.onnx\""));
        assert!(!script.contains("RealESRGAN("));
    }

    #[test]
    fn vulkan_has_no_upscaling_to_offer() {
        let install = vulkan();
        let script = script(
            Networks::Vulkan(&install),
            Enhancement {
                frames: None,
                upscale: true,
                ..Enhancement::default()
            },
            None,
            Path::new("/tmp/err.txt"),
        );
        assert!(!script.contains("RealESRGAN"));
    }

    #[test]
    fn each_backend_loads_its_own_plugin_and_runtime() {
        for (backend, namespace, marker) in [
            (Backend::TensorRt, "trt_rtx", "Backend.TRT_RTX("),
            (Backend::OpenVino, "ov", "Backend.OV_GPU("),
            (Backend::MigraphX, "migx", "Backend.MIGX("),
        ] {
            let mlrt = Mlrt {
                backend,
                dir: PathBuf::from("/opt/mlrt"),
                runtime: PathBuf::from("/opt/runtime"),
            };
            let script = script(
                Networks::Mlrt(&mlrt),
                generation(TargetRate::Sixty, RifeModel::Quality),
                None,
                Path::new("/tmp/err.txt"),
            );
            assert!(script.contains(&format!("hasattr(core, \"{namespace}\")")));
            assert!(script.contains(backend.plugin()));
            assert!(script.contains(marker));
            assert!(script.contains("vsmlrt.models_path"));
        }
    }

    #[test]
    fn the_scene_marker_measures_full_range_and_cuts_by_the_average() {
        let trt = tensorrt();
        let script = script(
            Networks::Mlrt(&trt),
            generation(TargetRate::Sixty, RifeModel::Quality),
            None,
            Path::new("/tmp/err.txt"),
        );
        // The difference is measured in RGBS, where zero really is zero; the
        // old YUV-to-gray conversion made almost every frame look like a cut.
        assert!(script.contains("format=vs.RGBS,\n        matrix_in_s=matrix"));
        assert!(script.contains("or average > 0.12"));
        assert!(script.contains("or (average < 0.0001 and peak < 0.001)"));
        assert!(!script.contains("or peak > 0.18"));
    }

    #[test]
    fn tensorrt_live_scripts_use_four_streams() {
        let trt = tensorrt();
        let script = script(
            Networks::Mlrt(&trt),
            generation(TargetRate::Sixty, RifeModel::Fast),
            None,
            Path::new("/tmp/err.txt"),
        );
        assert!(script.contains("num_streams=4,"));
    }

    #[test]
    fn automatic_upscaling_is_the_default() {
        assert_eq!(UpscaleNetwork::default(), UpscaleNetwork::Auto);
        assert_eq!(UpscaleNetwork::at(2), UpscaleNetwork::Auto);
        // An out-of-range saved position falls back to the same default.
        assert_eq!(UpscaleNetwork::at(99), UpscaleNetwork::Auto);
    }

    #[test]
    fn an_incomplete_install_is_not_found() {
        assert!(RifeInstall::in_dir(Path::new("/nonexistent-rife")).is_none());
        for backend in Backend::ALL {
            assert!(!backend.is_runtime(Path::new("/nonexistent-runtime")));
        }
    }
}
