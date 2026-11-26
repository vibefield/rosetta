//! One search backend over several.
//!
//! A daemon that keeps its history in several stores holds one backend per
//! store. [`CompositeSearch`] asks each of them and merges the answers by
//! fixed rules, so the server above it still sees one [`SearchBackend`].
//!
//! The merge is pure: it keeps no state of its own, reads no file and ranks
//! only what the backends return. bm25 statistics are per index, so a score
//! from one store is not exactly comparable with a score from another: the
//! order across stores is approximate, and within one store it is that
//! store's own.
//!
//! @atlas layer query · domain search

use std::cmp::Ordering;
use std::sync::Arc;

use crate::{
    SearchBackend, SearchError, SearchHit, SearchOutput, SearchQuery, SearchReadiness, SearchState,
};

/// Decides whether a hit from the named store is kept. The server uses it to
/// drop a hit whose session another store owns.
pub type KeepHit = dyn Fn(&str /* store name */, &SearchHit) -> bool + Send + Sync;

/// Several backends read as one. Backends are held in store order, which
/// decides ties between equally ready stores and which error is reported.
pub struct CompositeSearch {
    backends: Vec<(String, Arc<dyn SearchBackend>)>,
    keep: Arc<KeepHit>,
}

impl CompositeSearch {
    pub fn new(backends: Vec<(String, Arc<dyn SearchBackend>)>, keep: Arc<KeepHit>) -> Self {
        Self { backends, keep }
    }

    /// Fold the states of the backends (in store order) into one.
    ///
    /// One backend passes through verbatim. None is ready with no identity.
    /// Several: the least ready readiness and its progress, an epoch hashed
    /// from every store's own, and no revision.
    fn fold(states: &[(&str, &SearchState)]) -> SearchState {
        match states {
            [] => SearchState::synchronous(),
            [(_, only)] => (*only).clone(),
            _ => {
                let mut least = states[0].1;
                for (_, state) in &states[1..] {
                    if readiness_rank(state.readiness) < readiness_rank(least.readiness) {
                        least = state;
                    }
                }
                let mut pairs: Vec<String> = states
                    .iter()
                    .map(|(store, state)| {
                        format!(
                            "{store}:{}",
                            state.projection_epoch.as_deref().unwrap_or("")
                        )
                    })
                    .collect();
                pairs.sort();
                let digest = blake3::hash(pairs.join("\n").as_bytes()).to_hex();
                SearchState {
                    readiness: least.readiness,
                    progress: least.progress.clone(),
                    projection_epoch: Some(digest[..16].to_owned()),
                    revision: None,
                }
            }
        }
    }
}

/// Lower is less ready. A readiness this order does not name would be placed
/// as not ready; the match is exhaustive so a new value must be ranked here.
fn readiness_rank(readiness: SearchReadiness) -> u8 {
    match readiness {
        SearchReadiness::Failed => 0,
        SearchReadiness::Building => 1,
        SearchReadiness::CatchingUp => 2,
        SearchReadiness::Stale => 3,
        SearchReadiness::Ready => 4,
    }
}

/// The readiness under which a backend's hits are believed: the set under which
/// the detached FTS5 backend answers with hits at all. A catching-up index
/// answers from a consistent snapshot of what it has indexed.
fn serves_hits(readiness: SearchReadiness) -> bool {
    matches!(
        readiness,
        SearchReadiness::Ready | SearchReadiness::CatchingUp
    )
}

/// Best first: bm25 rank ascending (lower is better), then `timeline_id`.
fn best_first(a: &SearchHit, b: &SearchHit) -> Ordering {
    a.score
        .total_cmp(&b.score)
        .then_with(|| a.timeline_id.cmp(&b.timeline_id))
}

impl SearchBackend for CompositeSearch {
    fn state(&self) -> SearchState {
        let states: Vec<SearchState> = self.backends.iter().map(|(_, b)| b.state()).collect();
        let named: Vec<(&str, &SearchState)> = self
            .backends
            .iter()
            .zip(&states)
            .map(|((name, _), state)| (name.as_str(), state))
            .collect();
        Self::fold(&named)
    }

    fn search(&self, query: SearchQuery) -> Result<SearchOutput, SearchError> {
        let limit = usize::try_from(query.limit).unwrap_or(0);
        let mut answers = Vec::with_capacity(self.backends.len());
        for (name, backend) in &self.backends {
            // The first error in store order is the composite's error.
            answers.push((name.as_str(), backend.search(query.clone())?));
        }

        // The state is folded from the snapshots the backends answered with.
        let states: Vec<(&str, &SearchState)> = answers
            .iter()
            .map(|(name, out)| (*name, &out.state))
            .collect();
        let state = Self::fold(&states);

        let single = answers.len() == 1;
        let mut hits: Vec<SearchHit> = Vec::new();
        for (name, output) in answers {
            if !single && !serves_hits(output.state.readiness) {
                continue;
            }
            hits.extend(output.hits.into_iter().filter(|hit| (self.keep)(name, hit)));
        }
        if !single {
            hits.sort_by(best_first);
            hits.truncate(limit);
        }
        Ok(SearchOutput { state, hits })
    }
}
