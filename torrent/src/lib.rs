// SPDX-License-Identifier: GPL-3.0-or-later

//! Finding a release on a torrent tracker, and opening it through TorrServer.
//!
//! The player already has one way to an episode: Anixart's URL, resolved by
//! `anirust-extract`. This crate is the other one, and it must look the same
//! from the outside — a release, an episode, the voice-over or subtitle track
//! the viewer picked, and a playable stream at the end. The difference is
//! quality: a BDRip with the chosen studio's audio instead of a 720p embed.
//!
//! # Sources
//!
//! * [`AniLibria`] is exact: Anixart's AniLibria embed URL carries the
//!   release id, and the public API returns its magnets. These are AniLibria's
//!   own voice-over releases.
//! * [`Rutor`] is parsed directly. It is public, and its result rows carry a
//!   magnet, a size and a seeder count.
//! * [`Nyaa`] is parsed from its RSS. It is the source for subtitle-first
//!   viewers: original audio, ASS subtitles, BD and 4K.
//! * [`Prowlarr`] reaches RuTracker and Kinozal without solving their
//!   Cloudflare challenge or login here. It is optional.
//!
//! # The chosen track is a contract
//!
//! A dub is not a preference. If the viewer chose AniDub, a file with
//! AniLibria's voice is not a substitute: [`TorrentService::prepare`] returns
//! `None` for it, and the caller keeps the ordinary stream. Subtitles are a
//! language first and a known group second. A release that names the studio in
//! its title but has only a generic "Дубляжная" track — or the voice actors'
//! credit, as AniLibria's own torrents do — is accepted only when exactly one
//! Russian track names no other studio.
//!
//! # Quality before a byte is downloaded
//!
//! A title's `[BDRip 1080p][HEVC][10bit]` is a hint; the truth is ffprobe
//! through TorrServer's `/ffp` endpoint. The service probes a handful of
//! candidates, compares their real resolution, bitrate, bits per pixel and
//! track layout, and keeps the best that carries the chosen voice.
//!
//! # Ratio
//!
//! Magnets carrying a personal tracker passkey (`pk=`, `passkey=` and the
//! like in an announce URL) are skipped unless the caller explicitly allows
//! them. The app never stores a tracker account; the passkey would arrive
//! through Prowlarr, and using it can count against the account's ratio.

pub mod candidate;
pub mod indexer;
pub mod media;
pub mod query;
pub mod rank;
pub mod service;
pub mod torrserver;
pub mod types;

pub use candidate::{
    ParsedTitle, TorrentCandidate, TorrentLink, clean_title, normalize, parse_title,
};
pub use indexer::{AniLibria, Indexer, Nyaa, Prowlarr, ProwlarrConfig, Rutor};
pub use media::{MediaInfo, Track};
pub use query::{PrepareRequest, SearchQuery, SubtitleLanguage, Voice, known_group};
pub use rank::{IndexerFailure, ScoredCandidate, SearchReport, rank};
pub use service::{Config, ExternalSubtitle, Prepared, SourceStatus, TorrentService, select_file};
pub use torrserver::{
    AddOptions, Auth, FileStat, SubtitleFile, TorrServer, TorrServerConfig, TorrentStatus,
};
pub use types::{
    Codec, EpisodeRange, Error, InfoHash, RangeKind, Result, SkipRange, SourceKind, Tracker,
    magnet_has_passkey,
};
