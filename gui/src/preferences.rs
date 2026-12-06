// SPDX-License-Identifier: GPL-3.0-or-later

//! What the viewer has chosen about the application itself.
//!
//! Preferences rather than settings: the player's overlay already has a
//! `Settings`, and that one is what its controls are set to right now, which
//! is a different thing from what this machine should remember.
//!
//! A preference is not data the application produced, so this goes to the
//! config directory rather than beside the watch positions in the data one.
//! It is read once at startup and written when something changes, which is
//! rarely — there is no reason for it to be anything cleverer than a file.
//!
//! Preferences that cannot be read are preferences at their defaults. An
//! application that refuses to start because it disagrees with a file about
//! what colour it should be has its priorities wrong.

use std::path::PathBuf;

use anirust_player::enhance::Profile;
use serde::{Deserialize, Serialize};

/// How the application should look.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Appearance {
    /// Whatever the desktop is set to. The default: the phone client follows
    /// the phone's own light or dark setting, and a desktop client should
    /// follow the desktop's.
    #[default]
    System,
    Light,
    /// A room being used to watch something is not a lit one.
    Dark,
    /// Dark, with the surfaces at true black — the pixels an OLED panel
    /// switches off rather than lights dimly.
    Amoled,
    Transparent,
}

impl Appearance {
    /// The order the interface offers them in.
    ///
    /// The interface hands back a position in this list rather than a name:
    /// the control it is chosen with is a row of segments, and a segment knows
    /// its index and nothing else.
    pub const ALL: [Self; 5] = [
        Self::System,
        Self::Light,
        Self::Dark,
        Self::Amoled,
        Self::Transparent,
    ];

    /// Where this one sits in that row.
    #[must_use]
    pub fn index(self) -> i32 {
        Self::ALL
            .iter()
            .position(|&value| value == self)
            .and_then(|at| i32::try_from(at).ok())
            .unwrap_or(0)
    }

    /// The one at that position, or the default for a position there is none.
    #[must_use]
    pub fn at(index: i32) -> Self {
        usize::try_from(index)
            .ok()
            .and_then(|at| Self::ALL.get(at).copied())
            .unwrap_or_default()
    }
}

/// The language of the interface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    /// The system's: Russian where it is Russian, English anywhere else.
    #[default]
    System,
    Russian,
    English,
}

impl Language {
    /// The order the interface offers them in, a row of segments like
    /// [`Appearance::ALL`].
    pub const ALL: [Self; 3] = [Self::System, Self::Russian, Self::English];

    #[must_use]
    pub fn index(self) -> i32 {
        Self::ALL
            .iter()
            .position(|&value| value == self)
            .and_then(|at| i32::try_from(at).ok())
            .unwrap_or(0)
    }

    #[must_use]
    pub fn at(index: i32) -> Self {
        usize::try_from(index)
            .ok()
            .and_then(|at| Self::ALL.get(at).copied())
            .unwrap_or_default()
    }
}

/// The accent colour, in the order its swatches are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Accent {
    #[default]
    Coral,
    Violet,
    Blue,
    Indigo,
    Teal,
    Green,
    Amber,
    Rose,
}

impl Accent {
    pub const ALL: [Self; 8] = [
        Self::Coral,
        Self::Violet,
        Self::Blue,
        Self::Indigo,
        Self::Teal,
        Self::Green,
        Self::Amber,
        Self::Rose,
    ];

    #[must_use]
    pub fn index(self) -> i32 {
        Self::ALL
            .iter()
            .position(|&value| value == self)
            .and_then(|at| i32::try_from(at).ok())
            .unwrap_or(0)
    }

    #[must_use]
    pub fn at(index: i32) -> Self {
        usize::try_from(index)
            .ok()
            .and_then(|at| Self::ALL.get(at).copied())
            .unwrap_or_default()
    }
}

/// Everything this machine remembers about how the application should behave.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub language: Language,
    pub appearance: Appearance,
    pub accent: Accent,
    /// Kept for older files; appearance now owns the glass effect.
    pub translucent: bool,
    /// Ask the compositor to blur behind the glass when it exposes that control.
    pub compositor_blur: bool,
    /// Asking GitHub for a newer release on start and once a day.
    pub check_updates: bool,
    /// Telling Discord what is playing. Off, nothing is sent at all.
    pub discord_presence: bool,
    pub player: PlayerPreferences,
    /// The machine test has been offered — taken, applied or turned down —
    /// so the next start does not offer it again.
    pub machine_tested: bool,
    /// Stable on-disk IDs, not positions in the profile picker.
    enhance_profile: usize,
    /// The interface's size, as a place in [`UI_SCALES`].
    pub ui_scale: usize,
    pub always_reduce_motion: bool,
    /// FNV-1a of `Engine:version` for the engine update the viewer put
    /// away; 0 until one is dismissed.
    pub dismissed_engine_update: u64,
    /// Bumped when a stored menu position gains an entry before another.
    /// Version 1 put 120 fps before the display rate; files without it are
    /// read as version 0 and moved along by [`Preferences::migrate`].
    #[serde(default)]
    pub version: u32,
}

/// The interface's sizes, S to XL, as multiples of the screen's own scale.
pub const UI_SCALES: [f32; 4] = [0.85, 1.0, 1.25, 1.5];

pub fn ui_scale_factor(index: usize) -> f32 {
    UI_SCALES[index.min(UI_SCALES.len() - 1)]
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            language: Language::default(),
            appearance: Appearance::default(),
            accent: Accent::default(),
            translucent: false,
            compositor_blur: true,
            check_updates: true,
            // A media client that hides what it is playing is the surprising
            // choice; it is a switch because watching anime is not something
            // everybody wants every friend to see.
            discord_presence: true,
            player: PlayerPreferences::default(),
            machine_tested: false,
            enhance_profile: 2,
            ui_scale: 1,
            always_reduce_motion: false,
            dismissed_engine_update: 0,
            version: 1,
        }
    }
}

impl Preferences {
    pub fn enhancement_profile(self) -> Profile {
        match self.enhance_profile {
            // Economy and Ultra used the light RIFE model; Balanced and High
            // used the full model.
            0 | 4 => Profile::Standard,
            3 => Profile::Maximum,
            _ => Profile::High,
        }
    }

    pub fn set_enhancement_profile(&mut self, profile: Profile) {
        self.enhance_profile = match profile {
            Profile::Standard => 0,
            Profile::High => 2,
            Profile::Maximum => 3,
        };
    }
}

/// The player as it was last set, to open the next run the same way.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlayerPreferences {
    /// Whether to keep the rest at all. Off, every run starts from the
    /// player's own defaults.
    pub remember: bool,
    pub speed: f64,
    pub volume: i64,
    /// Positions in the player's menus: the upscale mode and its quality.
    pub upscale_mode: usize,
    pub upscale_quality: usize,
    pub interpolation: bool,
    pub decoder: usize,
    /// Upscale to 4K whatever the window's size.
    pub force_4k: bool,
    /// Loudness evened out.
    pub normalize: bool,
    /// Position in the subtitle size menu.
    pub subtitle_scale: usize,
    /// The player's subtitle style over the styles ASS files bring.
    pub ass_override: bool,
    /// Position in the colour preset menu.
    pub picture: usize,
    /// Frame generation: 0 off, then ×2, 60, 120, the screen's rate.
    pub frame_rate: usize,
    /// Which RIFE network: 0 fast, 1 quality.
    pub rife_model: usize,
    /// The tallest source frame generation runs at, 0 to take the card's
    /// own. The adaptive watch lowers it to 720 before turning generation
    /// off.
    pub rife_height: u32,
    /// Lower the load by itself when frames start dropping.
    pub adaptive: bool,
    /// The engine for the networks: 0 Vulkan, 1 TensorRT.
    pub engine: usize,
    /// Real-ESRGAN doubling the picture first.
    pub neural_upscale: bool,
    /// Which network doubles the picture: 0 Real-ESRGAN, 1 AnimeJaNai,
    /// 2 automatic — measured once on this machine, Real-ESRGAN where it
    /// keeps up and AnimeJaNai otherwise.
    pub upscale_network: usize,
}

impl Default for PlayerPreferences {
    fn default() -> Self {
        Self {
            remember: true,
            speed: 1.0,
            volume: 100,
            upscale_mode: 0,
            upscale_quality: 1,
            interpolation: false,
            decoder: 0,
            force_4k: false,
            normalize: false,
            subtitle_scale: 1,
            ass_override: false,
            picture: 0,
            frame_rate: 0,
            rife_model: 0,
            rife_height: 0,
            adaptive: true,
            engine: 0,
            neural_upscale: false,
            upscale_network: 2,
        }
    }
}

impl PlayerPreferences {
    /// What a run starts with: these, or the defaults when not remembered.
    #[must_use]
    pub fn in_force(self) -> Self {
        if self.remember {
            Self {
                speed: self.speed.clamp(0.25, 4.0),
                volume: self.volume.clamp(0, 150),
                ..self
            }
        } else {
            Self {
                remember: false,
                ..Self::default()
            }
        }
    }
}

impl Preferences {
    /// Loads them, or starts from the defaults.
    #[must_use]
    pub fn load() -> Self {
        let Some(path) = Self::default_path() else {
            tracing::debug!("no config directory; preferences will not be kept");
            return Self::default();
        };

        let mut preferences = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
                tracing::warn!(%error, path = %path.display(), "ignoring unreadable preferences");
                Self::default()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "could not read the preferences");
                Self::default()
            }
        };
        preferences.migrate();
        preferences
    }

    /// Moves positions a newer menu put an entry in front of.
    fn migrate(&mut self) {
        if self.version >= 1 {
            return;
        }
        // Before 120 fps, 3 was the display rate and 4 half of it; both
        // moved one place along.
        self.player.frame_rate = match self.player.frame_rate {
            3 => 4,
            4 => 5,
            rate => rate,
        };
        self.version = 1;
    }

    /// Writes them out.
    pub fn save(self) {
        let Some(path) = Self::default_path() else {
            return;
        };

        if let Err(error) = write(&path, self) {
            tracing::warn!(%error, path = %path.display(), "could not save the preferences");
        }
    }

    fn default_path() -> Option<PathBuf> {
        Some(dirs::config_dir()?.join("anirust").join("settings.json"))
    }
}

fn write(path: &PathBuf, preferences: Preferences) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Through a temporary file, as the watch positions are: a half-written
    // file reads as corrupt on the next start, and starting with the defaults
    // is a worse answer than starting with what was chosen.
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(&preferences)?)?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_follows_the_desktop() {
        assert_eq!(Preferences::default().appearance, Appearance::System);
    }

    #[test]
    fn a_position_names_the_same_appearance_back() {
        for appearance in Appearance::ALL {
            assert_eq!(Appearance::at(appearance.index()), appearance);
        }
    }

    #[test]
    fn a_position_that_is_not_one_of_them_is_the_default() {
        assert_eq!(Appearance::at(-1), Appearance::default());
        assert_eq!(Appearance::at(99), Appearance::default());
    }

    #[test]
    fn preferences_survive_a_round_trip_through_the_file() {
        let written = serde_json::to_string(&Preferences {
            appearance: Appearance::Amoled,
            ui_scale: 3,
            ..Preferences::default()
        })
        .expect("preferences serialise");
        assert!(written.contains("amoled"), "{written}");

        let read: Preferences = serde_json::from_str(&written).expect("preferences parse");
        assert_eq!(read.appearance, Appearance::Amoled);
        assert_eq!(ui_scale_factor(read.ui_scale), 1.5);
    }

    #[test]
    fn glass_replaces_the_old_switch_without_changing_the_saved_theme() {
        let old: Preferences =
            serde_json::from_str(r#"{"appearance":"light","translucent":true}"#).unwrap();
        assert_eq!(old.appearance, Appearance::Light);
        assert!(old.translucent);
        assert!(old.compositor_blur);

        let written = serde_json::to_string(&Preferences {
            appearance: Appearance::Transparent,
            compositor_blur: false,
            ..old
        })
        .unwrap();
        let read: Preferences = serde_json::from_str(&written).unwrap();
        assert_eq!(read.appearance, Appearance::Transparent);
        assert!(!read.compositor_blur);
    }

    #[test]
    fn updates_are_checked_unless_switched_off() {
        assert!(Preferences::default().check_updates);
        let read: Preferences = serde_json::from_str(r#"{"appearance":"light"}"#).unwrap();
        assert!(read.check_updates);
        let read: Preferences = serde_json::from_str(r#"{"check_updates":false}"#).unwrap();
        assert!(!read.check_updates);
    }

    #[test]
    fn discord_presence_is_on_unless_switched_off() {
        assert!(Preferences::default().discord_presence);
        let read: Preferences = serde_json::from_str(r#"{"discord_presence":false}"#).unwrap();
        assert!(!read.discord_presence);
    }

    #[test]
    fn old_enhancement_profile_ids_still_select_a_quality() {
        for (id, profile) in [
            (0, Profile::Standard),
            (1, Profile::High),
            (2, Profile::High),
            (3, Profile::Maximum),
            (4, Profile::Standard),
            (99, Profile::High),
        ] {
            let mut prefs: Preferences =
                serde_json::from_str(&format!(r#"{{"enhance_profile":{id}}}"#)).unwrap();
            assert_eq!(prefs.enhancement_profile(), profile);
            prefs.set_enhancement_profile(profile);
            let written = serde_json::to_string(&prefs).unwrap();
            let read: Preferences = serde_json::from_str(&written).unwrap();
            assert_eq!(read.enhancement_profile(), profile);
        }
    }

    #[test]
    fn an_old_display_rate_moves_past_the_new_hundred_and_twenty() {
        for (old, new) in [(2, 2), (3, 4), (4, 5), (5, 5)] {
            let mut prefs: Preferences =
                serde_json::from_str(&format!(r#"{{"player":{{"frame_rate":{old}}}}}"#)).unwrap();
            assert_eq!(prefs.version, 0);
            prefs.migrate();
            assert_eq!(prefs.player.frame_rate, new);
            assert_eq!(prefs.version, 1);
        }
        // A file the current version wrote is left alone: 3 now means 120.
        let mut current = Preferences {
            version: 1,
            ..Preferences::default()
        };
        current.player.frame_rate = 3;
        current.migrate();
        assert_eq!(current.player.frame_rate, 3);
    }

    #[test]
    fn neural_upscaling_prefers_the_automatic_network_by_default() {
        // Real-ESRGAN below 720p, AnimeJaNai above it where it can run.
        assert_eq!(PlayerPreferences::default().upscale_network, 2);
    }

    #[test]
    fn the_language_is_the_systems_until_one_is_chosen() {
        assert_eq!(Preferences::default().language, Language::System);
        for language in Language::ALL {
            assert_eq!(Language::at(language.index()), language);
        }
        let read: Preferences = serde_json::from_str(r#"{"language":"english"}"#).unwrap();
        assert_eq!(read.language, Language::English);
    }

    #[test]
    fn a_file_missing_the_field_is_read_at_its_default() {
        let read: Preferences = serde_json::from_str("{}").expect("an empty object parses");
        assert_eq!(read.appearance, Appearance::default());
    }

    #[test]
    fn a_file_without_player_settings_remembers_by_default() {
        let read: Preferences = serde_json::from_str(r#"{"appearance":"light"}"#).unwrap();
        assert!(read.player.remember);
        assert!((read.player.speed - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn forgetting_starts_from_the_defaults() {
        let kept = PlayerPreferences {
            remember: false,
            speed: 2.0,
            volume: 40,
            ..PlayerPreferences::default()
        };
        let in_force = kept.in_force();
        assert!((in_force.speed - 1.0).abs() < f64::EPSILON);
        assert_eq!(in_force.volume, 100);
        assert!(!in_force.remember);
    }

    #[test]
    fn an_accent_names_the_same_place_back() {
        for accent in Accent::ALL {
            assert_eq!(Accent::at(accent.index()), accent);
        }
        assert_eq!(Accent::at(99), Accent::Coral);
    }
}
