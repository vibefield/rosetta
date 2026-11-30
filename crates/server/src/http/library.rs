//! `GET /api/artifacts` over several stores: one library, merged as search
//! is.
//!
//! Each store answers a page of its own library, newest first, from its own
//! cursor. The pages are merged in the store's order (`sort_at` then the
//! publication id, both descending), and a row is kept only from the store
//! that owns its session (a session the hub does not know is kept). A row is
//! answered only once every store has shown what sorts before it: no store
//! whose page was full may hold an unseen row above the last row answered.
//!
//! The cursor is the server's own. It carries, for each store, where its walk
//! stands (not started, at that store's own cursor, or done), and it binds
//! the store set's generation (read first), the library revision summed over
//! the stores and the stores' names in order: any change of the three answers
//! 410 `cursor_expired`, as a store's own cursor does when its library moved.
//! A page may hold fewer rows than asked while a next cursor stands, when the
//! rows a store held belonged to sessions another store owns.
//!
//! Every store is read in one SQLite snapshot of its own, held for the whole
//! request, so the place a walk stops is read from the rows the page saw.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use rosetta_store::html_artifacts::{
    self, ArtifactEntry, ArtifactListRequest, ArtifactPage, ListError,
};
use rosetta_store::queries;

use super::{AppState, Failure, ProjectionReader, shared_reads, store_err};
use crate::stores::StoreHandle;

/// Rows a page answers when the request names no limit, and the most it may.
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 100;
/// The longest cursor this route reads.
const MAX_CURSOR: usize = 64 * 1024;

/// Where one store's walk stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Walk {
    /// Nothing of this store read yet.
    Start,
    /// Read up to this store cursor.
    At(String),
    /// Every row of this store was answered.
    Done,
}

type Filter = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[derive(Debug, Serialize, Deserialize)]
struct Cursor {
    generation: u64,
    revision: Option<u64>,
    stores: Vec<String>,
    query: Filter,
    walks: Vec<Walk>,
}

fn encode(cursor: &Cursor) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(cursor).expect("cursor serialization"))
}

fn decode(text: &str) -> Option<Cursor> {
    if text.len() > MAX_CURSOR {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Whether `text` is a cursor of this route: a one-store library given one
/// answers that the set of stores changed under it.
pub(super) fn is_merged_cursor(text: &str) -> bool {
    decode(text).is_some()
}

fn list_error(error: ListError) -> Failure {
    match error {
        ListError::Invalid => Failure::bad_request("invalid artifact filter or cursor"),
        ListError::Expired => Failure::cursor_expired(),
        ListError::Store(error) => store_err(error),
    }
}

/// The order of the library: `sort_at` (a publication's time, 0 when it has
/// none) then its id, both descending, as one store orders it.
fn key(entry: &ArtifactEntry) -> (i64, &str) {
    (
        entry.publication.published_at.unwrap_or(0),
        entry.publication.id.as_str(),
    )
}

/// The merged page over `stores` (at least two).
pub(super) async fn list(
    state: AppState,
    stores: Vec<Arc<StoreHandle>>,
    request: ArtifactListRequest,
) -> Result<ArtifactPage, Failure> {
    // The generation first: a change between it and the revision then leaves
    // the older generation bound, which the next page refuses.
    let generation = state.stores.generation();
    let revision = state.hub.library_revision();
    let names: Vec<String> = stores.iter().map(|store| store.name.clone()).collect();
    let query: Filter = (
        request.q.clone(),
        request.agent.clone(),
        request.project.clone(),
        request.artifact_id.clone(),
    );
    let walks = match request.cursor.as_deref() {
        None => vec![Walk::Start; stores.len()],
        Some(text) => {
            let Some(cursor) = decode(text) else {
                // A one-store library's cursor, given after a store joined.
                return Err(if text.starts_with('{') {
                    Failure::cursor_expired()
                } else {
                    Failure::bad_request("invalid artifact filter or cursor")
                });
            };
            if cursor.query != query {
                return Err(Failure::bad_request("invalid artifact filter or cursor"));
            }
            if cursor.generation != generation
                || cursor.revision != revision
                || cursor.stores != names
                || cursor.walks.len() != names.len()
            {
                return Err(Failure::cursor_expired());
            }
            cursor.walks
        }
    };
    let limit = request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let projections: Vec<Arc<ProjectionReader>> = stores
        .iter()
        .map(|store| store.projection.clone())
        .collect();
    let hidden: Vec<bool> = stores
        .iter()
        .map(|store| !store.projection.is_published())
        .collect();
    let hub = state.hub.clone();
    let keep = move |store: &str, entry: &ArtifactEntry| {
        hub.owner(&entry.publication.session_id)
            .is_none_or(|owner| owner == store)
    };
    let merged = tokio::task::spawn_blocking(move || {
        nest(&projections, &[], &mut |conns| {
            let walk = Pages {
                names: &names,
                conns,
                hidden: &hidden,
                request: &request,
                limit,
            };
            walk.merge(&walks, &keep)
        })
    })
    .await
    .map_err(|error| Failure::internal(format!("read task failed: {error}")))??;
    let (entries, walks, canonical_ready) = merged;
    let next_cursor = walks.iter().any(|walk| *walk != Walk::Done).then(|| {
        encode(&Cursor {
            generation,
            revision,
            stores: stores.iter().map(|store| store.name.clone()).collect(),
            query,
            walks,
        })
    });
    Ok(ArtifactPage {
        entries,
        next_cursor,
        canonical_ready,
    })
}

/// Hold one read snapshot of each projection, in order, then run `read` over
/// all of them.
fn nest<T>(
    projections: &[Arc<ProjectionReader>],
    held: &[&Connection],
    read: &mut dyn FnMut(&[&Connection]) -> Result<T, Failure>,
) -> Result<T, Failure> {
    match projections.split_first() {
        None => read(held),
        Some((first, rest)) => shared_reads::run(first, |conn| {
            let mut next: Vec<&Connection> = held.to_vec();
            next.push(conn);
            nest(rest, &next, read)
        }),
    }
}

/// Every store's snapshot and what one page asks of it.
struct Pages<'a> {
    names: &'a [String],
    conns: &'a [&'a Connection],
    hidden: &'a [bool],
    request: &'a ArtifactListRequest,
    limit: u32,
}

impl Pages<'_> {
    /// Store `at`'s page of at most `limit` rows from where its walk stands.
    fn read(&self, at: usize, from: Option<&str>, limit: u32) -> Result<ArtifactPage, Failure> {
        let request = ArtifactListRequest {
            cursor: from.map(str::to_owned),
            limit: Some(limit),
            ..self.request.clone()
        };
        html_artifacts::list(self.conns[at], &request, self.hidden[at]).map_err(list_error)
    }

    /// The merged page's rows, each store's walk after it, and whether every
    /// store's library is complete.
    fn merge(
        &self,
        walks: &[Walk],
        keep: &dyn Fn(&str, &ArtifactEntry) -> bool,
    ) -> Result<(Vec<ArtifactEntry>, Vec<Walk>, bool), Failure> {
        let mut ready = true;
        let mut pages: Vec<Option<ArtifactPage>> = Vec::with_capacity(walks.len());
        for (at, walk) in walks.iter().enumerate() {
            let page = match walk {
                Walk::Done => {
                    ready &= queries::projection_state(self.conns[at])
                        .map_err(store_err)?
                        .canonical_ready;
                    None
                }
                Walk::Start => Some(self.read(at, None, self.limit)?),
                Walk::At(cursor) => Some(self.read(at, Some(cursor), self.limit)?),
            };
            if let Some(page) = &page {
                ready &= page.canonical_ready;
            }
            pages.push(page);
        }
        // The horizon: the latest last row of a store whose page was full.
        // Below it that store may hold rows no page has shown yet.
        let horizon = pages
            .iter()
            .flatten()
            .filter(|page| page.next_cursor.is_some())
            .filter_map(|page| page.entries.last().map(key))
            .max();
        let mut seen: Vec<(usize, &ArtifactEntry)> = pages
            .iter()
            .enumerate()
            .filter_map(|(at, page)| page.as_ref().map(|page| (at, page)))
            .flat_map(|(at, page)| page.entries.iter().map(move |entry| (at, entry)))
            .filter(|(_, entry)| horizon.is_none_or(|horizon| key(entry) >= horizon))
            .collect();
        seen.sort_by(|(a_at, a), (b_at, b)| key(b).cmp(&key(a)).then(a_at.cmp(b_at)));
        let kept: Vec<(usize, &ArtifactEntry)> = seen
            .into_iter()
            .filter(|(at, entry)| keep(&self.names[*at], entry))
            .take(self.limit as usize)
            .collect();
        // Where every walk stops: the last row answered when the page is
        // full, else the horizon, else nowhere (every store is read out).
        let stop = if kept.len() == self.limit as usize {
            kept.last().map(|(_, entry)| key(entry))
        } else {
            horizon
        };
        let mut next = Vec::with_capacity(walks.len());
        for (at, walk) in walks.iter().enumerate() {
            let Some(page) = &pages[at] else {
                next.push(Walk::Done);
                continue;
            };
            let consumed = match stop {
                None => page.entries.len(),
                Some(stop) => page
                    .entries
                    .iter()
                    .take_while(|entry| key(entry) >= stop)
                    .count(),
            };
            next.push(if consumed == page.entries.len() {
                match &page.next_cursor {
                    Some(cursor) => Walk::At(cursor.clone()),
                    None => Walk::Done,
                }
            } else if consumed == 0 {
                walk.clone()
            } else {
                // Part of the page was answered: the store's own cursor after
                // its last answered row, read again in the same snapshot.
                let from = match walk {
                    Walk::At(cursor) => Some(cursor.as_str()),
                    _ => None,
                };
                let part = self.read(at, from, consumed as u32)?;
                Walk::At(part.next_cursor.ok_or_else(|| {
                    Failure::internal("a store's library ended inside the page it answered")
                })?)
            });
        }
        let entries = kept.into_iter().map(|(_, entry)| entry.clone()).collect();
        Ok((entries, next, ready))
    }
}
