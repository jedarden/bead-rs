//! Unsupported combinations of claim policy and lease flags are refused
//! before a claim transaction opens (beadrs-561c41ef).
//!
//! The untargeted frontier under a non-fifo policy (`--policy impact-v1` and
//! peers) neither creates leases nor renews them. Before this guard, a lease
//! request on that path was silently dropped: `bead claim --policy impact-v1
//! --lease-ttl 60` returned success, assigned the bead, and emitted
//! `lease=null`; an ignored `--renew-lease` minted a fresh assignment where
//! only a renewal was asked for. These tests pin the refusal (exit code 2,
//! no assignment, no mutation) and the paths that must keep working:
//! fifo-v1 frontier leases, non-fifo frontier claims without lease flags,
//! and leased claims on a named issue under any policy.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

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
    let output = run(workspace.path(), &["init", "--prefix", "policyrefusal"]);
    assert!(output.status.success(), "init: {output:?}");
    workspace
}

fn create(workspace: &Path, title: &str) -> String {
    let output = run(workspace, &["create", "--title", title]);
    assert!(output.status.success(), "create: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn shown_issue(workspace: &Path, id: &str) -> Value {
    let output = run(workspace, &["show", id, "--json"]);
    assert!(output.status.success(), "show: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn parse_claim(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "claim --json stdout is not JSON ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// The refusal shape: exit code 2, a diagnostic naming the policy and the
/// unsupported flags, and no result document on stdout.
fn assert_refused(output: &Output, policy: &str) {
    assert_eq!(
        output.status.code(),
        Some(2),
        "refusal must exit 2; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(policy),
        "diagnostic names the policy: {stderr}"
    );
    assert!(
        stderr.contains("--lease-ttl"),
        "diagnostic names the unsupported flags: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "a refused claim prints no result document: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// Acceptance (beadrs-561c41ef): request an impact-policy lease on the ready
/// frontier. The call must fail with no assignment rather than succeed with
/// `lease=null`.
#[test]
fn impact_policy_lease_request_is_refused_with_no_assignment() {
    let workspace = setup();
    let id = create(workspace.path(), "impact lease request");

    let output = run(
        workspace.path(),
        &[
            "claim",
            "--assignee",
            "alice",
            "--policy",
            "impact-v1",
            "--lease-ttl",
            "60",
            "--json",
        ],
    );
    assert_refused(&output, "impact-v1");

    // No assignment: the issue is still open, unassigned, and no claim epoch
    // was minted for it.
    let issue = shown_issue(workspace.path(), &id);
    assert_eq!(issue["assignee"], Value::Null, "no assignee");
    assert_ne!(
        issue["status"].as_str().unwrap_or_default(),
        "in_progress",
        "issue must not be in progress"
    );
    assert!(issue["claim_epoch"].is_null(), "no claim epoch minted");
}

/// An unsupported renewal must never create a fresh assignment: with an
/// active leased claim held, `--policy impact-v1 --renew-lease` is refused,
/// the held claim keeps its epoch, and a second ready issue stays untouched.
#[test]
fn impact_policy_renewal_is_refused_and_claims_no_new_work() {
    let workspace = setup();
    create(workspace.path(), "held under fifo lease");
    let fresh = create(workspace.path(), "must stay unassigned");

    // Establish the active leased claim the renewal would target.
    let held = run(
        workspace.path(),
        &[
            "claim",
            "--assignee",
            "alice",
            "--policy",
            "fifo-v1",
            "--lease-ttl",
            "300",
            "--json",
        ],
    );
    assert!(
        held.status.success(),
        "fifo leased claim: {}",
        String::from_utf8_lossy(&held.stderr)
    );
    let held_value = parse_claim(&held);
    let held_id = held_value["bead_id"].as_str().unwrap().to_string();
    let held_epoch = held_value["claim_epoch"].as_i64().unwrap();

    let output = run(
        workspace.path(),
        &[
            "claim",
            "--assignee",
            "alice",
            "--policy",
            "impact-v1",
            "--renew-lease",
        ],
    );
    assert_refused(&output, "impact-v1");

    // The refused renewal neither renewed the held claim nor claimed the
    // other ready issue in renewal's place.
    let held_issue = shown_issue(workspace.path(), &held_id);
    assert_eq!(held_issue["assignee"].as_str(), Some("alice"));
    assert_eq!(
        held_issue["claim_epoch"].as_i64(),
        Some(held_epoch),
        "held claim keeps its epoch"
    );

    let fresh_issue = shown_issue(workspace.path(), &fresh);
    assert_eq!(fresh_issue["assignee"], Value::Null, "no fresh assignment");
    assert!(fresh_issue["claim_epoch"].is_null());
}

/// A fencing token is equally unsupported on the non-fifo frontier and is
/// refused instead of silently ignored.
#[test]
fn impact_policy_fencing_token_is_refused() {
    let workspace = setup();
    let id = create(workspace.path(), "fencing token request");

    let output = run(
        workspace.path(),
        &[
            "claim",
            "--assignee",
            "alice",
            "--policy",
            "impact-v1",
            "--fencing-token",
            "1",
        ],
    );
    assert_refused(&output, "impact-v1");

    let issue = shown_issue(workspace.path(), &id);
    assert_eq!(issue["assignee"], Value::Null);
    assert!(issue["claim_epoch"].is_null());
}

/// The refusal precedes eligibility: with an empty frontier the lease
/// request still fails rather than returning the empty-queue success
/// document a fifo-v1 claim would produce.
#[test]
fn refusal_precedes_eligibility_on_empty_frontier() {
    let workspace = setup();

    let output = run(
        workspace.path(),
        &[
            "claim",
            "--assignee",
            "alice",
            "--policy",
            "rotation-v1",
            "--lease-ttl",
            "60",
            "--json",
        ],
    );
    assert_refused(&output, "rotation-v1");
}

/// The guard must not over-reach: a plain non-fifo frontier claim without
/// lease flags still assigns work.
#[test]
fn non_fifo_frontier_claim_without_lease_flags_still_works() {
    let workspace = setup();
    create(workspace.path(), "impact frontier work");

    let output = run(
        workspace.path(),
        &[
            "claim",
            "--assignee",
            "alice",
            "--policy",
            "impact-v1",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "non-fifo claim: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = parse_claim(&output);
    assert!(result["bead_id"].is_string());
    assert_eq!(result["assignee"], "alice");
}

/// The fifo-v1 frontier keeps full lease support: a TTL request returns a
/// real lease, not a refusal.
#[test]
fn fifo_frontier_lease_still_works() {
    let workspace = setup();
    create(workspace.path(), "fifo frontier work");

    let output = run(
        workspace.path(),
        &[
            "claim",
            "--assignee",
            "alice",
            "--policy",
            "fifo-v1",
            "--lease-ttl",
            "60",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "fifo leased claim: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = parse_claim(&output);
    assert!(result["lease"].is_object(), "lease must be present");
    assert!(result["lease"]["fencing_token"].is_number());
    assert!(result["lease"]["expires_at"].is_string());
}

/// A leased claim on a named issue works under every policy, including
/// impact-v1: the acceptance alternative of "a real lease with the requested
/// TTL comes back".
#[test]
fn targeted_leased_claim_works_under_impact_policy() {
    let workspace = setup();
    let id = create(workspace.path(), "named target under impact policy");

    let output = run(
        workspace.path(),
        &[
            "claim",
            &id,
            "--assignee",
            "alice",
            "--policy",
            "impact-v1",
            "--lease-ttl",
            "60",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "targeted leased claim: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = parse_claim(&output);
    assert_eq!(result["bead_id"].as_str(), Some(id.as_str()));
    assert!(result["lease"].is_object(), "lease must be present");
    assert_eq!(result["lease"]["issue_id"].as_str(), Some(id.as_str()));
    assert!(result["lease"]["fencing_token"].is_number());
}
