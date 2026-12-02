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
//! On top of those paths, [`low_priority_ready_blockers`] surfaces the
//! tension between the ready frontier's priority ordering and urgent work:
//! a frontier prerequisite that is claimable *right now* but whose declared
//! priority is numerically higher (worse) than the open P0 bead waiting on
//! it. Reporting is read-only too, and reprioritization stays with the
//! operator — nothing here rewrites a priority.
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
use crate::service::manifest::ready_frontier_ids;
use crate::store::SqliteStore;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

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

/// One ready prerequisite whose declared priority is numerically higher
/// (worse) than the urgent open P0 bead waiting on it.
///
/// The finding is the tension, not a proposed change: the ready frontier
/// orders this prerequisite behind any equal-or-better-priority work, so
/// the urgent dependent waits even though the prerequisite is claimable
/// right now. Raising the prerequisite's priority is the operator's
/// decision and is never performed here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LowPriorityBlockerFinding {
    /// The frontier prerequisite: ready per the native ready-frontier
    /// rules, with a declared priority numerically higher (worse) than
    /// every affected dependent's.
    pub prerequisite_id: String,
    /// The prerequisite's declared priority as stored.
    pub prerequisite_priority: i64,
    /// Every affected open P0 dependent, each with the full active path it
    /// waits through to this prerequisite. Sorted by dependent ID, then by
    /// path, so equal scenarios always report identically.
    pub affected: Vec<UrgentDependentPath>,
}

/// One affected urgent dependent and the active path it waits through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UrgentDependentPath {
    /// The open P0 bead this path starts from.
    pub dependent_id: String,
    /// Full bead-ID path from the dependent (index 0) through every active
    /// unfinished prerequisite to this finding's prerequisite, exactly as
    /// [`active_prerequisite_paths`] enumerates it. A dependent reachable
    /// through two distinct branches contributes one entry per path.
    pub path: Vec<String>,
}

/// Finds ready prerequisites whose declared priority is numerically higher
/// (worse) than the open P0 beads they actively block.
///
/// The analysis composes the two existing views rather than re-deriving
/// either:
///
/// - [`active_prerequisite_paths`] supplies the active chains — only
///   `blocks` edges that are unqualified or currently active, through
///   unfinished prerequisites, rooted at open P0 beads;
/// - the native ready-frontier rules supply readiness, evaluated with the
///   same [`ready_frontier_ids`] snapshot the manifest preview uses (itself
///   the exact `list --ready` predicate): open, unassigned, not manually
///   blocked, no unfinished `blocks` blockers, and no conflicting foreign
///   resource lock.
///
/// Each path's frontier prerequisite — its final entry, the work whose
/// completion would shorten the chain — is the only candidate: every bead
/// above it on the path is itself blocked through an active edge and can
/// therefore never sit on the ready frontier. A ready candidate whose
/// declared priority is numerically higher than the dependent's becomes a
/// finding, grouped one per prerequisite with every affected dependent and
/// its path retained. A closed prerequisite is never traversed, a
/// non-ready prerequisite fails the frontier rules, and an inactive path
/// never reaches the candidate — each yields no finding. Output order is
/// deterministic: findings by prerequisite ID, affected entries by
/// dependent ID then path.
pub fn low_priority_ready_blockers(
    store: &mut SqliteStore,
) -> Result<Vec<LowPriorityBlockerFinding>> {
    let paths = active_prerequisite_paths(store)?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    let priorities = load_priorities(store)?;
    let now = crate::service::resource_locks::now_string();
    let ready = {
        let conn = store.conn();
        ready_frontier_ids(conn, &now)?
    };

    // One finding per prerequisite; every affected dependent is retained
    // under it, so a prerequisite delaying several urgent beads is one
    // report with one affected entry per dependent and path.
    let mut grouped: BTreeMap<String, Vec<UrgentDependentPath>> = BTreeMap::new();
    for PrerequisitePath { ids: path } in paths {
        let dependent = path[0].clone();
        let prerequisite = path[path.len() - 1].clone();
        if !ready.contains(&prerequisite) {
            continue;
        }
        let (Some(&dependent_priority), Some(&prerequisite_priority)) =
            (priorities.get(&dependent), priorities.get(&prerequisite))
        else {
            continue;
        };
        if prerequisite_priority <= dependent_priority {
            continue;
        }
        grouped
            .entry(prerequisite.clone())
            .or_default()
            .push(UrgentDependentPath {
                dependent_id: dependent,
                path,
            });
    }

    Ok(grouped
        .into_iter()
        .map(|(prerequisite_id, mut affected)| {
            affected.sort_by(|a, b| {
                a.dependent_id
                    .cmp(&b.dependent_id)
                    .then_with(|| a.path.cmp(&b.path))
            });
            let prerequisite_priority = priorities[&prerequisite_id];
            LowPriorityBlockerFinding {
                prerequisite_id,
                prerequisite_priority,
                affected,
            }
        })
        .collect())
}

/// `id -> priority` for every issue, read once so the comparison and the
/// finding's reported priority see one consistent snapshot.
fn load_priorities(store: &mut SqliteStore) -> Result<HashMap<String, i64>> {
    let mut priorities = HashMap::new();
    {
        let conn = store.conn();
        let mut stmt = conn.prepare("SELECT id, priority FROM issues")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            priorities.insert(row.get::<_, String>(0)?, row.get::<_, i64>(1)?);
        }
    }
    Ok(priorities)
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

    // --- ready lower-priority blocker detection ---------------------------

    /// Builds the expected finding for a prerequisite with the given
    /// priority and `(dependent, path)` pairs.
    fn finding(
        prerequisite: &str,
        priority: i64,
        affected: &[(&str, &[&str])],
    ) -> LowPriorityBlockerFinding {
        LowPriorityBlockerFinding {
            prerequisite_id: prerequisite.to_string(),
            prerequisite_priority: priority,
            affected: affected
                .iter()
                .map(|(dependent, ids)| UrgentDependentPath {
                    dependent_id: (*dependent).to_string(),
                    path: ids.iter().map(|id| id.to_string()).collect(),
                })
                .collect(),
        }
    }

    fn set_assignee(store: &mut SqliteStore, id: &str, assignee: &str) {
        store
            .conn()
            .execute(
                "UPDATE issues SET assignee = ?1 WHERE id = ?2",
                [assignee, id],
            )
            .unwrap();
    }

    fn set_manual_blocked(store: &mut SqliteStore, id: &str) {
        store
            .conn()
            .execute("UPDATE issues SET manual_blocked = 1 WHERE id = ?1", [id])
            .unwrap();
    }

    /// Gives `claimer` the `resource_key` and makes `holder` hold a lock on
    /// it under an ordinary non-leased claim (NULL fencing token), the
    /// shape that conflicts with any other bead claiming the same key.
    fn lock_resource(store: &mut SqliteStore, resource_key: &str, claimer: &str, holder: &str) {
        let conn = store.conn();
        conn.execute(
            "INSERT INTO issue_resource_keys (issue_id, resource_key) VALUES (?1, ?2)",
            [claimer, resource_key],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issue_resource_keys (issue_id, resource_key) VALUES (?1, ?2)",
            [holder, resource_key],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO resource_locks (resource_key, issue_id, lease_fencing_token, acquired_at)
             VALUES (?1, ?2, NULL, '2026-12-02T00:00:00Z')",
            [resource_key, holder],
        )
        .unwrap();
    }

    #[test]
    fn ready_p3_blocking_two_p0s_is_one_finding_with_both_paths() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0-a", 0, "open");
        issue(&mut store, "p0-b", 0, "open");
        issue(&mut store, "leaf", 3, "open");
        blocks(&mut store, "p0-a", "leaf");
        blocks(&mut store, "p0-b", "leaf");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert_eq!(
            findings,
            vec![finding(
                "leaf",
                3,
                &[("p0-a", &["p0-a", "leaf"]), ("p0-b", &["p0-b", "leaf"])],
            )],
            "one finding per prerequisite, both urgent dependents retained"
        );
    }

    #[test]
    fn multi_hop_path_reports_the_full_route() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "mid", 1, "open");
        issue(&mut store, "leaf", 3, "open");
        blocks(&mut store, "p0", "mid");
        blocks(&mut store, "mid", "leaf");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert_eq!(
            findings,
            vec![finding("leaf", 3, &[("p0", &["p0", "mid", "leaf"])])],
            "the frontier of the chain is the candidate, with the whole route retained"
        );
    }

    #[test]
    fn one_finding_groups_every_branch_reaching_the_same_prerequisite() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "b1", 1, "open");
        issue(&mut store, "b2", 2, "open");
        issue(&mut store, "leaf", 3, "open");
        blocks(&mut store, "p0", "b1");
        blocks(&mut store, "p0", "b2");
        blocks(&mut store, "b1", "leaf");
        blocks(&mut store, "b2", "leaf");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert_eq!(
            findings,
            vec![finding(
                "leaf",
                3,
                &[("p0", &["p0", "b1", "leaf"]), ("p0", &["p0", "b2", "leaf"])],
            )],
            "a dependent reachable through two branches contributes one entry per path, \
             sorted by path"
        );
    }

    #[test]
    fn closed_prerequisite_produces_no_finding() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "done", 3, "closed");
        blocks(&mut store, "p0", "done");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(
            findings.is_empty(),
            "a finished prerequisite never blocks or reports anything"
        );
    }

    #[test]
    fn equal_priority_prerequisite_produces_no_finding() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "peer", 0, "open");
        blocks(&mut store, "p0", "peer");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(
            findings.is_empty(),
            "an equal declared priority is not numerically higher"
        );
    }

    #[test]
    fn assigned_prerequisite_produces_no_finding() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "claimed", 3, "open");
        blocks(&mut store, "p0", "claimed");
        set_assignee(&mut store, "claimed", "worker-1");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(
            findings.is_empty(),
            "an assigned prerequisite is off the ready frontier"
        );
    }

    #[test]
    fn in_progress_prerequisite_produces_no_finding() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "working", 3, "in_progress");
        blocks(&mut store, "p0", "working");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(
            findings.is_empty(),
            "only an open prerequisite is claimable right now"
        );
    }

    #[test]
    fn manually_blocked_prerequisite_produces_no_finding() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "held", 3, "open");
        blocks(&mut store, "p0", "held");
        set_manual_blocked(&mut store, "held");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(
            findings.is_empty(),
            "a manually blocked prerequisite is deliberately off the frontier"
        );
    }

    #[test]
    fn prerequisite_with_its_own_unclosed_blocker_is_not_ready() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "hidden", 2, "open");
        issue(&mut store, "leaf", 3, "open");
        // An inactive conditional edge: the traversal correctly fronts
        // `leaf` (the path to `hidden` is not active), but the native
        // ready-frontier rules count any unclosed `blocks` blocker without
        // evaluating conditions, so `leaf` is not claimable and must not
        // be reported. The native rule wins.
        let condition = ConditionExpr::Equals {
            field: "priority".to_string(),
            value: serde_json::json!(99),
        };
        blocks(&mut store, "p0", "leaf");
        add_dependency(&mut store, "leaf", "hidden", "blocks", Some(&condition)).unwrap();

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(
            findings.is_empty(),
            "a prerequisite with an unclosed blocker is not on the ready frontier"
        );
    }

    #[test]
    fn resource_conflict_prerequisite_produces_no_finding() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "leaf", 3, "open");
        issue(&mut store, "holder", 2, "in_progress");
        blocks(&mut store, "p0", "leaf");
        lock_resource(&mut store, "res:one", "leaf", "holder");

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(
            findings.is_empty(),
            "a prerequisite whose resource key another bead holds cannot be claimed"
        );
    }

    #[test]
    fn inactive_path_produces_no_finding_until_the_condition_holds() {
        let (mut store, _temp) = test_store();
        issue(&mut store, "p0", 0, "open");
        issue(&mut store, "leaf", 3, "open");
        // Active only while `leaf` is P1; at P3 the edge is inactive and
        // nothing can be reported.
        let condition = ConditionExpr::Equals {
            field: "priority".to_string(),
            value: serde_json::json!(1),
        };
        add_dependency(&mut store, "p0", "leaf", "blocks", Some(&condition)).unwrap();

        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert!(findings.is_empty(), "an inactive path reaches no candidate");

        // Positive control: flipping `leaf` to P1 activates the same edge,
        // and the finding appears with the updated priority.
        store
            .conn()
            .execute("UPDATE issues SET priority = 1 WHERE id = 'leaf'", [])
            .unwrap();
        let findings = low_priority_ready_blockers(&mut store).unwrap();
        assert_eq!(
            findings,
            vec![finding("leaf", 1, &[("p0", &["p0", "leaf"])])],
        );
    }
}
