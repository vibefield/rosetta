//! Bounded pages from the merged mirror. A WebSocket snapshot still takes
//! the whole mirror through [`Hub::sessions`].

use std::cmp::Ordering;

use rosetta_core::rows::SessionRow;

use super::Hub;

impl Hub {
    /// The most recent matching sessions and whether any were left out.
    pub(crate) fn recent_sessions(
        &self,
        limit: usize,
        matches: impl Fn(&SessionRow) -> bool,
    ) -> (Vec<SessionRow>, bool) {
        self.select_sessions(limit, |_, row| matches(row), SessionRow::compare_recent)
    }

    /// Top-level sessions owned by this store in id order, strictly after
    /// the cursor, and whether another page follows. Like [`Hub::owned_count`],
    /// the daemon's inventory counts sessions that name themselves as root.
    pub fn owned_sessions_after(
        &self,
        name: &str,
        after: Option<&str>,
        limit: usize,
    ) -> (Vec<SessionRow>, bool) {
        self.store_session_page(name, after, limit, |row| row.id == row.root_session_id)
    }

    /// The static reader identifies roots by parent absence. Check ownership
    /// and row together under the same lock for either inventory.
    pub(crate) fn store_session_page(
        &self,
        name: &str,
        after: Option<&str>,
        limit: usize,
        root: impl Fn(&SessionRow) -> bool,
    ) -> (Vec<SessionRow>, bool) {
        self.select_sessions(
            limit,
            |owner, row| owner == name && root(row) && after.is_none_or(|id| row.id.as_str() > id),
            |left, right| left.id.cmp(&right.id),
        )
    }

    /// Keep at most two pages of references, partitioning back to the best
    /// page whenever the buffer fills. Each partition costs linear time in
    /// the number of new candidates. Both orders break ties by unique id.
    fn select_sessions(
        &self,
        limit: usize,
        matches: impl Fn(&str, &SessionRow) -> bool,
        compare: impl Fn(&SessionRow, &SessionRow) -> Ordering,
    ) -> (Vec<SessionRow>, bool) {
        let (mut rows, more) = {
            let state = self.state.lock().expect("hub state poisoned");
            let mut best = Vec::new();
            let batch = limit.saturating_mul(2);
            let mut more = false;
            for (owner, row) in state.merged.sessions_with_owners() {
                if !matches(owner, row) {
                    continue;
                }
                best.push(row);
                if best.len() >= batch {
                    more = true;
                    best.select_nth_unstable_by(limit, |a, b| compare(a, b));
                    best.truncate(limit);
                }
            }
            if best.len() > limit {
                more = true;
                best.select_nth_unstable_by(limit, |a, b| compare(a, b));
                best.truncate(limit);
            }
            (best.into_iter().cloned().collect::<Vec<_>>(), more)
        };
        rows.sort_unstable_by(compare);
        (rows, more)
    }
}
