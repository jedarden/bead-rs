//! Targeted claim conformance at the service and separate-process CLI boundaries.

use bead_rs::service::claim::claim_targeted_issue;
use bead_rs::service::scheduling::SchedulingPolicy;
use bead_rs::store::open_configured_connection;
use bead_rs::Error;
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(workspace: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bead"))
        .current_dir(workspace)
        .arg("--skip-foreign-workspace")
        .args(args)
        .output()
        .unwrap()
}

fn setup() -> tempfile::TempDir {
    let workspace = tempfile::tempdir().unwrap();
    let output = run(workspace.path(), &["init", "--prefix", "targeted"]);
    assert!(output.status.success(), "init: {output:?}");
    workspace
}

fn create(workspace: &Path, title: &str) -> String {
    let output = run(workspace, &["create", "--title", title]);
    assert!(output.status.success(), "create: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn db(workspace: &Path) -> Connection {
    open_configured_connection(&workspace.join(".beads/beads.db")).unwrap()
}

fn copy_dir(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn immediate(conn: &Connection) -> Transaction<'_> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate).unwrap()
}

fn target(
    tx: &Transaction,
    id: &str,
    assignee: &str,
) -> Result<bead_rs::service::claim::EnhancedClaimResult, Error> {
    claim_targeted_issue(tx, id, assignee, None, false, &SchedulingPolicy::FifoV1)
}

fn event_count(conn: &Connection, id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM events WHERE issue_id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

fn assert_refusal(workspace: &Path, id: &str, code: &str, message: &str) {
    let conn = db(workspace);
    let before = event_count(&conn, id);
    let tx = immediate(&conn);
    let error = target(&tx, id, "worker").unwrap_err();
    match error {
        Error::ClaimRefused {
            code: actual_code,
            message: actual_message,
        } => {
            assert_eq!(actual_code, code);
            assert_eq!(actual_message, message);
        }
        other => panic!("unexpected refusal: {other:?}"),
    }
    drop(tx);
    assert_eq!(event_count(&conn, id), before);
    let output = run(workspace, &["claim", id, "--assignee", "worker", "--json"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("bead: {code}: {message}\n")
    );
    assert_eq!(event_count(&conn, id), before);
    let text = run(workspace, &["claim", id, "--assignee", "worker"]);
    assert_eq!(text.status.code(), Some(4), "{text:?}");
    assert!(text.stdout.is_empty());
    assert_eq!(
        String::from_utf8(text.stderr).unwrap(),
        format!("bead: {code}: {message}\n")
    );
    assert_eq!(event_count(&conn, id), before);
}

#[test]
fn targeted_success_mints_epoch_lease_and_one_audit_event() {
    let workspace = setup();
    let id = create(workspace.path(), "targeted success");
    let conn = db(workspace.path());
    let before = event_count(&conn, &id);
    let tx = immediate(&conn);
    let result = claim_targeted_issue(
        &tx,
        &id,
        "worker",
        Some(300),
        true,
        &SchedulingPolicy::FifoV1,
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(result.bead_id.as_deref(), Some(id.as_str()));
    assert_eq!(result.claim_epoch, Some(1));
    assert_eq!(result.lease.unwrap().fencing_token, 1);
    assert_eq!(event_count(&conn, &id), before + 1);
    let detail: String = conn
        .query_row(
            "SELECT detail FROM events WHERE issue_id = ?1 AND kind = 'claimed' ORDER BY sequence DESC LIMIT 1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["targeted"], true);
    assert_eq!(detail["with_lease"], true);
    let held: (String, String, i64) = conn
        .query_row(
            "SELECT base_status, assignee, claim_epoch FROM issues WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(held, ("in_progress".into(), "worker".into(), 1));
}

#[test]
fn targeted_stdout_matches_frontier_for_same_issue_and_claimant() {
    let frontier_workspace = setup();
    let id = create(frontier_workspace.path(), "equivalent claim");
    let targeted_workspace = tempfile::tempdir().unwrap();
    copy_dir(
        &frontier_workspace.path().join(".beads"),
        &targeted_workspace.path().join(".beads"),
    );
    let frontier = run(
        frontier_workspace.path(),
        &["claim", "--assignee", "worker", "--json"],
    );
    let targeted = run(
        targeted_workspace.path(),
        &["claim", &id, "--assignee", "worker", "--json"],
    );
    assert!(frontier.status.success(), "frontier: {frontier:?}");
    assert!(targeted.status.success(), "targeted: {targeted:?}");
    assert_eq!(targeted.stdout, frontier.stdout);
}

#[test]
fn targeted_claim_rejects_renewal_options_before_workspace_access() {
    let workspace = tempfile::tempdir().unwrap();
    for option in [["--renew-lease", ""], ["--fencing-token", "1"]] {
        let mut args = vec![
            "claim",
            "target-a1b2c3d4",
            "--assignee",
            "worker",
            option[0],
        ];
        if !option[1].is_empty() {
            args.push(option[1]);
        }
        let output = run(workspace.path(), &args);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "bead: claim ID claims new work and cannot be combined with --renew-lease or --fencing-token\n"
        );
        assert!(!workspace.path().join(".beads").exists());
    }
}

#[test]
fn targeted_refusals_are_ordered_exact_and_atomic() {
    let workspace = setup();
    let id = create(workspace.path(), "refusals");
    let blocker_b = create(workspace.path(), "blocker b");
    let blocker_a = create(workspace.path(), "blocker a");
    let holder = create(workspace.path(), "holder");
    let conn = db(workspace.path());

    conn.execute(
        "UPDATE issues SET base_status = 'deferred' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    assert_refusal(
        workspace.path(),
        &id,
        "not_open",
        &format!("issue '{id}' is not open (status: deferred)"),
    );

    conn.execute(
        "UPDATE issues SET base_status = 'open', assignee = 'other' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    assert_refusal(
        workspace.path(),
        &id,
        "assigned",
        &format!("issue '{id}' is assigned to 'other'"),
    );

    conn.execute(
        "UPDATE issues SET assignee = NULL, manual_blocked = 1 WHERE id = ?1",
        [&id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO dependencies (blocked_issue_id, blocker_issue_id, kind) VALUES (?1, ?2, 'blocks')",
        params![id, blocker_b],
    ).unwrap();
    conn.execute(
        "INSERT INTO dependencies (blocked_issue_id, blocker_issue_id, kind) VALUES (?1, ?2, 'blocks')",
        params![id, blocker_a],
    ).unwrap();
    let mut blockers = [blocker_a, blocker_b];
    blockers.sort();
    assert_refusal(
        workspace.path(),
        &id,
        "blocked",
        &format!(
            "issue '{id}' is blocked by: manual block, {}, {}",
            blockers[0], blockers[1]
        ),
    );

    conn.execute("UPDATE issues SET manual_blocked = 0 WHERE id = ?1", [&id])
        .unwrap();
    conn.execute(
        "DELETE FROM dependencies WHERE blocked_issue_id = ?1",
        [&id],
    )
    .unwrap();
    for key in ["z:key", "a:key"] {
        conn.execute(
            "INSERT INTO issue_resource_keys (issue_id, resource_key) VALUES (?1, ?2)",
            params![id, key],
        )
        .unwrap();
        conn.execute("INSERT INTO resource_locks (resource_key, issue_id, acquired_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')", params![key, holder]).unwrap();
    }
    conn.execute(
        "UPDATE issues SET base_status = 'in_progress', assignee = 'holder-worker' WHERE id = ?1",
        [&holder],
    )
    .unwrap();
    assert_refusal(workspace.path(), &id, "excluded", &format!("issue '{id}' is excluded from the ready frontier by resource lock 'a:key' held by '{holder}'"));

    let tx = immediate(&conn);
    let error = target(&tx, "unknown-id", "worker").unwrap_err();
    assert!(matches!(error, Error::TargetIssueNotFound { id } if id == "unknown-id"));
    drop(tx);
    let missing = run(
        workspace.path(),
        &["claim", "unknown-id", "--assignee", "worker", "--json"],
    );
    assert_eq!(missing.status.code(), Some(3), "{missing:?}");
    assert!(missing.stdout.is_empty());
    assert_eq!(
        String::from_utf8(missing.stderr).unwrap(),
        "bead: Issue unknown-id not found\n"
    );
}

#[test]
fn single_claim_guard_precedes_target_eligibility_and_policy_does_not_rank_target() {
    let workspace = setup();
    let held = create(workspace.path(), "held");
    let target_id = create(workspace.path(), "target");
    let conn = db(workspace.path());
    conn.execute(
        "UPDATE issues SET base_status = 'in_progress', assignee = 'worker' WHERE id = ?1",
        [&held],
    )
    .unwrap();
    conn.execute(
        "UPDATE issues SET manual_blocked = 1 WHERE id = ?1",
        [&target_id],
    )
    .unwrap();
    let tx = immediate(&conn);
    assert!(matches!(
        claim_targeted_issue(
            &tx,
            "missing-a1b2c3d4",
            "worker",
            None,
            true,
            &SchedulingPolicy::FifoV1,
        ),
        Err(Error::TargetIssueNotFound { .. })
    ));
    drop(tx);
    let tx = immediate(&conn);
    let error = claim_targeted_issue(
        &tx,
        &target_id,
        "worker",
        None,
        true,
        &SchedulingPolicy::FifoV1,
    )
    .unwrap_err();
    assert!(
        matches!(error, Error::ClaimRefused { code, .. } if code == "assignee_has_active_claim")
    );
    drop(tx);
    conn.execute(
        "UPDATE issues SET manual_blocked = 0 WHERE id = ?1",
        [&target_id],
    )
    .unwrap();
    let tx = immediate(&conn);
    let policy = SchedulingPolicy::from_string("balanced-v1").unwrap();
    let result = claim_targeted_issue(&tx, &target_id, "other", None, false, &policy).unwrap();
    assert_eq!(result.bead_id.as_deref(), Some(target_id.as_str()));
    tx.commit().unwrap();
}

#[test]
fn separate_process_targeted_claims_have_one_winner() {
    let workspace = setup();
    let id = create(workspace.path(), "race target");
    let a = Command::new(env!("CARGO_BIN_EXE_bead"))
        .current_dir(workspace.path())
        .args([
            "--skip-foreign-workspace",
            "claim",
            &id,
            "--assignee",
            "a",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let b = Command::new(env!("CARGO_BIN_EXE_bead"))
        .current_dir(workspace.path())
        .args([
            "--skip-foreign-workspace",
            "claim",
            &id,
            "--assignee",
            "b",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let outputs = [a.wait_with_output().unwrap(), b.wait_with_output().unwrap()];
    assert_eq!(
        outputs
            .iter()
            .filter(|output| output.status.success())
            .count(),
        1,
        "{outputs:?}"
    );
    assert!(
        outputs.iter().any(|output| output.status.code() == Some(4)),
        "{outputs:?}"
    );
    let conn = db(workspace.path());
    let claims: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE issue_id = ?1 AND kind = 'claimed'",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(claims, 1);
}

#[test]
fn separate_process_targeted_and_frontier_never_both_claim_target() {
    let workspace = setup();
    let id = create(workspace.path(), "race frontier");
    let target = Command::new(env!("CARGO_BIN_EXE_bead"))
        .current_dir(workspace.path())
        .args([
            "--skip-foreign-workspace",
            "claim",
            &id,
            "--assignee",
            "target",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let frontier = Command::new(env!("CARGO_BIN_EXE_bead"))
        .current_dir(workspace.path())
        .args([
            "--skip-foreign-workspace",
            "claim",
            "--assignee",
            "frontier",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let outputs = [
        target.wait_with_output().unwrap(),
        frontier.wait_with_output().unwrap(),
    ];
    let successful_ids: Vec<_> = outputs
        .iter()
        .filter(|output| output.status.success())
        .filter_map(|output| serde_json::from_slice::<Value>(&output.stdout).ok())
        .filter_map(|value| value["bead_id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(successful_ids, vec![id.clone()]);
    let conn = db(workspace.path());
    let claims: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE issue_id = ?1 AND kind = 'claimed'",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(claims, 1);
}
