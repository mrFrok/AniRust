// SPDX-License-Identifier: GPL-3.0-or-later

//! Types shared by the indexers, the matcher and the TorrServer client.

use std::fmt;

use url::form_urlencoded;

/// A browser-like identity. Trackers serve an error page to clients that look
/// automated, and TorrServer's own web UI sends the same kind of header.
pub const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

/// Public announce URLs used when a source gives an info hash but no magnet
/// (Nyaa's RSS does exactly that).
pub const PUBLIC_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),

    #[error("http {status} from {what}")]
    Http {
        what: &'static str,
        status: reqwest::StatusCode,
    },

    #[error("{tracker} is unavailable: {detail}")]
    Blocked {
        tracker: &'static str,
        detail: String,
    },

    #[error("invalid url: {0}")]
    Url(#[from] url::ParseError),

    #[error("unexpected response: {0}")]
    Format(String),

    #[error("torrserver is not configured")]
    NoTorrServer,

    #[error("torrserver: {0}")]
    TorrServer(String),

    #[error("the torrent's metadata did not arrive in time")]
    MetadataTimeout,

    #[error("the torrent closed before it became playable")]
    TorrentClosed,

    #[error("no file for episode {episode} in this torrent")]
    NoFile { episode: i32 },

    #[error("this torrent has no {what} track matching the selection")]
    NoTrack { what: &'static str },

    #[error("nothing matched")]
    NoMatch,

    #[error("cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

/// A BitTorrent info hash. Kept lowercase: the same release found on two
/// trackers must deduplicate.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InfoHash(String);

impl InfoHash {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into().trim().to_ascii_lowercase())
    }

    /// The hash out of a magnet's `xt=urn:btih:` parameter.
    #[must_use]
    pub fn from_magnet(magnet: &str) -> Option<Self> {
        let query = magnet.split_once('?').map_or("", |(_, query)| query);
        form_urlencoded::parse(query.as_bytes())
            .find_map(|(key, value)| {
                (key == "xt")
                    .then(|| value.strip_prefix("urn:btih:").map(str::to_owned))
                    .flatten()
            })
            .map(Self::new)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a candidate came from. The name is shown in logs and in the player's
/// source badge.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Tracker {
    AniLibria,
    Rutor,
    Nyaa,
    /// A Prowlarr indexer, named as Prowlarr names it.
    Prowlarr(String),
}

impl Tracker {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::AniLibria => "AniLibria",
            Self::Rutor => "Rutor",
            Self::Nyaa => "Nyaa",
            Self::Prowlarr(name) => name,
        }
    }
}

impl fmt::Display for Tracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How the picture was made. Ordering is the order of preference: a Blu-ray
/// remux beats a Blu-ray re-encode, which beats a web download, and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum SourceKind {
    #[default]
    Unknown,
    TvRip,
    DvdRip,
    HdTvRip,
    WebRip,
    WebDl,
    BdRip,
    BdRemux,
}

impl SourceKind {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::TvRip => "TVRip",
            Self::DvdRip => "DVDRip",
            Self::HdTvRip => "HDTVRip",
            Self::WebRip => "WEBRip",
            Self::WebDl => "WEB-DL",
            Self::BdRip => "BDRip",
            Self::BdRemux => "BDRemux",
        }
    }

    /// A 0..=1 score for ranking. The step from web to Blu-ray is the one
    /// that matters; the steps inside each family are smaller.
    #[must_use]
    pub fn score(self) -> f32 {
        match self {
            Self::Unknown => 0.35,
            Self::TvRip => 0.1,
            Self::DvdRip => 0.2,
            Self::HdTvRip => 0.35,
            Self::WebRip => 0.55,
            Self::WebDl => 0.75,
            Self::BdRip => 0.9,
            Self::BdRemux => 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Codec {
    #[default]
    Unknown,
    Avc,
    Hevc,
    Av1,
}

impl Codec {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Avc => "AVC",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }

    #[must_use]
    pub fn score(self) -> f32 {
        match self {
            // At the same bitrate HEVC and AV1 are usually the better encode
            // for animation; at a higher bitrate AVC is still excellent, so
            // this is a nudge rather than a verdict.
            Self::Unknown => 0.4,
            Self::Avc => 0.65,
            Self::Hevc => 0.85,
            Self::Av1 => 0.9,
        }
    }
}

/// Where the opening sits, in seconds from the start of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkipRange {
    pub start: u32,
    pub end: u32,
}

impl SkipRange {
    #[must_use]
    pub fn duration_secs(self) -> u32 {
        self.end.saturating_sub(self.start)
    }
}

/// What a torrent's name says it covers. A season pack is a normal thing to
/// find; a movie is not an episode pack, and a special is not episode one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodeRange {
    pub first: u32,
    pub last: u32,
    pub kind: RangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeKind {
    Episodes,
    Movie,
    Specials,
    Unknown,
}

impl Default for EpisodeRange {
    fn default() -> Self {
        Self {
            first: 0,
            last: 0,
            kind: RangeKind::Unknown,
        }
    }
}

impl EpisodeRange {
    #[must_use]
    pub fn single(episode: u32) -> Self {
        Self {
            first: episode,
            last: episode,
            kind: RangeKind::Episodes,
        }
    }

    #[must_use]
    pub fn movie() -> Self {
        Self {
            first: 1,
            last: 1,
            kind: RangeKind::Movie,
        }
    }

    #[must_use]
    pub fn contains(self, episode: i32) -> bool {
        let Ok(episode) = u32::try_from(episode) else {
            return false;
        };
        match self.kind {
            RangeKind::Episodes => self.first > 0 && episode >= self.first && episode <= self.last,
            RangeKind::Movie => episode == 1,
            RangeKind::Specials | RangeKind::Unknown => false,
        }
    }

    #[must_use]
    pub fn is_pack(self) -> bool {
        self.kind == RangeKind::Episodes && self.last > self.first && self.first > 0
    }

    #[must_use]
    pub fn label(self) -> String {
        match self.kind {
            RangeKind::Movie => "фильм".to_owned(),
            RangeKind::Specials => "спешлы".to_owned(),
            RangeKind::Unknown => String::new(),
            RangeKind::Episodes if self.first == 0 => String::new(),
            RangeKind::Episodes if self.first == self.last => self.first.to_string(),
            RangeKind::Episodes => format!("{}-{}", self.first, self.last),
        }
    }
}

/// Whether a magnet carries a personal tracker passkey.
///
/// RuTracker and Kinozal put the account's key into the announce URL; a
/// download through such a magnet counts against the account's ratio, while a
/// passkey-free announce does not. The app never stores tracker accounts, so
/// the only thing it can do is decline to hand these links to TorrServer
/// unless the viewer asked for them.
#[must_use]
pub fn magnet_has_passkey(magnet: &str) -> bool {
    const MARKERS: &[&str] = &[
        "pk=",
        "passkey=",
        "authkey=",
        "torrent_pass=",
        "announcekey=",
    ];

    let query = magnet.split_once('?').map_or("", |(_, query)| query);
    form_urlencoded::parse(query.as_bytes())
        .filter(|(key, _)| key == "tr")
        .any(|(_, value)| {
            let lower = value.to_ascii_lowercase();
            MARKERS.iter().any(|marker| lower.contains(marker))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_is_normalized() {
        let hash = InfoHash::new(" ABCDEF0123456789 ");
        assert_eq!(hash.as_str(), "abcdef0123456789");
    }

    #[test]
    fn a_magnet_yields_its_hash() {
        let magnet = "magnet:?xt=urn:btih:769359D20C645989C338A1646F7C2DD6D44B8652&dn=x";
        assert_eq!(
            InfoHash::from_magnet(magnet).unwrap().as_str(),
            "769359d20c645989c338a1646f7c2dd6d44b8652"
        );
    }

    #[test]
    fn a_passkey_is_recognized_only_in_an_announce() {
        let passkey =
            "magnet:?xt=urn:btih:aa&tr=http%3A%2F%2Ftr.kinozal.tv%2Fannounce%3Fpk%3Dsecret";
        assert!(magnet_has_passkey(passkey));

        let public =
            "magnet:?xt=urn:btih:aa&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce";
        assert!(!magnet_has_passkey(public));
    }

    #[test]
    fn a_pack_contains_its_episodes_and_a_movie_is_one() {
        let pack = EpisodeRange {
            first: 1,
            last: 12,
            kind: RangeKind::Episodes,
        };
        assert!(pack.contains(1));
        assert!(pack.contains(12));
        assert!(!pack.contains(13));
        assert!(pack.is_pack());

        let movie = EpisodeRange::movie();
        assert!(movie.contains(1));
        assert!(!movie.contains(2));
        assert!(!movie.is_pack());
    }
}
