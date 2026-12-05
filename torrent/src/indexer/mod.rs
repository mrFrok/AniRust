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
