//! The state database read for chosen threads alone: statements bound to
//! their ids, run on the database in place (`AgentAdapter::bound_plan`).
//! Pure descriptions only: the reader is capture's.
//!
//! A thread's row is the row the whole plan reads for it, so the session it
//! gives and the rollout it selects do not change. A thread's children are
//! found by the spawn edges Codex records, where that table is there, and by
//! the parent a subagent's `source` names, which no index serves: that half
//! reads every thread's id and source, nothing more of it. The folders
//! statement reads every thread's id and working folder, nothing more.

use std::collections::BTreeSet;

use rosetta_adapter_support::BoundPlan;

/// Every thread's row.
const THREADS: &str = "threads";

/// Which thread spawned which, in the releases that record it.
const SPAWN_EDGES: &str = "thread_spawn_edges";

/// The rows of the threads in `?1`, in the whole plan's order.
const SESSIONS_SQL: &str = "SELECT * FROM threads WHERE id IN (SELECT value FROM json_each(?1)) \
     ORDER BY created_at, id";

/// The direct children of the threads in `?1` that Codex recorded a spawn
/// edge for.
const CHILDREN_BY_EDGE: &str = "SELECT child_thread_id AS native_session_id \
     FROM thread_spawn_edges WHERE parent_thread_id IN (SELECT value FROM json_each(?1))";

/// The direct children of the threads in `?1` by the parent their `source`
/// names, read as the session's own row reads it. A `source` that is no JSON
/// names no parent.
const CHILDREN_BY_SOURCE: &str = "SELECT id AS native_session_id FROM threads \
     WHERE CASE WHEN json_valid(source) \
     THEN json_extract(source, '$.subagent.thread_spawn.parent_thread_id') END \
     IN (SELECT value FROM json_each(?1))";

/// Every thread's id and working folder.
const FOLDERS_SQL: &str = "SELECT id AS native_session_id, cwd FROM threads";

/// The bound statements for a state database whose tables are `tables`. An
/// empty set is asked before any database is opened, and answers the plan of
/// a database without spawn edges. `None` for a database that holds no
/// threads.
pub(crate) fn bound_plan(tables: &BTreeSet<String>) -> Option<BoundPlan> {
    if !tables.is_empty() && !tables.contains(THREADS) {
        return None;
    }
    let children_sql = if tables.contains(SPAWN_EDGES) {
        format!("{CHILDREN_BY_EDGE} UNION {CHILDREN_BY_SOURCE}")
    } else {
        CHILDREN_BY_SOURCE.to_owned()
    };
    Some(BoundPlan {
        sessions_sql: SESSIONS_SQL.to_owned(),
        children_sql: Some(children_sql),
        folders_sql: Some(FOLDERS_SQL.to_owned()),
    })
}
