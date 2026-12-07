// SPDX-License-Identifier: GPL-3.0-or-later

//! What the viewer asked for: a release, an episode and the track they chose.

use crate::types::EpisodeRange;

/// The language a subtitle track must be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleLanguage {
    Russian,
    English,
    Any,
}

impl SubtitleLanguage {
    #[must_use]
    pub fn matches(self, language: &str) -> bool {
        let language = language.trim().to_lowercase();
        match self {
            Self::Any => true,
            Self::Russian => matches!(
                language.as_str(),
                "ru" | "rus" | "russian" | "рус" | "русский" | "русские"
            ),
            Self::English => matches!(
                language.as_str(),
                "en" | "eng" | "english" | "англ" | "английский" | "английские"
            ),
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Russian => "русские",
            Self::English => "английские",
            Self::Any => "любые",
        }
    }
}

/// The track the viewer picked in Anixart. A dub is a hard requirement: a
/// release in another studio's voice is not a substitute. Subtitles are a
/// language, optionally narrowed to a known translation group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Voice {
    Dub {
        name: String,
    },
    Subtitles {
        language: SubtitleLanguage,
        group: Option<String>,
    },
}

impl Voice {
    #[must_use]
    pub fn is_subtitles(&self) -> bool {
        matches!(self, Self::Subtitles { .. })
    }

    /// The Anixart voice-over list mixes dubs and subtitles and gives only a
    /// name. This turns that name into the kind of requirement the torrent
    /// layer understands.
    #[must_use]
    pub fn from_dubber(name: &str, is_sub: bool) -> Self {
        let name = name.trim();
        if !is_sub {
            return Self::Dub {
                name: name.to_owned(),
            };
        }

        let lower = name.to_lowercase();
        let group = known_group(name);
        // Crunchyroll's catalogue is English; AniLibria and the Russian
        // fansub teams are Russian. A name with no language at all is the
        // service's own Russian subtitle track.
        let english = lower.contains("англ")
            || lower.contains("english")
            || lower.contains("eng")
            || group.as_deref() == Some("Crunchyroll")
            || lower.contains("subsplease")
            || lower.contains("erai");
        let language = if english {
            SubtitleLanguage::English
        } else {
            SubtitleLanguage::Russian
        };

        Self::Subtitles { language, group }
    }

    #[must_use]
    pub fn display(&self) -> String {
        match self {
            Self::Dub { name } => name.clone(),
            Self::Subtitles { language, group } => match group {
                Some(group) => format!("{} ({})", language.label(), group),
                None => language.label().to_owned(),
            },
        }
    }
}

/// Names that appear both in Anixart's voice-over list and in torrent titles.
/// Matching is deliberately a short alias table, not a guess: a track called
/// "Дубляжная" without a studio is not evidence for any of them.
#[must_use]
pub fn known_group(name: &str) -> Option<String> {
    const GROUPS: &[(&str, &[&str])] = &[
        ("AniLibria", &["anilibria", "aniliberty", "anilibria.top"]),
        ("AniDUB", &["anidub", "anidub.com", "anidub.tv"]),
        ("Studio Band", &["studio band", "studioband", "st. band"]),
        ("JAM Club", &["jam club", "jamclub"]),
        ("SHIZA", &["shiza", "shiza project"]),
        ("AnimeVost", &["animevost", "animevost.org"]),
        ("LostFilm", &["lostfilm", "lost film"]),
        ("AlexFilm", &["alexfilm", "alex film"]),
        ("NewStudio", &["newstudio", "new studio"]),
        ("Jaskier", &["jaskier"]),
        ("Green Tea", &["green tea", "greentea"]),
        ("TVShows", &["tvshows", "tv shows"]),
        ("HDrezka", &["hdrezka", "rezka"]),
        ("Кубик в Кубе", &["кубик", "kubik"]),
        ("Crunchyroll", &["crunchyroll"]),
        ("SovetRomantica", &["sovetromantica", "советромантика"]),
        ("YummyAnime", &["yummyanime", "yummy anime"]),
    ];

    let lower = name.to_lowercase();
    GROUPS.iter().find_map(|(label, aliases)| {
        aliases
            .iter()
            .any(|alias| lower.contains(alias))
            .then(|| (*label).to_owned())
    })
}

/// One request for a playable torrent.
#[derive(Debug, Clone)]
pub struct SearchQuery {
    /// The release's names, most authoritative first: Russian, original,
    /// alternatives. Every one is tried against a title.
    pub titles: Vec<String>,
    /// The original/English names. Tracks and torrents are named in those
    /// far more consistently than in a Russian localization, which differs
    /// between catalogues, so a title-only match is verified against these
    /// when they exist.
    pub original_titles: Vec<String>,
    pub year: Option<u16>,
    /// The season number when it is known. A title such as "High School DxD
    /// New" does not say "season 2", so this can be left empty and the
    /// matcher will not penalise a candidate for it.
    pub season: Option<u16>,
    pub episode: i32,
    /// The AniLibria release id from an embed URL's `id` parameter. When it is
    /// present the AniLibria tracker is exact and needs no title matching.
    pub anilibria_id: Option<i64>,
    pub voice: Voice,
    /// The resolution the viewer would like; `None` means best available.
    pub preferred_height: Option<u32>,
    /// The kind of release, when the catalogue knows it. A movie is not
    /// expected to have an episode number.
    pub range: Option<EpisodeRange>,
}

impl SearchQuery {
    #[must_use]
    pub fn new(
        titles: impl IntoIterator<Item = impl Into<String>>,
        episode: i32,
        voice: Voice,
    ) -> Self {
        Self {
            titles: titles.into_iter().map(Into::into).collect(),
            original_titles: Vec::new(),
            year: None,
            season: None,
            episode,
            anilibria_id: None,
            voice,
            preferred_height: None,
            range: None,
        }
    }

    #[must_use]
    pub fn with_original_titles(
        mut self,
        titles: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.original_titles = titles.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn with_year(mut self, year: Option<u16>) -> Self {
        self.year = year;
        self
    }

    #[must_use]
    pub fn with_season(mut self, season: Option<u16>) -> Self {
        self.season = season;
        self
    }

    #[must_use]
    pub fn with_anilibria_id(mut self, id: Option<i64>) -> Self {
        self.anilibria_id = id;
        self
    }

    #[must_use]
    pub fn with_preferred_height(mut self, height: Option<u32>) -> Self {
        self.preferred_height = height;
        self
    }

    /// Whether a title is plausibly this release at all. Used to keep a
    /// tracker's unrelated search hits out of the probe queue.
    #[must_use]
    pub fn has_title(&self, title: &str) -> bool {
        let normalized = crate::candidate::normalize(title);
        self.titles
            .iter()
            .map(|known| crate::candidate::normalize(known))
            .any(|known| !known.is_empty() && !normalized.is_empty() && normalized.contains(&known))
    }
}

/// What to call the torrent in TorrServer's own interface, and what picture
/// to show there. None of it affects playback.
#[derive(Debug, Clone)]
pub struct PrepareRequest {
    pub query: SearchQuery,
    pub display_title: Option<String>,
    pub poster: Option<String>,
    pub category: Option<String>,
}

impl PrepareRequest {
    #[must_use]
    pub fn new(query: SearchQuery) -> Self {
        Self {
            query,
            display_title: None,
            poster: None,
            category: None,
        }
    }

    #[must_use]
    pub fn with_display(mut self, title: Option<String>, poster: Option<String>) -> Self {
        self.display_title = title;
        self.poster = poster;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anilibria_is_recognized_in_either_spelling() {
        assert_eq!(known_group("AniLiberty").as_deref(), Some("AniLibria"));
        assert_eq!(
            known_group("озвучка AniLibria.TOP").as_deref(),
            Some("AniLibria")
        );
        assert_eq!(known_group("Дубляжная"), None);
    }

    #[test]
    fn a_subtitle_dubber_names_its_language_and_group() {
        let voice = Voice::from_dubber("AniLibria (субтитры)", true);
        assert_eq!(
            voice,
            Voice::Subtitles {
                language: SubtitleLanguage::Russian,
                group: Some("AniLibria".to_owned())
            }
        );
    }

    #[test]
    fn crunchyroll_is_english_and_anilibria_is_russian() {
        assert_eq!(
            Voice::from_dubber("Crunchyroll", true),
            Voice::Subtitles {
                language: SubtitleLanguage::English,
                group: Some("Crunchyroll".to_owned())
            }
        );
        assert_eq!(
            Voice::from_dubber("AniLibria", true),
            Voice::Subtitles {
                language: SubtitleLanguage::Russian,
                group: Some("AniLibria".to_owned())
            }
        );
    }

    #[test]
    fn a_dub_keeps_its_name_as_a_hard_requirement() {
        let voice = Voice::from_dubber("AniDUB", false);
        assert_eq!(
            voice,
            Voice::Dub {
                name: "AniDUB".to_owned()
            }
        );
    }
}
