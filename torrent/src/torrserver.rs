// SPDX-License-Identifier: GPL-3.0-or-later

//! The TorrServer HTTP API, as observed on its own server.
//!
//! TorrServer is an external process: the app does not embed a BitTorrent
//! client, it asks this one to add a magnet and then opens the resulting HTTP
//! stream in mpv. The endpoints used here are `/torrents` for the lifecycle,
//! `/play/{hash}/{file}` for the picture, `/ffp/{hash}/{file}` for ffprobe
//! and `/subs/{hash}/{file}` for subtitle files that live beside the video.
//!
//! Authentication is optional Basic auth. The header is kept here because mpv
//! needs it on the stream URL as well; the UI receives it separately from the
//! URL so credentials never appear in logs.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;

use crate::media::MediaInfo;
use crate::types::{Error, Result};

/// How long one poll of the torrent state may take.
const POLL: Duration = Duration::from_millis(350);

#[derive(Debug, Clone)]
pub struct TorrServerConfig {
    /// Usually `http://127.0.0.1:8090`, but a NAS or another machine is the
    /// reason this is configurable at all.
    pub base_url: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl Default for TorrServerConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8090".to_owned(),
            username: None,
            password: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Auth {
    pub username: String,
    pub password: String,
}

/// One file inside a torrent, as TorrServer numbers it for `/stream`.
#[derive(Debug, Clone, Deserialize)]
pub struct FileStat {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub length: i64,
}

impl FileStat {
    #[must_use]
    pub fn is_video(&self) -> bool {
        let path = self.path.to_ascii_lowercase();
        [".mkv", ".mp4", ".m4v", ".avi", ".mov", ".ts", ".webm"]
            .iter()
            .any(|extension| path.ends_with(extension))
    }

    #[must_use]
    pub fn file_name(&self) -> &str {
        self.path.rsplit(['/', '\\']).next().unwrap_or(&self.path)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TorrentStatus {
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub poster: String,
    #[serde(default)]
    pub stat: i32,
    #[serde(default)]
    pub torrent_size: i64,
    #[serde(default)]
    pub file_stats: Vec<FileStat>,
    #[serde(default)]
    pub torrs_hash: String,
}

impl TorrentStatus {
    /// TorrentServer's `TorrentStat` enum: 0 added, 1 getting info, 2
    /// preload, 3 working, 4 closed, 5 in the database.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.stat == 4
    }

    #[must_use]
    pub fn has_info(&self) -> bool {
        !self.file_stats.is_empty() && self.stat != 1
    }

    #[must_use]
    pub fn hash_or(&self, fallback: &str) -> String {
        if self.hash.is_empty() {
            fallback.to_owned()
        } else {
            self.hash.clone()
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubtitleFile {
    /// The subtitle file's own index; `/subs?track=` takes this.
    #[serde(default)]
    pub index: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub format: String,
    /// Relative, with the track already selected.
    #[serde(default)]
    pub url: String,
}

/// Add metadata TorrServer shows in its own interface. None of it affects
/// playback.
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    pub title: Option<String>,
    pub poster: Option<String>,
    pub category: Option<String>,
    pub save_to_db: bool,
}

pub struct TorrServer {
    base: String,
    http: reqwest::Client,
    auth: Option<Auth>,
}

impl TorrServer {
    #[must_use]
    pub fn new(http: reqwest::Client, config: TorrServerConfig) -> Self {
        let mut base = config.base_url.trim().trim_end_matches('/').to_owned();
        if !base.starts_with("http://") && !base.starts_with("https://") {
            base = format!("http://{base}");
        }
        let auth = config
            .username
            .filter(|username| !username.is_empty())
            .map(|username| Auth {
                username,
                password: config.password.unwrap_or_default(),
            });
        Self { base, http, auth }
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base
    }

    #[must_use]
    pub fn auth(&self) -> Option<&Auth> {
        self.auth.as_ref()
    }

    /// The header mpv must send with the stream and with any TorrServer URL it
    /// fetches itself. `None` when the server has no authentication.
    #[must_use]
    pub fn auth_header(&self) -> Option<(String, String)> {
        self.auth.as_ref().map(|auth| {
            (
                "Authorization".to_owned(),
                format!(
                    "Basic {}",
                    STANDARD.encode(format!("{}:{}", auth.username, auth.password))
                ),
            )
        })
    }

    /// A cheap liveness check; returns the server's version text.
    pub async fn health(&self) -> Result<String> {
        let response = self
            .request(reqwest::Method::GET, "/echo", "TorrServer /echo")
            .await?;
        Ok(response.text().await?)
    }

    /// Whether the server has an ffprobe binary. Without one, the track layout
    /// cannot be read before playback; the caller then falls back rather than
    /// guessing.
    pub async fn ffprobe_available(&self) -> Result<bool> {
        #[derive(Deserialize)]
        struct Status {
            #[serde(default)]
            available: bool,
        }
        let response = self
            .request(
                reqwest::Method::GET,
                "/ffp/status",
                "TorrServer /ffp/status",
            )
            .await?;
        let status: Status = response.json().await?;
        Ok(status.available)
    }

    pub async fn list(&self) -> Result<Vec<TorrentStatus>> {
        self.action(json!({ "action": "list" })).await
    }

    pub async fn get(&self, hash: &str) -> Result<Option<TorrentStatus>> {
        let response = self
            .send(
                reqwest::Method::POST,
                "/torrents",
                "TorrServer /torrents get",
                Some(json!({ "action": "get", "hash": hash })),
            )
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(Error::Http {
                what: "TorrServer /torrents get",
                status: response.status(),
            });
        }
        Ok(Some(response.json().await?))
    }

    pub async fn add(&self, link: &str, options: &AddOptions) -> Result<TorrentStatus> {
        let mut body = json!({
            "action": "add",
            "link": link,
            "save_to_db": options.save_to_db,
        });
        if let Some(title) = &options.title {
            body["title"] = json!(title);
        }
        if let Some(poster) = &options.poster {
            body["poster"] = json!(poster);
        }
        if let Some(category) = &options.category {
            body["category"] = json!(category);
        }

        let response = self
            .send(
                reqwest::Method::POST,
                "/torrents",
                "TorrServer /torrents add",
                Some(body),
            )
            .await?;
        Ok(response.json().await?)
    }

    pub async fn remove(&self, hash: &str) -> Result<()> {
        self.action_without_body(json!({ "action": "rem", "hash": hash }))
            .await
    }

    pub async fn drop(&self, hash: &str) -> Result<()> {
        self.action_without_body(json!({ "action": "drop", "hash": hash }))
            .await
    }

    /// Polls until the metadata has arrived and the file list is known.
    ///
    /// A cold torrent can take a while to find its first peer. The caller
    /// chooses the deadline; the poll itself is cheap and quiet.
    pub async fn wait_ready(&self, hash: &str, timeout: Duration) -> Result<TorrentStatus> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(status) = self.get(hash).await? {
                if status.is_closed() {
                    return Err(Error::TorrentClosed);
                }
                if status.has_info() {
                    return Ok(status);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::MetadataTimeout);
            }
            tokio::time::sleep(POLL).await;
        }
    }

    #[must_use]
    pub fn stream_url(&self, hash: &str, file: i32) -> String {
        // `/stream/{hash}/{file}` is not the stream: on current TorrServer
        // that path is the `*fname` form of `/stream`, which reads the hash
        // from a `link` query parameter and answers 400 without one. `/play`
        // takes the hash and file index in the path and serves the bytes.
        format!("{}/play/{hash}/{file}", self.base)
    }

    #[must_use]
    pub fn subs_url(&self, hash: &str, file: i32) -> String {
        format!("{}/subs/{hash}/{file}", self.base)
    }

    /// The media information of one file, through the server's own ffprobe.
    pub async fn probe(&self, hash: &str, file: i32) -> Result<MediaInfo> {
        let path = format!("/ffp/{hash}/{file}");
        let response = self
            .request(reqwest::Method::GET, &path, "TorrServer /ffp")
            .await?;
        Ok(response.json().await?)
    }

    /// Subtitle files TorrServer found beside this video, with a URL that can
    /// be fetched (or handed to mpv) unchanged.
    pub async fn subtitles(&self, hash: &str, file: i32) -> Result<Vec<SubtitleFile>> {
        let path = format!("/subs/{hash}/{file}");
        let response = self
            .send(reqwest::Method::GET, &path, "TorrServer /subs", None)
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !response.status().is_success() {
            return Err(Error::Http {
                what: "TorrServer /subs",
                status: response.status(),
            });
        }
        Ok(response.json().await?)
    }

    /// The absolute address of a subtitle file. `original` keeps ASS styling;
    /// `vtt` asks TorrServer to convert SRT/ASS for a player that needs it.
    #[must_use]
    pub fn subtitle_url(&self, file: &SubtitleFile, original: bool) -> String {
        if file.url.is_empty() {
            return String::new();
        }
        let mut url = if file.url.starts_with("http://") || file.url.starts_with("https://") {
            file.url.clone()
        } else {
            format!("{}{}", self.base, file.url)
        };
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(if original {
            "format=original"
        } else {
            "format=vtt"
        });
        url
    }

    async fn action<T: serde::de::DeserializeOwned>(&self, body: serde_json::Value) -> Result<T> {
        let response = self
            .send(
                reqwest::Method::POST,
                "/torrents",
                "TorrServer /torrents",
                Some(body),
            )
            .await?;
        Ok(response.json().await?)
    }

    async fn action_without_body(&self, body: serde_json::Value) -> Result<()> {
        let response = self
            .send(
                reqwest::Method::POST,
                "/torrents",
                "TorrServer /torrents",
                Some(body),
            )
            .await?;
        if !response.status().is_success() {
            return Err(Error::Http {
                what: "TorrServer /torrents",
                status: response.status(),
            });
        }
        Ok(())
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        what: &'static str,
    ) -> Result<reqwest::Response> {
        self.send(method, path, what, None).await
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        what: &'static str,
        body: Option<serde_json::Value>,
    ) -> Result<reqwest::Response> {
        let mut request = self
            .http
            .request(method, format!("{}{}", self.base, path))
            .header(reqwest::header::USER_AGENT, crate::types::USER_AGENT);
        if let Some(auth) = &self.auth {
            request = request.basic_auth(&auth.username, Some(&auth.password));
        }
        if let Some(body) = body {
            request = request.json(&body);
        }

        let response = request.send().await?;
        if !response.status().is_success() && response.status() != reqwest::StatusCode::NOT_FOUND {
            return Err(Error::Http {
                what,
                status: response.status(),
            });
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{basic_auth, body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> TorrServer {
        TorrServer::new(
            reqwest::Client::new(),
            TorrServerConfig {
                base_url: server.uri(),
                username: None,
                password: None,
            },
        )
    }

    #[tokio::test]
    async fn a_health_check_reads_the_version() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/echo"))
            .respond_with(ResponseTemplate::new(200).set_body_string("MatriX.148"))
            .mount(&server)
            .await;

        let version = client(&server).health().await.unwrap();
        assert_eq!(version, "MatriX.148");
    }

    #[tokio::test]
    async fn adding_a_torrent_sends_the_link_and_its_metadata() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/torrents"))
            .and(body_json(json!({
                "action": "add",
                "link": "magnet:?xt=urn:btih:abcdef",
                "title": "Show — 1",
                "poster": "https://example/poster.jpg",
                "category": "tv",
                "save_to_db": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "hash": "abcdef",
                "stat": 1,
                "file_stats": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let status = client(&server)
            .add(
                "magnet:?xt=urn:btih:abcdef",
                &AddOptions {
                    title: Some("Show — 1".to_owned()),
                    poster: Some("https://example/poster.jpg".to_owned()),
                    category: Some("tv".to_owned()),
                    save_to_db: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(status.hash, "abcdef");
        assert!(!status.has_info());
    }

    #[tokio::test]
    async fn a_torrent_in_the_database_is_reported_missing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/torrents"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        assert!(client(&server).get("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn waiting_stops_when_the_file_list_arrives() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/torrents"))
            .and(body_json(json!({ "action": "get", "hash": "abcdef" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "hash": "abcdef",
                "stat": 3,
                "file_stats": [{"id": 1, "path": "Show/01.mkv", "length": 1000}]
            })))
            .mount(&server)
            .await;

        let status = client(&server)
            .wait_ready("abcdef", Duration::from_secs(1))
            .await
            .unwrap();
        assert!(status.has_info());
        assert_eq!(status.file_stats[0].id, 1);
    }

    #[tokio::test]
    async fn basic_auth_is_sent_when_configured() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/echo"))
            .and(basic_auth("user", "pass"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .expect(1)
            .mount(&server)
            .await;

        let server_client = TorrServer::new(
            reqwest::Client::new(),
            TorrServerConfig {
                base_url: server.uri(),
                username: Some("user".to_owned()),
                password: Some("pass".to_owned()),
            },
        );
        assert_eq!(server_client.health().await.unwrap(), "ok");
        assert!(server_client.auth_header().is_some());
    }

    #[test]
    fn a_stream_url_uses_the_play_endpoint() {
        let server = TorrServer::new(
            reqwest::Client::new(),
            TorrServerConfig {
                base_url: "http://127.0.0.1:8090/".to_owned(),
                ..TorrServerConfig::default()
            },
        );
        assert_eq!(
            server.stream_url("abcdef", 1),
            "http://127.0.0.1:8090/play/abcdef/1"
        );
    }

    #[test]
    fn a_subtitle_url_keeps_the_track_and_asks_for_the_original_format() {
        let server = TorrServer::new(
            reqwest::Client::new(),
            TorrServerConfig {
                base_url: "http://127.0.0.1:8090/".to_owned(),
                ..TorrServerConfig::default()
            },
        );
        let file = SubtitleFile {
            index: 6,
            name: "ep01.ass".to_owned(),
            title: "Russian | Full".to_owned(),
            lang: "rus".to_owned(),
            format: "ass".to_owned(),
            url: "/subs/abcdef/1?track=6".to_owned(),
        };
        assert_eq!(
            server.subtitle_url(&file, true),
            "http://127.0.0.1:8090/subs/abcdef/1?track=6&format=original"
        );
    }
}
