// SPDX-License-Identifier: GPL-3.0-or-later

//! Rutor's search page.
//!
//! Public, no login, and — unlike the trackers behind Cloudflare — it puts the
//! magnet link straight into the result row. That makes it the strongest
//! native source for the majority who watch in Russian dubs. The row also
//! carries the size and the seeder count, which is enough to rank it before
//! the expensive probe.

use std::sync::{LazyLock, Mutex};

use async_trait::async_trait;
use regex::Regex;
use scraper::{Html, Selector};

use crate::candidate::{TorrentCandidate, TorrentLink};
use crate::indexer::Indexer;
use crate::query::SearchQuery;
use crate::types::{Error, Result, Tracker, USER_AGENT};

const DEFAULT_BASES: &[&str] = &["https://rutor.info", "https://rutor.is"];

pub struct Rutor {
    http: reqwest::Client,
    bases: Vec<String>,
    /// The mirror that worked last time, tried first next time.
    preferred: Mutex<Option<String>>,
}

impl Rutor {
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

    fn search_url(base: &str, query: &str) -> String {
        let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        format!("{base}/search/0/0/000/0/{encoded}")
    }

    async fn page(&self, query: &str) -> Result<(String, String)> {
        let preferred = self.preferred.lock().ok().and_then(|base| base.clone());
        let mut bases = self.bases.clone();
        if let Some(preferred) = &preferred {
            bases.sort_by_key(|base| base != preferred);
        }

        let mut last = None;
        for base in bases {
            match self.page_at(&base, query).await {
                Ok(html) if !looks_blocked(&html) => {
                    if let Ok(mut preferred) = self.preferred.lock() {
                        *preferred = Some(base.clone());
                    }
                    return Ok((base, html));
                }
                Ok(_) => {
                    last = Some(Error::Blocked {
                        tracker: "Rutor",
                        detail: "a challenge page instead of results".to_owned(),
                    });
                }
                Err(error) if retryable(&error) => last = Some(error),
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| Error::Format("Rutor has no reachable mirror".to_owned())))
    }

    async fn check_at(&self, base: &str) -> Result<()> {
        let response = self
            .http
            .get(format!("{base}/"))
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(reqwest::header::ACCEPT_LANGUAGE, "ru-RU,ru;q=0.9,en;q=0.8")
            .header(reqwest::header::REFERER, base)
            .send()
            .await?;
        match response.status() {
            status if status.is_success() => {
                let html = super::text(response).await?;
                if looks_blocked(&html) {
                    Err(Error::Blocked {
                        tracker: "Rutor",
                        detail: "a challenge page instead of the catalogue".to_owned(),
                    })
                } else {
                    Ok(())
                }
            }
            reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::TOO_MANY_REQUESTS => Err(Error::Blocked {
                tracker: "Rutor",
                detail: "the page was refused".to_owned(),
            }),
            status => Err(Error::Http {
                what: "Rutor",
                status,
            }),
        }
    }

    async fn check_mirrors(&self) -> Result<()> {
        let preferred = self.preferred.lock().ok().and_then(|base| base.clone());
        let mut bases = self.bases.clone();
        if let Some(preferred) = &preferred {
            bases.sort_by_key(|base| base != preferred);
        }
        let mut last = None;
        for base in bases {
            match self.check_at(&base).await {
                Ok(()) => {
                    if let Ok(mut preferred) = self.preferred.lock() {
                        *preferred = Some(base);
                    }
                    return Ok(());
                }
                Err(error) if retryable(&error) => last = Some(error),
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| Error::Format("Rutor has no reachable mirror".to_owned())))
    }

    async fn page_at(&self, base: &str, query: &str) -> Result<String> {
        let response = self
            .http
            .get(Self::search_url(base, query))
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(reqwest::header::ACCEPT_LANGUAGE, "ru-RU,ru;q=0.9,en;q=0.8")
            .header(reqwest::header::REFERER, base)
            .send()
            .await?;

        match response.status() {
            status if status.is_success() => super::text(response).await,
            reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::TOO_MANY_REQUESTS => Err(Error::Blocked {
                tracker: "Rutor",
                detail: "the page was refused".to_owned(),
            }),
            status => Err(Error::Http {
                what: "Rutor",
                status,
            }),
        }
    }
}

fn retryable(error: &Error) -> bool {
    match error {
        Error::Network(_) | Error::Blocked { .. } => true,
        Error::Http { status, .. } => {
            status.is_server_error() || *status == reqwest::StatusCode::FORBIDDEN
        }
        _ => false,
    }
}

#[async_trait]
impl Indexer for Rutor {
    fn name(&self) -> &str {
        "Rutor"
    }

    async fn check(&self) -> Result<()> {
        self.check_mirrors().await
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<TorrentCandidate>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // Two names at most: the Russian one and the original. More than that
        // is a request per alternative spelling for little extra coverage.
        for title in query.titles.iter().take(2) {
            let (base, html) = self.page(title).await?;
            for candidate in parse_page(&html, &base) {
                let key = candidate.key();
                if seen.insert(key) {
                    out.push(candidate);
                }
            }
        }
        Ok(out)
    }
}

fn looks_blocked(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("cloudflare") && lower.contains("challenge")
        || lower.contains("ddos-guard")
        || lower.contains("checking your browser")
}

static ROW: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("#index tr").expect("static selector"));
static MAGNET: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"a[href^="magnet:"]"#).expect("static selector"));
static TITLE: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"a[href^="/torrent/"]"#).expect("static selector"));
static DOWNLOAD: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"a[href*="/download/"]"#).expect("static selector"));
static CELL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("td").expect("static selector"));
static SEEDERS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("span.green").expect("static selector"));
static LEECHERS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("span.red").expect("static selector"));

/// Extracts the result rows from a Rutor search page.
#[must_use]
pub fn parse_page(html: &str, base: &str) -> Vec<TorrentCandidate> {
    let document = Html::parse_document(html);
    let mut out = Vec::new();

    for row in document.select(&ROW) {
        let Some(title_element) = row.select(&TITLE).next() else {
            continue;
        };
        let title = collapse(&title_element.text().collect::<String>());
        if title.is_empty() {
            continue;
        }

        let link = row
            .select(&MAGNET)
            .next()
            .and_then(|element| element.value().attr("href"))
            .map(str::to_owned)
            .map(TorrentLink::Magnet)
            .or_else(|| {
                row.select(&DOWNLOAD)
                    .next()
                    .and_then(|element| element.value().attr("href"))
                    .map(|href| absolute(base, href))
                    .map(TorrentLink::Url)
            });
        let Some(link) = link else {
            continue;
        };

        let size = row
            .select(&CELL)
            .filter(|cell| {
                cell.value()
                    .attr("align")
                    .is_some_and(|align| align.eq_ignore_ascii_case("right"))
            })
            .find_map(|cell| parse_size(&cell.text().collect::<String>()))
            .or_else(|| {
                row.select(&CELL)
                    .find_map(|cell| parse_size(&cell.text().collect::<String>()))
            });
        let seeders = row
            .select(&SEEDERS)
            .next()
            .and_then(|element| digits(&element.text().collect::<String>()))
            .unwrap_or(0);
        let leechers = row
            .select(&LEECHERS)
            .next()
            .and_then(|element| digits(&element.text().collect::<String>()))
            .unwrap_or(0);
        let page = title_element
            .value()
            .attr("href")
            .map(|href| absolute(base, href));

        let mut candidate = TorrentCandidate::new(Tracker::Rutor, title, link);
        candidate.size = size;
        candidate.seeders = seeders;
        candidate.leechers = leechers;
        candidate.page = page;
        out.push(candidate);
    }
    out
}

fn collapse(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn absolute(base: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        href.to_owned()
    } else if let Some(rest) = href.strip_prefix("//") {
        format!("https://{rest}")
    } else if href.starts_with('/') {
        format!("{}{href}", base.trim_end_matches('/'))
    } else {
        format!("{}/{}", base.trim_end_matches('/'), href)
    }
}

fn digits(value: &str) -> Option<u32> {
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

static SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([\d.,]+)\s*(tib|tb|gib|gb|mib|mb|kib|kb|тб|гб|мб|кб)")
        .expect("static pattern")
});

/// Sizes are written as "21.19 GB" or "1,5 ГБ" depending on the mirror's
/// language. Decimal units are decimal, binary units are binary; mixing them
/// would make two similar releases look different by seven percent.
fn parse_size(value: &str) -> Option<u64> {
    let normalized = value.replace(',', ".").replace('\u{a0}', " ");
    let captures = SIZE.captures(&normalized)?;
    let number: f64 = captures[1].parse().ok()?;
    let unit = captures[2].to_lowercase();
    let multiplier = match unit.as_str() {
        "tib" => 1024_f64.powi(4),
        "tb" | "тб" => 1_000_000_000_000.0,
        "gib" => 1024_f64.powi(3),
        "gb" | "гб" => 1_000_000_000.0,
        "mib" => 1024_f64.powi(2),
        "mb" | "мб" => 1_000_000.0,
        "kib" => 1024.0,
        "kb" | "кб" => 1_000.0,
        _ => return None,
    };
    Some((number * multiplier).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"
    <html><body><div id="index"><table>
      <tr class="backgr"><td>Добавлен</td><td colspan="2">Название</td><td>Размер</td><td>Пиры</td></tr>
      <tr class="gai">
        <td>25 Мар 22</td>
        <td>
          <a class="downgif" href="//d.rutor.info/download/756931">D</a>
          <a href="magnet:?xt=urn:btih:3b89eeb09bacb863e89e68ba6adeeaced29c2c38&dn=rutor.info&tr=udp://opentor.net:6969">M</a>
          <a href="/torrent/756931/demony-starshej-shkoly-heroj">Демоны старшей школы: Герой / High School DxD Hero [S04] (2018) BDRip-HEVC 1080p от WorldAnime | AniLibria</a>
        </td>
        <td align="right">1</td>
        <td align="right">21.19&nbsp;GB</td>
        <td align="center"><span class="green">31</span> <span class="red">2</span></td>
      </tr>
    </table></div></body></html>
    "#;

    #[test]
    fn a_result_row_yields_a_candidate_with_its_magnet_and_peers() {
        let candidates = parse_page(PAGE, "https://rutor.info");
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.tracker, Tracker::Rutor);
        assert_eq!(candidate.seeders, 31);
        assert_eq!(candidate.leechers, 2);
        assert_eq!(candidate.size, Some(21_190_000_000));
        assert!(candidate.title.contains("High School DxD Hero"));
        assert!(candidate.parsed.names_audio("AniLibria"));
        assert_eq!(
            candidate.page.as_deref(),
            Some("https://rutor.info/torrent/756931/demony-starshej-shkoly-heroj")
        );
    }

    #[test]
    fn sizes_in_both_unit_spellings_are_understood() {
        assert_eq!(parse_size("21.19 GB"), Some(21_190_000_000));
        assert_eq!(parse_size("1,5 ГБ"), Some(1_500_000_000));
        assert_eq!(parse_size("700 MB"), Some(700_000_000));
        assert_eq!(parse_size("no size here"), None);
    }

    #[test]
    fn a_relative_download_link_becomes_absolute() {
        assert_eq!(
            absolute("https://rutor.info", "//d.rutor.info/download/1"),
            "https://d.rutor.info/download/1"
        );
        assert_eq!(
            absolute("https://rutor.info", "/torrent/1/x"),
            "https://rutor.info/torrent/1/x"
        );
    }
}
