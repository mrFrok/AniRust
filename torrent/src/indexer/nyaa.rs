// SPDX-License-Identifier: GPL-3.0-or-later

//! Nyaa's search RSS.
//!
//! Nyaa is where the subtitle-first audience actually lives: BD and 4K
//! releases, original Japanese audio, ASS subtitles, no login and no
//! Cloudflare challenge on the feed. The RSS gives an info hash rather than a
//! magnet, so the magnet is built here from public trackers.

use async_trait::async_trait;
use quick_xml::XmlVersion;
use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::candidate::{TorrentCandidate, TorrentLink, parse_title};
use crate::indexer::Indexer;
use crate::query::SearchQuery;
use crate::types::{Error, InfoHash, PUBLIC_TRACKERS, Result, Tracker, USER_AGENT};

const DEFAULT_BASE: &str = "https://nyaa.si";

pub struct Nyaa {
    http: reqwest::Client,
    base: String,
}

impl Nyaa {
    #[must_use]
    pub fn new(http: reqwest::Client) -> Self {
        Self::with_base(http, DEFAULT_BASE)
    }

    #[must_use]
    pub fn with_base(http: reqwest::Client, base: impl Into<String>) -> Self {
        Self {
            http,
            base: base.into().trim_end_matches('/').to_owned(),
        }
    }

    async fn rss(&self, query: &str) -> Result<String> {
        let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let response = self
            .http
            .get(format!("{}/?page=rss&q={encoded}&c=1_0&f=0", self.base))
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(
                reqwest::header::ACCEPT,
                "application/rss+xml,application/xml",
            )
            .send()
            .await?;

        match response.status() {
            status if status.is_success() => super::text(response).await,
            reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::TOO_MANY_REQUESTS => Err(Error::Blocked {
                tracker: "Nyaa",
                detail: "the feed was refused".to_owned(),
            }),
            status => Err(Error::Http {
                what: "Nyaa",
                status,
            }),
        }
    }
}

#[async_trait]
impl Indexer for Nyaa {
    fn name(&self) -> &str {
        "Nyaa"
    }

    async fn check(&self) -> Result<()> {
        let response = self
            .http
            .get(format!("{}/?page=rss&q=a&c=1_0&f=0", self.base))
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(
                reqwest::header::ACCEPT,
                "application/rss+xml,application/xml",
            )
            .send()
            .await?;
        match response.status() {
            status if status.is_success() => {
                let text = super::text(response).await?;
                if text.contains("<rss") {
                    Ok(())
                } else {
                    Err(Error::Format(
                        "Nyaa answered with a page, not a feed".to_owned(),
                    ))
                }
            }
            reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::TOO_MANY_REQUESTS => Err(Error::Blocked {
                tracker: "Nyaa",
                detail: "the feed was refused".to_owned(),
            }),
            status => Err(Error::Http {
                what: "Nyaa",
                status,
            }),
        }
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<TorrentCandidate>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for title in query.titles.iter().take(2) {
            let rss = self.rss(title).await?;
            for candidate in parse_rss(&rss)? {
                let key = candidate.key();
                if seen.insert(key) {
                    out.push(candidate);
                }
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default)]
struct Item {
    title: String,
    link: String,
    seeders: String,
    leechers: String,
    size: String,
    info_hash: String,
    trusted: String,
    remake: String,
}

/// Parses the RSS feed into candidates. Public so the fixture can exercise it
/// without a network.
pub fn parse_rss(xml: &str) -> Result<Vec<TorrentCandidate>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = Vec::new();
    let mut current: Option<Item> = None;
    let mut field: Option<&'static str> = None;
    let mut text = String::new();
    let mut buffer = Vec::new();

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) => {
                let name = event.local_name();
                if name.as_ref() == "item" {
                    current = Some(Item::default());
                } else if let Some(field_name) = field_of(name.as_ref()) {
                    field = Some(field_name);
                    text.clear();
                }
            }
            Ok(Event::Text(event)) => {
                if current.is_some() && field.is_some() {
                    text.push_str(&event.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name();
                if name.as_ref() == "item" {
                    if let Some(item) = current.take()
                        && let Some(candidate) = item.into_candidate()
                    {
                        out.push(candidate);
                    }
                    field = None;
                    text.clear();
                } else if let (Some(item), Some(field_name)) = (current.as_mut(), field)
                    && field_of(name.as_ref()) == Some(field_name)
                {
                    assign(item, field_name, text.trim());
                    field = None;
                    text.clear();
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(Error::Format(format!("Nyaa RSS: {error}")));
            }
        }
        buffer.clear();
    }

    Ok(out)
}

fn field_of(name: &str) -> Option<&'static str> {
    Some(match name {
        "title" => "title",
        "link" => "link",
        "seeders" => "seeders",
        "leechers" => "leechers",
        "size" => "size",
        "infoHash" => "infoHash",
        "trusted" => "trusted",
        "remake" => "remake",
        _ => return None,
    })
}

fn assign(item: &mut Item, field: &str, value: &str) {
    match field {
        "title" => item.title = value.to_owned(),
        "link" => item.link = value.to_owned(),
        "seeders" => item.seeders = value.to_owned(),
        "leechers" => item.leechers = value.to_owned(),
        "size" => item.size = value.to_owned(),
        "infoHash" => item.info_hash = value.to_owned(),
        "trusted" => item.trusted = value.to_owned(),
        "remake" => item.remake = value.to_owned(),
        _ => {}
    }
}

impl Item {
    fn into_candidate(self) -> Option<TorrentCandidate> {
        let info_hash = InfoHash::new(self.info_hash);
        if info_hash.is_empty() || self.title.trim().is_empty() {
            return None;
        }

        let link = TorrentLink::Magnet(magnet(&info_hash, &self.title));
        let mut candidate = TorrentCandidate::new(Tracker::Nyaa, self.title.clone(), link);
        candidate.info_hash = info_hash;
        candidate.size = parse_size(&self.size);
        candidate.seeders = self.seeders.trim().parse().unwrap_or(0);
        candidate.leechers = self.leechers.trim().parse().unwrap_or(0);
        candidate.trusted = self.trusted.eq_ignore_ascii_case("yes");
        candidate.remake = self.remake.eq_ignore_ascii_case("yes");
        candidate.page = (!self.link.is_empty()).then_some(self.link);
        candidate.parsed = parse_title(&self.title, None);
        Some(candidate)
    }
}

fn magnet(hash: &InfoHash, title: &str) -> String {
    let dn: String = url::form_urlencoded::byte_serialize(title.as_bytes()).collect();
    let mut link = format!("magnet:?xt=urn:btih:{}&dn={dn}", hash.as_str());
    for tracker in PUBLIC_TRACKERS {
        let tracker: String = url::form_urlencoded::byte_serialize(tracker.as_bytes()).collect();
        link.push_str("&tr=");
        link.push_str(&tracker);
    }
    link
}

fn parse_size(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number: f64 = parts.next()?.parse().ok()?;
    let unit = parts.next()?.to_ascii_lowercase();
    let multiplier = match unit.as_str() {
        "tib" => 1024_f64.powi(4),
        "tb" => 1_000_000_000_000.0,
        "gib" => 1024_f64.powi(3),
        "gb" => 1_000_000_000.0,
        "mib" => 1024_f64.powi(2),
        "mb" => 1_000_000.0,
        "kib" => 1024.0,
        "kb" => 1_000.0,
        _ => return None,
    };
    Some((number * multiplier).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SourceKind;

    const RSS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
    <rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0">
      <channel>
        <title>Nyaa</title>
        <item>
          <title>[SubsPlease] High School DxD New - 05 (1080p) [ABCD1234].mkv</title>
          <link>https://nyaa.si/download/2155167.torrent</link>
          <guid isPermaLink="true">https://nyaa.si/view/2155167</guid>
          <nyaa:seeders>24</nyaa:seeders>
          <nyaa:leechers>3</nyaa:leechers>
          <nyaa:infoHash>54171ba3867f539b19921a650740b8e4fb1f37d6</nyaa:infoHash>
          <nyaa:categoryId>1_2</nyaa:categoryId>
          <nyaa:size>1.4 GiB</nyaa:size>
          <nyaa:trusted>Yes</nyaa:trusted>
          <nyaa:remake>No</nyaa:remake>
        </item>
      </channel>
    </rss>"#;

    #[test]
    fn an_rss_item_becomes_a_magnet_with_its_peers_and_size() {
        let candidates = parse_rss(RSS).unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.tracker, Tracker::Nyaa);
        assert_eq!(candidate.seeders, 24);
        assert_eq!(candidate.leechers, 3);
        assert!(candidate.trusted);
        assert!(!candidate.remake);
        assert_eq!(candidate.size, Some(1_503_238_554));
        assert!(
            candidate
                .link
                .as_str()
                .starts_with("magnet:?xt=urn:btih:54171ba3")
        );
        assert_eq!(candidate.parsed.source, SourceKind::Unknown);
        assert_eq!(candidate.parsed.episodes.first, 5);
    }

    #[test]
    fn a_size_with_a_binary_unit_is_binary() {
        assert_eq!(parse_size("1.4 GiB"), Some(1_503_238_554));
        assert_eq!(parse_size("700 MB"), Some(700_000_000));
    }
}
