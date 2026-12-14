// SPDX-License-Identifier: GPL-3.0-or-later

//! Prowlarr, for the trackers that cannot be parsed politely.
//!
//! RuTracker answers a plain HTTP client with Cloudflare's challenge, and
//! Kinozal wants a login before it will show a magnet. Prowlarr already solves
//! both for the people who use it, so the app asks Prowlarr instead of
//! pretending those sites are ordinary pages. The API key is Prowlarr's, not
//! a tracker's.

use async_trait::async_trait;
use serde::Deserialize;

use crate::candidate::{TorrentCandidate, TorrentLink, parse_title};
use crate::indexer::Indexer;
use crate::query::SearchQuery;
use crate::types::{Error, InfoHash, Result, Tracker, USER_AGENT, magnet_has_passkey};

const DEFAULT_BASE: &str = "http://127.0.0.1:9696";

#[derive(Debug, Clone)]
pub struct ProwlarrConfig {
    pub base_url: String,
    pub api_key: String,
}

impl Default for ProwlarrConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE.to_owned(),
            api_key: String::new(),
        }
    }
}

pub struct Prowlarr {
    http: std::sync::OnceLock<reqwest::Client>,
    base: String,
    api_key: String,
}

impl Prowlarr {
    #[must_use]
    pub fn new(config: ProwlarrConfig) -> Self {
        Self {
            http: std::sync::OnceLock::new(),
            base: config.base_url.trim_end_matches('/').to_owned(),
            api_key: config.api_key,
        }
    }

    // The shared tracker client follows redirects; never attach a key to it.
    fn http(&self) -> Result<&reqwest::Client> {
        if let Some(http) = self.http.get() {
            return Ok(http);
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(self.http.get_or_init(|| http))
    }

    async fn search_one(&self, query: &str) -> Result<Vec<SearchResult>> {
        let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let response = self
            .http()?
            .get(format!(
                "{}/api/v1/search?query={encoded}&type=search",
                self.base
            ))
            .header("X-Api-Key", &self.api_key)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await?;

        match response.status() {
            status if status.is_success() => super::json(response).await,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                Err(Error::Blocked {
                    tracker: "Prowlarr",
                    detail: "the API key was refused".to_owned(),
                })
            }
            status => Err(Error::Http {
                what: "Prowlarr",
                status,
            }),
        }
    }
}

#[async_trait]
impl Indexer for Prowlarr {
    fn name(&self) -> &str {
        "Prowlarr"
    }

    async fn check(&self) -> Result<()> {
        let response = self
            .http()?
            .get(format!("{}/api/v1/system/status", self.base))
            .header("X-Api-Key", &self.api_key)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await?;
        match response.status() {
            status if status.is_success() => Ok(()),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                Err(Error::Blocked {
                    tracker: "Prowlarr",
                    detail: "the API key was refused".to_owned(),
                })
            }
            status => Err(Error::Http {
                what: "Prowlarr",
                status,
            }),
        }
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<TorrentCandidate>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for title in query.titles.iter().take(2) {
            let results = self.search_one(title).await?;
            for result in results {
                let Some(candidate) = result.into_candidate() else {
                    continue;
                };
                let key = candidate.key();
                if seen.insert(key) {
                    out.push(candidate);
                }
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    size: Option<i64>,
    #[serde(default)]
    seeders: Option<i32>,
    #[serde(default)]
    leechers: Option<i32>,
    #[serde(default)]
    magnet_url: Option<String>,
    #[serde(default)]
    download_url: Option<String>,
    #[serde(default)]
    info_url: Option<String>,
    #[serde(default)]
    indexer: String,
    #[serde(default)]
    protocol: String,
    #[serde(default)]
    guid: Option<String>,
}

impl SearchResult {
    fn into_candidate(self) -> Option<TorrentCandidate> {
        if !self.protocol.is_empty() && !self.protocol.eq_ignore_ascii_case("torrent") {
            return None;
        }
        let title = self.title.trim().to_owned();
        if title.is_empty() {
            return None;
        }

        let magnet = self
            .magnet_url
            .as_deref()
            .map(str::trim)
            .filter(|url| url.starts_with("magnet:"))
            .map(str::to_owned);
        let download = self
            .download_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned);

        let (link, passkey) = match (magnet, download) {
            (Some(magnet), _) => {
                let passkey = magnet_has_passkey(&magnet);
                (TorrentLink::Magnet(magnet), passkey)
            }
            // A Prowlarr download URL behind an account may carry the
            // tracker's passkey. Treating it as sensitive is the only safe
            // default; the caller can allow it explicitly.
            (None, Some(download)) => (TorrentLink::Url(download), true),
            (None, None) => return None,
        };

        let mut candidate = TorrentCandidate::new(
            Tracker::Prowlarr(if self.indexer.is_empty() {
                "Prowlarr".to_owned()
            } else {
                self.indexer
            }),
            title,
            link,
        );
        candidate.info_hash = candidate
            .link
            .magnet()
            .and_then(InfoHash::from_magnet)
            .unwrap_or_else(|| InfoHash::new(""));
        candidate.size = self.size.and_then(|size| u64::try_from(size).ok());
        candidate.seeders = self
            .seeders
            .and_then(|seeders| u32::try_from(seeders).ok())
            .unwrap_or(0);
        candidate.leechers = self
            .leechers
            .and_then(|leechers| u32::try_from(leechers).ok())
            .unwrap_or(0);
        candidate.page = self.info_url.or(self.guid);
        candidate.passkey = passkey;
        candidate.parsed = parse_title(&candidate.title, None);
        Some(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn status_and_search_do_not_forward_the_api_key() {
        let server = MockServer::start().await;
        let other = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&other)
            .await;
        Mock::given(header("X-Api-Key", "fixture"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", other.uri()))
            .expect(2)
            .mount(&server)
            .await;
        let indexer = Prowlarr::new(ProwlarrConfig {
            base_url: server.uri(),
            api_key: "fixture".into(),
        });
        assert!(indexer.check().await.is_err());
        assert!(indexer.search_one("title").await.is_err());
    }

    #[tokio::test]
    async fn a_prowlarr_result_keeps_its_indexer_and_magnet() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/search"))
            .and(query_param("type", "search"))
            .and(query_param("query", "High School DxD"))
            .and(header("X-Api-Key", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "title": "High School DxD New [BDRip 1080p] | AniLibria",
                    "size": 10_000_000_000u64,
                    "seeders": 30,
                    "leechers": 2,
                    "magnetUrl": "magnet:?xt=urn:btih:abcdef&tr=udp%3A%2F%2Ftracker.example%2Fannounce",
                    "downloadUrl": "http://prowlarr/download",
                    "infoUrl": "https://rutracker.org/forum/viewtopic.php?t=1",
                    "indexer": "RuTracker",
                    "protocol": "torrent",
                    "guid": "guid"
                }
            ])))
            .mount(&server)
            .await;

        let prowlarr = Prowlarr::new(ProwlarrConfig {
            base_url: server.uri(),
            api_key: "secret".to_owned(),
        });
        let query = SearchQuery::new(
            ["High School DxD"],
            1,
            crate::query::Voice::Dub {
                name: "AniLibria".to_owned(),
            },
        );
        let candidates = prowlarr.search(&query).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].tracker,
            Tracker::Prowlarr("RuTracker".to_owned())
        );
        assert_eq!(candidates[0].seeders, 30);
        assert!(!candidates[0].passkey);
    }

    #[tokio::test]
    async fn a_download_url_without_a_magnet_is_treated_as_sensitive() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "title": "Show [BDRip 1080p]",
                    "size": 1,
                    "seeders": 1,
                    "leechers": 0,
                    "downloadUrl": "http://prowlarr/api/v1/indexer/1/download/1",
                    "indexer": "Kinozal",
                    "protocol": "torrent"
                }
            ])))
            .mount(&server)
            .await;

        let prowlarr = Prowlarr::new(ProwlarrConfig {
            base_url: server.uri(),
            api_key: "secret".to_owned(),
        });
        let candidates = prowlarr
            .search(&SearchQuery::new(
                ["Show"],
                1,
                crate::query::Voice::Dub {
                    name: "AniLibria".to_owned(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].passkey);
        assert!(matches!(candidates[0].link, TorrentLink::Url(_)));
    }
}
