//! A test aid: what one statement would read from a database, found before
//! it runs.
//!
//! Behind the `statement-audit` feature. An adapter's test hands a declared
//! statement to [`audit_statement`] and checks two things: that its plan
//! reads no table of the database from end to end, and which columns it
//! reads. The audit opens its own read-only connection (never created, never
//! a URI) and prepares the statement; it never runs it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OpenFlags, Row};

use super::BUSY_TIMEOUT;
use crate::CaptureError;

/// What one statement reads, from its plan and its prepare.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementAudit {
    /// The database's own tables (no `sqlite_*` table, no virtual table) the
    /// plan reads from one end: a `SCAN` row of `EXPLAIN QUERY PLAN`, and,
    /// since that row names an aliased table by its alias, every loop of the
    /// statement's program that moves a cursor on the table or one of its
    /// indexes to its first or last row. That also catches a pass that builds
    /// an automatic index or a Bloom filter over the whole table, and errs
    /// toward reporting: a range open at one end, or a min or max read
    /// through an index, starts at an end too.
    pub scanned: BTreeSet<String>,
    /// Every (table, column) pair SQLite's authorizer was asked to let the
    /// statement read while it was prepared. A table read for no column at
    /// all (`count(*)`) appears with an empty column name, as SQLite says it.
    pub read_columns: BTreeSet<(String, String)>,
}

/// Audit one statement against the database at `db`, without running it.
pub fn audit_statement(db: &Path, sql: &str) -> Result<StatementAudit, CaptureError> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| failed(&format!("opening {} for an audit", db.display()), error))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|error| failed("configuring an audit", error))?;
    // Reading the schema first also loads it, so the authorizer below hears
    // the statement alone.
    let pages = root_pages(&conn)?;
    let read_columns = authorized_reads(&conn, sql)?;
    let mut scanned = plan_scans(&conn, sql, &pages)?;
    scanned.extend(program_scans(&conn, sql, &pages)?);
    Ok(StatementAudit {
        scanned,
        read_columns,
    })
}

/// Every ordinary table of the database and each of its indexes, by root
/// page, to the table's name. Virtual tables have no root page.
fn root_pages(conn: &Connection) -> Result<BTreeMap<i64, String>, CaptureError> {
    let mut stmt = conn
        .prepare(
            "SELECT rootpage, tbl_name FROM sqlite_master
             WHERE type IN ('table', 'index') AND rootpage > 0
               AND tbl_name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
        )
        .map_err(|error| failed("reading the schema", error))?;
    stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })
    .and_then(|pages| pages.collect::<Result<BTreeMap<_, _>, _>>())
    .map_err(|error| failed("reading the schema", error))
}

fn authorized_reads(
    conn: &Connection,
    sql: &str,
) -> Result<BTreeSet<(String, String)>, CaptureError> {
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let sink = Arc::clone(&seen);
    conn.authorizer(Some(move |context: AuthContext<'_>| {
        if let AuthAction::Read {
            table_name,
            column_name,
        } = context.action
        {
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert((table_name.to_string(), column_name.to_string()));
        }
        Authorization::Allow
    }));
    let prepared = conn.prepare(sql).map(drop);
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    prepared.map_err(|error| failed("preparing the audited statement", error))?;
    let reads = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    Ok(reads)
}

/// The tables `EXPLAIN QUERY PLAN` names in a `SCAN` row. A row names a
/// table by its alias when it has one; those are found by `program_scans`.
fn plan_scans(
    conn: &Connection,
    sql: &str,
    pages: &BTreeMap<i64, String>,
) -> Result<BTreeSet<String>, CaptureError> {
    let tables: BTreeSet<&str> = pages.values().map(String::as_str).collect();
    let details = explained(
        conn,
        &format!("EXPLAIN QUERY PLAN {sql}"),
        "planning the audited statement",
        |row| row.get::<_, String>("detail"),
    )?;
    let mut scanned = BTreeSet::new();
    for detail in &details {
        let Some(rest) = detail.strip_prefix("SCAN ") else {
            continue;
        };
        if let Some(table) = tables
            .iter()
            .find(|table| rest == **table || rest.starts_with(&format!("{table} ")))
        {
            scanned.insert((*table).to_string());
        }
    }
    Ok(scanned)
}

/// The tables whose cursor (on the table, or on one of its indexes) the
/// statement's program moves to the first or last row: `Rewind` or `Last` on
/// a cursor `OpenRead` (or `ReopenIdx`) opened on a root page of the main
/// database.
fn program_scans(
    conn: &Connection,
    sql: &str,
    pages: &BTreeMap<i64, String>,
) -> Result<BTreeSet<String>, CaptureError> {
    /// `OPFLAG_P2ISREG`: P2 names a register, not a root page.
    const P2_IS_REGISTER: i64 = 0x02;
    let program = explained(
        conn,
        &format!("EXPLAIN {sql}"),
        "compiling the audited statement",
        |row| {
            Ok((
                row.get::<_, String>("opcode")?,
                row.get::<_, i64>("p1")?,
                row.get::<_, i64>("p2")?,
                row.get::<_, i64>("p3")?,
                row.get::<_, i64>("p5")?,
            ))
        },
    )?;
    let mut cursors = BTreeMap::new();
    let mut from_an_end = BTreeSet::new();
    for (opcode, p1, p2, p3, p5) in &program {
        match opcode.as_str() {
            "OpenRead" | "ReopenIdx" if *p3 == 0 && (p5 & P2_IS_REGISTER) == 0 => {
                if let Some(table) = pages.get(p2) {
                    cursors.insert(*p1, table.clone());
                }
            }
            "Rewind" | "Last" => {
                from_an_end.insert(*p1);
            }
            _ => {}
        }
    }
    Ok(from_an_end
        .iter()
        .filter_map(|cursor| cursors.get(cursor).cloned())
        .collect())
}

/// The rows of an `EXPLAIN` of the audited statement, read with every
/// parameter left unbound: neither the plan nor the program waits on a
/// value, and the statement itself is never run.
fn explained<T>(
    conn: &Connection,
    sql: &str,
    what: &str,
    mut read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, CaptureError> {
    let mut stmt = conn.prepare(sql).map_err(|error| failed(what, error))?;
    let mut rows = stmt.raw_query();
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|error| failed(what, error))? {
        out.push(read(row).map_err(|error| failed(what, error))?);
    }
    Ok(out)
}

fn failed(what: &str, error: rusqlite::Error) -> CaptureError {
    CaptureError::InvalidConfig(format!("{what}: {error}"))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn tables<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
        names.into_iter().map(str::to_string).collect()
    }

    fn columns<const N: usize>(pairs: [(&str, &str); N]) -> BTreeSet<(String, String)> {
        pairs
            .into_iter()
            .map(|(table, column)| (table.to_string(), column.to_string()))
            .collect()
    }

    fn seed(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE msg (id INTEGER PRIMARY KEY, session TEXT NOT NULL, body TEXT,
                               data BLOB);
             CREATE INDEX msg_session ON msg (session);
             INSERT INTO msg VALUES (1, 's-a', 'one', NULL), (2, 's-b', 'two', NULL);",
        )
        .unwrap();
    }

    #[test]
    fn reports_a_scan_and_the_columns_read() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        seed(&db);

        // An unindexed filter reads the table from end to end.
        let audit = audit_statement(&db, "SELECT id, body FROM msg WHERE body = ?1").unwrap();
        assert_eq!(audit.scanned, tables(["msg"]));
        assert_eq!(
            audit.read_columns,
            columns([("msg", "body"), ("msg", "id")])
        );

        // The plan names an aliased table by its alias; the program does not.
        let aliased = audit_statement(&db, "SELECT m.id FROM msg AS m WHERE m.body = ?1").unwrap();
        assert_eq!(aliased.scanned, tables(["msg"]));
        assert_eq!(
            aliased.read_columns,
            columns([("msg", "body"), ("msg", "id")])
        );

        // A walk of a whole index is a scan of its table.
        let by_index =
            audit_statement(&db, "SELECT m.session FROM msg AS m ORDER BY m.session").unwrap();
        assert_eq!(by_index.scanned, tables(["msg"]));
        assert_eq!(by_index.read_columns, columns([("msg", "session")]));
    }

    #[test]
    fn a_statement_bound_to_its_ids_scans_nothing() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        seed(&db);

        let indexed = audit_statement(&db, "SELECT id FROM msg WHERE session = ?1").unwrap();
        assert_eq!(indexed.scanned, BTreeSet::new(), "{indexed:?}");
        assert_eq!(
            indexed.read_columns,
            columns([("msg", "id"), ("msg", "session")])
        );

        // Aliased `t`, not `m`: rosettad's source scan (`streamed_walk`) reads
        // `ORDER BY m.id` as an order over the store's message rowids.
        let bound = audit_statement(
            &db,
            "WITH picked(id) AS (SELECT DISTINCT value FROM json_each(?1))
             SELECT t.id, t.body FROM msg AS t JOIN picked ON t.id = picked.id ORDER BY t.id",
        )
        .unwrap();
        assert_eq!(bound.scanned, BTreeSet::new(), "{bound:?}");
        assert!(
            bound
                .read_columns
                .is_superset(&columns([("msg", "body"), ("msg", "id")])),
            "{bound:?}"
        );
    }

    #[test]
    fn the_audit_runs_nothing_and_creates_nothing() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.db");
        assert!(audit_statement(&missing, "SELECT 1").is_err());
        assert!(!missing.exists());

        let db = dir.path().join("agent.db");
        seed(&db);
        // A write is planned and its columns heard, never run.
        audit_statement(&db, "DELETE FROM msg WHERE body = 'one'").unwrap();
        let left: i64 = Connection::open(&db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM msg", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 2);
    }
}
