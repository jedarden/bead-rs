# Local attempt trace retention v1

Status: native local maintenance contract. This command does not claim another
implementation's CLI compatibility.

## Observed layout and boundary

`.beads/traces/` is runtime output outside the native SQLite store and Git
checkpoint. A bead directory may contain `attempts.jsonl`, `metadata.json`,
`stdout.txt`, `stderr.txt`, and recovery patches. Attempt directories are named
by UUID and may contain `metadata.json`, `spooled.json`, `prompt.md`,
`stdout.txt`, `stderr.txt`, and `trace.jsonl`. Metadata can identify a finished
attempt using `provisional: false` and a non-null RFC 3339 `finished_at`.
Trace history and metadata may be read by orchestration. Output bytes are the
space-heavy payload. No metadata or history is removed by this command.

## Command

`bead trace prune` operates on the discovered native workspace and has
`--keep-days N` (default 30), `--keep-per-bead N` (default 3), optional
`--max-bytes N`, `--dry-run`, and `--json`. It reports payload bytes before and
after, files selected and removed, and whether an optional byte target was
reached. A dry run changes nothing. The command never changes SQLite or the
checkpoint.

Only regular `prompt.md`, `stdout.txt`, `stderr.txt`, and `trace.jsonl` files
are eligible. Candidate attempts must have valid UUID directory names,
non-provisional metadata, and a parseable `finished_at` older than the age
cutoff. The newest `keep-per-bead` finalized attempts retain their payloads
unless `--max-bytes` needs additional space; even then, only aged finalized
attempts can be trimmed.
Bead-level `stdout.txt` and `stderr.txt` use older summary shapes. They are
eligible when adjacent regular `metadata.json` has `pruned: true`, a nonempty
terminal outcome and a numeric exit code, or the last nonempty `attempts.jsonl`
record has `verified_success` or `work_failure` outcome. The output file itself
must be older than the age cutoff. `attempts.jsonl`, metadata, `spooled.json`,
patches, unknown filenames and symlinks are always retained. A symlinked root
or directory is rejected or skipped without traversal.

Deletion takes an exclusive `.retention.lock`, rechecks metadata and file
identity immediately before each removal, and atomically renames each file
to an operation-owned trash name before unlinking it. An append-only local
audit line records each intended and completed removal. Concurrent prune
processes serialize on the lock. A concurrently written or replaced file is
retained; files changed within the last hour are also retained. Because the
external trace producer does not participate in this lock, exact byte limits
are best effort. A target that cannot be met without touching protected data
is reported as unmet.
