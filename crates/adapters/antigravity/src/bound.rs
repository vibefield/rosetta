//! What a pass that opens only chosen conversations reads, and how.
//!
//! Antigravity keeps a conversation in three places: its folder
//! (`brain/<id>/…`), a database of its own (`conversations/<id>.db`), and one
//! row of the shared summary index (`conversation_summaries.db`), which alone
//! holds its working folder and its parent.
//!
//! - The summary index is read by statements bound to the chosen ids, on the
//!   database in place (see `BoundPlan`'s SQL contract): the whole plan's
//!   session statement with its lineage seeded from the chosen ids and its
//!   rows filtered to them, the direct children by the parent column, and
//!   every conversation's id and folder. No index serves the parent column,
//!   so the children statement reads each row's id and parent, nothing more.
//! - A conversation's own database is named by its id, so its path says
//!   whose it is ([`conversation_db_owner`]); it is read whole, in place.
//! - A file of a conversation's folder is named by the id too
//!   ([`brain_owner`]), but its transcript never repeats the id, and the name
//!   alone says nothing of the conversation's root. So it is kept only once a
//!   database has confirmed that conversation.

use rosetta_adapter_support::BoundPlan;

use crate::adapter::{SUMMARY_CWD, summaries_sql};

/// The chosen ids, as a set a statement tests membership in.
const CHOSEN: &str = "(SELECT value FROM json_each(?1))";

/// The bound plan of the shared summary index.
pub fn summaries_bound_plan() -> BoundPlan {
    BoundPlan {
        sessions_sql: summaries_sql(
            &format!("\n    WHERE conversation_id IN {CHOSEN}"),
            &format!("\nWHERE summary.conversation_id IN {CHOSEN}"),
        ),
        children_sql: Some(format!(
            "SELECT conversation_id AS native_session_id
FROM conversation_summaries
WHERE NULLIF(parent_conversation_id, '') IN {CHOSEN}"
        )),
        folders_sql: Some(format!(
            "SELECT
    summary.conversation_id AS native_session_id,
    {SUMMARY_CWD} AS cwd
FROM conversation_summaries AS summary
ORDER BY native_session_id"
        )),
    }
}

/// `conversations/<id>.db`: the store of conversation `<id>` alone. Its
/// sidecars (`-wal`, `-shm`) are not databases and name no owner.
pub fn conversation_db_owner(relative_path: &str) -> Option<&str> {
    let id = relative_path
        .strip_prefix("conversations/")?
        .strip_suffix(".db")?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

/// `brain/<id>/…`: a file of conversation `<id>`'s own folder.
pub fn brain_owner(relative_path: &str) -> Option<&str> {
    let mut parts = relative_path.splitn(3, '/');
    (parts.next()? == "brain").then_some(())?;
    let id = parts.next()?;
    let rest = parts.next()?;
    (!id.is_empty() && !rest.is_empty()).then_some(id)
}
