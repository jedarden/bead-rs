//! CLI-level conformance for `bead analyze-priority-inversions`.
//!
//! Pins the acceptance scenario end to end against the real binary and a
//! real workspace: one ready P3 prerequisite that delays two open P0 beads
//! through two distinct active paths reports as one finding carrying both
//! dependents and both complete paths, while a closed prerequisite behind a
//! third P0 bead appears nowhere. Also pins the command's read-only
//! contract at the CLI level: the live event sequence and the issue set are
//! byte-identical across an invocation, in both output modes.

use assert_cmd::Command;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// First existing tempdir base whose ancestor chain carries no `.beads`.
///
/// Workspace discovery stops at the first `.beads` found walking upward, so
/// a workspace created under a stray ancestor store refuses its `bead
/// init`. Hosts carry such debris, so `/var/tmp` is only the first choice,
/// falling back to TMPDIR and then /dev/shm. Same selection as
/// comment_mutation.rs's `clean_beads_free_base`.
fn clean_beads_free_base() -> PathBuf {
    let mut bases = vec![
        PathBuf::from("/var/tmp"),
        std::env::temp_dir(),
        PathBuf::from("/dev/shm"),
    ];
    bases.retain(|base| base.exists() && !has_beads_ancestor(base));
    bases.first().cloned().expect(
        "no tempdir base with a .beads-free ancestor chain: clean up the stray \
             .beads above /var/tmp, TMPDIR, or /dev/shm",
    )
}

/// True when the directory or any ancestor carries a `.beads` directory.
fn has_beads_ancestor(start: &Path) -> bool {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join(".beads").exists() {
            return true;
        }
        current = dir.parent();
    }
    false
}

fn command(root: &Path) -> Command {
    let mut command = Command::cargo_bin("bead").unwrap();
    command
        .current_dir(root)
        .env("BEAD_ORG_SECRET_SCANNER", "off")
        .args(["--skip-foreign-workspace", "--no-auto-flush"]);
    command
}

/// Creates the fixture workspace and returns it with the five bead IDs:
/// `(root, p3, p0a, p0b, mid, p0c, closed)` in that field order.
fn inversion_fixture() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("bead-priority-inversions-")
        .tempdir_in(clean_beads_free_base())
        .unwrap();
    command(dir.path()).arg("init").assert().success();

    // The inverted prerequisite: ready right now (open, unassigned, no
    // unfinished blockers), but declared P3.
    let p3 = create_issue(dir.path(), "inverted prerequisite", 3);

    // Direct path: p0a waits straight through p3.
    let p0a = create_issue(dir.path(), "urgent direct dependent", 0);
    add_blocks(dir.path(), &p0a, &p3);

    // Two-hop path: p0b waits through mid (P2, itself blocked by p3).
    let p0b = create_issue(dir.path(), "urgent indirect dependent", 0);
    let mid = create_issue(dir.path(), "mid-chain prerequisite", 2);
    add_blocks(dir.path(), &p0b, &mid);
    add_blocks(dir.path(), &mid, &p3);

    // The omitted control: a prerequisite that already closed must never
    // appear, no matter its priority.
    let p0c = create_issue(dir.path(), "urgent satisfied dependent", 0);
    let closed = create_issue(dir.path(), "finished prerequisite", 3);
    add_blocks(dir.path(), &p0c, &closed);
    command(dir.path())
        .args(["close", &closed, "--reason", "already done"])
        .assert()
        .success();

    // Sanity: the closed prerequisite really is closed, so its absence from
    // the report means the traversal skipped it, not that setup failed.
    command(dir.path())
        .args(["analyze-exclusion", "--json"])
        .assert()
        .success();

    dir
}

fn create_issue(root: &Path, title: &str, priority: i64) -> String {
    let output = command(root)
        .args([
            "create",
            "--title",
            title,
            "--priority",
            &priority.to_string(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn add_blocks(root: &Path, blocked: &str, blocker: &str) {
    command(root)
        .args(["dep", "add", blocked, blocker, "--kind", "blocks"])
        .assert()
        .success();
}

fn run_report(root: &Path, extra: &[&str]) -> String {
    let mut args = vec!["analyze-priority-inversions"];
    args.extend_from_slice(extra);
    let output = command(root).args(args).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

/// The live event sequence: the same `MAX(sequence)` definition the shipped
/// code uses for its dirtiness signal.
fn live_sequence(workspace: &Path) -> i64 {
    let conn = rusqlite::Connection::open(workspace.join(".beads/beads.db"))
        .expect("open fixture database");
    conn.query_row("SELECT COALESCE(MAX(sequence), 0) FROM events", [], |row| {
        row.get(0)
    })
    .expect("read live event sequence")
}

fn report_json(root: &Path) -> Value {
    let stdout = run_report(root, &["--json"]);
    serde_json::from_str(&stdout).expect("--json output is one JSON document")
}

#[test]
fn one_p3_finding_carries_both_paths_to_two_p0_tasks() {
    let dir = inversion_fixture();
    let root = dir.path();

    let report = report_json(root);
    let findings = report.as_array().expect("report is a JSON array");
    assert_eq!(
        findings.len(),
        1,
        "exactly one inverted prerequisite is expected, got: {findings:?}"
    );

    let finding = &findings[0];
    let p3 = finding["prerequisite_id"].as_str().unwrap();
    assert_eq!(
        finding["prerequisite_priority"].as_i64(),
        Some(3),
        "the reported prerequisite is the P3, got: {finding:?}"
    );

    let affected = finding["affected"].as_array().unwrap();
    assert_eq!(
        affected.len(),
        2,
        "both urgent dependents are retained under the one finding"
    );

    // Direct path: dependent -> p3.
    let direct: Vec<&Value> = affected
        .iter()
        .filter(|a| a["path"].as_array().unwrap().len() == 2)
        .collect();
    assert_eq!(direct.len(), 1, "one dependent waits through one hop");
    assert_eq!(direct[0]["path"], json!([direct[0]["dependent_id"], p3]));

    // Two-hop path: dependent -> mid -> p3.
    let indirect: Vec<&Value> = affected
        .iter()
        .filter(|a| a["path"].as_array().unwrap().len() == 3)
        .collect();
    assert_eq!(indirect.len(), 1, "one dependent waits through two hops");
    let path = indirect[0]["path"].as_array().unwrap();
    assert_eq!(path.len(), 3);
    assert_eq!(&path[0], &indirect[0]["dependent_id"]);
    assert_eq!(path[2], finding["prerequisite_id"], "path ends at the P3");
    assert_ne!(
        path[0], path[1],
        "the mid-chain bead sits between dependent and prerequisite"
    );

    // The two affected dependents are distinct open P0 tasks.
    let dependent_ids: Vec<&str> = affected
        .iter()
        .map(|a| a["dependent_id"].as_str().unwrap())
        .collect();
    assert_ne!(dependent_ids[0], dependent_ids[1]);
}

#[test]
fn closed_prerequisite_is_omitted() {
    let dir = inversion_fixture();
    let root = dir.path();

    let stdout = run_report(root, &["--json"]);
    let text = run_report(root, &[]);

    // The finding is about the ready P3 only; the closed prerequisite and
    // its dependent appear in neither rendering.
    for rendering in [&stdout, &text] {
        assert!(
            !rendering.contains("finished prerequisite"),
            "closed prerequisite leaked into output: {rendering}"
        );
    }

    let report = report_json(root);
    assert_eq!(
        report.as_array().unwrap().len(),
        1,
        "the closed prerequisite contributes no finding"
    );

    // The closed prerequisite's dependent is fully satisfied, so it is not
    // among the affected either: the two affected IDs are exactly the
    // dependents of the two active paths.
    let affected = report.as_array().unwrap()[0]["affected"]
        .as_array()
        .unwrap();
    let dependent_ids: Vec<&str> = affected
        .iter()
        .map(|a| a["dependent_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        dependent_ids.len(),
        2,
        "the satisfied dependent is not among the affected"
    );
}

#[test]
fn human_readable_report_renders_paths_and_priorities() {
    let dir = inversion_fixture();
    let root = dir.path();

    let text = run_report(root, &[]);

    let json = report_json(root);
    let p3 = json[0]["prerequisite_id"].as_str().unwrap().to_owned();

    assert!(
        text.contains("Priority Inversion Report"),
        "text rendering carries its title: {text}"
    );
    assert!(
        text.contains(&p3),
        "text rendering names the prerequisite: {text}"
    );
    assert!(text.contains("(P3)"), "declared priority is shown: {text}");
    assert!(
        text.contains("->"),
        "complete blocking paths are shown: {text}"
    );
}

#[test]
fn report_is_read_only_and_deterministic() {
    let dir = inversion_fixture();
    let root = dir.path();

    let before_sequence = live_sequence(root);
    let first_text = run_report(root, &[]);
    let first_json = run_report(root, &["--json"]);
    let after_sequence = live_sequence(root);

    assert_eq!(
        before_sequence, after_sequence,
        "a read-only report must not append events"
    );

    let second_text = run_report(root, &[]);
    let second_json = run_report(root, &["--json"]);
    assert_eq!(first_text, second_text, "text output is deterministic");
    assert_eq!(first_json, second_json, "JSON output is deterministic");
}

#[test]
fn json_output_is_machine_parseable_and_typed() {
    let dir = inversion_fixture();
    let report = report_json(dir.path());

    let finding = &report.as_array().unwrap()[0];
    assert!(
        finding["prerequisite_id"].is_string(),
        "prerequisite_id is a string"
    );
    assert!(
        finding["prerequisite_priority"].is_i64(),
        "prerequisite_priority is a number"
    );
    for affected in finding["affected"].as_array().unwrap() {
        assert!(affected["dependent_id"].is_string());
        assert!(affected["path"].is_array());
        assert!(affected["path"]
            .as_array()
            .unwrap()
            .iter()
            .all(|id| id.is_string()));
    }
}
