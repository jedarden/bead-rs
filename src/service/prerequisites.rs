//! Active prerequisite path traversal (read-only).
//!
//! Answers "why is urgent work waiting": for every open P0 bead, walks the
//! *active* `blocks` edges toward its prerequisites and reports the full
//! bead-ID path of each unfinished blocking chain. A prerequisite is
//! unfinished when its `base_status` is not `closed`; an edge is active when
//! it is a `blocks` edge whose condition, if any, currently holds for the
//! blocker (evaluated with the same [`crate::service::conditions`]
//! expressions the readiness checks use). Closed prerequisites, inactive
//! conditional edges, and informational edges (`relates_to`, `verifies`) are
//! never traversed.
//!
//! The traversal is read-only: it issues queries only and appends no events,
//! mutates no rows, and publishes no checkpoint. `blocks` cycles are
//! rejected at insertion time, but a restored or imported store can still
//! carry one, so the walk never trusts the graph: a bead already on the
//! current path ends that branch. Every reported path therefore visits each
//! bead at most once, and the enumeration terminates on any graph shape.

use crate::error::Result;
use crate::service::conditions::ConditionExpr;
use crate::service::dependencies::is_conditional_dependency_active;
use crate::store::SqliteStore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// One unfinished blocking chain behind an open P0 bead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrerequisitePath {
    /// Bead IDs from the open P0 dependent (index 0) through each active
    /// unfinished prerequisite. The final entry is the frontier
    /// prerequisite: its own active prerequisites are all finished or
    /// absent, so it is the work whose completion would shorten the chain.
    pub ids: Vec<String>,
}

/// Walks every active `blocks` chain behind every open P0 bead.
///
/// Roots are the open P0 beads (`base_status = 'open'`, `priority = 0`) —
/// the work whose waiting most needs explaining. From each root the walk
/// follows only edges that are all of:
///
/// - `kind = 'blocks'` — informational and verification edges never gate
///   readiness, so they never explain a wait;
/// - conditionally unqualified or currently active — a conditional edge
///   whose [`ConditionExpr`] evaluates false for its blocker is skipped
///   using the existing condition evaluation;
/// - aimed at an existing, unfinished (`base_status != 'closed'`)
///   blocker — a finished prerequisite no longer blocks anything, and a
///   dangling edge names no bead that could.
///
/// Each maximal chain is reported as one [`PrerequisitePath`]. A root with
/// no active unfinished prerequisite reports no path at all: there is no
/// blocking chain behind it. Sibling branches through a diamond are
/// distinct paths and are each reported; output order is deterministic
/// (roots by ID, edges by blocker ID).
pub fn active_prerequisite_paths(store: &mut SqliteStore) -> Result<Vec<PrerequisitePath>> {
    // One status snapshot up front: every filter in the walk reads the same
    // view of the graph, and the per-edge existence/unfinished checks never
    // need their own query.
    let statuses = load_base_statuses(store)?;
    let dependents = open_p0_dependents(store)?;

    let mut paths = Vec::new();
    for dependent in dependents {
        let mut path = vec![dependent];
        let mut on_path: HashSet<String> = path.iter().cloned().collect();
        extend_with_active_paths(store, &statuses, &mut path, &mut on_path, &mut paths)?;
    }
    Ok(paths)
}

/// `id -> base_status` for every issue, read once so the walk's filters see
/// one consistent snapshot.
fn load_base_statuses(store: &mut SqliteStore) -> Result<HashMap<String, String>> {
    let mut statuses = HashMap::new();
    {
        let conn = store.conn();
        let mut stmt = conn.prepare("SELECT id, base_status FROM issues")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            statuses.insert(row.get::<_, String>(0)?, row.get::<_, String>(1)?);
        }
    }
    Ok(statuses)
}

/// The open P0 bead IDs, in deterministic ID order.
fn open_p0_dependents(store: &mut SqliteStore) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    {
        let conn = store.conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM issues
             WHERE priority = 0 AND base_status = 'open'
             ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            ids.push(row.get::<_, String>(0)?);
        }
    }
    Ok(ids)
}

/// The blockers `blocked` is waiting on through an active `blocks` edge,
/// in deterministic blocker-ID order.
///
/// An edge is skipped when its blocker is missing (a dangling edge names no
/// bead that could be unfinished), finished (`base_status = 'closed'`), or
/// reachable only through a conditional edge whose condition currently
/// evaluates false for the blocker.
fn active_unfinished_blockers(
    store: &mut SqliteStore,
    blocked: &str,
    statuses: &HashMap<String, String>,
) -> Result<Vec<String>> {
    let mut edges = Vec::new();
    {
        let conn = store.conn();
        let mut stmt = conn.prepare(
            "SELECT blocker_issue_id, condition FROM dependencies
             WHERE blocked_issue_id = ?1 AND kind = 'blocks'
             ORDER BY blocker_issue_id",
        )?;
        let mut rows = stmt.query([blocked])?;
        while let Some(row) = rows.next()? {
            edges.push((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?));
        }
    }

    let mut blockers = Vec::new();
    for (blocker, condition_json) in edges {
        let is_unfinished = statuses
            .get(&blocker)
            .is_some_and(|status| status != "closed");
        if !is_unfinished {
            continue;
        }
        if let Some(ref json) = condition_json {
            let condition = ConditionExpr::from_json(json)?;
            if !is_conditional_dependency_active(store, &blocker, &condition)? {
                continue;
            }
        }
        blockers.push(blocker);
    }
    Ok(blockers)
}

/// Depth-first enumeration of the active chains below `path`'s last bead.
///
/// `on_path` mirrors `path`'s membership and is the termination guarantee:
/// a blocker already on the current path ends that branch instead of
/// recursing, so the depth is bounded by the bead count and an unexpected
/// cycle in the store cannot loop the walk.
fn extend_with_active_paths(
    store: &mut SqliteStore,
    statuses: &HashMap<String, String>,
    path: &mut Vec<String>,
    on_path: &mut HashSet<String>,
    paths: &mut Vec<PrerequisitePath>,
) -> Result<()> {
    let current = path
        .last()
        .expect("a path always holds at least the dependent")
        .clone();
    let mut extended = false;
    for blocker in active_unfinished_blockers(store, &current, statuses)? {
        if on_path.contains(&blocker) {
            // Re-entering a bead already on this path could never reach a
            // new frontier; the branch stops here and the walk stays finite.
            continue;
        }
        path.push(blocker.clone());
        on_path.insert(blocker.clone());
        extend_with_active_paths(store, statuses, path, on_path, paths)?;
        on_path.remove(&blocker);
        path.pop();
        extended = true;
    }
    // A frontier is a chain that ends at an unfinished prerequisite. The
    // root itself with nothing active behind it is not a chain: no
    // prerequisite is waiting on anything, so there is no wait to explain.
    if !extended && path.len() >= 2 {
        paths.push(PrerequisitePath { ids: path.clone() });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::dependencies::add_dependency;
    use crate::store::SqliteStore;

    fn test_store() -> (SqliteStore, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().unwrap();
        let beads_path = temp_dir.path().join(".beads");
        std::fs::create_dir(&beads_path).unwrap();

        let db_path = beads_path.join("beads.db");
        let mut store = SqliteStore::with_path(&db_path).unwrap();
        store.apply_migrations().unwrap();

        (store, temp_dir)
    }

    /// Inserts an issue with the requested priority and status.
    fn issue(store: &mut SqliteStore, id: &str, priority: i64, base_status: &str) {
        let conn = store.conn();
        conn.execute(
            "INSERT INTO issues (id, title, priority, base_status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, '2026-12-02T00:00:00Z', '2026-12-02T00:00:00Z')",
            [
                id,
                &format!("Issue {id}"),
                &priority.to_string(),
                base_status,
            ],
        )
        .unwrap();
    }

    fn blocks(store: &mut SqliteStore, blocked: &str, blocker: &str) {
        add_dependency(store, blocked, blocker, "blocks", None).unwrap();
    }

    /// Inserts an edge directly, for graph shapes `add_dependency` refuses
    /// (cycles) or kinds the traversal must ignore on its own.
    fn raw_edge(store: &mut SqliteStore, blocked: &str, blocker: &str, kind: &str) {
        let conn = store.conn();
        conn.execute(
            "INSERT INTO dependencies (blocked_issue_id, blocker_issue_id, kind)
             VALUES (?1, ?2, ?3)",
            [blocked, blocker, kind],
        )
        .unwrap();
    }

    fn path(ids: &[&str]) -> PrerequisitePath {
        PrerequisitePath {
            ids: ids.iter().map(|id| id.to_string()).collect(),
        }
    }

    #[test]
    fn multi_hop_active_chain_is_reported_in_full() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "mid", 2, "open");
        issue(&mut store, "leaf", 3, "open");
        blocks(&mut store, "p0", "mid");
        blocks(&mut store, "mid", "leaf");

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert_eq!(paths, vec![path(&["p0", "mid", "leaf"])]);
    }

    #[test]
    fn closed_prerequisite_is_omitted_and_ends_the_chain() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "working", 2, "in_progress");
        issue(&mut store, "done-a", 1, "closed");
        issue(&mut store, "done-b", 1, "closed");
        // The live chain: p0 -> working -> done-a. `working` is in progress
        // and therefore unfinished; `done-a` is closed and must be omitted,
        // ending the chain at `working`.
        blocks(&mut store, "p0", "working");
        blocks(&mut store, "working", "done-a");
        // A second root blocked only by a finished bead has no chain.
        issue(&mut store, "p0-done-only", 0, "open");
        blocks(&mut store, "p0-done-only", "done-b");

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert_eq!(paths, vec![path(&["p0", "working"])]);
    }

    #[test]
    fn inactive_conditional_edge_is_omitted_until_condition_holds() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "cmid", 2, "open");
        issue(&mut store, "leaf", 3, "open");
        issue(&mut store, "other", 1, "open");
        blocks(&mut store, "p0", "other");
        blocks(&mut store, "cmid", "leaf");
        // The conditional edge: p0 waits on `cmid` only while `cmid` is P1.
        // At its default P2 the condition is false, so the edge is inactive
        // and the multi-hop chain behind `cmid` must not surface.
        let condition = ConditionExpr::Equals {
            field: "priority".to_string(),
            value: serde_json::json!(1),
        };
        add_dependency(&mut store, "p0", "cmid", "blocks", Some(&condition)).unwrap();

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert_eq!(paths, vec![path(&["p0", "other"])]);

        // Flip the blocker to P1: the same edge becomes active and the full
        // chain through it is reported alongside the always-active edge.
        store
            .conn()
            .execute("UPDATE issues SET priority = 1 WHERE id = 'cmid'", [])
            .unwrap();
        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert_eq!(
            paths,
            vec![path(&["p0", "cmid", "leaf"]), path(&["p0", "other"])]
        );
    }

    #[test]
    fn informational_and_verify_edges_are_never_traversed() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "rel", 2, "open");
        issue(&mut store, "ver", 2, "open");
        raw_edge(&mut store, "p0", "rel", "relates_to");
        raw_edge(&mut store, "p0", "ver", "verifies");

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert!(paths.is_empty(), "informational edges explain no wait");
    }

    #[test]
    fn unexpected_cycle_terminates_safely() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "b", 1, "open");
        issue(&mut store, "c", 2, "open");
        blocks(&mut store, "p0", "b");
        blocks(&mut store, "b", "c");
        // Close the ring directly: insertion-time cycle detection would
        // refuse this edge, which is exactly why the walk must survive one.
        raw_edge(&mut store, "c", "p0", "blocks");

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert_eq!(paths, vec![path(&["p0", "b", "c"])]);
    }

    #[test]
    fn cycle_off_the_root_path_terminates_safely() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "b", 1, "open");
        issue(&mut store, "c", 2, "open");
        blocks(&mut store, "p0", "b");
        blocks(&mut store, "b", "c");
        // A ring between the mid beads, not through the root: c blocks b
        // and b blocks c. The walk reports the chain down to the first
        // revisit and does not loop.
        raw_edge(&mut store, "c", "b", "blocks");

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert_eq!(paths, vec![path(&["p0", "b", "c"])]);
    }

    #[test]
    fn diamond_emits_each_distinct_path_in_deterministic_order() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "b1", 1, "open");
        issue(&mut store, "b2", 2, "open");
        issue(&mut store, "leaf", 3, "open");
        issue(&mut store, "p0-second", 0, "open");
        blocks(&mut store, "p0", "b1");
        blocks(&mut store, "p0", "b2");
        blocks(&mut store, "b1", "leaf");
        blocks(&mut store, "b2", "leaf");
        blocks(&mut store, "p0-second", "b2");

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert_eq!(
            paths,
            vec![
                path(&["p0", "b1", "leaf"]),
                path(&["p0", "b2", "leaf"]),
                // `b2` is unfinished with its own active prerequisite, so
                // the second root's chain extends to the same frontier.
                path(&["p0-second", "b2", "leaf"]),
            ]
        );
    }

    #[test]
    fn only_open_p0_beads_root_the_traversal() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p1", 1, "open");
        issue(&mut store, "prog", 0, "in_progress");
        issue(&mut store, "shut", 0, "closed");
        issue(&mut store, "blocker", 2, "open");
        blocks(&mut store, "p1", "blocker");
        blocks(&mut store, "prog", "blocker");
        blocks(&mut store, "shut", "blocker");

        let paths = active_prerequisite_paths(&mut store).unwrap();
        assert!(
            paths.is_empty(),
            "an open P1, an in-progress P0, and a closed bead root nothing"
        );
    }
}
