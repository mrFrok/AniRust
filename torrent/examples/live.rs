// SPDX-License-Identifier: GPL-3.0-or-later

//! A manual check against the live trackers. Not part of the build or tests.

use anirust_torrent::{AniLibria, Indexer, Nyaa, Rutor, SearchQuery, Voice};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let service = anirust_torrent::TorrentService::new(
        http.clone(),
        anirust_torrent::Config {
            search_timeout: std::time::Duration::from_secs(6),
            ..anirust_torrent::Config::default()
        },
    );
    println!("source check:");
    for status in service.check_sources().await {
        println!("  {}: {} {}", status.name, status.reachable, status.detail);
    }
    let query = SearchQuery::new(
        ["High School DxD New", "Демоны старшей школы ТВ-2"],
        5,
        Voice::Dub {
            name: "AniLibria".to_owned(),
        },
    );

    let anilibria = AniLibria::new(http.clone());
    let exact = anilibria.torrents_for_release(570).await?;
    println!("AniLibria 570: {} torrents", exact.len());
    for torrent in exact.iter().take(3) {
        println!(
            "  {} | {:?} | {:?}p | {} seeds | passkey {}",
            torrent.title,
            torrent.parsed.source,
            torrent.parsed.resolution,
            torrent.seeders,
            torrent.passkey
        );
    }

    for (name, indexer) in [
        (
            "Rutor",
            Box::new(Rutor::new(http.clone())) as Box<dyn Indexer>,
        ),
        (
            "Nyaa",
            Box::new(Nyaa::new(http.clone())) as Box<dyn Indexer>,
        ),
    ] {
        match indexer.search(&query).await {
            Ok(candidates) => {
                println!("{name}: {} candidates", candidates.len());
                for candidate in candidates.iter().take(3) {
                    println!(
                        "  {} | {:?} | {:?}p | {} seeds | {}",
                        candidate.title,
                        candidate.parsed.source,
                        candidate.parsed.resolution,
                        candidate.seeders,
                        candidate.link.as_str()
                    );
                }
            }
            Err(error) => println!("{name}: {error}"),
        }
    }
    Ok(())
}
