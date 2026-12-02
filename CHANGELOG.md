# Changelog

All notable changes to bead-rs are documented in this file.

## [0.3.0] - Unreleased (candidate)

- Controlled atomic secret scrubbing, including metadata rekeying with
  preserved references, one-epoch batches and resumable local-byte cleanup.
- Service-level secret rejection, managed enforcement without acknowledgment
  bypasses, and recovery quarantine that withholds unsafe checkpoints.
- Ruleset 4 provider/structured credentials, mapped normalized and decoded
  views, complete JWT headers, exact raw-range fingerprints and bounded
  decoded-view coverage diagnostics.
- Counted value-free advisory summaries without changing scalar/array output
  shapes; complete authorization values and contextual assignment detection.
- Digest-pinned Argo verification, checksummed default/managed candidates,
  fail-closed evidence approval and promotion of the exact tested payload.
- Exit code 6 reserved exclusively for "mutation committed; checkpoint
  publication failed" on every mutating command including `manifest commit`,
  `redact`, and `resolve` (previously exit 1); transient database-busy moved
  from 6 to the operational-failure 1 so 6 never lies about a commit.
- Change feed: versioned strict cursor contract (`CursorContract`,
  `get_changes_since_with_contract`, `validate_cursor_with_contract`, and
  `bead changes --strict`). A cursor ahead of the event stream previously
  read as caught up with a negative available count (105 against a
  five-event stream advertised -100); it now requests resynchronization
  under V2 while the default contract keeps accepting it for existing
  clients, `total_available` is clamped at zero under both, and negative
  sequences are rejected under both.
- Active prerequisite path traversal: `active_prerequisite_paths` walks the
  active `blocks` edges behind every open P0 bead and reports each
  unfinished blocking chain as full bead-ID paths. Closed prerequisites end
  their chain, conditional edges whose condition currently evaluates false
  are skipped through the existing condition evaluation, informational and
  verification edges are never traversed, and an on-path set terminates the
  walk on an unexpected cycle in a restored or imported store.
- Ready lower-priority blocker detection: `low_priority_ready_blockers`
  composes that traversal with the native ready-frontier rules to surface
  frontier prerequisites that are claimable now but carry a numerically
  higher (worse) declared priority than the open P0 bead waiting on them.
  Findings group one per prerequisite and retain every affected urgent
  dependent with its full active path; a closed or non-ready prerequisite
  and an inactive path yield nothing. Reporting is read-only —
  reprioritization stays with the operator.
- Priority inversion report on the CLI: `bead analyze-priority-inversions`
  renders `low_priority_ready_blockers` as a deterministic, read-only
  report (human-readable, or machine-readable with `--json`). Each ready
  lower-priority prerequisite appears once with its declared priority,
  every affected open P0 dependent, and the complete active blocking path
  that dependent waits through; closed prerequisites never appear. No
  priority is ever changed.

Publication and lab/codinghome installation remain gated on exact-source,
candidate and fleet evidence. This entry is not a release receipt. Historical
Git copies are not rewritten; real exposed credentials require rotation.

## [0.2.4] - 2026-08-30

Same content as the 0.2.2 entry below plus the test-suite update for the
initial checkpoint published by `bead init`. 0.2.2 and 0.2.3 were tagged on
Forgejo before a release could be published (0.2.2: CI never green; 0.2.3: the
release step failed to link aarch64, and main moved past the tag before the
fixed pipeline ran). 0.2.4 is the first release that carries the install
contract.

### Fixed
- Tests follow the initial-checkpoint-on-init contract (checkpoint_tombstones,
  cli_sync, r015/r027/r028); clippy `unnecessary_unwrap` in main.rs
- `bead init` publishes an initial (empty) generation so a fresh workspace is
  never a dangling checkpoint pointer (`--no-auto-flush` suppresses it)

## [0.2.2] - 2026-08-29 (tagged, never released)

### Added
- Install contract: `install.sh` and architecture-suffixed release binaries (`bead-x86_64-unknown-linux-gnu`, `bead-aarch64-unknown-linux-gnu`) with `checksums.txt` for verification
- README one-liner installer: `curl -fsSL https://github.com/jedarden/bead-rs/releases/latest/download/install.sh | bash`

### Fixed
- Sync flag fixes (integration tests added)
- Capabilities command now includes 'schema' in commands array
- Starvation recovery fallback query implemented
- Removed blocked from stored statuses inventory

### CI/CD
- Release workflow now generates and uploads arch-suffixed binaries, install.sh, and checksums.txt
- Enhanced checksums.txt validation to prevent incomplete or corrupted releases

## [0.2.1] - 2026-08-26

### Added
- Initial bead-rs release as the canonical bead CLI for agent fleets
- SQLite-based task coordination with atomic claim operations
- Checkpoint system for workspace state persistence
