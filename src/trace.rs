//! Maintenance of local, non-checkpointed attempt output.

use crate::cli::TracePruneOptions;
use crate::error::{Error, Result};
use crate::store::WorkspaceConfig;
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::Serialize;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

const PAYLOAD_NAMES: &[&str] = &["prompt.md", "stdout.txt", "stderr.txt", "trace.jsonl"];

#[derive(Debug)]
struct Payload {
    path: PathBuf,
    metadata_path: PathBuf,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    aged: bool,
    attempt_rank: Option<usize>,
}

#[derive(Clone, Copy)]
struct ScanTime {
    now: SystemTime,
    cutoff: SystemTime,
}

#[derive(Serialize)]
struct Summary {
    dry_run: bool,
    payload_bytes_before: u64,
    payload_bytes_after: u64,
    files_selected: usize,
    files_removed: usize,
    bytes_removed: u64,
    max_bytes: Option<u64>,
    budget_met: bool,
}

fn io(path: &Path, msg: std::io::Error) -> Error {
    Error::Io {
        path: path.to_path_buf(),
        msg,
    }
}

fn regular_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io(path, error)),
    }
}

fn finished_at(path: &Path) -> Option<SystemTime> {
    if !fs::symlink_metadata(path).ok()?.file_type().is_file() {
        return None;
    }
    let data: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if data.get("provisional")?.as_bool()? {
        return None;
    }
    let date = DateTime::parse_from_rfc3339(data.get("finished_at")?.as_str()?).ok()?;
    let seconds = date.timestamp();
    if seconds < 0 {
        return None;
    }
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64))
}

fn bead_summary_finalized(dir: &Path) -> bool {
    let path = dir.join("metadata.json");
    if let Some(data) = read_json_file(&path) {
        if data.get("pruned").and_then(Value::as_bool) == Some(true)
            && data
                .get("outcome")
                .and_then(Value::as_str)
                .is_some_and(|outcome| !outcome.is_empty())
            && data.get("exit_code").and_then(Value::as_i64).is_some()
        {
            return true;
        }
    }
    let history = dir.join("attempts.jsonl");
    if !fs::symlink_metadata(&history)
        .ok()
        .is_some_and(|meta| meta.file_type().is_file())
    {
        return false;
    }
    let Ok(data) = fs::read_to_string(&history) else {
        return false;
    };
    data.lines()
        .rfind(|line| !line.is_empty())
        .and_then(|line| serde_json::from_str::<Value>(line).ok())
        .and_then(|record| {
            record
                .get("outcome")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|outcome| matches!(outcome.as_str(), "verified_success" | "work_failure"))
}

fn read_json_file(path: &Path) -> Option<Value> {
    if !fs::symlink_metadata(path)
        .ok()
        .is_some_and(|meta| meta.file_type().is_file())
    {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn payloads_in(
    dir: &Path,
    metadata_path: &Path,
    names: &[&str],
    aged: bool,
    attempt_rank: Option<usize>,
    time: ScanTime,
    result: &mut Vec<Payload>,
) -> Result<()> {
    for name in names {
        let path = dir.join(name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io(&path, error)),
        };
        if !meta.file_type().is_file() {
            continue;
        }
        // A producer can still be writing output after it marks an attempt
        // finished. Give such files a quiet period before considering them.
        let modified = meta.modified().map_err(|error| io(&path, error))?;
        let quiet = time
            .now
            .duration_since(modified)
            .is_ok_and(|age| age >= Duration::from_secs(3600));
        result.push(Payload {
            path,
            metadata_path: metadata_path.to_path_buf(),
            size: meta.len(),
            modified,
            #[cfg(unix)]
            device: meta.dev(),
            #[cfg(unix)]
            inode: meta.ino(),
            aged: aged && quiet && (attempt_rank.is_some() || modified < time.cutoff),
            attempt_rank,
        });
    }
    Ok(())
}

fn collect(root: &Path, cutoff: SystemTime, now: SystemTime) -> Result<Vec<Payload>> {
    let mut payloads = Vec::new();
    let time = ScanTime { now, cutoff };
    for bead in fs::read_dir(root).map_err(|error| io(root, error))? {
        let bead = bead.map_err(|error| io(root, error))?;
        let bead_path = bead.path();
        if !regular_dir(&bead_path)? {
            continue;
        }
        let aged = bead_summary_finalized(&bead_path);
        payloads_in(
            &bead_path,
            &bead_path,
            &["stdout.txt", "stderr.txt"],
            aged,
            None,
            time,
            &mut payloads,
        )?;

        let mut attempts = Vec::new();
        for entry in fs::read_dir(&bead_path).map_err(|error| io(&bead_path, error))? {
            let entry = entry.map_err(|error| io(&bead_path, error))?;
            if Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err() {
                continue;
            }
            let path = entry.path();
            if !regular_dir(&path)? {
                continue;
            }
            let metadata_path = path.join("metadata.json");
            if let Some(date) = finished_at(&metadata_path) {
                attempts.push((date, path, metadata_path));
            } else {
                payloads_in(
                    &path,
                    &metadata_path,
                    PAYLOAD_NAMES,
                    false,
                    None,
                    time,
                    &mut payloads,
                )?;
            }
        }
        attempts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (rank, (date, path, metadata_path)) in attempts.into_iter().enumerate() {
            payloads_in(
                &path,
                &metadata_path,
                PAYLOAD_NAMES,
                date < cutoff,
                Some(rank),
                time,
                &mut payloads,
            )?;
        }
    }
    Ok(payloads)
}

fn audit(log: &mut File, phase: &str, path: &Path, bytes: u64) -> Result<()> {
    let record = serde_json::json!({
        "at": Utc::now().to_rfc3339(),
        "phase": phase,
        "path": path.to_string_lossy(),
        "bytes": bytes,
    });
    serde_json::to_writer(&mut *log, &record)?;
    log.write_all(b"\n").map_err(|error| io(path, error))?;
    log.sync_data().map_err(|error| io(path, error))
}

fn same_file(payload: &Payload, current: &fs::Metadata) -> bool {
    if !current.file_type().is_file()
        || current.len() != payload.size
        || current.modified().ok() != Some(payload.modified)
    {
        return false;
    }
    #[cfg(unix)]
    {
        current.dev() == payload.device && current.ino() == payload.inode
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn prune(opts: TracePruneOptions) -> Result<()> {
    let config = WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;
    let root = config.root.join(".beads/traces");
    let root_exists = match fs::symlink_metadata(&root) {
        Ok(meta) if meta.file_type().is_dir() => true,
        Ok(_) => return Err(Error::workspace("trace root is not a regular directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(io(&root, error)),
    };
    if !root_exists {
        let summary = Summary {
            dry_run: opts.dry_run,
            payload_bytes_before: 0,
            payload_bytes_after: 0,
            files_selected: 0,
            files_removed: 0,
            bytes_removed: 0,
            max_bytes: opts.max_bytes,
            budget_met: true,
        };
        print_summary(&summary, opts.json)?;
        return Ok(());
    }

    let lock = if opts.dry_run {
        None
    } else {
        let path = root.join(".retention.lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|error| io(&path, error))?;
        lock.lock_exclusive().map_err(|error| io(&path, error))?;
        Some(lock)
    };
    let now = SystemTime::now();
    let cutoff = now
        .checked_sub(Duration::from_secs(opts.keep_days.saturating_mul(86400)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut payloads = collect(&root, cutoff, now)?;
    let before = payloads.iter().map(|p| p.size).sum::<u64>();
    let mut selected = vec![false; payloads.len()];
    for (index, payload) in payloads.iter().enumerate() {
        if payload.aged
            && payload
                .attempt_rank
                .is_none_or(|rank| rank >= opts.keep_per_bead)
        {
            selected[index] = true;
        }
    }

    let mut after = before.saturating_sub(
        payloads
            .iter()
            .zip(&selected)
            .filter(|(_, chosen)| **chosen)
            .map(|(payload, _)| payload.size)
            .sum::<u64>(),
    );
    if let Some(max_bytes) = opts.max_bytes {
        let mut extra: Vec<usize> = (0..payloads.len())
            .filter(|index| payloads[*index].aged && !selected[*index])
            .collect();
        extra.sort_by_key(|index| payloads[*index].modified);
        for index in extra {
            if after <= max_bytes {
                break;
            }
            selected[index] = true;
            after = after.saturating_sub(payloads[index].size);
        }
    }

    let files_selected = selected.iter().filter(|chosen| **chosen).count();
    let mut files_removed = 0;
    let mut bytes_removed = 0;
    let mut log = if opts.dry_run {
        None
    } else {
        let path = root.join(".prune-audit.jsonl");
        Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|error| io(&path, error))?,
        )
    };
    for (payload, chosen) in payloads.drain(..).zip(selected) {
        if !chosen || opts.dry_run {
            continue;
        }
        // The metadata and file may have changed since scanning. Preserve
        // anything whose finalization or identity no longer matches.
        let still_finalized = if payload.attempt_rank.is_some() {
            finished_at(&payload.metadata_path).is_some_and(|date| date < cutoff)
        } else {
            bead_summary_finalized(&payload.metadata_path) && payload.modified < cutoff
        };
        if !still_finalized {
            continue;
        }
        let current = match fs::symlink_metadata(&payload.path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io(&payload.path, error)),
        };
        if !same_file(&payload, &current) {
            continue;
        }
        let log = log.as_mut().expect("prune log is present");
        audit(log, "planned", &payload.path, payload.size)?;
        let trash = payload
            .path
            .with_file_name(format!(".prune-{}", Uuid::new_v4()));
        fs::rename(&payload.path, &trash).map_err(|error| io(&payload.path, error))?;
        let moved = fs::symlink_metadata(&trash).map_err(|error| io(&trash, error))?;
        if !same_file(&payload, &moved) {
            if matches!(fs::symlink_metadata(&payload.path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                fs::rename(&trash, &payload.path).map_err(|error| io(&trash, error))?;
            }
            audit(log, "identity_changed", &payload.path, payload.size)?;
            return Err(Error::integrity("trace payload changed during prune"));
        }
        audit(log, "moved", &payload.path, payload.size)?;
        fs::remove_file(&trash).map_err(|error| io(&trash, error))?;
        audit(log, "removed", &payload.path, payload.size)?;
        files_removed += 1;
        bytes_removed += payload.size;
    }
    drop(lock);
    let summary = Summary {
        dry_run: opts.dry_run,
        payload_bytes_before: before,
        payload_bytes_after: if opts.dry_run {
            after
        } else {
            before - bytes_removed
        },
        files_selected,
        files_removed,
        bytes_removed,
        max_bytes: opts.max_bytes,
        budget_met: opts.max_bytes.is_none_or(|max| {
            (if opts.dry_run {
                after
            } else {
                before - bytes_removed
            }) <= max
        }),
    };
    print_summary(&summary, opts.json)
}

fn print_summary(summary: &Summary, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(summary)?);
    } else {
        println!(
            "Trace payload: {} -> {} bytes; {} files selected, {} removed; budget met: {}",
            summary.payload_bytes_before,
            summary.payload_bytes_after,
            summary.files_selected,
            summary.files_removed,
            summary.budget_met
        );
    }
    Ok(())
}
