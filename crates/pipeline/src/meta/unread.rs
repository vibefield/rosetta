//! What a file nobody could read still says of its sessions: by its name,
//! and by what the pass read of them elsewhere.
//!
//! A metadata pass goes on without such a file, and two things would then be
//! settled as if the file were not there. A session known from another source
//! (a sidecar, a database, a child that names it) would be `Indexed` with
//! none of its messages, so its transcript is owed ([`roster`]). And where
//! some folders or sessions are left out, a session that only that file ties
//! to one of them would be captured, so it waits ([`withhold`]).

use std::collections::{BTreeMap, BTreeSet};

use rosetta_adapter_support::{AgentAdapter, StreamDriver};
use rosetta_capture::ScannedFile;
use rosetta_capture::input::{InputCandidate, InputEncoding, InputSource};
use rosetta_core::ids;
use rosetta_core::rows::{RuntimeRow, StreamState};
use rosetta_store::{Store, queries};

use super::{CwdAdmission, MetaOutput, SessionFile, exclusions, own_part_id};
use crate::{PipelineError, UnreadableFile};

/// Roster each transcript of `unreadable` whose name gives a session this
/// pass has a row of, or one the store still holds unfinished: a resumed
/// build replays such a row and has to say what became of it. It is owed
/// under a plan that captures nothing ([`InputSource::into_unread`]): the
/// stream pass meets what is wrong with the file and holds the session
/// `Streaming`, and once the file opens it is for a new inventory to say
/// whose it is.
pub(super) fn roster(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    inventory: &[ScannedFile],
    unreadable: &[UnreadableFile],
    store: &Store,
    output: &mut MetaOutput,
) -> Result<(), PipelineError> {
    for shut in unreadable {
        let path = &shut.relative_path;
        let Some(stream) = adapter.layout().matching_stream(path) else {
            continue;
        };
        if adapter.stream_driver(&stream.id) != Some(StreamDriver::JsonLines) {
            continue;
        }
        let Some(native) = adapter.named_path(path).and_then(|name| name.session) else {
            continue;
        };
        let session_id = ids::session_id(&runtime.id, &native);
        // The name is a guess, and what was read of the file before is not:
        // one read as another session's, or as no session's, stays that.
        if queries::cursor_state(store.conn(), &runtime.id, path)?
            .is_some_and(|cursor| cursor.session_id.as_ref() != Some(&session_id))
        {
            continue;
        }
        if !output.session_positions.contains_key(&session_id)
            && queries::session(store.conn(), &session_id)?
                .is_none_or(|row| row.stream_state == StreamState::Indexed)
        {
            continue;
        }
        // An agent whose transcripts are planned has one per session, and
        // the plan is made: another branch of the session is not owed.
        let planned = adapter.transcript_location(path).is_some();
        if output.files.iter().any(|file| {
            file.relative_path == *path
                || (planned
                    && file.driver == StreamDriver::JsonLines
                    && file.session_id == session_id)
        }) {
            continue;
        }
        let walked = inventory.iter().find_map(|file| {
            let location = adapter.transcript_location(&file.relative_path);
            match location {
                Some(location) => {
                    (location.logical_path == *path).then_some((file, location.source))
                }
                None => (file.relative_path == *path).then(|| {
                    let whole = InputSource::single(vec![InputCandidate {
                        path: path.clone(),
                        encoding: InputEncoding::Plain,
                    }]);
                    (file, whole)
                }),
            }
        });
        let Some((file, input)) = walked else {
            continue;
        };
        output.files.push(SessionFile {
            input: Some(input.into_unread()),
            ledger_only: false,
            relative_path: path.clone(),
            stream_id: stream.id.clone(),
            file_format: stream.file_format,
            discipline: stream.discipline,
            driver: StreamDriver::JsonLines,
            session_id,
            native_session_id: native,
            size: file.size,
            modified_ms: file.modified_ms,
            agent_version: None,
            source_missing: false,
            tree_parent: None,
            cut_len: None,
            cut_modified_ms: None,
        });
    }
    Ok(())
}

/// `file`, which could not be read, as a stream pass may still be given it:
/// under a plan that captures nothing.
pub(super) fn unread(file: &SessionFile) -> SessionFile {
    let input = file.input.clone().unwrap_or_else(|| {
        InputSource::single(vec![InputCandidate {
            path: file.relative_path.clone(),
            encoding: InputEncoding::Plain,
        }])
    });
    SessionFile {
        input: Some(input.into_unread()),
        ..file.clone()
    }
}

/// The sessions a pass withholds because of a file it could not read.
///
/// Where some folders or sessions are left out, whose a session is decides
/// whether it may be captured at all, and what is captured into the raw
/// ledger cannot be taken back. Its own folder is not enough to know: a
/// parent that is left out takes it along. So each session such a file may
/// speak for waits, with all that hangs under it, whatever the other sources
/// said of it. Its rows and its ledger entries stay as they are.
#[derive(Debug, Default)]
pub(super) struct InDoubt {
    pub(super) sessions: BTreeSet<String>,
    /// How many of them this pass had a source of.
    pub(super) sourced: usize,
    /// The files that leave them in doubt.
    pub(super) files: BTreeSet<String>,
}

/// Drop from `output` what `unreadable` leaves in doubt. It runs after the
/// selection and the folder policy, which withhold what they can judge and
/// read into `admission` the links the store retained.
pub(super) fn withhold(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    unreadable: &[UnreadableFile],
    admission: &CwdAdmission,
    output: &mut MetaOutput,
) -> InDoubt {
    let mut doubt = InDoubt::default();
    if admission.is_empty() {
        return doubt;
    }
    let mut anyone = false;
    for file in unreadable {
        let path = &file.relative_path;
        let stream = adapter.layout().matching_stream(path);
        if stream.is_some_and(|stream| !adapter.tells_ownership(&stream.id)) {
            continue;
        }
        let named = match adapter.named_path(path) {
            Some(name) => {
                // In a fork's tree it may speak for the fork's own part.
                if let Some(native) = &name.session {
                    let own = own_part_id(&runtime.id, &name.owner, native);
                    doubt.sessions.insert(own);
                }
                Some(name.session.unwrap_or(name.owner))
            }
            None => stream.and_then(|stream| adapter.database_owner(&stream.id, path)),
        };
        doubt.files.insert(path.clone());
        match named {
            Some(native) => {
                doubt.sessions.insert(ids::session_id(&runtime.id, &native));
            }
            // A shared database, say, may speak for any of them.
            None => anyone = true,
        }
    }
    let sourced: BTreeSet<String> = output
        .files
        .iter()
        .map(|file| file.session_id.clone())
        .collect();
    if anyone {
        doubt.sessions.extend(admission.parents.keys().cloned());
        doubt
            .sessions
            .extend(output.sessions.iter().map(|row| row.id.clone()));
        doubt.sessions.extend(sourced.iter().cloned());
    }
    if doubt.sessions.is_empty() {
        return doubt;
    }
    let mut links = admission.parents.clone();
    for row in &output.sessions {
        links.entry(row.id.clone()).or_default().extend(
            [row.parent_session_id.as_ref(), Some(&row.root_session_id)]
                .into_iter()
                .flatten()
                .filter(|above| *above != &row.id)
                .cloned(),
        );
    }
    // The only file that says whose child a source is may be the one nobody
    // could read. The tree its path lies in is said all the same, where the
    // path names the session that was read there: a copy of a transcript in
    // another session's folder is no child of that one.
    for file in &output.files {
        let Some(name) = adapter.named_path(&file.relative_path) else {
            continue;
        };
        let named = name.session.map(|own| ids::session_id(&runtime.id, &own));
        let owner = ids::session_id(&runtime.id, &name.owner);
        if owner != file.session_id && named.as_ref() == Some(&file.session_id) {
            links
                .entry(file.session_id.clone())
                .or_default()
                .insert(owner);
        }
    }
    let mut below: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, above) in &links {
        for above in above {
            below.entry(above).or_default().push(id);
        }
    }
    let mut pending: Vec<String> = doubt.sessions.iter().cloned().collect();
    while let Some(id) = pending.pop() {
        for child in below.get(id.as_str()).into_iter().flatten() {
            if doubt.sessions.insert((*child).to_owned()) {
                pending.push((*child).to_owned());
            }
        }
    }
    doubt.sourced = doubt.sessions.intersection(&sourced).count();
    exclusions::withhold(output, &doubt.sessions, &links);
    doubt
}
