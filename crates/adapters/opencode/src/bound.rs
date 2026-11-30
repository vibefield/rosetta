//! Statements over an OpenCode database that read only the sessions a pass
//! chose, on the database in place (see `BoundPlan`'s SQL contract), in each
//! of the three shapes [`plan::plan_for_tables`] reads: the 1.x tables alone,
//! the 2.x tables alone (a renamed lineage), and the 2.x tables beside the
//! 1.x tables they were upgraded from.
//!
//! `?1` binds a JSON array of native session ids. The session statement is
//! the whole plan's, with its lineage seeded from the chosen ids alone and its
//! rows filtered to them, so each chosen session's row, root included, is the
//! whole read's. In the upgraded shape a session is read from `session_v2`
//! once imported and from `session` until then, exactly as the whole plan
//! reads it; its children and folders are found the same way. A 2.x fork
//! names its source in `fork_session_id`, never in `parent_id`: it stays a
//! sibling, never a child.

use std::collections::BTreeSet;

use rosetta_adapter_support::BoundPlan;

use crate::plan::{self, NOT_IMPORTED, Shape};
use crate::spec;

/// The chosen ids, as a set a statement tests membership in.
const CHOSEN: &str = "(SELECT value FROM json_each(?1))";

/// The bound plan for a database whose table names are `tables`: the shape
/// [`plan::plan_for_tables`] picks for the same tables.
pub fn bound_plan_for_tables(stream_id: &str, tables: &BTreeSet<String>) -> Option<BoundPlan> {
    if stream_id != spec::DATABASE {
        return None;
    }
    Some(match plan::shape(tables) {
        Shape::V1 => one_store("session"),
        Shape::V2 => one_store("session_v2"),
        Shape::Mixed => mixed(),
    })
}

fn one_store(table: &str) -> BoundPlan {
    BoundPlan {
        sessions_sql: format!(
            "WITH RECURSIVE {}\n{}\nORDER BY native_session_id",
            plan::lineage_cte("lineage", table, &seed()),
            plan::sessions_select(table, "lineage", &chosen_rows("")),
        ),
        children_sql: Some(children(table, "")),
        folders_sql: Some(format!(
            "{}\nORDER BY native_session_id",
            folders(table, "")
        )),
    }
}

fn mixed() -> BoundPlan {
    let not_imported = format!("\n  AND {NOT_IMPORTED}");
    BoundPlan {
        sessions_sql: format!(
            "WITH RECURSIVE {},\n{}\n{}\nUNION ALL\n{}\nORDER BY native_session_id",
            plan::lineage_cte("lineage_v2", "session_v2", &seed()),
            plan::lineage_cte("lineage_v1", "session", &seed()),
            plan::sessions_select("session_v2", "lineage_v2", &chosen_rows("")),
            plan::sessions_select("session", "lineage_v1", &chosen_rows(&not_imported)),
        ),
        children_sql: Some(format!(
            "{}\nUNION ALL\n{}",
            children("session_v2", ""),
            children("session", &not_imported)
        )),
        folders_sql: Some(format!(
            "{}\nUNION ALL\n{}\nORDER BY native_session_id",
            folders("session_v2", ""),
            folders("session", &format!("\nWHERE {NOT_IMPORTED}"))
        )),
    }
}

/// A lineage starts at the chosen sessions alone.
fn seed() -> String {
    format!("\n    WHERE id IN {CHOSEN}")
}

/// The chosen sessions' rows, and `also` beside the choice.
fn chosen_rows(also: &str) -> String {
    format!("\nWHERE session.id IN {CHOSEN}{also}")
}

/// The direct children of the chosen ids: one column. Each table is named
/// as itself, never as `session`: a query plan names a table by its alias,
/// and `session` is also the 1.x table's name ([`NOT_IMPORTED`] reads the 1.x
/// row as `session`, which is its own name).
fn children(table: &str, also: &str) -> String {
    format!(
        "SELECT {table}.id AS native_session_id
FROM {table}
WHERE {table}.parent_id IN {CHOSEN}{also}"
    )
}

/// Every session's id and working folder, and nothing else of it.
fn folders(table: &str, filter: &str) -> String {
    format!(
        "SELECT {table}.id AS native_session_id, {table}.directory AS cwd
FROM {table}{filter}"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::bound_plan_for_tables;
    use crate::{plan, spec};

    /// Every set of the tables a plan is chosen by: the bound statements
    /// read the store tables the whole plan's session statement reads.
    #[test]
    fn the_bound_shape_follows_the_whole_plan_for_every_table_set() {
        const NAMES: [&str; 6] = [
            "session",
            "message",
            "part",
            "session_v2",
            "session_message",
            "event",
        ];
        // The session statements alias each table `session`; the folder
        // statements name each table as itself.
        let reads = |sql: &str| {
            (
                sql.contains("FROM session AS session"),
                sql.contains("FROM session_v2 AS session"),
            )
        };
        let folders_read = |sql: &str| {
            (
                sql.contains("FROM session\n"),
                sql.contains("FROM session_v2\n"),
            )
        };
        for mask in 0..(1_u32 << NAMES.len()) {
            let tables: BTreeSet<String> = NAMES
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, name)| (*name).to_owned())
                .collect();
            let whole = plan::plan_for_tables(spec::DATABASE, &tables).unwrap();
            let bound = bound_plan_for_tables(spec::DATABASE, &tables).unwrap();
            assert_eq!(
                reads(&bound.sessions_sql),
                reads(&whole.sessions_sql),
                "{tables:?}"
            );
            assert_eq!(
                folders_read(bound.folders_sql.as_deref().unwrap()),
                reads(&whole.sessions_sql),
                "{tables:?}"
            );
            assert!(bound_plan_for_tables("log", &tables).is_none());
        }
    }
}
