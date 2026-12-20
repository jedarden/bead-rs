use assert_cmd::Command;
use serde_json::Value;
use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::time::{Duration, SystemTime};

fn bead(root: &Path, args: &[&str]) -> Value {
    let output = Command::cargo_bin("bead")
        .unwrap()
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn setup(root: &Path) {
    Command::cargo_bin("bead")
        .unwrap()
        .current_dir(root)
        .args(["init", "--skip-foreign-workspace"])
        .assert()
        .success();
}

fn write_payload(path: &Path, size: usize, days_ago: u64) {
    fs::write(path, vec![b'x'; size]).unwrap();
    let modified = SystemTime::now() - Duration::from_secs(days_ago * 86400);
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
}

fn attempt(bead: &Path, id: &str, days_ago: u64, provisional: bool, bytes: usize) {
    let dir = bead.join(id);
    fs::create_dir_all(&dir).unwrap();
    let finished = chrono::Utc::now() - chrono::Duration::days(days_ago as i64);
    fs::write(
        dir.join("metadata.json"),
        serde_json::json!({
            "provisional": provisional,
            "finished_at": finished.to_rfc3339(),
        })
        .to_string(),
    )
    .unwrap();
    write_payload(&dir.join("stdout.txt"), bytes, days_ago);
    fs::write(dir.join("spooled.json"), "{}").unwrap();
}

#[test]
fn prunes_old_output_and_preserves_history_store_and_checkpoint() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    setup(root);
    let traces = root.join(".beads/traces");
    let bead_a = traces.join("bead-a");
    let bead_b = traces.join("bead-b");
    fs::create_dir_all(&bead_a).unwrap();
    fs::create_dir_all(&bead_b).unwrap();
    let old_a = "11111111-1111-4111-8111-111111111111";
    let recent_a = "22222222-2222-4222-8222-222222222222";
    let old_b = "33333333-3333-4333-8333-333333333333";
    let provisional_b = "44444444-4444-4444-8444-444444444444";
    attempt(&bead_a, old_a, 45, false, 100);
    attempt(&bead_a, recent_a, 1, false, 100);
    attempt(&bead_b, old_b, 60, false, 100);
    attempt(&bead_b, provisional_b, 60, true, 100);
    fs::write(bead_a.join("attempts.jsonl"), "history\n").unwrap();
    fs::write(
        bead_b.join("attempts.jsonl"),
        "{\"outcome\":\"verified_success\"}\n",
    )
    .unwrap();
    write_payload(&bead_b.join("stdout.txt"), 100, 60);
    let checkpoint = fs::read(root.join(".beads/checkpoint/current.json")).unwrap();
    let db = fs::read(root.join(".beads/beads.db")).unwrap();

    let dry = bead(
        root,
        &[
            "trace",
            "prune",
            "--keep-days",
            "30",
            "--keep-per-bead",
            "1",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(dry["files_selected"], 2); // bead-level output and old bead-a attempt
    assert_eq!(dry["files_removed"], 0);
    assert!(bead_a.join(old_a).join("stdout.txt").exists());

    let report = bead(
        root,
        &[
            "trace",
            "prune",
            "--keep-days",
            "30",
            "--keep-per-bead",
            "1",
            "--json",
        ],
    );
    assert_eq!(report["files_removed"], 2);
    assert!(!bead_a.join(old_a).join("stdout.txt").exists());
    assert!(bead_a.join(recent_a).join("stdout.txt").exists());
    assert!(bead_b.join(old_b).join("stdout.txt").exists()); // newest finalized in bead B
    assert!(bead_b.join(provisional_b).join("stdout.txt").exists());
    assert!(!bead_b.join("stdout.txt").exists());
    assert!(bead_a.join(old_a).join("metadata.json").exists());
    assert!(bead_a.join(old_a).join("spooled.json").exists());
    assert_eq!(
        fs::read_to_string(bead_a.join("attempts.jsonl")).unwrap(),
        "history\n"
    );
    assert_eq!(
        fs::read(root.join(".beads/checkpoint/current.json")).unwrap(),
        checkpoint
    );
    assert_eq!(fs::read(root.join(".beads/beads.db")).unwrap(), db);
    assert_eq!(
        fs::read_to_string(traces.join(".prune-audit.jsonl"))
            .unwrap()
            .lines()
            .count(),
        6
    );
}

#[test]
fn byte_budget_trims_aged_retained_output_but_keeps_recent_and_symlink_target() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    setup(root);
    let dir = root.join(".beads/traces/bead-a");
    fs::create_dir_all(&dir).unwrap();
    let old = "11111111-1111-4111-8111-111111111111";
    let recent = "22222222-2222-4222-8222-222222222222";
    attempt(&dir, old, 60, false, 100);
    attempt(&dir, recent, 1, false, 100);
    #[cfg(unix)]
    {
        let outside = root.join("outside.txt");
        fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(old).join("stderr.txt")).unwrap();
    }
    let report = bead(
        root,
        &[
            "trace",
            "prune",
            "--keep-days",
            "30",
            "--keep-per-bead",
            "2",
            "--max-bytes",
            "100",
            "--json",
        ],
    );
    assert_eq!(report["files_removed"], 1);
    assert_eq!(report["budget_met"], true);
    assert!(dir.join(recent).join("stdout.txt").exists());
    assert!(!dir.join(old).join("stdout.txt").exists());
    let unmet = bead(root, &["trace", "prune", "--max-bytes", "0", "--json"]);
    assert_eq!(unmet["budget_met"], false);
    assert!(dir.join(recent).join("stdout.txt").exists());
    #[cfg(unix)]
    assert_eq!(
        fs::read_to_string(root.join("outside.txt")).unwrap(),
        "outside"
    );
}

#[test]
fn concurrent_prunes_serialize_and_leave_recently_modified_output() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    setup(root);
    let dir = root.join(".beads/traces/bead-a");
    fs::create_dir_all(&dir).unwrap();
    let old = "11111111-1111-4111-8111-111111111111";
    let active = "22222222-2222-4222-8222-222222222222";
    attempt(&dir, old, 60, false, 100);
    attempt(&dir, active, 61, false, 100);
    // The second attempt's payload was modified now and is protected even
    // though its completed timestamp is old.
    fs::write(dir.join(active).join("stdout.txt"), "currently writing").unwrap();
    let bin = env!("CARGO_BIN_EXE_bead");
    let mut first = std::process::Command::new(bin)
        .current_dir(root)
        .args([
            "trace",
            "prune",
            "--keep-days",
            "30",
            "--keep-per-bead",
            "0",
            "--json",
        ])
        .spawn()
        .unwrap();
    let mut second = std::process::Command::new(bin)
        .current_dir(root)
        .args([
            "trace",
            "prune",
            "--keep-days",
            "30",
            "--keep-per-bead",
            "0",
            "--json",
        ])
        .spawn()
        .unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    assert!(!dir.join(old).join("stdout.txt").exists());
    assert!(dir.join(active).join("stdout.txt").exists());
    let audit = fs::read_to_string(root.join(".beads/traces/.prune-audit.jsonl")).unwrap();
    assert_eq!(
        audit
            .lines()
            .filter(|line| line.contains("\"phase\":\"removed\""))
            .count(),
        1
    );
}
