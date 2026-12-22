//! Reapply current adapter admission before any archived session metadata.
//!
//! Older ledgers may name sessions which today's normalizer deliberately
//! omits, one session for two that today are told apart, or a child under
//! another root. Their opening native record is still authoritative; the
//! archived source alone cannot decide whether to recreate a canonical header,
//! or whose the source is.

use std::collections::{BTreeMap, HashMap, HashSet};

use rosetta_adapter_support::{AgentAdapter, FileStat, StreamDriver};
use rosetta_capture::SourceDef;
use rosetta_core::rows::{SessionRow, SessionTitleRow};
use rosetta_core::{IngestOp, Ms, ids};
use serde::{Deserialize, Serialize};

/// What today's adapter reads in a source's opening record.
#[derive(Default)]
pub(super) struct Opening {
    excluded: bool,
    own_part: Option<OwnPart>,
    /// The root of a child's session, and when the transcript that names it
    /// begins.
    root: Option<(Ms, String)>,
}

impl Opening {
    pub(super) fn read(
        adapter: &dyn AgentAdapter,
        runtime_id: &str,
        source: &SourceDef,
        payload: &[u8],
    ) -> Self {
        if adapter.stream_driver(&source.stream_id) != Some(StreamDriver::JsonLines) {
            return Self::default();
        }
        // A ledger frame holds one complete native record, without requiring
        // the original file or a second parser for its native provenance.
        let skim = adapter.skim(
            &source.stream_id,
            &FileStat {
                relative_path: source.relative_path.clone(),
                size: payload.len() as u64,
                modified_ms: 0,
            },
            payload,
            &[],
        );
        let native = &source.native_session_id;
        let mut opening = Self {
            excluded: skim.ledger_only && skim.session_id.as_ref() == Some(native),
            ..Self::default()
        };
        if let Some(named) = skim.root_session_id.as_deref() {
            let root = ids::session_id(runtime_id, named);
            if skim.own_part {
                opening.own_part = Some(OwnPart {
                    session_id: crate::meta::own_part_id(runtime_id, named, native),
                    origin: ids::session_id(runtime_id, native),
                    root,
                });
            } else {
                opening.root = Some((skim.started_at.unwrap_or(Ms::MAX), root));
            }
        }
        opening
    }
}

/// A fork's own part of its origin's subagent. An older ledger has one
/// session, the origin's, for the parts of both.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnPart {
    session_id: String,
    origin: String,
    root: String,
}

impl OwnPart {
    /// The same row or title, of this part under its fork.
    fn of(&self, op: &IngestOp) -> Option<IngestOp> {
        match op {
            IngestOp::SessionMeta(row) if row.id == self.origin => {
                Some(IngestOp::SessionMeta(SessionRow {
                    id: self.session_id.clone(),
                    parent_session_id: Some(self.root.clone()),
                    root_session_id: self.root.clone(),
                    ..row.clone()
                }))
            }
            IngestOp::SessionTitle(row) if row.session_id == self.origin => {
                Some(IngestOp::SessionTitle(SessionTitleRow {
                    session_id: self.session_id.clone(),
                    ..row.clone()
                }))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct AdmissionScan {
    openings: HashMap<(String, u64), Opening>,
}

impl AdmissionScan {
    /// Keep what a generation's opening says. The opening of a replacement
    /// that reuses a rejected generation's number speaks for it.
    pub(super) fn note(&mut self, source: &SourceDef, generation: u64, opening: Opening) {
        let key = (source.relative_path.clone(), generation);
        if opening.excluded || opening.own_part.is_some() || opening.root.is_some() {
            self.openings.insert(key, opening);
        } else {
            self.openings.remove(&key);
        }
    }

    pub(super) fn finish(
        mut self,
        surviving: &BTreeMap<String, (u64, SourceDef)>,
    ) -> ReplayAdmission {
        let mut admission = ReplayAdmission::default();
        let mut earliest: HashMap<&str, Ms> = HashMap::new();
        for (path, (generation, source)) in surviving {
            let opening = self.openings.remove(&(path.clone(), *generation));
            let Opening {
                excluded,
                own_part,
                root,
            } = opening.unwrap_or_default();
            if source.ledger_only || excluded {
                admission
                    .excluded_sessions
                    .insert(source.session_id.clone());
            }
            // A ledger without the fork itself has no session to put it under.
            if let Some(part) = own_part
                && surviving
                    .values()
                    .any(|(_, source)| source.session_id == part.root)
            {
                admission.own_parts.insert(path.clone(), part);
            }
            if let Some((begins, root)) = root
                && earliest
                    .get(source.session_id.as_str())
                    .is_none_or(|earliest| begins < *earliest)
            {
                earliest.insert(&source.session_id, begins);
                admission.roots.insert(source.session_id.clone(), root);
            }
        }
        admission
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct ReplayAdmission {
    excluded_sessions: HashSet<String>,
    /// By the path of its transcript.
    own_parts: BTreeMap<String, OwnPart>,
    /// The root each child's earliest transcript names. An older ledger can
    /// have the child under a fork, whose folder holds a copy of its sidecar.
    roots: HashMap<String, String>,
}

impl ReplayAdmission {
    /// Let an archived metadata batch say what today's adapter would. `known`
    /// holds the sessions that have a row by now.
    pub(super) fn project_meta(&self, ops: &mut Vec<IngestOp>, known: &mut HashSet<String>) {
        ops.retain(|op| match op {
            IngestOp::SessionMeta(row) => !self.excluded_sessions.contains(&row.id),
            IngestOp::SessionTitle(row) => !self.excluded_sessions.contains(&row.session_id),
            _ => true,
        });
        let mut named = HashSet::new();
        for op in ops.iter() {
            if let IngestOp::SessionMeta(row) = op {
                named.insert(row.id.clone());
            }
        }
        known.extend(named.iter().cloned());
        for op in ops.iter_mut() {
            if let IngestOp::SessionMeta(row) = op
                && let Some(root) = self.roots.get(&row.id)
                && *root != row.root_session_id
                && known.contains(root)
            {
                // Another subagent stays the parent.
                if row
                    .parent_session_id
                    .as_ref()
                    .is_none_or(|parent| *parent == row.root_session_id)
                {
                    row.parent_session_id = Some(root.clone());
                }
                row.root_session_id.clone_from(root);
            }
        }
        for part in self.own_parts.values() {
            // Once, when its fork has a row: what the origin's says later is
            // the origin's.
            if named.contains(&part.origin)
                && known.contains(&part.root)
                && known.insert(part.session_id.clone())
            {
                let rows: Vec<_> = ops.iter().filter_map(|op| part.of(op)).collect();
                ops.extend(rows);
            }
        }
    }

    pub(super) fn project_source(&self, source: &mut SourceDef) {
        // Apply at session scope: a metadata-only sibling may have no opening
        // raw record of its own. This changes only the disposable projection,
        // never the source definitions already stored in the raw ledger.
        if let Some(part) = self.own_parts.get(&source.relative_path) {
            source.session_id.clone_from(&part.session_id);
        }
        source.ledger_only |= self.excluded_sessions.contains(&source.session_id);
    }
}
