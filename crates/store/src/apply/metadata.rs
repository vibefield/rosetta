//! Order-independent upserts for bounded runtime, project, and session facts,
//! and the judgement of which of them would change nothing
//! ([`retain_changing_metadata`]), kept beside the SQL it must agree with.

use std::collections::{HashMap, HashSet};

use rosetta_core::IngestOp;
use rosetta_core::rows::{
    Ms, ProjectRow, RuntimeRow, SessionDelegation, SessionRow, SessionTitleRow, TitleKind,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;

pub(super) fn apply_runtime(tx: &Transaction, row: &RuntimeRow) -> Result<(), StoreError> {
    tx.prepare_cached(
        "INSERT INTO agent_runtime
           (id, kind, data_root, enabled, account, config, skills, versions_seen, discovered_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
           kind = excluded.kind,
           data_root = excluded.data_root,
           -- enabled is the user's consent flag: re-discovery never resets it
           account = COALESCE(excluded.account, agent_runtime.account),
           config = COALESCE(excluded.config, agent_runtime.config),
           skills = COALESCE(excluded.skills, agent_runtime.skills),
           versions_seen = COALESCE(excluded.versions_seen, agent_runtime.versions_seen)",
    )?
    .execute(params![
        row.id,
        row.kind,
        row.data_root,
        row.enabled,
        row.account.as_ref().map(|v| v.to_string()),
        row.config.as_ref().map(|v| v.to_string()),
        row.skills.as_ref().map(|v| v.to_string()),
        row.versions_seen.as_ref().map(|v| v.to_string()),
        row.discovered_at,
    ])?;
    Ok(())
}

pub(super) fn apply_project(tx: &Transaction, row: &ProjectRow) -> Result<(), StoreError> {
    let mut roots = row.root_paths.clone();
    if let Some(existing) = tx
        .prepare_cached("SELECT root_paths FROM project WHERE id = ?1")?
        .query_row(params![row.id], |record| record.get::<_, String>(0))
        .optional()?
    {
        roots.extend(serde_json::from_str::<Vec<String>>(&existing)?);
    }
    roots.sort();
    roots.dedup();
    tx.prepare_cached(
        "INSERT INTO project (id, name, root_paths, git_repo) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
           -- Several worktree roots can name one repository. Their basenames
           -- are equally strong, so use a stable tie instead of arrival order.
           name = MIN(project.name, excluded.name),
           root_paths = excluded.root_paths,
           git_repo = CASE
             WHEN project.git_repo IS NULL THEN excluded.git_repo
             WHEN excluded.git_repo IS NULL THEN project.git_repo
             ELSE MIN(project.git_repo, excluded.git_repo) END",
    )?
    .execute(params![
        row.id,
        row.name,
        serde_json::to_string(&roots)?,
        row.git_repo,
    ])?;
    Ok(())
}

/// Upsert a session. Returns the root it stood under when this moves it.
pub(super) fn apply_session(
    tx: &Transaction,
    row: &SessionRow,
) -> Result<Option<String>, StoreError> {
    let root: Option<String> = tx
        .prepare_cached("SELECT root_session_id FROM session WHERE id = ?1")?
        .query_row(params![row.id], |standing| standing.get(0))
        .optional()?;
    tx.prepare_cached(
        "INSERT INTO session
           (id, native_session_id, runtime_id, project_id, cwd, parent_session_id, delegation,
            root_session_id, role, title, title_rank, title_at, title_src_cursor,
            summary, started_at, updated_at, stream_state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, 0, NULL, NULL, ?10, ?11,
                 ?12, ?13)
         ON CONFLICT(id) DO UPDATE SET
           -- Metadata may fill a previously unknown assignment, but a later
           -- stream/re-skim can never move an already-set session.
           project_id = COALESCE(session.project_id, excluded.project_id),
           cwd = COALESCE(session.cwd, excluded.cwd),
           parent_session_id = CASE
             WHEN excluded.delegation IS NOT NULL
                  AND excluded.parent_session_id IS NOT NULL
               THEN excluded.parent_session_id
             WHEN session.delegation IS NOT NULL THEN session.parent_session_id
             WHEN session.parent_session_id IS NULL THEN excluded.parent_session_id
             WHEN excluded.parent_session_id IS NULL THEN session.parent_session_id
             ELSE MIN(session.parent_session_id, excluded.parent_session_id) END,
           delegation = CASE
             WHEN session.delegation IS NULL THEN excluded.delegation
             WHEN excluded.delegation IS NULL THEN session.delegation
             ELSE json_patch(session.delegation, excluded.delegation) END,
           -- A main/self row is the placeholder used before stronger native
           -- topology arrives; it must never erase a subagent relationship.
           -- Between two others the later pass over the files is right.
           root_session_id = CASE
             WHEN excluded.root_session_id = excluded.id THEN session.root_session_id
             ELSE excluded.root_session_id END,
           role = CASE
             WHEN (CASE session.role
                     WHEN 'team' THEN 2 WHEN 'subagent' THEN 1 ELSE 0 END)
                  >=
                  (CASE excluded.role
                     WHEN 'team' THEN 2 WHEN 'subagent' THEN 1 ELSE 0 END)
               THEN session.role ELSE excluded.role END,
           summary = COALESCE(excluded.summary, session.summary),
           started_at = MIN(session.started_at, excluded.started_at),
           updated_at = MAX(session.updated_at, excluded.updated_at),
           stream_state = excluded.stream_state",
    )?
    .execute(params![
        row.id,
        row.native_session_id,
        row.runtime_id,
        row.project_id,
        row.cwd,
        row.parent_session_id,
        row.delegation
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?,
        row.root_session_id,
        row.role.as_str(),
        row.summary,
        row.started_at,
        row.updated_at,
        row.stream_state.as_str(),
    ])?;
    if let Some(title) = &row.title {
        select_session_title(
            tx,
            &SessionTitleRow {
                session_id: row.id.clone(),
                title: title.clone(),
                kind: TitleKind::Explicit,
                at: row.updated_at,
            },
            None,
        )?;
    }
    Ok(root.filter(|root| row.root_session_id != row.id && row.root_session_id != *root))
}

pub(super) fn apply_session_title(
    tx: &Transaction,
    row: &SessionTitleRow,
    src_cursor: Option<i64>,
) -> Result<(), StoreError> {
    select_session_title(tx, row, src_cursor)
}

/// Compare one bounded title candidate with the selected public title and
/// retain only the winner. SQLite never becomes a durable candidate journal;
/// the raw ledger and same-session replay recover a prior losing candidate
/// after source replacement.
fn select_session_title(
    tx: &Transaction,
    row: &SessionTitleRow,
    src_cursor: Option<i64>,
) -> Result<(), StoreError> {
    tx.prepare_cached(
        "UPDATE session
         SET title = ?2, title_rank = ?3, title_at = ?4, title_src_cursor = ?5
         WHERE id = ?1 AND (
           title IS NULL OR
           ?3 > title_rank OR
           (?3 = title_rank AND (
             title_at IS NULL OR
             ?4 > title_at OR
             (?4 = title_at AND ?2 < title) OR
             (?4 = title_at AND ?2 = title
                AND title_src_cursor IS NOT NULL AND ?5 IS NULL)
           ))
         )",
    )?
    .execute(params![
        row.session_id,
        row.title,
        row.kind.rank(),
        row.at,
        src_cursor,
    ])?;
    Ok(())
}

/// The selected title as [`select_session_title`] meets it.
struct StandingTitle {
    title: Option<String>,
    rank: i64,
    at: Option<Ms>,
    src_cursor: Option<i64>,
}

impl StandingTitle {
    /// Whether [`select_session_title`] would replace this title with the
    /// candidate: its UPDATE's condition, clause for clause. SQLite compares
    /// the two texts bytewise (the column's BINARY collation), as `str` does.
    fn yields_to(&self, title: &str, rank: i64, at: Ms, src_cursor: Option<i64>) -> bool {
        let Some(current) = self.title.as_deref() else {
            return true;
        };
        if rank != self.rank {
            return rank > self.rank;
        }
        let Some(current_at) = self.at else {
            return true;
        };
        at > current_at
            || (at == current_at && title < current)
            || (at == current_at
                && title == current
                && self.src_cursor.is_some()
                && src_cursor.is_none())
    }
}

/// One session row as [`apply_session`] meets it.
struct StandingSession {
    project_id: Option<String>,
    cwd: Option<String>,
    parent_session_id: Option<String>,
    delegation: Option<String>,
    root_session_id: String,
    role: String,
    summary: Option<String>,
    started_at: Ms,
    updated_at: Ms,
    stream_state: String,
    title: StandingTitle,
}

impl StandingSession {
    /// Whether [`apply_session`] would leave this row exactly as it stands.
    /// Each column its upsert sets is merged from the standing value and the
    /// new one, and every merge gives the standing value back when the two are
    /// equal; the new row's own title is a candidate for
    /// [`select_session_title`]. Equality is asked of every column, so a row
    /// that would also merge to nothing with some unequal value is still
    /// applied: that costs a write, never a fact. The delegation is compared
    /// as the value readers parse, which its `json_patch` merge preserves.
    fn unchanged_by(&self, row: &SessionRow) -> bool {
        let delegation = match (&self.delegation, &row.delegation) {
            (None, None) => true,
            (Some(standing), Some(new)) => serde_json::from_str::<SessionDelegation>(standing)
                .is_ok_and(|standing| &standing == new),
            _ => false,
        };
        delegation
            && self.project_id == row.project_id
            && self.cwd == row.cwd
            && self.parent_session_id == row.parent_session_id
            && self.root_session_id == row.root_session_id
            && self.role == row.role.as_str()
            && self.summary == row.summary
            && self.started_at == row.started_at
            && self.updated_at == row.updated_at
            && self.stream_state == row.stream_state.as_str()
            && row.title.as_deref().is_none_or(|title| {
                !self
                    .title
                    .yields_to(title, TitleKind::Explicit.rank(), row.updated_at, None)
            })
    }
}

/// Every session row of one runtime, in one statement.
fn standing_sessions(
    conn: &Connection,
    runtime_id: &str,
) -> Result<HashMap<String, StandingSession>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, project_id, cwd, parent_session_id, delegation, root_session_id, role,
                summary, started_at, updated_at, stream_state,
                title, title_rank, title_at, title_src_cursor
         FROM session WHERE runtime_id = ?1",
    )?;
    let rows = statement.query_map([runtime_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            StandingSession {
                project_id: row.get(1)?,
                cwd: row.get(2)?,
                parent_session_id: row.get(3)?,
                delegation: row.get(4)?,
                root_session_id: row.get(5)?,
                role: row.get(6)?,
                summary: row.get(7)?,
                started_at: row.get(8)?,
                updated_at: row.get(9)?,
                stream_state: row.get(10)?,
                title: StandingTitle {
                    title: row.get(11)?,
                    rank: row.get(12)?,
                    at: row.get(13)?,
                    src_cursor: row.get(14)?,
                },
            },
        ))
    })?;
    let mut standing = HashMap::new();
    for row in rows {
        let (id, session) = row?;
        standing.insert(id, session);
    }
    Ok(standing)
}

/// Whether [`apply_project`] would leave the standing row exactly as it
/// stands: its own merge, worked on the row it would read.
fn project_unchanged(conn: &Connection, row: &ProjectRow) -> Result<bool, StoreError> {
    let Some((name, root_paths, git_repo)) = conn
        .prepare_cached("SELECT name, root_paths, git_repo FROM project WHERE id = ?1")?
        .query_row(params![row.id], |record| {
            Ok((
                record.get::<_, String>(0)?,
                record.get::<_, String>(1)?,
                record.get::<_, Option<String>>(2)?,
            ))
        })
        .optional()?
    else {
        return Ok(false);
    };
    let mut roots = row.root_paths.clone();
    roots.extend(serde_json::from_str::<Vec<String>>(&root_paths)?);
    roots.sort();
    roots.dedup();
    // `name = MIN(project.name, excluded.name)`, and the `git_repo` CASE.
    let git_repo_stands = match (&git_repo, &row.git_repo) {
        (None, new) => new.is_none(),
        (Some(_), None) => true,
        (Some(standing), Some(new)) => standing <= new,
    };
    Ok(serde_json::to_string(&roots)? == root_paths && name <= row.name && git_repo_stands)
}

/// Leave out of a metadata batch the upserts that would leave their rows
/// exactly as they stand, and return how many it left out: the sessions of
/// `runtime_id` with their title candidates, and the projects. The runtime's
/// own row and every other op stay.
///
/// A re-skim plans every session of its runtime again. Over a projection that
/// already holds them nearly every upsert changes nothing, yet each one
/// rewrites its row and indexes and is noted for the mirror, which then
/// re-reads every session. The ops are judged against this connection's rows,
/// so only a batch applied to this same projection, next, may be trimmed.
///
/// A session keeps all its ops once any one of them is kept, and a project
/// named twice keeps both: each op left out is then judged against the very
/// row it would have met.
pub(crate) fn retain_changing_metadata(
    conn: &Connection,
    runtime_id: &str,
    ops: &mut Vec<IngestOp>,
) -> Result<usize, StoreError> {
    let standing = standing_sessions(conn, runtime_id)?;
    let mut projects_named: HashMap<&str, usize> = HashMap::new();
    let mut moving: HashSet<String> = HashSet::new();
    for op in ops.iter() {
        match op {
            IngestOp::Project(row) => *projects_named.entry(&row.id).or_default() += 1,
            IngestOp::SessionMeta(row)
                if !standing
                    .get(&row.id)
                    .is_some_and(|session| session.unchanged_by(row)) =>
            {
                moving.insert(row.id.clone());
            }
            _ => {}
        }
    }
    for op in ops.iter() {
        if let IngestOp::SessionTitle(row) = op
            && !moving.contains(&row.session_id)
            && standing.get(&row.session_id).is_none_or(|session| {
                session
                    .title
                    .yields_to(&row.title, row.kind.rank(), row.at, None)
            })
        {
            moving.insert(row.session_id.clone());
        }
    }
    let mut standing_projects = HashSet::new();
    for op in ops.iter() {
        if let IngestOp::Project(row) = op
            && projects_named.get(row.id.as_str()) == Some(&1)
            && project_unchanged(conn, row)?
        {
            standing_projects.insert(row.id.clone());
        }
    }
    let before = ops.len();
    ops.retain(|op| match op {
        IngestOp::Project(row) => !standing_projects.contains(&row.id),
        IngestOp::SessionMeta(row) => moving.contains(&row.id),
        IngestOp::SessionTitle(row) => moving.contains(&row.session_id),
        _ => true,
    });
    Ok(before - ops.len())
}
