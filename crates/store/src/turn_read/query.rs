//! The turn read's queries over the canonical rows: a session read by turns,
//! newest first, in one bounded pass.
//!
//! What it costs is the point. A page's openers are found by a backward walk
//! of the `(session_id, ordinal)` key, its rows are read once, forward, as
//! scalar columns (no prose, and of `detail` only the notice and summary
//! fields the digest needs), and they are folded here. Only the rows a page
//! sends whole are decoded: each turn's prompt, and the replies, requests and
//! compactions among its newest parts. A run is sent as its digest, so a turn
//! of 2,000 rows costs the same to send closed as a turn of 2.
//!
//! Every statement seeks the message table by its session key: none scans it,
//! none walks a session's family, and none orders by a rowid. Each is a named
//! constant, so the plan checks below read the very text the read runs.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rosetta_core::rows::Ms;
use rosetta_core::timeline::{AttachmentRef, SummaryPurpose, ToolStatus, TurnEndOutcome};
use rosetta_core::{TimelineEntry, ToolActionKind};
use rusqlite::{CachedStatement, Connection, OptionalExtension, Row, params};
use serde::de::DeserializeOwned;
use serde::de::value::StrDeserializer;

use super::{
    ConversationTurn, KindCount, McpCalls, RUN_MEDIA_MAX, TURN_PARTS_MAX, TURN_PREVIEW_MAX_BYTES,
    TurnMark, TurnMedia, TurnOutcome, TurnPart, TurnRun, TurnState,
};
use crate::{StoreError, message_codec};

/// The opener rule, in SQL: a `user` row, or a row whose group opens a turn
/// (`human_turn`, `parent_invocation`). One text, so every statement opens the
/// same turns.
macro_rules! opener {
    () => {
        "(type = 'user' OR group_kind IN ('human_turn', 'parent_invocation'))"
    };
}
pub(crate) use opener;

/// The scalar columns a row is folded from, in [`Scalar::read`]'s order.
macro_rules! scalars {
    () => {
        concat!(
            "ordinal, timeline_id, type, ",
            opener!(),
            ",
             ts, COALESCE(activity_first_at, ts), COALESCE(activity_last_at, ts),
             tool_namespace, tool_provider, tool_kind, tool_status,
             CASE WHEN type = 'notice' THEN json_extract(detail,
                  '$.notice.type', '$.notice.outcome', '$.notice.reason') END,
             CASE WHEN type = 'summary' THEN json_extract(detail, '$.purpose') END,
             CASE WHEN type = 'tool_use' AND instr(tool_detail, '\"attachments\"') > 0
                  THEN json_extract(tool_detail, '$.attachments') END"
        )
    };
}

/// The newest openers in `[?3, ?2)`, newest first, at most `?4`: the walk back
/// from a page's end.
const OPENERS_BEFORE: &str = concat!(
    "SELECT ordinal, timeline_id FROM message
     WHERE session_id = ?1 AND ordinal < ?2 AND ordinal >= ?3 AND ",
    opener!(),
    "
     ORDER BY ordinal DESC LIMIT ?4"
);

/// The session's first row: a turn with no prompt starts there when that row
/// opens none.
const FIRST_ROW: &str = concat!(
    "SELECT ordinal, timeline_id, ",
    opener!(),
    " FROM message
     WHERE session_id = ?1 ORDER BY ordinal ASC LIMIT 1"
);

/// The rows of turns, forward from a turn's first row (`?2`). The read stops
/// at the first opener past the turns it wants.
const TURN_ROWS: &str = concat!(
    "SELECT ",
    scalars!(),
    "
     FROM message WHERE session_id = ?1 AND ordinal >= ?2 ORDER BY ordinal ASC"
);

/// Every row of a session, forward, with at most `?2` characters of each
/// opener's text.
const OUTLINE_ROWS: &str = concat!(
    "SELECT ",
    scalars!(),
    ",
     CASE WHEN ",
    opener!(),
    " THEN substr(content, 1, ?2) END
     FROM message WHERE session_id = ?1 ORDER BY ordinal ASC"
);

/// One row, whole: a prompt, or a part that is sent.
const ROW_AT: &str = "SELECT * FROM message WHERE session_id = ?1 AND ordinal = ?2";

/// The opener at or before `?2`: the start of the turn that holds that row.
const HOLDER: &str = concat!(
    "SELECT ordinal, timeline_id FROM message
     WHERE session_id = ?1 AND ordinal <= ?2 AND ",
    opener!(),
    "
     ORDER BY ordinal DESC LIMIT 1"
);

/// The latest recorded end past `?2`: whether a later turn ended, for the
/// turns a read holds no later end of.
const LATEST_END_AFTER: &str = "SELECT ordinal FROM message
     WHERE session_id = ?1 AND ordinal > ?2 AND type = 'notice'
       AND json_extract(detail, '$.notice.type') = 'turn_ended'
     ORDER BY ordinal DESC LIMIT 1";

/// A row by its timeline id: its ordinal, and whether it opens a turn.
const KEY_ROW: &str = concat!(
    "SELECT ordinal, ",
    opener!(),
    " FROM message
     WHERE session_id = ?1 AND timeline_id = ?2"
);

/// The first opener past `?2`: the start of the next turn.
const NEXT_OPENER: &str = concat!(
    "SELECT ordinal FROM message
     WHERE session_id = ?1 AND ordinal > ?2 AND ",
    opener!(),
    "
     ORDER BY ordinal ASC LIMIT 1"
);

/// The last row before `?2`.
const LAST_BEFORE: &str = "SELECT ordinal FROM message
     WHERE session_id = ?1 AND ordinal < ?2 ORDER BY ordinal DESC LIMIT 1";

/// A page of turns: oldest first, and whether older turns are left in the
/// range that was asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnWindow {
    /// Oldest first.
    pub turns: Vec<ConversationTurn>,
    /// A turn older than `turns[0]` starts in the range asked.
    pub more_before: bool,
}

/// The newest `limit` turns of a session whose first row is below `before`
/// and at or above `since` (an opener's ordinal; a turn with no prompt starts
/// at the session's first row), oldest first. One walk back over the openers,
/// one forward pass over the window's scalar columns, the sent rows decoded
/// whole, and at most one probe for a later end.
pub fn turn_page(
    conn: &Connection,
    session_id: &str,
    before: Option<i64>,
    since: Option<i64>,
    limit: i64,
) -> Result<TurnWindow, StoreError> {
    let limit = limit.max(0);
    let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
    let before = before.unwrap_or(i64::MAX);
    let since = since.unwrap_or(i64::MIN);
    let mut starts = Vec::new();
    {
        let mut stmt = conn.prepare_cached(OPENERS_BEFORE)?;
        let rows = stmt.query_map(
            params![session_id, before, since, limit.saturating_add(1)],
            |row| {
                Ok(Start {
                    ordinal: row.get(0)?,
                    key: row.get(1)?,
                    opener: true,
                })
            },
        )?;
        for row in rows {
            starts.push(row?);
        }
    }
    // The walk reached the start of the range: rows before the session's
    // first opener are a turn of their own when they fall in it.
    if starts.len() <= wanted
        && let Some(first) = first_row(conn, session_id)?
        && !first.opener
        && (since..before).contains(&first.ordinal)
    {
        starts.push(first);
    }
    let more_before = starts.len() > wanted;
    starts.truncate(wanted);
    starts.reverse();
    Ok(TurnWindow {
        turns: read_turns(conn, session_id, &starts)?,
        more_before,
    })
}

/// Each turn that holds one of `ordinals`, once, oldest first. An ordinal no
/// turn holds (before the session's first row, or past its last) answers
/// nothing.
pub fn turns_holding(
    conn: &Connection,
    session_id: &str,
    ordinals: &[i64],
) -> Result<Vec<ConversationTurn>, StoreError> {
    let asked: BTreeSet<i64> = ordinals.iter().copied().collect();
    let first = first_row(conn, session_id)?;
    let mut starts: BTreeMap<i64, Start> = BTreeMap::new();
    {
        let mut holder = conn.prepare_cached(HOLDER)?;
        // Newest first: once a turn's start is found, every asked ordinal
        // between it and the one that found it is held by the same turn.
        let mut held_from = i64::MAX;
        for &ordinal in asked.iter().rev() {
            if ordinal >= held_from {
                continue;
            }
            let found = holder
                .query_row(params![session_id, ordinal], |row| {
                    Ok(Start {
                        ordinal: row.get(0)?,
                        key: row.get(1)?,
                        opener: true,
                    })
                })
                .optional()?;
            // No opener at or before it: the turn with no prompt holds it,
            // when the session's first row opens none and is not after it.
            let Some(start) = found.or_else(|| {
                first
                    .clone()
                    .filter(|row| !row.opener && row.ordinal <= ordinal)
            }) else {
                continue;
            };
            held_from = start.ordinal;
            starts.entry(start.ordinal).or_insert(start);
        }
    }
    let starts: Vec<Start> = starts.into_values().collect();
    let mut turns = read_turns(conn, session_id, &starts)?;
    turns.retain(|turn| {
        asked
            .range(turn.first_ordinal..=turn.last_ordinal)
            .next()
            .is_some()
    });
    Ok(turns)
}

/// The ordinal of the row `timeline_id` names in this session.
pub fn ordinal_of(
    conn: &Connection,
    session_id: &str,
    timeline_id: &str,
) -> Result<Option<i64>, StoreError> {
    Ok(key_row(conn, session_id, timeline_id)?.map(|(ordinal, _)| ordinal))
}

/// One mark per turn of the session, oldest first: its key, range, bounds,
/// state, the media of its tool rows (uncapped) and a preview of its prompt.
/// One forward pass over the session's scalar columns.
pub fn turn_outline(conn: &Connection, session_id: &str) -> Result<Vec<TurnMark>, StoreError> {
    let mut stmt = conn.prepare_cached(OUTLINE_ROWS)?;
    let preview_chars = i64::try_from(TURN_PREVIEW_MAX_BYTES).unwrap_or(i64::MAX);
    let mut rows = stmt.query(params![session_id, preview_chars])?;
    let mut marks: Vec<MarkFold> = Vec::new();
    while let Some(row) = rows.next()? {
        let scalar = Scalar::read(row)?;
        if marks.is_empty() || scalar.opener {
            let preview = row.get::<_, Option<String>>(SCALAR_COLUMNS)?;
            marks.push(MarkFold::new(&scalar, preview));
        }
        if let Some(mark) = marks.last_mut() {
            mark.add(&scalar);
        }
    }
    let newest = marks.len().saturating_sub(1);
    let mut later_end = false;
    let mut out: Vec<TurnMark> = marks
        .into_iter()
        .enumerate()
        .rev()
        .map(|(index, mark)| {
            let state = state_of(mark.end, index == newest, later_end);
            later_end |= mark.end.is_some();
            TurnMark {
                key: mark.key,
                first_ordinal: mark.first_ordinal,
                last_ordinal: mark.last_ordinal,
                first_at: mark.first_at,
                last_at: mark.last_at,
                preview: mark.preview,
                state,
                media: mark.media,
            }
        })
        .collect();
    out.reverse();
    Ok(out)
}

/// The range `(first, last)` of the turn keyed `key`: an opener's timeline id,
/// or, for a turn with no prompt, its first row's. `None` when no turn has
/// that key (a row that opens no turn is not a key, unless it is the first row
/// of a session whose first turn has no prompt).
pub fn turn_range(
    conn: &Connection,
    session_id: &str,
    key: &str,
) -> Result<Option<(i64, i64)>, StoreError> {
    let Some((first, opener)) = key_row(conn, session_id, key)? else {
        return Ok(None);
    };
    if !opener && first_row(conn, session_id)?.is_none_or(|row| row.ordinal != first) {
        return Ok(None);
    }
    let next: Option<i64> = conn
        .prepare_cached(NEXT_OPENER)?
        .query_row(params![session_id, first], |row| row.get(0))
        .optional()?;
    let last: Option<i64> = conn
        .prepare_cached(LAST_BEFORE)?
        .query_row(params![session_id, next.unwrap_or(i64::MAX)], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(Some((first, last.unwrap_or(first))))
}

/// Where a turn starts: its first row, its key, and whether that row opens it.
#[derive(Debug, Clone)]
struct Start {
    ordinal: i64,
    key: String,
    opener: bool,
}

fn first_row(conn: &Connection, session_id: &str) -> Result<Option<Start>, StoreError> {
    Ok(conn
        .prepare_cached(FIRST_ROW)?
        .query_row(params![session_id], |row| {
            Ok(Start {
                ordinal: row.get(0)?,
                key: row.get(1)?,
                opener: row.get(2)?,
            })
        })
        .optional()?)
}

fn key_row(
    conn: &Connection,
    session_id: &str,
    timeline_id: &str,
) -> Result<Option<(i64, bool)>, StoreError> {
    Ok(conn
        .prepare_cached(KEY_ROW)?
        .query_row(params![session_id, timeline_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?)
}

/// A canonical wire word parsed into its closed enum; `None` for a word this
/// build does not know.
fn wire<T: DeserializeOwned>(text: &str) -> Option<T> {
    T::deserialize(StrDeserializer::<serde::de::value::Error>::new(text)).ok()
}

/// What a row is to its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// An agent row.
    Reply,
    /// A question tool row, or a permission request.
    Request,
    /// A compaction summary row.
    Compaction,
    /// A compaction notice: the part only when no compaction summary follows
    /// it before the turn's next reply, request or end; otherwise in no part.
    CompactionNotice,
    /// A recorded end: the turn's outcome, never a part and never in a run.
    Ended,
    /// Everything else: a row of a run.
    Run,
}

/// A tool row's share of the counts.
#[derive(Debug)]
struct ToolFacts {
    /// The MCP server, for a call whose namespace is `mcp`.
    server: Option<String>,
    kind: Option<ToolActionKind>,
    failed: bool,
    running: bool,
}

/// One row as the pass reads it: the scalar columns, never its prose.
#[derive(Debug)]
struct Scalar {
    ordinal: i64,
    timeline_id: String,
    opener: bool,
    role: Role,
    at: Option<Ms>,
    first_at: Option<Ms>,
    last_at: Option<Ms>,
    tool: Option<ToolFacts>,
    thought: bool,
    runtime_error: bool,
    /// A recorded end's outcome and reason.
    end: Option<(Option<TurnEndOutcome>, Option<String>)>,
    /// A tool row's `attachments`, as JSON.
    attachments: Option<String>,
}

/// How many columns [`scalars!`] selects.
const SCALAR_COLUMNS: usize = 14;

impl Scalar {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        let kind: String = row.get(2)?;
        let namespace: Option<String> = row.get(7)?;
        let provider: Option<String> = row.get(8)?;
        let tool_kind = row
            .get::<_, Option<String>>(9)?
            .and_then(|kind| wire::<ToolActionKind>(&kind));
        let status = row
            .get::<_, Option<String>>(10)?
            .and_then(|status| wire::<ToolStatus>(&status));
        let notice: Vec<Option<String>> = row
            .get::<_, Option<String>>(11)?
            .and_then(|json| serde_json::from_str::<Vec<serde_json::Value>>(&json).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect();
        let notice_type = notice.first().cloned().flatten();
        let purpose = row
            .get::<_, Option<String>>(12)?
            .and_then(|purpose| wire::<SummaryPurpose>(&purpose));
        let role = match (kind.as_str(), notice_type.as_deref()) {
            ("agent", _) => Role::Reply,
            ("tool_use", _) if tool_kind == Some(ToolActionKind::Question) => Role::Request,
            ("summary", _) if purpose == Some(SummaryPurpose::Compaction) => Role::Compaction,
            ("notice", Some("permission_requested")) => Role::Request,
            ("notice", Some("compaction")) => Role::CompactionNotice,
            ("notice", Some("turn_ended")) => Role::Ended,
            _ => Role::Run,
        };
        let tool = (kind == "tool_use").then(|| ToolFacts {
            server: provider.filter(|_| namespace.as_deref() == Some("mcp")),
            kind: tool_kind,
            failed: matches!(
                status,
                Some(ToolStatus::Failed | ToolStatus::Denied | ToolStatus::TimedOut)
            ),
            running: matches!(status, Some(ToolStatus::Pending | ToolStatus::Running)),
        });
        let end = (role == Role::Ended).then(|| {
            let outcome = notice.get(1).cloned().flatten();
            (
                outcome.as_deref().and_then(wire::<TurnEndOutcome>),
                notice.get(2).cloned().flatten(),
            )
        });
        Ok(Self {
            ordinal: row.get(0)?,
            timeline_id: row.get(1)?,
            opener: row.get(3)?,
            role,
            at: row.get(4)?,
            first_at: row.get(5)?,
            last_at: row.get(6)?,
            tool,
            thought: kind == "thinking",
            runtime_error: kind == "notice" && notice_type.as_deref() == Some("runtime_error"),
            end,
            attachments: row.get(13)?,
        })
    }

    /// The row's tool attachments that parse; one that does not is skipped.
    fn media(&self) -> Vec<AttachmentRef> {
        let Some(json) = &self.attachments else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<serde_json::Value>>(json)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect()
    }
}

fn earliest(a: Option<Ms>, b: Option<Ms>) -> Option<Ms> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn latest(a: Option<Ms>, b: Option<Ms>) -> Option<Ms> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The counts of a run or of a whole turn.
#[derive(Debug, Default)]
struct Tally {
    tools: u32,
    mcp: BTreeMap<String, u32>,
    /// In the order each kind first appears.
    kinds: Vec<KindCount>,
    thoughts: u32,
    failed: u32,
    running: u32,
    first_at: Option<Ms>,
    last_at: Option<Ms>,
}

impl Tally {
    fn add(&mut self, row: &Scalar) {
        self.first_at = earliest(self.first_at, row.first_at);
        self.last_at = latest(self.last_at, row.last_at);
        if let Some(tool) = &row.tool {
            self.tools = self.tools.saturating_add(1);
            if let Some(server) = &tool.server {
                let calls = self.mcp.entry(server.clone()).or_default();
                *calls = calls.saturating_add(1);
            }
            if let Some(kind) = tool.kind {
                match self.kinds.iter_mut().find(|counted| counted.kind == kind) {
                    Some(counted) => counted.count = counted.count.saturating_add(1),
                    None => self.kinds.push(KindCount { kind, count: 1 }),
                }
            }
            self.failed = self.failed.saturating_add(u32::from(tool.failed));
            self.running = self.running.saturating_add(u32::from(tool.running));
        }
        self.thoughts = self.thoughts.saturating_add(u32::from(row.thought));
        self.failed = self.failed.saturating_add(u32::from(row.runtime_error));
    }

    /// Calls by server, sorted by server.
    fn mcp(&self) -> Vec<McpCalls> {
        self.mcp
            .iter()
            .map(|(server, calls)| McpCalls {
                server: server.clone(),
                calls: *calls,
            })
            .collect()
    }
}

/// One run as its rows arrive: its counts and its newest media.
struct RunFold {
    first_ordinal: i64,
    last_ordinal: i64,
    tally: Tally,
    media: VecDeque<TurnMedia>,
    media_omitted: u32,
}

impl RunFold {
    fn new(first_ordinal: i64) -> Self {
        Self {
            first_ordinal,
            last_ordinal: first_ordinal,
            tally: Tally::default(),
            media: VecDeque::new(),
            media_omitted: 0,
        }
    }

    fn add(&mut self, row: &Scalar) {
        self.last_ordinal = row.ordinal;
        self.tally.add(row);
        for attachment in row.media() {
            self.media.push_back(TurnMedia {
                timeline_id: row.timeline_id.clone(),
                attachment,
            });
            if self.media.len() > RUN_MEDIA_MAX {
                self.media.pop_front();
                self.media_omitted = self.media_omitted.saturating_add(1);
            }
        }
    }

    fn finish(self) -> TurnRun {
        let mcp = self.tally.mcp();
        TurnRun {
            first_ordinal: self.first_ordinal,
            last_ordinal: self.last_ordinal,
            first_at: self.tally.first_at,
            last_at: self.tally.last_at,
            tools: self.tally.tools,
            mcp,
            kinds: self.tally.kinds,
            thoughts: self.tally.thoughts,
            failed: self.tally.failed,
            running: self.tally.running,
            media: self.media.into(),
            media_omitted: self.media_omitted,
        }
    }
}

/// One turn's rows as the pass read them.
struct Fold {
    key: String,
    /// The opener's ordinal; `None` for a turn with no prompt.
    prompt: Option<i64>,
    rows: Vec<Scalar>,
    /// The pass reached the session's last row inside this turn.
    newest: bool,
    /// Rows nobody read lie after this turn: the next turn read does not
    /// follow it, or none does and it is not the session's newest.
    gap_after: bool,
}

impl Fold {
    fn new(start: &Start) -> Self {
        Self {
            key: start.key.clone(),
            prompt: start.opener.then_some(start.ordinal),
            rows: Vec::new(),
            newest: false,
            gap_after: false,
        }
    }

    fn first_ordinal(&self) -> i64 {
        self.rows.first().map_or(0, |row| row.ordinal)
    }

    fn last_ordinal(&self) -> i64 {
        self.rows.last().map_or(0, |row| row.ordinal)
    }

    /// The turn's last recorded end.
    fn end(&self) -> Option<&Scalar> {
        self.rows.iter().rev().find(|row| row.role == Role::Ended)
    }
}

/// The rows of the turns that start at `starts` (ascending), one forward
/// pass for each stretch of adjacent turns: the window of a page is one.
fn read_folds(
    conn: &Connection,
    session_id: &str,
    starts: &[Start],
) -> Result<Vec<Fold>, StoreError> {
    let mut folds: Vec<Fold> = Vec::with_capacity(starts.len());
    let mut stmt = conn.prepare_cached(TURN_ROWS)?;
    let mut next = 0;
    while let Some(start) = starts.get(next) {
        next += 1;
        let mut fold = Fold::new(start);
        let mut boundary = start.ordinal;
        let mut rows = stmt.query(params![session_id, start.ordinal])?;
        loop {
            let Some(row) = rows.next()? else {
                fold.newest = true;
                if !fold.rows.is_empty() {
                    folds.push(fold);
                }
                // Every start names a row at or before the session's last.
                return Ok(folds);
            };
            let row = Scalar::read(row)?;
            if row.opener && row.ordinal > boundary {
                let adjacent = starts
                    .get(next)
                    .is_some_and(|start| start.ordinal == row.ordinal);
                fold.gap_after = !adjacent;
                if !fold.rows.is_empty() {
                    folds.push(fold);
                }
                if !adjacent {
                    break;
                }
                fold = Fold::new(&starts[next]);
                boundary = row.ordinal;
                next += 1;
            }
            fold.rows.push(row);
        }
    }
    Ok(folds)
}

/// For each turn read: whether a later turn of the session has a recorded
/// end. Read from the turns themselves where they say it, else from ONE probe
/// for the latest end past the first rows nobody read.
fn later_ends(
    conn: &Connection,
    session_id: &str,
    folds: &[Fold],
) -> Result<Vec<bool>, StoreError> {
    let mut known = vec![false; folds.len()];
    let mut later = false;
    for (index, fold) in folds.iter().enumerate().rev() {
        known[index] = later;
        later |= fold.end().is_some();
    }
    let unsettled = (0..folds.len())
        .find(|&index| folds[index].end().is_none() && !folds[index].newest && !known[index]);
    let gap = unsettled.and_then(|from| (from..folds.len()).find(|&index| folds[index].gap_after));
    let latest = match gap {
        Some(index) => conn
            .prepare_cached(LATEST_END_AFTER)?
            .query_row(params![session_id, folds[index].last_ordinal()], |row| {
                row.get::<_, i64>(0)
            })
            .optional()?,
        None => None,
    };
    Ok(folds
        .iter()
        .zip(known)
        .map(|(fold, known)| known || latest.is_some_and(|end| end > fold.last_ordinal()))
        .collect())
}

fn state_of(end: Option<Option<TurnEndOutcome>>, newest: bool, later_end: bool) -> TurnState {
    match end {
        Some(Some(TurnEndOutcome::Finished)) => TurnState::Finished,
        Some(Some(TurnEndOutcome::Failed)) => TurnState::Failed,
        Some(Some(TurnEndOutcome::Stopped)) => TurnState::Stopped,
        Some(None) => TurnState::Unknown,
        None if newest => TurnState::Open,
        None if later_end => TurnState::CutOff,
        None => TurnState::Unknown,
    }
}

fn read_turns(
    conn: &Connection,
    session_id: &str,
    starts: &[Start],
) -> Result<Vec<ConversationTurn>, StoreError> {
    let folds = read_folds(conn, session_id, starts)?;
    let later = later_ends(conn, session_id, &folds)?;
    let mut whole = conn.prepare_cached(ROW_AT)?;
    folds
        .into_iter()
        .zip(later)
        .map(|(fold, later_end)| build(&mut whole, session_id, fold, later_end))
        .collect()
}

/// A part before its rows are decoded: a row by its ordinal, or a run.
enum Planned {
    Reply(i64),
    Request(i64),
    Compaction(i64),
    Run(TurnRun),
}

fn whole_row(
    stmt: &mut CachedStatement<'_>,
    session_id: &str,
    ordinal: i64,
) -> Result<Option<Box<TimelineEntry>>, StoreError> {
    Ok(stmt
        .query_row(params![session_id, ordinal], message_codec::decode_priced)
        .optional()?
        .map(Box::new))
}

/// Fold one turn's rows into the turn: its counts over the whole range, its
/// parts in ordinal order (the newest [`TURN_PARTS_MAX`] decoded), its state.
fn build(
    whole: &mut CachedStatement<'_>,
    session_id: &str,
    fold: Fold,
    later_end: bool,
) -> Result<ConversationTurn, StoreError> {
    let mut tally = Tally::default();
    for row in &fold.rows {
        tally.add(row);
    }
    let body = if fold.prompt.is_some() {
        &fold.rows[1..]
    } else {
        &fold.rows[..]
    };
    // A compaction notice is the part only when no compaction summary follows
    // it before the turn's next reply, request or end.
    let mut notice_is_part = vec![false; body.len()];
    let mut summary_ahead = false;
    for (index, row) in body.iter().enumerate().rev() {
        match row.role {
            Role::Reply | Role::Request => summary_ahead = false,
            Role::Compaction => summary_ahead = true,
            Role::CompactionNotice => notice_is_part[index] = !summary_ahead,
            Role::Ended | Role::Run => {}
        }
    }
    let mut planned = Vec::new();
    let mut run: Option<RunFold> = None;
    for (index, row) in body.iter().enumerate() {
        let part = match row.role {
            Role::Reply => Planned::Reply(row.ordinal),
            Role::Request => Planned::Request(row.ordinal),
            Role::Compaction => Planned::Compaction(row.ordinal),
            Role::CompactionNotice if notice_is_part[index] => Planned::Compaction(row.ordinal),
            Role::CompactionNotice | Role::Ended => continue,
            Role::Run => {
                run.get_or_insert_with(|| RunFold::new(row.ordinal))
                    .add(row);
                continue;
            }
        };
        if let Some(run) = run.take() {
            planned.push(Planned::Run(run.finish()));
        }
        planned.push(part);
    }
    if let Some(run) = run.take() {
        planned.push(Planned::Run(run.finish()));
    }
    let omitted = planned.len().saturating_sub(TURN_PARTS_MAX);
    let mut parts = Vec::with_capacity(planned.len() - omitted);
    for plan in planned.into_iter().skip(omitted) {
        let part = match plan {
            Planned::Run(run) => Some(TurnPart::Run { run }),
            Planned::Reply(ordinal) => {
                whole_row(whole, session_id, ordinal)?.map(|row| TurnPart::Reply { row })
            }
            Planned::Request(ordinal) => {
                whole_row(whole, session_id, ordinal)?.map(|row| TurnPart::Request { row })
            }
            Planned::Compaction(ordinal) => {
                whole_row(whole, session_id, ordinal)?.map(|row| TurnPart::Compaction { row })
            }
        };
        parts.extend(part);
    }
    let prompt = match fold.prompt {
        Some(ordinal) => whole_row(whole, session_id, ordinal)?.map(|row| *row),
        None => None,
    };
    let end = fold.end();
    let recorded = end.and_then(|row| row.end.as_ref());
    let outcome = TurnOutcome {
        state: state_of(recorded.map(|end| end.0), fold.newest, later_end),
        reason: recorded.and_then(|end| end.1.clone()),
        at: end.and_then(|row| row.at),
    };
    let (first_ordinal, last_ordinal) = (fold.first_ordinal(), fold.last_ordinal());
    let mcp = tally.mcp();
    Ok(ConversationTurn {
        key: fold.key,
        session_id: session_id.to_owned(),
        first_ordinal,
        last_ordinal,
        prompt,
        parts,
        parts_omitted: count(omitted),
        tools: tally.tools,
        mcp,
        kinds: tally.kinds,
        thoughts: tally.thoughts,
        failed: tally.failed,
        running: tally.running,
        first_at: tally.first_at,
        last_at: tally.last_at,
        outcome,
    })
}

/// One turn of the outline as its rows arrive.
struct MarkFold {
    key: String,
    first_ordinal: i64,
    last_ordinal: i64,
    first_at: Option<Ms>,
    last_at: Option<Ms>,
    preview: Option<String>,
    /// The last recorded end's outcome.
    end: Option<Option<TurnEndOutcome>>,
    media: u32,
}

impl MarkFold {
    fn new(first: &Scalar, preview: Option<String>) -> Self {
        Self {
            key: first.timeline_id.clone(),
            first_ordinal: first.ordinal,
            last_ordinal: first.ordinal,
            first_at: None,
            last_at: None,
            preview: preview.and_then(cut_preview),
            end: None,
            media: 0,
        }
    }

    fn add(&mut self, row: &Scalar) {
        self.last_ordinal = row.ordinal;
        self.first_at = earliest(self.first_at, row.first_at);
        self.last_at = latest(self.last_at, row.last_at);
        if let Some(end) = &row.end {
            self.end = Some(end.0);
        }
        self.media = self.media.saturating_add(count(row.media().len()));
    }
}

/// At most [`TURN_PREVIEW_MAX_BYTES`] of a prompt, cut on a character
/// boundary; `None` when nothing is left.
fn cut_preview(mut text: String) -> Option<String> {
    if text.len() > TURN_PREVIEW_MAX_BYTES {
        let mut cut = TURN_PREVIEW_MAX_BYTES;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use rusqlite::types::Null;

    use super::*;

    /// Every statement the read runs, by name.
    const STATEMENTS: [(&str, &str); 10] = [
        ("OPENERS_BEFORE", OPENERS_BEFORE),
        ("FIRST_ROW", FIRST_ROW),
        ("TURN_ROWS", TURN_ROWS),
        ("OUTLINE_ROWS", OUTLINE_ROWS),
        ("ROW_AT", ROW_AT),
        ("HOLDER", HOLDER),
        ("LATEST_END_AFTER", LATEST_END_AFTER),
        ("KEY_ROW", KEY_ROW),
        ("NEXT_OPENER", NEXT_OPENER),
        ("LAST_BEFORE", LAST_BEFORE),
    ];

    fn plan(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let unbound = vec![Null; stmt.parameter_count()];
        stmt.query_map(rusqlite::params_from_iter(unbound), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// The point of the read: no statement scans the message table, and each
    /// seeks it by an index whose order is the one it reads in. A temporary
    /// B-tree would sort every row a walk matched before its `LIMIT` applied.
    #[test]
    fn every_statement_seeks_the_message_table_and_none_scans_it() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::init(&conn).unwrap();
        for (name, sql) in STATEMENTS {
            let lines = plan(&conn, sql);
            println!("{name}: {lines:?}");
            if name == "LATEST_END_AFTER" {
                assert!(
                    lines.iter().any(|line| line.contains("message_turn_end")),
                    "the probe must skip rows without end notices: {lines:#?}"
                );
            }
            assert!(
                lines.iter().all(|line| !line.contains("SCAN message")),
                "{name} scans the message table: {lines:#?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.starts_with("SEARCH message USING")),
                "{name} seeks the message table by no index: {lines:#?}"
            );
            assert!(
                lines.iter().all(|line| !line.contains("TEMP B-TREE")),
                "{name} sorts: {lines:#?}"
            );
        }
    }

    #[test]
    fn a_preview_is_cut_on_a_character_boundary() {
        let short = "Add the notes tool".to_owned();
        assert_eq!(cut_preview(short.clone()), Some(short));
        assert_eq!(cut_preview(String::new()), None);
        // 1 + 2 × 100 bytes: byte 160 falls inside a two-byte character.
        let long = format!("a{}", "é".repeat(100));
        let cut = cut_preview(long.clone()).unwrap();
        assert_eq!(cut.len(), 159);
        assert!(long.starts_with(&cut));
        let exact = "x".repeat(TURN_PREVIEW_MAX_BYTES + 1);
        assert_eq!(cut_preview(exact).unwrap().len(), TURN_PREVIEW_MAX_BYTES);
    }
}
