// SPDX-License-Identifier: GPL-3.0-or-later

//! Where magnet links come from.
//!
//! Three sources are parsed directly: AniLibria's public API, Rutor's search
//! page and Nyaa's RSS. The fourth is Prowlarr, which exists precisely so the
//! app does not have to solve RuTracker's Cloudflare challenge or Kinozal's
//! login itself.

use async_trait::async_trait;

use crate::candidate::TorrentCandidate;
use crate::query::SearchQuery;
use crate::types::Result;

pub mod anilibria;
pub mod nyaa;
pub mod prowlarr;
pub mod rutor;

pub use anilibria::AniLibria;
pub use nyaa::Nyaa;
pub use prowlarr::{Prowlarr, ProwlarrConfig};
pub use rutor::Rutor;

async fn body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    const LIMIT: usize = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > LIMIT - bytes.len() {
            return Err(crate::Error::Format("indexer response too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn text(response: reqwest::Response) -> Result<String> {
    Ok(String::from_utf8_lossy(&body(response).await?).into_owned())
}

async fn json<T: serde::de::DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    serde_json::from_slice(&body(response).await?).map_err(|e| crate::Error::Format(e.to_string()))
}

/// One tracker or indexer.
#[async_trait]
pub trait Indexer: Send + Sync {
    fn name(&self) -> &str;

    async fn search(&self, query: &SearchQuery) -> Result<Vec<TorrentCandidate>>;

    /// A light request that proves the tracker is reachable and not serving
    /// a challenge page. The default is "not checked", for indexers that have
    /// no cheap endpoint.
    async fn check(&self) -> Result<()> {
        Ok(())
    }
}
