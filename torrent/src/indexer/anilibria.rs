// SPDX-License-Identifier: GPL-3.0-or-later

//! AniLibria's public API.
//!
//! This is the one source that can be exact: the voice-over list in Anixart
//! carries the AniLibria release id in its embed URL (`iframe.php?id=570`),
//! and `/anime/torrents/release/570` returns the magnets for that very
//! release. No title matching, no season guessing. The catch is the one the
//! viewer already knows: these torrents are AniLibria's own voice, not other
//! studios'.

use std::sync::Mutex;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use crate::candidate::{TorrentCandidate, TorrentLink, parse_title};
use crate::indexer::Indexer;
use crate::query::SearchQuery;
use crate::types::{Codec, Error, InfoHash, Result, SourceKind, Tracker, USER_AGENT};

const DEFAULT_BASES: &[&str] = &[
    "https://anilibria.top/api/v1",
    "https://aniliberty.top/api/v1",
];

pub struct AniLibria {
    http: reqwest::Client,
    bases: Vec<String>,
    /// The mirror that worked last time, tried first next time.
    preferred: Mutex<Option<String>>,
}

impl AniLibria {
    #[must_use]
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            bases: DEFAULT_BASES
                .iter()
                .map(|base| base.trim_end_matches('/').to_owned())
                .collect(),
            preferred: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_base(http: reqwest::Client, base: impl Into<String>) -> Self {
        Self {
            http,
            bases: vec![base.into().trim_end_matches('/').to_owned()],
            preferred: Mutex::new(None),
        }
    }

    /// The magnets for one AniLibria release id. `exact` is true: this is the
    /// release the catalogue named, not a title search result.
    pub async fn torrents_for_release(&self, release_id: i64) -> Result<Vec<TorrentCandidate>> {
        let path = format!("/anime/torrents/release/{release_id}");
        let value = self.get_json(&path).await?;
        let list = value
            .as_array()
            .cloned()
            .or_else(|| value.get("data")?.as_array().cloned())
            .unwrap_or_default();

        let mut out = Vec::new();
        for item in list {
            let Ok(dto) = serde_json::from_value::<TorrentDto>(item) else {
                continue;
            };
            if let Some(candidate) = dto.into_candidate(release_id, true) {
                out.push(candidate);
            }
        }
        Ok(out)
    }

    /// Title search, used when the catalogue did not hand over an AniLibria
    /// id. The API's own search is a convenient way to find the release; the
    /// torrents themselves are still fetched by id.
    pub async fn search_releases(&self, query: &str) -> Result<Vec<ReleaseDto>> {
        let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let value = self
            .get_json(&format!("/app/search/releases?query={encoded}"))
            .await?;
        // The endpoint answers with a bare array today; accept a `data`
        // wrapper too, since the other listing endpoints already use one.
        let value = value.get("data").cloned().unwrap_or(value);
        Ok(serde_json::from_value(value).unwrap_or_default())
    }

    async fn get_json(&self, path: &str) -> Result<Value> {
        let preferred = self.preferred.lock().ok().and_then(|base| base.clone());
        let mut bases = self.bases.clone();
        if let Some(preferred) = &preferred {
            bases.sort_by_key(|base| base != preferred);
        }

        let mut last = None;
        for base in bases {
            match self.get_json_at(&base, path).await {
                Ok(value) => {
                    if let Ok(mut preferred) = self.preferred.lock() {
                        *preferred = Some(base);
                    }
                    return Ok(value);
                }
                Err(error) if retryable(&error) => last = Some(error),
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| Error::Format("AniLibria has no reachable mirror".to_owned())))
    }

    async fn get_json_at(&self, base: &str, path: &str) -> Result<Value> {
        let response = self
            .http
            .get(format!("{base}{path}"))
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await?;

        match response.status() {
            status if status.is_success() => super::json(response).await,
            reqwest::StatusCode::NOT_FOUND => Ok(Value::Array(Vec::new())),
            reqwest::StatusCode::TOO_MANY_REQUESTS => Err(Error::Blocked {
                tracker: "AniLibria",
                detail: "rate limited".to_owned(),
            }),
            status => Err(Error::Http {
                what: "AniLibria",
                status,
            }),
        }
    }
}

fn retryable(error: &Error) -> bool {
    match error {
        Error::Network(_) | Error::Blocked { .. } => true,
        Error::Http { status, .. } => {
            status.is_server_error()
                || *status == reqwest::StatusCode::FORBIDDEN
                || *status == reqwest::StatusCode::TOO_MANY_REQUESTS
        }
        _ => false,
    }
}

#[async_trait]
impl Indexer for AniLibria {
    fn name(&self) -> &str {
        "AniLibria"
    }

    async fn check(&self) -> Result<()> {
        // The smallest public listing: a few kilobytes, no search terms.
        self.get_json("/anime/releases/latest?limit=1").await?;
        Ok(())
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<TorrentCandidate>> {
        if let Some(id) = query.anilibria_id {
            let exact = self.torrents_for_release(id).await?;
            if !exact.is_empty() {
                return Ok(exact);
            }
            // The release may exist in AniLibria without a torrent under that
            // id; the title search below is the fallback.
        }

        // English/original names are the stable ones across catalogues. The
        // Russian localization differs between Anixart and AniLibria, and
        // searching it can return a different "Yuusha" anime entirely.
        let search_titles = if query.original_titles.is_empty() {
            &query.titles
        } else {
            &query.original_titles
        };
        // Only the first two names are worth asking about; a search per
        // alternative title would be noise.
        let mut releases: Vec<ReleaseDto> = Vec::new();
        for title in search_titles.iter().take(2) {
            let found = self.search_releases(title).await?;
            for release in found {
                if releases.iter().all(|known| known.id != release.id) {
                    releases.push(release);
                }
            }
        }

        // The API's search is fuzzy; keep only releases whose names are the
        // same title. The old fallback to the first fuzzy results is how
        // "Yuusha, Yamemasu" played "Yuusha ga Shinda!".
        let mut filtered: Vec<ReleaseDto> = releases
            .into_iter()
            .filter(|release| {
                search_titles.is_empty()
                    || search_titles.iter().any(|title| {
                        release
                            .all_names()
                            .iter()
                            .any(|name| crate::rank::strong_title_match(name, title))
                    })
            })
            .collect();
        if filtered.is_empty() {
            return Ok(Vec::new());
        }
        filtered.truncate(2);

        let mut out = Vec::new();
        for release in filtered {
            if let Ok(candidates) = self.torrents_for_release(release.id).await {
                out.extend(candidates);
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct Named {
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

impl Named {
    fn text(&self) -> Option<&str> {
        self.description
            .as_deref()
            .or(self.value.as_deref())
            .or(self.label.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
}

#[derive(Debug, Clone, Deserialize)]
struct TorrentDto {
    #[serde(default)]
    hash: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    label: String,
    #[serde(default)]
    magnet: String,
    #[serde(default)]
    seeders: u32,
    #[serde(default)]
    leechers: u32,
    #[serde(default, rename = "type")]
    kind: Named,
    #[serde(default)]
    quality: Named,
    #[serde(default)]
    codec: Named,
    #[serde(default)]
    color: Named,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    is_hardsub: bool,
}

impl TorrentDto {
    fn into_candidate(self, release_id: i64, exact: bool) -> Option<TorrentCandidate> {
        if self.label.trim().is_empty() && self.hash.trim().is_empty() {
            return None;
        }

        let mut info_hash = InfoHash::new(&self.hash);
        let magnet = if self.magnet.trim().is_empty() {
            if info_hash.is_empty() {
                return None;
            }
            let dn: String = url::form_urlencoded::byte_serialize(self.label.as_bytes()).collect();
            format!(
                "magnet:?xt=urn:btih:{}&dn={dn}&tr=http%3A%2F%2Ftr.libria.fun%3A2710%2Fannounce",
                info_hash.as_str()
            )
        } else {
            self.magnet.clone()
        };
        if info_hash.is_empty() {
            info_hash = InfoHash::from_magnet(&magnet).unwrap_or_else(|| InfoHash::new(""));
        }

        let mut parsed = parse_title(&self.label, self.description.as_deref());
        parsed.resolution = self
            .quality
            .text()
            .and_then(|quality| quality.trim_end_matches('p').parse().ok())
            .or(parsed.resolution);
        if let Some(source) = source_kind(self.kind.text()) {
            parsed.source = source;
        }
        if let Some(codec) = codec_kind(self.codec.text()) {
            parsed.codec = codec;
        }
        if let Some(depth) = bit_depth(self.color.text()) {
            parsed.bit_depth = Some(depth);
        }
        if self.is_hardsub {
            parsed.hardsub = true;
            parsed.has_subtitles = true;
        }
        // These are AniLibria's own voice-over releases. Saying so here is
        // what lets the probe reject them for an AniDub request and prefer
        // them for an AniLibria one.
        if !parsed.audio.iter().any(|name| name.as_str() == "AniLibria") {
            parsed.audio.push("AniLibria".to_owned());
        }

        let mut candidate =
            TorrentCandidate::new(Tracker::AniLibria, self.label, TorrentLink::Magnet(magnet));
        candidate.info_hash = info_hash;
        candidate.size = self.size;
        candidate.seeders = self.seeders;
        candidate.leechers = self.leechers;
        candidate.parsed = parsed;
        candidate.exact = exact;
        candidate.page = Some(format!("https://anilibria.top/anime/releases/{release_id}"));
        Some(candidate)
    }
}

fn source_kind(value: Option<&str>) -> Option<SourceKind> {
    let value = value?.to_ascii_lowercase();
    Some(match value.as_str() {
        "bdremux" | "bd-remux" => SourceKind::BdRemux,
        "bdrip" | "bd-rip" => SourceKind::BdRip,
        "web-dl" | "webdl" => SourceKind::WebDl,
        "webrip" | "web-rip" => SourceKind::WebRip,
        "hdtvrip" | "hdtv" => SourceKind::HdTvRip,
        "dvdrip" => SourceKind::DvdRip,
        "tvrip" => SourceKind::TvRip,
        _ => return None,
    })
}

fn codec_kind(value: Option<&str>) -> Option<Codec> {
    let value = value?.to_ascii_lowercase();
    Some(match value.as_str() {
        "hevc" | "h265" | "h.265" | "x265" => Codec::Hevc,
        "av1" => Codec::Av1,
        "avc" | "h264" | "h.264" | "x264" => Codec::Avc,
        _ => return None,
    })
}

fn bit_depth(value: Option<&str>) -> Option<u8> {
    let value = value?.to_ascii_lowercase();
    if value.contains("12") {
        Some(12)
    } else if value.contains("10") {
        Some(10)
    } else if value.contains('8') {
        Some(8)
    } else {
        None
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseDto {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub name: NameDto,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub episodes_total: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct NameDto {
    #[serde(default)]
    pub main: String,
    #[serde(default)]
    pub english: String,
    #[serde(default)]
    pub alternative: Option<String>,
}

impl ReleaseDto {
    #[must_use]
    pub fn all_names(&self) -> Vec<String> {
        [self.name.main.clone(), self.name.english.clone()]
            .into_iter()
            .chain(self.name.alternative.clone())
            .filter(|name| !name.trim().is_empty())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn anilibria_torrents_are_mapped_with_their_quality_and_tracks() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anime/torrents/release/570"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 123,
                    "hash": "8bbec057582b57cd4193240023ee61392b36df8c",
                    "size": 4914506149u64,
                    "type": {"value": "HDTVRip", "description": "HDTVRip"},
                    "label": "High School DxD New - AniLiberty.TOP [HDTVRip 720p][AVC][1-13]",
                    "magnet": "magnet:?xt=urn:btih:8bbec057582b57cd4193240023ee61392b36df8c&dn=x",
                    "seeders": 26,
                    "leechers": 1,
                    "quality": {"value": "720p", "description": "720p"},
                    "codec": {"value": "x264/AVC", "label": "AVC"},
                    "color": {"value": "8bit", "description": "8-bit"},
                    "description": "1-13",
                    "is_hardsub": false
                }
            ])))
            .mount(&server)
            .await;

        let indexer = AniLibria::with_base(reqwest::Client::new(), server.uri());
        let torrents = indexer.torrents_for_release(570).await.unwrap();
        assert_eq!(torrents.len(), 1);

        let torrent = &torrents[0];
        assert_eq!(torrent.tracker, Tracker::AniLibria);
        assert_eq!(
            torrent.info_hash.as_str(),
            "8bbec057582b57cd4193240023ee61392b36df8c"
        );
        assert_eq!(torrent.parsed.resolution, Some(720));
        assert_eq!(torrent.parsed.source, SourceKind::HdTvRip);
        assert_eq!(torrent.parsed.episodes.first, 1);
        assert_eq!(torrent.parsed.episodes.last, 13);
        assert!(torrent.parsed.names_audio("AniLibria"));
        assert!(torrent.exact);
    }

    #[tokio::test]
    async fn a_missing_release_is_empty_rather_than_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anime/torrents/release/1"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let indexer = AniLibria::with_base(reqwest::Client::new(), server.uri());
        assert!(indexer.torrents_for_release(1).await.unwrap().is_empty());
    }
}
