//! Plan logical transcripts from bounded native headers and DB selectors.
//! Plans are transient. Their selected header and inherited raw records are
//! captured together in one source generation, making offline replay closed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use rosetta_adapter_support::AgentAdapter;
use rosetta_adapter_support::transcripts::TranscriptHeader;
use rosetta_capture::input::{InputSegment, InputSource};
use rosetta_core::rows::RuntimeRow;
use rosetta_store::{Store, queries};

use super::{MetaOutput, MetaReport, SessionFile, pick};
use crate::{IngestOptions, PipelineError};

/// The most transcripts one composed view chains, its own included.
const MAX_BASE_LINKS: usize = 128;

struct Node {
    file: SessionFile,
    header: TranscriptHeader,
    header_len: u64,
    header_hash: [u8; 32],
}

/// Plan each session's logical transcript from the sources the pass read.
///
/// `inventory` are the candidates: the files the pass read, less those it
/// refused. A store's cursor is taken up again only for one of them, so a
/// pass that opens only chosen sessions passes its picked files alone, and
/// no file it did not pick, or refused, comes back from the store.
///
/// `bases` is that pass's whole inventory, and `None` in every other pass. A
/// picked transcript can continue a base transcript nobody picked; such a
/// base is found there by the source id its name carries, and only its first
/// record is read (see [`find_bases`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    store: &Store,
    inventory: &[rosetta_capture::ScannedFile],
    bases: Option<&[rosetta_capture::ScannedFile]>,
    opts: &IngestOptions,
    report: &mut MetaReport,
    output: &mut MetaOutput,
) -> Result<(), PipelineError> {
    // The inventory has already been deduplicated by logical path. Keep the
    // stat alongside the input so recovering a cursor needs no second walk.
    let mut candidates: HashMap<_, _> = inventory
        .iter()
        .filter_map(|file| {
            adapter
                .transcript_location(&file.relative_path)
                .map(|l| (l.logical_path, (l.source, file)))
        })
        .collect();
    if candidates.is_empty() && output.selections.is_empty() {
        return Ok(());
    }
    // A transcript this pass refused is no candidate: a cursor the store
    // holds for its path must not take it back up under another session.
    for (refused, _) in &output.refused {
        candidates.remove(refused);
    }
    for file in &output.files {
        candidates.remove(&file.relative_path);
    }
    let cursors = queries::cursor_sources_with_prefix(store.conn(), &runtime.id, "")?;
    // Cursor paths are unique within a runtime. Keep their query order
    // within each session: the first transcript and its aliases must stay
    // the same across a restart, including when a branch has disappeared.
    let mut by_session: HashMap<_, Vec<_>> = HashMap::new();
    for cursor @ (path, stream, session) in &cursors {
        opts.check_cancelled()?;
        by_session.entry(session).or_default().push(cursor);
        if let Some((input, facts)) = candidates.remove(path)
            && let Some(row) = queries::session(store.conn(), session)?
        {
            output.files.push(SessionFile {
                input: Some(input),
                ledger_only: false,
                relative_path: path.clone(),
                stream_id: stream.clone(),
                file_format: rosetta_adapter_support::FileFormat::Jsonl,
                discipline: rosetta_adapter_support::FileDiscipline::AppendOnly,
                driver: rosetta_adapter_support::StreamDriver::JsonLines,
                session_id: session.clone(),
                native_session_id: row.native_session_id,
                size: facts.size,
                modified_ms: facts.modified_ms,
                agent_version: None,
                source_missing: false,
                tree_parent: None,
                cut_len: None,
                cut_modified_ms: None,
            });
        }
    }
    let mut first_by_native = HashMap::new();
    let mut nodes = BTreeMap::new();
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in &output.files {
        opts.check_cancelled()?;
        first_by_native
            .entry(&file.native_session_id)
            .or_insert(file);
        let Some(input) = &file.input else {
            continue;
        };
        let head = match input.head(root, crate::MAX_PROJECTED_RECORD_BYTES) {
            Ok(Some(head)) => head,
            Ok(None) => {
                groups.entry(file.native_session_id.clone()).or_default();
                continue;
            }
            Err(error) if error.incomplete_input() => {
                groups.entry(file.native_session_id.clone()).or_default();
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let header = match adapter.transcript_header(&file.relative_path, &head.bytes) {
            Ok(Some(header)) => header,
            Ok(None) => continue,
            Err(_) => {
                groups.entry(file.native_session_id.clone()).or_default();
                report.files_unidentified += 1;
                continue;
            }
        };
        groups
            .entry(header.session_id.clone())
            .or_default()
            .push(header.source_id.clone());
        if nodes
            .insert(
                header.source_id.clone(),
                Node {
                    file: file.clone(),
                    header,
                    header_len: head.bytes.len() as u64,
                    header_hash: *blake3::hash(&head.bytes).as_bytes(),
                },
            )
            .is_some()
        {
            return Err(PipelineError::Config(
                "ambiguous immutable transcript identity".into(),
            ));
        }
    }
    if let Some(bases) = bases {
        let refused: BTreeSet<&str> = output
            .refused
            .iter()
            .map(|(path, _)| path.as_str())
            .collect();
        find_bases(adapter, runtime, root, bases, &refused, &mut nodes, opts)?;
    }
    // Reuse an older plain-path cursor, including after its native file was
    // archived or removed. This keeps upgrades and later reverts in one
    // logical source rather than merging abandoned branches into a session.
    let mut retained = Vec::new();
    let mut handled = BTreeSet::new();
    for (native, selection) in &output.selections {
        groups.entry(native.clone()).or_default();
        let _ = selection;
    }
    for (native, ids) in &groups {
        opts.check_cancelled()?;
        let selected = if let Some(selection) = output.selections.get(native) {
            let path = Path::new(&selection.path);
            let relative = if path.is_absolute() {
                path.strip_prefix(root).ok()
            } else {
                Some(path)
            };
            relative
                .and_then(Path::to_str)
                .and_then(|path| adapter.transcript_location(path))
                .and_then(|location| {
                    ids.iter().find_map(|id| {
                        let node = &nodes[id];
                        (node.file.relative_path == location.logical_path).then_some(node)
                    })
                })
        } else if ids.len() == 1 {
            nodes.get(&ids[0])
        } else {
            // Multiple branches without an authoritative selector are
            // ambiguous. Never guess "newest" and expose discarded history.
            None
        };
        let template = selected
            .map(|n| &n.file)
            .or_else(|| ids.first().map(|id| &nodes[id].file))
            .or_else(|| first_by_native.get(native).copied());
        let Some(template) = template else {
            continue;
        };
        let mut file = template.clone();
        handled.insert(native.clone());
        file.driver = rosetta_adapter_support::StreamDriver::JsonLines;
        file.file_format = rosetta_adapter_support::FileFormat::Jsonl;
        file.discipline = rosetta_adapter_support::FileDiscipline::AppendOnly;
        // A missing selected source still contributes an incomplete transcript
        // obligation, so its metadata-only DB member cannot mark it Indexed.
        if file.input.is_none()
            && let Some(selection) = output.selections.get(native)
        {
            let path = Path::new(&selection.path);
            if let Some(location) = path
                .strip_prefix(root)
                .ok()
                .or(Some(path))
                .and_then(Path::to_str)
                .and_then(|p| adapter.transcript_location(p))
            {
                file.relative_path = location.logical_path;
                if let Some(stream) = adapter.layout().matching_stream(&file.relative_path) {
                    file.stream_id = stream.id.clone();
                }
            } else {
                file.relative_path = format!("missing-transcript/{native}");
            }
        }
        let mut existing = by_session
            .get(&file.session_id)
            .into_iter()
            .flatten()
            .copied()
            .filter(|(path, _, _)| adapter.transcript_location(path).is_some());
        file.relative_path = existing
            .next()
            .map(|(path, _, _)| path.clone())
            .unwrap_or_else(|| {
                ids.iter()
                    .map(|id| &nodes[id].file.relative_path)
                    .min()
                    .cloned()
                    .unwrap_or_else(|| file.relative_path.clone())
            });
        file.input = Some(match selected {
            Some(node) => compose(node, &nodes, root).unwrap_or_else(|_| InputSource {
                prefix: Vec::new(),
                segments: vec![],
            }),
            None => InputSource {
                prefix: Vec::new(),
                segments: vec![],
            },
        });
        if selected.is_some_and(|node| node.header.base.is_some()) {
            // This is a new virtual byte stream; its ancestor cuts are
            // explicit and its own file is pinned when capture starts.
            file.cut_len = None;
        }
        // Pre-selection importers could have projected several branches as
        // independent sources. Keep those bounded compatibility cursors on
        // the SAME selected view, so each replaces its abandoned contribution
        // and offline replay cannot resurrect it. No new alias is created;
        // fresh imports still have exactly one logical transcript per thread.
        // Mirroring later changes is essential: merely fixing the aliases
        // once would leave their old selected view alive after another revert.
        for (path, stream, _) in existing {
            let mut alias = file.clone();
            alias.relative_path = path.clone();
            alias.stream_id = stream.clone();
            retained.push(alias);
        }
        retained.push(file);
    }
    output
        .files
        .retain(|file| file.input.is_none() || !handled.contains(&file.native_session_id));
    output.files.extend(retained);
    Ok(())
}

/// Find, by name, each base transcript a planned one continues and the pass
/// did not read.
///
/// A base is part of the history of the transcript that continues it, so its
/// records up to the continuation's cut belong to that transcript's view.
/// Each base missing from `nodes` is looked up in `inventory` by the source
/// id its name carries ([`AgentAdapter::transcript_source_id`]), and only its
/// first record is read: the header that places its records under the
/// continuation. A base found this way joins `nodes` and nothing else, so it
/// never becomes a source of its own.
///
/// A transcript the pass `refused` (by the path it is rostered by) holds
/// what its name does not give, so it is no base of another, whatever
/// source id its name carries.
///
/// From each planned transcript the walk follows at most [`MAX_BASE_LINKS`]
/// links, as a composed view does. It ends at a base no name gives, at a
/// source id two files' names give, at a base that cannot be opened or whose
/// header cannot be read, and at one that names another source than its
/// name: such a view stays incomplete, as one whose base is missing does.
fn find_bases(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    inventory: &[rosetta_capture::ScannedFile],
    refused: &BTreeSet<&str>,
    nodes: &mut BTreeMap<String, Node>,
    opts: &IngestOptions,
) -> Result<(), PipelineError> {
    if nodes.values().all(|node| node.header.base.is_none()) {
        return Ok(());
    }
    // `None`: two files' names give the same source id, and neither is used.
    let mut by_name: BTreeMap<String, Option<&rosetta_capture::ScannedFile>> = BTreeMap::new();
    for file in inventory {
        if !refused.is_empty()
            && refused.contains(pick::name_key(adapter, &file.relative_path).as_str())
        {
            continue;
        }
        if let Some(source_id) = adapter.transcript_source_id(&file.relative_path) {
            by_name
                .entry(source_id)
                .and_modify(|found| *found = None)
                .or_insert(Some(file));
        }
    }
    if by_name.is_empty() {
        return Ok(());
    }
    let planned: Vec<String> = nodes.keys().cloned().collect();
    for start in planned {
        let mut current = start;
        let mut seen = BTreeSet::new();
        // `seen` holds the chain so far, `current` last; a cycle ends it.
        while seen.insert(current.clone()) {
            let Some(base) = nodes
                .get(&current)
                .and_then(|node| node.header.base.as_ref())
                .map(|base| base.source_id.clone())
            else {
                break;
            };
            // The base would lie past what a composed view chains.
            if seen.len() >= MAX_BASE_LINKS {
                break;
            }
            if !nodes.contains_key(&base) {
                opts.check_cancelled()?;
                let Some(Some(file)) = by_name.get(&base) else {
                    break;
                };
                let Some(node) = base_node(adapter, runtime, root, file) else {
                    break;
                };
                if node.header.source_id != base {
                    break;
                }
                nodes.insert(base.clone(), node);
            }
            current = base;
        }
    }
    Ok(())
}

/// One base transcript, from its first record alone. `None` when the name
/// is not a transcript's, or the first record cannot be opened, cannot be
/// read or names no header.
///
/// Nobody picked the base, so it does not decide whether the transcripts
/// that were picked are read: a base that cannot be opened or read (no
/// permission, a failing disk) ends the walk there, as a missing one does.
/// The caller honours a stop before each base.
fn base_node(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    file: &rosetta_capture::ScannedFile,
) -> Option<Node> {
    let location = adapter.transcript_location(&file.relative_path)?;
    let Ok(Some(head)) = location
        .source
        .head(root, crate::MAX_PROJECTED_RECORD_BYTES)
    else {
        return None;
    };
    let Ok(Some(header)) = adapter.transcript_header(&location.logical_path, &head.bytes) else {
        return None;
    };
    let stream_id = adapter
        .layout()
        .matching_stream(&location.logical_path)
        .map(|stream| stream.id.clone())
        .unwrap_or_default();
    Some(Node {
        file: SessionFile {
            input: Some(location.source),
            ledger_only: false,
            relative_path: location.logical_path,
            stream_id,
            file_format: rosetta_adapter_support::FileFormat::Jsonl,
            discipline: rosetta_adapter_support::FileDiscipline::AppendOnly,
            driver: rosetta_adapter_support::StreamDriver::JsonLines,
            session_id: rosetta_core::ids::session_id(&runtime.id, &header.session_id),
            native_session_id: header.session_id.clone(),
            size: file.size,
            modified_ms: file.modified_ms,
            agent_version: None,
            source_missing: false,
            tree_parent: None,
            cut_len: None,
            cut_modified_ms: None,
        },
        header_len: head.bytes.len() as u64,
        header_hash: *blake3::hash(&head.bytes).as_bytes(),
        header,
    })
}

fn segment(node: &Node, start: u64, end: Option<u64>) -> InputSegment {
    let mut segment = node.file.input.as_ref().expect("decoded source").segments[0].clone();
    segment.start = start;
    segment.end = end;
    segment.header_hash = Some(node.header_hash);
    segment
}

fn compose(
    selected: &Node,
    nodes: &BTreeMap<String, Node>,
    root: &Path,
) -> Result<InputSource, ()> {
    if selected.header.base.is_none() {
        return Ok(InputSource {
            prefix: Vec::new(),
            segments: vec![segment(selected, 0, None)],
        });
    }
    let mut seen = BTreeSet::new();
    let mut chain = Vec::new();
    let mut node = selected;
    let mut end = None;
    let mut end_record_index = None;
    loop {
        if chain.len() >= MAX_BASE_LINKS
            || !seen.insert(node.header.source_id.clone())
            || !node.header.paginated
        {
            return Err(());
        }
        let mut part = segment(node, 0, end);
        part.end_record_index = end_record_index;
        chain.push(part);
        let Some(base) = &node.header.base else {
            break;
        };
        if base.end_ordinal == 0
            || base.end_offset == 0
            || node.header.start_ordinal != base.end_ordinal
        {
            return Err(());
        }
        node = nodes.get(&base.source_id).ok_or(())?;
        if base.end_offset < node.header_len || base.end_ordinal <= node.header.start_ordinal {
            return Err(());
        }
        end = Some(base.end_offset);
        end_record_index = Some(base.end_ordinal);
    }
    chain.reverse();
    // The selected header configures the normalizer first. Each original
    // header then marks the owner of its following records. These are native
    // bytes, not a synthetic protocol; the ledger is self-contained.
    let prefix = selected
        .file
        .input
        .as_ref()
        .ok_or(())?
        .head(root, crate::MAX_PROJECTED_RECORD_BYTES)
        .map_err(|_| ())?
        .ok_or(())?
        .bytes;
    if *blake3::hash(&prefix).as_bytes() != selected.header_hash {
        return Err(());
    }
    Ok(InputSource {
        prefix,
        segments: chain,
    })
}
