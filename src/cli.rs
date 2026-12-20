//! CLI command definitions for bead-rs
//!
//! This module uses clap derive to define all command-line interface commands.

use clap::{ArgGroup, Args, Parser, Subcommand};

/// Main CLI structure for bead-rs
#[derive(Parser, Debug)]
#[command(name = "bead")]
#[command(
    author = "Jed Arden <github@jedarden.com>",
    version = env!("BEAD_VERSION_STRING"),
    about = "Clean-room task coordination for agent fleets",
    long_about = "bead-rs is an independent Rust task-coordination system.

The intended workflow is:
  init workspace -> create beads -> add blocking relationships
  -> inspect ready work -> claim -> update/release -> close
  -> checkpoint published automatically with every successful mutation

The ready frontier can be inspected with `bead list --ready --json --limit N`,
which uses claim order but does not reserve the displayed beads. Use `bead claim`
to atomically assign work.

SQLite (.beads/beads.db) is the authoritative live state and is not committed.
The checkpoint under .beads/checkpoint/ is the portable, durable copy and is
what Git tracks; every successful mutation publishes it automatically after its
transaction commits, so it is never silently behind the database. Adaptive
mode publishes the checkpoint-set-v2 layout; the first publication of an
existing monolithic or sharded-v1 workspace is a one-time full rewrite of
the checkpoint set, with cost proportional to store size ('bead sync status'
reports the pending upgrade before it happens). Each
publication also stages the fileset it verified into the Git index (ADR-018),
so the next commit carries a complete checkpoint however it is invoked;
`checkpoint.auto_stage` in .beads/config.json suppresses that staging. `bead
sync flush-only` remains an explicit idempotent check, and `--no-auto-flush` or
`checkpoint.auto_flush` in .beads/config.json suppresses automatic publication,
leaving the checkpoint to be flushed by hand.

Recovery is explicit: `bead restore --source .beads/checkpoint --generation
<GENERATION> --actor <WHO>` verifies one named immutable generation before it
creates or replaces any live state. `bead doctor` may recommend that command but
never runs it.

Lifecycle transitions:
  - open beads may be ready if unassigned and not manually blocked
  - unfinished `blocks` edges remove beads from the ready frontier
  - claim atomically assigns one ready bead and moves it to in_progress
  - release returns claimed work to open/unassigned
  - close requires a reason and may expose dependents
  - reopen restores a closed bead to open

EXIT CODES:
  0  success
  1  internal failure
  2  CLI usage or validation error
  3  workspace, issue, or file not found
  4  conflict (invalid transition, revision guard, cycle)
  5  malformed input or integrity failure
  6  mutation committed; checkpoint publication failed (remedy on stderr)

MACHINE-READABLE OUTPUT:
  On commands that render machine-readable output, --json and --format json
  are equivalent. `query --json DOCUMENT` still supplies the query document;
  use `query --format json` to render its results.

Run `bead <COMMAND> --help` for the full description of any command."
)]
#[command(propagate_version = true)]
pub struct Cli {
    /// Suppress automatic post-commit checkpoint publication for this one
    /// invocation, leaving the checkpoint dirty for a later explicit
    /// `bead sync flush-only`; overrides the `checkpoint.auto_flush`
    /// workspace configuration key
    #[arg(long, global = true)]
    pub no_auto_flush: bool,

    /// Admit only findings whose exact scanner fingerprint matches this
    /// value. Repeat for multiple findings. Every successful mutation using
    /// an acknowledgment records a same-transaction audit event; there is no
    /// blanket bypass flag.
    #[arg(long = "acknowledge-secret", global = true, value_name = "FINGERPRINT")]
    pub acknowledge_secret: Vec<String>,

    /// Let workspace discovery continue past the first `.beads` directory
    /// when it is not a bead-rs workspace (no `.beads/config.json`), so a
    /// bead-rs workspace farther up the tree can be used. Discovery
    /// otherwise stops there and fails closed: it never silently skips a
    /// `.beads` it does not recognize to operate on an unrelated parent
    /// workspace, and it never writes into the unrecognized directory --
    /// including under this flag, which only widens the search
    #[arg(long, global = true)]
    pub skip_foreign_workspace: bool,

    /// Subcommand to execute
    #[command(subcommand)]
    pub command: Command,
}

/// Available commands
#[derive(Subcommand, Debug)]
pub enum Command {
    Init(InitOptions),

    /// Restore one named, verified checkpoint generation
    #[command(
        about = "Restore one named, verified checkpoint generation",
        long_about = "Restore one named immutable checkpoint generation as an explicit recovery operation.

The source must be a checkpoint-set directory containing current.json or
previous.json, or one of those pointer files directly. --generation must match
the selected pointer exactly. Before touching the target, bead-rs verifies the
pointer, content-addressed root, every sharded object, record counts, canonical
ordering, event continuity, and graph integrity. Bare forensic.jsonl files,
unverified artifacts, and checkpoint-archaeology views are refused.

The target is the current bead-rs workspace. A missing or uninitialized native
database is initialized by this command after source verification. A target
with semantic state is refused unless --allow-non-empty is supplied; that
override atomically replaces native semantic state while preserving unknown
tables. Every successful restore records the actor in a durable provenance
receipt and reports the selected generation, root hash, UUID, and exact issue,
event, and receipt counts.

EXAMPLES:
  bead restore --source .beads/checkpoint --generation gen-abc123 --actor admin
  bead restore --source /backups/current.json --generation gen-abc123 --actor admin
  bead restore --source /backups/checkpoint --generation gen-abc123 --actor admin --allow-non-empty
  bead restore --source /backups/checkpoint --generation gen-abc123 --actor admin --format json

This is the authoritative operator recovery command. `sync import-only` remains
the lower-level interchange and reconciliation primitive; doctor stays
read-only and never invokes restore automatically."
    )]
    Restore(RestoreOptions),

    Create(CreateOptions),

    List(ListOptions),

    Show(ShowOptions),

    /// Show only ready frontier issues (shortcut for `list --ready`)
    #[command(
        about = "Show only ready frontier issues",
        long_about = "Shortcut for `bead list --ready`: every flag behaves exactly as it
does on `list`, with --ready forced on.

EXAMPLES:
  bead ready                        # Same as: bead list --ready
  bead ready --json                 # Same as: bead list --ready --json
  bead ready --sort attempts --json # Same as: bead list --ready --sort attempts --json
  bead ready --count                # How many issues are ready right now"
    )]
    Ready(ReadyOptions),

    /// Search issues by text (shortcut for `list --all --search TEXT`)
    #[command(
        about = "Search issues by text",
        long_about = "Shortcut for `bead list --all --search TEXT`: case-insensitive match
against title, description, and notes, ignoring --limit so every match is
returned. Combines with --status, --assignee, and --ready exactly as
`list --search` does.

EXAMPLES:
  bead search \"flaky test\"                     # Same as: bead list --all --search 'flaky test'
  bead search outage --status open --json       # Narrow to open issues, JSON output
  bead search outage --ready                    # Only matches on the ready frontier"
    )]
    Search(SearchOptions),

    Update(UpdateOptions),

    Release(ReleaseOptions),

    Close(CloseOptions),

    Reopen(ReopenOptions),

    /// Manage bead comments
    #[command(
        subcommand,
        about = "Create, reply to, and resolve bead comments",
        long_about = "Create, reply to, and resolve comments on an issue (R010).

Comment bodies are immutable: no command edits or deletes a body, author,
creation time, or issue binding once written. Resolution state is the only
mutable comment column, and every committed write carries its audit event in
the same transaction. Comments on any issue in any status are allowed;
claim and lease state is never consulted.

Bodies reach the store either inline (--body TEXT) or through a file or
stdin (--body-file PATH, where - reads to EOF), mirroring `data set`. The
actor is resolved from --actor, then BEAD_ACTOR, then `system`.

  bead comment create    <ISSUE_ID> (--body TEXT|--body-file PATH)
  bead comment reply     <ISSUE_ID> --reply-to <COMMENT_ID> (--body TEXT|--body-file PATH)
  bead comment resolve   <ISSUE_ID> <COMMENT_ID>
  bead comment unresolve <ISSUE_ID> <COMMENT_ID>

Retrieval stays read-only through `list`/`show` with --comments
unresolved|all; mutation results never echo the body."
    )]
    Comment(CommentCommand),

    /// Resolve an execution attempt
    #[command(
        name = "resolve",
        about = "Record an execution attempt outcome atomically",
        long_about = "Resolve an execution attempt by recording its outcome and applying
a lifecycle transition in one atomic operation. This implements the
attempt-outcome-v1 specification with exactly-once semantics."
    )]
    Resolve(ResolveOptions),

    /// Destroy one scanner-selected historical secret and publish a clean generation
    #[command(
        name = "redact",
        about = "Redact one historical secret by scanner fingerprint",
        long_about = "Destroy exactly one sensitive byte range selected by a current secret-scanner fingerprint.

The command never accepts or prints the matched value. A new redaction requires
--finding, --actor, and --reason. Fingerprints from either live rows or retained
current/previous checkpoint issue records are accepted. The service derives the
live row from a checkpoint record and revalidates the fingerprint against those
live bytes under the maintenance and checkpoint-publication locks, replaces only
that range with the fixed bead-rs marker, records a nonsecret receipt, and
publishes a sanitized checkpoint generation set. Publication is mandatory even
when workspace automatic publication is disabled.

If publication fails after the SQLite redaction commits, no semantic mutation is
repeated. Resume the recorded receipt with `bead redact --resume RECEIPT_ID`.

Repeating --finding redacts several ranges in one atomic batch. --all-blocking
selects every current confirmed blocking finding (native rules, plus the
organization scanner when BEAD_ORG_SECRET_SCANNER names it; live and retained;
acknowledged ones included) and collapses overlapping matches to the one finding
that covers them, so one transaction and one sanitized publication remove every
copy. Overlaps that no single finding covers are refused without changes.

While recovery is quarantined, a selected retained finding that is already
absent from live state is resolved by replacing both retained generations
from the clean live store. --all-blocking also performs that sanitized reset
when no live blocking finding remains, including when retained-generation
coverage is incomplete. This reset is audited with the supplied actor and
reason; it does not create a byte-redaction receipt.

EXAMPLES:
  bead redact --all-blocking --actor operator --reason \"credential rotation\" --dry-run
  bead redact --all-blocking --actor operator --reason \"credential rotation\" --json
  bead doctor --scope secrets --format json
  bead redact --finding FINGERPRINT --actor operator --reason \"credential rotation\" --dry-run --json
  bead redact --finding FINGERPRINT --actor operator --reason \"credential rotation\" --json
  bead redact --resume RECEIPT_ID --json

EXIT CODES:
  0  redaction and sanitized publication completed, or dry-run succeeded
  1  internal failure
  2  invalid request, actor, reason, fingerprint, or option combination
  3  finding or receipt not found
  4  stale target or semantic conflict
  6  redaction committed but sanitized publication did not complete;
     resume with the receipt ID named on stderr"
    )]
    Redact(RedactOptions),

    Claim(ClaimOptions),

    /// Manage labels
    #[command(
        subcommand,
        long_about = "Add or remove labels on an issue.

Labels are free-form, case-sensitive strings used for categorization. Both
operations are idempotent, so they are safe to run repeatedly.

  bead label add <ID> --label <LABEL>
  bead label remove <ID> --label <LABEL>"
    )]
    Label(LabelCommand),

    /// Manage workspace-local resource declarations
    #[command(
        subcommand,
        long_about = "Declare local resource keys for atomic claim exclusion.

Resource locks are scheduling exclusions inside this one native workspace. They
are not distributed locks and do not coordinate different stores.

  bead resource add <ID> --key <KEY>
  bead resource remove <ID> --key <KEY>
  bead resource list <ID>"
    )]
    Resource(ResourceCommand),

    /// Manage dependencies
    #[command(
        subcommand,
        long_about = "Add or remove dependency edges between issues.

An edge is written blocked-first: `bead dep add <BLOCKED> <BLOCKER>` means
BLOCKER must close before BLOCKED can become ready. `blocks` edges affect the
ready frontier and may not form cycles; `relates_to` and `verifies` edges are
informational only and may.

  bead dep add <BLOCKED> <BLOCKER> [--kind blocks|relates_to|verifies]
  bead dep remove <BLOCKED> <BLOCKER> [--kind KIND]
  bead dep list <ID> [--json]"
    )]
    Dep(DepCommand),

    /// Manage external references
    #[command(
        subcommand,
        long_about = "Attach namespaced (namespace, key, value) references to issues.

References link a bead to an identifier in another system -- a tracker ticket, a
commit, a pull request -- without resolving anything over the network. `ref find`
locates every issue carrying a given value, which supports cross-tool dedup.

  bead ref add --id <ID> --namespace <NS> --key <KEY> --value <VALUE>
  bead ref remove --id <ID> --namespace <NS> --key <KEY>
  bead ref list --id <ID>
  bead ref find --namespace <NS> --value <VALUE>"
    )]
    Ref(RefCommand),

    /// Materialize a bulk transaction manifest
    #[command(
        subcommand,
        long_about = "Apply a versioned JSON manifest of existing command primitives
as one all-or-none transaction (R033).

A manifest composes creates, updates, label and dependency mutations, and
closes into a single atomic unit: every operation is exactly one existing
command's semantics, applied in array order inside one SQLite transaction,
publishing at most one checkpoint generation for the whole manifest instead
of one per command. Newly created beads are named with a `local_id` other
operations reference as `$name`.

  bead manifest dry-run --input plan.json     # report the semantic delta, mutate nothing
  bead manifest commit  --input plan.json     # apply everything or nothing
  bead manifest commit  --input plan.json --format json   # machine-readable result map

Version 1 refuses any semantics a single existing command does not already
have: no control flow, no query-scoped mutation, no new field semantics.
Schema and rules: research/specs/bulk-manifests-v1.md."
    )]
    Manifest(ManifestCommand),

    /// Synchronize checkpoint operations
    #[command(
        subcommand,
        long_about = "Publish and ingest the durable checkpoint.

SQLite holds live state and is not committed; the checkpoint under
.beads/checkpoint/ is what Git tracks. Every successful mutation publishes
it automatically after its transaction commits, so it stays current without
a remembered command.

  bead sync flush-only                                 # idempotent check: database -> checkpoint
  bead sync import-only --input <PATH> --restore-into-empty --actor <WHO>
  bead sync import-only --input <PATH> --merge --actor <WHO>

For disaster recovery use `bead restore --source <CHECKPOINT-SET> --generation
<GENERATION> --actor <WHO>`. `sync import-only` remains the lower-level
interchange and reconciliation primitive.

LAYOUT (checkpoint-set-v2):
  Adaptive mode (the default) publishes the set-v2 layout for every
  workspace. The first set-v2 publication of an existing monolithic or
  sharded-v1 workspace is a one-time full rewrite: every live record
  becomes shard content, every event becomes segment or tail content, and
  the cost is proportional to store size. `bead sync status` reports the
  pending upgrade before it happens. The rewrite is crash-safe -- the set/
  tree is written and verified before the pointer swap -- and the old
  generation remains restorable via previous.json until the next
  publication reaps it."
    )]
    Sync(SyncCommand),

    /// Inspect or retire local attempt output
    #[command(
        subcommand,
        about = "Inspect or retire local attempt output",
        long_about = "Maintain local output under .beads/traces without changing the native store or checkpoint. Trace history, metadata, recovery patches, and recent output are retained. Run `bead trace prune --dry-run --json` to preview a workspace before pruning."
    )]
    Trace(TraceCommand),

    Doctor(DoctorOptions),

    /// Inspect native workspaces below a filesystem root without changing them
    #[command(
        subcommand,
        about = "Inspect native workspaces below a root",
        long_about = "Discover every native workspace below a filesystem root and compose read-only views. Copies are grouped by workspace UUID and excluded from totals unless --include-copies is passed. No store, checkpoint, or lock is changed."
    )]
    Fleet(FleetCommand),

    Capabilities(CapabilitiesOptions),

    #[command(
        subcommand,
        about = "Inspect public schemas",
        long_about = "Inspect the immutable public document-schema catalog.\n\nThe catalog is workspace-independent and is the same typed registry returned by `bead capabilities`."
    )]
    Schema(SchemaCommand),

    Query(QueryOptions),

    Changes(ChangesOptions),

    History(HistoryOptions),

    Why(WhyOptions),

    /// Analyze bead exclusion from ready frontier
    #[command(
        about = "Analyze why beads are excluded from the ready frontier",
        long_about = "Analyze beads and determine why they are excluded from the ready frontier.
Runs the exact same filtering logic as 'bead list --ready' and provides detailed
per-bead breakdown of which exclusion rules matched and why.

This helps diagnose 'starvation' situations where open beads exist but the ready
frontier is empty, indicating that all open beads are excluded by one or more rules.

EXCLUSION RULES (evaluated in order):
  1. Status filter: must be 'open' (excludes: in_progress, deferred, closed)
  2. Assignee filter: must be unassigned (excludes: beads with assignee)
  3. Manual block: must not be manually blocked (excludes: manual_blocked = 1)
  4. Dependencies: must have no unclosed blocking dependencies
  5. Resource locks: must have no conflicts with held locks by other active issues

EXAMPLES:
  bead analyze-exclusion                         # Analyze all open beads
  bead analyze-exclusion --json                 # Machine-readable JSON output
  bead analyze-exclusion --attach tunnel-abc123  # Attach analysis as bead comment
  bead analyze-exclusion --limit 50              # Analyze first 50 open beads

The command also reports:
  - Total open beads vs. ready frontier size
  - Per-rule exclusion counts
  - 'Open but invisible' beads (excluded open beads)

This is useful for automated monitoring: run this when 'bead list --ready' returns
empty but open beads exist, and attach the output to a diagnostic bead."
    )]
    AnalyzeExclusion(AnalyzeExclusionOptions),

    /// Report ready prerequisites that delay urgent open P0 beads
    #[command(
        about = "Report priority inversions on the ready frontier",
        long_about = "Report ready prerequisites whose declared priority is numerically higher
(worse) than the open P0 beads they actively block.

The ready frontier orders lower-priority work behind any equal-or-better
bead, so a claimable prerequisite that carries a worse priority than the
urgent bead waiting on it inverts the intent of the urgent bead's priority:
the P0 work waits even though its blocker could be claimed right now.

For each such prerequisite the report shows it once with its declared
priority, every affected open P0 dependent, and the complete active
blocking path each dependent waits through. Only active 'blocks' edges are
traversed: closed prerequisites, inactive conditional edges, and
informational edges (relates_to, verifies) never appear.

The report is read-only and deterministic: identical store state always
produces identical output, and no priority is ever changed. Reprioritizing
the offending prerequisite stays with the operator.

EXAMPLES:
  bead analyze-priority-inversions          # Human-readable report
  bead analyze-priority-inversions --json   # Machine-readable JSON output

An empty report means no ready prerequisite delays an open P0 bead."
    )]
    AnalyzePriorityInversions(AnalyzePriorityInversionsOptions),

    Compare(CompareOptions),

    /// Manage structured bead data
    #[command(
        subcommand,
        long_about = "Attach schema-governed JSON documents to an issue.

Each document lives under a namespace and declares an immutable schema
reference, which lets consumers negotiate on content they understand while
unknown namespaces are preserved untouched through interchange.

  bead data set --id <ID> --namespace <NS> --schema-ref <REF> --value <JSON>
  bead data get --id <ID> --namespace <NS>
  bead data list --id <ID>
  bead data remove --id <ID> --namespace <NS>"
    )]
    Data(DataCommand),

    /// Manage recurrence templates
    #[command(
        subcommand,
        long_about = "Define templates that mint repeat issues on demand.

bead-rs never creates occurrences on a schedule of its own. An external
scheduler calls `recurrence materialize` when it wants the next one, and each
occurrence records its series reference and sequence number.

  bead recurrence create --id <ID> --title <T> --base-title-template <T {n}>
  bead recurrence materialize --id <ID> [--actor <WHO>]
  bead recurrence list | show --id <ID> | history --id <ID> | delete --id <ID>"
    )]
    Recurrence(RecurrenceCommand),

    /// Watch for and automatically release stale bead claims
    #[command(
        about = "Monitor bead claim duration and auto-release stuck claims",
        long_about = "Watchdog monitors in_progress beads and automatically releases those that appear stuck.

A bead is considered stuck if:
  - It has been in_progress for longer than the threshold (default: 4 hours)
  - The assigned worker process is no longer running

The watchdog uses claim age and lease state to find stale work. Claimed issues
remain fenced, even with --force; an operator must use release --override-claim
REASON --actor WHO to recover a claim whose credential is unavailable.

This prevents starvation where a crashed or hung worker holds beads indefinitely.

EXAMPLES:
  bead watchdog --dry-run                                 # Report what would happen
  bead watchdog --threshold 8h                            # Use 8-hour threshold
  bead watchdog --threshold 2h --force                     # Release beads stale >2h
  bead watchdog --json                                     # Machine-readable output

The watchdog is designed to run as a periodic systemd service (bead-watchdog.timer)
but can also be run manually for ad-hoc cleanup."
    )]
    Watchdog(WatchdogOptions),

    /// Validate workspace policy and scheduling configuration
    #[command(
        subcommand,
        long_about = "Lint scheduling and retention configuration.

Policy lint is advisory only: it reports contradictory, unreachable, redundant,
or ineffective settings and never changes whether a bead is claimable.

  bead policy check [--format text|json]"
    )]
    Policy(PolicyCommand),
}

/// Local runtime trace maintenance. Traces are outside the native store and checkpoint.
#[derive(Subcommand, Debug)]
pub enum TraceCommand {
    /// Prune completed attempt output by age, per-bead count, and optional byte budget
    #[command(
        about = "Prune completed attempt output",
        long_about = "Remove eligible old prompt, stdout, stderr, and trace payload files from a native workspace. By default, keep 30 days of output and the three newest completed attempts per bead. An optional --max-bytes trims more aged output toward a byte target; the summary reports when protected output keeps that target unmet. History, metadata, recovery patches, and the SQLite store and checkpoint are preserved. The command records local audit lines for removals.\n\nEXAMPLES:\n  bead trace prune --dry-run --json\n  bead trace prune --keep-days 14 --keep-per-bead 2 --max-bytes 1073741824 --json"
    )]
    Prune(TracePruneOptions),
}

#[derive(Args, Debug)]
pub struct TracePruneOptions {
    /// Keep attempt output completed in the last N days (default: 30)
    #[arg(long, default_value_t = 30)]
    pub keep_days: u64,

    /// Keep the N newest attempts per bead unless a byte budget needs older output (default: 3)
    #[arg(long, default_value_t = 3)]
    pub keep_per_bead: usize,

    /// Also trim older completed output toward this trace byte budget
    #[arg(long)]
    pub max_bytes: Option<u64>,

    /// Show the proposed removals without changing files
    #[arg(long)]
    pub dry_run: bool,

    /// Render a JSON summary
    #[arg(long)]
    pub json: bool,
}

/// Read-only views composed from all bead-rs workspaces under a root.
#[derive(Subcommand, Debug)]
pub enum FleetCommand {
    /// Counts, ready frontier size, and stale in-progress issues
    #[command(
        about = "Show fleet status counts",
        long_about = "Show per-workspace status counts, ready frontier sizes, stale in-progress counts, and aggregate totals. Discovery reports copied and skipped stores separately."
    )]
    Status(FleetViewOptions),
    /// List issues in each workspace's ready frontier
    #[command(
        about = "List ready issues across workspaces",
        long_about = "List ready issues with their workspace path and UUID. Copied workspaces are excluded unless --include-copies is passed."
    )]
    Ready(FleetViewOptions),
    /// Search issue text across workspaces
    #[command(
        about = "Search issue text across workspaces",
        long_about = "Search titles, descriptions, and notes with case-insensitive literal matching, returning each match with its workspace path and UUID."
    )]
    Search(FleetSearchOptions),
    /// Run read-only store diagnostics across workspaces
    #[command(
        about = "Check stores without repair",
        long_about = "Check native schema shape, format identity, and SQLite quick_check in each workspace. This command never repairs or writes to a store."
    )]
    Doctor(FleetViewOptions),
}

/// Options shared by every fleet view.
#[derive(Args, Debug)]
pub struct FleetViewOptions {
    /// Directory to scan (defaults to HOME)
    #[arg(long, value_name = "PATH")]
    pub root: Option<std::path::PathBuf>,

    /// Maximum number of directory edges below the root to inspect
    #[arg(long, default_value_t = 3, value_name = "N")]
    pub max_depth: usize,

    /// Include copied workspaces in totals and results
    #[arg(long)]
    pub include_copies: bool,

    /// Render one path-ordered JSON document
    #[arg(long)]
    pub json: bool,
}

/// Arguments for fleet-wide text search.
#[derive(Args, Debug)]
pub struct FleetSearchOptions {
    /// Non-empty text to search in titles, descriptions, and notes
    pub text: String,

    #[command(flatten)]
    pub view: FleetViewOptions,
}

/// Options for workspace initialization
#[derive(Parser, Debug)]
#[command(
    about = "Initialize a new workspace",
    long_about = "Initialize a new bead workspace in the current directory.

Creates a .beads directory with SQLite database and configuration.
Repeated initialization with the same prefix is safe and deterministic.
The workspace prefix is used as the default prefix for generated bead IDs.

EXAMPLES:
  bead init                          # Use default prefix 'bead'
  bead init --prefix myteam          # Use custom prefix 'myteam'
  bead init --prefix taskforce       # Use custom prefix 'taskforce'
  bead init --nested --prefix sub    # Separate workspace below an enclosing one

The workspace must be initialized before creating or managing issues.
Once initialized, all bead commands will operate on this workspace."
)]
pub struct InitOptions {
    /// Custom prefix for bead IDs (default: bead)
    #[arg(long, default_value = "bead")]
    pub prefix: String,

    /// Create a separate workspace in the current directory even when
    /// discovery finds an enclosing bead workspace above it. Without this
    /// flag, init below an existing workspace fails closed instead of
    /// silently adopting the ancestor.
    #[arg(long)]
    pub nested: bool,
}

/// Options for explicit verified restore (R036)
#[derive(Parser, Debug)]
pub struct RestoreOptions {
    /// Checkpoint-set directory or current.json/previous.json pointer
    #[arg(long, alias = "input", value_name = "PATH")]
    pub source: String,

    /// Exact generation ID recorded by the selected immutable pointer
    #[arg(long, value_name = "GENERATION")]
    pub generation: String,

    /// Actor responsible for this recovery operation
    #[arg(long, value_name = "ACTOR")]
    pub actor: String,

    /// Atomically replace native semantic state when the target is non-empty
    #[arg(long, alias = "force", alias = "force-non-empty")]
    pub allow_non_empty: bool,

    /// Prefix used only when this command initializes a workspace with no config
    #[arg(long, default_value = "bead")]
    pub prefix: String,

    /// Output format: text or json
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

/// Options for creating a new issue
#[derive(Parser, Debug)]
#[command(
    about = "Create a new issue",
    long_about = "Create a new issue in the workspace.

Creates a new issue with the specified title and optional metadata.
The issue ID is automatically generated and printed on success. Plain output
prints the new ID; --json prints the created issue document.

IDEMPOTENT CREATION:
  --unique-ref NAMESPACE:KEY atomically binds a stable external identity.
  A repeated create returns `EXISTING ID`; a repeated create whose binding
  points to a closed issue returns `EXISTING_CLOSED ID` so callers can stop
  retrying finished work.

PRIORITIES:
  0 = urgent (immediate incident, safety, or release-blocking)
  1 = critical (essential work preceding ordinary delivery)
  2 = high (important planned work, default)
  3 = normal (ordinary work with no elevated urgency)
  4 = aspirational/backlog (speculative or low-urgency work)

EXAMPLES:
  bead create --title \"Fix authentication bug\" --priority 0
  bead create --title \"Add agent-readable task\" --json
  bead create --title \"Update documentation\" --priority 2 --label docs
  bead create --title \"Build image\" --resource-key docker:daemon --resource-key gpu:0
  bead create --title \"Materialize tracker work\" --unique-ref github:issue-123
  bead create --title \"Add search feature\" --assignee alice --label feature --label backend
  bead create --title \"Code review PR-123\" --description \"Review changes for user auth\"
  bead create --title \"Long report\" --description-file report.txt
  bead create --title \"From stdin\" --description-file -

ISSUE TYPES:
  Common types include: task, bug, feature, improvement, documentation
  Custom types can be specified as needed (no validation is performed).

RESOURCE KEYS:
  --resource-key declares a normalized, case-sensitive key used only for
  scheduling exclusion inside this native workspace. It is not a distributed
  lock. Claims acquire every declared key atomically; release, close, and
  expired leases return keys. Use `bead resource add|remove|list` after create.

PLANNING DEPENDENT WORK:
  A bare `bead create` is claimable the instant it commits. If the new issue
  is meant to wait on other work, declare that in the same transaction --
  never in a second command. `--depends-on BLOCKER` validates and attaches a
  `blocks` edge inside the create transaction itself, so a missing blocker,
  a self-edge, or a cycle rolls the whole create back and the issue never
  becomes visible without its graph. Repeat the flag for several blockers.

  For a whole planned graph (beads that reference each other, labels,
  resource keys, staging assignments), use one manifest instead:

    bead manifest commit --input plan.json

  `bead manifest dry-run` reports the same delta without mutating anything.
  Composing `create` and `dep` as two separate commands re-opens the window
  this flag exists to close: a worker can claim the new bead in the seconds
  between them."
)]
pub struct CreateOptions {
    /// Issue title (required)
    #[arg(long, allow_hyphen_values = true)]
    pub title: String,

    /// Issue description (optional, defaults to empty)
    #[arg(long, allow_hyphen_values = true)]
    pub description: Option<String>,

    /// Read the issue description from a UTF-8 file, or stdin with -
    #[arg(long = "description-file", value_name = "PATH")]
    pub description_file: Option<std::path::PathBuf>,

    /// Issue priority (0-4, default: 2)
    #[arg(long, default_value = "2")]
    pub priority: i64,

    /// Issue type (default: task)
    #[arg(long)]
    pub issue_type: Option<String>,

    /// Assignee (optional)
    #[arg(long)]
    pub assignee: Option<String>,

    /// Output the created issue as one JSON object
    #[arg(long)]
    pub json: bool,

    /// Labels to add (can be specified multiple times)
    #[arg(long)]
    pub label: Vec<String>,

    /// Workspace-local resource key (can be specified multiple times)
    #[arg(long = "resource-key")]
    pub resource_keys: Vec<String>,

    /// Existing issue that must close before this one is claimable (can be
    /// specified multiple times). Validated and attached inside the create
    /// transaction: a blocker that does not exist, a self-edge, or a cycle
    /// aborts the create, leaving no issue and no edge. Applied only when a
    /// new issue is created -- a --unique-ref replay of an existing bead
    /// never mutates that bead's graph.
    #[arg(long = "depends-on", value_name = "BLOCKER")]
    pub depends_on: Vec<String>,

    /// Idempotency binding in NAMESPACE:KEY form
    #[arg(long = "unique-ref")]
    pub unique_ref: Option<String>,

    // Hidden flags for R037 near-miss detection
    /// Near-miss trap: create has no --status; a new issue starts open.
    /// Set a status after creation with 'bead update <id> --status'.
    #[arg(long, hide = true)]
    pub status: Option<String>,

    /// Near-miss trap: create has no --notes; supply notes later with
    /// 'bead update <id> --notes'.
    #[arg(long, hide = true)]
    pub notes: Option<String>,
}

/// Options for listing issues
#[derive(Parser, Debug)]
#[command(
    about = "List issues",
    long_about = "List issues with optional filtering and comment projection.

Supports filtering by status, assignee, ready frontier, and manual block. Uses claim
ordering (priority ASC, created_at ASC, id ASC) for deterministic results by
default. Ready frontier uses the same ordering as 'bead claim' but is read-only
and does not reserve work. With '--ready --sort attempts', consecutive failures
order beads within each priority tier before the FIFO tie-breakers.

EXAMPLES:
  bead list --json --limit 10                      # First 10 issues as one JSON array
  bead list --jsonl --limit 10                     # First 10 issues as JSON objects per line
  bead list --status open --assignee alice        # Open issues assigned to alice
  bead list --ready --limit 5                      # Next 5 ready candidates
  bead list --ready --sort attempts --limit 5      # Prefer fresh work within priority
  bead list --blocked                               # Manually blocked open issues
  bead list --comments unresolved --json --limit 20  # Issues with unresolved comments
  bead list --all --search TEXT                    # Full-text search (= 'bead search TEXT')
  bead list --ready --count                        # How many issues are ready
  bead ready                                        # Shortcut for 'bead list --ready'
  bead search TEXT                                  # Shortcut for 'bead list --all --search TEXT'

FILTERS:
  --status VALUE    Filter by base status: open, in_progress, deferred, closed
                    (Special case: 'blocked' is an alias for --blocked)
  --assignee NAME   Filter by assignee (exact match)
  --ready           Show only ready frontier issues (open, unassigned, not blocked)
  --sort attempts   Within each priority, show fewer consecutive failures first
  --blocked         Show only manually blocked open issues
  --limit N         Maximum results (0-999999, default: 100)
  --all             Ignore --limit and return every matching issue
  --search TEXT     Case-insensitive match against title, description, notes
  --count           Print only the number of matching issues

COMMENT PROJECTION:
  --comments none         Show only counts and resolution metadata (default)
  --comments unresolved   Include bodies for unresolved comments only
  --comments all          Include all comment bodies in canonical order

FIELD PROJECTION:
  --fields a,b,c          Emit only the named cli_issue document members (per
                          record for list) in text, --json, and --jsonl
                          output. Unknown names exit 2 naming the valid set;
                          the set is published by the field guide:
                            bead schema explain urn:bead-rs:schema:issue:native-v1
                          Without --fields every member is emitted.

NOTES PROJECTION:
  Appended history belongs in comments (R010), not notes: JSON consumers
  re-read notes in full, so keep notes bounded context.
  --notes auto            Default. --json/--jsonl keep the full notes member
                          (unchanged NEEDLE contract); text views print the
                          last 2000 characters preceded by an omission line
  --notes none            Omit the notes member entirely
  --notes tail:N          Last N characters of notes
  --notes all             The full notes member

OUTPUT:
  Without --json: human-readable table format
  With --json: one compact JSON array, including when empty
  With --jsonl: one compact JSON object per line; empty results write no bytes
  --json and --jsonl cannot be combined
  JSON output includes: id, title, priority, status, manual_blocked, effective_status,
  assignee, dependencies, created_at, updated_at, closed_at, closed_by,
  close_reason, and labels based on comment projection. Close-record members
  are always present and null until the issue has a current close.
  --count overrides every other output mode: plain text prints an integer,
  --json/--jsonl print one object: {\"count\": N}."
)]
pub struct ListOptions {
    /// Output one JSON array
    #[arg(long)]
    pub json: bool,

    /// Output one JSON object per line (empty results write no bytes)
    #[arg(long)]
    pub jsonl: bool,

    /// Filter by status
    #[arg(long)]
    pub status: Option<String>,

    /// Filter by assignee
    #[arg(long)]
    pub assignee: Option<String>,

    /// Show only ready frontier issues
    #[arg(long)]
    pub ready: bool,

    /// Ready-frontier ordering: attempts prefers fewer consecutive failures
    /// within each priority tier, then retains the FIFO tie-breakers
    #[arg(
        long,
        value_name = "ORDER",
        value_parser = ["attempts"],
        requires = "ready"
    )]
    pub sort: Option<String>,

    /// Show only manually blocked open issues
    #[arg(long)]
    pub blocked: bool,

    /// Comment projection: none, unresolved, or all (default: none)
    #[arg(long, default_value = "none")]
    pub comments: String,

    /// Comma-separated projection of cli_issue document members
    /// (FIELD PROJECTION); without it every member is emitted
    #[arg(long, value_name = "FIELDS")]
    pub fields: Option<String>,

    /// Notes projection: auto, none, tail:N, or all (default: auto)
    #[arg(long, value_name = "MODE", default_value = "auto")]
    pub notes: String,

    /// Maximum number of issues to return (0-999999)
    #[arg(long, default_value = "100")]
    pub limit: i64,

    /// Ignore --limit and return every matching issue
    #[arg(long)]
    pub all: bool,

    /// Case-insensitive text search across title, description, and notes
    #[arg(long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Print only the number of matching issues (ignores --limit/--all)
    #[arg(long)]
    pub count: bool,

    /// Show diagnostic information about filtering (SQL query, counts, exclusion reasons)
    #[arg(long)]
    pub verbose: bool,
}

/// Options for showing a single issue
#[derive(Parser, Debug)]
#[command(
    about = "Show a single issue",
    long_about = "Display detailed information about a single issue.

Shows complete issue details including dependencies, labels, and optionally
comments. JSON output is one issue object.

EXAMPLES:
  bead show bead-123abc456789def                    # Human-readable output
  bead show ID --json                                # One issue object as JSON
  bead show ID --comments unresolved                 # With unresolved comments
  bead show ID --comments all --json                 # Full issue with all comments

OUTPUT FORMAT:
  Without --json: Human-readable detailed view
  With --json: One JSON object for the issue

COMMENT PROJECTION:
  --comments none         Show only counts and resolution metadata (default)
  --comments unresolved   Include bodies for unresolved comments only
  --comments all          Include all comment bodies in canonical order

FIELD PROJECTION:
  --fields a,b,c          Emit only the named cli_issue document members (per
                          record for list) in text, --json, and --jsonl
                          output. Unknown names exit 2 naming the valid set;
                          the set is published by the field guide:
                            bead schema explain urn:bead-rs:schema:issue:native-v1
                          Without --fields every member is emitted.

NOTES PROJECTION:
  Appended history belongs in comments (R010), not notes: JSON consumers
  re-read notes in full, so keep notes bounded context.
  --notes auto            Default. --json/--jsonl keep the full notes member
                          (unchanged NEEDLE contract); text views print the
                          last 2000 characters preceded by an omission line
  --notes none            Omit the notes member entirely
  --notes tail:N          Last N characters of notes
  --notes all             The full notes member

ISSUE DETAILS INCLUDE:
  - Basic fields: id, title, description, priority, status
  - Assignment: assignee (if any)
  - Manual block: manual_blocked flag (true when explicitly blocked)
  - Effective status: effective_status (shows 'blocked' when manual_blocked is true)
  - Timestamps: created_at, updated_at, closed_at (if closed)
  - Close record: closed_by and close_reason (when closed)
  - Dependencies: blocked_by (blocking issues), blocking (issues this blocks)
  - Labels: all assigned labels
  - Comments: based on --comments projection
  - Metadata: issue_type, close_reason (if closed)"
)]
pub struct ShowOptions {
    /// Issue ID
    pub id: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,

    /// Comment projection: none, unresolved, or all (default: none)
    #[arg(long, default_value = "none")]
    pub comments: String,

    /// Comma-separated projection of cli_issue document members
    /// (FIELD PROJECTION); without it every member is emitted
    #[arg(long, value_name = "FIELDS")]
    pub fields: Option<String>,

    /// Notes projection: auto, none, tail:N, or all (default: auto)
    #[arg(long, value_name = "MODE", default_value = "auto")]
    pub notes: String,
}

/// Options for `bead ready` (shortcut for `bead list --ready`)
#[derive(Parser, Debug)]
pub struct ReadyOptions {
    /// Output one JSON array
    #[arg(long)]
    pub json: bool,

    /// Output one JSON object per line (empty results write no bytes)
    #[arg(long)]
    pub jsonl: bool,

    /// Filter by assignee
    #[arg(long)]
    pub assignee: Option<String>,

    /// Ready-frontier ordering: attempts prefers fewer consecutive failures
    /// within each priority tier, then retains the FIFO tie-breakers
    #[arg(long, value_name = "ORDER", value_parser = ["attempts"])]
    pub sort: Option<String>,

    /// Comment projection: none, unresolved, or all (default: none)
    #[arg(long, default_value = "none")]
    pub comments: String,

    /// Comma-separated projection of cli_issue document members
    /// (FIELD PROJECTION); without it every member is emitted
    #[arg(long, value_name = "FIELDS")]
    pub fields: Option<String>,

    /// Notes projection: auto, none, tail:N, or all (default: auto)
    #[arg(long, value_name = "MODE", default_value = "auto")]
    pub notes: String,

    /// Maximum number of issues to return (0-999999)
    #[arg(long, default_value = "100")]
    pub limit: i64,

    /// Ignore --limit and return every ready issue
    #[arg(long)]
    pub all: bool,

    /// Print only the number of ready issues (ignores --limit/--all)
    #[arg(long)]
    pub count: bool,

    /// Show diagnostic information about filtering (SQL query, counts, exclusion reasons)
    #[arg(long)]
    pub verbose: bool,
}

/// Options for `bead search` (shortcut for `bead list --all --search TEXT`)
#[derive(Parser, Debug)]
pub struct SearchOptions {
    /// Text to match case-insensitively against title, description, and notes
    pub text: String,

    /// Output one JSON array
    #[arg(long)]
    pub json: bool,

    /// Output one JSON object per line (empty results write no bytes)
    #[arg(long)]
    pub jsonl: bool,

    /// Filter by status
    #[arg(long)]
    pub status: Option<String>,

    /// Filter by assignee
    #[arg(long)]
    pub assignee: Option<String>,

    /// Narrow the search to the ready frontier
    #[arg(long)]
    pub ready: bool,

    /// Show only manually blocked open issues
    #[arg(long)]
    pub blocked: bool,

    /// Comment projection: none, unresolved, or all (default: none)
    #[arg(long, default_value = "none")]
    pub comments: String,

    /// Comma-separated projection of cli_issue document members
    /// (FIELD PROJECTION); without it every member is emitted
    #[arg(long, value_name = "FIELDS")]
    pub fields: Option<String>,

    /// Notes projection: auto, none, tail:N, or all (default: auto)
    #[arg(long, value_name = "MODE", default_value = "auto")]
    pub notes: String,

    /// Maximum number of issues to return (0-999999)
    #[arg(long, default_value = "100")]
    pub limit: i64,

    /// Print only the number of matching issues (ignores --limit)
    #[arg(long)]
    pub count: bool,

    /// Show diagnostic information about filtering (SQL query, counts, exclusion reasons)
    #[arg(long)]
    pub verbose: bool,
}

/// Options for claiming an issue
#[derive(Parser, Debug)]
#[command(
    about = "Claim an issue from the ready frontier",
    long_about = "Atomically claim and assign one issue from the ready frontier.

Claim performs server-side selection from ready issues (open, unassigned,
not manually blocked, no unfinished blockers) using fifo-v1 policy:
priority ASC, created_at ASC, id ASC. A workspace may set
'{\"claim\":{\"sort\":\"attempts\"}}' in .beads/config.json to prefer fewer
consecutive failures within each priority tier before the FIFO tie-breakers.

Selection and assignment occur in one atomic transaction. With no eligible
issues, returns exit code 0 and an empty result ({} in JSON mode).

Twenty competing claimants must never receive the same successful issue ID.

EXAMPLES:
  bead claim --assignee alice --json          # Claim with JSON output
  bead claim bead-a1b2c3d4 --assignee alice    # Claim exactly this ready issue
  bead claim --assignee 'Team Backend'        # Claim with team assignee
  bead claim --assignee worker-1              # Claim for automated worker

READY FRONTIER:
  Issues are ready when: base status is open, no assignee, not manually blocked,
  and no unfinished 'blocks' dependency edges exist.

  Use 'bead list --ready --json --limit N' to inspect ready candidates without
  reserving them. List uses the same ordering as claim but is read-only.

LEASED CLAIMS:
  --lease-ttl SECONDS enables opt-in leased claims with fencing tokens.
  Leased claims expire after the specified seconds, preventing stale workers
  from mutating work after expiry. Each lease has a monotonically increasing
  fencing token for safe recovery from crashed or disconnected agents.

  --renew-lease renews an existing lease instead of claiming new work.
  This requires the issue to already have an active lease for the assignee.

  --fencing-token explicitly specifies a fencing token for advanced use cases.
  Normally fencing tokens are auto-generated and incremented on each claim/renewal.

  Standard non-leased claims remain the default and maintain backward compatibility.
  Leased claims add safety for distributed fleets and crash recovery scenarios.

RESOURCE LOCKS:
  A claim acquires every declared key as one workspace-local set. A ready issue
  needing a held key is skipped; `--why` and `bead why --json` report reason code
  `resource_conflict`. This has no effect outside this native store and is not a
  distributed lock.

SINGLE-CLAIM GUARD:
  --single-claim refuses the claim when this assignee already holds an
  in_progress issue in this workspace. The refusal fails with exit code 4
  and the machine-readable reason code 'assignee_has_active_claim', naming
  the blocking issue ID. Without the flag, an assignee may hold any number
  of simultaneous claims (default unchanged).

  The guard checks this workspace's own store only, inside the same atomic
  transaction as selection and assignment. It bounds claim accumulation
  (one in_progress issue per assignee per workspace); it does not detect or
  reap stale claims -- combine with --lease-ttl to bound how long a stale
  claim can persist.

  Lease renewal (--renew-lease) is not guarded: it operates on an issue the
  assignee already holds. Assigning via 'bead update --assignee' is also
  unaffected.

CLAIM SEMANTICS:
  - Atomic: selection, assignment, and audit record are one transaction
  - Deterministic: same state always produces same result (fifo-v1)
  - Safe: concurrent claimants never receive duplicate successful IDs
  - Empty queue: returns {} with exit 0, not an error

LEASE EXPIRY:
  Once a lease expires, the assignee cannot update, release, or close the issue
  until the lease is renewed or a new claim is made. This prevents stale workers
  from corrupting work that has been reassigned to other agents."
)]
pub struct ClaimOptions {
    /// Claim this named ready issue instead of selecting from the frontier
    #[arg(value_name = "ID")]
    pub id: Option<String>,

    /// Assignee name (required)
    #[arg(long)]
    pub assignee: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,

    /// Explain the claim decision with a machine-readable trace
    #[arg(long)]
    pub why: bool,

    /// Scheduling policy for claim selection (fifo-v1, aging-v1, impact-v1, rotation-v1, balanced-v1)
    #[arg(long, default_value = "fifo-v1")]
    pub policy: String,

    /// Request a leased claim with time-to-live in seconds (optional)
    #[arg(long)]
    pub lease_ttl: Option<u64>,

    /// Renew an existing lease instead of claiming new work
    #[arg(long)]
    pub renew_lease: bool,

    /// Explicit fencing token for lease validation (advanced usage)
    #[arg(long)]
    pub fencing_token: Option<i64>,

    /// Refuse the claim if this assignee already holds an in_progress issue
    /// in this workspace (opt-in guard; fails with reason code
    /// assignee_has_active_claim and exit code 4)
    #[arg(long)]
    pub single_claim: bool,
}

/// Options for updating an issue
#[derive(Parser, Debug)]
#[command(
    about = "Update an issue",
    long_about = "Update issue fields atomically.

Updates one or more issue fields in a single atomic transaction.
All validations and mutations occur together; any failure leaves the
issue unchanged. Changing status to 'closed' requires the 'close' command
instead. Use 'reopen' to transition from closed to open.

EXAMPLES:
  bead update ID --status in_progress                # Start working on an issue
  bead update ID --assignee alice                    # Assign to alice
  bead update ID --notes \"Investigated root cause\"   # Add investigation notes
  bead update ID --append-notes \"Second investigation pass\"
  bead update ID --notes-file investigation.txt
  cat investigation.txt | bead update ID --notes-file -
  bead update ID --clear-assignee                    # Clear assignment (open only)
  bead update ID --status in_progress --if-revision 3 # With revision guard

STATUS TRANSITIONS:
  Valid transitions depend on the current base status:
  - open can transition to: in_progress, deferred
  - in_progress can transition to: open, deferred, closed (via 'close' command)
  - deferred can transition to: open, closed (via 'close' command)
  - closed can only transition to: open (via 'reopen' command)

FIELDS THIS COMMAND DOES NOT CHANGE:
  Title, description, priority, issue type, and labels are not editable here.
  Set them at creation time with 'bead create', and use 'bead label add' or
  'bead label remove' for labels. Passing --priority or --title is a usage error.

ASSIGNMENT:
  --assignee and --clear-assignee are mutually exclusive.
  --clear-assignee only works for open assigned issues.
  For in_progress issues, use 'bead release' to return to open/unassigned.

BLOCKED STATUS:
  Setting --status blocked sets manual_blocked=true and retains base status.
  Setting --status open clears manual blocking and sets base status to open.
  Closed issues cannot use --status open (use 'reopen' instead).

REVISION GUARDS:
  --if-revision N provides optimistic concurrency control.
  If the issue's current revision doesn't match N, the update fails with
  exit code 4 and a conflict message. This prevents silent lost updates
  when multiple agents or humans modify the same issue concurrently.

All updates are atomic. Invalid transitions or conflicts exit with code 4
without changing any fields or timestamps."
)]
pub struct UpdateOptions {
    /// Issue ID
    pub id: String,

    /// New status
    #[arg(long)]
    pub status: Option<String>,

    /// New assignee
    #[arg(long)]
    pub assignee: Option<String>,

    /// Clear assignee (only for open assigned issues)
    #[arg(long)]
    pub clear_assignee: bool,

    /// New notes
    #[arg(long, allow_hyphen_values = true)]
    pub notes: Option<String>,

    /// Append notes atomically to the existing notes field
    #[arg(long = "append-notes", allow_hyphen_values = true)]
    pub append_notes: Option<String>,

    /// Read notes from a UTF-8 file, or stdin with -
    #[arg(long = "notes-file", value_name = "PATH")]
    pub notes_file: Option<std::path::PathBuf>,

    /// Expected revision for optimistic concurrency control
    #[arg(long)]
    pub if_revision: Option<i64>,

    /// Fencing token for lease validation (advanced usage)
    #[arg(long)]
    pub fencing_token: Option<i64>,

    /// Dry run: show what would happen without making changes
    #[arg(long)]
    pub dry_run: bool,

    // Hidden flags for R037 near-miss detection
    /// Near-miss trap: title is immutable after create; this update flag
    /// does not exist. Set the title at creation time.
    #[arg(long, hide = true)]
    pub title: Option<String>,

    /// Near-miss trap: description is immutable after create; this update
    /// flag does not exist. Set the description at creation time.
    #[arg(long, hide = true)]
    pub description: Option<String>,

    /// Near-miss trap: priority is immutable after create; this update
    /// flag does not exist. Set the priority at creation time.
    #[arg(long, hide = true)]
    pub priority: Option<i64>,

    /// Near-miss trap: issue type is immutable after create; this update
    /// flag does not exist. Set the issue type at creation time.
    #[arg(long = "issue-type", hide = true)]
    pub issue_type_hidden: Option<String>,

    /// Near-miss trap: labels are managed by 'bead label add|remove', not
    /// by update.
    #[arg(long, hide = true)]
    pub label: Option<String>,
}

/// Options for releasing an issue
#[derive(Parser, Debug)]
#[command(
    about = "Release a claimed issue",
    long_about = "Atomically release a claimed issue back to open/unassigned status.

The release command returns an in_progress issue to open and unassigned state.
This is the proper way to stop working on an issue without closing it.
For open assigned issues, use 'update --clear-assignee' instead.

OPERATOR RECOVERY:
  When a dead worker's claim credential is unavailable, pass
  --override-claim REASON --actor WHO. The reason and actor are required,
  recorded in a distinct claim_override event, and published in the change
  feed. Never use the override from automation; automated claimants must
  present their current --fencing-token.

EXAMPLES:
  bead release bead-123abc456789def    # Release claimed issue
  bead release ID                       # Release by issue ID
  bead release ID --if-revision 4       # With revision guard
  bead release ID --override-claim \"worker lost credential\" --actor admin

SEMANTICS:
  - in_progress → open, unassigned (semantic release)
  - open/unassigned → no-op, idempotent
  - Other states → conflict (exit 4)

REVISION GUARDS:
  --if-revision N provides optimistic concurrency control.
  If the issue's current revision doesn't match N, the release fails with
  exit code 4 and a conflict message. This prevents silent lost updates
  when multiple agents or humans modify the same issue concurrently.

Release is atomic with proper audit event recording. The prior assignee
and resulting state are recorded in the 'released' audit event.
The issue's updated_at timestamp advances on semantic release.

Use release when:
  - You need to return a claimed issue to the ready frontier
  - Work was started but won't continue (not completed)
  - You want another agent/worker to be able to claim the issue

Use close when:
  - The work is complete and verified
  - The issue should be removed from the active frontier
  - Dependent issues can now become unblocked"
)]
pub struct ReleaseOptions {
    /// Issue ID
    pub id: String,

    /// Expected revision for optimistic concurrency control
    #[arg(long)]
    pub if_revision: Option<i64>,

    /// Fencing token for lease validation (advanced usage)
    #[arg(long)]
    pub fencing_token: Option<i64>,

    /// Operator recovery only: bypass a stale claim with an auditable reason.
    /// Never use this option from automation.
    #[arg(long = "override-claim", value_name = "REASON", requires = "actor")]
    pub override_claim: Option<String>,

    /// Identity of the operator authorizing --override-claim
    #[arg(long, value_name = "WHO")]
    pub actor: Option<String>,

    /// Dry run: show what would happen without making changes
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for closing an issue
#[derive(Parser, Debug)]
#[command(
    about = "Close an issue",
    long_about = "Close an issue with a required reason.

Close transitions an issue to closed status and records the close reason.
The reason must be non-empty and is preserved for audit and debugging.
Closing clears manual blocking and may expose dependent issues.

EXAMPLES:
  bead close bead-123abc456789def --reason \"Completed successfully\"
  bead close ID --reason \"Fixed authentication bug\"
  bead close ID --reason \"Duplicate of ID-456\"
  bead close ID --reason-file close-reason.txt
  cat close-reason.txt | bead close ID --reason-file -
  bead close ID --reason \"Done\" --if-revision 3    # With revision guard

SEMANTICS:
  - All non-closed states → closed (semantic close)
  - closed with matching reason → no-op, idempotent
  - closed with different reason → conflict (exit 4)

REQUIREMENTS:
  --reason TEXT must be non-empty after trimming whitespace

EFFECTS:
  - Sets base_status to closed
  - Clears manual_blocked flag
  - Sets closed_at to current time
  - Stores close_reason
  - Advances updated_at
  - Increments revision
  - Appends 'closed' audit event

REVISION GUARDS:
  --if-revision N provides optimistic concurrency control.
  If the issue's current revision doesn't match N, the close fails with
  exit code 4 and a conflict message. This prevents silent lost updates
  when multiple agents or humans modify the same issue concurrently.

IDEMPOTENCY:
  Repeating the same close command with the same reason is idempotent
  and does not change timestamps or append duplicate events.
  Changing the reason is a conflict (use update with new reason if needed).

Dependent issues may become ready when their last blocker is closed."
)]
pub struct CloseOptions {
    /// Issue ID
    pub id: String,

    /// Close reason (required)
    #[arg(long, required = false, allow_hyphen_values = true)]
    pub reason: Option<String>,

    /// Read the close reason from a UTF-8 file, or stdin with -
    #[arg(long = "reason-file", value_name = "PATH")]
    pub reason_file: Option<std::path::PathBuf>,

    /// Expected revision for optimistic concurrency control
    #[arg(long)]
    pub if_revision: Option<i64>,

    /// Fencing token for lease validation (advanced usage)
    #[arg(long)]
    pub fencing_token: Option<i64>,

    /// Dry run: show what would happen without making changes
    #[arg(long)]
    pub dry_run: bool,

    // Hidden flag for R037 near-miss detection (--body should be --reason)
    /// Near-miss trap: close takes --reason, not --body. Pass the closing
    /// reason with 'bead close <id> --reason'.
    #[arg(long, hide = true)]
    pub body: Option<String>,
}

/// Comment mutation commands (R010, comment-mutation-v1)
#[derive(Subcommand, Debug)]
pub enum CommentCommand {
    /// Create a root comment on an issue
    #[command(
        about = "Create a root comment on an issue",
        long_about = "Create a new root comment on an issue.

The body arrives inline (--body TEXT) or through a file or stdin
(--body-file PATH, where - reads to EOF); exactly one transport is
required, and the bytes are scanned and stored unmodified. The stored
actor is resolved from --actor, then BEAD_ACTOR, then `system`, and
becomes the comment's author. Native comments store resolution state
`unresolved` explicitly. A fresh create prints only the new comment ID.

The parent issue's revision and updated_at are not bumped, so a
concurrent `update --if-revision N` is unaffected.

EXAMPLES:
  bead comment create bead-123abc456789def --body \"found a second cause\"
  bead comment create bead-123abc456789def --body-file note.txt --actor worker-1
  bead comment create bead-123abc456789def --body-file - < note.txt
  bead comment create bead-123abc456789def --body \"checking\" --json"
    )]
    Create(CommentCreateOptions),

    /// Reply to an existing comment
    #[command(
        about = "Reply to an existing comment",
        long_about = "Create a reply to an existing comment on the same issue.

--reply-to must name a comment that already exists on the issue selector;
a dangling or cross-issue target is refused (exit 4) and nothing is
touched. Thread depth is unbounded, and a reply may target a resolved
comment: resolution is per-comment state, not a thread lock. Body
transport and actor resolution match `comment create`. A committed reply
prints only the new comment ID.

EXAMPLES:
  bead comment reply bead-123abc456789def --reply-to comment-1a2b3c4d --body \"agreed\"
  bead comment reply bead-123abc456789def --reply-to comment-1a2b3c4d --body-file reply.txt
  bead comment reply bead-123abc456789def --reply-to comment-1a2b3c4d --body \"agreed\" --json"
    )]
    Reply(CommentReplyOptions),

    /// Mark a comment resolved
    #[command(
        about = "Mark a comment resolved",
        long_about = "Mark one comment resolved.

Both the issue and the comment are named positionally, and the command
verifies the comment belongs to that issue. Resolution is per-comment
state, not a thread lock; lifecycle and claim state are never consulted,
so comments on closed or claimed issues resolve the same way. Repeating
the command is a safe no-op: it exits 0, writes nothing, and emits no
event. The comment's stored author is never changed; the resolved actor
is recorded in the audit event.

EXAMPLES:
  bead comment resolve bead-123abc456789def comment-1a2b3c4d
  bead comment resolve bead-123abc456789def comment-1a2b3c4d --actor reviewer --json
  bead comment resolve bead-123abc456789def comment-1a2b3c4d --dry-run"
    )]
    Resolve(CommentResolveOptions),

    /// Return a comment to unresolved
    #[command(
        about = "Return a comment to unresolved",
        long_about = "Return one comment to unresolved.

The inverse of `comment resolve`, with the same selector rules and no-op
safety: an already-unresolved comment - including an imported comment
whose stored resolution state is NULL - is a no-op that exits 0 and
emits no event. The comment's stored author is never changed.

EXAMPLES:
  bead comment unresolve bead-123abc456789def comment-1a2b3c4d
  bead comment unresolve bead-123abc456789def comment-1a2b3c4d --actor reviewer --json"
    )]
    Unresolve(CommentResolveOptions),
}

/// Options for creating a root comment
#[derive(Parser, Debug)]
pub struct CommentCreateOptions {
    /// Issue to comment on
    pub issue_id: String,

    /// Comment body (or pass --body-file)
    #[arg(
        long,
        required_unless_present = "body_file",
        conflicts_with = "body_file"
    )]
    pub body: Option<String>,

    /// Read the body from a file, or stdin with -
    #[arg(long = "body-file", value_name = "PATH")]
    pub body_file: Option<std::path::PathBuf>,

    /// Attribution for this comment (defaults to BEAD_ACTOR, then system)
    #[arg(long)]
    pub actor: Option<String>,

    /// Print the JSON result envelope instead of the comment ID
    #[arg(long)]
    pub json: bool,

    /// Validate, scan, and project the result without committing
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for replying to a comment
#[derive(Parser, Debug)]
pub struct CommentReplyOptions {
    /// Issue carrying the comment being replied to
    pub issue_id: String,

    /// Comment to reply to; must exist on the issue selector
    #[arg(long, value_name = "COMMENT_ID")]
    pub reply_to: String,

    /// Reply body (or pass --body-file)
    #[arg(
        long,
        required_unless_present = "body_file",
        conflicts_with = "body_file"
    )]
    pub body: Option<String>,

    /// Read the body from a file, or stdin with -
    #[arg(long = "body-file", value_name = "PATH")]
    pub body_file: Option<std::path::PathBuf>,

    /// Attribution for this reply (defaults to BEAD_ACTOR, then system)
    #[arg(long)]
    pub actor: Option<String>,

    /// Print the JSON result envelope instead of the comment ID
    #[arg(long)]
    pub json: bool,

    /// Validate, scan, and project the result without committing
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for resolving or unresolving a comment
#[derive(Parser, Debug)]
pub struct CommentResolveOptions {
    /// Issue carrying the comment
    pub issue_id: String,

    /// Comment to transition
    pub comment_id: String,

    /// Attribution recorded in the audit event (defaults to BEAD_ACTOR,
    /// then system)
    #[arg(long)]
    pub actor: Option<String>,

    /// Print the JSON result envelope instead of the comment ID
    #[arg(long)]
    pub json: bool,

    /// Validate and project the result without committing
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for reopening an issue
#[derive(Parser, Debug)]
#[command(
    about = "Reopen a closed issue",
    long_about = "Restore a closed issue to open lifecycle status.

Reopen transitions a closed issue back to open status, clearing the
assignee so the issue becomes claimable again. This is the only valid
way to cross from closed to open status (generic update cannot do this).

EXAMPLES:
  bead reopen bead-123abc456789def     # Reopen closed issue
  bead reopen ID                        # Reopen by issue ID
  bead reopen ID --if-revision 5        # With revision guard

SEMANTICS:
  - closed → open (semantic reopen)
  - open → no-op, idempotent
  - in_progress/deferred → conflict (exit 4)

EFFECTS:
  - Sets base_status to open
  - Clears closed_at and close_reason
  - Clears manual_blocked flag
  - Clears assignee (makes issue claimable)
  - Advances updated_at
  - Increments revision
  - Appends 'reopened' audit event

REVISION GUARDS:
  --if-revision N provides optimistic concurrency control.
  If the issue's current revision doesn't match N, the reopen fails with
  exit code 4 and a conflict message. This prevents silent lost updates
  when multiple agents or humans modify the same issue concurrently.

IDEMPOTENCY:
  Repeating reopen on an open issue succeeds without changing timestamps
  or appending duplicate events.

USE CASES:
  - Issue was closed prematurely and needs more work
  - New information suggests the issue should be revisited
  - Closed issue was determined to not be actually complete

Reopen makes closed issues ready frontier candidates
(if they have no unfinished blockers)."
)]
pub struct ReopenOptions {
    /// Issue ID
    pub id: String,

    /// Expected revision for optimistic concurrency control
    #[arg(long)]
    pub if_revision: Option<i64>,

    /// Fencing token for lease validation (advanced usage)
    #[arg(long)]
    pub fencing_token: Option<i64>,

    /// Dry run: show what would happen without making changes
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for the exceptional historical-redaction operation.
#[derive(Parser, Debug)]
#[command(group(
    ArgGroup::new("redaction_selection")
        .required(true)
        .multiple(false)
        .args(["finding", "resume", "all_blocking"])
))]
pub struct RedactOptions {
    /// Select every current blocking finding (native and organization
    /// scanner, live and retained) for one atomic batch: overlapping matches
    /// collapse to the one finding that covers them all
    #[arg(long, conflicts_with_all = ["finding", "resume"])]
    pub all_blocking: bool,

    /// Live or retained-checkpoint fingerprint; repeat for one atomic batch
    #[arg(long, value_name = "FINGERPRINT")]
    pub finding: Vec<String>,

    /// Resume sanitized publication for an already committed receipt
    #[arg(
        long,
        value_name = "RECEIPT_ID",
        conflicts_with_all = ["finding", "actor", "reason", "dry_run"]
    )]
    pub resume: Option<String>,

    /// Identity ordering a new redaction
    #[arg(long, value_name = "ACTOR", required_unless_present = "resume")]
    pub actor: Option<String>,

    /// Bounded nonsecret justification for a new redaction
    #[arg(long, value_name = "REASON", required_unless_present = "resume")]
    pub reason: Option<String>,

    /// Report the exact selector and effects without changing SQLite or checkpoint files
    #[arg(long)]
    pub dry_run: bool,

    /// Emit the preview or published receipt as JSON
    #[arg(long)]
    pub json: bool,
}

/// Options for resolving an attempt
#[derive(Parser, Debug)]
#[command(
    about = "Record an execution attempt outcome atomically with lifecycle transition",
    long_about = "Resolve an execution attempt by recording its outcome and applying
a lifecycle transition in one atomic operation.

This command implements the attempt-outcome-v1 specification, providing
exactly-once semantics for attempt resolution under concurrent access and
crash recovery.

EXAMPLES:
  bead resolve bead-123abc456789def --attempt-id urn:needle:attempt:abc123 --outcome verified_success --action close --reason \"All checks passed\"
  bead resolve bead-123abc456789def --attempt-id urn:needle:attempt:abc123 --outcome work_failure --action quarantine --reason \"Tests failing\"
  bead resolve bead-123abc456789def --attempt-id urn:needle:attempt:abc123 --outcome infrastructure_failure --action release

OUTCOMES:
  verified_success       - Work completed successfully (no tier penalty)
  work_failure          - Bead-scoped failure (advances tier)
  infrastructure_failure - Worker crash, outage, rate limit (no tier penalty)
  cancelled             - Explicit cancellation by operator
  indeterminate          - Unable to determine outcome

ACTIONS:
  close       - Set closed_at, store close_reason
  release     - Clear assignee, retain state
  quarantine  - Set attempt_tier=3, set retry_after
  block       - Set manual_blocked=true
  none        - No lifecycle transition

SEMANTICS:
  - Atomic: outcome and lifecycle transition commit together
  - Idempotent: identical replay returns original receipt
  - Conflict: divergent replay with same attempt_id fails

EXIT CODES:
  0 - Success (including idempotent replay)
  1 - Internal failure, database busy, or transient I/O error
  2 - Usage or validation error
  3 - Issue not found
  4 - Conflict (revision, fencing, outcome divergence)
  5 - Integrity failure
  6 - Mutation committed; checkpoint publication failed ('bead sync
      flush-only' publishes it)

This operation requires the attempt-outcome capability. Check with:
  bead capabilities --format json | jq -e '.attempt_outcome.supported'"
)]
pub struct ResolveOptions {
    /// Issue ID
    pub id: String,

    /// Attempt ID (required)
    #[arg(long)]
    pub attempt_id: String,

    /// Outcome classification (required)
    #[arg(long)]
    pub outcome: String,

    /// Lifecycle action to apply
    #[arg(long)]
    pub action: Option<String>,

    /// Human-readable reason for the action
    #[arg(
        long,
        help = "Action reason; required and non-empty for --action close"
    )]
    pub reason: Option<String>,

    /// Expected revision for optimistic concurrency control
    #[arg(long)]
    pub if_revision: Option<i64>,

    /// Fencing token for lease validation
    #[arg(long)]
    pub fencing_token: Option<String>,

    /// Evidence references (NAMESPACE:VALUE format)
    #[arg(long)]
    pub evidence_ref: Vec<String>,

    /// Actor identity
    #[arg(long, default_value = "unknown")]
    pub actor: String,

    /// Model identifier for telemetry
    #[arg(long)]
    pub model: Option<String>,

    /// Harness name for telemetry
    #[arg(long)]
    pub harness: Option<String>,

    /// Harness version for telemetry
    #[arg(long)]
    pub harness_version: Option<String>,

    /// Output format
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

/// Sync commands
#[derive(Subcommand, Debug)]
pub enum SyncCommand {
    /// Flush checkpoint to JSONL file
    #[command(
        name = "flush-only",
        about = "Flush checkpoint to JSONL file",
        long_about = "Atomically publish a checkpoint from the current database state.

Captures one committed snapshot and writes deterministically ordered JSONL.
The operation is crash-safe: it writes to a temporary file, verifies it, then
atomically renames. Checkpoint state is updated only after a successful flush.

EXAMPLES:
  bead sync flush-only                                  # Idempotent check; publishes nothing new when current
  bead sync flush-only --output /path/to/backup.jsonl   # Export a copy elsewhere

OUTPUT:
  Without --output, writes the forensic checkpoint set into .beads/checkpoint/:
    current.json            pointer to the active generation, plus counts
    forensic.jsonl          or objects/ + manifests/ when sharded
  The forensic checkpoint carries issues, events, provenance receipts, and the
  dependency and label graph. This is the directory Git should track.

  With --output, exports an issue-only JSONL copy to the given path. The path
  must not already exist and must be outside .beads/. This is a side export; it
  does not update the workspace checkpoint or its freshness state.

CHECKPOINT FRESHNESS:
  A checkpoint represents the database as of its publication. Every successful
  mutation publishes a new generation automatically after its transaction
  commits, so the checkpoint is never silently behind. `--no-auto-flush` and
  the checkpoint.auto_flush configuration key suppress that publication,
  leaving the checkpoint dirty exactly as an unflushed mutation; this command
  then closes the gap. With a current checkpoint it publishes no new
  generation and exits 0.

ATOMICITY:
  - A read transaction captures the snapshot
  - The temporary file is written and verified
  - An atomic rename replaces the previous checkpoint
  - Checkpoint state advances in the same transaction

GIT INTEGRATION:
  Mutations publish automatically; run 'bead sync flush-only' before committing
  the repository as an explicit idempotent check that the checkpoint is current.
  bead-rs never mutates Git state; its only Git interaction is the
  read-only reachability report in 'bead sync status' (ADR-013), whose
  verdict the status readiness line folds in (ADR-017). Recover with the
  named-generation verifier: 'bead restore --source .beads/checkpoint
  --generation <GEN> --actor <WHO>'."
    )]
    FlushOnly(SyncFlushOptions),

    /// Set the checkpoint mode and per-object size limit
    #[command(
        name = "configure",
        about = "Set the checkpoint mode and per-object size limit",
        long_about = "Record the checkpoint section of .beads/config.json and publish under it.

Plan 6.1.1 lets operators force monolithic or sharded output, and its size
thresholds are versioned configuration. This command is the supported way to
change them; it rewrites only the `checkpoint` section and keeps every other
key of .beads/config.json.

  --mode adaptive     select monolithic or sharded from the thresholds (default)
  --mode monolithic   force one forensic.jsonl monolith (refused above the
                      safety limits, as for any forced monolith)
  --mode sharded      force a manifest of content-addressed shard objects

  --max-object-bytes N
                      upper bound for every issue shard and event object; the
                      record-line limit is capped at the same value. Applied on
                      top of the configured thresholds, or the plan defaults.
                      Minimum 1048576.

The proposed document is validated with the same rules every later load
applies. Under the checkpoint publication lock the file is replaced atomically
and a generation is published under the new configuration; if that
publication fails the previous file is restored. Like flush-only, it refuses
while the checkpoint is remote-advanced or in a covered-ahead integrity
failure. A request that changes nothing publishes nothing.

In sharded mode .beads/checkpoint/forensic.jsonl is no longer maintained: it is
a nonauthoritative view and stays as the last monolith published. Recover from
the pointer with 'bead restore --source .beads/checkpoint --generation <GEN>'.

EXAMPLES:
  bead sync configure --mode sharded --max-object-bytes 8388608
  bead sync configure --mode sharded --dry-run --json
  bead sync configure --mode adaptive"
    )]
    Configure(SyncConfigureOptions),

    /// Import forensic checkpoint with restore or merge
    #[command(
        name = "import-only",
        about = "Import forensic checkpoint with restore or merge",
        long_about = "Import and validate forensic checkpoint with atomic activation.

Stages and validates complete forensic checkpoint before any state mutation.
Supports both monolithic and sharded checkpoint-set formats with full validation.

MODES:
  Exactly one of --restore-into-empty or --merge must be specified.

  --restore-into-empty: Restore into empty initialized workspace
    - Target must be newly initialized with no semantic mutations
    - Adopts checkpoint store UUID and event sequence
    - Validates all records: issues, events, receipts, hashes, counts
    - Replays events and verifies resulting state matches checkpoint
    - Creates durable 'restore' provenance receipt
    - Atomically activates in one transaction

  --merge: Merge checkpoint into existing workspace
    - Same-UUID: extends local history with compatible checkpoint events
    - Different-UUID: merges foreign checkpoint with conflict detection
    - Validates event identities, hashes, and continuity
    - Handles conflicts via timestamp comparison with rollback
    - Creates durable 'merge' provenance receipt
    - Never deletes native issues absent from checkpoint

EXAMPLES:
  bead sync import-only --input checkpoint/ --restore-into-empty --actor admin
  bead sync import-only --input backup.jsonl --merge --actor admin --dry-run
  bead sync import-only --input .beads/checkpoint --merge --actor system
  bead sync import-only --input forensic.jsonl --diagnostics --dry-run

VALIDATION PERFORMED:
  - Record type validation (issue, event, provenance_receipt)
  - Canonical ordering verification
  - Hash and count validation
  - UUID continuity checks
  - Event replay verification (restore)
  - Conflict detection (merge)
  - Graph validation (cycles, dangling references)

DRY RUN:
  With --dry-run: performs complete validation and reconciliation without
  activating state. Reports prospective counts, conflicts, and receipt preview.

DIAGNOSTICS MODE (R014):
  With --diagnostics: enables detailed validation failure collection (R014).
  Incompatible with --restore-into-empty and --merge (uses simple import only).
  Reports line numbers, JSON pointers, schema keywords, and semantic codes
  for validation failures. Useful for debugging malformed checkpoint files.

PROVENANCE:
  Both operations create immutable receipts stored in database and exported
  in subsequent checkpoints. Receipts record: operation kind, source/target
  UUIDs, source root hash, actor, counts, and result.

EXIT CODES:
  0 - Successful operation (or successful dry-run)
  2 - CLI usage or validation error
  3 - Workspace or file not found
  4 - Reconciliation conflict
  5 - Malformed input or integrity failure
  6 - Mutation committed; checkpoint publication failed ('bead sync
      flush-only' publishes it)

RECOVERY BOUNDARY:
  This command remains public for interchange, compatibility automation,
  diagnostic dry-runs, and merge. It may accept standalone artifacts without a
  generation pointer. Use `bead restore` for operator recovery from a named,
  fully verified immutable generation; doctor recommends only that path.

Use --dry-run to validate checkpoints before risking database mutation."
    )]
    ImportOnly(SyncImportOptions),

    /// Reconcile a remote-advanced checkpoint into the live store (R027)
    #[command(
        name = "reconcile",
        about = "Merge a pulled, verified, ahead-of-live checkpoint into this workspace",
        long_about = "Reconcile the durable checkpoint into the live store (R027).

The Git-transported workflow commits .beads/checkpoint/ and not
.beads/beads.db, so after pulling another machine's flush the checkpoint can
contain work the live database does not -- the remote-advanced state. This
command recognizes exactly that state and merges the checkpoint into the live
store through the same machinery `sync import-only --merge` uses: one
transaction, conflict detection, issue reconciliation by timestamp, an
actor-attributed merge provenance receipt, and a merge summary event.

QUALIFICATION:
  Reconcile acts on the workspace's own durable checkpoint against the
  workspace's own live store; there is no --input. It proceeds only when
  the checkpoint is remote-advanced:
  - the pointer verifies (supported mode, hashes, no unresolved tombstones,
    agreeing compatibility view)
  - the selected generation stages and passes forensic validation
  - the checkpoint's store UUID equals this workspace's UUID
  - every live event appears in the checkpoint with identical public content
  - the recorded checkpoint state does not claim more history than the
    live store holds
  Any other checkpoint-ahead-of-live shape is an integrity failure and is
  refused without mutation. bead-rs never mutates Git; it observes the
  store relationship, not the transport that produced it (the one read-only
  Git interaction anywhere in bead-rs is `sync status`'s reachability
  report, ADR-013).

PUBLICATION:
  Reconcile never publishes a checkpoint generation by its own action. Under
  the automatic publication default the post-commit chokepoint publishes the
  generation covering the merge; with publication suppressed the workspace
  is left dirty for `bead sync flush-only`, exactly like any other committed
  mutation. Reconcile is idempotent at the state level: once reconciled and
  published the relationship is no longer remote-advanced and a second run
  reports nothing to reconcile.

EXAMPLES:
  bead sync reconcile --actor jed                        # after git pull
  bead sync reconcile --actor jed --dry-run              # prospective counts only

EXIT CODES:
  0 - Reconcile committed (or dry-run validated)
  2 - Nothing to reconcile: relationship is absent, aligned, or behind
      (behind names `bead sync flush-only`)
  5 - Covered-ahead integrity failure; the first failed qualifier is named

WORKFLOW:
  Pull, reconcile, then work. Mutating before reconciling is operator error:
  the local event lands under a pointer that already claims its sequence and
  the next classification fails closed instead of silently succeeding."
    )]
    Reconcile(SyncReconcileOptions),

    /// Commit the published checkpoint with a bead-only pathspec (ADR-019)
    #[command(
        name = "commit",
        about = "Commit the published checkpoint with a bead-only pathspec",
        long_about = "Stage the verified checkpoint fileset and commit exactly it (ADR-019).

The follow-on to auto-staging (ADR-018): publication stages the verified
fileset into the index, and this command assembles the commit that carries
it. The commit is recorded with a pathspec of exactly the checkpoint files
the current generation makes authoritative -- both pointers, every object
either pointer still references, the compatibility view when one exists,
and the removal of every tombstoned object Git tracks. A pathspec commit
ignores every other staged path, so on a shared checkout another worker's
staging is left staged and untouched, never swept into checkpoint history.

GATES (each refuses before the index or history is touched, naming its
remedy):
  - no checkpoint published        -> `bead sync flush-only`
  - checkpoint dirty (live ahead)  -> `bead sync flush-only` first
  - checkpoint remote-advanced     -> `bead sync reconcile --actor <WHO>`
  - covered-ahead integrity failure -> `bead doctor`
  - internally inconsistent        -> `bead sync flush-only` / `bead doctor`
  - detached HEAD                  -> check out a branch first
  - ignore rules exclude checkpoint files -> amend the ignore rule
  - a referenced file is missing from disk -> the checkpoint is damaged

COMMITTING IS POLICY: the command never bypasses pre-commit gates (no
--no-verify -- a hook that rejects the commit rejects it here too), never
creates branches, and never pushes. Automatic committing on every mutation
was considered and rejected: a pre-commit gate must be able to hold the
commit, and branch, history shape, and message are the operator's
decisions. This command removes only the mechanical mistakes -- the
omitted untracked object, the stale hand-typed pathspec, the shared-index
sweep.

IDEMPOTENCE: against a consistent checkpoint whose verified set Git
already reaches, the command commits nothing and exits 0.

EXAMPLES:
  bead sync commit                                      # conventional message
  bead sync commit --message \"sync beads before rebase\"  # explicit message
  bead sync commit --dry-run                            # report, touch nothing

EXIT CODES:
  0 - Committed, or nothing to commit (checkpoint already committed)
  2 - Refused: absent/dirty/inconsistent checkpoint, detached HEAD,
      Git unavailable, or ignored checkpoint files
  4 - Refused: the checkpoint is remote-advanced
  5 - Refused: covered-ahead integrity failure, damaged checkpoint, or
      staging failure"
    )]
    Commit(SyncCommitOptions),

    /// Report checkpoint status and readiness to commit
    #[command(
        name = "status",
        about = "Report checkpoint status and readiness to commit",
        long_about = "Report checkpoint freshness, verification, and readiness to commit.

Reads the authoritative current.json pointer, verifies the root object it
selects, checks the forensic.jsonl compatibility view (monolithic mode),
reapplies no changes, and lists any pointer-declared tombstones that are
still unresolved on disk.

READINESS:
  ready_to_commit holds only when every check passes AND Git can reach
  every published file (ADR-017):
  - the pointer's root object exists and hashes to the declared SHA-256
  - the checkpoint covers the live event sequence (not dirty)
  - no pointer-declared tombstone remains on disk
  - the forensic.jsonl view is byte-identical to the root object
  - the recorded checkpoint state agrees with the pointer
  - the Git reachability probe reports every published file committed
    (anything staged, unstaged, untracked, or ignored names its paths in
    the reasons; probe unavailability is explicit, never a silent yes)

  `checkpoint_consistent` carries the internals verdict alone, without the
  Git gate. Under the automatic publication default a not-ready checkpoint
  means publication was suppressed by `--no-auto-flush` or
  checkpoint.auto_flush, failed after a committed mutation, or the
  checkpoint has not reached its Git commit yet. Repository automation
  must treat a not-ready checkpoint as a failed pre-commit gate: run
  `bead sync flush-only` and include every reported changed path in the
  same Git commit.

EXAMPLES:
  bead sync status                     # Human-readable summary
  bead sync status --json              # Machine-readable status
  bead sync status --format json       # The same JSON bytes

OUTPUT:
  --json (or --format json) prints one JSON object with checkpoint_present, mode,
  generation_id, live_sequence, covered_sequence, relationship, dirty,
  root_path, root_hash, root_verified, view_agrees, unresolved_tombstones,
  changed_paths, checkpoint_consistent, ready_to_commit,
  not_ready_reasons, git_reachability, and pending_upgrade.

PENDING UPGRADE (checkpoint-set-v2):
  When the published layout differs from the layout the workspace's policy
  selects, pending_upgrade carries current_mode, target_mode, and a notice
  stating that the next publication rewrites the full store (one-time cost
  proportional to store size). This is informational: publication stays
  allowed, and the old generation remains restorable via previous.json
  until the next publication reaps it.

RELATIONSHIP (R027):
  The sync relationship between the live store and the durable checkpoint:
  absent, behind (live has unflushed work; run `bead sync flush-only`),
  aligned, remote-advanced (a pulled checkpoint is a verified superset ahead
  of the live store; run `bead sync reconcile --actor <you>`), or
  covered-ahead-integrity-failure (the checkpoint is ahead but failed its
  qualification; the first failed qualifier is named in the reasons).

GIT REACHABILITY (ADR-013, ADR-017):
  One read-only Git probe reports whether the published checkpoint has
  actually reached Git: which files are committed, staged, unstaged,
  untracked, or ignored (excluded by ignore rules -- the one shape the
  Git handoff can never heal), or why Git could not answer (no repository
  above the workspace, no git binary). The probe itself stays strictly
  read-only: no command refuses, retries, or mutates because of it. Its
  verdict feeds the `ready_to_commit` gate (ADR-017) -- a consistent,
  verified checkpoint Git cannot reach reads NO with the pending paths
  named, and an unavailable probe reads NO with the probe's own
  explanation -- while `sync flush-only`'s idempotent short-circuit keeps
  keying on `checkpoint_consistent` alone, so publication never waits on
  the transport. Absent when no checkpoint is published (see
  docs/adr/017-gate-ready-to-commit-on-git-reachability.md)."
    )]
    Status(SyncStatusOptions),

    /// Diff two verified checkpoint generations without import
    #[command(
        about = "Diff two verified checkpoint generations",
        long_about = "Compare two retained checkpoint generations without importing either one.

Each argument may be a generation pointer, a pointer-selected sharded manifest,
or a pointer-selected monolithic object. bead-rs resolves manifests and objects
back to current.json or previous.json, then runs the complete named-generation
verifier before materializing an ephemeral read-only view. The JSON response
contains issue- and event-level added, removed, and changed semantic records.
It is explicitly non-importable.

EXAMPLES:
  bead sync diff .beads/checkpoint/previous.json .beads/checkpoint/current.json
  bead sync diff old/manifests/<HASH>.json new/objects/<HASH>.jsonl"
    )]
    Diff(SyncDiffOptions),

    /// Search a verified checkpoint generation series with a safe predicate
    #[command(
        about = "Search a verified checkpoint generation series",
        long_about = "Evaluate one safe query predicate against a caller-ordered series of retained checkpoint artifacts.

Repeat --checkpoint in chronological order. Each artifact may be a generation
pointer, a pointer-selected manifest, or a pointer-selected monolithic object.
Every artifact is completely verified before it is served. The command reports
every generation with one or more matching issues; it deliberately scans rather
than assuming an arbitrary predicate stays monotonic across history. Output is
an explicitly non-importable archaeology view.

EXAMPLES:
  bead sync bisect --checkpoint old/current.json --checkpoint new/current.json --file query.json
  bead sync bisect --checkpoint .beads/checkpoint/previous.json --checkpoint .beads/checkpoint/current.json --file query.json"
    )]
    Bisect(SyncBisectOptions),

    /// Fork workspace identity (R028)
    #[command(
        name = "fork",
        about = "Fork workspace identity under a new UUID",
        long_about = "Create a new workspace UUID derived from the current workspace.

This command implements R028: an explicit operator command that re-origins a
cloned workspace under a new store UUID recorded in a provenance-chained receipt.
Forking enables clones of one repository to become distinct origins whose event
streams merge composably under existing different-UUID rules instead of being
rejected as same-UUID divergence.

WHEN TO FORK:
  - After git cloning a repository with an existing bead workspace
  - Before making changes that should not merge back as same-UUID events
  - When multiple independent workers need separate event streams

WHAT FORK DOES:
  1. Validates workspace has a clean checkpoint (not dirty)
  2. Generates new UUID with provenance to parent UUID
  3. Records fork receipt in provenance_receipts table
  4. Updates workspace.uuid in database
  5. Creates summary event in events table
  6. Marks checkpoint dirty (requiring flush after fork)

AFTER FORKING:
  - Run 'bead sync flush-only' to publish the forked checkpoint
  - Commit both .beads/config.json (new UUID) and checkpoint to git
  - The forked workspace is now a distinct origin
  - Can merge back into parent using 'bead sync import-only --merge'

EXAMPLES:
  bead sync fork --actor 'team-lead' --reason 'Forking for experimental branch'
  bead sync fork --actor 'team-lead'

NOT FORKING:
  Forking is never implicit or inferred. Only this explicit command creates a
new workspace UUID. Running commands in a cloned workspace without forking will
fail on same-UUID divergence during merge."
    )]
    Fork(SyncForkOptions),

    /// Resolve git-conflicted checkpoint files into one merged history
    #[command(
        name = "resolve",
        about = "Resolve git-conflicted checkpoint files into one merged history",
        long_about = "Recover a pull that stopped on .beads/checkpoint in one command.

A pull or rebase that conflicts on the published checkpoint set leaves
unmerged index entries and marker text in the files Git should track, and
every other bead command fails closed on that state. This command is the
sanctioned recovery. It detects the conflict, restores the incoming side's
verified pointer and objects -- the conflicted side that is not this
workspace's own recorded generation -- merges the live store with it
through the existing reconcile machinery, or through the existing
divergent-branch machinery when the two sides diverged, so neither side's
history is lost, and republishes and stages exactly the checkpoint fileset
so `git rebase --continue` or `git commit` can proceed.

RULES:
  - Conflicted paths outside .beads/checkpoint are reported, never touched.
  - A different-issue divergence imports the incoming suffix under a
    derived branch origin; a same-issue divergence follows the existing
    divergent-branch rules and is refused, dropping nothing.
  - Any other bead command refuses while this state exists and names this
    command; `sync status` names it too.
  - Operates on the published-fileset abstraction, not fixed filenames, so
    it keeps working under later checkpoint layouts.
  - With nothing conflicted the command exits 0 and changes nothing.

EXAMPLES:
  bead sync resolve --actor jed           # after a conflicted pull
  bead sync resolve --actor jed --dry-run # report the plan, touch nothing"
    )]
    Resolve(SyncResolveOptions),
}

/// Options for flushing checkpoint
#[derive(Parser, Debug)]
pub struct SyncFlushOptions {
    /// Export an issue-only copy to this path instead of only updating .beads/checkpoint/
    #[arg(long)]
    pub output: Option<String>,
}

/// Import operation mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    RestoreIntoEmpty,
    Merge,
}

impl ImportMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ImportMode::RestoreIntoEmpty => "restore-into-empty",
            ImportMode::Merge => "merge",
        }
    }
}

/// Options for importing checkpoint
#[derive(Parser, Debug)]
pub struct SyncImportOptions {
    /// Input file or directory path
    #[arg(long)]
    pub input: String,

    /// Output format: text or json
    #[arg(long, default_value = "text", value_parser = ["text", "json"])]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,

    /// Profile for import (default: native-v1)
    #[arg(long, default_value = "native-v1")]
    pub profile: String,

    /// Restore checkpoint into empty workspace
    #[arg(long, conflicts_with = "merge")]
    pub restore_into_empty: bool,

    /// Merge checkpoint into existing workspace
    #[arg(long, conflicts_with = "restore_into_empty")]
    pub merge: bool,

    /// Reidentify a verified restored branch at this first divergent sequence;
    /// only newly created source issues are admitted and local issues are preserved
    #[arg(long, requires_all = ["merge", "source_generation"])]
    pub reidentify_restored_branch_at: Option<i64>,

    /// Exact immutable source generation for explicit restored-branch recovery
    #[arg(long, requires = "reidentify_restored_branch_at")]
    pub source_generation: Option<String>,

    /// Actor performing the import operation (required for restore/merge)
    #[arg(long)]
    pub actor: Option<String>,

    /// Perform dry-run without activating state
    #[arg(long)]
    pub dry_run: bool,

    /// Enable diagnostic mode (R014) with detailed validation failure collection
    #[arg(long)]
    pub diagnostics: bool,
}

/// Options for configuring the checkpoint section
#[derive(Parser, Debug)]
pub struct SyncConfigureOptions {
    /// Checkpoint mode: adaptive, monolithic, or sharded
    #[arg(long)]
    pub mode: Option<String>,

    /// Upper bound in bytes for every issue shard and event object
    #[arg(long)]
    pub max_object_bytes: Option<u64>,

    /// Validate and report the change without writing or publishing
    #[arg(long)]
    pub dry_run: bool,

    /// Emit the result as JSON on stdout
    #[arg(long)]
    pub json: bool,
}

/// Options for checkpoint status
#[derive(Parser, Debug)]
pub struct SyncStatusOptions {
    /// Output format: text or json
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

/// Options for reconciling a remote-advanced checkpoint (R027)
#[derive(Parser, Debug)]
pub struct SyncReconcileOptions {
    /// Actor performing the reconcile (required, attributed in the merge receipt)
    #[arg(long)]
    pub actor: String,

    /// Perform dry-run validation without mutating the live store
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for the explicit checkpoint commit (ADR-019)
#[derive(Parser, Debug)]
pub struct SyncCommitOptions {
    /// Commit message; the default names the published generation
    #[arg(long, short = 'm')]
    pub message: Option<String>,

    /// Report what would be staged and committed without touching the
    /// index or history
    #[arg(long)]
    pub dry_run: bool,
}

/// Positional artifacts for one historical semantic delta.
#[derive(Parser, Debug)]
pub struct SyncDiffOptions {
    /// Earlier checkpoint artifact (pointer, manifest, or monolithic object)
    pub from: String,

    /// Later checkpoint artifact (pointer, manifest, or monolithic object)
    pub to: String,
}

/// Predicate-driven search across caller-supplied historical checkpoints.
#[derive(Parser, Debug)]
pub struct SyncBisectOptions {
    /// Checkpoint artifact, repeat in chronological order
    #[arg(long = "checkpoint", required = true)]
    pub checkpoints: Vec<String>,

    /// Query specification as inline JSON
    #[arg(long, conflicts_with = "file")]
    pub query: Option<String>,

    /// Query specification file (JSON format)
    #[arg(long, conflicts_with = "query")]
    pub file: Option<String>,
}

/// Options for forking workspace identity (R028)
#[derive(Parser, Debug)]
pub struct SyncForkOptions {
    /// Actor performing the fork operation (required)
    #[arg(long)]
    pub actor: String,

    /// Human-readable explanation for the fork (optional, max 4096 bytes)
    #[arg(long)]
    pub reason: Option<String>,

    /// Output format: text or json
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

/// Options for resolving a git-conflicted checkpoint
#[derive(Parser, Debug)]
pub struct SyncResolveOptions {
    /// Actor performing the resolve operation (required)
    #[arg(long)]
    pub actor: String,

    /// Report the plan without mutating anything
    #[arg(long)]
    pub dry_run: bool,
}

/// Label management commands
#[derive(Subcommand, Debug)]
pub enum LabelCommand {
    /// Add a label to an issue
    #[command(
        about = "Add a label to an issue",
        long_about = "Add a label to an issue (idempotent).

Adds the specified label to the issue. If the label already exists,
the command succeeds without making changes. Labels are optional
metadata used for categorization and filtering.

EXAMPLES:
  bead label add bead-123abc456789def --label bug
  bead label add ID --label \"needs-review\"

LABELS:
  - Any non-empty string is valid
  - Labels are case-sensitive
  - Adding an existing label is idempotent (no-op)
  - One label per invocation; run the command again for a second label
    (`bead create` accepts a repeatable --label at creation time)

Common labels: bug, feature, improvement, documentation, urgent,
help-wanted, work-in-progress, needs-review, blocked, etc."
    )]
    Add(LabelAddOptions),

    /// Remove a label from an issue
    #[command(
        about = "Remove a label from an issue",
        long_about = "Remove a label from an issue (idempotent).

Removes the specified label from the issue. If the label does not exist,
the command succeeds without making changes.

EXAMPLES:
  bead label remove bead-123abc456789def --label bug
  bead label remove ID --label urgent

IDEMPOTENCY:
  Removing a non-existent label succeeds without error.
  This makes label management safe and declarative."
    )]
    Remove(LabelRemoveOptions),
}

/// Workspace-local resource declaration commands.
#[derive(Subcommand, Debug)]
pub enum ResourceCommand {
    /// Add one or more normalized local resource keys
    #[command(long_about = "Add normalized resource declarations to an issue.

The keys are scheduling exclusions in this native workspace only. They are
not distributed locks. A claimed issue holds every declared key as one
atomic set; adding keys to an in-progress issue requires its lease fencing
token when applicable.

EXAMPLE:
  bead resource add <ID> --key gpu:0 --key docker:daemon")]
    Add(ResourceAddOptions),

    /// Remove one or more local resource keys
    #[command(long_about = "Remove normalized resource declarations from an issue.

This changes scheduling metadata in the current native workspace only; it
does not coordinate or unlock resources in another store. Removing keys from
an in-progress issue requires its lease fencing token when applicable.

EXAMPLE:
  bead resource remove <ID> --key gpu:0")]
    Remove(ResourceRemoveOptions),

    /// List declared local resource keys
    #[command(long_about = "List normalized resource declarations for an issue.

The result describes scheduling keys in this native workspace only. Resource
declarations are not distributed-lock state and do not describe another
workspace.

EXAMPLE:
  bead resource list <ID> --json")]
    List(ResourceListOptions),
}

#[derive(Parser, Debug)]
pub struct ResourceAddOptions {
    /// Issue ID
    pub id: String,
    /// Resource key; repeat for multiple keys
    #[arg(long = "key", required = true)]
    pub keys: Vec<String>,
    /// Fencing token for a leased in-progress issue
    #[arg(long)]
    pub fencing_token: Option<i64>,
}

#[derive(Parser, Debug)]
pub struct ResourceRemoveOptions {
    /// Issue ID
    pub id: String,
    /// Resource key; repeat for multiple keys
    #[arg(long = "key", required = true)]
    pub keys: Vec<String>,
    /// Fencing token for a leased in-progress issue
    #[arg(long)]
    pub fencing_token: Option<i64>,
}

#[derive(Parser, Debug)]
pub struct ResourceListOptions {
    /// Issue ID
    pub id: String,
    /// Output JSON
    #[arg(long)]
    pub json: bool,
}

/// Options for adding a label
#[derive(Parser, Debug)]
pub struct LabelAddOptions {
    /// Issue ID
    pub id: String,
    /// Label to add
    #[arg(long)]
    pub label: String,
}

/// Options for removing a label
#[derive(Parser, Debug)]
pub struct LabelRemoveOptions {
    /// Issue ID
    pub id: String,
    /// Label to remove
    #[arg(long)]
    pub label: String,
}

/// Dependency management commands
#[derive(Subcommand, Debug)]
pub enum DepCommand {
    /// Add a dependency edge
    #[command(
        about = "Add a dependency edge",
        long_about = "Add a dependency relationship between two issues.

Creates a directional dependency edge from blocked issue to blocker issue.
The 'blocks' kind affects readiness; 'relates_to' and 'verifies' do not affect
readiness but allow tracking related work.

EXAMPLES:
  bead dep add BLOCKED BLOCKER                       # Add blocks dependency
  bead dep add task-1 task-2 --kind blocks            # Explicit blocks
  bead dep add feature-a bug-fix --kind relates_to     # Non-blocking relationship
  bead dep add impl-x check-y --kind verifies          # check-y checks impl-x's work

DEPENDENCY KINDS:
  - blocks: BLOCKED is blocked until BLOCKER is closed (affects readiness)
  - relates_to: Related issues without blocking semantics (cycles allowed)
  - verifies: BLOCKER checks the work BLOCKED performs (never affects readiness)

CYCLE DETECTION:
  'blocks' dependencies cannot create cycles.
  Adding an edge that creates a directed cycle will fail with exit code 4.
  'relates_to' and 'verifies' edges can form cycles (no restriction).

INVERTED VERIFICATION GATES:
  A `blocks` edge whose blocker also `verifies` the blocked issue orders the
  check before the work it checks, which no execution can satisfy. `bead
  doctor --scope dependencies` reports each such pair as an advisory warning;
  the edges stay legal because a deliberate baseline-first gate looks
  identical. The relationship is never inferred from issue titles.

READINESS IMPACT:
  Only 'blocks' dependencies affect ready frontier:
  - Issue is ready when: open, unassigned, not manually blocked, no unfinished blockers
  - Blocker is unfinished when: not in closed state
  - Finishing a blocker may expose dependent issues to ready frontier

IDEMPOTENCY:
  Adding an existing dependency succeeds without error.
  Self-edges (blocked == blocker) are rejected (exit code 4).

ORIENTATION:
  Syntax is: bead dep add <BLOCKED> <BLOCKER>
  BLOCKED depends on BLOCKER completing first
  BLOCKER must finish before BLOCKED can be ready"
    )]
    Add(DepAddOptions),

    /// Remove a dependency edge
    #[command(
        about = "Remove a dependency edge",
        long_about = "Remove a dependency relationship between two issues.

Removes dependency edge(s) matching the given blocked, blocker, and kind.
Without --kind, removes all dependency kinds between the two issues.

EXAMPLES:
  bead dep remove BLOCKED BLOCKER                    # Remove all dependencies
  bead dep remove task-1 task-2 --kind blocks        # Remove specific kind
  bead dep remove feature-a bug-fix --kind relates_to # Remove relates_to edge
  bead dep remove impl-x check-y --kind verifies      # Remove verifies edge

IDEMPOTENCY:
  Removing a non-existent dependency succeeds without error.
  Removing multiple edges succeeds as long as at least one matched.

USE CASES:
  - Dependency was determined to be incorrect
  - Work relationship changed
  - Issue relationship is being tracked differently
  - Cleaning up after issue completion"
    )]
    Remove(DepRemoveOptions),

    /// List dependency edges for an issue
    #[command(
        about = "List dependency edges for an issue",
        long_about = "Show every dependency edge touching one issue, in both directions.

'Blocked by' lists blockers this issue depends on; 'blocking' lists dependents
that depend on this issue as their blocker. Each edge reports its kind and
whether the other issue in the edge is finished (base status 'closed').

EXAMPLES:
  bead dep list ID                  # Human-readable, both directions
  bead dep list ID --json           # One JSON object: {id, blocked_by, blocking}

EXIT CODES:
  0  success, even when the issue has no dependencies
  3  the issue does not exist"
    )]
    List(DepListOptions),
}

/// Options for adding a dependency
#[derive(Parser, Debug)]
pub struct DepAddOptions {
    /// Blocked issue ID
    pub blocked: String,
    /// Blocker issue ID
    pub blocker: String,
    /// Dependency kind: blocks, relates_to, or verifies (default: blocks)
    #[arg(long, default_value = "blocks")]
    pub kind: String,
    /// Conditional dependency expression as JSON (optional)
    #[arg(long)]
    pub condition: Option<String>,
    /// Dry run: show what would happen without making changes
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for removing a dependency
#[derive(Parser, Debug)]
pub struct DepRemoveOptions {
    /// Blocked issue ID
    pub blocked: String,
    /// Blocker issue ID
    pub blocker: String,
    /// Dependency kind (optional, removes all kinds if not specified)
    #[arg(long)]
    pub kind: Option<String>,
    /// Dry run: show what would happen without making changes
    #[arg(long)]
    pub dry_run: bool,
}

/// Options for listing an issue's dependency edges
#[derive(Parser, Debug)]
pub struct DepListOptions {
    /// Issue ID
    pub id: String,
    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for doctor command
#[derive(Parser, Debug)]
#[command(
    about = "Diagnose workspace integrity and optionally perform repairs",
    long_about = "Perform read-only integrity checks on the workspace.

Doctor validates workspace configuration, database integrity, checkpoint
state, and filesystem without modifying data. With --repair, performs
safe automatic repairs for diagnosed issues. With --rehearse, performs
a disposable recovery rehearsal to verify disaster recovery procedures.
With --starvation-recovery, automatically diagnoses and repairs common
starvation causes that prevent workers from claiming beads.

EXAMPLES:
  bead doctor                           # Read-only diagnostics
  bead doctor --repair                  # Diagnose and attempt repairs
  bead doctor --rehearse                # Test disaster recovery with temporary workspace
  bead doctor --starvation-recovery     # Diagnose and repair starvation issues
  bead doctor --starvation-check        # Diagnose starvation issues without repair

CHECKS PERFORMED:
  - Workspace configuration and permissions
  - Database integrity (SQLite PRAGMA checks)
  - Schema version and migration checksums
  - Checkpoint state and file consistency
  - Lifecycle and timestamp invariants
  - Dependency graph (no cycles or dangling references)
  - Orphaned temporary files

REPAIRS PERFORMED (with --repair):
  - Adopt config.json's UUID when the database UUID is empty, preserving
    already-published event identities
  - Remove proven-stale operation-owned temporary files
  - Recreate missing workspace structure directories (receipts)
  - Rebuild checkpoint views from authoritative database state
  - Create missing safe indexes
  - Repair checkpoint state through atomic flush

RECOVERY REHEARSAL (with --rehearse):
  - Create temporary workspace from current checkpoint
  - Run full diagnostics on temporary workspace
  - Re-export checkpoint from temporary workspace
  - Compare semantic equivalence between original and re-exported content
  - Generate comprehensive report with comparison results
  - Clean up only operation-owned temporary files

STARVATION RECOVERY (with --starvation-recovery):
  - Run SQLite integrity checks on beads.db
  - Verify checkpoint/current.json matches database state
  - Identify assigned open beads and recommend an explicit clear-assignee command
  - Reset stale_since timestamps on beads that appear stuck
  - Release stale in-progress claims
  - Log all repairs to .beads/doctor-recovery.log for audit

STARVATION CHECK (with --starvation-check):
  - Diagnose beads that are open but not appearing in the ready frontier
  - Identify reasons for exclusion (assignees, manual blocks, dependencies, conflicts)
  - Generate detailed report without performing repairs

DOCTOR OUTPUT:
  OK  - Check passed
  WARN - Non-critical issue detected
  FIXED - Issue was repaired (with --repair)

EXIT CODES:
  0 - All checks passed (or repairs successful)
  1 - Internal failure
  3 - Workspace not found or inaccessible
  5 - Integrity failure detected

Doctor never rewrites user data, drops tables, or performs speculative repairs.
For serious integrity issues, recommendations are provided for explicit recovery."
)]
pub struct DoctorOptions {
    /// Attempt automatic repairs
    #[arg(long)]
    pub repair: bool,

    /// Run disposable recovery rehearsal: create temp workspace, run diagnostics, re-export, compare semantic equivalence
    #[arg(long)]
    pub rehearse: bool,

    /// Run starvation check: diagnose beads that are open but not appearing in the ready frontier
    #[arg(long)]
    pub starvation_check: bool,

    /// Run starvation recovery: automatically diagnose and repair common starvation causes
    #[arg(long)]
    pub starvation_recovery: bool,

    /// Run visibility check: compare open bead count against ready frontier query and log discrepancies
    #[arg(long)]
    pub visibility_check: bool,

    /// Force mutations during starvation recovery (default: recommendation-only)
    #[arg(long, requires = "starvation_recovery")]
    pub force: bool,

    /// Diagnostic scopes: store, backup, schema, dependencies, comments,
    /// attempts, secrets, all (default: all)
    #[arg(long, value_delimiter = ',')]
    pub scope: Option<Vec<String>>,

    /// Output diagnostics in JSON format
    #[arg(long)]
    pub json: bool,

    /// Output format. `--format json` is equivalent to `--json` and is the
    /// stable secret-diagnostics contract spelling.
    #[arg(long, value_parser = ["text", "json"])]
    pub format: Option<String>,
}

/// Options for capabilities command
#[derive(Parser, Debug)]
#[command(
    about = "Show capabilities and supported features",
    long_about = "Display versioned capabilities and supported feature sets.

Outputs machine-readable capabilities document describing contract version,
implementation, store layout, supported commands, priorities, statuses,
checkpoint modes and formats, and schema catalog.

EXAMPLES:
  bead capabilities                            # Native capabilities as JSON
  bead capabilities --json                     # Explicit JSON selector
  bead capabilities --profile needle-v1        # NEEDLE v1 contract
  bead capabilities --profile native-v1        # Explicit native profile

Output is always JSON on stdout.

CAPABILITY INFORMATION:
  - Contract version and implementation identifier
  - Store layout version
  - Atomic claim support
  - Priority range and P4 claimability
  - Supported statuses and transitions
  - Checkpoint modes and formats
  - Schema catalog with validation and operation support
  - Complete command inventory
  - auto_flush: reports that this binary publishes a checkpoint
    generation after every successful semantic mutation
  - auto_stage: reports that this binary stages the published
    checkpoint fileset into the Git index after every successful
    publication (ADR-018)

AUTO_FLUSH:
  The additive auto_flush field reports the compiled default, not
  workspace state: a workspace that disables publication through
  checkpoint.auto_flush and an invocation passing --no-auto-flush
  change what the binary does, never what it advertises. The field is
  present and true under the automatic default. Consumers that require
  a current checkpoint must still read `bead sync --status`, which
  remains the only authority on whether this workspace is clean.

AUTO_STAGE:
  The additive auto_stage field (ADR-018) reports the compiled default,
  not workspace state: a workspace that disables staging through
  checkpoint.auto_stage changes what the binary does, never what it
  advertises. The field is present and true under the automatic
  default. Staging runs only after the publication transaction has
  committed, so a staging failure can never un-publish a mutation.

PROFILES:
  - native-v1: Full native capabilities (default)
  - needle-v1: NEEDLE subprocess compatibility contract

SCHEMA CATALOG:
  Each schema entry shows:
  - schema_ref: Immutable schema identifier
  - document_kind: Type of document
  - validate: Schema available for 'bead schema show'
  - consume: Operations accepting this document type
  - emit: Operations producing this document type
  Every catalog identity resolves through 'bead schema show' and is
  explainable through 'bead schema explain' (the field-guide entry's emit
  names that command). consume and emit values name operations, or the
  checkpoint-set-v1 durable fileset tag for documents carried in the
  checkpoint fileset rather than emitted by a single command.

Use this command for capability negotiation and feature detection."
)]
pub struct CapabilitiesOptions {
    /// Profile for capabilities output
    #[arg(long, default_value = "native-v1")]
    pub profile: String,

    /// Output format; capabilities are JSON only
    #[arg(long, default_value = "json")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum SchemaCommand {
    #[command(
        about = "List public schemas",
        long_about = "List every supported public document schema as deterministic JSON.\n\nEntries are sorted by exact schema identity and include document kind, readability, writability, validation support, and consuming or emitting operations."
    )]
    List(SchemaListOptions),
    #[command(
        about = "Show a public JSON Schema",
        long_about = "Emit the immutable JSON Schema Draft 2020-12 document for an exact catalog identity.\n\nSchema resolution is workspace-independent. Unknown identities are usage errors."
    )]
    Show(SchemaShowOptions),
    #[command(
        about = "Explain a public schema",
        long_about = "Explain an exact public schema identity as deterministic typed JSON or Markdown.

The explanation describes ownership, transport, supported operations, and the
schema's public members. The command is read-only and workspace-independent:
it resolves against the same immutable catalog that `bead capabilities`
reports and never opens a workspace.

IDENTITY RESOLUTION:
  - SCHEMA_REF must byte-match an exact catalog identity; discover every
    explainable identity with `bead schema list`
  - The issue, event, and provenance-receipt identities share one native
    field guide that describes all three documents together
  - Every other catalog identity returns a concise explanation of that one
    schema alone
  - The response carries the field-guide artifact identity in schema_ref and
    names the requested identity in describes_schema_refs

FORMATS:
  - json (default): the typed explanation value
  - markdown: a deterministic rendering of that same value (fixed section
    order, LF line endings, no generated timestamp)

EXIT CODES:
  - 0 on success
  - 2 for an unknown identity or an unsupported --format value

EXAMPLES:
  bead schema explain urn:bead-rs:schema:issue:native-v1 --json             # Native field guide as typed JSON
  bead schema explain urn:bead-rs:schema:issue:native-v1 --format markdown  # The same guide rendered as Markdown
  bead schema explain urn:bead-rs:schema:checkpoint-pointer:native-v1       # Concise explanation of one schema
  bead schema list                                                          # Discover every explainable identity"
    )]
    Explain(SchemaExplainOptions),
}

#[derive(Parser, Debug)]
pub struct SchemaListOptions {
    /// Output format
    #[arg(long, value_parser = ["json"], default_value = "json")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

#[derive(Parser, Debug)]
pub struct SchemaShowOptions {
    /// Exact schema identity
    pub schema_ref: String,

    /// Output format
    #[arg(long, value_parser = ["json"], default_value = "json")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

#[derive(Parser, Debug)]
pub struct SchemaExplainOptions {
    /// Exact schema identity
    pub schema_ref: String,

    /// Output format
    #[arg(long, value_parser = ["json", "markdown"], default_value = "json")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

/// Options for query language execution
#[derive(Parser, Debug)]
#[command(
    about = "Execute safe query language queries",
    long_about = "Execute queries using the safe query language (R004).

Queries are specified as JSON files with predicates, sorting, and projection.
This provides a powerful, type-safe alternative to shell filtering while
never exposing raw SQL or private schema details.

QUERY LANGUAGE FEATURES:
  - Predicates: field comparisons (equals, contains, greater than, etc.)
  - Sorting: deterministic multi-field ordering
  - Projection: select specific fields to return
  - Versioned grammar: ensures forward compatibility
  - Safe execution: only whitelisted fields and operators

SUPPORTED FIELDS:
  - id, title, description, notes, priority (0-4)
  - status (open, in_progress, deferred, closed)
  - blocked, assignee, type, created, updated, closed, close_reason

EXAMPLES:
  bead query --file open_high.json                     # Query from a file
  bead query --json '{\"version\":\"v1\"}'                 # Inline query text
  bead query --checkpoint .beads/checkpoint/previous.json --file open_high.json
  bead query --file alice_work.json --output-json      # Machine-readable results
  bead query --file open_high.json --save-as hot       # Save as a named view
  bead query --view hot --output-json                  # Run a saved view
  bead query --list-views                              # List saved views

Note: --json supplies the query document itself. Use --output-json to render
results as JSON. --checkpoint selects a verified historical generation and
always renders an explicitly non-importable JSON archaeology view; saved-view
operations are deliberately unavailable against historical state.

QUERY FORMAT:
  {
    \"version\": \"v1\",
    \"predicates\": [
      {\"field\": \"status\", \"operator\": \"=\", \"value\": \"open\"},
      {\"field\": \"priority\", \"operator\": \">=\", \"value\": 2}
    ],
    \"sort\": [
      {\"field\": \"priority\", \"direction\": \"asc\"}
    ],
    \"limit\": 100
  }

OPERATORS:
  - =, !=, >, <, >=, <=  (numeric and string comparison)
  - contains, starts_with, ends_with  (string matching)
  - is_null, not_null  (null checking)

The query command never exposes raw SQL or internal schema details.
All field names are validated against a public whitelist."
)]
pub struct QueryOptions {
    /// Query specification file (JSON format)
    #[arg(long)]
    pub file: Option<String>,

    /// Query specification as inline JSON
    #[arg(long)]
    pub json: Option<String>,

    /// Verified historical checkpoint artifact (pointer, manifest, or monolithic object)
    #[arg(long)]
    pub checkpoint: Option<String>,

    /// Output results in JSON format
    #[arg(long)]
    pub output_json: bool,

    /// Save query as a named view
    #[arg(long)]
    pub save_as: Option<String>,

    /// List all saved views
    #[arg(long)]
    pub list_views: bool,

    /// Execute a saved view
    #[arg(long)]
    pub view: Option<String>,

    /// Delete a saved view
    #[arg(long)]
    pub delete_view: Option<String>,
}

/// Options for the changes command
#[derive(Parser, Debug)]
#[command(
    about = "Access cursor-based change feed for incremental local synchronization",
    long_about = "Read the append-only change feed so a consumer can catch up incrementally.

Each mutation appends an event with a monotonically increasing sequence number.
A cursor records how far a consumer has read, so it can resume without rescanning
the whole workspace. Cursors are only meaningful against the snapshot identity
that issued them; if the workspace is restored from a checkpoint the identity
changes and old cursors must be revalidated.

EXAMPLES:
  bead changes --latest                  # Current cursor position
  bead changes --since 42 --json         # Events after sequence 42
  bead changes --snapshot                # Snapshot identity of this workspace
  bead changes --validate <CURSOR>       # Check a cursor for gaps
  bead changes --since 42 --strict       # Strict cursor contract

Exactly one of --latest, --since, --snapshot, or --validate is expected.
This feed is local to the workspace; bead-rs performs no network access."
)]
pub struct ChangesOptions {
    /// Get changes since this cursor position (sequence number or cursor string)
    #[arg(long)]
    pub since: Option<String>,

    /// Get the latest cursor position for tracking
    #[arg(long)]
    pub latest: bool,

    /// Get the current snapshot identity
    #[arg(long)]
    pub snapshot: bool,

    /// Validate a cursor and check for gaps
    #[arg(long)]
    pub validate: Option<String>,

    /// Apply the strict cursor contract (V2)
    ///
    /// By default cursors ahead of the event stream are accepted for
    /// compatibility with existing fixtures. Under --strict a cursor ahead
    /// of the advertised watermark is refused and requests resynchronization
    /// from a full checkpoint; negative sequences are rejected either way.
    #[arg(long)]
    pub strict: bool,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Read the audit history for one issue.
#[derive(Parser, Debug)]
#[command(
    about = "List events for one issue in commit order",
    long_about = "List one issue's audit events in commit order, including closed issues.\n\nEach line shows time, actor, kind, revision, and changed fields. --json emits one array. Historical redactions show only the fixed marker, never prior values.\n\nUse `bead changes` for the workspace-wide cursor feed, or `bead why --id ID` for the issue's current state and readiness."
)]
pub struct HistoryOptions {
    /// Issue ID
    pub id: String,

    /// Output one JSON array
    #[arg(long)]
    pub json: bool,
}

/// Options for the why explanation command (R023)
#[derive(Parser, Debug)]
#[command(
    about = "Explain issue state, readiness, blockers, and legal operations",
    long_about = "Provide comprehensive explanation of why an issue is in its current state,
what operations are legal, and what factors affect its claim ranking.

This command gives humans and agents one entry point for understanding issue state,
readiness, active blockers, claim-ranking factors, and legal next operations. It calls
the same domain evaluators and reason codes used by R001 (decision traces) and
R019 (intelligent scheduling) to ensure consistency across all diagnostic interfaces.

EXAMPLES:
  bead why --id bead-123abc456789def           # Human-readable explanation
  bead why --id bead-123abc456789def --json    # Machine-readable JSON output

EXPLANATION COVERAGE:
  - Effective vs base status (blocked vs open/in_progress/closed)
  - Ready frontier analysis (unassigned, no manual block, no active blockers)
  - Active blocker analysis with blocker details
  - Claim ranking factors (priority, age, rotation, attempt tier, graph impact)
  - Legal operations list with validity checks and command examples
  - Close record: close time, closer, and latest close reason in the Timing section
  - Reuse of R001 reason codes and R019 scheduling metrics

OUTPUT FORMAT:
  Human-readable: Multi-section text with clear headers and actionable insights
  JSON (--json): Structured WhyExplanation with all analysis components

The command fails with exit code 3 if the issue is not found."
)]
pub struct WhyOptions {
    /// Issue ID to explain
    #[arg(long)]
    pub id: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for analyze-exclusion command
#[derive(Parser, Debug)]
#[command(
    about = "Analyze bead exclusion from ready frontier",
    long_about = "Analyze beads and determine why they are excluded from the ready frontier."
)]
pub struct AnalyzeExclusionOptions {
    /// Output in JSON format
    #[arg(long)]
    pub json: bool,

    /// Maximum number of open beads to analyze (0-999999)
    #[arg(long, default_value = "100")]
    pub limit: i64,

    /// Attach analysis as a comment to the specified bead ID
    #[arg(long)]
    pub attach: Option<String>,

    /// Include SQL query in output
    #[arg(long)]
    pub show_sql: bool,

    /// Suppress auto-checkpoint publication for this invocation
    #[arg(long)]
    pub no_auto_flush: bool,
}

/// Options for analyze-priority-inversions command
#[derive(Parser, Debug)]
#[command(
    about = "Report priority inversions on the ready frontier",
    long_about = "Report ready prerequisites whose declared priority is numerically higher \
(worse) than the open P0 beads they actively block."
)]
pub struct AnalyzePriorityInversionsOptions {
    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Cross-profile semantic comparison (R020)
#[derive(clap::Args, Debug)]
#[command(
    about = "Compare issue representation across two profiles",
    long_about = "Compare how an issue is represented in two different profiles.
Reports preserved, transformed, omitted, and unsupported semantic fields.
This is a read-only operation that never writes to the database.

EXAMPLES:
  bead compare --id bead-1234567890abcdef --source native-v1 --target needle-v1
  bead compare --id bead-1234567890abcdef --source needle-v1 --target native-v1 --json

The command fails with exit code 3 if the issue is not found,
or exit code 2 if either profile is not supported."
)]
pub struct CompareOptions {
    /// Issue ID to compare
    #[arg(long)]
    pub id: String,

    /// Source profile name
    #[arg(long)]
    pub source: String,

    /// Target profile name
    #[arg(long)]
    pub target: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// External reference management commands (R011)
#[derive(Subcommand, Debug)]
pub enum RefCommand {
    /// Add an external reference to an issue
    #[command(
        about = "Add an external reference to an issue",
        long_about = "Add a namespaced external reference to an issue (idempotent).

Adds a generic (namespace, key, value) reference such as tracker IDs or
commit identifiers. Does not replace native bead IDs or resolve anything
over the network. Namespace-scoped uniqueness supports reliable deduplication
and cross-tool recognition.

EXAMPLES:
  bead ref add --id bead-123abc456789def --namespace github --key issue-number --value 12345
  bead ref add --id ID --namespace gitlab --key mr-iid --value 42
  bead ref add --id ID --namespace jira --key ticket --value PROJ-001

NAMING RULES:
  - Namespace: 1-64 chars, lowercase letters/numbers/hyphens/underscores, must start with letter
  - Key: 1-128 chars, no control characters
  - Value: 1-512 chars, no control characters

COMMON NAMESPACES:
  - github: GitHub issues, PRs, commits
  - gitlab: GitLab merge requests, issues
  - jira: JIRA tickets
  - tracker: Generic issue trackers
  - vcs: Version control systems

USE CASES:
  - Link issues to external tracker tickets
  - Reference commit hashes or PR numbers
  - Cross-tool issue correlation and deduplication
  - External system integration without network dependencies

The command validates all inputs and creates the reference atomically."
    )]
    Add(RefAddOptions),

    /// Remove an external reference from an issue
    #[command(
        about = "Remove an external reference from an issue",
        long_about = "Remove a namespaced external reference from an issue (idempotent).

Removes the specified external reference from the issue. If the reference
does not exist, the command succeeds without making changes.

EXAMPLES:
  bead ref remove --id bead-123abc456789def --namespace github --key issue-number
  bead ref remove --id ID --namespace gitlab --key mr-id

IDEMPOTENCY:
  Removing a non-existent reference succeeds without error.
  This makes external reference management safe and declarative.

NAMESPACE-SCOPED:
  References are identified by (issue_id, namespace, key) combination.
  The same namespace can have different keys for the same issue."
    )]
    Remove(RefRemoveOptions),

    /// List external references for an issue
    #[command(
        about = "List external references for an issue",
        long_about = "List all external references for an issue.

Shows all namespaced external references attached to the issue, sorted
by namespace and key for consistent output.

EXAMPLES:
  bead ref list --id bead-123abc456789def
  bead ref list --id ID --json

OUTPUT FORMAT:
  Human-readable format shows namespace, key, and value for each reference.
  JSON format provides structured data for automation.

  --json: Output in compact JSON format"
    )]
    List(RefListOptions),

    /// Find issues by external reference
    #[command(
        about = "Find issues by external reference",
        long_about = "Find issues that have a specific external reference value.

Supports cross-tool recognition by finding all issues that reference the
same external identifier. This enables deduplication and correlation across
different tools and namespaces.

EXAMPLES:
  bead ref find --namespace github --value 12345
  bead ref find --namespace jira --value PROJ-001 --json

CROSS-TOOL RECOGNITION:
  - Multiple issues can reference the same external identifier
  - Enables detection of duplicate work across systems
  - Supports correlation without network access
  - Namespace-scoped to avoid false matches

OUTPUT:
  Returns a list of issue IDs that have the specified reference.
  Empty list if no matching issues are found."
    )]
    Find(RefFindOptions),
}

/// Options for adding an external reference
#[derive(Parser, Debug)]
pub struct RefAddOptions {
    /// Issue ID
    #[arg(long)]
    pub id: String,

    /// Reference namespace (e.g., github, gitlab, jira)
    #[arg(long)]
    pub namespace: String,

    /// Reference key (e.g., issue-number, mr-id, ticket)
    #[arg(long)]
    pub key: String,

    /// Reference value (e.g., 12345, abc123, PROJ-001)
    #[arg(long)]
    pub value: String,
}

/// Options for removing an external reference
#[derive(Parser, Debug)]
pub struct RefRemoveOptions {
    /// Issue ID
    #[arg(long)]
    pub id: String,

    /// Reference namespace
    #[arg(long)]
    pub namespace: String,

    /// Reference key
    #[arg(long)]
    pub key: String,
}

/// Options for listing external references
#[derive(Parser, Debug)]
pub struct RefListOptions {
    /// Issue ID
    #[arg(long)]
    pub id: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for finding issues by external reference
#[derive(Parser, Debug)]
pub struct RefFindOptions {
    /// Reference namespace
    #[arg(long)]
    pub namespace: String,

    /// Reference value
    #[arg(long)]
    pub value: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Manifest bulk-transaction commands (R033)
#[derive(Subcommand, Debug)]
pub enum ManifestCommand {
    /// Report a manifest's full semantic delta without mutating anything
    #[command(
        name = "dry-run",
        about = "Report a manifest's full semantic delta without mutating anything",
        long_about = "Validate and execute a manifest inside one transaction that is
always rolled back.

The report is exact: document validation failures, not-found targets,
transition refusals, revision and lease guards, and cycle detection all fire
against the same pinned snapshot a commit would run on, so a dry-run that
succeeds commits. Nothing is written: no event is appended durably, no
sequence advances, no checkpoint generation is published. Created IDs in the
report are provisional -- only a commit's result map carries real IDs;
correlate through the create's local_id.

  bead manifest dry-run --input plan.json
  bead manifest dry-run --input plan.json --json    # Machine-readable delta"
    )]
    DryRun(ManifestOpOptions),

    /// Apply every manifest operation in one all-or-none transaction
    #[command(
        about = "Apply every manifest operation in one all-or-none transaction",
        long_about = "Execute a manifest's operations in array order inside one SQLite
transaction and commit exactly once.

Any failure rolls back everything: no partial issue, label, edge, event,
lock, or revision survives. Because the whole manifest is one command
invocation committing one transaction, the automatic post-commit chokepoint
publishes at most one checkpoint generation covering the entire manifest --
N commands would publish N generations, one manifest publishes one. A
manifest that changes nothing semantic publishes no generation at all.
Publication failures after the commit are the standard split outcome: the
manifest stays committed, exit 6, and 'bead sync flush-only' is the remedy.

  bead manifest commit --input plan.json
  bead manifest commit --input plan.json --json   # result map with real IDs"
    )]
    Commit(ManifestOpOptions),
}

/// Options shared by `manifest dry-run` and `manifest commit`: the two
/// subcommands differ only in what the transaction does at the end, so
/// they take the same arguments.
#[derive(Parser, Debug)]
pub struct ManifestOpOptions {
    /// Path to the manifest JSON file
    #[arg(long)]
    pub input: String,

    /// Output format: text or json
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,
}

/// Structured data commands
#[derive(Subcommand, Debug)]
pub enum DataCommand {
    Set(DataSetOptions),

    Get(DataGetOptions),

    List(DataListOptions),

    Remove(DataRemoveOptions),
}

/// Options for setting structured data
#[derive(Parser, Debug)]
#[command(
    about = "Set a structured data value for an issue",
    long_about = "Set or replace a JSON value for a specific namespace with schema governance.

Sets or replaces the structured data value for the specified namespace and issue.
Each namespace is governed by its own immutable schema reference, enabling controlled
extension of issue data without arbitrary field proliferation.

EXAMPLES:
  bead data set --id bead-123abc456789def --namespace config --schema-ref schema:v1 --value '{\"setting\": \"value\"}'
  bead data set --id ID --namespace metrics --schema-ref schema:metrics --value '{\"count\": 42}'
  bead data set --id ID --namespace state --schema-ref schema:state --value-file state.json
  bead data set --id ID --namespace state --schema-ref schema:state --value-file -

SCHEMA GOVERNANCE:
  - Each namespace has an immutable schema reference identifier
  - Unknown schemas are preserved for interchange but fail closed for mutation
  - Schema references enable validation and consumer negotiation

NAMING RULES:
  - Namespace: 1-64 chars, lowercase letters/numbers/hyphens/underscores, must start with letter
  - Schema reference: 1-512 chars, non-empty

ATOMICITY:
  - Set operations are atomic and crash-safe
  - Replaces existing values for the same namespace
  - Validates that the issue exists before setting data

USE CASES:
  - Add structured configuration data to issues
  - Store metrics and measurements
  - Attach schema-governed metadata
  - Extend issue data without API changes"
)]
pub struct DataSetOptions {
    /// Issue ID
    #[arg(long)]
    pub id: String,

    /// Data namespace (e.g., config, metrics, state)
    #[arg(long)]
    pub namespace: String,

    /// Schema reference (immutable identifier for the data schema)
    #[arg(long)]
    pub schema_ref: String,

    /// JSON value to set (exactly one of --value and --value-file is required)
    #[arg(
        long,
        required_unless_present = "value_file",
        conflicts_with = "value_file"
    )]
    pub value: Option<String>,

    /// Read the JSON value from a UTF-8 file, or - for standard input
    #[arg(long, value_name = "PATH")]
    pub value_file: Option<std::path::PathBuf>,
}

/// Options for getting structured data
#[derive(Parser, Debug)]
#[command(
    about = "Get a structured data value from an issue",
    long_about = "Retrieve the JSON value and schema reference for a specific namespace.

Returns both the schema reference and the JSON value for the specified namespace.
If the namespace does not exist for the issue, returns a not-found error.

EXAMPLES:
  bead data get --id bead-123abc456789def --namespace config
  bead data get --id ID --namespace metrics --json

OUTPUT FORMAT:
  Human-readable format shows the schema reference and formatted JSON value.
  JSON format provides structured data with schema_ref and value fields."
)]
pub struct DataGetOptions {
    /// Issue ID
    #[arg(long)]
    pub id: String,

    /// Data namespace
    #[arg(long)]
    pub namespace: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for listing structured data
#[derive(Parser, Debug)]
#[command(
    about = "List all structured data namespaces for an issue",
    long_about = "List all namespaces and their schema references for an issue.

Shows all structured data namespaces attached to the issue, sorted alphabetically
by namespace for consistent output. Each entry includes the namespace and its
governing schema reference.

EXAMPLES:
  bead data list --id bead-123abc456789def
  bead data list --id ID --json

OUTPUT FORMAT:
  Human-readable format shows namespace and schema reference for each entry.
  JSON format provides structured array of objects with namespace and schema_ref."
)]
pub struct DataListOptions {
    /// Issue ID
    #[arg(long)]
    pub id: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for removing structured data
#[derive(Parser, Debug)]
#[command(
    about = "Remove a structured data value from an issue",
    long_about = "Remove a structured data value from an issue (idempotent).

Removes the structured data value for the specified namespace and issue.
If the namespace does not exist, the command succeeds without making changes.

EXAMPLES:
  bead data remove --id bead-123abc456789def --namespace config
  bead data remove --id ID --namespace metrics

IDEMPOTENCY:
  Removing a non-existent namespace succeeds without error.
  This makes structured data management safe and declarative.

ATOMICITY:
  - Remove operations are atomic and crash-safe
  - Only affects the specified namespace
  - Validates that the issue exists before removal"
)]
pub struct DataRemoveOptions {
    /// Issue ID
    #[arg(long)]
    pub id: String,

    /// Data namespace
    #[arg(long)]
    pub namespace: String,
}

/// Recurrence template commands
#[derive(Subcommand, Debug)]
pub enum RecurrenceCommand {
    Create(RecurrenceCreateOptions),

    Show(RecurrenceShowOptions),

    List(RecurrenceListOptions),

    Delete(RecurrenceDeleteOptions),

    Materialize(RecurrenceMaterializeOptions),

    History(RecurrenceHistoryOptions),
}

/// Policy validation subcommands
#[derive(Subcommand, Debug)]
pub enum PolicyCommand {
    /// Validate workspace policy and scheduling configuration
    #[command(
        name = "check",
        about = "Validate workspace policy and scheduling configuration",
        long_about = "Diagnose contradictory, unreachable, redundant, and ineffective scheduling
or retention configuration without making any changes to the workspace.

This command performs comprehensive validation of:
  - Scheduling policy configuration and parameters
  - Retention and aging settings
  - Dependency and readiness rules
  - Version compatibility issues

Policy lint is purely advisory and will never make a bead eligible or ineligible.
It only identifies potential configuration issues that may affect behavior.

EXAMPLES:
  bead policy check
  bead policy check --format json"
    )]
    Check(PolicyCheckOptions),
}

/// Options for policy check command
#[derive(Parser, Debug)]
pub struct PolicyCheckOptions {
    /// Output format (text or json)
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Alias for --format json
    #[arg(long)]
    pub json: bool,

    /// Scheduling policy to validate (defaults to current workspace policy)
    #[arg(long)]
    pub policy: Option<String>,

    /// Policy version to validate (defaults to current workspace version)
    #[arg(long)]
    pub policy_version: Option<String>,
}

/// Options for creating a recurrence template
#[derive(Parser, Debug)]
#[command(
    about = "Create a new recurrence template",
    long_about = "Create an immutable recurrence template that defines how recurring issues should be created.

Templates define the structure for recurring issues including title templates, default priority,
issue type, and labels. Individual occurrences are created explicitly through the materialize
command, not automatically on schedules.

EXAMPLES:
  bead recurrence create --id template-001 --title 'Daily Review' --base-title-template 'Daily Review {n}' --priority 2
  bead recurrence create --id weekly-planning --title 'Weekly Planning' --base-title-template 'Week {n} Planning' --labels 'weekly,planning'"
)]
pub struct RecurrenceCreateOptions {
    /// Template ID
    #[arg(long)]
    pub id: String,

    /// Template title
    #[arg(long)]
    pub title: String,

    /// Template description
    #[arg(long)]
    pub description: Option<String>,

    /// Title template for occurrences (use {n} for sequence number)
    #[arg(long)]
    pub base_title_template: String,

    /// Description template for occurrences
    #[arg(long)]
    pub base_description: Option<String>,

    /// Priority for created issues (0-4, default 2)
    #[arg(long)]
    pub priority: Option<i64>,

    /// Issue type for created issues (default 'task')
    #[arg(long)]
    pub issue_type: Option<String>,

    /// Comma-separated list of labels to apply to occurrences
    #[arg(long)]
    pub labels: Option<String>,
}

/// Options for showing a recurrence template
#[derive(Parser, Debug)]
#[command(
    about = "Show a recurrence template",
    long_about = "Display detailed information about a specific recurrence template including
its configuration and materialization history."
)]
pub struct RecurrenceShowOptions {
    /// Template ID
    #[arg(long)]
    pub id: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for listing recurrence templates
#[derive(Parser, Debug)]
#[command(
    about = "List all recurrence templates",
    long_about = "List all recurrence templates in the workspace with their basic configuration
and occurrence counts."
)]
pub struct RecurrenceListOptions {
    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for deleting a recurrence template
#[derive(Parser, Debug)]
#[command(
    about = "Delete a recurrence template",
    long_about = "Delete a recurrence template and its materialization history.
This operation is irreversible and will remove all tracking of the template's occurrences."
)]
pub struct RecurrenceDeleteOptions {
    /// Template ID
    #[arg(long)]
    pub id: String,
}

/// Options for materializing the next occurrence
#[derive(Parser, Debug)]
#[command(
    about = "Materialize the next occurrence from a template",
    long_about = "Create the next occurrence in the recurrence series as a new issue.
Each occurrence carries a stable series reference and the created issue ID.

This is an explicit operation - bead-rs never automatically creates occurrences on schedules.
External schedulers should call this command when they want a new occurrence created.

EXAMPLES:
  bead recurrence materialize --id template-001
  bead recurrence materialize --id daily-review --actor scheduler-1"
)]
pub struct RecurrenceMaterializeOptions {
    /// Template ID
    #[arg(long)]
    pub id: String,

    /// Actor performing the materialization
    #[arg(long)]
    pub actor: Option<String>,
}

/// Options for showing materialization history
#[derive(Parser, Debug)]
#[command(
    about = "Show materialization history for a template",
    long_about = "Display the complete materialization history for a recurrence template,
showing all created occurrences with their sequence numbers and timestamps."
)]
pub struct RecurrenceHistoryOptions {
    /// Template ID
    #[arg(long)]
    pub id: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

/// Options for the watchdog command
#[derive(Parser, Debug)]
#[command(
    about = "Monitor bead claims for stale work",
    long_about = "Watchdog monitors in_progress beads and reports claims that appear stuck.

A bead is considered stuck if:
  - It has been in_progress for longer than the threshold (default: 4 hours)
  - Its lease has expired, or --force requests reporting regardless of lease

The watchdog checks process liveness by searching for the assignee name in the
process table. If the worker is dead, the bead is automatically released back to
the ready frontier. All auto-releases are logged to .beads/watchdog-releases.jsonl.

EXAMPLES:
  bead watchdog --dry-run                                 # Report stale claims
  bead watchdog --threshold 8h                            # Use 8-hour threshold
  bead watchdog --threshold 2h --force                     # Report all stale claims
  bead watchdog --json                                     # Machine-readable output"
)]
pub struct WatchdogOptions {
    /// Maximum age of an in_progress bead before it's considered stale (default: 4h)
    #[arg(long, default_value = "4h")]
    pub threshold: String,

    /// Only report stale claims; never mutate
    #[arg(long)]
    pub dry_run: bool,

    /// Include stale claims whose leases remain valid
    #[arg(long)]
    pub force: bool,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_parsing() {
        // Test init command
        let cli = Cli::try_parse_from(["bead", "init"]).unwrap();
        matches!(cli.command, Command::Init(_));

        // Test init with custom prefix
        let cli = Cli::try_parse_from(["bead", "init", "--prefix", "custom"]).unwrap();
        if let Command::Init(opts) = cli.command {
            assert_eq!(opts.prefix, "custom");
        } else {
            panic!("Expected Init command");
        }
    }

    #[test]
    fn test_cli_help() {
        // Just ensure help doesn't panic
        let _ = Cli::try_parse_from(["bead", "--help"]);
    }
}
