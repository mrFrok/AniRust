// SPDX-License-Identifier: GPL-3.0-or-later

//! The program's name and picture where the desktop shows them.
//!
//! On Linux a window manager finds a window's icon through its application id:
//! the id names a `.desktop` file, and the file names the icon. A package
//! installs both; a program run straight from an unpacked archive has
//! neither, and shows in the task bar as a blank. So when the desktop does
//! not already know the program, the two files are written into the user's
//! own data directory — the place the freedesktop specification gives for
//! exactly this — pointing at wherever the program was started from.

/// The id the window carries, and the name of the files that describe it.
pub const APP_ID: &str = "io.github.mrfrok.AniRust";

#[cfg(all(unix, not(target_os = "macos")))]
const DESKTOP_ENTRY: &str = include_str!("../../packaging/linux/io.github.mrfrok.AniRust.desktop");
#[cfg(all(unix, not(target_os = "macos")))]
const ICON: &str = include_str!("../../packaging/icons/anirust.svg");

/// Keep the same video surface and decoder when moving to the floating player.
pub fn wire_picture_in_picture(window: &crate::MainWindow) {
    use slint::ComponentHandle;
    let weak = window.as_weak();
    let saved = std::cell::Cell::new(None);
    window.on_toggle_pip(move || {
        let Some(ui) = weak.upgrade() else { return };
        let window = ui.window();
        if let Some((size, maximized)) = saved.take() {
            ui.set_pip(false);
            window.set_size(size);
            if maximized {
                window.set_maximized(true);
            }
        } else if ui.get_playing() && !ui.get_fullscreen() {
            saved.set(Some((window.size(), window.is_maximized())));
            ui.set_player_sheet(Default::default());
            ui.set_pip(true);
            if ui.get_paused() {
                ui.invoke_toggle_pause();
            }
            window.set_maximized(false);
            // Apply the compact minimum size before asking for a smaller window.
            let weak = weak.clone();
            slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                if let Some(ui) = weak.upgrade()
                    && ui.get_pip()
                {
                    ui.window().set_size(slint::LogicalSize::new(512., 288.));
                }
            });
        }
    });
}

/// Tells the windowing system who this is. Must come before the window.
pub fn identify() {
    if let Err(error) = slint::BackendSelector::new().select() {
        tracing::debug!(%error, "the platform was not brought up early");
    }
    if let Err(error) = slint::set_xdg_app_id(APP_ID) {
        tracing::debug!(%error, "the application id was not set");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Err(error) = integrate() {
        tracing::debug!(%error, "the desktop entry was not written");
    }
}

/// Writes the desktop entry and icon into the user's data directory, unless
/// a package has put them in the system's.
#[cfg(all(unix, not(target_os = "macos")))]
fn integrate() -> std::io::Result<()> {
    let installed = ["/usr/share", "/usr/local/share"].iter().any(|root| {
        std::path::Path::new(root)
            .join("applications")
            .join(format!("{APP_ID}.desktop"))
            .exists()
    });
    // Flatpak installs its own entry, under the app's id, and the sandbox
    // could not write the host's anyway.
    if installed || std::env::var_os("FLATPAK_ID").is_some() {
        return Ok(());
    }
    let Some(data) = dirs::data_dir() else {
        return Ok(());
    };
    // An AppImage runs from a mount that moves every start; the entry should
    // run the AppImage file itself, which the runtime names in $APPIMAGE. The
    // Linux archive starts the program through a launcher that picks the
    // right libmpv; the entry should go through that. Otherwise the entry
    // runs this very file, wherever it was unpacked to.
    let exe = ["APPIMAGE", "ANIRUST_LAUNCHER"]
        .iter()
        .filter_map(std::env::var_os)
        .map(std::path::PathBuf::from)
        .find(|path| path.is_file())
        .map_or_else(std::env::current_exe, Ok)?;

    let entry = DESKTOP_ENTRY.replace("Exec=anirust %u", &format!("Exec=\"{}\" %u", exe.display()));
    let entry_path = data.join("applications").join(format!("{APP_ID}.desktop"));
    let icon_path = data
        .join("icons/hicolor/scalable/apps")
        .join(format!("{APP_ID}.svg"));

    write_if_changed(&entry_path, &entry)?;
    write_if_changed(&icon_path, ICON)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn write_if_changed(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|now| now == contents) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, contents)
}

/// Opens a folder of ours in the desktop's file manager.
///
/// The path goes to the platform's opener as a single argument, never
/// through a shell. Only for folders this program made — the screenshots,
/// the subtitle fonts — never a path someone else supplied.
pub fn open_folder(path: &std::path::Path) {
    #[cfg(target_os = "linux")]
    let opened = std::process::Command::new("xdg-open").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let opened = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let opened = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let opened: std::io::Result<std::process::Child> = Err(std::io::Error::other(
        "no file manager opener on this platform",
    ));

    if let Err(error) = opened {
        tracing::warn!(%error, path = %path.display(), "the folder could not be opened");
    }
}

/// The refresh rate of the monitor the window is on, in frames a second.
///
/// mpv cannot see it through the render API, so without this it assumes
/// nothing — frame generation "at the screen's rate" falls back to 60 on a
/// 180 Hz monitor, and interpolation has no display to resample to. Asked of
/// winit, which knows it on every platform; `None` before the window exists
/// or where the system will not say.
pub fn refresh_rate(window: &slint::Window) -> Option<f64> {
    use slint::winit_030::WinitWindowAccessor;

    window
        .with_winit_window(|window| {
            window
                .current_monitor()
                .and_then(|monitor| monitor.refresh_rate_millihertz())
        })
        .flatten()
        .map(|millihertz| f64::from(millihertz) / 1000.0)
        .filter(|fps| *fps > 1.0)
}

/// Apply native settings before drawing, once the window and its DPI exist.
pub fn watch_window(window: &crate::MainWindow, multiplier: impl Fn() -> f32 + 'static) {
    use slint::ComponentHandle;
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

    #[cfg(target_os = "linux")]
    let mut glass = watch_glass(window);
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let weak = window.as_weak();
    let mut pending = true;
    window.window().on_winit_window_event(move |window, event| {
        match event {
            WindowEvent::ScaleFactorChanged { .. } => {
                pending = true;
                window.with_winit_window(|native| native.request_redraw());
            }
            // A native DPI change can overwrite the Slint scale factor.
            WindowEvent::RedrawRequested if pending => {
                pending = false;
                apply_ui_scale(window, multiplier());
            }
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            WindowEvent::Focused(true) => {
                let weak = weak.clone();
                // Run after Slint has processed the focus event and its own
                // platform settings, so the app override also takes effect.
                slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                    if let Some(window) = weak.upgrade() {
                        crate::motion::watch(&window);
                    }
                });
            }
            _ => {}
        }
        #[cfg(target_os = "linux")]
        glass(event);
        EventResult::Propagate
    });
}

#[cfg(target_os = "linux")]
fn watch_glass(
    window: &crate::MainWindow,
) -> impl FnMut(&slint::winit_030::winit::event::WindowEvent) + 'static {
    use futures::FutureExt;
    use slint::ComponentHandle;
    use slint::winit_030::{WinitWindowAccessor, winit::event::WindowEvent};

    use crate::{Appearance, window_glass::Glass};

    let weak = window.as_weak();
    let mut glass = None;
    let mut probed = false;
    let mut blur_on = false;
    move |event| {
        match event {
            WindowEvent::CloseRequested => {
                // Release the native Wayland window before Slint hides it.
                glass = None;
                probed = false;
                blur_on = false;
            }
            WindowEvent::RedrawRequested => {
                let Some(window) = weak.upgrade() else { return };
                let selected = window.get_appearance() == Appearance::Transparent;
                if selected && !probed {
                    let Some(Ok(native)) = window.window().winit_window().now_or_never() else {
                        return;
                    };
                    probed = true;
                    glass = Glass::new(native);
                    // Full transparency only where something blurs what is
                    // behind it: the interface would otherwise be white text
                    // on a sharp wallpaper. KWin says so through its protocol;
                    // Hyprland blurs translucent windows by itself, and says
                    // nothing through a protocol, so its session marker is the
                    // only signal there is.
                    let blurs = glass.as_ref().is_some_and(Glass::can_blur)
                        || std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();
                    window.set_native_glass(glass.is_some() && blurs);
                    window.set_glass_blur_available(glass.as_ref().is_some_and(Glass::can_blur));
                }
                let wanted = selected && window.get_compositor_blur();
                if wanted != blur_on
                    && let Some(glass) = &mut glass
                {
                    glass.set_blur(wanted);
                    blur_on = wanted;
                }
            }
            _ => {}
        }
    }
}

pub fn apply_ui_scale(window: &slint::Window, multiplier: f32) {
    use slint::platform::WindowEvent;
    use slint::winit_030::WinitWindowAccessor;

    let Some(native_scale) = window.with_winit_window(|native| native.scale_factor() as f32) else {
        return;
    };
    let base = std::env::var("SLINT_SCALE_FACTOR")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|scale| scale.is_finite() && *scale > 0.0)
        .unwrap_or(native_scale);
    let scale_factor = base * multiplier;
    if window.scale_factor() == scale_factor {
        return;
    }
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    // The backing surface keeps its physical size. Recalculate the logical
    // viewport so both drawing and input agree at the new scale.
    let size = window.size();
    if size.width > 0 && size.height > 0 {
        window.dispatch_event(WindowEvent::Resized {
            size: size.to_logical(scale_factor),
        });
    }
    tracing::debug!(scale_factor, multiplier, "applied interface scale");
}
