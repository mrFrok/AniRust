// SPDX-License-Identifier: GPL-3.0-or-later

//! Reading a release name, and the candidate it belongs to.
//!
//! Tracker names are the only cheap source of quality and track information
//! before a torrent is added: `[BDRip 1080p][HEVC][10bit]`, `| AniDub`, `Rus
//! sub`. They are a hint, not the truth — ffprobe after the metadata arrives
//! is the truth — but they are enough to rank twenty results down to the two
//! or three worth probing.

use std::sync::LazyLock;

use regex::Regex;

use crate::query::{SubtitleLanguage, Voice, known_group};
use crate::types::{
    Codec, EpisodeRange, InfoHash, RangeKind, SourceKind, Tracker, magnet_has_passkey,
};

/// How to hand a torrent to TorrServer: a magnet, or an address it can fetch
/// the `.torrent` from itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentLink {
    Magnet(String),
    Url(String),
}

impl TorrentLink {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Magnet(link) | Self::Url(link) => link,
        }
    }

    #[must_use]
    pub fn magnet(&self) -> Option<&str> {
        match self {
            Self::Magnet(link) => Some(link),
            Self::Url(_) => None,
        }
    }

    #[must_use]
    pub fn has_passkey(&self) -> bool {
        self.magnet().is_some_and(magnet_has_passkey)
    }
}

/// What a title says about the release, before any file is opened.
#[derive(Debug, Clone, Default)]
pub struct ParsedTitle {
    /// The title with quality, voice and subtitle tags removed, for matching.
    pub clean: String,
    /// Parts of the title that may be separate names: "Russian / Original".
    pub parts: Vec<String>,
    pub year: Option<u16>,
    pub season: Option<u16>,
    /// The last season of a pack such as "S01-04".
    pub season_last: Option<u16>,
    pub episodes: EpisodeRange,
    pub resolution: Option<u32>,
    pub source: SourceKind,
    pub codec: Codec,
    pub bit_depth: Option<u8>,
    pub hdr: bool,
    pub hardsub: bool,
    pub upscaled: bool,
    /// Canonical studio names and generic track tags found in the title.
    pub audio: Vec<String>,
    /// Subtitle languages the title advertises.
    pub subtitle_languages: Vec<SubtitleLanguage>,
    pub has_subtitles: bool,
}

impl ParsedTitle {
    /// Whether the title names this studio. Generic "Дубляжная" does not.
    #[must_use]
    pub fn names_audio(&self, studio: &str) -> bool {
        let Some(wanted) = known_group(studio) else {
            return self
                .audio
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case(studio.trim()));
        };
        self.audio.iter().any(|tag| tag == &wanted)
    }

    /// Whether the title advertises subtitles in this language.
    #[must_use]
    pub fn names_subtitles(&self, language: SubtitleLanguage) -> bool {
        self.has_subtitles
            && (language == SubtitleLanguage::Any
                || self
                    .subtitle_languages
                    .iter()
                    .any(|tag| *tag == language || *tag == SubtitleLanguage::Any))
    }

    /// How many seasons a pack covers, when the title says so.
    #[must_use]
    pub fn season_span(&self) -> Option<(u16, u16)> {
        let first = self.season?;
        Some((first, self.season_last.unwrap_or(first)))
    }
}

/// One search result, from whichever tracker found it.
#[derive(Debug, Clone)]
pub struct TorrentCandidate {
    pub tracker: Tracker,
    pub title: String,
    pub link: TorrentLink,
    pub info_hash: InfoHash,
    pub size: Option<u64>,
    pub seeders: u32,
    pub leechers: u32,
    pub published: Option<i64>,
    pub page: Option<String>,
    pub parsed: ParsedTitle,
    /// The link carries a personal tracker passkey; using it can change the
    /// account's ratio.
    pub passkey: bool,
    /// The release was identified by AniLibria's own id, not by a title.
    pub exact: bool,
    pub trusted: bool,
    pub remake: bool,
}

impl TorrentCandidate {
    #[must_use]
    pub fn new(tracker: Tracker, title: impl Into<String>, link: TorrentLink) -> Self {
        let title = title.into();
        let info_hash = link
            .magnet()
            .and_then(InfoHash::from_magnet)
            .unwrap_or_else(|| InfoHash::new(""));
        let passkey = link.has_passkey();
        Self {
            tracker,
            parsed: parse_title(&title, None),
            title,
            link,
            info_hash,
            size: None,
            seeders: 0,
            leechers: 0,
            published: None,
            page: None,
            passkey,
            exact: false,
            trusted: false,
            remake: false,
        }
    }

    /// A stable identity for deduplication. A result without a hash cannot be
    /// deduplicated by hash, so its tracker and title stand in.
    #[must_use]
    pub fn key(&self) -> String {
        if self.info_hash.is_empty() {
            format!("{}:{}", self.tracker, self.title)
        } else {
            self.info_hash.to_string()
        }
    }

    /// The number a probe should treat as the pack's first episode.
    #[must_use]
    pub fn first_episode(&self) -> u32 {
        self.parsed.episodes.first
    }
}

static RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^0-9])(2160|1080|720|576|480)p(?:[^0-9]|$)").expect("static pattern")
});
static BARE_RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^0-9])(2160|1080|720|576|480)(?:[^0-9]|$)").expect("static pattern")
});
static BARE_BD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])bd(?:[^a-z0-9]|$)").expect("static pattern"));
static FOUR_K: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(4k|uhd)\b").expect("static pattern"));
static YEAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9])((?:19|20)\d{2})(?:[^0-9]|$)").expect("static pattern")
});
static SEASON_S: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])s(\d{1,2})(?:[^0-9]|$)").expect("static pattern")
});
static SEASON_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])s(\d{1,2})\s*[-–—]\s*s?(\d{1,2})(?:[^0-9]|$)")
        .expect("static pattern")
});
static SEASON_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bseason\s*(\d{1,2})\b").expect("static pattern"));
static SEASON_ORDINAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(\d{1,2})(?:st|nd|rd|th)\s+season\b").expect("static pattern")
});
static SEASON_RU: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bтв[-\s]?(\d{1,2})\b|\b(\d{1,2})\s*сезон\b").expect("static pattern")
});
static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:e|ep|episode|серия|эпизод)\s*[.\-]?\s*(\d{1,3})(?:\s*[-–—]\s*(\d{1,3}))?")
        .expect("static pattern")
});
static RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9A-Za-z])(\d{1,3})\s*[-–—]\s*(\d{1,3})(?:[^0-9]|$)")
        .expect("static pattern")
});
static BRACKET_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\[(]\s*(\d{1,3})(?:\s*[-–—]\s*(\d{1,3}))?\s*(?:из|of)?\s*[\])]")
        .expect("static pattern")
});
static BRACKET_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\[(]\s*(\d{1,3})\s*(?:из|of)\s*(\d{1,3})\s*[\])]").expect("static pattern")
});
static DASH_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s[-–—]\s*(\d{1,3})(?:\s|$|\[|\()").expect("static pattern"));
static BRACKETS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[(][^\])]*[\])]").expect("static pattern"));
static MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("static pattern"));

/// Noise words that carry no title information. Removing them is what lets a
/// tracker's "High School DxD New [BDRip 1080p]" meet Anixart's "High School
/// DxD New".
const NOISE: &[&str] = &[
    "bd",
    "bdrip",
    "bdremux",
    "remux",
    "web",
    "webdl",
    "web-dl",
    "webrip",
    "web-rip",
    "hdtv",
    "hdtvrip",
    "tvrip",
    "dvdrip",
    "hdrip",
    "hevc",
    "h265",
    "h.265",
    "x265",
    "avc",
    "h264",
    "h.264",
    "x264",
    "av1",
    "aac",
    "ac3",
    "eac3",
    "dts",
    "flac",
    "opus",
    "mp3",
    "10bit",
    "10-bit",
    "8bit",
    "8-bit",
    "hdr",
    "hdr10",
    "dolby",
    "vision",
    "uhd",
    "4k",
    "fullhd",
    "fhd",
    "hd",
    "sd",
    "mvo",
    "dvo",
    "avo",
    "мво",
    "дво",
    "аво",
    "original",
    "оригинал",
    "jap",
    "japanese",
    "японский",
    "rus",
    "russian",
    "рус",
    "русский",
    "sub",
    "subs",
    "subtitle",
    "subtitles",
    "суб",
    "субтитры",
    "сабы",
    "hardsub",
    "хардсаб",
    "softsub",
    "софтсаб",
    "multi",
    "мульти",
    "forced",
    "signs",
    "песни",
    "опенинг",
    "opening",
    "ending",
    "ost",
    "ova",
    "оva",
    "sp",
    "special",
    "specials",
    "сезон",
    "season",
    "серия",
    "серии",
    "episode",
    "episodes",
    "фильм",
    "movie",
    "полный",
    "full",
    "tv",
    "тв",
    "1080p",
    "720p",
    "480p",
    "576p",
    "2160p",
];

/// Lowercase, `ё` folded to `е`, punctuation turned into spaces. Both sides of
/// every comparison go through this.
#[must_use]
pub fn normalize(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        let character = match character {
            'ё' | 'Ё' => 'е',
            other => other,
        };
        if character.is_alphanumeric() {
            out.extend(character.to_lowercase());
        } else {
            out.push(' ');
        }
    }
    MULTI_SPACE.replace_all(out.trim(), " ").into_owned()
}

/// A title with tags and bracketed technical data removed.
#[must_use]
pub fn clean_title(title: &str) -> String {
    // The part after `|` is usually the track list; the part before it is the
    // name. Keeping both is harmless, but the name alone compares better.
    let before_pipe = title.split('|').next().unwrap_or(title);
    let stripped = BRACKETS.replace_all(before_pipe, " ");
    let normalized = normalize(&stripped);

    let mut kept = Vec::new();
    for word in normalized.split_whitespace() {
        if NOISE.contains(&word) || is_year(word) || is_resolution(word) {
            continue;
        }
        kept.push(word);
    }
    kept.join(" ")
}

fn is_year(word: &str) -> bool {
    word.len() == 4
        && word.chars().all(|c| c.is_ascii_digit())
        && (word.starts_with("19") || word.starts_with("20"))
}

fn is_resolution(word: &str) -> bool {
    word.ends_with('p') && word[..word.len() - 1].parse::<u32>().is_ok()
}

/// Reads a release name. `description` is the tracker's own episode field when
/// it has one (AniLibria says "1-13" there), and wins over a guess from the
/// title.
#[must_use]
pub fn parse_title(title: &str, description: Option<&str>) -> ParsedTitle {
    let lower = title.to_lowercase();
    let mut parsed = ParsedTitle {
        clean: clean_title(title),
        parts: title
            .split(['/', '|'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect(),
        ..ParsedTitle::default()
    };
    if parsed.parts.is_empty() {
        parsed.parts.push(title.to_owned());
    }

    if let Some(caps) = RESOLUTION.captures(&lower) {
        parsed.resolution = caps[1].parse().ok();
    } else if let Some(caps) = BARE_RESOLUTION.captures(&lower) {
        // "BDRip 720" is common on Rutor; the `p` is not guaranteed.
        parsed.resolution = caps[1].parse().ok();
    } else if FOUR_K.is_match(&lower) {
        parsed.resolution = Some(2160);
    }

    parsed.source = source_of(&lower);
    parsed.codec = codec_of(&lower);
    parsed.bit_depth = bit_depth_of(&lower);
    parsed.hdr = lower.contains("hdr") || lower.contains("dolby vision") || lower.contains("dovi");
    parsed.hardsub =
        lower.contains("хардсаб") || lower.contains("hardsub") || lower.contains("хард суб");
    parsed.upscaled = lower.contains("апскейл") || lower.contains("upscale");

    parsed.year = YEAR
        .captures_iter(title)
        .filter_map(|caps| caps[1].parse::<u16>().ok())
        .find(|year| (1950..=2100).contains(year));

    parsed.season = season_of(&lower);
    parsed.season_last = SEASON_RANGE
        .captures(&lower)
        .and_then(|caps| caps[2].parse().ok());

    parsed.episodes = description
        .and_then(parse_description)
        .or_else(|| episodes_of(&lower))
        .unwrap_or_default();

    parsed.audio = audio_of(&lower);
    parsed.subtitle_languages = subtitle_languages_of(&lower);
    parsed.has_subtitles = parsed.hardsub
        || !parsed.subtitle_languages.is_empty()
        || lower.contains("субтит") && !lower.contains("без субтит")
        || lower.contains(" softsub")
        || lower.contains("софтсаб");

    parsed
}

fn source_of(lower: &str) -> SourceKind {
    if lower.contains("bdremux") || lower.contains("bd-remux") || lower.contains("bluray remux") {
        SourceKind::BdRemux
    } else if lower.contains("bdrip") || lower.contains("bd-rip") || lower.contains("bd rip") {
        SourceKind::BdRip
    } else if BARE_BD.is_match(lower) {
        // "BD 1080p" is a Blu-ray encode even when the word "rip" is absent.
        SourceKind::BdRip
    } else if lower.contains("web-dl") || lower.contains("webdl") || lower.contains("web dl") {
        SourceKind::WebDl
    } else if lower.contains("webrip") || lower.contains("web-rip") || lower.contains("web rip") {
        SourceKind::WebRip
    } else if lower.contains("hdtvrip") || lower.contains("hdtv") {
        SourceKind::HdTvRip
    } else if lower.contains("dvdrip") || lower.contains("dvd-rip") {
        SourceKind::DvdRip
    } else if lower.contains("tvrip") || lower.contains("tv-rip") {
        SourceKind::TvRip
    } else {
        SourceKind::Unknown
    }
}

fn codec_of(lower: &str) -> Codec {
    if lower.contains("hevc")
        || lower.contains("h.265")
        || lower.contains("h265")
        || lower.contains("x265")
    {
        Codec::Hevc
    } else if lower.contains("av1") {
        Codec::Av1
    } else if lower.contains("avc")
        || lower.contains("h.264")
        || lower.contains("h264")
        || lower.contains("x264")
    {
        Codec::Avc
    } else {
        Codec::Unknown
    }
}

fn bit_depth_of(lower: &str) -> Option<u8> {
    if lower.contains("10bit")
        || lower.contains("10-bit")
        || lower.contains("hi10p")
        || lower.contains("10 bit")
    {
        Some(10)
    } else if lower.contains("12bit") || lower.contains("12-bit") || lower.contains("12 bit") {
        Some(12)
    } else if lower.contains("8bit") || lower.contains("8-bit") || lower.contains("8 bit") {
        Some(8)
    } else {
        None
    }
}

fn season_of(lower: &str) -> Option<u16> {
    if let Some(caps) = SEASON_RANGE.captures(lower) {
        return caps[1].parse().ok();
    }
    for pattern in [&SEASON_S, &SEASON_WORD, &SEASON_ORDINAL, &SEASON_RU] {
        if let Some(caps) = pattern.captures(lower) {
            let value = caps
                .iter()
                .skip(1)
                .flatten()
                .find_map(|group| group.as_str().parse::<u16>().ok());
            if let Some(value) = value {
                return Some(value);
            }
        }
    }
    None
}

fn parse_description(description: &str) -> Option<EpisodeRange> {
    let lower = description.to_ascii_lowercase();
    if lower.contains("фильм") || lower.contains("movie") {
        return Some(EpisodeRange::movie());
    }
    if lower.contains("ova") || lower.contains("спешл") || lower.contains("special") {
        return Some(EpisodeRange {
            first: 0,
            last: 0,
            kind: RangeKind::Specials,
        });
    }
    if let Some(caps) = RANGE.captures(description) {
        let first: u32 = caps[1].parse().ok()?;
        let last: u32 = caps[2].parse().ok()?;
        if plausible(first, last) {
            return Some(EpisodeRange {
                first,
                last,
                kind: RangeKind::Episodes,
            });
        }
    }
    let single: u32 = description.trim().parse().ok()?;
    (single > 0).then(|| EpisodeRange::single(single))
}

fn episodes_of(lower: &str) -> Option<EpisodeRange> {
    if lower.contains("ova") || lower.contains("спешл") || lower.contains("special") {
        // A title may contain both a TV range and OVA; the TV range is the
        // one the episode number refers to.
        if !lower.contains("tv") && !lower.contains("сезон") && !lower.contains("season") {
            return Some(EpisodeRange {
                first: 0,
                last: 0,
                kind: RangeKind::Specials,
            });
        }
    }

    if let Some(caps) = EPISODE.captures(lower) {
        let first: u32 = caps[1].parse().ok()?;
        let last: u32 = caps
            .get(2)
            .and_then(|group| group.as_str().parse().ok())
            .unwrap_or(first);
        return Some(EpisodeRange {
            first,
            last,
            kind: RangeKind::Episodes,
        });
    }

    // "[12 из 12]" is a full season written as a count, not episode twelve;
    // "[05 из 12]" is one episode of it.
    if let Some(caps) = BRACKET_COUNT.captures(lower) {
        let first: u32 = caps[1].parse().ok()?;
        let count: u32 = caps[2].parse().ok()?;
        if first > 0 && count > 0 {
            return Some(if first == count && count > 1 {
                EpisodeRange {
                    first: 1,
                    last: count,
                    kind: RangeKind::Episodes,
                }
            } else {
                EpisodeRange::single(first)
            });
        }
    }

    // A bracketed range is the most common season-pack spelling. The bracket
    // may also hold a single episode: "[01]".
    if let Some(caps) = BRACKET_RANGE.captures(lower) {
        let first: u32 = caps[1].parse().ok()?;
        let last: u32 = caps
            .get(2)
            .and_then(|group| group.as_str().parse().ok())
            .unwrap_or(first);
        if plausible(first, last) {
            return Some(EpisodeRange {
                first,
                last,
                kind: RangeKind::Episodes,
            });
        }
    }

    if let Some(caps) = RANGE.captures(lower) {
        let first: u32 = caps[1].parse().ok()?;
        let last: u32 = caps[2].parse().ok()?;
        if plausible(first, last) {
            return Some(EpisodeRange {
                first,
                last,
                kind: RangeKind::Episodes,
            });
        }
    }

    // "High School DxD New - 05 [1080p]": a single episode after a dash.
    if let Some(caps) = DASH_EPISODE.captures(lower) {
        let value: u32 = caps[1].parse().ok()?;
        if (1..=999).contains(&value) {
            return Some(EpisodeRange::single(value));
        }
    }
    None
}

/// A pair is an episode range only when it cannot be a resolution, a codec or
/// a year. "1080-720" is a quality label; "1-12" is a season.
fn plausible(first: u32, last: u32) -> bool {
    const NOT_EPISODES: &[u32] = &[480, 576, 720, 1080, 2160, 264, 265, 8, 10, 12];
    first > 0
        && first <= 999
        && last >= first
        && last <= 999
        && !(NOT_EPISODES.contains(&first) && NOT_EPISODES.contains(&last))
}

fn audio_of(lower: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for (label, aliases) in [
        ("AniLibria", &["anilibria", "aniliberty"][..]),
        ("AniDUB", &["anidub"][..]),
        ("Studio Band", &["studio band", "studioband"][..]),
        ("JAM Club", &["jam club", "jamclub"][..]),
        ("SHIZA", &["shiza"][..]),
        ("AnimeVost", &["animevost"][..]),
        ("LostFilm", &["lostfilm"][..]),
        ("AlexFilm", &["alexfilm"][..]),
        ("NewStudio", &["newstudio"][..]),
        ("Jaskier", &["jaskier"][..]),
        ("Green Tea", &["green tea", "greentea"][..]),
        ("TVShows", &["tvshows"][..]),
        ("HDrezka", &["hdrezka"][..]),
        ("Кубик в Кубе", &["кубик", "kubik"][..]),
    ] {
        if aliases.iter().any(|alias| lower.contains(alias)) {
            tags.push(label.to_owned());
        }
    }

    let is_sub_only =
        |tag: &str| lower.contains(&format!("{tag} sub")) || lower.contains(&format!("{tag} суб"));
    for (label, aliases) in [
        ("MVO", &["mvo", "мво"][..]),
        ("DVO", &["dvo", "дво"][..]),
        ("AVO", &["avo", "аво"][..]),
        (
            "Original",
            &["original", "оригинал", "jap", "japanese", "японский"][..],
        ),
    ] {
        if aliases.iter().any(|alias| lower.contains(alias)) && !is_sub_only(label) {
            tags.push(label.to_owned());
        }
    }
    tags
}

fn subtitle_languages_of(lower: &str) -> Vec<SubtitleLanguage> {
    let mut languages = Vec::new();
    let russian = [
        "rus sub",
        "russian sub",
        "рус. суб",
        "рус суб",
        "русские суб",
        "субтитры",
        "сабы",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    let english = ["eng sub", "english sub", "англ. суб", "англ суб"]
        .iter()
        .any(|needle| lower.contains(needle));
    let multi = ["multi-sub", "multi sub", "мультисаб", "multi subs"]
        .iter()
        .any(|needle| lower.contains(needle));

    if russian || multi {
        languages.push(SubtitleLanguage::Russian);
    }
    if english || multi {
        languages.push(SubtitleLanguage::English);
    }
    if multi {
        languages.push(SubtitleLanguage::Any);
    }
    languages
}

/// The studio a torrent's audio should match, or `None` when the voice is
/// subtitles.
#[must_use]
pub fn studio_of(voice: &Voice) -> Option<&str> {
    match voice {
        Voice::Dub { name } => Some(name.as_str()),
        Voice::Subtitles { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bluray_pack_is_read_completely() {
        let parsed = parse_title(
            "Демоны старшей школы: Герой / High School DxD Hero [S04] (2018) BDRip-HEVC 1080p от WorldAnime | AniLibria, AniDub, JAP + Rus sub",
            None,
        );
        assert_eq!(parsed.year, Some(2018));
        assert_eq!(parsed.season, Some(4));
        assert_eq!(parsed.resolution, Some(1080));
        assert_eq!(parsed.source, SourceKind::BdRip);
        assert_eq!(parsed.codec, Codec::Hevc);
        assert!(parsed.names_audio("AniLibria"));
        assert!(parsed.names_audio("AniDUB"));
        assert!(parsed.names_subtitles(SubtitleLanguage::Russian));
    }

    #[test]
    fn a_season_pack_range_is_an_episode_range() {
        let parsed = parse_title(
            "High School DxD New - AniLiberty.TOP [BDRip 1080p][HEVC][1-13]",
            None,
        );
        assert_eq!(parsed.episodes.first, 1);
        assert_eq!(parsed.episodes.last, 13);
        assert!(parsed.episodes.is_pack());
    }

    #[test]
    fn a_quality_label_is_not_an_episode_range() {
        let parsed = parse_title("Show [1080p][10bit][x265]", None);
        assert_eq!(parsed.episodes.kind, RangeKind::Unknown);
        assert_eq!(parsed.resolution, Some(1080));
        assert_eq!(parsed.bit_depth, Some(10));
    }

    #[test]
    fn a_single_episode_after_a_dash_is_read() {
        let parsed = parse_title("High School DxD New - 05 [1080p]", None);
        assert_eq!(parsed.episodes.first, 5);
        assert_eq!(parsed.episodes.last, 5);
    }

    #[test]
    fn the_description_wins_over_the_name() {
        let parsed = parse_title("Show [BDRip 1080p]", Some("1-24"));
        assert_eq!(parsed.episodes.first, 1);
        assert_eq!(parsed.episodes.last, 24);
    }

    #[test]
    fn a_generic_dub_does_not_name_a_studio() {
        let parsed = parse_title("Show [BDRip 1080p] | Дубляжная", None);
        assert!(!parsed.names_audio("AniDUB"));
        assert!(!parsed.names_audio("AniLibria"));
    }

    #[test]
    fn normalization_folds_case_and_punctuation() {
        assert_eq!(normalize("High School DxD — New!"), "high school dxd new");
        assert_eq!(normalize("Демоны старшей школы"), "демоны старшей школы");
    }

    #[test]
    fn a_full_season_written_as_a_count_is_a_pack() {
        let parsed = parse_title(
            "Демоны старшей школы [ТВ-2] / High School DxD New [12 из 12] (2013) BDRip 720",
            None,
        );
        assert_eq!(parsed.season, Some(2));
        assert_eq!(parsed.resolution, Some(720));
        assert_eq!(parsed.source, SourceKind::BdRip);
        assert_eq!(parsed.episodes.first, 1);
        assert_eq!(parsed.episodes.last, 12);
    }

    #[test]
    fn one_episode_of_a_season_is_not_a_pack() {
        let parsed = parse_title("Show [05 из 12]", None);
        assert_eq!(parsed.episodes.first, 5);
        assert_eq!(parsed.episodes.last, 5);
        assert!(!parsed.episodes.is_pack());
    }

    #[test]
    fn a_bare_bd_is_a_bluray_encode() {
        let parsed = parse_title("Show BD 1080p x264 FLAC", None);
        assert_eq!(parsed.source, SourceKind::BdRip);
        assert_eq!(parsed.resolution, Some(1080));
        assert_eq!(parsed.codec, Codec::Avc);
    }
}
