// SPDX-License-Identifier: GPL-3.0-or-later

//! Desktop reduced motion, with an in-app override for desktops without a setting.

use i_slint_core::{MotionPreference, window::WindowInner};
use slint::ComponentHandle;

use crate::MainWindow;

pub fn apply(window: &MainWindow) {
    let preference = if window.get_reduced_motion() {
        MotionPreference::Reduced
    } else {
        MotionPreference::NoPreference
    };
    // The backend setting covers widgets and inertial scrolling, not just
    // animations declared by AniRust. Keep this in step with the Slint version.
    let context = WindowInner::from_pub(window.window()).context();
    if context.motion_preference() != preference {
        context.set_motion_preference(preference);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn set_system(window: &MainWindow, reduced: bool) {
    window.set_system_reduced_motion(reduced);
    apply(window);
}

#[cfg(target_os = "linux")]
pub fn watch(window: &MainWindow) {
    let weak = window.as_weak();
    crate::tasks::background(async move {
        if let Err(error) = portal::watch(weak).await {
            tracing::debug!(%error, "the desktop motion preference could not be read");
        }
    });
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn watch(window: &MainWindow) {
    set_system(window, native_reduced_motion());
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn watch(_window: &MainWindow) {}

#[cfg(target_os = "macos")]
fn native_reduced_motion() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(target_os = "windows")]
fn native_reduced_motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    let mut enabled = windows::core::BOOL::from(true);
    // SAFETY: this read-only action writes one BOOL to the supplied pointer.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::from_mut(&mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_ok() && !enabled.as_bool()
}

#[cfg(target_os = "linux")]
mod portal {
    use std::collections::HashMap;

    use futures::StreamExt;
    use zbus::zvariant::OwnedValue;

    use super::{MainWindow, set_system};

    const APPEARANCE: &str = "org.freedesktop.appearance";
    const GNOME_A11Y: &str = "org.gnome.desktop.a11y.interface";
    const GNOME_INTERFACE: &str = "org.gnome.desktop.interface";
    const KDE: &str = "org.kde.kdeglobals.KDE";
    const NAMESPACES: &[&str] = &[APPEARANCE, GNOME_A11Y, GNOME_INTERFACE, KDE];
    type Settings = HashMap<String, HashMap<String, OwnedValue>>;

    #[zbus::proxy(
        interface = "org.freedesktop.portal.Settings",
        default_service = "org.freedesktop.portal.Desktop",
        default_path = "/org/freedesktop/portal/desktop"
    )]
    trait SettingsPortal {
        fn read_all(&self, namespaces: &[&str]) -> zbus::Result<Settings>;

        #[zbus(signal)]
        fn setting_changed(
            &self,
            namespace: &str,
            key: &str,
            value: OwnedValue,
        ) -> zbus::Result<()>;
    }

    fn reduced_motion(settings: &Settings) -> bool {
        let value = |namespace, key| settings.get(namespace)?.get(key);
        if let Some(preference) =
            value(APPEARANCE, "reduced-motion").and_then(|value| u32::try_from(value).ok())
        {
            return preference == 1;
        }
        value(GNOME_A11Y, "reduced-motion").and_then(|value| bool::try_from(value).ok())
            == Some(true)
            || value(GNOME_INTERFACE, "enable-animations")
                .and_then(|value| bool::try_from(value).ok())
                == Some(false)
            || value(KDE, "AnimationDurationFactor").and_then(|value| f64::try_from(value).ok())
                == Some(0.0)
    }

    pub async fn watch(weak: slint::Weak<MainWindow>) -> zbus::Result<()> {
        let connection = zbus::Connection::session().await?;
        let settings = SettingsPortalProxy::new(&connection).await?;
        let mut changes = settings.receive_setting_changed().await?;
        loop {
            let reduced = reduced_motion(&settings.read_all(NAMESPACES).await?);
            if weak
                .upgrade_in_event_loop(move |window| set_system(&window, reduced))
                .is_err()
            {
                return Ok(());
            }
            loop {
                let Some(change) = changes.next().await else {
                    return Ok(());
                };
                if change.args().is_ok_and(|args| {
                    matches!(
                        (args.namespace, args.key),
                        (APPEARANCE | GNOME_A11Y, "reduced-motion")
                            | (GNOME_INTERFACE, "enable-animations")
                            | (KDE, "AnimationDurationFactor")
                    )
                }) {
                    break;
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn standard_portal_value_takes_precedence_over_desktop_keys() {
            let mut settings = Settings::from([(
                GNOME_INTERFACE.into(),
                HashMap::from([("enable-animations".into(), OwnedValue::from(false))]),
            )]);
            assert!(reduced_motion(&settings));
            settings.insert(
                APPEARANCE.into(),
                HashMap::from([("reduced-motion".into(), OwnedValue::from(0u32))]),
            );
            assert!(!reduced_motion(&settings));
            settings.insert(
                APPEARANCE.into(),
                HashMap::from([("reduced-motion".into(), OwnedValue::from(1u32))]),
            );
            assert!(reduced_motion(&settings));
        }

        #[test]
        fn missing_or_unknown_setting_leaves_animations_on() {
            assert!(!reduced_motion(&Settings::new()));
            let settings = Settings::from([(
                APPEARANCE.into(),
                HashMap::from([("reduced-motion".into(), OwnedValue::from(99u32))]),
            )]);
            assert!(!reduced_motion(&settings));
        }
    }
}
