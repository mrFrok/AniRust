// SPDX-License-Identifier: GPL-3.0-or-later

//! Manual end-to-end probe against a running TorrServer. Not part of tests.

use std::time::Duration;

use anirust_torrent::{
    Config, PrepareRequest, SearchQuery, TorrServerConfig, TorrentService, Voice,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()?;
    let service = TorrentService::new(
        http,
        Config {
            torrserver: Some(TorrServerConfig {
                base_url: "http://127.0.0.1:8090".to_owned(),
                ..TorrServerConfig::default()
            }),
            probe_limit: 1,
            metadata_timeout: Duration::from_secs(30),
            search_timeout: Duration::from_secs(15),
            ..Config::default()
        },
    );
    let query = SearchQuery::new(
        ["High School DxD New", "Демоны старшей школы ТВ-2"],
        5,
        Voice::Dub {
            name: "AniLibria".to_owned(),
        },
    )
    .with_year(Some(2013))
    .with_season(Some(2))
    .with_anilibria_id(Some(570));
    let request = PrepareRequest::new(query).with_display(
        Some("High School DxD New — 5".to_owned()),
        Some("https://example.invalid/poster.jpg".to_owned()),
    );

    match service.prepare(&request).await? {
        Some(prepared) => {
            println!("tracker: {}", prepared.tracker);
            println!("title: {}", prepared.title);
            println!("file: {} ({})", prepared.file, prepared.hash);
            println!("url: {}", prepared.url);
            println!(
                "quality: {} ({:?})",
                prepared.quality_label(),
                prepared.source
            );
            println!(
                "audio: {}",
                prepared
                    .audio
                    .as_ref()
                    .map(|track| track.label())
                    .unwrap_or_else(|| "none".to_owned())
            );
            println!(
                "subtitle: {}",
                prepared
                    .subtitle
                    .as_ref()
                    .map(|track| track.label())
                    .unwrap_or_else(|| "none".to_owned())
            );
            println!("external subtitles: {}", prepared.external_subtitles.len());
        }
        None => println!("no matching torrent"),
    }
    Ok(())
}
