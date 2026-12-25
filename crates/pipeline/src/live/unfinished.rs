//! The sources a session still waits for before it is read whole.

use std::collections::BTreeSet;

use rosetta_store::{Store, queries};

use super::LiveRunner;
use crate::PipelineError;
use crate::checkpoint::PipeCheckpoint;
use crate::meta::SessionFile;

impl LiveRunner<'_> {
    /// Nominate what a start has to settle again. A live batch commits its
    /// file checkpoints before it settles session readiness. A killed worker
    /// may leave a fully consumed file Pending, with no stat change to
    /// nominate it next time. Re-evaluate all admitted sibling sources from
    /// their cursors so an incomplete tail can still keep the session
    /// Streaming.
    pub(super) fn nominate_unfinished(
        &mut self,
        store: &Store,
        changed: &mut BTreeSet<String>,
    ) -> Result<(), PipelineError> {
        let unfinished = queries::unfinished_runtime_sessions(store.conn(), &self.runtime.id)?;
        if unfinished.is_empty() {
            return Ok(());
        }
        changed.extend(
            self.files
                .iter()
                .filter(|file| unfinished.contains(&file.session_id))
                .map(|file| file.relative_path.clone()),
        );
        let rostered = rostered(&self.files);
        for (session, path) in queries::unfinished_session_sources(store.conn(), &self.runtime.id)?
        {
            self.opts.check_cancelled()?;
            if changed.contains(&path) {
                continue;
            }
            // A complete archived source can stay offline. A partial or
            // unbound cursor still owns a share of readiness until that
            // source returns and an ordinary pass completes it.
            let Some(cursor) = queries::cursor_state(store.conn(), &self.runtime.id, &path)? else {
                continue;
            };
            let checkpoint = PipeCheckpoint::decode(&cursor.checkpoint);
            let complete = checkpoint.is_some_and(|checkpoint| {
                cursor.active_generation > 0
                    && cursor.active_generation == cursor.highest_generation
                    && checkpoint.source_generation == cursor.active_generation
                    && checkpoint.generation_clean
                    && (checkpoint.snapshot_revision.is_some()
                        || checkpoint
                            .tail_checkpoint()
                            .is_some_and(|tail| tail.unread_len == 0))
            });
            if !complete && !self.owes_nothing(store, &rostered, &session, &path)? {
                self.unfinished_sources
                    .entry(session)
                    .or_default()
                    .insert(path);
            }
        }
        Ok(())
    }

    /// An inventory may no longer hold a source a session waited for. The
    /// sources that session still has are nominated to settle it once none
    /// is left that owes it anything.
    pub(super) fn forget_settled(
        &mut self,
        store: &Store,
        changed: &mut BTreeSet<String>,
    ) -> Result<(), PipelineError> {
        if self.unfinished_sources.is_empty() {
            return Ok(());
        }
        let rostered = rostered(&self.files);
        let mut settled = Vec::new();
        for (session, paths) in &self.unfinished_sources {
            for path in paths {
                if self.owes_nothing(store, &rostered, session, path)? {
                    settled.push((session.clone(), path.clone()));
                }
            }
        }
        for (session, path) in settled {
            let Some(paths) = self.unfinished_sources.get_mut(&session) else {
                continue;
            };
            paths.remove(&path);
            if paths.is_empty() {
                self.unfinished_sources.remove(&session);
                changed.extend(
                    self.files
                        .iter()
                        .filter(|file| file.session_id == session)
                        .map(|file| file.relative_path.clone()),
                );
            }
        }
        Ok(())
    }

    /// Whether `session` need not wait for the source at `path`: no record of
    /// it was ever read, the roster does not hold it for that session, and
    /// its file is either gone or was read by the last inventory, which found
    /// nothing in it yet, or another session's transcript.
    fn owes_nothing(
        &self,
        store: &Store,
        rostered: &BTreeSet<(String, String)>,
        session: &str,
        path: &str,
    ) -> Result<bool, PipelineError> {
        if rostered.contains(&(session.to_owned(), path.to_owned())) {
            return Ok(false);
        }
        let read =
            queries::cursor_state(store.conn(), &self.runtime.id, path)?.is_some_and(|cursor| {
                cursor.highest_generation > 0
                    || PipeCheckpoint::decode(&cursor.checkpoint)
                        .is_none_or(|checkpoint| checkpoint.source_generation > 0)
            });
        Ok(!read
            && (self
                .admission_sources
                .has_read_transcript(self.adapter, path)
                || self.is_gone(path)))
    }

    /// Whether the file at `path` is not there any more, in any form its
    /// agent keeps it in. One whose folder does not answer is not gone.
    fn is_gone(&self, path: &str) -> bool {
        let mut forms = vec![path.to_owned()];
        forms.extend(path.split_once('#').map(|(file, _)| file.to_owned()));
        if let Some(location) = self.adapter.transcript_location(path) {
            forms.extend(
                location
                    .source
                    .segments
                    .into_iter()
                    .flat_map(|segment| segment.candidates)
                    .map(|candidate| candidate.path),
            );
        }
        forms.iter().all(|form| {
            std::fs::symlink_metadata(self.root.join(form))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
    }
}

/// The session and the path of every source of a roster.
fn rostered(files: &[SessionFile]) -> BTreeSet<(String, String)> {
    files
        .iter()
        .map(|file| (file.session_id.clone(), file.relative_path.clone()))
        .collect()
}
