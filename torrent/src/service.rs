// SPDX-License-Identifier: GPL-3.0-or-later

//! The one entry point the player needs.
//!
//! `TorrentService::prepare` searches every enabled source, ranks the results
//! by title and quality, probes the top few through TorrServer and returns the
//! best release that actually carries the chosen track. `None` means "nothing
//! playable here" — the caller falls back to the ordinary Anixart stream.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::join_all;
use regex::Regex;
use std::sync::LazyLock;

use crate::candidate::{TorrentCandidate, parse_title};
use crate::indexer::{AniLibria, Indexer, Nyaa, Prowlarr, ProwlarrConfig, Rutor};
use crate::media::{MediaInfo, Track};
use crate::query::{PrepareRequest, SearchQuery, Voice};
use crate::rank::{IndexerFailure, SearchReport, rank};
use crate::torrserver::{AddOptions, FileStat, SubtitleFile, TorrServer, TorrServerConfig};
use crate::types::{Codec, Error, RangeKind, Result, SkipRange, SourceKind, Tracker};

const DEFAULT_PROBE_LIMIT: usize = 3;
const DEFAULT_METADATA_TIMEOUT: Duration = Duration::from_secs(8);
const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(12);
const CACHE_TTL: Duration = Duration::from_secs(600);
const SEARCH_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct Config {
    pub torrserver: Option<TorrServerConfig>,
    /// Parsed directly: AniLibria's API, Rutor's page, Nyaa's RSS.
    pub anilibria: bool,
    pub rutor: bool,
    pub nyaa: bool,
    /// Prowlarr is the way to reach RuTracker and Kinozal without solving
    /// their challenges here. `None` disables it.
    pub prowlarr: Option<ProwlarrConfig>,
    /// How many ranked candidates are opened in TorrServer before choosing.
    /// Each probe is metadata only, not the whole torrent.
    pub probe_limit: usize,
    pub metadata_timeout: Duration,
    pub search_timeout: Duration,
    /// Whether links carrying a personal tracker passkey may be handed to
    /// TorrServer. Off by default: those downloads count against the account's
    /// ratio.
    pub allow_passkey: bool,
    /// Candidates with fewer seeders are skipped unless AniLibria's own id
    /// identified them. 0 disables the filter.
    pub min_seeders: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            torrserver: None,
            anilibria: true,
            rutor: true,
            nyaa: true,
            prowlarr: None,
            probe_limit: DEFAULT_PROBE_LIMIT,
            metadata_timeout: DEFAULT_METADATA_TIMEOUT,
            search_timeout: DEFAULT_SEARCH_TIMEOUT,
            allow_passkey: false,
            min_seeders: 0,
        }
    }
}

/// A subtitle file that sits next to the video in the torrent rather than
/// inside it. TorrServer serves it as a URL; the interface downloads it to a
/// temporary file so mpv can load it without credentials in the URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSubtitle {
    pub title: String,
    pub language: String,
    pub format: String,
    pub url: String,
    pub forced: bool,
}

/// Everything the player needs to open one episode from a torrent.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub tracker: Tracker,
    pub title: String,
    pub hash: String,
    pub file: i32,
    pub url: String,
    /// `Authorization`, when TorrServer has Basic auth. mpv needs it on the
    /// stream request itself.
    pub headers: BTreeMap<String, String>,
    pub height: u32,
    pub video_bitrate: Option<u64>,
    pub bpp: Option<f32>,
    pub source: SourceKind,
    pub codec: Codec,
    pub bit_depth: Option<u8>,
    pub hdr: bool,
    pub media: MediaInfo,
    pub audio: Option<Track>,
    pub subtitle: Option<Track>,
    /// Subtitle files beside the video, best first. The first one is the one
    /// to load when `subtitle` is empty.
    pub external_subtitles: Vec<ExternalSubtitle>,
    pub opening: Option<SkipRange>,
    pub hardsub: bool,
    quality_score: f32,
}

impl Prepared {
    /// A short label for the player's source badge: "BDRip 1080p HEVC 10-bit".
    #[must_use]
    pub fn quality_label(&self) -> String {
        let mut parts = Vec::new();
        if !self.source.label().is_empty() {
            parts.push(self.source.label().to_owned());
        }
        if self.height > 0 {
            parts.push(format!("{}p", self.height));
        }
        if !self.codec.label().is_empty() {
            parts.push(self.codec.label().to_owned());
        }
        if matches!(self.bit_depth, Some(10 | 12)) {
            parts.push(format!("{}-bit", self.bit_depth.unwrap_or(10)));
        }
        if self.hdr {
            parts.push("HDR".to_owned());
        }
        parts.join(" ")
    }

    /// Whether the picture is better than what the ordinary stream would give.
    /// The caller uses this to decide whether to prefer this torrent at all.
    #[must_use]
    pub fn quality_score(&self) -> f32 {
        self.quality_score
    }
}

/// The answer to "can this tracker be reached at all?", for the settings
/// screen. It is deliberately separate from a search: a tracker that answers
/// but has no results is reachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceStatus {
    pub name: String,
    pub reachable: bool,
    pub detail: String,
}

pub struct TorrentService {
    torrserver: Option<TorrServer>,
    indexers: Vec<Arc<dyn Indexer>>,
    config: Config,
    cache: Mutex<HashMap<String, Cached>>,
    search_cache: Mutex<HashMap<String, RawCached>>,
}

struct Cached {
    at: Instant,
    prepared: Option<Prepared>,
}

/// One tracker search is reused for every episode of the release: prefetching
/// the next episode should not be another three requests to the trackers.
struct RawCached {
    at: Instant,
    candidates: Vec<TorrentCandidate>,
    failures: Vec<IndexerFailure>,
}

impl TorrentService {
    #[must_use]
    pub fn new(http: reqwest::Client, config: Config) -> Self {
        let mut indexers: Vec<Arc<dyn Indexer>> = Vec::new();
        if config.anilibria {
            indexers.push(Arc::new(AniLibria::new(http.clone())));
        }
        if config.rutor {
            indexers.push(Arc::new(Rutor::new(http.clone())));
        }
        if config.nyaa {
            indexers.push(Arc::new(Nyaa::new(http.clone())));
        }
        if let Some(prowlarr) = config.prowlarr.clone()
            && !prowlarr.api_key.trim().is_empty()
        {
            indexers.push(Arc::new(Prowlarr::new(prowlarr)));
        }
        Self::with_indexers(http, config, indexers)
    }

    /// The same service with the indexers supplied by the caller. Used by
    /// tests to stand a local tracker in front of the real probe pipeline.
    #[must_use]
    pub fn with_indexers(
        http: reqwest::Client,
        config: Config,
        indexers: Vec<Arc<dyn Indexer>>,
    ) -> Self {
        let torrserver = config
            .torrserver
            .clone()
            .map(|server| TorrServer::new(http, server));
        Self {
            torrserver,
            indexers,
            config,
            cache: Mutex::new(HashMap::new()),
            search_cache: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn torrserver(&self) -> Option<&TorrServer> {
        self.torrserver.as_ref()
    }

    /// A liveness check for the settings screen.
    pub async fn health(&self) -> Result<String> {
        self.torrserver
            .as_ref()
            .ok_or(Error::NoTorrServer)?
            .health()
            .await
    }

    pub async fn ffprobe_available(&self) -> Result<bool> {
        self.torrserver
            .as_ref()
            .ok_or(Error::NoTorrServer)?
            .ffprobe_available()
            .await
    }

    /// Checks each enabled tracker with a light request. This is the settings
    /// diagnostic; it never searches for a title and never touches TorrServer.
    pub async fn check_sources(&self) -> Vec<SourceStatus> {
        let jobs = self.indexers.iter().map(|indexer| async move {
            let name = indexer.name().to_owned();
            match tokio::time::timeout(self.config.search_timeout, indexer.check()).await {
                Ok(Ok(())) => SourceStatus {
                    name,
                    reachable: true,
                    detail: String::new(),
                },
                Ok(Err(error)) => SourceStatus {
                    name,
                    reachable: false,
                    detail: error.to_string(),
                },
                Err(_) => SourceStatus {
                    name,
                    reachable: false,
                    detail: "timed out".to_owned(),
                },
            }
        });
        join_all(jobs).await
    }

    /// Search only. Used by the CLI and by the cache warmer; the player calls
    /// [`Self::prepare`] and never sees the list.
    pub async fn search(&self, query: &SearchQuery) -> SearchReport {
        let key = raw_key(query);
        let (candidates, failures) = match self.cached_raw(&key) {
            Some(cached) => cached,
            None => {
                let (candidates, failures) = self.run_indexers(query).await;
                self.remember_raw(&key, &candidates, &failures);
                (candidates, failures)
            }
        };

        SearchReport {
            candidates: rank(candidates, query),
            failures,
        }
    }

    async fn run_indexers(
        &self,
        query: &SearchQuery,
    ) -> (Vec<TorrentCandidate>, Vec<IndexerFailure>) {
        let mut jobs = Vec::with_capacity(self.indexers.len());
        for indexer in &self.indexers {
            let name = indexer.name().to_owned();
            let future = async {
                match tokio::time::timeout(self.config.search_timeout, indexer.search(query)).await
                {
                    Ok(Ok(candidates)) => (name, Ok(candidates)),
                    Ok(Err(error)) => (name, Err(error)),
                    Err(_) => (
                        name,
                        Err(Error::Format(
                            "the tracker did not answer in time".to_owned(),
                        )),
                    ),
                }
            };
            jobs.push(future);
        }

        let results = join_all(jobs).await;
        let mut candidates = Vec::new();
        let mut failures: Vec<IndexerFailure> = Vec::new();
        for (tracker, result) in results {
            match result {
                Ok(found) => candidates.extend(found),
                Err(error) => {
                    tracing::debug!(tracker, error = %error, "tracker search failed");
                    failures.push(IndexerFailure {
                        tracker,
                        error: error.to_string(),
                    });
                }
            }
        }
        (candidates, failures)
    }

    fn cached_raw(&self, key: &str) -> Option<(Vec<TorrentCandidate>, Vec<IndexerFailure>)> {
        let cache = self.search_cache.lock().ok()?;
        let cached = cache.get(key)?;
        (cached.at.elapsed() < SEARCH_TTL)
            .then(|| (cached.candidates.clone(), cached.failures.clone()))
    }

    fn remember_raw(
        &self,
        key: &str,
        candidates: &[TorrentCandidate],
        failures: &[IndexerFailure],
    ) {
        if let Ok(mut cache) = self.search_cache.lock() {
            make_room(&mut cache, key, SEARCH_TTL, |item| item.at);
            cache.insert(
                key.to_owned(),
                RawCached {
                    at: Instant::now(),
                    candidates: candidates.to_vec(),
                    failures: failures.to_vec(),
                },
            );
        }
    }

    /// Searches, probes the best candidates and returns the one worth playing.
    ///
    /// `Ok(None)` is not a failure: it means none of the torrents carried the
    /// chosen voice-over or subtitles, and the caller should use the ordinary
    /// Anixart stream. Errors are reserved for a configured service being
    /// unreachable.
    pub async fn prepare(&self, request: &PrepareRequest) -> Result<Option<Prepared>> {
        let key = cache_key(request);
        if let Some(cached) = self.cached(&key) {
            return Ok(cached);
        }

        let server = self.torrserver.as_ref().ok_or(Error::NoTorrServer)?;
        let report = self.search(&request.query).await;

        let mut considered: Vec<TorrentCandidate> = Vec::new();
        for scored in report.candidates {
            let candidate = scored.candidate;
            if !candidate.exact {
                // Without an original name the old, looser title match is all
                // there is. With one, a candidate must be the same title in
                // the script it is written in; a shared word ("Yuusha") is
                // not enough to play a different anime.
                let threshold = if request.query.original_titles.is_empty() {
                    0.6
                } else {
                    0.85
                };
                if !request.query.titles.is_empty()
                    && crate::rank::title_similarity_for(&candidate.parsed, &request.query)
                        < threshold
                {
                    continue;
                }
                // A named season that is not this one is a different series,
                // not a candidate to probe. A season pack covering it passes.
                if let Some(wanted) = request.query.season
                    && let Some((first, last)) = candidate.parsed.season_span()
                    && !(first..=last).contains(&wanted)
                {
                    continue;
                }
            }
            if candidate.passkey && !self.config.allow_passkey {
                tracing::debug!(
                    tracker = %candidate.tracker,
                    title = %candidate.title,
                    "skipping a passkey link: ratio protection"
                );
                continue;
            }
            if self.config.min_seeders > 0
                && candidate.seeders < self.config.min_seeders
                && !candidate.exact
            {
                continue;
            }
            considered.push(candidate);
            if considered.len() >= self.config.probe_limit.max(1) {
                break;
            }
        }

        if considered.is_empty() {
            self.remember(&key, None);
            return Ok(None);
        }

        let probes = considered
            .iter()
            .map(|candidate| self.probe(server, candidate, request));
        let results = join_all(probes).await;

        let mut prepared: Vec<Prepared> = Vec::new();
        for result in results {
            match result {
                Ok(Some(playable)) => prepared.push(playable),
                Ok(None) => {}
                Err(error) => tracing::debug!(error = %error, "a candidate did not probe"),
            }
        }

        if prepared.is_empty() {
            self.remember(&key, None);
            return Ok(None);
        }

        prepared.sort_by(|a, b| {
            b.quality_score
                .partial_cmp(&a.quality_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let chosen = prepared.swap_remove(0);

        // Keep the chosen torrent available in TorrServer's own list; the
        // other probes are unloaded so a search does not leave a pile of
        // half-used torrents behind.
        for other in &prepared {
            if let Err(error) = server.drop(&other.hash).await {
                tracing::debug!(hash = %other.hash, error = %error, "could not unload a probe");
            }
        }
        let _ = server
            .add(
                chosen_link(&considered, &chosen),
                &AddOptions {
                    title: request
                        .display_title
                        .clone()
                        .or_else(|| Some(chosen.title.clone())),
                    poster: request.poster.clone(),
                    category: request.category.clone(),
                    save_to_db: true,
                },
            )
            .await;

        self.remember(&key, Some(chosen.clone()));
        Ok(Some(chosen))
    }

    async fn probe(
        &self,
        server: &TorrServer,
        candidate: &TorrentCandidate,
        request: &PrepareRequest,
    ) -> Result<Option<Prepared>> {
        let options = AddOptions {
            title: request
                .display_title
                .clone()
                .or_else(|| Some(candidate.title.clone())),
            poster: request.poster.clone(),
            category: request.category.clone(),
            save_to_db: false,
        };
        let added = server.add(candidate.link.as_str(), &options).await?;
        let hash = added.hash_or(candidate.info_hash.as_str());
        if hash.is_empty() {
            return Ok(None);
        }

        let status = match server.wait_ready(&hash, self.config.metadata_timeout).await {
            Ok(status) => status,
            Err(error) => {
                let _ = server.drop(&hash).await;
                return Err(error);
            }
        };

        // The release's own range is the better clue than the query title:
        // the tracker usually states the pack's episodes explicitly.
        let mut file_query = request.query.clone();
        if file_query.range.is_none() {
            file_query.range = Some(candidate.parsed.episodes);
        }
        let file = match select_file(&status.file_stats, &file_query) {
            Ok(file) => file,
            Err(error) => {
                let _ = server.drop(&hash).await;
                return Err(error);
            }
        };

        let media = match server.probe(&hash, file.id).await {
            Ok(media) => media,
            Err(error) => {
                let _ = server.drop(&hash).await;
                return Err(error);
            }
        };

        let audio = match media.select_audio(&request.query.voice, candidate) {
            Some(audio) => audio,
            None => {
                let _ = server.drop(&hash).await;
                return Ok(None);
            }
        };

        let subtitle = media.select_subtitle(&request.query.voice);
        let external_subtitles = if request.query.voice.is_subtitles() && subtitle.is_none() {
            match server.subtitles(&hash, file.id).await {
                Ok(files) => external_subtitles(server, &files, &request.query.voice),
                Err(error) => {
                    tracing::debug!(hash = %hash, error = %error, "no external subtitles");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        if request.query.voice.is_subtitles()
            && subtitle.is_none()
            && external_subtitles.is_empty()
            && !candidate.parsed.hardsub
        {
            let _ = server.drop(&hash).await;
            return Ok(None);
        }

        let height = media.height().max(candidate.parsed.resolution.unwrap_or(0));
        let codec = match media.codec() {
            Codec::Unknown => candidate.parsed.codec,
            codec => codec,
        };
        let bit_depth = media.bit_depth().or(candidate.parsed.bit_depth);
        let hdr = media.hdr();
        let bpp = media.bpp();
        let source = candidate.parsed.source;
        let opening = media.opening();
        let quality_score = prepared_quality(
            request.query.preferred_height,
            height,
            bpp,
            source,
            codec,
            bit_depth,
        );

        let headers = server
            .auth_header()
            .map(|(name, value)| BTreeMap::from([(name, value)]))
            .unwrap_or_default();

        Ok(Some(Prepared {
            tracker: candidate.tracker.clone(),
            title: candidate.title.clone(),
            hash,
            file: file.id,
            url: server.stream_url(&status.hash_or(candidate.info_hash.as_str()), file.id),
            headers,
            height,
            video_bitrate: media.bit_rate(),
            bpp,
            source,
            codec,
            bit_depth,
            hdr,
            media,
            audio: Some(audio),
            subtitle,
            external_subtitles,
            opening,
            hardsub: candidate.parsed.hardsub,
            quality_score,
        }))
    }

    fn cached(&self, key: &str) -> Option<Option<Prepared>> {
        let cache = self.cache.lock().ok()?;
        let cached = cache.get(key)?;
        (cached.at.elapsed() < CACHE_TTL).then(|| cached.prepared.clone())
    }

    fn remember(&self, key: &str, prepared: Option<Prepared>) {
        if let Ok(mut cache) = self.cache.lock() {
            make_room(&mut cache, key, CACHE_TTL, |item| item.at);
            cache.insert(
                key.to_owned(),
                Cached {
                    at: Instant::now(),
                    prepared,
                },
            );
        }
    }
}

fn make_room<T>(
    cache: &mut HashMap<String, T>,
    key: &str,
    ttl: Duration,
    timestamp: impl Fn(&T) -> Instant,
) {
    cache.retain(|_, item| timestamp(item).elapsed() < ttl);
    if cache.len() >= 64
        && !cache.contains_key(key)
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, item)| timestamp(item))
            .map(|(k, _)| k.clone())
    {
        cache.remove(&oldest);
    }
}

fn chosen_link<'a>(candidates: &'a [TorrentCandidate], chosen: &Prepared) -> &'a str {
    candidates
        .iter()
        .find(|candidate| {
            candidate.info_hash.as_str() == chosen.hash || candidate.title == chosen.title
        })
        .map_or("", |candidate| candidate.link.as_str())
}

fn raw_key(query: &SearchQuery) -> String {
    format!("{}|{:?}", query.titles.join("~"), query.anilibria_id)
}

fn cache_key(request: &PrepareRequest) -> String {
    let query = &request.query;
    format!(
        "{}|{:?}|{:?}|{}|{}|{:?}|{:?}",
        query.titles.join("~"),
        query.year,
        query.season,
        query.episode,
        query.voice.display(),
        query.preferred_height,
        query.anilibria_id
    )
}

fn prepared_quality(
    preferred: Option<u32>,
    height: u32,
    bpp: Option<f32>,
    source: SourceKind,
    codec: Codec,
    depth: Option<u8>,
) -> f32 {
    let height = if let Some(preferred) = preferred {
        if height == preferred {
            1.0
        } else if height > preferred {
            0.9
        } else {
            0.55
        }
    } else {
        match height {
            2160.. => 1.0,
            1080..=2159 => 0.85,
            720..=1079 => 0.6,
            480..=719 => 0.3,
            _ => 0.2,
        }
    };
    let bpp = bpp.map_or(0.5, |bpp| (bpp / 0.16).clamp(0.0, 1.0));
    let depth = match depth {
        Some(10 | 12) => 1.0,
        Some(_) => 0.7,
        None => 0.6,
    };

    source.score() * 0.30 + height * 0.30 + bpp * 0.20 + codec.score() * 0.10 + depth * 0.10
}

fn external_subtitles(
    server: &TorrServer,
    files: &[SubtitleFile],
    voice: &Voice,
) -> Vec<ExternalSubtitle> {
    let Voice::Subtitles { language, group } = voice else {
        return Vec::new();
    };

    let mut out: Vec<ExternalSubtitle> = files
        .iter()
        .filter_map(|file| {
            let title = if file.title.trim().is_empty() {
                file.name.clone()
            } else {
                file.title.clone()
            };
            let lower = title.to_lowercase();
            let forced = lower.contains("forced")
                || lower.contains("signs")
                || lower.contains("надпис")
                || lower.contains("song");
            if forced {
                return None;
            }
            let matches_language = language.matches(&file.lang)
                || (file.lang.trim().is_empty() && language.matches(&title));
            if !matches_language {
                return None;
            }
            let url = server.subtitle_url(file, true);
            if url.is_empty() {
                return None;
            }
            Some(ExternalSubtitle {
                title,
                language: file.lang.clone(),
                format: file.format.clone(),
                url,
                forced,
            })
        })
        .collect();

    out.sort_by(|a, b| {
        let in_group = |subtitle: &ExternalSubtitle| {
            group
                .as_ref()
                .map(|group| {
                    let group = crate::candidate::normalize(group);
                    subtitle.title.to_lowercase().contains(&group)
                })
                .unwrap_or(false)
        };
        in_group(b)
            .cmp(&in_group(a))
            .then_with(|| subtitle_format_rank(&b.format).cmp(&subtitle_format_rank(&a.format)))
    });
    out
}

fn subtitle_format_rank(format: &str) -> u8 {
    match format.to_ascii_lowercase().as_str() {
        "ass" | "ssa" => 3,
        "vtt" => 2,
        "srt" => 1,
        _ => 0,
    }
}

static SXXEXX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)s(\d{1,2})[ ._-]?e(\d{1,3})").expect("static pattern"));
static SEASON_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:s(\d{1,2})|season\s*(\d{1,2})|(\d{1,2})\s*сезон)")
        .expect("static pattern")
});
static EPISODE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:e|ep|episode|серия|эпизод)\s*[._-]?\s*(\d{1,3})(?:[^0-9]|$)")
        .expect("static pattern")
});
static NUMBER_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s._-])(\d{1,3})(?:[\s._\-\[]|$)").expect("static pattern")
});

/// Chooses the file for the requested episode.
///
/// A season pack is the normal case, and the episode is usually in the file
/// name. When it is not, the files are ordered: a pack whose file count
/// matches the title's range is assumed to be in episode order. Anything the
/// two rules disagree about is an error — playing the wrong episode is worse
/// than falling back to the ordinary stream.
pub fn select_file(files: &[FileStat], query: &SearchQuery) -> Result<FileStat> {
    let mut videos: Vec<&FileStat> = files
        .iter()
        .filter(|file| file.is_video() && !is_extra(&file.path))
        .collect();
    if videos.is_empty() {
        return Err(Error::NoFile {
            episode: query.episode,
        });
    }
    if videos.len() == 1 {
        return Ok(videos[0].clone());
    }

    let wanted = if query.episode > 0 {
        query.episode as u32
    } else {
        1
    };

    let mut exact: Vec<&FileStat> = Vec::new();
    for video in &videos {
        let (season, episode) = numbers(video.file_name(), &video.path);
        if let (Some(file_season), Some(wanted_season)) = (season, query.season)
            && file_season != wanted_season
        {
            continue;
        }
        if episode == Some(wanted) {
            exact.push(video);
        }
    }
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        exact.sort_by_key(|file| file.length);
        return Ok(exact.pop().expect("at least one").clone());
    }

    let range = query.range.unwrap_or_else(|| {
        query
            .titles
            .first()
            .map(|title| parse_title(title, None).episodes)
            .unwrap_or_default()
    });
    if range.kind == RangeKind::Episodes && range.first > 0 {
        let offset = wanted.saturating_sub(range.first) as usize;
        let expected = (range.last - range.first + 1) as usize;
        if videos.len() == expected
            && let Some(file) = videos.get(offset)
        {
            return Ok((*file).clone());
        }
    }

    // A movie has no episode numbers; the largest file is the feature.
    if range.kind == RangeKind::Movie || videos.len() == 1 {
        videos.sort_by_key(|file| file.length);
        return Ok(videos.pop().expect("at least one").clone());
    }

    Err(Error::NoFile {
        episode: query.episode,
    })
}

fn numbers(name: &str, path: &str) -> (Option<u16>, Option<u32>) {
    if let Some(caps) = SXXEXX.captures(path) {
        return (caps[1].parse().ok(), caps[2].parse().ok());
    }

    let season = SEASON_PATH.captures(path).and_then(|caps| {
        caps.iter()
            .skip(1)
            .flatten()
            .find_map(|group| group.as_str().parse().ok())
    });

    let episode = EPISODE_NAME
        .captures(name)
        .and_then(|caps| caps[1].parse().ok())
        .or_else(|| {
            // The last plausible number is the episode: "Show - 05 [1080p]"
            // offers 05 before 1080. Numbers followed by a technical unit
            // ("10bit", "1080p", "23fps") are not episodes.
            let mut value = None;
            for caps in NUMBER_NAME.captures_iter(name) {
                let Some(whole) = caps.get(0) else { continue };
                let rest = name[whole.end()..].trim_start().to_ascii_lowercase();
                if [
                    "bit",
                    "p",
                    "fps",
                    "kbps",
                    "mbps",
                    "hz",
                    "ch",
                    "кадра",
                    "кадр",
                ]
                .iter()
                .any(|unit| rest.starts_with(unit))
                {
                    continue;
                }
                if let Ok(number) = caps[1].parse::<u32>()
                    && plausible_episode(number)
                {
                    value = Some(number);
                }
            }
            value
        });

    (season, episode)
}

fn plausible_episode(number: u32) -> bool {
    const NOT_EPISODES: &[u32] = &[264, 265, 480, 576, 720, 1080, 2160];
    (1..=999).contains(&number) && !NOT_EPISODES.contains(&number)
}

fn is_extra(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        "sample", "trailer", "preview", "menu", "ncop", "nc ed", "clean",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_drops_expired_then_oldest_and_keeps_replacements() {
        let now = Instant::now();
        let ttl = Duration::from_secs(60);
        let mut cache: HashMap<_, _> = (0..64).map(|i| (i.to_string(), now)).collect();
        cache.insert("0".into(), now - Duration::from_secs(1));
        cache.insert("expired".into(), now - ttl);
        make_room(&mut cache, "1", ttl, |t| *t);
        assert!(!cache.contains_key("expired"));
        assert_eq!(cache.len(), 64);
        make_room(&mut cache, "new", ttl, |t| *t);
        assert!(!cache.contains_key("0"));
        assert_eq!(cache.len(), 63);
    }
    use crate::query::{SubtitleLanguage, Voice};
    use crate::types::EpisodeRange;

    fn file(id: i32, path: &str) -> FileStat {
        FileStat {
            id,
            path: path.to_owned(),
            length: 1_000_000,
        }
    }

    fn query(episode: i32, range: Option<EpisodeRange>) -> SearchQuery {
        let mut query = SearchQuery::new(
            ["High School DxD New"],
            episode,
            Voice::Dub {
                name: "AniLibria".to_owned(),
            },
        );
        query.range = range;
        query
    }

    #[test]
    fn an_episode_number_in_the_file_name_wins() {
        let files = vec![
            file(1, "Show/High School DxD New - 01 [1080p].mkv"),
            file(2, "Show/High School DxD New - 05 [1080p].mkv"),
            file(3, "Show/High School DxD New - 12 [1080p].mkv"),
        ];
        let selected = select_file(&files, &query(5, None)).unwrap();
        assert_eq!(selected.id, 2);
    }

    #[test]
    fn a_numbered_pack_without_names_is_read_in_order() {
        let files = vec![
            file(1, "Show/01.mkv"),
            file(2, "Show/02.mkv"),
            file(3, "Show/03.mkv"),
        ];
        let range = EpisodeRange {
            first: 1,
            last: 3,
            kind: RangeKind::Episodes,
        };
        let selected = select_file(&files, &query(2, Some(range))).unwrap();
        assert_eq!(selected.id, 2);
    }

    #[test]
    fn extras_are_not_episodes() {
        let files = vec![
            file(1, "Show/01.mkv"),
            file(2, "Show/sample.mkv"),
            file(3, "Show/02.mkv"),
        ];
        let range = EpisodeRange {
            first: 1,
            last: 2,
            kind: RangeKind::Episodes,
        };
        let selected = select_file(&files, &query(2, Some(range))).unwrap();
        assert_eq!(selected.id, 3);
    }

    #[test]
    fn a_movie_is_the_largest_file() {
        let files = vec![file(1, "Movie/extras.mkv"), file(2, "Movie/feature.mkv")];
        let mut files = files;
        files[0].length = 100;
        let selected = select_file(&files, &query(1, Some(EpisodeRange::movie()))).unwrap();
        assert_eq!(selected.id, 2);
    }

    #[test]
    fn an_episode_that_is_not_in_the_pack_is_an_error_not_a_guess() {
        let files = vec![file(1, "Show/01.mkv"), file(2, "Show/02.mkv")];
        let range = EpisodeRange {
            first: 3,
            last: 4,
            kind: RangeKind::Episodes,
        };
        assert!(select_file(&files, &query(9, Some(range))).is_err());
    }

    #[test]
    fn a_subtitle_voice_is_a_language_requirement() {
        let voice = Voice::Subtitles {
            language: SubtitleLanguage::Russian,
            group: Some("Crunchyroll".to_owned()),
        };
        assert!(voice.is_subtitles());
    }
}

#[cfg(test)]
mod prepare_tests {
    use super::*;
    use async_trait::async_trait;
    use wiremock::matchers::{body_json, body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::candidate::{TorrentLink, parse_title};
    use crate::query::{SubtitleLanguage, Voice};
    use crate::types::InfoHash;

    const MEDIA: &str = r#"{
      "streams": [
        {"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080,
         "pix_fmt": "yuv420p10le", "avg_frame_rate": "24000/1001", "bit_rate": "6000000"},
        {"index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2, "bit_rate": "192000",
         "tags": {"language": "rus", "title": "AniLiberty"}}
      ],
      "format": {"duration": "1400.000000", "bit_rate": "6200000"}
    }"#;

    const MEDIA_GENERIC: &str = r#"{
      "streams": [
        {"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080,
         "pix_fmt": "yuv420p10le", "avg_frame_rate": "24000/1001", "bit_rate": "6000000"},
        {"index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2,
         "tags": {"language": "rus", "title": "Дубляжная"}}
      ],
      "format": {"duration": "1400.000000", "bit_rate": "6200000"}
    }"#;

    const MEDIA_SUBS: &str = r#"{
      "streams": [
        {"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080,
         "pix_fmt": "yuv420p10le", "avg_frame_rate": "24000/1001", "bit_rate": "6000000"},
        {"index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2,
         "tags": {"language": "jpn", "title": "Japanese"}}
      ],
      "format": {"duration": "1400.000000", "bit_rate": "6200000"}
    }"#;

    struct Fixed(Vec<TorrentCandidate>);

    #[async_trait]
    impl Indexer for Fixed {
        fn name(&self) -> &str {
            "Fixed"
        }

        async fn search(&self, _: &SearchQuery) -> Result<Vec<TorrentCandidate>> {
            Ok(self.0.clone())
        }
    }

    struct Probe {
        name: &'static str,
        reachable: bool,
    }

    #[async_trait]
    impl Indexer for Probe {
        fn name(&self) -> &str {
            self.name
        }

        async fn search(&self, _: &SearchQuery) -> Result<Vec<TorrentCandidate>> {
            Ok(Vec::new())
        }

        async fn check(&self) -> Result<()> {
            if self.reachable {
                Ok(())
            } else {
                Err(Error::Blocked {
                    tracker: "test",
                    detail: "blocked".to_owned(),
                })
            }
        }
    }

    #[tokio::test]
    async fn source_status_reports_each_tracker() {
        let service = TorrentService::with_indexers(
            reqwest::Client::new(),
            Config::default(),
            vec![
                Arc::new(Probe {
                    name: "AniLibria",
                    reachable: true,
                }),
                Arc::new(Probe {
                    name: "Rutor",
                    reachable: false,
                }),
            ],
        );
        let statuses = service.check_sources().await;
        assert_eq!(statuses.len(), 2);
        assert!(statuses[0].reachable);
        assert!(!statuses[1].reachable);
        assert!(statuses[1].detail.contains("blocked"));
    }

    fn candidate(title: &str) -> TorrentCandidate {
        let mut candidate = TorrentCandidate::new(
            Tracker::Rutor,
            title,
            TorrentLink::Magnet("magnet:?xt=urn:btih:abcdef".to_owned()),
        );
        candidate.info_hash = InfoHash::new("abcdef");
        candidate.parsed = parse_title(title, None);
        candidate.seeders = 10;
        candidate
    }

    fn config(server: &MockServer) -> Config {
        Config {
            torrserver: Some(TorrServerConfig {
                base_url: server.uri(),
                ..TorrServerConfig::default()
            }),
            probe_limit: 1,
            ..Config::default()
        }
    }

    async fn mount_torrent(server: &MockServer, media: &str) {
        Mock::given(method("POST"))
            .and(path("/torrents"))
            .and(body_string_contains("\"action\":\"add\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "hash": "abcdef",
                "stat": 1,
                "file_stats": []
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/torrents"))
            .and(body_json(
                serde_json::json!({ "action": "get", "hash": "abcdef" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "hash": "abcdef",
                "stat": 3,
                "file_stats": [{"id": 1, "path": "Show/01.mkv", "length": 1000}]
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/ffp/abcdef/1"))
            .respond_with(ResponseTemplate::new(200).set_body_string(media))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn the_chosen_studio_is_found_and_played_from_torrent() {
        let server = MockServer::start().await;
        mount_torrent(&server, MEDIA).await;
        Mock::given(method("POST"))
            .and(path("/torrents"))
            .and(body_json(
                serde_json::json!({ "action": "drop", "hash": "abcdef" }),
            ))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let service = TorrentService::with_indexers(
            reqwest::Client::new(),
            config(&server),
            vec![Arc::new(Fixed(vec![candidate(
                "Show [BDRip 1080p] | AniLibria",
            )]))],
        );
        let request = PrepareRequest::new(SearchQuery::new(
            ["Show"],
            1,
            Voice::Dub {
                name: "AniLibria".to_owned(),
            },
        ));

        let prepared = service
            .prepare(&request)
            .await
            .unwrap()
            .expect("a playable torrent");
        assert_eq!(prepared.hash, "abcdef");
        assert_eq!(prepared.file, 1);
        assert_eq!(prepared.url, format!("{}/play/abcdef/1", server.uri()));
        assert_eq!(prepared.height, 1080);
        assert_eq!(prepared.audio.as_ref().unwrap().title, "AniLiberty");
        assert!(prepared.quality_label().contains("1080p"));
        assert!(prepared.quality_score() > 0.5);
    }

    #[tokio::test]
    async fn a_release_without_the_studio_is_rejected_and_unloaded() {
        let server = MockServer::start().await;
        mount_torrent(&server, MEDIA_GENERIC).await;
        Mock::given(method("POST"))
            .and(path("/torrents"))
            .and(body_json(
                serde_json::json!({ "action": "drop", "hash": "abcdef" }),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let service = TorrentService::with_indexers(
            reqwest::Client::new(),
            config(&server),
            vec![Arc::new(Fixed(vec![candidate(
                "Show [BDRip 1080p] | AniDUB",
            )]))],
        );
        let request = PrepareRequest::new(SearchQuery::new(
            ["Show"],
            1,
            Voice::Dub {
                name: "Studio Band".to_owned(),
            },
        ));

        assert!(service.prepare(&request).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_subtitle_release_can_use_an_external_subtitle_file() {
        let server = MockServer::start().await;
        mount_torrent(&server, MEDIA_SUBS).await;
        Mock::given(method("GET"))
            .and(path("/subs/abcdef/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "index": 6,
                    "name": "ep01.ass",
                    "title": "Russian | Full",
                    "lang": "rus",
                    "format": "ass",
                    "url": "/subs/abcdef/1?track=6"
                }
            ])))
            .mount(&server)
            .await;

        let service = TorrentService::with_indexers(
            reqwest::Client::new(),
            config(&server),
            vec![Arc::new(Fixed(vec![candidate(
                "Show [BDRip 1080p] | Rus sub",
            )]))],
        );
        let request = PrepareRequest::new(SearchQuery::new(
            ["Show"],
            1,
            Voice::Subtitles {
                language: SubtitleLanguage::Russian,
                group: None,
            },
        ));

        let prepared = service
            .prepare(&request)
            .await
            .unwrap()
            .expect("subtitles found");
        assert_eq!(prepared.audio.as_ref().unwrap().title, "Japanese");
        assert!(prepared.subtitle.is_none());
        assert_eq!(prepared.external_subtitles.len(), 1);
        assert!(
            prepared.external_subtitles[0]
                .url
                .ends_with("format=original")
        );
    }

    #[tokio::test]
    async fn a_different_season_is_not_probed() {
        let server = MockServer::start().await;
        let service = TorrentService::with_indexers(
            reqwest::Client::new(),
            config(&server),
            vec![Arc::new(Fixed(vec![candidate(
                "Show Hero [S04] (2018) BDRip 1080p | AniLibria",
            )]))],
        );
        let request = PrepareRequest::new(
            SearchQuery::new(
                ["Show New"],
                1,
                Voice::Dub {
                    name: "AniLibria".to_owned(),
                },
            )
            .with_season(Some(2)),
        );
        assert!(service.prepare(&request).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_passkey_link_is_skipped_before_torrserver_is_asked() {
        let server = MockServer::start().await;
        let mut private = candidate("Show [BDRip 1080p] | AniLibria");
        private.passkey = true;

        let service = TorrentService::with_indexers(
            reqwest::Client::new(),
            config(&server),
            vec![Arc::new(Fixed(vec![private]))],
        );
        let request = PrepareRequest::new(SearchQuery::new(
            ["Show"],
            1,
            Voice::Dub {
                name: "AniLibria".to_owned(),
            },
        ));

        assert!(service.prepare(&request).await.unwrap().is_none());
    }
}
