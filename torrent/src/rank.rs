// SPDX-License-Identifier: GPL-3.0-or-later

//! Ordering search results before anything is downloaded.
//!
//! A title search is noisy: one query returns the right season, the whole
//! franchise, three other studios and a movie. The score below is what turns
//! that into a short list worth probing. It is deliberately conservative:
//! naming the chosen studio is a boost, naming a different one is not a
//! disqualification, and a release whose tracks are unknown stays in the
//! middle rather than being thrown away.

use std::collections::{HashMap, HashSet};

use strsim::jaro_winkler;

use crate::candidate::{TorrentCandidate, clean_title, normalize};
use crate::query::{SearchQuery, SubtitleLanguage, Voice};
use crate::types::{RangeKind, SourceKind};

#[derive(Debug, Clone)]
pub struct ScoredCandidate {
    pub candidate: TorrentCandidate,
    pub score: f32,
}

#[derive(Debug, Clone)]
pub struct IndexerFailure {
    pub tracker: String,
    pub error: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchReport {
    pub candidates: Vec<ScoredCandidate>,
    pub failures: Vec<IndexerFailure>,
}

/// Deduplicates by info hash and sorts best-first.
#[must_use]
pub fn rank(
    candidates: impl IntoIterator<Item = TorrentCandidate>,
    query: &SearchQuery,
) -> Vec<ScoredCandidate> {
    let mut unique: HashMap<String, TorrentCandidate> = HashMap::new();
    for candidate in candidates {
        unique
            .entry(candidate.key())
            .and_modify(|current| merge(current, &candidate))
            .or_insert(candidate);
    }

    let mut scored: Vec<_> = unique
        .into_values()
        .map(|candidate| {
            let score = score(&candidate, query);
            ScoredCandidate { candidate, score }
        })
        .collect();

    scored.sort_by(|a, b| {
        // AniLibria's own id is the release, not a title guess. It leads the
        // probe queue; the probe still compares its actual quality with the
        // other candidates before anything plays.
        b.candidate
            .exact
            .cmp(&a.candidate.exact)
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.candidate.seeders.cmp(&a.candidate.seeders))
            .then_with(|| b.candidate.size.cmp(&a.candidate.size))
    });
    scored
}

/// The same hash from two trackers is one torrent. Keep the link without a
/// passkey when there is a choice, and the stronger availability figures.
fn merge(current: &mut TorrentCandidate, incoming: &TorrentCandidate) {
    if current.passkey && !incoming.passkey {
        current.link = incoming.link.clone();
        current.passkey = false;
        current.tracker = incoming.tracker.clone();
    }
    current.seeders = current.seeders.max(incoming.seeders);
    current.leechers = current.leechers.max(incoming.leechers);
    current.exact |= incoming.exact;
    current.trusted |= incoming.trusted;
    current.remake |= incoming.remake;
    if current.page.is_none() {
        current.page = incoming.page.clone();
    }
}

#[must_use]
pub fn score(candidate: &TorrentCandidate, query: &SearchQuery) -> f32 {
    let title = title_similarity(&candidate.parsed, &query.titles);
    let quality = quality_score(candidate, query);
    let voice = voice_score(candidate, query);
    let year = year_score(candidate.parsed.year, query.year);
    let season = season_score(candidate, query);
    let episode = episode_score(candidate, query);
    let seeders = seeders_score(candidate.seeders);

    let mut total = title * 0.35
        + quality * 0.25
        + voice * 0.15
        + year * 0.05
        + season * 0.05
        + episode * 0.10
        + seeders * 0.05;

    if candidate.exact {
        // AniLibria's own id is not a guess.
        total += 0.30;
    }
    total.clamp(0.0, 1.0)
}

/// How much a candidate's name looks like one of the release's names.
#[must_use]
pub fn title_similarity(parsed: &crate::candidate::ParsedTitle, titles: &[String]) -> f32 {
    let queries: Vec<String> = titles
        .iter()
        .flat_map(|title| title.split(['/', '|', ';']))
        .map(clean_title)
        .filter(|title| !title.is_empty())
        .collect();
    if queries.is_empty() {
        return 0.5;
    }

    let mut candidates = parsed.parts.clone();
    if !parsed.clean.is_empty() {
        candidates.push(parsed.clean.clone());
    }
    let candidates: Vec<String> = candidates
        .iter()
        .map(|candidate| clean_title(candidate))
        .filter(|candidate| !candidate.is_empty())
        .collect();

    if candidates.is_empty() {
        return 0.0;
    }

    let mut best: f32 = 0.0;
    for query in &queries {
        for candidate in &candidates {
            best = best.max(pair_similarity(query, candidate));
        }
    }
    best
}

/// Whether two names are the same title rather than two titles that happen
/// to share a word. `Yuusha, Yamemasu` and `Yuusha ga Shinda!` are different
/// anime; a fuzzy score alone does not say that.
#[must_use]
pub fn strong_title_match(known: &str, wanted: &str) -> bool {
    let known = normalize(&clean_title(known));
    let wanted = normalize(&clean_title(wanted));
    if known.is_empty() || wanted.is_empty() {
        return false;
    }

    let known_compact = known.replace(' ', "");
    let wanted_compact = wanted.replace(' ', "");
    if known_compact == wanted_compact
        || known_compact.contains(&wanted_compact)
        || wanted_compact.contains(&known_compact)
    {
        return true;
    }
    token_overlap(&wanted, &known) >= 0.8
}

/// Similarity against the names a title should be verified with: Russian
/// titles for a Cyrillic candidate, the original/English ones for a Latin
/// candidate. Using every name at once lets a candidate pass on one word of
/// the wrong localization.
#[must_use]
pub fn title_similarity_for(parsed: &crate::candidate::ParsedTitle, query: &SearchQuery) -> f32 {
    let cyrillic = |text: &str| text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let has_cyrillic = cyrillic(&parsed.clean) || parsed.parts.iter().any(|part| cyrillic(part));

    let titles = if has_cyrillic {
        let russian: Vec<String> = query
            .titles
            .iter()
            .filter(|title| cyrillic(title))
            .cloned()
            .collect();
        if russian.is_empty() {
            query.titles.clone()
        } else {
            russian
        }
    } else if !query.original_titles.is_empty() {
        query.original_titles.clone()
    } else {
        query.titles.clone()
    };
    title_similarity(parsed, &titles)
}

fn pair_similarity(query: &str, candidate: &str) -> f32 {
    let query = normalize(query);
    let candidate = normalize(candidate);
    if query.is_empty() || candidate.is_empty() {
        return 0.0;
    }

    let query_compact = query.replace(' ', "");
    let candidate_compact = candidate.replace(' ', "");
    if !query_compact.is_empty()
        && (candidate_compact.contains(&query_compact)
            || query_compact.contains(&candidate_compact))
    {
        return 0.95;
    }

    let jaro = jaro_winkler(&query, &candidate) as f32;
    let overlap = token_overlap(&query, &candidate);
    jaro.max(overlap * 0.9)
}

fn token_overlap(query: &str, candidate: &str) -> f32 {
    let query_tokens: HashSet<&str> = query.split_whitespace().collect();
    if query_tokens.is_empty() {
        return 0.0;
    }
    let candidate_tokens: HashSet<&str> = candidate.split_whitespace().collect();
    let common = query_tokens.intersection(&candidate_tokens).count();
    common as f32 / query_tokens.len() as f32
}

fn quality_score(candidate: &TorrentCandidate, query: &SearchQuery) -> f32 {
    let parsed = &candidate.parsed;
    let source = parsed.source.score();
    let height = match (query.preferred_height, parsed.resolution) {
        (Some(preferred), Some(actual)) if actual == preferred => 1.0,
        (Some(_), Some(actual)) if actual > 0 => {
            // Higher than asked is not a problem, but it is heavier; lower is
            // a compromise.
            if actual > query.preferred_height.unwrap_or(u32::MAX) {
                0.9
            } else {
                0.6
            }
        }
        (_, Some(actual)) => height_score(actual),
        _ => 0.5,
    };
    let codec = parsed.codec.score();
    let depth = match parsed.bit_depth {
        Some(10 | 12) => 1.0,
        Some(_) => 0.7,
        None => 0.6,
    };
    let hdr = if parsed.hdr { 1.0 } else { 0.7 };
    let hardsub = if parsed.hardsub { 0.75 } else { 1.0 };
    let upscale = if parsed.upscaled { 0.7 } else { 1.0 };

    let quality = source * 0.35
        + height * 0.30
        + codec * 0.15
        + depth * 0.08
        + hdr * 0.04
        + hardsub * 0.05
        + upscale * 0.03;

    // A remux is a large file; if the catalogue asked for a modest height,
    // that is a reason to prefer the encode, not the remux.
    if parsed.source == SourceKind::BdRemux
        && query.preferred_height.is_some_and(|height| height <= 1080)
    {
        quality * 0.9
    } else {
        quality
    }
}

fn height_score(height: u32) -> f32 {
    match height {
        2160.. => 1.0,
        1440..=2159 => 0.95,
        1080..=1439 => 0.85,
        720..=1079 => 0.6,
        576..=719 => 0.4,
        480..=575 => 0.3,
        _ => 0.2,
    }
}

fn voice_score(candidate: &TorrentCandidate, query: &SearchQuery) -> f32 {
    let parsed = &candidate.parsed;
    match &query.voice {
        Voice::Dub { name } => {
            if parsed.names_audio(name) {
                1.0
            } else if parsed.audio.is_empty() {
                // Nothing is claimed; the probe decides.
                0.6
            } else {
                0.25
            }
        }
        Voice::Subtitles { language, .. } => {
            if parsed.names_subtitles(*language) {
                1.0
            } else if parsed.has_subtitles {
                0.6
            } else if parsed.hardsub {
                0.45
            } else {
                // External subtitles may still sit in the torrent.
                0.45
            }
        }
    }
}

fn year_score(candidate: Option<u16>, wanted: Option<u16>) -> f32 {
    match (candidate, wanted) {
        (Some(candidate), Some(wanted)) if candidate == wanted => 1.0,
        (Some(candidate), Some(wanted)) if candidate.abs_diff(wanted) == 1 => 0.7,
        (Some(_), Some(_)) => 0.1,
        (_, None) => 0.5,
        (None, Some(_)) => 0.5,
    }
}

fn season_score(candidate: &TorrentCandidate, query: &SearchQuery) -> f32 {
    let Some(wanted) = query.season else {
        return 0.5;
    };
    let Some((first, last)) = candidate.parsed.season_span() else {
        return 0.5;
    };
    if first == wanted && last == wanted {
        1.0
    } else if (first..=last).contains(&wanted) {
        // A franchise pack contains the season, but picking the right file
        // inside it is harder.
        0.7
    } else {
        0.1
    }
}

fn episode_score(candidate: &TorrentCandidate, query: &SearchQuery) -> f32 {
    if let Some(range) = query.range
        && range.kind == RangeKind::Movie
    {
        return match candidate.parsed.episodes.kind {
            RangeKind::Movie => 1.0,
            _ => 0.2,
        };
    }

    let episodes = candidate.parsed.episodes;
    match episodes.kind {
        RangeKind::Movie if query.episode == 1 => 1.0,
        RangeKind::Movie => 0.1,
        RangeKind::Specials => 0.15,
        RangeKind::Unknown => 0.5,
        RangeKind::Episodes => {
            if !episodes.contains(query.episode) {
                return 0.15;
            }
            if episodes.is_pack() {
                if candidate
                    .parsed
                    .season_last
                    .is_some_and(|last| last > candidate.parsed.season.unwrap_or(last))
                {
                    0.6
                } else {
                    0.85
                }
            } else {
                1.0
            }
        }
    }
}

fn seeders_score(seeders: u32) -> f32 {
    // 0 is playable over DHT but slow; 50+ is comfortable. A logarithmic
    // curve keeps a 10 000-seeder release from drowning everything else.
    (1.0 + (1.0 + f32::from(u16::try_from(seeders).unwrap_or(u16::MAX))).ln())
        / (1.0 + 1001.0_f32.ln())
}

/// The subtitle language a title should advertise, for display in the sheet
/// that is not built yet.
#[must_use]
pub fn subtitle_label(languages: &[SubtitleLanguage]) -> String {
    if languages.contains(&SubtitleLanguage::Any) {
        return "multi".to_owned();
    }
    languages
        .iter()
        .map(|language| match language {
            SubtitleLanguage::Russian => "rus",
            SubtitleLanguage::English => "eng",
            SubtitleLanguage::Any => "multi",
        })
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate::TorrentLink;
    use crate::types::{InfoHash, Tracker};

    fn candidate(title: &str, seeders: u32) -> TorrentCandidate {
        let mut candidate = TorrentCandidate::new(
            Tracker::Rutor,
            title,
            TorrentLink::Magnet(format!(
                "magnet:?xt=urn:btih:{:040x}&dn=x",
                title.len() * seeders as usize + title.bytes().map(usize::from).sum::<usize>()
            )),
        );
        candidate.seeders = seeders;
        candidate
    }

    fn query() -> SearchQuery {
        SearchQuery::new(
            ["High School DxD New", "Демоны старшей школы ТВ-2"],
            5,
            Voice::Dub {
                name: "AniLibria".to_owned(),
            },
        )
        .with_year(Some(2013))
        .with_season(Some(2))
    }

    #[test]
    fn the_right_season_in_the_right_voice_wins() {
        let good = candidate(
            "High School DxD New [S02] (2013) BDRip 1080p | AniLibria",
            20,
        );
        let wrong_season = candidate(
            "High School DxD Hero [S04] (2018) BDRip 1080p | AniLibria",
            50,
        );
        let wrong_voice = candidate("High School DxD New [S02] (2013) BDRip 1080p | AniDUB", 50);
        let ranked = rank(vec![wrong_voice, wrong_season, good], &query());
        assert_eq!(
            ranked[0].candidate.title,
            "High School DxD New [S02] (2013) BDRip 1080p | AniLibria"
        );
    }

    #[test]
    fn a_full_franchise_pack_is_kept_but_ranked_below_the_season() {
        let season = candidate(
            "High School DxD New [S02] (2013) BDRip 1080p | AniLibria",
            10,
        );
        let franchise = candidate(
            "High School DxD [S01-04] (2012-2018) BDRip 1080p | AniLibria",
            30,
        );
        let ranked = rank(vec![franchise, season], &query());
        assert!(ranked[0].score > 0.0);
        assert_eq!(
            ranked[0].candidate.title,
            "High School DxD New [S02] (2013) BDRip 1080p | AniLibria"
        );
    }

    #[test]
    fn an_exact_anilibria_match_wins_even_with_fewer_seeders() {
        let mut exact = candidate("Some other label [BDRip 1080p]", 2);
        exact.exact = true;
        let ordinary = candidate("High School DxD New [S02] BDRip 1080p | AniLibria", 100);
        let ranked = rank(vec![ordinary, exact], &query());
        assert!(ranked[0].candidate.exact);
    }

    #[test]
    fn a_shared_word_is_not_the_same_anime() {
        assert!(!strong_title_match("Yuusha ga Shinda!", "Yuusha, Yamemasu"));
        assert!(!strong_title_match("Beast Tamer", "Yuusha, Yamemasu"));
        assert!(strong_title_match(
            "Yuusha, Yamemasu [WEBRip 1080p]",
            "Yuusha, Yamemasu"
        ));
        assert!(strong_title_match(
            "Перестану быть героем [WEB-DL 1080p]",
            "Перестану быть героем"
        ));
        assert!(!strong_title_match("Герой мёртв!", "Перестану быть героем"));
    }

    #[test]
    fn a_title_is_checked_against_the_original_name_not_a_fuzzy_union() {
        let query = SearchQuery::new(
            ["Перестану быть героем", "Yuusha, Yamemasu"],
            1,
            Voice::Dub {
                name: "AniLibria".to_owned(),
            },
        )
        .with_original_titles(["Yuusha, Yamemasu"]);

        let wrong = candidate("Yuusha ga Shinda! [WEBRip 1080p] | AniLibria", 10);
        assert!(title_similarity_for(&wrong.parsed, &query) < 0.85);
        let right = candidate("Yuusha, Yamemasu [WEBRip 1080p] | AniLibria", 10);
        assert!(title_similarity_for(&right.parsed, &query) >= 0.85);
    }

    #[test]
    fn duplicate_hashes_keep_the_link_without_a_passkey() {
        let mut public = candidate("Show [BDRip 1080p] | AniLibria", 5);
        public.link = TorrentLink::Magnet(
            "magnet:?xt=urn:btih:aaaa&tr=udp%3A%2F%2Ftracker.example%2Fannounce".to_owned(),
        );
        public.info_hash = InfoHash::new("aaaa");
        let mut private = candidate("Show [BDRip 1080p] | AniLibria", 50);
        private.link = TorrentLink::Magnet(
            "magnet:?xt=urn:btih:aaaa&tr=http%3A%2F%2Ftracker.example%2Fannounce%3Fpk%3Dsecret"
                .to_owned(),
        );
        private.info_hash = InfoHash::new("aaaa");
        private.passkey = true;

        let ranked = rank(vec![private, public], &query());
        assert_eq!(ranked.len(), 1);
        assert!(!ranked[0].candidate.passkey);
        assert_eq!(ranked[0].candidate.seeders, 50);
    }
}
