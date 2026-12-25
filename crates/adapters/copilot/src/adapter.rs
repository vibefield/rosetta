//! The `AgentAdapter` boundary: all Copilot-specific stream admission,
//! metadata skimming, and normalization routing lives here.

use std::any::Any;
use std::collections::BTreeSet;

use rosetta_adapter_support::GroundTruthDoc;
use rosetta_adapter_support::adapter::{
    AgentAdapter, BoundPlan, FileStat, LineOutcome, NamedPath, NormalizeCtx, SkimResult,
    SnapshotPlan, SnapshotQuery, StreamDriver,
};
use rosetta_core::rows::{SessionRole, TitleKind};
use serde_json::Value;

use crate::normalize::{self, CopilotState};
use crate::raw::store::USAGE_EVENTS;
use crate::spec;
use crate::time::rfc3339_ms;
use crate::usage;

pub struct CopilotAdapter;

impl AgentAdapter for CopilotAdapter {
    fn kind(&self) -> &'static str {
        "copilot"
    }

    fn layout(&self) -> &GroundTruthDoc {
        spec::doc()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        match stream_id {
            spec::EVENTS => Some(StreamDriver::JsonLines),
            spec::SESSION_WORKSPACE => Some(StreamDriver::DocumentSnapshot),
            spec::SESSION_STORE => Some(StreamDriver::SqliteSnapshot),
            _ => None,
        }
    }

    fn census_session_streams(&self) -> Option<&'static [&'static str]> {
        Some(&[spec::EVENTS])
    }

    fn normalizer_version(&self) -> u32 {
        // 9: per-model shutdown intervals in exclusive buckets with billed
        // nano-AIU; no per-message output usage (§4.1.3).
        // 10: intervals carry their request count.
        // 11: metered calls come from the session store's per-call rows
        // (1-hour writes split, `-1m`/`-fast` model spellings), shutdown
        // intervals keep only unmetered usage and reset on required counters
        // alone, and float nano-AIU/premium counts no longer fail the line.
        // 12: image members are WebP with bounded display renditions.
        // 13: recorded tool images use durable optimized attachment members.
        // Still 13 after image members became recorded originals with WebP
        // renditions made after import (2026-11-01): legacy bundle refs stay
        // valid, so re-streaming every source is not worth it; a rebuild
        // converts them (docs/ARCHITECTURE.md).
        13
    }

    /// The store's per-call usage rows. `SELECT *` is compatibility
    /// machinery: 1.0.88 adds columns that the raw row type reads when
    /// present, without version-dependent SQL.
    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        (stream_id == spec::SESSION_STORE).then(|| SnapshotPlan {
            sessions_sql: USAGE_SESSIONS_SQL.to_owned(),
            record_queries: vec![SnapshotQuery {
                name: USAGE_EVENTS.to_owned(),
                sql: USAGE_ROWS_SQL.to_owned(),
            }],
        })
    }

    /// A store session is identified by the usage rows' own session id and
    /// dated by its first and last metered request. It proves no cwd, title
    /// or role: those belong to the session's events.jsonl and workspace.yaml.
    fn snapshot_session(&self, stream_id: &str, row: &Value) -> SkimResult {
        if stream_id != spec::SESSION_STORE {
            return SkimResult::default();
        }
        let stamp = |key: &str| row.get(key).and_then(Value::as_str).and_then(rfc3339_ms);
        SkimResult {
            session_id: row
                .get("native_session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .and_then(nonempty),
            started_at: stamp("first_at"),
            updated_at: stamp("last_at"),
            ..SkimResult::default()
        }
    }

    fn init_state(&self) -> Option<Box<dyn Any + Send>> {
        Some(Box::new(CopilotState::default()))
    }

    fn checkpoint_state(&self, state: Option<&(dyn Any + Send)>) -> Result<Option<Value>, String> {
        let state = state
            .and_then(|state| state.downcast_ref::<CopilotState>())
            .ok_or_else(|| "copilot checkpoint state has the wrong type".to_owned())?;
        serde_json::to_value(state)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    fn restore_state(
        &self,
        checkpoint: Option<&Value>,
    ) -> Result<Option<Box<dyn Any + Send>>, String> {
        match checkpoint {
            None => Ok(self.init_state()),
            Some(value) => serde_json::from_value::<CopilotState>(value.clone())
                .map(|state| Some(Box::new(state) as Box<dyn Any + Send>))
                .map_err(|error| error.to_string()),
        }
    }

    /// Read native facts from bounded windows only. The session id in the
    /// opening `session.start` is authoritative; the enclosing directory is
    /// the format-defined fallback when that first JSON line is clipped.
    fn skim(&self, stream_id: &str, stat: &FileStat, head: &[u8], tail: &[u8]) -> SkimResult {
        if stream_id == spec::SESSION_WORKSPACE {
            return workspace_skim(stat, head);
        }
        if stream_id != spec::EVENTS {
            return SkimResult::default();
        }

        let mut skim = Skim::default();
        for record in records(head_lines(head)) {
            skim.absorb(&record, true);
        }

        let whole_tail = tail.len() as u64 >= stat.size;
        for record in records(tail_lines(tail, whole_tail)) {
            skim.absorb(&record, whole_tail);
        }

        let session_id = skim
            .session_id
            .or_else(|| session_from_path(&stat.relative_path).map(str::to_owned));
        let role = skim
            .parent_session_id
            .as_ref()
            .map_or(SessionRole::Main, |_| SessionRole::Subagent);

        SkimResult {
            ledger_only: false,
            ops: Vec::new(),
            session_id,
            parent_session_id: skim.parent_session_id.clone(),
            delegation: None,
            // The grammar exposes an immediate spawning parent, but no
            // distinct root id. Until it does, that parent is the best native
            // root fact available for a detached child.
            root_session_id: skim.parent_session_id,
            own_part: false,
            role: Some(role),
            cwd: skim.cwd,
            project: None,
            agent_version: skim.agent_version,
            title: None,
            title_kind: None,
            summary: None,
            started_at: skim.started_at,
            updated_at: None,
        }
    }

    fn document_size_limit(&self, stream_id: &str, pipeline_limit: usize) -> usize {
        if stream_id == spec::SESSION_WORKSPACE {
            pipeline_limit.min(64 * 1024)
        } else {
            pipeline_limit
        }
    }

    fn document_records(
        &self,
        _stream_id: &str,
        _native_session_id: &str,
        _document: &[u8],
    ) -> Vec<Vec<u8>> {
        // Metadata is journaled through SessionMeta; events.jsonl remains the
        // only timeline source, and it uses the JSONL driver instead.
        Vec::new()
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, stream_id: &str, line: &[u8]) -> LineOutcome {
        if stream_id == spec::SESSION_STORE {
            return usage::calls::ingest_line(ctx, stream_id, line);
        }
        if stream_id != spec::EVENTS {
            return LineOutcome::parsed(Vec::new());
        }
        let mut state = take_state(ctx);
        let outcome = normalize::ingest_line(ctx, &mut state, stream_id, line);
        ctx.state = Some(state);
        outcome
    }

    /// A session's folder is named for it: `session-state/<id>/events.jsonl`
    /// and `session-state/<id>/workspace.yaml`. The name gives the session's
    /// own id and no tree: a detached child names its parent only inside its
    /// events, so it is never found from its parent's name. Folders are not
    /// named: nothing on disk is keyed by a working folder.
    fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
        let id = session_from_path(relative_path)?;
        Some(NamedPath {
            owner: id.to_owned(),
            session: Some(id.to_owned()),
            confirm: false,
        })
    }

    /// The session store holds each session's usage, and nothing of its
    /// working folder or parent.
    fn tells_ownership(&self, stream_id: &str) -> bool {
        stream_id != spec::SESSION_STORE
    }

    /// The session store is shared by every session: a pass that opens only
    /// chosen sessions lists the store's sessions among the chosen ids alone,
    /// through the usage table's session index. It names no parent and no
    /// working folder, so it has no children or folder statement.
    fn bound_plan(&self, stream_id: &str, _tables: &BTreeSet<String>) -> Option<BoundPlan> {
        (stream_id == spec::SESSION_STORE).then(|| BoundPlan {
            sessions_sql: USAGE_SESSIONS_BOUND_SQL.to_owned(),
            children_sql: None,
            folders_sql: None,
        })
    }
}

/// Only GitHub-metered sessions are listed: an unmetered (BYOK) session's
/// usage is accounted from its shutdown intervals (`crate::usage`), and a
/// session without a metered row would otherwise be an empty virtual source.
const USAGE_SESSIONS_SQL: &str = "\
    SELECT session_id AS native_session_id, \
           MIN(created_at) AS first_at, \
           MAX(created_at) AS last_at \
    FROM assistant_usage_events \
    WHERE total_nano_aiu > 0 \
    GROUP BY session_id \
    ORDER BY session_id";

/// [`USAGE_SESSIONS_SQL`] for the ids in `?1` alone: the same columns,
/// aliases, filter and order.
const USAGE_SESSIONS_BOUND_SQL: &str = "\
    SELECT session_id AS native_session_id, \
           MIN(created_at) AS first_at, \
           MAX(created_at) AS last_at \
    FROM assistant_usage_events \
    WHERE session_id IN (SELECT value FROM json_each(?1)) \
      AND total_nano_aiu > 0 \
    GROUP BY session_id \
    ORDER BY session_id";

/// Every row of the session, metered or not, so the raw ledger stays
/// lossless; the normalizer decides which ones are canonical usage.
const USAGE_ROWS_SQL: &str =
    "SELECT * FROM assistant_usage_events WHERE session_id = ?1 ORDER BY id";

#[derive(Default)]
struct Workspace {
    id: Option<String>,
    cwd: Option<String>,
    name: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

fn workspace_skim(stat: &FileStat, document: &[u8]) -> SkimResult {
    let Some(workspace) = parse_workspace(document) else {
        return SkimResult::default();
    };
    let path_id = session_from_path(&stat.relative_path).map(str::to_owned);
    let session_id = match (workspace.id, path_id) {
        (Some(id), Some(path)) if id != path => {
            // An identity disagreement is a compatibility failure, not
            // permission to attach another session's title. Returning no
            // member increments the pipeline's explicit unidentified count.
            return SkimResult::default();
        }
        (Some(id), _) => Some(id),
        (None, path) => path,
    };
    let title = workspace.name.and_then(nonempty);
    SkimResult {
        ledger_only: false,
        ops: Vec::new(),
        session_id,
        parent_session_id: None,
        delegation: None,
        root_session_id: None,
        own_part: false,
        role: Some(SessionRole::Main),
        cwd: workspace.cwd.and_then(nonempty),
        project: None,
        agent_version: None,
        title_kind: title.as_ref().map(|_| TitleKind::Explicit),
        title,
        summary: None,
        started_at: workspace.created_at.as_deref().and_then(rfc3339_ms),
        updated_at: workspace.updated_at.as_deref().and_then(rfc3339_ms),
    }
}

fn nonempty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn parse_workspace(document: &[u8]) -> Option<Workspace> {
    let text = std::str::from_utf8(document).ok()?;
    let mut workspace = Workspace::default();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || matches!(line, "---" | "...") {
            continue;
        }
        let (key, raw_value) = line.split_once(':')?;
        let key = key.trim();
        if !matches!(key, "id" | "cwd" | "name" | "created_at" | "updated_at") {
            continue;
        }
        let value = yaml_scalar(raw_value)?;
        match key {
            "id" => workspace.id = value,
            "cwd" => workspace.cwd = value,
            "name" => workspace.name = value,
            "created_at" => workspace.created_at = value,
            "updated_at" => workspace.updated_at = value,
            _ => unreachable!(),
        }
    }
    Some(workspace)
}

/// The writer emits a flat YAML mapping. Decode its scalar spellings without
/// accepting nested/block YAML that could make identity or title ambiguous.
fn yaml_scalar(raw: &str) -> Option<Option<String>> {
    let raw = raw.trim();
    if raw.is_empty() || matches!(raw, "null" | "Null" | "NULL" | "~") {
        return Some(None);
    }
    if raw.starts_with('"') {
        return serde_json::from_str::<String>(raw).ok().map(Some);
    }
    if let Some(quoted) = raw.strip_prefix('\'') {
        let quoted = quoted.strip_suffix('\'')?;
        return Some(Some(quoted.replace("''", "'")));
    }
    if matches!(raw, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
        return None;
    }
    let value = raw.split_once(" #").map_or(raw, |(value, _)| value).trim();
    Some((!value.is_empty()).then(|| value.to_owned()))
}

fn take_state(ctx: &mut NormalizeCtx) -> Box<CopilotState> {
    match ctx.state.take() {
        Some(state) => state.downcast::<CopilotState>().unwrap_or_default(),
        None => Box::default(),
    }
}

#[derive(Default)]
struct Skim {
    session_id: Option<String>,
    parent_session_id: Option<String>,
    cwd: Option<String>,
    agent_version: Option<String>,
    started_at: Option<i64>,
}

impl Skim {
    fn absorb(&mut self, record: &Value, may_date_session: bool) {
        match record["type"].as_str() {
            Some("session.start") => {
                fill(&mut self.session_id, record["data"]["sessionId"].as_str());
                fill(
                    &mut self.parent_session_id,
                    record["data"]["detachedFromSpawningParentSessionId"].as_str(),
                );
                fill(&mut self.cwd, record["data"]["context"]["cwd"].as_str());
                fill(
                    &mut self.agent_version,
                    record["data"]["copilotVersion"].as_str(),
                );
                if may_date_session && self.started_at.is_none() {
                    self.started_at = record["data"]["startTime"].as_str().and_then(rfc3339_ms);
                }
            }
            // A clipped head may hide the start record. Resume repeats the
            // current workspace but not the native session id or CLI version.
            Some("session.resume") => {
                fill(&mut self.cwd, record["data"]["context"]["cwd"].as_str());
            }
            _ => {}
        }
    }
}

fn fill(slot: &mut Option<String>, value: Option<&str>) {
    if slot.is_none() {
        *slot = value.filter(|text| !text.is_empty()).map(str::to_owned);
    }
}

fn records<'a>(lines: impl Iterator<Item = &'a [u8]>) -> impl Iterator<Item = Value> {
    lines.filter_map(|line| serde_json::from_slice(line).ok())
}

fn head_lines(head: &[u8]) -> impl Iterator<Item = &[u8]> {
    head.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
}

fn tail_lines(tail: &[u8], whole_file: bool) -> impl Iterator<Item = &[u8]> {
    tail.split(|byte| *byte == b'\n')
        .skip(usize::from(!whole_file))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
}

fn session_from_path(relative_path: &str) -> Option<&str> {
    let mut parts = relative_path.split('/');
    (parts.next()? == "session-state").then_some(())?;
    let session = parts.next()?;
    matches!(parts.next()?, "events.jsonl" | "workspace.yaml").then_some(())?;
    parts.next().is_none().then_some(())?;
    (!session.is_empty()).then_some(session)
}

#[cfg(test)]
mod tests {
    use super::CopilotAdapter;
    use crate::spec;
    use rosetta_adapter_support::adapter::{AgentAdapter, FileStat, StreamDriver};
    use rosetta_core::rows::SessionRole;

    const PATH: &str = "session-state/from-directory/events.jsonl";

    fn stat(path: &str, size: u64) -> FileStat {
        FileStat {
            relative_path: path.to_owned(),
            size,
            modified_ms: 0,
        }
    }

    fn start(session: &str) -> String {
        format!(
            r#"{{"id":"event-1","timestamp":"2026-08-25T05:27:58.278Z","parentId":null,"type":"session.start","data":{{"sessionId":"{session}","version":1,"producer":"copilot-agent","copilotVersion":"1.0.80","startTime":"2026-08-25T05:27:58.248Z","context":{{"cwd":"<PROJECT>"}}}}}}"#
        )
    }

    #[test]
    fn events_workspace_and_store_have_separate_drivers() {
        assert_eq!(
            CopilotAdapter.stream_driver(spec::EVENTS),
            Some(StreamDriver::JsonLines)
        );
        assert_eq!(
            CopilotAdapter.stream_driver(spec::SESSION_WORKSPACE),
            Some(StreamDriver::DocumentSnapshot)
        );
        assert_eq!(
            CopilotAdapter.stream_driver(spec::SESSION_STORE),
            Some(StreamDriver::SqliteSnapshot)
        );
        assert_eq!(
            CopilotAdapter.document_size_limit(spec::SESSION_WORKSPACE, usize::MAX),
            64 * 1024
        );
        for inventory in ["session-db", "session-plans", "session-checkpoints", "logs"] {
            assert_eq!(
                CopilotAdapter.stream_driver(inventory),
                None,
                "{inventory} must remain inventory"
            );
        }
    }

    #[test]
    fn store_plan_reads_only_the_usage_table() {
        let plan = CopilotAdapter
            .snapshot_plan(spec::SESSION_STORE)
            .expect("store plan");
        assert!(CopilotAdapter.snapshot_plan(spec::EVENTS).is_none());
        let sql = std::iter::once(plan.sessions_sql.as_str())
            .chain(plan.record_queries.iter().map(|query| query.sql.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        for table in [
            "sessions",
            "turns",
            "checkpoints",
            "session_files",
            "session_refs",
            "search_index",
            "dynamic_context_items",
            "forge_",
        ] {
            assert!(
                !sql.contains(&format!("FROM {table}")) && !sql.contains(&format!("JOIN {table}")),
                "{table} is transcript-derived and must never be queried"
            );
        }
        assert_eq!(plan.record_queries.len(), 1);
        assert_eq!(plan.record_queries[0].name, "assistant_usage_events");
        assert!(plan.record_queries[0].sql.contains("ORDER BY id"));
    }

    #[test]
    fn store_session_facts_come_from_the_usage_rows() {
        let row = serde_json::json!({
            "native_session_id": "from-store",
            "first_at": "2026-08-27T01:28:08.091Z",
            "last_at": "2026-08-27 03:05:22",
        });
        let result = CopilotAdapter.snapshot_session(spec::SESSION_STORE, &row);
        assert_eq!(result.session_id.as_deref(), Some("from-store"));
        assert_eq!(result.started_at, Some(1_787_794_088_091));
        assert_eq!(result.updated_at, Some(1_787_799_922_000));
        assert!(result.cwd.is_none());
        assert!(result.role.is_none());
        assert!(result.title.is_none());
        let other = CopilotAdapter.snapshot_session(spec::EVENTS, &row);
        assert!(other.session_id.is_none());
        let blank = CopilotAdapter.snapshot_session(
            spec::SESSION_STORE,
            &serde_json::json!({"native_session_id": ""}),
        );
        assert!(blank.session_id.is_none());
    }

    #[test]
    fn whole_file_skim_uses_native_start_facts() {
        let body = start("from-event");
        let result = CopilotAdapter.skim(
            spec::EVENTS,
            &stat(PATH, body.len() as u64),
            body.as_bytes(),
            body.as_bytes(),
        );
        assert_eq!(result.session_id.as_deref(), Some("from-event"));
        assert_eq!(result.cwd.as_deref(), Some("<PROJECT>"));
        assert_eq!(result.agent_version.as_deref(), Some("1.0.80"));
        assert_eq!(result.started_at, Some(1_787_635_678_248));
        assert_eq!(result.role, Some(SessionRole::Main));
        assert!(result.ops.is_empty());
    }

    #[test]
    fn cut_head_falls_back_to_the_session_directory() {
        let body = start("from-event");
        let result = CopilotAdapter.skim(
            spec::EVENTS,
            &stat(PATH, body.len() as u64),
            &body.as_bytes()[..24],
            b"clipped-tail",
        );
        assert_eq!(result.session_id.as_deref(), Some("from-directory"));
        assert!(result.cwd.is_none());
        assert!(result.agent_version.is_none());
        assert!(result.started_at.is_none());
    }

    #[test]
    fn minimal_empty_windows_still_preserve_path_identity() {
        let result = CopilotAdapter.skim(spec::EVENTS, &stat(PATH, 4096), b"", b"");
        assert_eq!(result.session_id.as_deref(), Some("from-directory"));
        assert_eq!(result.role, Some(SessionRole::Main));
        assert!(result.cwd.is_none());
    }

    #[test]
    fn non_driven_stream_has_no_skim_facts() {
        let body = start("not-a-session");
        let result = CopilotAdapter.skim(
            "session-db",
            &stat("session-state/not-a-session/session.db", body.len() as u64),
            body.as_bytes(),
            body.as_bytes(),
        );
        assert!(result.session_id.is_none());
        assert!(result.role.is_none());
        assert!(result.ops.is_empty());
    }

    #[test]
    fn detached_session_reports_native_parent_facts() {
        let body = start("child").replace(
            "\"startTime\"",
            "\"detachedFromSpawningParentSessionId\":\"parent\",\"startTime\"",
        );
        let result = CopilotAdapter.skim(
            spec::EVENTS,
            &stat(PATH, body.len() as u64),
            body.as_bytes(),
            b"",
        );
        assert_eq!(result.parent_session_id.as_deref(), Some("parent"));
        assert_eq!(result.root_session_id.as_deref(), Some("parent"));
        assert_eq!(result.role, Some(SessionRole::Subagent));
    }

    #[test]
    fn workspace_document_projects_title_and_native_times() {
        let body = br#"id: from-directory
cwd: /w/project
name: 'Codebase Overview: Session'
user_named: false
created_at: 2026-08-25T05:27:58.262Z
updated_at: 2026-08-25T05:27:58.417Z
"#;
        let result = CopilotAdapter.skim(
            spec::SESSION_WORKSPACE,
            &stat(
                "session-state/from-directory/workspace.yaml",
                body.len() as u64,
            ),
            body,
            b"",
        );
        assert_eq!(result.session_id.as_deref(), Some("from-directory"));
        assert_eq!(result.cwd.as_deref(), Some("/w/project"));
        assert_eq!(result.title.as_deref(), Some("Codebase Overview: Session"));
        assert_eq!(result.started_at, Some(1_787_635_678_262));
        assert_eq!(result.updated_at, Some(1_787_635_678_417));
    }

    #[test]
    fn workspace_identity_mismatch_is_not_attached() {
        let body = b"id: another-session\nname: Wrong title\n";
        let result = CopilotAdapter.skim(
            spec::SESSION_WORKSPACE,
            &stat(
                "session-state/from-directory/workspace.yaml",
                body.len() as u64,
            ),
            body,
            b"",
        );
        assert!(result.session_id.is_none());
        assert!(result.title.is_none());
    }
}
