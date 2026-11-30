//! Statements over a Hermes session store that read only the sessions a pass
//! chose, on the database in place (see `BoundPlan`'s SQL contract).
//!
//! `?1` binds a JSON array of native session ids. The session rows are the
//! whole plan's rows for those ids: the same aliases, the same values, the
//! same order. The whole plan finds each session's root by walking DOWN from
//! every session without a parent; a bound read cannot, since that walk
//! reads every session. It walks UP from each chosen session instead, reading
//! only an ancestor's id and parent, and the root is the ancestor that has no
//! parent: itself for a root, the top of the chain for a child, and none for
//! an orphan or a cycle, as the whole walk gives. The walk takes each
//! (session, ancestor) once, so a cycle ends without a depth bound.
//!
//! `CROSS JOIN` keeps the chosen ids on the outside of every join: each
//! session row is then found by its primary key, never by reading the table.

use rosetta_adapter_support::BoundPlan;

/// The bound plan of both Hermes session stores (the default and a named
/// profile's): one schema, one writer.
pub fn bound_plan() -> BoundPlan {
    BoundPlan {
        sessions_sql: SESSIONS_SQL.to_owned(),
        children_sql: Some(CHILDREN_SQL.to_owned()),
        folders_sql: Some(FOLDERS_SQL.to_owned()),
    }
}

const SESSIONS_SQL: &str = r#"
WITH RECURSIVE
    picked(id) AS (SELECT DISTINCT value FROM json_each(?1)),
    up(session_id, ancestor_id, parent_id) AS (
        SELECT chosen.id, chosen.id, chosen.parent_session_id
        FROM picked
        CROSS JOIN sessions AS chosen ON chosen.id = picked.id
        UNION
        SELECT up.session_id, ancestor.id, ancestor.parent_session_id
        FROM up
        CROSS JOIN sessions AS ancestor ON ancestor.id = up.parent_id
    )
SELECT
    sessions.id AS native_session_id,
    sessions.title AS title,
    sessions.cwd AS cwd,
    CAST(sessions.started_at * 1000 AS INTEGER) AS started_at,
    CAST(MAX(
        sessions.started_at,
        COALESCE(sessions.last_activity_at, sessions.started_at),
        COALESCE(sessions.ended_at, sessions.started_at)
    ) * 1000 AS INTEGER) AS updated_at,
    sessions.parent_session_id AS parent_native_session_id,
    (SELECT up.ancestor_id
     FROM up
     WHERE up.session_id = sessions.id AND up.parent_id IS NULL) AS root_native_session_id,
    CASE
        WHEN sessions.parent_session_id IS NULL THEN 'main'
        ELSE 'subagent'
    END AS role
FROM picked
CROSS JOIN sessions ON sessions.id = picked.id
ORDER BY sessions.started_at, sessions.id
"#;

/// The direct children of the chosen ids, through `idx_sessions_parent`.
const CHILDREN_SQL: &str = r#"
SELECT id AS native_session_id
FROM sessions
WHERE parent_session_id IN (SELECT value FROM json_each(?1))
"#;

/// Every session's id and working folder, and nothing else of it. `cwd` may
/// be empty: such a session is under no folder.
const FOLDERS_SQL: &str = r#"
SELECT id AS native_session_id, cwd
FROM sessions
ORDER BY native_session_id
"#;
