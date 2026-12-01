#![forbid(unsafe_code)]

mod cli;
mod cli_checkpoint_guard;
mod cli_history;
mod cli_secret_scan;
mod error;
mod fleet;
mod model;
#[allow(dead_code)]
mod profile;
#[allow(dead_code, unused_imports)]
mod scan;
mod service;
mod store;

use crate::cli::{Cli, Command};
use crate::error::{Error, Result};

use crate::service::claim::ClaimResult;
use crate::service::policy::{validate_workspace_policy, WorkspaceConfig};
use crate::service::scheduling::SchedulingPolicy;
use crate::store::Store;
use clap::{CommandFactory, Parser};
use rusqlite::{Transaction, TransactionBehavior};
use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = rewrite_bare_issue_id(std::env::args_os().collect());
    let args = match normalize_positional_id(args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("bead: {message}");
            return ExitCode::from(2);
        }
    };
    let args = match normalize_output_selector_arguments(args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("bead: {}", Error::cli_usage(message));
            return ExitCode::from(2);
        }
    };

    // Parse CLI arguments
    // Use try_parse() so the `comment add` near-miss can add its R037-style
    // remedy before clap's own unrecognized-subcommand diagnostic; err.exit()
    // preserves clap's behavior for --help, --version, and every other
    // parse failure.
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            report_comment_add_near_miss();
            error.exit();
        }
    };

    if let Command::Claim(opts) = &cli.command {
        if opts.id.is_some() && (opts.renew_lease || opts.fencing_token.is_some()) {
            eprintln!(
                "bead: claim ID claims new work and cannot be combined with --renew-lease or --fencing-token"
            );
            return ExitCode::from(2);
        }
    }

    // Execute command
    let result = execute_command(cli);

    match result {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("bead: {err}");
            ExitCode::from(err.exit_code() as u8)
        }
    }
}

/// Alias the first issue-shaped positional token to a leaf command's required
/// `--id`. Clap's command metadata determines the covered leaves, so adding a
/// future required single-ID option also adds the alias without a second list.
fn normalize_positional_id(mut args: Vec<OsString>) -> std::result::Result<Vec<OsString>, String> {
    let Some((command, path)) = selected_clap_command(&args) else {
        return Ok(args);
    };
    if !command
        .get_arguments()
        .any(|argument| argument.get_long() == Some("id") && argument.is_required_set())
    {
        return Ok(args);
    }

    let mut positional = None;
    let mut option_id = None;
    let mut delimiter = None;
    let root = Cli::command();
    let mut path_index = 0;
    let mut index = 1;
    while index < args.len() {
        let Some(token) = args[index].to_str() else {
            return Ok(args);
        };
        if token == "--" {
            // A positional ID after `--` is still a positional ID.
            delimiter = Some(index);
            index += 1;
            if let Some(value) = args.get(index).and_then(|value| value.to_str()) {
                if looks_like_issue_id(value) {
                    positional = Some((index, value.to_string()));
                }
            }
            break;
        }
        if let Some(long) = token.strip_prefix("--") {
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            if name == "id" {
                option_id = attached
                    .map(str::to_string)
                    .or_else(|| args.get(index + 1)?.to_str().map(str::to_string));
            }
            let argument = command
                .get_arguments()
                .chain(root.get_arguments())
                .find(|argument| argument.get_long() == Some(name));
            if argument.is_none() && name != "format" {
                return Ok(args);
            }
            let takes_value = name == "format"
                || argument.is_some_and(|argument| argument.get_action().takes_values());
            index += if takes_value && attached.is_none() {
                2
            } else {
                1
            };
            continue;
        }
        if token.starts_with('-') && token != "-" {
            let short = token.chars().nth(1);
            let argument = short.and_then(|short| {
                command
                    .get_arguments()
                    .chain(root.get_arguments())
                    .find(|argument| argument.get_short() == Some(short))
            });
            let Some(argument) = argument else {
                return Ok(args);
            };
            let takes_value = argument.get_action().takes_values();
            index += if takes_value && token.len() == 2 {
                2
            } else {
                1
            };
            continue;
        }
        if path
            .get(path_index)
            .is_some_and(|component| component == token)
        {
            path_index += 1;
        } else if path_index == path.len() && looks_like_issue_id(token) {
            positional = Some((index, token.to_string()));
        } else if path_index == path.len() {
            return Ok(args);
        }
        index += 1;
    }

    if let Some((index, value)) = positional {
        if let Some(option) = option_id {
            if option != value {
                return Err(format!(
                    "both --id and positional issue ID given and they differ: '--id {option}' vs '{value}'"
                ));
            }
            args.remove(index);
        } else {
            if let Some(delimiter_index) = delimiter {
                args.remove(delimiter_index);
                let index = index - 1;
                args.splice(index..index, [OsString::from("--id")]);
                return Ok(args);
            }
            args.splice(index..index, [OsString::from("--id")]);
        }
    }
    Ok(args)
}

/// Normalize the shared JSON output selectors before Clap parses a
/// command-specific option set. Existing command handlers remain the single
/// implementation of each JSON renderer.
fn normalize_output_selector_arguments(
    mut args: Vec<OsString>,
) -> std::result::Result<Vec<OsString>, String> {
    let Some((command, path)) = selected_clap_command(&args) else {
        return Ok(args);
    };
    let has_json = command
        .get_arguments()
        .any(|argument| argument.get_long() == Some("json"));
    let has_format = command
        .get_arguments()
        .any(|argument| argument.get_long() == Some("format"));

    if command.get_name() == "query" {
        if let Some((start, end, format)) = explicit_format(&args) {
            if format != "json" {
                return Err(format!(
                    "unsupported output format '{format}'; use --format json"
                ));
            }
            if args.iter().any(|arg| arg == "--output-json") {
                args.drain(start..end);
            } else {
                args.splice(start..end, [OsString::from("--output-json")]);
            }
        }
        return Ok(args);
    }

    let has_json_flag = args.iter().any(|arg| arg == "--json");
    let format = explicit_format(&args);

    if is_always_json_command(&path) {
        if let Some((start, end, value)) = format {
            if value != "json" {
                return Err(if has_json_flag {
                    "conflicting output format selectors".to_string()
                } else {
                    format!("unsupported output format '{value}'; use --format json")
                });
            }
            args.drain(start..end);
        }
        if has_json_flag {
            let json_index = args.iter().position(|arg| arg == "--json").unwrap();
            args.remove(json_index);
        }
        return Ok(args);
    }

    match (has_json, has_format) {
        (true, false) => {
            if let Some((start, end, value)) = format {
                if value != "json" {
                    return Err(if has_json_flag {
                        "conflicting output format selectors".to_string()
                    } else {
                        format!("unsupported output format '{value}'; use --format json")
                    });
                }
                if has_json_flag {
                    args.drain(start..end);
                } else {
                    args.splice(start..end, [OsString::from("--json")]);
                }
            }
        }
        (false, true) => {
            if has_json_flag {
                if let Some((_, _, value)) = format.as_ref() {
                    if value != "json" {
                        return Err("conflicting output format selectors".to_string());
                    }
                    let json_index = args.iter().position(|arg| arg == "--json").unwrap();
                    args.remove(json_index);
                } else {
                    let json_index = args.iter().position(|arg| arg == "--json").unwrap();
                    args.splice(
                        json_index..json_index + 1,
                        [OsString::from("--format"), OsString::from("json")],
                    );
                }
            }
        }
        (true, true) => {
            if has_json_flag {
                if let Some((_, _, value)) = format {
                    if value != "json" {
                        return Err("conflicting output format selectors".to_string());
                    }
                    // Keep the command's native format option as the one
                    // renderer selector. The declared --json flag exists so
                    // it is discoverable in help, but it is normalized away.
                    let json_index = args.iter().position(|arg| arg == "--json").unwrap();
                    args.remove(json_index);
                } else {
                    let json_index = args.iter().position(|arg| arg == "--json").unwrap();
                    args.splice(
                        json_index..json_index + 1,
                        [OsString::from("--format"), OsString::from("json")],
                    );
                }
            }
        }
        (false, false) => {}
    }

    Ok(args)
}

/// Rewrite `bead <ID>` into `bead show <ID>` before Clap ever sees the
/// arguments. A subcommand name always wins: this only fires when the first
/// positional token is not a recognized top-level subcommand (or alias) and
/// has the generic issue-ID shape `<prefix>-<hex>` (e.g. `bead-4a22b394`). A
/// token that is neither is left untouched, so Clap reports its own ordinary
/// "unrecognized subcommand" usage error for it.
fn rewrite_bare_issue_id(args: Vec<OsString>) -> Vec<OsString> {
    let command = Cli::command();
    let mut index = 1;

    while index < args.len() {
        let Some(token) = args[index].to_str() else {
            return args;
        };
        if token == "--" {
            return args;
        }
        if let Some(long) = token.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            let attached_value = long.contains('=');
            let consumes_value = command
                .get_arguments()
                .find(|argument| argument.get_long() == Some(name))
                .is_some_and(|argument| argument.get_action().takes_values());
            if consumes_value && !attached_value {
                index += 1;
            }
            index += 1;
            continue;
        }
        if let Some(shorts) = token.strip_prefix('-') {
            if token != "-" {
                if let Some(short) = shorts.chars().next() {
                    let consumes_value = command
                        .get_arguments()
                        .find(|argument| argument.get_short() == Some(short))
                        .is_some_and(|argument| argument.get_action().takes_values());
                    if consumes_value && shorts.chars().count() == 1 {
                        index += 1;
                    }
                }
                index += 1;
                continue;
            }
        }

        // First positional token: a known subcommand name always wins.
        if command.find_subcommand(token).is_some() {
            return args;
        }
        if looks_like_issue_id(token) {
            let mut args = args;
            args.insert(index, OsString::from("show"));
            return args;
        }
        return args;
    }

    args
}

/// A generic, syntactic issue-ID shape: a non-empty alphanumeric prefix, a
/// `-`, and a hex suffix of at least 4 characters. This matches every ID
/// `generate_issue_id` produces (`<prefix>-<8 lowercase hex chars>`) without
/// requiring a workspace lookup during argument preprocessing.
fn looks_like_issue_id(token: &str) -> bool {
    let Some((prefix, suffix)) = token.rsplit_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.chars().all(|c| c.is_ascii_alphanumeric())
        && suffix.len() >= 4
        && suffix.chars().all(|c| c.is_ascii_hexdigit())
}

/// Find the leaf Clap command selected in the raw argument vector. Argument
/// metadata lets global and command options consume their values without
/// mistaking those values for nested subcommands.
fn selected_clap_command(args: &[OsString]) -> Option<(clap::Command, Vec<String>)> {
    let mut command = Cli::command();
    let mut selected = false;
    let mut path = Vec::new();
    let mut index = 1;

    while index < args.len() {
        let token = args[index].to_str()?;
        if token == "--" {
            break;
        }
        if let Some(long) = token.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            let attached_value = long.contains('=');
            let consumes_value = command
                .get_arguments()
                .find(|argument| argument.get_long() == Some(name))
                .is_some_and(|argument| argument.get_action().takes_values());
            if consumes_value && !attached_value {
                index += 1;
            }
            index += 1;
            continue;
        }
        if let Some(shorts) = token.strip_prefix('-') {
            if let Some(short) = shorts.chars().next() {
                let consumes_value = command
                    .get_arguments()
                    .find(|argument| argument.get_short() == Some(short))
                    .is_some_and(|argument| argument.get_action().takes_values());
                if consumes_value && shorts.chars().count() == 1 {
                    index += 1;
                }
            }
            index += 1;
            continue;
        }
        if let Some(subcommand) = command.find_subcommand(token) {
            path.push(subcommand.get_name().to_string());
            command = subcommand.clone();
            selected = true;
            index += 1;
        } else if selected {
            break;
        } else {
            index += 1;
        }
    }

    selected.then_some((command, path))
}

/// Commands whose result is always JSON have no existing selector to route to
/// a renderer. Accept the shared spellings as no-op selectors for those
/// already machine-readable results.
fn is_always_json_command(path: &[String]) -> bool {
    matches!(
        path,
        [parent, child]
            if (parent == "sync" && matches!(child.as_str(), "diff" | "bisect"))
                || (parent == "resource" && matches!(child.as_str(), "add" | "remove"))
    )
}

/// Return the explicit `--format VALUE` or `--format=VALUE` selector, if any.
fn explicit_format(args: &[OsString]) -> Option<(usize, usize, String)> {
    for (index, argument) in args.iter().enumerate().skip(1) {
        let token = argument.to_str()?;
        if let Some(value) = token.strip_prefix("--format=") {
            return Some((index, index + 1, value.to_string()));
        }
        if token == "--format" {
            let value = args.get(index + 1)?.to_str()?.to_string();
            return Some((index, index + 2, value));
        }
    }
    None
}

/// Everything the post-commit publication chokepoint needs to decide
/// whether the invocation that is about to run committed semantic state.
struct PublicationProbe {
    /// Workspace the command will run against
    config: store::WorkspaceConfig,
    /// Resolved checkpoint configuration, or the error that prevents
    /// publication. Retaining the error lets read-only commands remain usable
    /// while a semantic mutation reports the required split outcome instead
    /// of silently leaving the checkpoint behind.
    checkpoint_config: anyhow::Result<service::CheckpointConfig>,
    /// Live event sequence before dispatch
    sequence_before: i64,
    explicit_recovery: bool,
}

/// Resolve whether this invocation publishes a checkpoint generation after
/// its command commits (plan 6.2.1, ADR-003).
///
/// Publication is armed only when the workspace resolves the automatic
/// flush setting on: `checkpoint.auto_flush` in `.beads/config.json` when
/// present, otherwise [`service::AUTO_FLUSH_COMPILED_DEFAULT`] (`true`
/// since the R026 activation flipped it, plan revision 8; an explicit
/// `false` in the workspace config is the durable opt-out). The
/// `--no-auto-flush` escape hatch (plan 6.2.1
/// item 7) disarms publication for this one invocation before the
/// configuration is even consulted, so the flag wins over the key in both
/// directions: a workspace that opted in does not publish, and one already
/// suppressed stays that way. No workspace or an unreadable sequence disarms
/// publication and lets the command behave exactly as it would today. An
/// invalid checkpoint configuration is different: the probe retains that
/// error so a read-only command can still run, but a semantic mutation cannot
/// succeed silently without publication. `probe` (not
/// `discover`) is deliberate: an uninitialized workspace is an error to
/// `discover`, and `init` and `doctor` must keep handling that state.
fn publication_probe(no_auto_flush: bool) -> Option<PublicationProbe> {
    if no_auto_flush {
        return None;
    }

    let config = match store::WorkspaceConfig::probe() {
        Ok(store::WorkspaceState::Ready(config)) => config,
        _ => return None,
    };

    let conn = open_checkpoint_connection(&config.database_path())?;
    let sequence_before = service::read_live_event_sequence(&conn)?;

    let checkpoint_config = service::load_checkpoint_config(&config.root.join(".beads"));
    if checkpoint_config
        .as_ref()
        .is_ok_and(|config| !config.auto_flush_enabled())
    {
        return None;
    }

    Some(PublicationProbe {
        config,
        checkpoint_config,
        sequence_before,
        explicit_recovery: false,
    })
}

/// Open a connection for the chokepoint's sequence reads, through the same
/// pragma-configured opener the store uses, so a concurrent writer does not
/// silently disarm publication.
fn open_checkpoint_connection(db_path: &std::path::Path) -> Option<rusqlite::Connection> {
    store::open_configured_connection(db_path).ok()
}

/// The single post-commit publication chokepoint (plan 6.2.1 items 1-4).
///
/// Runs only after `dispatch_command` returns `Ok` -- that is, strictly
/// after the command's own transaction committed, never inside it -- so a
/// publication failure propagates to the caller without touching committed
/// work. Which commands publish is not a per-call-site decision: the probe
/// snapshots the live event sequence before dispatch, and publication runs
/// only if this invocation advanced it. The live sequence is a sound
/// mutation signal because every mutating command must append an audit
/// event and every read-only command must not
/// (`tests/mutating_command_event_contract.rs` enforces both), so read-only
/// and no-op commands never publish, and a newly added mutating command
/// inherits publication with no wiring at all: its mandatory event is the
/// trigger.
///
/// Advancing the sequence is necessary but not sufficient: publication is
/// also skipped when the checkpoint's pointer already covers the live
/// sequence (item 3), so a no-op mutation publishes no generation and
/// creates no object, and a checkpoint another publisher already carried
/// to this sequence or beyond -- the state a lost publication race leaves
/// behind -- is treated as success, not something to publish over.
///
/// The history and coverage checks run under the publication lock. A numeric
/// sequence alone is not proof: an unrelated pulled checkpoint can carry a
/// higher sequence while omitting this mutation. The operation guard validates
/// before commit; this second check reports any post-commit conflict without
/// rolling back committed work. Concurrent publishers reread the winning
/// generation under the lock and skip only a verified covering publication.
///
/// Item 5 lives at this function's edge: the command already returned
/// `Ok`, so every failure from the publication tail is a split outcome --
/// mutation committed, checkpoint did not advance -- and is reported as
/// [`Error::PostCommitPublicationFailed`] rather than whatever the
/// underlying error would have printed on its own. The disarm paths (no
/// connection, unreadable sequence, nothing to publish) stay silent
/// successes: they are decisions not to publish, not failures to. A malformed
/// checkpoint configuration is retained by the probe and reaches this
/// boundary only when the command advanced the event sequence, so it reports
/// the same post-commit split instead of failing open.
fn publish_after_commit(probe: &PublicationProbe) -> Result<()> {
    publish_committed_state(probe).map_err(|source| Error::PostCommitPublicationFailed { source })
}

/// The fallible publication tail the chokepoint wraps: everything after
/// the decision to publish, whose failure can no longer touch the
/// committed mutation.
fn publish_committed_state(probe: &PublicationProbe) -> anyhow::Result<()> {
    let Some(conn) = open_checkpoint_connection(&probe.config.database_path()) else {
        return Ok(());
    };
    let Some(sequence_after) = service::read_live_event_sequence(&conn) else {
        return Ok(());
    };
    if probe.explicit_recovery && service::secret_boundary::ensure_not_quarantined(&conn).is_err() {
        eprintln!("secret_quarantined: recovery committed locally; checkpoint publication withheld. Inspect bead doctor --scope secrets and redact the findings.");
        return Ok(());
    }

    if sequence_after <= probe.sequence_before {
        // This invocation committed nothing the checkpoint carries; leave
        // any pre-existing dirtiness for `sync flush-only` to publish.
        return Ok(());
    }

    let checkpoint_config = probe
        .checkpoint_config
        .as_ref()
        .map_err(|source| anyhow::anyhow!(source.to_string()))?;

    let checkpoint_base = probe.config.root.join(".beads");

    // Serialize with every other publisher (plan 6.2.1 item 4). Past this
    // point the pointer stays stable until this publication finishes.
    let publication_lock =
        service::acquire_checkpoint_publication_lock(&checkpoint_base.join("checkpoint"))?;
    if probe.explicit_recovery && service::secret_boundary::ensure_not_quarantined(&conn).is_err() {
        eprintln!("secret_quarantined: recovery committed locally; checkpoint publication withheld. Inspect bead doctor --scope secrets and redact the findings.");
        return Ok(());
    }
    if !probe.explicit_recovery {
        service::reconcile::require_writable(&conn, &checkpoint_base)?;
    }

    // The authoritative lost-race decision, under the lock: reread both
    // the live sequence and the pointer another publisher may have just
    // replaced. A pointer that now covers the live sequence covers this
    // invocation's own committed sequence too, so this worker's generation
    // has nothing to carry -- success, exit 0, nothing published over.
    if let Some(sequence_now) = service::read_live_event_sequence(&conn) {
        if !probe.explicit_recovery
            && service::read_covered_event_sequence(&checkpoint_base)
                .is_some_and(|covered| covered >= sequence_now)
        {
            return Ok(());
        }
    }

    let mut store = store::SqliteStore::from_conn(conn);
    service::publish_forensic_checkpoint_holding(
        &publication_lock,
        &mut store,
        checkpoint_config,
        &checkpoint_base,
    )?;

    // Silent on success (plan 6.2.1 item 6): no command's output gains a
    // field or a line. A failure propagates after the command's own output
    // has already been printed, so the committed mutation stays visible.
    Ok(())
}

/// Publish a restore that had to initialize its target during this invocation.
/// Such a workspace did not exist when the normal pre-dispatch probe ran, so
/// it needs the same post-commit publication tail armed after activation. The
/// restore summary event makes the source pointer dirty, and this publication
/// carries that event plus the new provenance receipt into a fresh generation.
fn publish_newly_restored_state(no_auto_flush: bool) -> Result<()> {
    if no_auto_flush {
        return Ok(());
    }
    let config = match store::WorkspaceConfig::probe()? {
        store::WorkspaceState::Ready(config) => config,
        _ => return Ok(()),
    };
    let checkpoint_config =
        service::load_checkpoint_config(&config.root.join(".beads")).map_err(Error::Internal)?;
    if !checkpoint_config.auto_flush_enabled() {
        return Ok(());
    }
    let conn = store::open_configured_connection(&config.database_path())?;
    if service::secret_boundary::ensure_not_quarantined(&conn).is_err() {
        eprintln!("secret_quarantined: restore committed locally; checkpoint publication withheld. Inspect bead doctor --scope secrets and redact the findings.");
        return Ok(());
    }
    let live = service::read_live_event_sequence(&conn).unwrap_or(0);
    if service::read_covered_event_sequence(&config.root.join(".beads"))
        .is_some_and(|covered| covered >= live)
    {
        return Ok(());
    }
    let mut store = store::SqliteStore::from_conn(conn);
    service::publish_forensic_checkpoint(
        &mut store,
        &checkpoint_config,
        &config.root.join(".beads"),
    )
    .map(|_| ())
    .map_err(|source| Error::PostCommitPublicationFailed { source })
}

/// Publish an initial checkpoint after init creates a new workspace.
/// Such a workspace did not exist when the normal pre-dispatch probe ran, so
/// it needs the same post-commit publication tail armed after initialization.
/// The workspace is empty (no issues, no events), so this publishes a zero-issue
/// generation as the initial checkpoint.
fn publish_initial_state(no_auto_flush: bool) -> Result<()> {
    if no_auto_flush {
        return Ok(());
    }
    let config = match store::WorkspaceConfig::probe()? {
        store::WorkspaceState::Ready(config) => config,
        _ => return Ok(()),
    };
    let checkpoint_config =
        service::load_checkpoint_config(&config.root.join(".beads")).map_err(Error::Internal)?;
    if !checkpoint_config.auto_flush_enabled() {
        return Ok(());
    }
    let conn = store::open_configured_connection(&config.database_path())?;
    let live = service::read_live_event_sequence(&conn).unwrap_or(0);
    if service::read_covered_event_sequence(&config.root.join(".beads"))
        .is_some_and(|covered| covered >= live)
    {
        return Ok(());
    }
    let mut store = store::SqliteStore::from_conn(conn);
    service::publish_forensic_checkpoint(
        &mut store,
        &checkpoint_config,
        &config.root.join(".beads"),
    )
    .map(|_| ())
    .map_err(|source| Error::PostCommitPublicationFailed { source })
}

/// Read a comment body through the `data set` transport: `-` reads stdin to
/// EOF, an unreadable file is a transport failure (exit 1), and a file that
/// is not valid UTF-8 is a validation failure (exit 4). The bytes are stored
/// unmodified and never echoed.
fn read_body_file(path: std::path::PathBuf) -> Result<String> {
    if path == std::path::Path::new("-") {
        use std::io::Read;
        let mut input = String::new();
        std::io::stdin()
            .lock()
            .read_to_string(&mut input)
            .map_err(|msg| Error::Io {
                path: std::path::PathBuf::from("<stdin>"),
                msg,
            })?;
        Ok(input)
    } else {
        match std::fs::read_to_string(&path) {
            Ok(body) => Ok(body),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(Error::conflict(
                format!("comment body file {} is not valid UTF-8", path.display()),
            )),
            Err(msg) => Err(Error::Io { path, msg }),
        }
    }
}

/// Read a command text transport exactly once before the secret-scanner
/// preflight. The scanner and the mutation must see identical bytes, while
/// invalid UTF-8 remains a usage error rather than being lossy-decoded.
fn read_text_input(path: &std::path::Path) -> Result<String> {
    let display = path.display().to_string();
    let bytes = if path == std::path::Path::new("-") {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .read_to_end(&mut bytes)
            .map_err(|_| Error::TextInputRead { path: display })?;
        bytes
    } else {
        std::fs::read(path).map_err(|_| Error::TextInputRead { path: display })?
    };
    String::from_utf8(bytes).map_err(|_| Error::TextInputUtf8)
}

/// Resolve the inline/file/stdin forms before scanner preparation. This also
/// enforces source cardinality before a file can be read or a workspace can be
/// opened, so malformed combinations are consistently exit-2 usage errors.
fn resolve_text_inputs(cli: &mut Cli) -> Result<()> {
    match &mut cli.command {
        Command::Create(opts) => {
            if opts.description.is_some() && opts.description_file.is_some() {
                return Err(Error::cli_usage(
                    "--description and --description-file are mutually exclusive",
                ));
            }
            if let Some(path) = opts.description_file.take() {
                opts.description = Some(read_text_input(&path)?);
            }
        }
        Command::Update(opts) => {
            let sources = opts.notes.is_some() as u8
                + opts.append_notes.is_some() as u8
                + opts.notes_file.is_some() as u8;
            if sources > 1 {
                return Err(Error::cli_usage(
                    "exactly one of --notes, --append-notes, or --notes-file may be supplied",
                ));
            }
            if let Some(path) = opts.notes_file.take() {
                opts.notes = Some(read_text_input(&path)?);
            }
        }
        Command::Close(opts) => {
            // Preserve the dedicated R037 near-miss diagnostic before the
            // ordinary reason-source cardinality check can classify the
            // invocation as missing both transports.
            if opts.body.is_some() {
                return Ok(());
            }
            if opts.reason.is_some() == opts.reason_file.is_some() {
                return Err(Error::cli_usage(
                    "exactly one of --reason or --reason-file is required",
                ));
            }
            if let Some(path) = opts.reason_file.take() {
                opts.reason = Some(read_text_input(&path)?);
            }
        }
        _ => {}
    }
    Ok(())
}

fn execute_command(mut cli: Cli) -> Result<()> {
    // Fleet must not enter the single-workspace publication probe: that path
    // opens a migrating connection in the current workspace.
    if matches!(cli.command, Command::Fleet(_)) {
        return dispatch_command(cli).map(|_| ());
    }
    resolve_text_inputs(&mut cli)?;
    // Read once, before the mutation lock and secret preflight: the scanner
    // and service must consume the same bytes, including stdin and large files.
    if let Command::Data(cli::DataCommand::Set(opts)) = &mut cli.command {
        if let Some(path) = opts.value_file.take() {
            let input = if path == std::path::Path::new("-") {
                use std::io::Read;
                let mut input = String::new();
                std::io::stdin()
                    .lock()
                    .read_to_string(&mut input)
                    .map_err(|msg| Error::Io {
                        path: std::path::PathBuf::from("<stdin>"),
                        msg,
                    })?;
                input
            } else {
                std::fs::read_to_string(&path).map_err(|msg| Error::Io { path, msg })?
            };
            opts.value = Some(input);
        }
    }
    // Comment bodies share the `data set` transport: `-` reads stdin to EOF,
    // unreadable files are transport failures (exit 1), and invalid UTF-8 is
    // a validation failure (exit 4). The bytes are scanned and stored
    // unmodified; nothing echoes them.
    match &mut cli.command {
        Command::Comment(cli::CommentCommand::Create(opts)) => {
            if let Some(path) = opts.body_file.take() {
                opts.body = Some(read_body_file(path)?);
            }
        }
        Command::Comment(cli::CommentCommand::Reply(opts)) => {
            if let Some(path) = opts.body_file.take() {
                opts.body = Some(read_body_file(path)?);
            }
        }
        _ => {}
    }
    // R030: publish the discovery override before anything resolves a
    // workspace, so `publication_probe` and every command's `discover` see
    // the same walk. Read before `cli` moves into dispatch.
    store::set_skip_foreign_workspaces(cli.skip_foreign_workspace);
    let operation_guard = cli_checkpoint_guard::acquire(&cli.command)?;

    // Arm post-commit publication before dispatch; a command that fails or
    // mutates nothing never reaches the publish step. The flag is read
    // before `cli` moves into dispatch.
    let no_auto_flush = cli.no_auto_flush;
    let redaction_command = matches!(&cli.command, Command::Redact(_));
    if redaction_command && no_auto_flush {
        return Err(Error::cli_usage(
            "--no-auto-flush cannot be used with redact; sanitized publication is mandatory",
        ));
    }
    let restore_without_probe = matches!(&cli.command, Command::Restore(_));
    let init_without_probe = matches!(&cli.command, Command::Init(_));
    let prepared_scan = cli_secret_scan::prepare(&cli)?;
    // `init` owns schema upgrade reporting and snapshots the pre-migration
    // version itself. The ordinary publication probe opens through the
    // auto-migrating connection helper, which would perform that upgrade
    // before dispatch and make `init` falsely report an already-current
    // schema. Init has dedicated publication handling below for the only
    // case that needs it: a newly created workspace.
    let mut probe = if redaction_command || init_without_probe {
        None
    } else {
        publication_probe(no_auto_flush)
    };
    if let Some(probe) = &mut probe {
        probe.explicit_recovery = cli_checkpoint_guard::is_recovery(&cli.command);
    }
    // Arm only after the publication probe opens its read connection: the
    // acknowledgment bridge belongs on the command's mutation connection,
    // where its audit event commits or rolls back with semantic state.
    let _acknowledgment_audit = prepared_scan.as_ref().map(|scan| scan.arm_audit());

    let result = dispatch_command(cli);
    drop(operation_guard);

    if let Ok(created_new_workspace) = &result {
        if let Some(scan) = &prepared_scan {
            scan.report_advisories();
        }
        if let Some(probe) = probe.as_ref() {
            publish_after_commit(probe)?;
        } else if restore_without_probe {
            publish_newly_restored_state(no_auto_flush)?;
        } else if init_without_probe && *created_new_workspace {
            // Publish initial checkpoint after init if it created a new workspace
            publish_initial_state(no_auto_flush)?;
        }
    }

    result.map(|_| ())
}

fn dispatch_command(cli: Cli) -> Result<bool> {
    match cli.command {
        Command::Init(opts) => cmd_init(opts),
        Command::Restore(opts) => cmd_restore(opts).map(|_| false),
        Command::Create(opts) => cmd_create(opts).map(|_| false),
        Command::Claim(opts) => cmd_claim(opts).map(|_| false),
        Command::List(opts) => cmd_list(opts).map(|_| false),
        Command::Show(opts) => cmd_show(opts).map(|_| false),
        Command::Ready(opts) => cmd_list(ready_options_to_list_options(opts)).map(|_| false),
        Command::Search(opts) => cmd_list(search_options_to_list_options(opts)).map(|_| false),
        Command::Update(opts) => cmd_update(opts).map(|_| false),
        Command::Release(opts) => cmd_release(opts).map(|_| false),
        Command::Close(opts) => cmd_close(opts).map(|_| false),
        Command::Reopen(opts) => cmd_reopen(opts).map(|_| false),
        Command::Comment(opts) => cmd_comment(opts).map(|_| false),
        Command::Resolve(opts) => cmd_resolve(opts).map(|_| false),
        Command::Redact(opts) => cmd_redact(opts).map(|_| false),
        Command::Label(opts) => cmd_label(opts).map(|_| false),
        Command::Resource(opts) => cmd_resource(opts).map(|_| false),
        Command::Dep(opts) => cmd_dep(opts).map(|_| false),
        Command::Ref(opts) => cmd_ref(opts).map(|_| false),
        Command::Manifest(opts) => cmd_manifest(opts).map(|_| false),
        Command::Sync(opts) => cmd_sync(opts).map(|_| false),
        Command::Doctor(opts) => cmd_doctor(opts).map(|_| false),
        Command::Fleet(opts) => cmd_fleet(opts).map(|_| false),
        Command::Capabilities(opts) => cmd_capabilities(opts).map(|_| false),
        Command::Schema(opts) => cmd_schema(opts).map(|_| false),
        Command::Query(opts) => cmd_query(opts).map(|_| false),
        Command::Changes(opts) => cmd_changes(opts).map(|_| false),
        Command::History(opts) => cli_history::run(opts).map(|_| false),
        Command::Data(opts) => cmd_data(opts).map(|_| false),
        Command::Why(opts) => cmd_why(opts).map(|_| false),
        Command::AnalyzeExclusion(opts) => cmd_analyze_exclusion(opts).map(|_| true),
        Command::Compare(opts) => cmd_compare(opts).map(|_| false),
        Command::Recurrence(opts) => cmd_recurrence(opts).map(|_| false),
        Command::Policy(opts) => cmd_policy(opts).map(|_| false),
        Command::Watchdog(opts) => cmd_watchdog(opts).map(|_| false),
    }
}

fn cmd_fleet(command: cli::FleetCommand) -> Result<()> {
    let (action, options) = match command {
        cli::FleetCommand::Status(options) => (fleet::FleetAction::Status, options),
        cli::FleetCommand::Ready(options) => (fleet::FleetAction::Ready, options),
        cli::FleetCommand::Search(options) => {
            if options.text.trim().is_empty() {
                return Err(Error::cli_usage("fleet search requires non-empty text"));
            }
            (fleet::FleetAction::Search(options.text), options.view)
        }
        cli::FleetCommand::Doctor(options) => (fleet::FleetAction::Doctor, options),
    };
    let root = match options.root {
        Some(root) => root,
        None => std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .ok_or_else(|| Error::cli_usage("HOME is unset; pass --root PATH"))?,
    };
    let document = fleet::run(
        action,
        fleet::FleetOptions {
            root,
            max_depth: options.max_depth,
            include_copies: options.include_copies,
        },
    )?;
    if options.json {
        println!("{}", serde_json::to_string_pretty(&document)?);
    } else {
        render_fleet_text(&document);
    }
    Ok(())
}

fn render_fleet_text(document: &serde_json::Value) {
    let root = document["root"].as_str().unwrap_or("<unknown root>");
    println!("Fleet under {root}");
    if let Some(records) = document["workspaces"].as_array() {
        for record in records {
            let path = record["path"].as_str().unwrap_or("<unknown path>");
            let uuid = record["uuid"].as_str().unwrap_or("<unknown UUID>");
            let counts = &record["counts"];
            let ready = record["ready_count"].as_u64().unwrap_or(0);
            let stale = record["stale_in_progress_count"].as_u64().unwrap_or(0);
            println!(
                "{path} ({uuid}): open={} in_progress={} deferred={} closed={} ready={ready} stale={stale}",
                counts["open"].as_u64().unwrap_or(0),
                counts["in_progress"].as_u64().unwrap_or(0),
                counts["deferred"].as_u64().unwrap_or(0),
                counts["closed"].as_u64().unwrap_or(0),
            );
            if let Some(verdict) = record["doctor"].as_object() {
                let summary = if verdict.get("healthy").and_then(|v| v.as_bool()) == Some(true) {
                    "ok"
                } else {
                    "error"
                };
                println!("  doctor: {summary}");
            }
        }
    }
    if let Some(records) = document["copies"].as_array() {
        for record in records {
            let path = record["path"].as_str().unwrap_or("<unknown path>");
            let canonical = record["canonical_path"].as_str().unwrap_or("<unknown>");
            let sequence = record["sequence"].as_u64().unwrap_or(0);
            println!("copy: {path} -> {canonical} (sequence {sequence})");
        }
    }
    for (key, label) in [("skipped", "skipped"), ("errors", "error")] {
        if let Some(records) = document[key].as_array() {
            for record in records {
                let path = record["path"].as_str().unwrap_or("<unknown path>");
                let detail = record["reason"]
                    .as_str()
                    .or_else(|| record["error"].as_str())
                    .unwrap_or("");
                println!("{label}: {path} {detail}");
            }
        }
    }
    for key in ["ready", "matches"] {
        if let Some(records) = document[key].as_array() {
            for record in records {
                println!("{}: {}", key, record);
            }
        }
    }
}

fn cmd_redact(opts: cli::RedactOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;
    let checkpoint_base = config.root.join(".beads");
    let checkpoint_config = service::load_checkpoint_config(&checkpoint_base)?;
    let conn = store::open_configured_connection(&config.database_path())?;
    let mut store = store::SqliteStore::from_conn(conn);
    let locks = service::acquire_redaction_locks(&config.root)?;

    if let Some(receipt_id) = opts.resume.as_deref() {
        let receipt = service::load_redaction_receipt(store.conn(), receipt_id)?;
        let receipt =
            if receipt.publication_state == crate::model::redaction::PublicationState::Published {
                receipt
            } else {
                publish_redaction_or_split(
                    &mut store,
                    &locks,
                    &checkpoint_config,
                    &checkpoint_base,
                    &receipt,
                )?
            };
        print_redaction_receipt(&receipt, opts.json)?;
        return Ok(());
    }

    let actor = opts
        .actor
        .as_deref()
        .ok_or_else(|| Error::cli_usage("--actor is required with --finding"))?;
    let reason = opts
        .reason
        .as_deref()
        .ok_or_else(|| Error::cli_usage("--reason is required with --finding"))?;
    validate_sanitized_republish_metadata(actor, reason)?;
    let selected = if opts.all_blocking {
        let selection = service::select_all_blocking_holding(&mut store, &locks)?;
        if selection.fingerprints.is_empty() {
            let quarantined: bool = store.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM secret_quarantine)",
                [],
                |row| row.get(0),
            )?;
            if quarantined {
                service::secret_boundary::verify_quarantine_republish(store.conn())?;
                return finish_sanitized_republish(
                    &mut store,
                    &locks,
                    &checkpoint_config,
                    &checkpoint_base,
                    SanitizedRepublishRequest {
                        actor,
                        reason,
                        dry_run: opts.dry_run,
                        json: opts.json,
                    },
                );
            }
            if selection.deferred > 0 {
                return Err(Error::conflict(format!(
                    "{} blocking finding(s) exist only in retained checkpoint generations and \
                     resolve to no live field; nothing live to redact. Inspect them with \
                     'bead doctor --scope secrets'",
                    selection.deferred
                )));
            }
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({"selection": selection, "receipts": []})
                    )?
                );
            } else {
                println!("No blocking secret findings; nothing to redact");
            }
            return Ok(());
        }
        if !opts.json {
            eprintln!(
                "Selected {} finding(s) for one atomic batch ({} considered, {} covered by an overlapping selection)",
                selection.fingerprints.len(),
                selection.considered,
                selection.covered
            );
        }
        selection.fingerprints
    } else {
        opts.finding.clone()
    };
    if !selected.is_empty() {
        let mut retained_only = true;
        for fingerprint in &selected {
            if !service::retained_finding_needs_sanitized_republish_holding(
                &mut store,
                &locks,
                fingerprint,
            )? {
                retained_only = false;
                break;
            }
        }
        if retained_only {
            return finish_sanitized_republish(
                &mut store,
                &locks,
                &checkpoint_config,
                &checkpoint_base,
                SanitizedRepublishRequest {
                    actor,
                    reason,
                    dry_run: opts.dry_run,
                    json: opts.json,
                },
            );
        }
    }
    let fingerprint = selected
        .first()
        .ok_or_else(|| Error::cli_usage("--finding, --all-blocking, or --resume is required"))?;

    if selected.len() > 1 || opts.all_blocking {
        let outcomes = service::redact_findings_holding(
            &mut store,
            &locks,
            &selected,
            actor,
            reason,
            opts.dry_run,
        )?;
        if opts.dry_run {
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({"dry_run":true, "redactions":outcomes})
                    )?
                );
            } else {
                println!(
                    "Dry-run: {} replacements, one atomic transaction; no changes committed",
                    outcomes.len()
                );
            }
            return Ok(());
        }
        if outcomes[0].receipt.publication_state
            != crate::model::redaction::PublicationState::Published
        {
            publish_redaction_or_split(
                &mut store,
                &locks,
                &checkpoint_config,
                &checkpoint_base,
                &outcomes[0].receipt,
            )?;
        }
        let receipts = outcomes
            .iter()
            .map(|outcome| {
                service::load_redaction_receipt(store.conn(), &outcome.receipt.receipt_id)
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({"receipts":receipts}))?
            );
        } else {
            for receipt in &receipts {
                print_redaction_receipt(receipt, false)?;
            }
        }
        if opts.all_blocking {
            verify_redaction_inventory(&mut store)?;
        }
        return Ok(());
    }

    if opts.dry_run {
        let preview =
            service::preview_redaction_holding(&mut store, &locks, fingerprint, actor, reason)?;
        if opts.json {
            println!("{}", serde_json::to_string_pretty(&preview)?);
        } else {
            println!("Finding: {}", preview.finding_fingerprint);
            println!("Rule: {}", preview.rule_id);
            println!(
                "Selector: {} {}",
                preview.selector.origin_identity, preview.selector.field_path
            );
            println!(
                "Range: {}+{}",
                preview.selector.byte_start, preview.selector.byte_length
            );
            println!("Prior record hash: {}", preview.prior_record_hash);
            println!("Sanitized record hash: {}", preview.sanitized_record_hash);
            println!("Previous generation reset: true");
        }
        return Ok(());
    }

    let outcome = service::redact_finding_holding(&mut store, &locks, fingerprint, actor, reason)?;
    let receipt = if outcome.receipt.publication_state
        == crate::model::redaction::PublicationState::Published
    {
        outcome.receipt
    } else {
        publish_redaction_or_split(
            &mut store,
            &locks,
            &checkpoint_config,
            &checkpoint_base,
            &outcome.receipt,
        )?
    };
    print_redaction_receipt(&receipt, opts.json)
}

fn validate_sanitized_republish_metadata(actor: &str, reason: &str) -> Result<()> {
    crate::model::redaction::validate_actor(actor)?;
    crate::model::redaction::validate_reason(reason)?;
    let config = scan::ScanConfig::enforce();
    let report = scan::scan(
        &config,
        "secret-quarantine-reset",
        &[
            scan::Field::new("actor", actor),
            scan::Field::new("reason", reason),
        ],
    );
    if let Some(rejection) = scan::reject_if_blocked(&config, &report) {
        return Err(Error::validation(rejection.message));
    }
    Ok(())
}

struct SanitizedRepublishRequest<'a> {
    actor: &'a str,
    reason: &'a str,
    dry_run: bool,
    json: bool,
}

fn finish_sanitized_republish(
    store: &mut store::SqliteStore,
    locks: &service::RedactionLocks,
    checkpoint_config: &service::CheckpointConfig,
    checkpoint_base: &std::path::Path,
    request: SanitizedRepublishRequest<'_>,
) -> Result<()> {
    service::secret_boundary::verify_quarantine_republish(store.conn())?;
    if request.dry_run {
        if request.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": true,
                    "sanitized_republish": true,
                    "previous_generation_reset": true,
                }))?
            );
        } else {
            println!("Dry-run: clean live state can replace both retained generations");
        }
        return Ok(());
    }

    let result = service::publish_sanitized_recovery_checkpoint_holding(
        locks.checkpoint_publication_lock(),
        store,
        checkpoint_config,
        checkpoint_base,
        request.actor,
        request.reason,
    )?;
    if request.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "sanitized_republish": true,
                "previous_generation_reset": true,
                "generation_id": result.generation_id,
                "covered_sequence": result.covered_sequence,
                "changed_paths": result.changed_paths,
            }))?
        );
    } else {
        println!("Sanitized checkpoint generation set published");
        println!("  Generation: {}", result.generation_id);
        println!("  Both retained pointers reset; quarantine cleared");
    }
    verify_redaction_inventory(store)?;
    Ok(())
}

/// Re-scan live state and every retained checkpoint after the publication
/// boundary. Deferred retained findings are safe only when this inventory is
/// clean; the error reports a count and never includes matched bytes.
fn verify_redaction_inventory(store: &mut store::SqliteStore) -> Result<()> {
    let report = service::secret_diagnostics::run_secret_diagnostics(store)?;
    if report.blocking_findings != 0 {
        return Err(Error::conflict(format!(
            "sanitized redaction publication completed, but {} blocking secret finding(s) remain; inspect 'bead doctor --scope secrets'",
            report.blocking_findings
        )));
    }
    if !report.coverage_complete {
        return Err(Error::integrity(
            "sanitized redaction publication completed, but secret inventory coverage is incomplete; inspect 'bead doctor --scope secrets'",
        ));
    }
    Ok(())
}

fn publish_redaction_or_split(
    store: &mut store::SqliteStore,
    locks: &service::RedactionLocks,
    checkpoint_config: &service::CheckpointConfig,
    checkpoint_base: &std::path::Path,
    receipt: &crate::model::redaction::RedactionReceipt,
) -> Result<crate::model::redaction::RedactionReceipt> {
    service::publish_redaction_checkpoint_holding(
        locks.checkpoint_publication_lock(),
        store,
        checkpoint_config,
        checkpoint_base,
        receipt,
    )
    .map(|result| {
        debug_assert_eq!(
            result.receipt.resulting_generation_id.as_deref(),
            Some(result.checkpoint.generation_id.as_str())
        );
        result.receipt
    })
    .map_err(|source| Error::RedactionPublicationFailed {
        receipt_id: receipt.receipt_id.clone(),
        source,
    })
}

fn print_redaction_receipt(
    receipt: &crate::model::redaction::RedactionReceipt,
    json: bool,
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(receipt)?);
    } else {
        println!("Receipt: {}", receipt.receipt_id);
        println!("Finding: {}", receipt.finding_fingerprint);
        println!("Rule: {}", receipt.rule_id);
        println!(
            "Selector: {} {}",
            receipt.selector.origin_identity, receipt.selector.field_path
        );
        println!("Prior record hash: {}", receipt.prior_record_hash);
        println!("Sanitized record hash: {}", receipt.sanitized_record_hash);
        println!("Publication state: {}", receipt.publication_state.as_str());
        if let Some(generation) = &receipt.resulting_generation_id {
            println!("Generation: {generation}");
        }
    }
    Ok(())
}

fn cmd_restore(opts: cli::RestoreOptions) -> Result<()> {
    if opts.actor.trim().is_empty() {
        return Err(Error::cli_usage("--actor cannot be empty"));
    }
    if opts.actor.len() > 255 {
        return Err(Error::cli_usage("--actor cannot exceed 255 bytes"));
    }
    if opts.actor.contains(char::is_control) {
        return Err(Error::cli_usage(
            "--actor cannot contain control characters",
        ));
    }
    if !matches!(opts.format.as_str(), "text" | "json") {
        return Err(Error::cli_usage(format!(
            "unknown --format '{}' (expected 'text' or 'json')",
            opts.format
        )));
    }

    // Resolve and verify the complete source before creating, clearing, or
    // otherwise touching target state (R036's verify-source-first rule).
    let source = {
        let source = std::path::PathBuf::from(&opts.source);
        if source.is_absolute() {
            source
        } else {
            std::env::current_dir()
                .map_err(|error| Error::Io {
                    path: ".".into(),
                    msg: error,
                })?
                .join(source)
        }
    };
    service::verify_restore_source(&source, &opts.generation)
        .map_err(|error| Error::integrity(error.to_string()))?;

    // A fresh clone has config.json plus the committed checkpoint but no
    // database. Restore initializes that target itself, preserving the
    // committed identity. A completely new directory uses --prefix.
    let target_config = match store::WorkspaceConfig::probe()? {
        store::WorkspaceState::Ready(config) => config,
        store::WorkspaceState::Uninitialized { root, .. } => {
            std::env::set_current_dir(&root).map_err(|error| Error::Io {
                path: root.clone(),
                msg: error,
            })?;
            store::SqliteStore::new().init_workspace(&opts.prefix)?
        }
        store::WorkspaceState::NotFound => {
            store::SqliteStore::new().init_workspace(&opts.prefix)?
        }
        store::WorkspaceState::NotBeadRs { beads_path } => {
            return Err(Error::workspace(store::foreign_workspace_message(
                &beads_path,
            )));
        }
        // The restore target's database has data but not the bead-rs
        // schema-identity marker. Restore is also a command that would
        // write into it (via `init_workspace`'s rebuild path), so fail
        // closed here exactly as init does at the write boundary.
        store::WorkspaceState::ForeignSchema { db_path, .. } => {
            return Err(Error::workspace(store::foreign_schema_message(&db_path)));
        }
    };

    // Re-run full verification after initialization so source bytes cannot be
    // swapped across that boundary. This is still before semantic activation.
    let verified = service::verify_restore_source(&source, &opts.generation)
        .map_err(|error| Error::integrity(error.to_string()))?;
    let mut target = store::SqliteStore::new_at(&target_config.database_path())?;
    let report = service::restore_verified_generation(
        &mut target,
        verified,
        &opts.actor,
        opts.allow_non_empty,
    )
    .map_err(|error| Error::integrity(error.to_string()))?;

    if opts.format == "json" {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        eprintln!("Verified restore completed:");
        eprintln!("  Generation: {}", report.generation_id);
        eprintln!("  Mode: {}", report.mode);
        eprintln!("  Source pointer: {}", report.source_pointer);
        eprintln!("  Source root: {}", report.source_root_path);
        eprintln!("  Source root SHA-256: {}", report.source_root_sha256);
        eprintln!("  Source UUID: {}", report.source_store_uuid);
        eprintln!("  Target UUID: {}", report.target_store_uuid);
        eprintln!("  Snapshot sequence: {}", report.snapshot_sequence);
        eprintln!("  Actor: {}", report.actor);
        eprintln!("  Issues restored: {}", report.issues_restored);
        eprintln!("  Events restored: {}", report.events_restored);
        eprintln!(
            "  Provenance receipts restored: {}",
            report.provenance_receipts_restored
        );
        eprintln!("  Restore receipt ID: {}", report.restore_receipt_id);
        eprintln!(
            "  Restore receipt SHA-256: {}",
            report.restore_receipt_sha256
        );
        eprintln!(
            "  Restore summary event sequence: {}",
            report.summary_event_sequence
        );
        eprintln!("  Non-empty target override: {}", report.non_empty_override);
        eprintln!(
            "  Local recovery succeeded: {}",
            report.local_recovery_succeeded
        );
        eprintln!("  Secret quarantined: {}", report.secret_quarantined);
        eprintln!(
            "  Checkpoint publication withheld: {}",
            report.checkpoint_publication_withheld
        );
        if report.non_empty_override {
            eprintln!(
                "  Displaced native state: {} issues, {} events, {} provenance receipts, {} attempt outcomes, {} redaction records, {} saved views, {} recurrence templates",
                report.displaced.issues,
                report.displaced.events,
                report.displaced.provenance_receipts,
                report.displaced.attempt_outcomes,
                report.displaced.redaction_records,
                report.displaced.saved_views,
                report.displaced.recurrence_templates
            );
        }
    }
    Ok(())
}

fn cmd_init(opts: cli::InitOptions) -> Result<bool> {
    let store = store::SqliteStore::new();

    // Check if workspace already exists. An uninitialized workspace (committed
    // config.json, gitignored database absent — i.e. a fresh clone) is exactly
    // what init must repair, so fall through rather than bailing out.
    match store::WorkspaceConfig::probe()? {
        store::WorkspaceState::Ready(existing_config) => {
            // The discovered workspace is this init's target only when the
            // current directory IS its root. Discovery walks up, so running
            // init from a subdirectory finds the ancestor and would
            // otherwise "succeed" by silently adopting it: migrations run
            // against the ancestor's database and every later command in
            // this directory routes to the ancestor's store -- the same
            // silent-misrouting class R030 refuses for foreign `.beads`.
            let cwd = std::env::current_dir().map_err(|e| Error::Io {
                path: ".".into(),
                msg: e,
            })?;
            if existing_config.root == cwd {
                eprintln!(
                    "Workspace already exists at: {}",
                    existing_config.root.display()
                );
                eprintln!("Prefix: {}", existing_config.prefix);
                eprintln!("UUID: {}", existing_config.uuid);

                // A store created by an older binary sits at an older schema
                // version. Nothing else applies pending migrations to an
                // existing workspace, so upgrading the binary would otherwise
                // leave every store permanently short of tables the new code
                // queries -- the failure is deferred to the first command
                // that touches one, and presents as `no such table`, not as
                // anything naming a version.
                //
                // Migrations are versioned and idempotent, which is what lets
                // this run unconditionally and makes repeated init "safe and
                // deterministic" as the help text already promises.
                let db_path = existing_config.root.join(".beads/beads.db");
                if db_path.exists() {
                    // `SqliteStore::with_path` applies pending migrations
                    // while opening, so capture the prior version through a
                    // read-only connection before constructing the store.
                    // Otherwise the diagnostic always compares the
                    // post-migration version to itself and falsely reports
                    // "up to date" after an upgrade.
                    let before_conn = rusqlite::Connection::open_with_flags(
                        &db_path,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )?;
                    let before = before_conn
                        .query_row(
                            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap_or(0);
                    drop(before_conn);

                    let mut store = store::SqliteStore::with_path(&db_path)?;
                    store.apply_migrations()?;
                    let after = store.schema_version()?;
                    if after > before {
                        eprintln!("Applied pending migrations: schema {before} -> {after}");
                    } else {
                        eprintln!("Schema up to date (version {after})");
                    }

                    // Older migration-era stores could have an empty database
                    // UUID even though config.json already carried the
                    // committed identity. Do not leave that state in place
                    // merely because init was rerun: use the same audited,
                    // identity-preserving repair as doctor. Non-empty
                    // divergence remains a hard error.
                    let repairs = service::run_repairs(&mut store)?;
                    for repair in repairs {
                        if repair.name == "workspace_uuid_repair" {
                            eprintln!("FIXED {}: {}", repair.name, repair.message);
                        }
                    }
                }
                return Ok(false);
            }

            // Ready workspace discovered ABOVE the current directory. Fail
            // closed (conflict, exit 4) without touching the ancestor: no
            // migrations, no repairs, no writes. `--nested` opts in to a
            // separate workspace here via the same NotFound path below.
            if !opts.nested {
                return Err(Error::conflict(format!(
                    "workspace already exists at an enclosing directory: {}\n  \
                     to reuse it, run `bead init` at that root\n  \
                     to create a separate workspace here instead, run `bead init --nested`",
                    existing_config.root.display()
                )));
            }
            eprintln!(
                "Initializing a separate workspace below the enclosing workspace at: {}",
                existing_config.root.display()
            );
        }
        store::WorkspaceState::Uninitialized { root, .. } => {
            eprintln!(
                "Rebuilding uninitialized workspace at: {} (preserving committed identity)",
                root.display()
            );
        }
        // R030: the first `.beads` on the walk is not a bead-rs workspace.
        // init is the command that would write into it, so fail closed here;
        // the override never helps — it only sends discovery (and therefore
        // this command) to a workspace farther up, which fails closed through
        // the Ready arm above (exit 4, `--nested` to opt into a separate
        // workspace here). init_workspace repeats the
        // refusal at the write boundary so no caller path can bypass it.
        store::WorkspaceState::NotBeadRs { beads_path } => {
            return Err(Error::workspace(store::foreign_workspace_message(
                &beads_path,
            )));
        }
        // `beads.db` has data but lacks the bead-rs schema-identity marker
        // (`schema_migrations`/`workspace`): it was written by something
        // other than bead-rs. init is exactly the command that would
        // rebuild a schema into it, so refuse here rather than reach
        // `init_workspace`'s own schema probing. Never a repair target.
        store::WorkspaceState::ForeignSchema { db_path, .. } => {
            return Err(Error::workspace(store::foreign_schema_message(&db_path)));
        }
        store::WorkspaceState::NotFound => {}
    }

    // Initialize new workspace
    let config = store.init_workspace(&opts.prefix)?;

    eprintln!("Initialized workspace:");
    eprintln!("  Root: {}", config.root.display());
    eprintln!("  UUID: {}", config.uuid);
    eprintln!("  Prefix: {}", config.prefix);

    Ok(true)
}

fn cmd_claim(opts: cli::ClaimOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Parse the scheduling policy before any claim transaction opens: the
    // lease-flag guard below must refuse unsupported policy/lease
    // combinations without taking the write lock, and an unknown --policy
    // string should report the policy error rather than a lease refusal.
    // Neither step touches the database.
    let policy = SchedulingPolicy::from_string(&opts.policy)?;
    let ready_sort = if matches!(policy, SchedulingPolicy::FifoV1) {
        service::load_claim_ready_sort(&config.root.join(".beads"))?
    } else {
        service::ReadySort::Fifo
    };

    // On the untargeted ready frontier, lease flags are honored by the
    // fifo-v1 path alone: the policy-scheduled frontier paths neither
    // create leases nor renew them, so a requested TTL, renewal, or fencing
    // token cannot be satisfied there. Silently dropping the request would
    // assign work that answers a lease request with lease=null, and an
    // ignored --renew-lease would mint a fresh assignment where only a
    // renewal was asked for. Refuse before opening the claim transaction.
    // A leased claim on a named issue (`bead claim ID --lease-ttl SECONDS`)
    // works under every policy.
    if opts.id.is_none()
        && !matches!(policy, SchedulingPolicy::FifoV1)
        && (opts.lease_ttl.is_some() || opts.renew_lease || opts.fencing_token.is_some())
    {
        return Err(Error::cli_usage(format!(
            "claim --policy {} does not support --lease-ttl, --renew-lease, or --fencing-token \
             on the ready frontier: that path creates no leases and renews none; use \
             --policy fifo-v1 or claim a named issue by ID",
            policy.as_str()
        )));
    }

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Acquire the write lock before claim eligibility is read. SQLite cannot
    // wait on a deferred read-to-write upgrade, even with busy_timeout set.
    let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to start transaction: {}", e)))?;

    // Snapshot eligibility before the claim so the --why trace explains the
    // decision as it was made (read-only; the claim below is the only
    // mutation in this transaction)
    let trace_factors = if opts.why {
        Some(service::claim::collect_eligibility_factors(
            &tx,
            &opts.assignee,
        )?)
    } else {
        None
    };

    // Perform claim based on policy
    let (enhanced_result, claim_result) = if let Some(id) = opts.id.as_deref() {
        let enhanced = service::claim::claim_targeted_issue(
            &tx,
            id,
            &opts.assignee,
            opts.lease_ttl,
            opts.single_claim,
            &policy,
        )?;
        let claim = ClaimResult {
            bead_id: enhanced.bead_id.clone(),
            assignee: enhanced.assignee.clone(),
            claim_epoch: enhanced.claim_epoch,
        };
        (enhanced, claim)
    } else if matches!(policy, SchedulingPolicy::FifoV1) {
        // Use existing FIFO claim for backward compatibility
        let enhanced = service::claim_issue_with_lease_and_sort(
            &tx,
            &opts.assignee,
            opts.lease_ttl,
            opts.renew_lease,
            opts.fencing_token,
            opts.single_claim,
            ready_sort,
        )?;

        let claim = ClaimResult {
            bead_id: enhanced.bead_id.clone(),
            assignee: enhanced.assignee.clone(),
            claim_epoch: enhanced.claim_epoch,
        };
        (enhanced, claim)
    } else {
        // Use intelligent scheduling for R019 policies
        let claim = service::claim_issue_with_policy(
            &tx,
            &opts.assignee,
            &policy,
            None, // model
            None, // harness
            None, // harness_version
            opts.single_claim,
        )?;

        // Create enhanced result without lease for intelligent policies
        let enhanced = service::EnhancedClaimResult {
            bead_id: claim.bead_id.clone(),
            assignee: claim.assignee.clone(),
            claim_epoch: claim.claim_epoch,
            lease: None, // Intelligent policies don't include lease info in basic result
        };
        (enhanced, claim)
    };

    // Build the decision trace if requested (backward compatibility with
    // R001). Assembled from the pre-claim eligibility snapshot and the bead
    // the claim actually selected — never from a second claim, which would
    // silently assign an extra issue to the assignee (and defeat
    // --single-claim), and never from post-claim state, which would describe
    // the selected bead as in_progress/ineligible in its own trace.
    let trace = trace_factors.map(|factors| {
        service::claim::build_decision_trace(
            factors,
            enhanced_result.bead_id.as_deref(),
            &opts.assignee,
        )
    });

    // Commit transaction
    tx.commit()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to commit transaction: {}", e)))?;

    // Output result
    if opts.json {
        let output = if let Some(trace_data) = trace {
            // When --why is set, output enriched result with decision trace
            serde_json::to_string(&scan::decorate_mutation(&serde_json::json!({
                "claim_result": enhanced_result,
                "decision_trace": trace_data
            }))?)
            .map_err(|e| {
                Error::Internal(anyhow::anyhow!(
                    "Failed to serialize claim result with trace: {}",
                    e
                ))
            })?
        } else {
            // Standard claim result with lease information
            serde_json::to_string(&scan::decorate_mutation(&enhanced_result)?).map_err(|e| {
                Error::Internal(anyhow::anyhow!("Failed to serialize claim result: {}", e))
            })?
        };
        println!("{}", output);
    } else {
        if let Some(bead_id) = &claim_result.bead_id {
            println!("Claimed: {}", bead_id);
            println!("Assignee: {}", claim_result.assignee);
        } else {
            println!("No eligible work found.");
        }

        // Output decision trace in human-readable format if requested
        if let Some(trace_data) = trace {
            println!("\n=== Decision Trace ===");
            println!("Version: {}", trace_data.version);
            println!("Policy: {}", trace_data.policy);
            println!("Assignee: {}", trace_data.assignee);
            println!(
                "Selection: {}",
                if trace_data.has_selection {
                    "Yes"
                } else {
                    "No"
                }
            );

            if let Some(selected_id) = &trace_data.selected_issue_id {
                println!("Selected Issue: {}", selected_id);
            }

            println!("\nReasons:");
            for reason in &trace_data.reasons {
                println!("  - {:?}", reason);
            }

            println!("\nEligibility Summary:");
            println!(
                "  Total Issues: {}",
                trace_data.eligibility_summary.total_issues
            );
            println!(
                "  Eligible: {}",
                trace_data.eligibility_summary.eligible_count
            );
            println!(
                "  Ineligible: {}",
                trace_data.eligibility_summary.ineligible_count
            );

            if !trace_data
                .eligibility_summary
                .ineligibility_reasons
                .is_empty()
            {
                println!("  Ineligibility Reasons:");
                for (reason, count) in &trace_data.eligibility_summary.ineligibility_reasons {
                    println!("    {}: {}", reason, count);
                }
            }

            if let Some(factors) = &trace_data.selected_factors {
                println!("\nSelected Issue Factors:");
                println!("  Priority: {}", factors.priority);
                println!("  Status: {}", factors.base_status);
                println!("  Assigned: {}", factors.is_assigned);
                println!("  Manually Blocked: {}", factors.is_manually_blocked);
                println!(
                    "  Unfinished Blockers: {}",
                    factors.unfinished_blocker_count
                );
            }
        }
    }

    Ok(())
}

fn cmd_create(opts: cli::CreateOptions) -> Result<()> {
    // R037: Check for near-miss flags that don't belong in create
    let mut errors = Vec::new();

    if opts.status.is_some() {
        errors.push("--status: new issues are always 'open'");
    }
    if opts.notes.is_some() {
        errors.push("--notes: use 'bead update' to add notes after creation");
    }

    if !errors.is_empty() {
        eprintln!("bead: create command does not accept these arguments:");
        for err in &errors {
            eprintln!("  - {}", err);
        }
        eprintln!();
        eprintln!("Domain rule: create initializes an issue with basic fields.");
        eprintln!();
        eprintln!("Remedies:");
        eprintln!("  • Assignment: use 'bead create --assignee <WHO>' at creation time");
        eprintln!("  • Status: new issues start as 'open'; use 'bead update' to change status");
        eprintln!("  • Notes: use 'bead update <ID> --notes \"<notes>\"' after creation");
        eprintln!();
        eprintln!("Run 'bead create --help' for complete usage.");
        return Err(Error::cli_usage(""));
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Acquire the write lock before create checks for an unused generated ID.
    let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to start transaction: {}", e)))?;

    // Create the issue
    let result = service::create_issue_with_unique_ref(
        &tx,
        &config,
        opts.title,
        opts.description,
        opts.priority,
        opts.issue_type,
        opts.assignee,
        opts.label,
        opts.resource_keys,
        opts.unique_ref.as_deref(),
    )?;

    // Declare the new issue's blocking graph in the same transaction as the
    // insert. A blocker that does not exist, a self-edge, or a cycle fails
    // before the commit below, so the rollback leaves neither the issue nor
    // a partial edge and the issue never appears on the ready frontier
    // ahead of its dependencies. A --unique-ref replay resolved to an
    // existing bead instead; replaying never mutates that bead's graph.
    if matches!(result.outcome, service::CreateOutcome::Created) {
        for blocker in &opts.depends_on {
            service::dependencies::add_dependency_in_tx(
                &tx,
                &result.issue.id,
                blocker,
                "blocks",
                None,
            )?;
        }
    }

    // Commit transaction
    tx.commit()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to commit transaction: {}", e)))?;

    if opts.json {
        let issue = service::get_issue_by_id(&conn, &result.issue.id)?
            .ok_or_else(|| Error::not_found(format!("Issue not found: {}", result.issue.id)))?;
        let document = issue_json_document(&conn, &issue, "none")?;
        println!("{}", serde_json::to_string(&document)?);
    } else {
        // Preserve the legacy ID output for fresh creates. Ref hits carry an
        // explicit result class so automation can distinguish a new bead from
        // a reused open or closed bead.
        match result.outcome {
            service::CreateOutcome::Created => println!("{}", result.issue.id),
            service::CreateOutcome::Existing { closed: true } => {
                println!("EXISTING_CLOSED {}", result.issue.id)
            }
            service::CreateOutcome::Existing { closed: false } => {
                println!("EXISTING {}", result.issue.id)
            }
        }
    }

    Ok(())
}

/// `bead ready` is defined as exactly `bead list --ready`: build the
/// equivalent `ListOptions` and run the same code path so the two commands
/// can never drift.
fn ready_options_to_list_options(opts: cli::ReadyOptions) -> cli::ListOptions {
    cli::ListOptions {
        json: opts.json,
        jsonl: opts.jsonl,
        status: None,
        assignee: opts.assignee,
        ready: true,
        sort: opts.sort,
        blocked: false,
        comments: opts.comments,
        fields: opts.fields,
        notes: opts.notes,
        limit: opts.limit,
        all: opts.all,
        search: None,
        count: opts.count,
        verbose: opts.verbose,
    }
}

/// `bead search TEXT` is defined as exactly `bead list --all --search TEXT`.
fn search_options_to_list_options(opts: cli::SearchOptions) -> cli::ListOptions {
    cli::ListOptions {
        json: opts.json,
        jsonl: opts.jsonl,
        status: opts.status,
        assignee: opts.assignee,
        ready: opts.ready,
        sort: None,
        blocked: opts.blocked,
        comments: opts.comments,
        fields: opts.fields,
        notes: opts.notes,
        limit: opts.limit,
        all: true,
        search: Some(opts.text),
        count: opts.count,
        verbose: opts.verbose,
    }
}

fn cmd_list(opts: cli::ListOptions) -> Result<()> {
    if opts.json && opts.jsonl {
        return Err(Error::cli_usage("--jsonl cannot be combined with --json"));
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Validate limit
    if opts.limit < 0 || opts.limit > 999999 {
        return Err(Error::validation("Limit must be between 0 and 999999"));
    }

    // Validate comments option
    if opts.comments != "none" && opts.comments != "unresolved" && opts.comments != "all" {
        return Err(Error::validation(
            "Comments must be one of: none, unresolved, all",
        ));
    }

    // Validate the output projections before touching the store so a typo
    // fails the same way regardless of other flags
    let field_selection = match opts.fields.as_deref() {
        Some(spec) => Some(service::schema::parse_field_selection(spec)?),
        None => None,
    };
    let notes_mode = service::projection::parse_notes_mode(&opts.notes)?;

    // Handle --status blocked as an alias for --blocked
    let blocked_only = opts.blocked || opts.status.as_deref() == Some("blocked");
    let status_filter = if blocked_only && opts.status.as_deref() == Some("blocked") {
        None
    } else {
        opts.status.as_deref()
    };

    if opts.count {
        let count = service::count_issues(
            &conn,
            status_filter,
            opts.assignee.as_deref(),
            opts.ready,
            blocked_only,
            opts.search.as_deref(),
        )?;
        if opts.json || opts.jsonl {
            println!("{}", serde_json::json!({ "count": count }));
        } else {
            println!("{}", count);
        }
        return Ok(());
    }

    // Get issues
    let ready_sort = if opts.sort.as_deref() == Some("attempts") {
        service::ReadySort::Attempts
    } else {
        service::ReadySort::Fifo
    };
    let issues = service::list_issues_with_sort(
        &conn,
        status_filter,
        opts.assignee.as_deref(),
        opts.ready,
        blocked_only,
        opts.search.as_deref(),
        opts.limit,
        opts.all,
        opts.verbose,
        ready_sort,
    )?;

    // Output results
    if opts.json || opts.jsonl {
        // Build every issue projection before writing machine-readable output
        // so a failed lookup or serialization cannot leave a partial document.
        let mut documents = issues
            .iter()
            .map(|issue| issue_json_document(&conn, issue, &opts.comments))
            .collect::<Result<Vec<_>>>()?;
        for document in &mut documents {
            service::projection::apply_notes_mode_to_document(document, &notes_mode);
        }
        let documents = match &field_selection {
            Some(fields) => documents
                .iter()
                .map(|document| service::projection::project_document(document, fields))
                .collect::<Vec<_>>(),
            None => documents,
        };

        if opts.json {
            println!("{}", serde_json::to_string(&documents)?);
        } else {
            for document in documents {
                println!("{}", serde_json::to_string(&document)?);
            }
        }
    } else {
        // Human-readable output
        if issues.is_empty() {
            println!("No issues found.");
        } else if let Some(fields) = &field_selection {
            for issue in &issues {
                let document = issue_json_document(&conn, issue, &opts.comments)?;
                for field in fields {
                    if let Some(line) = render_document_field_text(field, &document, &notes_mode) {
                        if **field == *"id" {
                            println!("{line}");
                        } else {
                            for rendered_line in line.lines() {
                                println!("  {rendered_line}");
                            }
                        }
                    }
                }
                println!();
            }
        } else {
            for issue in issues {
                println!("ID: {}", issue.id);
                println!("  Title: {}", issue.title);
                println!("  Status: {:?}", issue.base_status);
                println!("  Priority: P{}", issue.priority);
                println!("  Revision: {}", issue.revision.unwrap_or(1));
                if let Some(assignee) = &issue.assignee {
                    println!("  Assignee: {}", assignee);
                }
                println!();
            }
        }
    }

    Ok(())
}

fn cmd_show(opts: cli::ShowOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Validate comments option
    if opts.comments != "none" && opts.comments != "unresolved" && opts.comments != "all" {
        return Err(Error::validation(
            "Comments must be one of: none, unresolved, all",
        ));
    }

    // Validate the output projections before touching the store so a typo
    // fails the same way regardless of other flags
    let field_selection = match opts.fields.as_deref() {
        Some(spec) => Some(service::schema::parse_field_selection(spec)?),
        None => None,
    };
    let notes_mode = service::projection::parse_notes_mode(&opts.notes)?;

    // Get the issue
    let issue = service::get_issue_by_id(&conn, &opts.id)?
        .ok_or_else(|| Error::not_found(format!("Issue not found: {}", opts.id)))?;

    // Output results
    if opts.json {
        let mut document = issue_json_document(&conn, &issue, &opts.comments)?;
        service::projection::apply_notes_mode_to_document(&mut document, &notes_mode);
        if let Some(fields) = &field_selection {
            document = service::projection::project_document(&document, fields);
        }
        println!("{}", serde_json::to_string(&document)?);
    } else if let Some(fields) = &field_selection {
        // Projected human-readable view: only the requested members, rendered
        // from the same document JSON the --json path emits
        let document = issue_json_document(&conn, &issue, &opts.comments)?;
        for field in fields {
            if let Some(line) = render_document_field_text(field, &document, &notes_mode) {
                println!("{line}");
            }
        }
    } else {
        // Human-readable output
        println!("ID: {}", issue.id);
        println!("Title: {}", issue.title);
        println!("Status: {:?}", issue.base_status);
        println!("Priority: P{}", issue.priority);
        println!("Revision: {}", issue.revision.unwrap_or(1));
        println!("Created: {}", issue.created_at);
        println!("Updated: {}", issue.updated_at);

        if let Some(description) = &issue.description {
            println!("Description: {}", description);
        }

        if let Some(notes) = &issue.notes {
            if let Some(section) = service::projection::notes_text_section(notes, &notes_mode) {
                println!("{section}");
            }
        }

        if let Some(assignee) = &issue.assignee {
            println!("Assignee: {}", assignee);
        }

        if let Some(issue_type) = &issue.issue_type {
            println!("Type: {}", issue_type);
        }

        if issue.base_status == model::BaseStatus::Closed {
            let closed_at = issue.closed_at.as_deref().unwrap_or("unknown");
            let closed_by = service::latest_close_actor(&conn, &issue.id)?
                .unwrap_or_else(|| "unknown".to_string());
            println!("Closed: {closed_at} by {closed_by}");
            if let Some(reason) = &issue.close_reason {
                println!("Reason: {reason}");
            }
        }
    }

    Ok(())
}

/// Render one issue with the common CLI projection used by list, show, and
/// create JSON output.
fn issue_json_document(
    conn: &rusqlite::Connection,
    issue: &model::Issue,
    comments_projection: &str,
) -> Result<serde_json::Value> {
    let dependencies = load_dependencies(conn, &issue.id)?;
    let labels = load_labels(conn, &issue.id)?;
    let comments = load_comments(conn, &issue.id, comments_projection)?;
    let attempts = service::get_attempt_summary(conn, &issue.id)?;
    let closed_by = if issue.base_status == model::BaseStatus::Closed {
        service::latest_close_actor(conn, &issue.id)?
    } else {
        None
    };
    Ok(to_needle_json(
        issue,
        &dependencies,
        &labels,
        &comments,
        &attempts,
        closed_by.as_deref(),
    ))
}

/// Text-view headers for the cli_issue members, matching the long-standing
/// show labels.
fn cli_issue_field_header(field: &str) -> &'static str {
    match field {
        "id" => "ID",
        "title" => "Title",
        "description" => "Description",
        "notes" => "Notes",
        "priority" => "Priority",
        "status" => "Status",
        "manual_blocked" => "Manual blocked",
        "effective_status" => "Effective status",
        "assignee" => "Assignee",
        "dependencies" => "Dependencies",
        "created_at" => "Created",
        "updated_at" => "Updated",
        "closed_at" => "Closed",
        "closed_by" => "Closed By",
        "close_reason" => "Reason",
        "labels" => "Labels",
        "attempts" => "Attempts",
        "revision" => "Revision",
        "comments" => "Comments",
        "claim_epoch" => "Claim epoch",
        _ => "Field",
    }
}

/// Render one projected field of an emitted document as a text line, or None
/// when the member is absent (conditional members) or null. Notes render
/// through the bounded text section; composite members render as compact JSON
/// so a projected text view stays machine-greppable.
fn render_document_field_text(
    field: &str,
    document: &serde_json::Value,
    notes_mode: &service::projection::NotesMode,
) -> Option<String> {
    let value = document.get(field)?;
    if field == "notes" {
        let notes = value.as_str()?;
        return service::projection::notes_text_section(notes, notes_mode);
    }
    if value.is_null() {
        return None;
    }
    let rendered = match value {
        serde_json::Value::String(text) => text.clone(),
        // Match the long-standing `P0`..`P4` text spelling
        serde_json::Value::Number(number) if field == "priority" => format!("P{number}"),
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        composite => serde_json::to_string(composite).ok()?,
    };
    Some(format!("{}: {}", cli_issue_field_header(field), rendered))
}

fn cmd_update(opts: cli::UpdateOptions) -> Result<()> {
    // R037: Check for near-miss flags that should show remediation
    let mut near_miss_errors = Vec::new();

    if opts.title.is_some() {
        near_miss_errors.push("title is immutable after create");
    }
    if opts.description.is_some() {
        near_miss_errors.push("description is immutable after create");
    }
    if opts.priority.is_some() {
        near_miss_errors.push("priority is immutable after create");
    }
    if opts.issue_type_hidden.is_some() {
        near_miss_errors.push("issue_type is immutable after create");
    }
    if opts.label.is_some() {
        near_miss_errors.push("labels are managed via 'bead label add|remove'");
    }

    if !near_miss_errors.is_empty() {
        eprintln!("bead: update command cannot modify immutable fields:");
        for err in &near_miss_errors {
            eprintln!("  - {}", err);
        }
        eprintln!();
        eprintln!("Domain rule: title, description, priority, issue_type, and labels are");
        eprintln!("set at creation time and cannot be changed via update.");
        eprintln!();
        eprintln!("Remedies:");
        eprintln!("  • Immutable fields: create a new issue with 'bead create'");
        eprintln!("  • Labels: use 'bead label add <ID> --label <LABEL>'");
        eprintln!("    or 'bead label remove <ID> --label <LABEL>'");
        eprintln!();
        eprintln!("Run 'bead update --help' for the list of mutable fields.");
        return Err(Error::cli_usage(""));
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Handle dry-run mode
    if opts.dry_run {
        let result = service::update_issue_dryrun_with_append(
            &conn,
            &opts.id,
            opts.status.as_deref(),
            opts.assignee.as_deref(),
            opts.clear_assignee,
            opts.notes.as_deref(),
            opts.append_notes.as_deref(),
        )?;

        // Output JSON result
        let json = serde_json::to_string_pretty(&scan::decorate_mutation(&result)?)?;
        println!("{}", json);
        return Ok(());
    }

    // Update the issue
    let id = service::update_issue_with_append(
        &conn,
        &opts.id,
        opts.status.as_deref(),
        opts.assignee.as_deref(),
        opts.clear_assignee,
        opts.notes.as_deref(),
        opts.append_notes.as_deref(),
        opts.if_revision,
        opts.fencing_token,
    )?;

    // Print only the ID on success
    println!("{}", id);

    Ok(())
}

fn cmd_release(opts: cli::ReleaseOptions) -> Result<()> {
    if opts
        .override_claim
        .as_ref()
        .is_some_and(|reason| reason.trim().is_empty())
    {
        return Err(Error::cli_usage(
            "--override-claim requires a non-empty recovery reason",
        ));
    }
    if opts.override_claim.is_some()
        && opts
            .actor
            .as_ref()
            .is_some_and(|actor| actor.trim().is_empty())
    {
        return Err(Error::cli_usage(
            "--actor requires a non-empty operator identity",
        ));
    }
    if opts.dry_run && opts.override_claim.is_some() {
        return Err(Error::cli_usage(
            "--override-claim cannot be combined with --dry-run",
        ));
    }
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Handle dry-run mode
    if opts.dry_run {
        let result = service::release_issue_dryrun(&conn, &opts.id)?;

        // Output JSON result
        let json = serde_json::to_string_pretty(&scan::decorate_mutation(&result)?)?;
        println!("{}", json);
        return Ok(());
    }

    // Release the issue
    let id = service::release_issue_with_override(
        &conn,
        &opts.id,
        opts.if_revision,
        opts.fencing_token,
        opts.override_claim.as_deref(),
        opts.actor.as_deref(),
    )?;

    // Print only the ID on success
    println!("{}", id);

    Ok(())
}

fn cmd_close(opts: cli::CloseOptions) -> Result<()> {
    // R037: Check for near-miss flag --body (should be --reason)
    if opts.body.is_some() {
        eprintln!("bead: close command requires '--reason', not '--body'");
        eprintln!();
        eprintln!("Domain rule: close requires a non-empty reason argument.");
        eprintln!();
        eprintln!("Remedy: use 'bead close <ID> --reason \"<reason>\"'");
        eprintln!();
        eprintln!("Example:");
        eprintln!("  bead close bead-123abc456789def --reason \"Completed successfully\"");
        eprintln!();
        eprintln!("Run 'bead close --help' for complete usage.");
        return Err(Error::cli_usage(""));
    }

    // Validate that --reason was provided
    let reason = opts
        .reason
        .ok_or_else(|| Error::cli_usage("close requires a non-empty --reason argument"))?;

    if reason.trim().is_empty() {
        // Same wording as the service-layer validation in lifecycle.rs so
        // the CLI-arg check and the command agree on one message.
        return Err(Error::cli_usage("Close reason cannot be empty"));
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Handle dry-run mode
    if opts.dry_run {
        let result = service::close_issue_dryrun(&conn, &opts.id, &reason)?;

        // Output JSON result
        let json = serde_json::to_string_pretty(&scan::decorate_mutation(&result)?)?;
        println!("{}", json);
        return Ok(());
    }

    // Close the issue
    let id = service::close_issue(
        &conn,
        &opts.id,
        &reason,
        opts.if_revision,
        opts.fencing_token,
    )?;

    // Print only the ID on success
    println!("{}", id);

    Ok(())
}

fn cmd_reopen(opts: cli::ReopenOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Handle dry-run mode
    if opts.dry_run {
        let result = service::reopen_issue_dryrun(&conn, &opts.id)?;

        // Output JSON result
        let json = serde_json::to_string_pretty(&scan::decorate_mutation(&result)?)?;
        println!("{}", json);
        return Ok(());
    }

    // Reopen the issue
    let id = service::reopen_issue(&conn, &opts.id, opts.if_revision, opts.fencing_token)?;

    // Print the ID on success
    println!("{}", id);

    Ok(())
}

fn cmd_comment(cmd: cli::CommentCommand) -> Result<()> {
    match cmd {
        cli::CommentCommand::Create(opts) => cmd_comment_create(opts),
        cli::CommentCommand::Reply(opts) => cmd_comment_reply(opts),
        cli::CommentCommand::Resolve(opts) => cmd_comment_resolution(opts, true),
        cli::CommentCommand::Unresolve(opts) => cmd_comment_resolution(opts, false),
    }
}

fn open_comment_connection() -> Result<rusqlite::Connection> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;
    store::open_configured_connection(&config.database_path())
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))
}

/// Print the mutation result: the JSON result envelope under --json (with
/// the shared secret_scan decoration), otherwise the ID-only stdout contract
/// of create, close, and reopen. Diagnostics never corrupt either stream.
fn emit_comment_mutation(
    report: service::comments::CommentMutationReport,
    json: bool,
) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&scan::decorate_mutation(&report)?)?
        );
    } else {
        println!("{}", report.id);
    }
    Ok(())
}

fn cmd_comment_create(opts: cli::CommentCreateOptions) -> Result<()> {
    let conn = open_comment_connection()?;
    let actor = service::comments::resolve_actor(opts.actor.as_deref())?;
    let report = service::comments::create_comment(
        &conn,
        &opts.issue_id,
        opts.body.as_deref().unwrap_or(""),
        &actor,
        opts.dry_run,
    )?;
    // Dry-runs always print the JSON envelope, regardless of text mode.
    emit_comment_mutation(report, opts.json || opts.dry_run)
}

fn cmd_comment_reply(opts: cli::CommentReplyOptions) -> Result<()> {
    let conn = open_comment_connection()?;
    let actor = service::comments::resolve_actor(opts.actor.as_deref())?;
    let report = service::comments::reply_comment(
        &conn,
        &opts.issue_id,
        &opts.reply_to,
        opts.body.as_deref().unwrap_or(""),
        &actor,
        opts.dry_run,
    )?;
    emit_comment_mutation(report, opts.json || opts.dry_run)
}

fn cmd_comment_resolution(opts: cli::CommentResolveOptions, resolve: bool) -> Result<()> {
    let conn = open_comment_connection()?;
    let actor = service::comments::resolve_actor(opts.actor.as_deref())?;
    let report = if resolve {
        service::comments::resolve_comment(
            &conn,
            &opts.issue_id,
            &opts.comment_id,
            &actor,
            opts.dry_run,
        )?
    } else {
        service::comments::unresolve_comment(
            &conn,
            &opts.issue_id,
            &opts.comment_id,
            &actor,
            opts.dry_run,
        )?
    };
    emit_comment_mutation(report, opts.json || opts.dry_run)
}

/// R037-style remedy for the `bead comment add` near-miss. clap's own
/// unrecognized-subcommand diagnostic follows on stderr; this line names the
/// sanctioned commands.
fn report_comment_add_near_miss() {
    let args: Vec<String> = std::env::args().collect();
    if !args
        .windows(2)
        .any(|window| window[0] == "comment" && window[1] == "add")
    {
        return;
    }
    eprintln!("bead: 'comment' has no 'add' subcommand");
    eprintln!();
    eprintln!("Domain rule: a creation is never a reply and a reply is never a root comment.");
    eprintln!();
    eprintln!("Remedy: use 'bead comment create <ISSUE_ID> --body \"<TEXT>\"', or 'bead comment reply <ISSUE_ID> --reply-to <COMMENT_ID> --body \"<TEXT>\"' to answer an existing comment.");
    eprintln!();
    eprintln!("Run 'bead comment --help' for complete usage.");
}

fn cmd_resolve(opts: cli::ResolveOptions) -> Result<()> {
    use crate::model::attempt::ResolveRequest;

    // Validate required fields
    if opts.attempt_id.trim().is_empty() {
        return Err(Error::cli_usage("--attempt-id cannot be empty"));
    }
    if opts.outcome.trim().is_empty() {
        return Err(Error::cli_usage("--outcome cannot be empty"));
    }
    if opts.attempt_id.len() > 255 {
        return Err(Error::cli_usage("--attempt-id cannot exceed 255 bytes"));
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Get workspace UUID (already available from discovered config)
    let workspace_uuid = config.uuid.clone();

    // Build resolve request
    let request = ResolveRequest {
        attempt_id: opts.attempt_id.clone(),
        issue_id: opts.id.clone(),
        outcome: opts.outcome.clone(),
        action: opts.action.clone(),
        reason: opts.reason.clone(),
        if_revision: opts.if_revision,
        fencing_token: opts.fencing_token.clone(),
        override_claim: None,
        evidence_refs: opts.evidence_ref.clone(),
        actor: opts.actor.clone(),
        model: opts.model.clone(),
        harness: opts.harness.clone(),
        harness_version: opts.harness_version.clone(),
    };

    // Execute resolution in a transaction taken IMMEDIATE -- before
    // `resolve_attempt` reads the issue row -- so the claim-epoch credential
    // the resolver validates and the resolution that credential authorizes
    // (receipt, tier, lifecycle action, audit event) are one atomic unit on
    // one serialized state. A deferred transaction would not give that: it
    // takes its read snapshot at the first SELECT and only reaches for the
    // write lock at the first INSERT, so a claim transition that commits in
    // between separates the credential check from the resolution it
    // authorizes. Under WAL -- this store's journal mode -- that separation
    // surfaces as SQLITE_BUSY_SNAPSHOT rather than as silent skew, and
    // `busy_timeout` cannot absorb it, because the transaction has to be
    // restarted from its read rather than merely waited on. The caller would
    // see a transient-looking error where the fence is defined to report a
    // clean claim-epoch conflict. Taking the write lock at BEGIN makes a
    // concurrent claim wait instead. The lifecycle mutations open their
    // transactions the same way.
    let mut tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
    let result = service::resolve_attempt(&mut tx, &workspace_uuid, request);

    // Handle errors with proper exit codes
    match result {
        Ok(receipt) => {
            tx.commit()?;

            // Output based on format
            if opts.format == "json" {
                let output = serde_json::to_string_pretty(&scan::decorate_mutation(&receipt)?)?;
                println!("{}", output);
            } else {
                // Text output
                println!("Receipt ID: {}", receipt.receipt_id);
                println!("Issue ID: {}", receipt.issue_id);
                println!("Attempt ID: {}", receipt.attempt_id);
                println!("Outcome: {}", receipt.canonical_request_hash);
                println!("Resulting State: {}", receipt.resulting_state);
                println!("Resulting Tier: {}", receipt.resulting_attempt_tier);
                println!("Created At: {}", receipt.created_at);
                if receipt.is_replay {
                    println!("(idempotent replay)");
                }
            }

            Ok(())
        }
        Err(e) => {
            // Dropping the uncommitted transaction rolls back everything the
            // refused resolve touched, so a refused resolve exits with the
            // store exactly as the resolver found it.
            drop(tx);

            // Map attempt errors to proper exit codes
            let exit_code = e.exit_code();
            let message = format!("{}", e);
            eprintln!("Error: {}", message);

            // Exit with proper code
            std::process::exit(exit_code);
        }
    }
}

fn cmd_label(cmd: cli::LabelCommand) -> Result<()> {
    match cmd {
        cli::LabelCommand::Add(opts) => cmd_label_add(opts),
        cli::LabelCommand::Remove(opts) => cmd_label_remove(opts),
    }
}

fn cmd_resource(cmd: cli::ResourceCommand) -> Result<()> {
    match cmd {
        cli::ResourceCommand::Add(opts) => cmd_resource_add(opts),
        cli::ResourceCommand::Remove(opts) => cmd_resource_remove(opts),
        cli::ResourceCommand::List(opts) => cmd_resource_list(opts),
    }
}

fn open_resource_transaction() -> Result<(store::WorkspaceConfig, rusqlite::Connection)> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;
    let conn = store::open_configured_connection(&config.database_path())
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;
    Ok((config, conn))
}

fn cmd_resource_add(opts: cli::ResourceAddOptions) -> Result<()> {
    let (_config, conn) = open_resource_transaction()?;
    let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
    let keys = service::resource_locks::add_resource_keys_with_event(
        &tx,
        &opts.id,
        &opts.keys,
        opts.fencing_token,
        None,
        "cli",
    )?;
    tx.commit()?;
    println!("{}", serde_json::to_string(&keys)?);
    Ok(())
}

fn cmd_resource_remove(opts: cli::ResourceRemoveOptions) -> Result<()> {
    let (_config, conn) = open_resource_transaction()?;
    let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
    let keys = service::resource_locks::remove_resource_keys_with_event(
        &tx,
        &opts.id,
        &opts.keys,
        opts.fencing_token,
        None,
        "cli",
    )?;
    tx.commit()?;
    println!("{}", serde_json::to_string(&keys)?);
    Ok(())
}

fn cmd_resource_list(opts: cli::ResourceListOptions) -> Result<()> {
    let (_config, conn) = open_resource_transaction()?;
    let keys = service::resource_locks::get_resource_keys(&conn, &opts.id)?;
    if opts.json {
        println!("{}", serde_json::to_string(&keys)?);
    } else {
        for key in keys {
            println!("{}", key);
        }
    }
    Ok(())
}

fn cmd_label_add(opts: cli::LabelAddOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Add the label
    service::add_label(&mut store, &opts.id, &opts.label)?;

    // Print success message
    println!("Added label '{}' to {}", opts.label, opts.id);

    Ok(())
}

fn cmd_label_remove(opts: cli::LabelRemoveOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Remove the label
    service::remove_label(&mut store, &opts.id, &opts.label)?;

    // Print success message
    println!("Removed label '{}' from {}", opts.label, opts.id);

    Ok(())
}

fn cmd_dep(cmd: cli::DepCommand) -> Result<()> {
    match cmd {
        cli::DepCommand::Add(opts) => cmd_dep_add(opts),
        cli::DepCommand::Remove(opts) => cmd_dep_remove(opts),
        cli::DepCommand::List(opts) => cmd_dep_list(opts),
    }
}

/// List every dependency edge touching one issue, in both directions.
fn cmd_dep_list(opts: cli::DepListOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // The issue must exist (exit 3 otherwise).
    service::get_issue_by_id(&conn, &opts.id)?
        .ok_or_else(|| Error::not_found(format!("Issue not found: {}", opts.id)))?;

    // Blockers this issue depends on.
    let blocked_by = load_dependencies(&conn, &opts.id)?;

    // Dependents that depend on this issue as their blocker.
    let mut stmt = conn.prepare_cached(
        "SELECT dependency.blocked_issue_id, dependency.kind, dependent.base_status
         FROM dependencies AS dependency
         LEFT JOIN issues AS dependent ON dependent.id = dependency.blocked_issue_id
         WHERE dependency.blocker_issue_id = ?",
    )?;
    let blocking = stmt
        .query_map([&opts.id], |row| {
            let dependent: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let dependent_status: Option<String> = row.get(2)?;
            let finished = dependent_status.as_deref() == Some("closed");
            Ok(serde_json::json!({
                "dependent": dependent,
                "kind": kind,
                "dependent_status": dependent_status,
                "finished": finished
            }))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to load dependents: {}", e)))?;

    if opts.json {
        let document = serde_json::json!({
            "id": opts.id,
            "blocked_by": blocked_by,
            "blocking": blocking,
        });
        println!("{}", serde_json::to_string(&document)?);
    } else {
        println!("ID: {}", opts.id);
        if blocked_by.is_empty() {
            println!("Blocked by: (none)");
        } else {
            println!("Blocked by:");
            for dep in &blocked_by {
                println!(
                    "  {} [{}] status={} finished={}",
                    dep["blocker"].as_str().unwrap_or(""),
                    dep["kind"].as_str().unwrap_or(""),
                    dep["blocker_status"].as_str().unwrap_or("unknown"),
                    dep["finished"].as_bool().unwrap_or(false)
                );
            }
        }
        if blocking.is_empty() {
            println!("Blocking: (none)");
        } else {
            println!("Blocking:");
            for dep in &blocking {
                println!(
                    "  {} [{}] status={} finished={}",
                    dep["dependent"].as_str().unwrap_or(""),
                    dep["kind"].as_str().unwrap_or(""),
                    dep["dependent_status"].as_str().unwrap_or("unknown"),
                    dep["finished"].as_bool().unwrap_or(false)
                );
            }
        }
    }

    Ok(())
}

/// Render the relationship a dependency kind asserts between BLOCKED and
/// BLOCKER in the `dep add` success message. `verifies` (R025, ADR-001)
/// declares the blocker checks the blocked issue's work; it never affects
/// readiness.
fn dependency_phrase(kind: &str) -> &'static str {
    match kind {
        "blocks" => "blocked by",
        "verifies" => "verified by",
        _ => "related to",
    }
}

fn cmd_dep_add(opts: cli::DepAddOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Handle dry-run mode
    if opts.dry_run {
        let result = service::add_dependency_dryrun(
            &conn,
            &opts.blocked,
            &opts.blocker,
            &opts.kind,
            opts.condition.as_deref(),
        )?;

        // Output JSON result
        let json = serde_json::to_string_pretty(&scan::decorate_mutation(&result)?)?;
        println!("{}", json);
        return Ok(());
    }

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Parse condition if provided
    let condition = if let Some(ref condition_json) = opts.condition {
        let cond = service::ConditionExpr::from_json(condition_json)
            .map_err(|e| Error::validation(format!("Invalid condition JSON: {}", e)))?;
        Some(cond)
    } else {
        None
    };

    // Add the dependency
    service::add_dependency(
        &mut store,
        &opts.blocked,
        &opts.blocker,
        &opts.kind,
        condition.as_ref(),
    )?;

    // Print success message
    if opts.condition.is_some() {
        println!(
            "Added conditional dependency: {} {} {} (when condition met)",
            opts.blocked,
            dependency_phrase(&opts.kind),
            opts.blocker
        );
    } else {
        println!(
            "Added dependency: {} {} {}",
            opts.blocked,
            dependency_phrase(&opts.kind),
            opts.blocker
        );
    }

    Ok(())
}

fn cmd_dep_remove(opts: cli::DepRemoveOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Handle dry-run mode
    if opts.dry_run {
        let result = service::remove_dependency_dryrun(
            &conn,
            &opts.blocked,
            &opts.blocker,
            opts.kind.as_deref(),
        )?;

        // Output JSON result
        let json = serde_json::to_string_pretty(&scan::decorate_mutation(&result)?)?;
        println!("{}", json);
        return Ok(());
    }

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Remove the dependency
    service::remove_dependency(
        &mut store,
        &opts.blocked,
        &opts.blocker,
        opts.kind.as_deref(),
    )?;

    // Print success message
    println!("Removed dependency: {} <- {}", opts.blocked, opts.blocker);

    Ok(())
}

fn cmd_ref(cmd: cli::RefCommand) -> Result<()> {
    match cmd {
        cli::RefCommand::Add(opts) => cmd_ref_add(opts),
        cli::RefCommand::Remove(opts) => cmd_ref_remove(opts),
        cli::RefCommand::List(opts) => cmd_ref_list(opts),
        cli::RefCommand::Find(opts) => cmd_ref_find(opts),
    }
}

fn cmd_ref_add(opts: cli::RefAddOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Add the external reference
    service::add_external_reference(
        &mut store,
        &opts.id,
        &opts.namespace,
        &opts.key,
        &opts.value,
    )?;

    // Print success message
    println!(
        "Added reference: {} -> {}/{}/{}",
        opts.id, opts.namespace, opts.key, opts.value
    );

    Ok(())
}

fn cmd_ref_remove(opts: cli::RefRemoveOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Remove the external reference
    service::remove_external_reference(&mut store, &opts.id, &opts.namespace, &opts.key)?;

    // Print success message
    println!(
        "Removed reference: {} -> {}/{}",
        opts.id, opts.namespace, opts.key
    );

    Ok(())
}

fn cmd_ref_list(opts: cli::RefListOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // List external references
    let references = service::list_external_references(&mut store, &opts.id)?;

    if opts.json {
        // Output JSON format
        for reference in references {
            let json = serde_json::to_string(&reference).unwrap();
            println!("{}", json);
        }
    } else {
        // Output human-readable format
        if references.is_empty() {
            println!("No external references found for {}", opts.id);
        } else {
            println!("External references for {}:", opts.id);
            for reference in references {
                println!(
                    "  {}/{}: {}",
                    reference.namespace, reference.key, reference.value
                );
            }
        }
    }

    Ok(())
}

fn cmd_ref_find(opts: cli::RefFindOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Find issues by reference
    let issue_ids = service::find_issues_by_reference(&mut store, &opts.namespace, &opts.value)?;

    if opts.json {
        // Output JSON format
        let json = serde_json::to_string(&issue_ids).unwrap();
        println!("{}", json);
    } else {
        // Output human-readable format
        if issue_ids.is_empty() {
            println!(
                "No issues found with reference {}/{}",
                opts.namespace, opts.value
            );
        } else {
            println!("Issues with reference {}/{}:", opts.namespace, opts.value);
            for issue_id in issue_ids {
                println!("  {}", issue_id);
            }
        }
    }

    Ok(())
}

/// `bead manifest dry-run|commit` (R033).
///
/// Both subcommands share the entire pipeline: load and document-validate
/// the manifest, discover the workspace, and execute the operations inside
/// one transaction. Only the transaction's ending differs -- a dry-run
/// always rolls back, a commit commits once -- which is what makes the
/// dry-run report exact rather than predictive.
fn cmd_manifest(cmd: cli::ManifestCommand) -> Result<()> {
    let (opts, commit) = match cmd {
        cli::ManifestCommand::DryRun(opts) => (opts, false),
        cli::ManifestCommand::Commit(opts) => (opts, true),
    };

    if !matches!(opts.format.as_str(), "text" | "json") {
        return Err(Error::cli_usage(format!(
            "unknown --format '{}' (expected 'text' or 'json')",
            opts.format
        )));
    }

    // Document validation is a pure function of the file: a malformed
    // manifest reports identically from dry-run and commit, before the
    // workspace is touched (exit 5, nothing executed).
    let manifest = service::load_manifest(std::path::Path::new(&opts.input))?;

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let report = if commit {
        service::manifest_commit(&conn, &config, &manifest)?
    } else {
        service::manifest_dry_run(&conn, &config, &manifest)?
    };

    print_manifest_report(&report, &opts.format)?;

    if report.semantic_changes == 0 && report.operations > 0 {
        // Every operation landed on the commands' own idempotent no-op
        // path. Not an error -- the commands themselves succeed -- but worth
        // one quiet line so a caller does not mistake silence for success.
        eprintln!(
            "note: 0 of {} operations changed anything semantic",
            report.operations
        );
    }

    Ok(())
}

/// Render a manifest report in the requested format.
///
/// JSON is the machine contract (spec: "Result map"); text is one line per
/// operation with the same information.
fn print_manifest_report(report: &service::ManifestReport, format: &str) -> Result<()> {
    if format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&scan::decorate_mutation(report)?)?
        );
        return Ok(());
    }

    let mode = if report.dry_run {
        "dry-run (nothing mutated)"
    } else {
        "committed"
    };
    println!(
        "manifest v{} {}: {} operations, {} semantic changes (workspace sequence {})",
        report.manifest_version,
        mode,
        report.operations,
        report.semantic_changes,
        report.workspace_sequence
    );

    for result in &report.results {
        let index = result.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
        let op = result.get("op").and_then(|v| v.as_str()).unwrap_or("?");
        let outcome = result
            .get("outcome")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let target = match op {
            "create" => {
                let issue_id = result
                    .get("issue_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                match result.get("local_id").and_then(|v| v.as_str()) {
                    Some(local_id) => format!("local '{local_id}' -> {issue_id}"),
                    None => issue_id.to_string(),
                }
            }
            "update" | "close" | "label_add" | "label_remove" => result
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string(),
            "dep_add" | "dep_remove" => format!(
                "{} -> {}",
                result
                    .get("blocked")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?"),
                result
                    .get("blocker")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
            ),
            _ => "?".to_string(),
        };
        println!("  [{index}] {op} {target} ({outcome})");
    }

    if let Some(frontier) = &report.ready_frontier {
        println!(
            "ready frontier: {} before, {} after; {} newly ready, {} no longer ready",
            frontier.before_count,
            frontier.after_count,
            frontier.newly_ready_count,
            frontier.no_longer_ready_count
        );
        for id in &frontier.newly_ready {
            println!("  + {id}");
        }
        if frontier.newly_ready_omitted > 0 {
            println!(
                "  ... {} more newly ready omitted",
                frontier.newly_ready_omitted
            );
        }
        for id in &frontier.no_longer_ready {
            println!("  - {id}");
        }
        if frontier.no_longer_ready_omitted > 0 {
            println!(
                "  ... {} more no longer ready omitted",
                frontier.no_longer_ready_omitted
            );
        }
    }

    Ok(())
}

fn cmd_sync(cmd: cli::SyncCommand) -> Result<()> {
    match cmd {
        cli::SyncCommand::FlushOnly(opts) => cmd_sync_flush_only(opts),
        cli::SyncCommand::Configure(opts) => cmd_sync_configure(opts),
        cli::SyncCommand::ImportOnly(opts) => cmd_sync_import_only(opts),
        cli::SyncCommand::Reconcile(opts) => cmd_sync_reconcile(opts),
        cli::SyncCommand::Commit(opts) => cmd_sync_commit(opts),
        cli::SyncCommand::Status(opts) => cmd_sync_status(opts),
        cli::SyncCommand::Diff(opts) => cmd_sync_diff(opts),
        cli::SyncCommand::Bisect(opts) => cmd_sync_bisect(opts),
        cli::SyncCommand::Fork(opts) => cmd_sync_fork(opts),
        cli::SyncCommand::Resolve(opts) => cmd_sync_resolve(opts),
    }
}

fn cmd_sync_diff(opts: cli::SyncDiffOptions) -> Result<()> {
    let report = service::diff_checkpoints(
        std::path::Path::new(&opts.from),
        std::path::Path::new(&opts.to),
    )?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

fn cmd_sync_bisect(opts: cli::SyncBisectOptions) -> Result<()> {
    let query_json = read_query_document(opts.file.as_deref(), opts.query.as_deref())?;
    let query = service::parse_query(&query_json)?;
    let checkpoints = opts
        .checkpoints
        .iter()
        .map(std::path::PathBuf::from)
        .collect::<Vec<_>>();
    let report = service::bisect_checkpoints(&checkpoints, &query)?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

fn cmd_sync_flush_only(opts: cli::SyncFlushOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Scan before either output mode. An explicit issue-only export is still
    // a caller-requested checkpoint write, and the forensic path below has an
    // idempotent short-circuit that must not hide a newly detected finding.
    service::secret_boundary::detect_publication_quarantine(store.conn(), "sync flush-only")?;

    // If explicit output path provided, use pre-F017 issue-only export
    if let Some(ref output) = opts.output {
        let output_path = config.root.join(output);

        // Validate output path doesn't point into .beads/checkpoint
        let checkpoint_dir = config.root.join(".beads").join("checkpoint");
        if output_path.starts_with(&checkpoint_dir) {
            return Err(Error::validation(
                "Explicit output path cannot be in .beads/checkpoint (use default for forensic checkpoints)",
            ));
        }

        // Flush native issue-only checkpoint for export
        let result = service::flush_checkpoint(&mut store, &output_path)?;

        // Print success message
        eprintln!("Exported issue-only checkpoint:");
        eprintln!("  Path: {}", output_path.display());
        eprintln!("  Issues: {}", result.issue_count);
        eprintln!("  Hash: {}", result.hash);
        eprintln!("  Covered sequence: {}", result.covered_sequence);
        eprintln!("  Export time: {}", result.export_time);
    } else {
        // No explicit output - use F017 forensic checkpoint
        let checkpoint_base = config.root.join(".beads");

        // Mode comes from the recorded checkpoint configuration and the
        // section 6.1.1 thresholds: `.beads/config.json` may force a mode,
        // otherwise the publisher selects adaptively from the size of the
        // would-be monolith against the threshold table it also resolves.
        let checkpoint_config = service::load_checkpoint_config(&checkpoint_base)?;

        // Idempotent (plan 6.2.1 item 8): against a checkpoint that is
        // already clean and ready to commit there is no new generation to
        // publish, so the flush publishes nothing and exits 0. Anything
        // less -- a dirty checkpoint, but also a not-ready one with
        // unresolved tombstones, a missing root, or unrecorded state --
        // still publishes, which is also how an interrupted cleanup is
        // reapplied.
        let report = service::forensic_checkpoint_status(&mut store, &checkpoint_base)?;

        // R027: never publish the live store over a checkpoint that is ahead
        // of it. Remote-advanced means a pull delivered advancement this
        // database lacks -- publishing discards it and can tombstone its
        // objects -- and a covered-ahead integrity failure is evidence an
        // operator or a verified restore still needs. Both refuse before any
        // publication path runs. Only a derivable covered sequence strictly
        // greater than the live sequence engages the integrity refusal, so
        // an unusable pointer keeps its pre-R027 flush behavior (the spec
        // narrows nothing outside covered-ahead).
        if report.relationship == service::reconcile::SyncRelationship::RemoteAdvanced.as_str() {
            return Err(Error::conflict(format!(
                "flush-only refused: the checkpoint is remote-advanced (covered {} > live {}) \
                 and publishing would discard the pulled advancement - {}",
                report.covered_sequence.unwrap_or_default(),
                report.live_sequence,
                service::reconcile::REMOTE_ADVANCED_REMEDY
            )));
        }
        if report.relationship
            == service::reconcile::SyncRelationship::CoveredAheadIntegrityFailure.as_str()
        {
            return Err(Error::integrity(format!(
                "flush-only refused: covered-ahead integrity failure - {}",
                report
                    .not_ready_reasons
                    .first()
                    .map(String::as_str)
                    .unwrap_or(
                        "the checkpoint is ahead of the live store but failed its qualification"
                    )
            )));
        }

        // ADR-017: the idempotent short-circuit keys on the internals
        // verdict alone (`checkpoint_consistent`), not the compound
        // `ready_to_commit`. Publication must never wait on the transport:
        // an uncommitted-but-consistent checkpoint publishes nothing here,
        // exactly the coupling ADR-013 rejected folding into this field.
        if !report.dirty && report.checkpoint_consistent {
            eprintln!("Checkpoint already current:");
            if let Some(mode) = &report.mode {
                eprintln!("  Mode: {}", mode);
            }
            if let Some(generation) = &report.generation_id {
                eprintln!("  Generation: {}", generation);
            }
            eprintln!(
                "  Covered sequence: {}",
                report.covered_sequence.unwrap_or(report.live_sequence)
            );
            return Ok(());
        }

        let result =
            service::publish_forensic_checkpoint(&mut store, &checkpoint_config, &checkpoint_base)?;

        // Print success message
        eprintln!("Flushed forensic checkpoint:");
        eprintln!("  Mode: {}", result.mode.as_str());
        eprintln!("  Generation: {}", result.generation_id);
        eprintln!("  Issues: {}", result.issue_count);
        eprintln!("  Events: {}", result.event_count);
        eprintln!("  Receipts: {}", result.receipt_count);
        eprintln!("  Total records: {}", result.total_record_count);
        eprintln!("  Root hash: {}", result.root_hash);
        eprintln!("  Covered sequence: {}", result.covered_sequence);
        eprintln!("  Changed paths: {}", result.changed_paths.len());

        for path in &result.changed_paths {
            eprintln!("    {}", path);
        }
    }

    Ok(())
}

fn cmd_sync_configure(opts: cli::SyncConfigureOptions) -> Result<()> {
    use service::checkpoint_configure::{
        apply_checkpoint_config_change, plan_checkpoint_config_change, CheckpointConfigChange,
        ModeSetting,
    };

    let mode = opts
        .mode
        .as_deref()
        .map(ModeSetting::parse)
        .transpose()
        .map_err(|e| Error::validation(format!("{:#}", e)))?;
    let change = CheckpointConfigChange {
        mode,
        max_object_bytes: opts.max_object_bytes,
    };

    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;
    let checkpoint_base = config.root.join(".beads");
    let plan = plan_checkpoint_config_change(&checkpoint_base, &change)
        .map_err(|e| Error::validation(format!("{:#}", e)))?;

    let report_json = |plan: &service::checkpoint_configure::PlannedConfigChange,
                       publication: Option<&service::checkpoint::ForensicFlushResult>,
                       dry_run: bool| {
        serde_json::json!({
            "dry_run": dry_run,
            "changed": plan.changed,
            "checkpoint_before": plan.before,
            "checkpoint_after": plan.after,
            "published": publication.map(|p| serde_json::json!({
                "mode": p.mode.as_str(),
                "generation_id": p.generation_id,
                "covered_sequence": p.covered_sequence,
                "changed_paths": p.changed_paths,
            })),
        })
    };

    if opts.dry_run {
        if opts.json {
            println!("{}", report_json(&plan, None, true));
        } else {
            eprintln!("Checkpoint configuration (dry run, nothing written):");
            eprintln!("  Changes: {}", if plan.changed { "yes" } else { "no" });
            eprintln!("  Proposed checkpoint section: {}", plan.after);
        }
        return Ok(());
    }

    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;
    let mut store = store::SqliteStore::from_conn(conn);

    // Same R027 refusals as flush-only: publishing over a checkpoint that
    // is ahead of the live store would discard or overwrite evidence.
    if plan.changed {
        let report = service::forensic_checkpoint_status(&mut store, &checkpoint_base)?;
        if report.relationship == service::reconcile::SyncRelationship::RemoteAdvanced.as_str() {
            return Err(Error::conflict(format!(
                "configure refused: the checkpoint is remote-advanced (covered {} > live {}) - {}",
                report.covered_sequence.unwrap_or_default(),
                report.live_sequence,
                service::reconcile::REMOTE_ADVANCED_REMEDY
            )));
        }
        if report.relationship
            == service::reconcile::SyncRelationship::CoveredAheadIntegrityFailure.as_str()
        {
            return Err(Error::integrity(
                "configure refused: covered-ahead integrity failure; resolve it before \
                 changing the checkpoint configuration",
            ));
        }
    }

    let applied = apply_checkpoint_config_change(&mut store, &checkpoint_base, plan)?;

    if opts.json {
        println!(
            "{}",
            report_json(&applied.plan, applied.publication.as_ref(), false)
        );
        return Ok(());
    }
    match &applied.publication {
        None => {
            eprintln!("Checkpoint configuration already as requested; nothing written.");
        }
        Some(result) => {
            eprintln!("Checkpoint configuration updated:");
            eprintln!("  Checkpoint section: {}", applied.plan.after);
            eprintln!("  Published mode: {}", result.mode.as_str());
            eprintln!("  Generation: {}", result.generation_id);
            eprintln!("  Covered sequence: {}", result.covered_sequence);
            eprintln!("  Changed paths: {}", result.changed_paths.len());
        }
    }
    Ok(())
}

fn cmd_sync_fork(opts: cli::SyncForkOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let mut store = store::SqliteStore::from_conn(conn);

    // Execute fork operation
    let report = service::fork_workspace_identity(&mut store, &opts.actor, opts.reason.as_deref())?;

    // Update .beads/config.json with new UUID
    let config_path = config.root.join(".beads/config.json");
    let mut config_data: serde_json::Value = std::fs::read_to_string(&config_path)
        .map_err(|e| Error::Io {
            path: config_path.clone(),
            msg: e,
        })
        .and_then(|s| {
            serde_json::from_str(&s)
                .map_err(|e| Error::workspace(format!("Invalid config.json: {}", e)))
        })?;

    // Update UUID in config
    if let Some(obj) = config_data.as_object_mut() {
        obj.insert(
            "uuid".to_string(),
            serde_json::Value::String(report.new_store_uuid.clone()),
        );
    }

    // Write updated config
    std::fs::write(&config_path, serde_json::to_string_pretty(&config_data)?).map_err(|e| {
        Error::Io {
            path: config_path.clone(),
            msg: e,
        }
    })?;

    // Print results
    match opts.format.as_str() {
        "json" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&scan::decorate_mutation(&report)?)?
            );
        }
        "text" => {
            eprintln!("Workspace forked successfully:");
            eprintln!("  Parent UUID: {}", report.parent_store_uuid);
            eprintln!("  New UUID: {}", report.new_store_uuid);
            eprintln!("  Fork receipt ID: {}", report.fork_receipt_id);
            eprintln!("  Fork receipt SHA-256: {}", report.fork_receipt_sha256);
            eprintln!("  Actor: {}", report.actor);
            eprintln!("  Created at: {}", report.created_at);
            eprintln!("  Issues: {}", report.issue_count);
            eprintln!("  Events: {}", report.event_count);
            eprintln!("  Receipts: {}", report.receipt_count);
            if let Some(reason) = &report.reason {
                eprintln!("  Reason: {}", reason);
            }
            if let Some(parent_gen) = &report.parent_generation_id {
                eprintln!("  Parent generation: {}", parent_gen);
            }
            eprintln!();
            eprintln!("Next steps:");
            eprintln!("  1. Run 'bead sync flush-only' to publish the forked checkpoint");
            eprintln!("  2. Commit both .beads/config.json and .beads/checkpoint/ to git");
            eprintln!("  3. The forked workspace is now a distinct origin");
            eprintln!("  4. Can merge back into parent using 'bead sync import-only --merge'");
        }
        _ => {
            return Err(Error::validation(format!(
                "Invalid format: {}",
                opts.format
            )));
        }
    }

    Ok(())
}

fn cmd_sync_resolve(opts: cli::SyncResolveOptions) -> Result<()> {
    // The actor lands in a durable provenance receipt, so it is validated
    // exactly like every other recovery input before anything opens.
    let actor = opts.actor;
    if actor.trim().is_empty() {
        return Err(Error::cli_usage("Actor cannot be empty"));
    }
    if actor.len() > 255 {
        return Err(Error::cli_usage("Actor cannot exceed 255 bytes"));
    }
    if actor.contains(char::is_control) {
        return Err(Error::cli_usage("Actor cannot contain control characters"));
    }

    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;
    let mut store = store::SqliteStore::from_conn(conn);
    let checkpoint_base = config.root.join(".beads");

    let report = service::checkpoint::sync_resolve::resolve_conflicts(
        &mut store,
        &config.root,
        &checkpoint_base,
        &actor,
        opts.dry_run,
    )?;

    if report.nothing_to_resolve() {
        println!("Nothing to resolve: no unmerged checkpoint paths or conflict markers.");
        return Ok(());
    }
    if report.dry_run {
        println!("Dry-run resolve analysis:");
    } else {
        println!("Resolve completed:");
    }
    if !report.unmerged_paths.is_empty() {
        println!(
            "  Unmerged checkpoint paths: {}",
            report.unmerged_paths.join(", ")
        );
    }
    if !report.marker_paths.is_empty() {
        println!(
            "  Marker-conflicted checkpoint files: {}",
            report.marker_paths.join(", ")
        );
    }
    if let Some(side) = &report.restored_side {
        println!("  Restored side: {}", side.as_str());
    }
    if let Some(generation) = &report.incoming_generation {
        println!("  Incoming generation: {}", generation);
    }
    if let Some(counts) = &report.reconciled {
        println!("  Reconciled: {}", counts);
    }
    if let Some(counts) = &report.branch_imported {
        println!("  Branch-imported: {}", counts);
    }
    if !report.staged.is_empty() {
        println!("  Staged: {}", report.staged.join(", "));
    }
    if !report.dry_run {
        println!("  The checkpoint fileset is staged; `git rebase --continue` (rebase) or \
                  `git commit` (merge) can proceed. Other conflicted paths, if any, are still yours.");
    }
    Ok(())
}

fn cmd_sync_reconcile(opts: cli::SyncReconcileOptions) -> Result<()> {
    // The actor is validated exactly as `sync import-only` validates it: it
    // lands in a durable provenance receipt, so an empty, oversized, or
    // control-character value is a usage error before anything opens.
    let actor = opts.actor;
    if actor.trim().is_empty() {
        return Err(Error::cli_usage("Actor cannot be empty"));
    }
    if actor.len() > 255 {
        return Err(Error::cli_usage("Actor cannot exceed 255 bytes"));
    }
    if actor.contains(char::is_control) {
        return Err(Error::cli_usage("Actor cannot contain control characters"));
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let mut store = store::SqliteStore::from_conn(conn);
    let checkpoint_base = config.root.join(".beads");

    let result = service::reconcile::reconcile_checkpoint(
        &mut store,
        &checkpoint_base,
        &actor,
        opts.dry_run,
    )?;

    if opts.dry_run {
        println!("Dry-run reconcile analysis:");
    } else {
        println!("Reconcile completed:");
    }
    println!("  Mode: merge");
    println!("  Profile: {}", result.profile);
    println!("  Input hash: {}", result.input_hash);
    println!(
        "  Issues: {} inserted, {} updated, {} retained, {} conflicted",
        result.inserted, result.updated, result.retained, result.conflicted
    );
    println!("  Events: {} imported", result.events_imported);
    println!("  Receipts: {} processed", result.receipts_processed);
    println!("  Dry run: {}", result.dry_run);
    println!("  Prospective: {}", result.prospective);
    println!("  Secret quarantined: {}", result.secret_quarantined);
    println!(
        "  Checkpoint publication withheld: {}",
        result.checkpoint_publication_withheld
    );

    if let Some(preview) = result.receipt_preview {
        println!("  Receipt preview:");
        println!("    Kind: {}", preview.kind);
        println!("    Source UUID: {}", preview.source_store_uuid);
        println!("    Target UUID: {}", preview.target_store_uuid);
        println!("    Source root hash: {}", preview.source_root_sha256);
        println!("    Actor: {}", preview.actor);
        println!(
            "    Counts: {}",
            serde_json::to_string(&preview.counts).unwrap_or_default()
        );
        println!("    Result: {}", preview.result);
    }

    if !result.dry_run {
        if let Some(receipt) = result.receipt {
            println!("  Receipt ID: {}", receipt.receipt_id);
            println!("  Receipt hash: {}", receipt.receipt_sha256);
        }
        if let Some(sequence) = result.summary_event_sequence {
            println!("  Summary event sequence: {}", sequence);
        }
    }

    Ok(())
}

fn cmd_sync_commit(opts: cli::SyncCommitOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let mut store = store::SqliteStore::from_conn(conn);
    let checkpoint_base = config.root.join(".beads");

    let report = service::git_commit::commit_verified_checkpoint(
        &mut store,
        &checkpoint_base,
        opts.message.as_deref(),
        opts.dry_run,
    )?;

    if report.dry_run {
        if report.committed {
            println!("Dry-run sync commit: a commit would be created.");
        } else {
            println!("Dry-run sync commit: nothing to commit.");
        }
    } else if report.committed {
        println!("Committed checkpoint:");
    } else {
        println!("Checkpoint already committed; nothing to do.");
    }
    if let Some(branch) = &report.branch {
        println!("  Branch: {}", branch);
    }
    if let Some(commit) = &report.commit {
        println!("  Commit: {}", commit);
    }
    if let Some(generation) = &report.generation_id {
        println!("  Generation: {}", generation);
    }
    if !report.staged.is_empty() {
        println!("  Files committed: {}", report.staged.len());
        for path in &report.staged {
            println!("    {}", path);
        }
    }
    if !report.removed.is_empty() {
        println!("  Removals committed: {}", report.removed.len());
        for path in &report.removed {
            println!("    {}", path);
        }
    }

    Ok(())
}

fn cmd_sync_status(opts: cli::SyncStatusOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let mut store = store::SqliteStore::from_conn(conn);

    let checkpoint_base = config.root.join(".beads");
    let mut report = service::forensic_checkpoint_status(&mut store, &checkpoint_base)?;

    // A git-conflicted checkpoint set is the one recovery state with its
    // own command: name it here so the remedy is visible in text and JSON
    // without opening `bead doctor`.
    let conflict_scan = service::checkpoint::sync_resolve::scan_conflicts(
        &config.root,
        &checkpoint_base.join("checkpoint"),
    );
    if !conflict_scan.is_empty() {
        let mut paths = conflict_scan.unmerged.clone();
        paths.extend(conflict_scan.markers.clone());
        report.not_ready_reasons.push(format!(
            "checkpoint_git_conflict: unmerged or marker-conflicted checkpoint paths ({}); {}",
            paths.join(", "),
            service::checkpoint::sync_resolve::SYNC_RESOLVE_REMEDY
        ));
        report.ready_to_commit = false;
    }

    match opts.format.as_str() {
        "json" => {
            let json = serde_json::to_string_pretty(&report)?;
            println!("{}", json);
        }
        "text" => {
            println!("Checkpoint status:");
            if let Some(mode) = &report.mode {
                println!("  Mode: {}", mode);
            }
            // Spec 10: surface the documented full-rewrite upgrade before
            // it happens, in the same words the help and man page use.
            if let Some(upgrade) = &report.pending_upgrade {
                println!(
                    "  Pending upgrade: {} -> {} ({})",
                    upgrade.current_mode, upgrade.target_mode, upgrade.notice
                );
            }
            if let Some(generation) = &report.generation_id {
                println!("  Generation: {}", generation);
            }
            println!("  Live sequence: {}", report.live_sequence);
            match report.covered_sequence {
                Some(covered) => println!("  Covered sequence: {}", covered),
                None => println!("  Covered sequence: (none)"),
            }
            // R027: the sync relationship is first-class in both text and
            // JSON (`relationship` field). In remote-advanced the reasons
            // below carry the reconcile remedy; in covered-ahead integrity
            // failure they name the first failed qualifier.
            println!("  Relationship: {}", report.relationship);
            println!("  Dirty: {}", if report.dirty { "yes" } else { "no" });
            match &report.root_path {
                Some(path) => println!(
                    "  Root: {} ({})",
                    path,
                    if report.root_verified {
                        "verified"
                    } else {
                        "NOT verified"
                    }
                ),
                None => println!("  Root: (none)"),
            }
            match report.view_agrees {
                Some(true) => println!("  View agreement: yes"),
                Some(false) => println!("  View agreement: NO"),
                None => {}
            }
            println!(
                "  Unresolved tombstones: {}",
                report.unresolved_tombstones.len()
            );
            for path in &report.unresolved_tombstones {
                println!("    {}", path);
            }
            // ADR-013: read-only Git reachability of the published
            // checkpoint. The probe itself enforces nothing; under ADR-017
            // its verdict is folded into the `ready_to_commit` line below
            // (a consistent checkpoint Git cannot reach reads NO with the
            // pending paths named), and is absent when no checkpoint is
            // published.
            if let Some(reach) = &report.git_reachability {
                match &reach.unavailable_reason {
                    Some(reason) => {
                        println!("  Git: unavailable: {}", reason);
                    }
                    None => {
                        println!("  Git: {}", reach.status);
                        for (bucket, paths) in [
                            ("committed", &reach.committed),
                            ("staged", &reach.staged),
                            ("unstaged", &reach.unstaged),
                            ("untracked", &reach.untracked),
                            ("ignored", &reach.ignored),
                        ] {
                            println!("    {}: {}", bucket, paths.len());
                            for path in paths {
                                println!("      {}", path);
                            }
                        }
                    }
                }
            }
            if report.ready_to_commit {
                println!("  Ready to commit: yes");
            } else {
                println!("  Ready to commit: NO");
                for reason in &report.not_ready_reasons {
                    println!("    - {}", reason);
                }
            }
        }
        other => {
            return Err(Error::validation(format!(
                "unknown --format '{}' (expected 'text' or 'json')",
                other
            )));
        }
    }

    Ok(())
}

fn cmd_sync_import_only(opts: cli::SyncImportOptions) -> Result<()> {
    // Validate that --diagnostics is not used with restore/merge modes (incompatible)
    if opts.diagnostics && (opts.restore_into_empty || opts.merge) {
        return Err(Error::cli_usage(
            "--diagnostics mode is not compatible with --restore-into-empty or --merge (it uses simple import only)",
        ));
    }

    // Use diagnostics path if requested
    if opts.diagnostics {
        return cmd_sync_import_diagnostics(opts);
    }

    // Validate that exactly one mode is selected
    let mode = if opts.restore_into_empty {
        Some(cli::ImportMode::RestoreIntoEmpty)
    } else if opts.merge {
        Some(cli::ImportMode::Merge)
    } else {
        None
    };

    let mode = mode.ok_or_else(|| {
        Error::cli_usage("Exactly one of --restore-into-empty or --merge must be specified")
    })?;

    // Validate that actor is provided
    let actor = opts
        .actor
        .ok_or_else(|| Error::cli_usage("--actor is required for import operations"))?;

    // Validate actor format
    if actor.trim().is_empty() {
        return Err(Error::cli_usage("Actor cannot be empty"));
    }
    if actor.len() > 255 {
        return Err(Error::cli_usage("Actor cannot exceed 255 bytes"));
    }
    if actor.contains(char::is_control) {
        return Err(Error::cli_usage("Actor cannot contain control characters"));
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Resolve input path relative to workspace root if not absolute
    let input_path = if std::path::Path::new(&opts.input).is_absolute() {
        std::path::PathBuf::from(&opts.input)
    } else {
        config.root.join(&opts.input)
    };

    // Validate input path exists
    if !input_path.exists() {
        return Err(Error::not_found(format!(
            "Input not found: {}",
            input_path.display()
        )));
    }
    service::reject_archaeology_input(&input_path)?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    if let Some(branch_at) = opts.reidentify_restored_branch_at {
        if opts.profile != "native-v1" {
            return Err(Error::cli_usage(
                "Restored branch recovery requires native-v1",
            ));
        }
        let report = service::checkpoint::restored_branch::import_restored_branch(
            &mut store,
            &input_path,
            opts.source_generation
                .as_deref()
                .ok_or_else(|| Error::cli_usage("--source-generation is required"))?,
            branch_at,
            &actor,
            opts.dry_run,
        )
        .map_err(|error| Error::integrity(error.to_string()))?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    // Import checkpoint with forensic mode
    let result = service::import_forensic_checkpoint(
        &mut store,
        &input_path,
        &opts.profile,
        mode,
        &actor,
        opts.dry_run,
    )?;

    if opts.format == "json" {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    if let Some(report) = &result.loss_report {
        println!("{}", serde_json::to_string(report)?);
    }

    // Print result
    if opts.dry_run {
        eprintln!("Dry-run forensic import analysis:");
    } else {
        eprintln!("Forensic import completed:");
    }
    eprintln!(
        "  Mode: {}",
        match mode {
            cli::ImportMode::RestoreIntoEmpty => "restore-into-empty",
            cli::ImportMode::Merge => "merge",
        }
    );
    eprintln!("  Profile: {}", result.profile);
    eprintln!("  Input hash: {}", result.input_hash);
    eprintln!(
        "  Issues: {} inserted, {} updated, {} retained, {} conflicted",
        result.inserted, result.updated, result.retained, result.conflicted
    );
    eprintln!("  Events: {} imported", result.events_imported);
    eprintln!("  Receipts: {} processed", result.receipts_processed);
    eprintln!("  Dry run: {}", result.dry_run);
    eprintln!("  Prospective: {}", result.prospective);
    eprintln!(
        "  Local recovery succeeded: {}",
        result.local_recovery_succeeded
    );
    eprintln!("  Secret quarantined: {}", result.secret_quarantined);
    eprintln!(
        "  Checkpoint publication withheld: {}",
        result.checkpoint_publication_withheld
    );

    // Print receipt information
    if let Some(receipt_preview) = result.receipt_preview {
        eprintln!("  Receipt preview:");
        eprintln!("    Kind: {}", receipt_preview.kind);
        eprintln!("    Source UUID: {}", receipt_preview.source_store_uuid);
        eprintln!("    Target UUID: {}", receipt_preview.target_store_uuid);
        eprintln!(
            "    Source root hash: {}",
            receipt_preview.source_root_sha256
        );
        eprintln!("    Actor: {}", receipt_preview.actor);
        eprintln!(
            "    Counts: {}",
            serde_json::to_string(&receipt_preview.counts).unwrap_or_default()
        );
        eprintln!("    Result: {}", receipt_preview.result);
    }

    // Print activation information for non-dry-run
    if !result.dry_run {
        if let Some(receipt) = result.receipt {
            eprintln!("  Receipt ID: {}", receipt.receipt_id);
            eprintln!("  Receipt hash: {}", receipt.receipt_sha256);
            if let Some(seq) = result.summary_event_sequence {
                eprintln!("  Summary event sequence: {}", seq);
            }
        }
    }

    Ok(())
}

fn cmd_sync_import_diagnostics(opts: cli::SyncImportOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Create store wrapper
    let mut store = store::SqliteStore::from_conn(conn);

    // Resolve input path relative to workspace root if not absolute
    let input_path = if std::path::Path::new(&opts.input).is_absolute() {
        std::path::PathBuf::from(&opts.input)
    } else {
        config.root.join(&opts.input)
    };

    // Validate input path exists
    if !input_path.exists() {
        return Err(Error::validation(format!(
            "Input path not found: {}",
            input_path.display()
        )));
    }
    service::reject_archaeology_input(&input_path)?;

    // Run diagnostics import (R014)
    eprintln!("Running import diagnostics (R014)...");
    eprintln!();

    let result = service::import_checkpoint_with_diagnostics(
        &mut store,
        &input_path,
        &opts.profile,
        opts.dry_run,
        true, // diagnostics_mode enabled
    )?;

    // Print diagnostics results
    eprintln!("Import diagnostics complete:");
    eprintln!("  Input: {}", input_path.display());
    eprintln!("  Profile: {}", opts.profile);

    if let Some(diagnostics) = result.diagnostics {
        eprintln!();
        eprintln!("Validation failures:");
        eprintln!("  Total lines: {}", diagnostics.total_lines);
        eprintln!("  Processed lines: {}", diagnostics.processed_lines);

        for failure in &diagnostics.validation_failures {
            eprintln!();
            eprintln!("  Line {}", failure.line_number);
            eprintln!(
                "    JSON Pointer: {}",
                failure.json_pointer.as_deref().unwrap_or("N/A")
            );
            eprintln!(
                "    Schema keyword: {}",
                failure.schema_keyword.as_deref().unwrap_or("N/A")
            );
            eprintln!("    Semantic code: {}", failure.semantic_code);
            eprintln!("    Message: {}", failure.message);
        }

        if diagnostics.truncated {
            eprintln!();
            eprintln!("  (Validation failures truncated - showing worst 100)");
        }
    } else {
        eprintln!("  No validation failures found");
    }

    eprintln!();
    if opts.dry_run {
        eprintln!("Dry run complete - no state was modified");
    }

    Ok(())
}

fn cmd_doctor(opts: cli::DoctorOptions) -> Result<()> {
    let json_output = opts.json || opts.format.as_deref() == Some("json");
    // Discover workspace. Doctor is the tool an operator reaches for when the
    // workspace is broken, so it must still run — and report — when the
    // database is missing its schema, rather than failing to start.
    match store::WorkspaceConfig::probe()? {
        store::WorkspaceState::Ready(_) => {}
        store::WorkspaceState::NotFound => {
            return Err(Error::workspace(
                "No workspace found. Run `bead init` first.",
            ));
        }
        store::WorkspaceState::Uninitialized { root, db_path } => {
            println!("Running diagnostics with scopes: All");
            println!();
            println!(
                "FAIL workspace_config: Workspace database at {} is missing or uninitialized",
                db_path.display()
            );
            println!("     .beads/config.json is committed but beads.db is gitignored, so a fresh");
            println!("     clone arrives in this state.");
            println!();
            let generation = std::fs::read_to_string(root.join(".beads/checkpoint/current.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|pointer| {
                    pointer
                        .get("generation_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                });
            println!("Repair: restore explicitly from a named, verified generation.");
            if let Some(generation) = generation {
                println!("        Run in {}:", root.display());
                println!(
                    "        `bead restore --source .beads/checkpoint --generation {} --actor <you>`",
                    generation
                );
            } else {
                println!(
                    "        Select a retained current.json or previous.json generation, then run"
                );
                println!(
                    "        `bead restore --source <checkpoint-set> --generation <gen-id> --actor <you>`"
                );
            }
            println!("        Doctor does not run restore automatically.");
            return Err(Error::integrity(
                "Workspace database is missing or uninitialized",
            ));
        }
        // R030: doctor reports the first-`.beads`-is-not-ours state instead of
        // diagnosing an unrelated parent workspace, and never offers a repair
        // that would write into the unrecognized directory. Exit 3 (workspace
        // error) matches what every other command reports for this state.
        store::WorkspaceState::NotBeadRs { beads_path } => {
            println!("Running diagnostics with scopes: All");
            println!();
            println!(
                "FAIL workspace_config: {} is not a bead-rs workspace",
                beads_path.display()
            );
            println!("     (.beads/config.json, the bead-rs workspace fingerprint, is absent).");
            println!("     Discovery stops at the first .beads directory and does not continue");
            println!("     to a parent workspace.");
            println!();
            println!("Repair: move or remove the unrecognized .beads directory, or operate on a");
            println!("        bead-rs workspace above it with --skip-foreign-workspace.");
            return Err(Error::workspace(format!(
                "No workspace found: {} is not a bead-rs workspace",
                beads_path.display()
            )));
        }
        // `beads.db` has data but lacks the bead-rs schema-identity marker.
        // Doctor's job here is to diagnose, not open: report the mismatch
        // and stop before any probe, migration, or repair touches the file.
        store::WorkspaceState::ForeignSchema { db_path, .. } => {
            println!("Running diagnostics with scopes: All");
            println!();
            println!(
                "FAIL workspace_config: {} does not have the bead-rs schema",
                db_path.display()
            );
            println!("     The database has data but lacks the schema-identity marker bead-rs");
            println!("     stamps at init (the `schema_migrations`/`workspace` tables). It was");
            println!("     likely created by a different bead-tracking tool sharing this file");
            println!("     name.");
            println!();
            println!(
                "Repair: point this workspace at whichever tool created {},",
                db_path.display()
            );
            println!("        or move/remove it and run `bead init` here for a fresh bead-rs");
            println!("        database. Doctor will not open, migrate, or repair this file.");
            return Err(Error::integrity(format!(
                "Workspace database at {} has a foreign schema; refusing to open it",
                db_path.display()
            )));
        }
    }

    if opts.rehearse {
        // Run disposable recovery rehearsal
        eprintln!("Running disposable recovery rehearsal (R015)...");
        eprintln!(
            "This will create a temporary workspace, run diagnostics, and verify recovery.\n"
        );

        // No .context() wrapper here: run_recovery_rehearsal()'s own errors
        // already name the real problem (e.g. "No checkpoint found at:
        // ..."), and the top-level error printer (`eprintln!("bead: {err}")`,
        // Display not Debug) only shows the outermost context -- adding a
        // generic one here would replace a useful message with "Internal
        // error: Recovery rehearsal failed" on every failure.
        let report = service::run_recovery_rehearsal()?;

        // Determine overall success
        let success = report.diagnostics.overall_status != "FAILED"
            && report.semantic_comparison.overall_equivalence;

        if !success {
            return Err(Error::integrity("Recovery rehearsal found issues"));
        }

        eprintln!("\n✅ Recovery rehearsal completed successfully!");
        return Ok(());
    }

    // Parse scopes
    let scopes = if let Some(scope_values) = opts.scope {
        let mut parsed_scopes = Vec::new();
        for scope_str in scope_values {
            match service::doctor::DiagnosticScope::from_str(&scope_str) {
                Some(scope) => parsed_scopes.push(scope),
                None => {
                    return Err(Error::validation(format!(
                        "Invalid scope: {}. Valid scopes: {}",
                        scope_str,
                        service::doctor::DiagnosticScope::all_scopes().join(", ")
                    )))
                }
            }
        }
        parsed_scopes
    } else {
        vec![service::doctor::DiagnosticScope::All] // Default to all scopes
    };

    if opts.visibility_check {
        // Run visibility check
        eprintln!("Running visibility check...");
        let report = service::doctor::run_visibility_check(&store::SqliteStore::new())?;

        if json_output {
            // Output JSON report
            let json_output = serde_json::to_string_pretty(&report).map_err(|e| {
                Error::Internal(anyhow::anyhow!(
                    "Failed to serialize visibility report: {}",
                    e
                ))
            })?;
            println!("{}", json_output);
        } else {
            // Human-readable output
            eprintln!();
            eprintln!("Visibility Check Report");
            eprintln!("=======================");
            eprintln!("Timestamp: {}", report.timestamp);
            eprintln!("Open beads: {}", report.open_bead_count);
            eprintln!("Ready beads: {}", report.ready_bead_count);
            eprintln!();

            if report.has_discrepancy {
                eprintln!("⚠️  DISCREPANCY DETECTED: {} open bead(s) are not appearing in the ready frontier!",
                         report.open_bead_count - report.ready_bead_count);
                eprintln!();

                if let Some(ref details) = report.discrepancy_details {
                    if !details.open_not_ready.is_empty() {
                        eprintln!("Open beads excluded from ready frontier:");
                        eprintln!();

                        for bead in &details.open_not_ready {
                            eprintln!("  ID: {}", bead.id);
                            eprintln!("  Title: {}", bead.title);
                            eprintln!("  Priority: {}", bead.priority);

                            let mut reasons = Vec::new();
                            if let Some(assignee) = &bead.assignee {
                                reasons.push(format!("assignee: {}", assignee));
                            }
                            if bead.manual_blocked {
                                reasons.push("manually blocked".to_string());
                            }
                            if bead.has_blockers {
                                reasons.push("has blockers".to_string());
                            }
                            if bead.has_resource_conflicts {
                                reasons.push("has resource conflicts".to_string());
                            }

                            eprintln!("  Reasons: {}", reasons.join(", "));
                            eprintln!();
                        }
                    }
                }

                eprintln!("Structured log written to: .beads/visibility-check.log");
            } else {
                eprintln!("✅ All open beads are appearing in the ready frontier.");
            }
        }

        // Exit with error if discrepancy is detected
        if report.has_discrepancy {
            return Err(Error::integrity(
                "Visibility discrepancy detected: open bead count does not match ready frontier count"
            ));
        }

        return Ok(());
    }

    if opts.starvation_check {
        // Run starvation check
        eprintln!("Running starvation check...");
        let report = service::doctor::run_starvation_check(&store::SqliteStore::new())?;

        if json_output {
            // Output JSON report
            let json_output = serde_json::to_string_pretty(&report).map_err(|e| {
                Error::Internal(anyhow::anyhow!(
                    "Failed to serialize starvation report: {}",
                    e
                ))
            })?;
            println!("{}", json_output);
        } else {
            // Human-readable output
            eprintln!();
            eprintln!("Starvation Check Report");
            eprintln!("=====================");
            eprintln!("Timestamp: {}", report.timestamp);
            eprintln!("Total open beads: {}", report.open_bead_count);
            eprintln!("Ready beads: {}", report.ready_bead_count);
            eprintln!("Excluded beads: {}", report.excluded_beads.len());
            eprintln!();

            if report.has_starvation {
                eprintln!("⚠️  STARVATION DETECTED: Open beads exist but none are ready!");
                eprintln!();
            }

            if report.excluded_beads.is_empty() {
                eprintln!("✅ All open beads are in the ready frontier.");
            } else {
                eprintln!("Excluded beads (open but not ready):");
                eprintln!();

                for bead in &report.excluded_beads {
                    eprintln!("  ID: {}", bead.id);
                    eprintln!("  Title: {}", bead.title);
                    eprintln!("  Priority: {}", bead.priority);
                    eprintln!("  Reasons:");
                    for reason in &bead.reasons {
                        eprintln!("    - {}", reason);
                    }
                    if !bead.blocking_dependencies.is_empty() {
                        eprintln!(
                            "  Blocking dependencies: {}",
                            bead.blocking_dependencies.join(", ")
                        );
                    }
                    if !bead.resource_conflicts.is_empty() {
                        eprintln!(
                            "  Resource conflicts: {}",
                            bead.resource_conflicts.join(", ")
                        );
                    }
                    eprintln!();
                }
            }
        }

        // Exit with error if starvation is detected
        if report.has_starvation {
            return Err(Error::integrity(
                "Starvation detected: open beads exist but none are in the ready frontier",
            ));
        }

        return Ok(());
    }

    if opts.starvation_recovery {
        // Run starvation recovery
        if opts.force {
            eprintln!("Running starvation recovery with --force (mutations enabled)...");
            eprintln!("This will automatically diagnose and repair common starvation causes.");
        } else {
            eprintln!("Running starvation recovery in recommendation-only mode...");
            eprintln!("This will diagnose issues but NOT perform automatic mutations.");
            eprintln!("Use --force to enable actual repairs.");
        }
        eprintln!();

        let mut store_wrapper = store::SqliteStore::new();
        let result = service::doctor::run_starvation_recovery(&mut store_wrapper, opts.force)?;

        if json_output {
            // Output JSON result
            let json_output = serde_json::to_string_pretty(&result).map_err(|e| {
                Error::Internal(anyhow::anyhow!(
                    "Failed to serialize recovery result: {}",
                    e
                ))
            })?;
            println!("{}", json_output);
        } else {
            // Human-readable output
            eprintln!();
            eprintln!("Starvation Recovery Report");
            eprintln!("========================");
            eprintln!("Timestamp: {}", result.timestamp);
            eprintln!(
                "Integrity checks: {}",
                if result.integrity_checks_passed {
                    "✓ PASSED"
                } else {
                    "✗ FAILED"
                }
            );
            eprintln!(
                "Checkpoint verified: {}",
                if result.checkpoint_verified {
                    "✓ YES"
                } else {
                    "⚠ DIRTY"
                }
            );
            eprintln!("Total repairs performed: {}", result.total_repairs);
            eprintln!();

            if result.total_repairs == 0 {
                eprintln!("✅ No starvation issues were found. No repairs were needed.");
            } else {
                eprintln!("Repairs performed:");
                eprintln!();

                for repair in &result.repairs_performed {
                    eprintln!("  Type: {}", repair.repair_type);
                    eprintln!("  Description: {}", repair.description);
                    eprintln!("  Affected beads: {}", repair.affected_beads.join(", "));
                    eprintln!("  Timestamp: {}", repair.timestamp);
                    eprintln!();
                }

                eprintln!("All repairs have been logged to .beads/doctor-recovery.log");
                eprintln!();
                eprintln!("Note: After starvation recovery, you may want to run:");
                eprintln!("  - 'bead list --ready' to verify the ready frontier is now populated");
                eprintln!(
                    "  - 'bead sync flush-only' to ensure the checkpoint reflects all repairs"
                );
            }
        }

        // Exit with error if integrity checks failed
        if !result.integrity_checks_passed {
            return Err(Error::integrity(
                "Starvation recovery aborted: integrity checks failed",
            ));
        }

        return Ok(());
    }

    if opts.repair {
        // Run repairs from the doctor's explicit allowlist, including the
        // identity-preserving empty-UUID adoption.
        eprintln!("Attempting repairs...");
        let mut store_wrapper = store::SqliteStore::new();

        let repairs = service::run_repairs(&mut store_wrapper)?;

        if repairs.is_empty() {
            eprintln!("No repairs needed.");
        } else {
            for repair in repairs {
                let prefix = match repair.status {
                    service::DiagnosticStatus::Ok => "FIXED",
                    service::DiagnosticStatus::Warning => "WARN",
                    service::DiagnosticStatus::Error => "ERROR",
                };
                eprintln!("{} {}: {}", prefix, repair.name, repair.message);
            }
        }

        // Note: Repairs stay narrowly allowlisted. Identity adoption freezes
        // legacy event selectors before changing only the workspace UUID.
        eprintln!(
            "Repairs completed. Only diagnosed identity/structure issues and operation-owned temporary files were changed."
        );
    } else {
        // Run diagnostics with specified scopes
        let diagnostics = if scopes.len() == 1 && scopes[0] == service::doctor::DiagnosticScope::All
        {
            service::run_diagnostics(&store::SqliteStore::new())?
        } else {
            service::run_diagnostics_with_scopes(&store::SqliteStore::new(), &scopes)?
        };

        if json_output {
            // Output stable JSON diagnostics
            let json_output = serde_json::to_string_pretty(&diagnostics).map_err(|e| {
                Error::Internal(anyhow::anyhow!("Failed to serialize diagnostics: {}", e))
            })?;
            println!("{}", json_output);
        } else {
            // Human-readable output
            eprintln!(
                "Running diagnostics with scopes: {}",
                scopes
                    .iter()
                    .map(|s| format!("{:?}", s))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            eprintln!();

            for check in &diagnostics.checks {
                let prefix = match check.status {
                    service::DiagnosticStatus::Ok => "OK",
                    service::DiagnosticStatus::Warning => "WARN",
                    service::DiagnosticStatus::Error => "ERROR",
                };
                eprintln!("{} {}: {}", prefix, check.name, check.message);
            }

            eprintln!();
            eprintln!("Scopes checked: {}", diagnostics.scopes_checked.join(", "));
            eprintln!("Timestamp: {}", diagnostics.timestamp);

            if diagnostics.has_warnings {
                eprintln!(
                    "Warnings found: {}",
                    diagnostics
                        .checks
                        .iter()
                        .filter(|c| c.status == service::DiagnosticStatus::Warning)
                        .count()
                );
            }
        }

        // Exit with error code if there are errors
        if diagnostics.has_errors {
            return Err(Error::integrity("Diagnostics found errors"));
        }
    }

    Ok(())
}

/// Convert an Issue to NEEDLE-compatible JSON format
fn to_needle_json(
    issue: &model::Issue,
    dependencies: &[serde_json::Value],
    labels: &[String],
    comments: &[serde_json::Value],
    attempts: &service::AttemptSummary,
    closed_by: Option<&str>,
) -> serde_json::Value {
    let status_str = match issue.base_status {
        model::BaseStatus::Open => "open",
        model::BaseStatus::InProgress => "in_progress",
        model::BaseStatus::Deferred => "deferred",
        model::BaseStatus::Closed => "closed",
    };

    let manual_blocked = issue.manual_blocked.unwrap_or(false);

    // Effective status is "blocked" when manual_blocked is true and base_status is not closed
    let effective_status = if manual_blocked && issue.base_status != model::BaseStatus::Closed {
        "blocked"
    } else {
        status_str
    };

    // Include all issue fields for complete representation
    let mut json_obj = serde_json::json!({
        "id": issue.id,
        "title": issue.title,
        "description": issue.description.as_ref().unwrap_or(&String::new()),
        "notes": issue.notes.as_ref().unwrap_or(&String::new()),
        "priority": issue.priority,
        "status": status_str,
        "manual_blocked": manual_blocked,
        "effective_status": effective_status,
        "assignee": issue.assignee,
        "dependencies": dependencies,
        "created_at": issue.created_at,
        "updated_at": issue.updated_at,
        "closed_at": issue.closed_at,
        "closed_by": closed_by,
        "close_reason": issue.close_reason,
        "labels": labels,
        "attempts": attempts,
        "revision": issue.revision.unwrap_or(1)
    });

    // Add comments array (may be empty)
    if let Some(obj) = json_obj.as_object_mut() {
        obj.insert("comments".to_string(), serde_json::json!(comments));
        if let Some(claim_epoch) = issue.claim_epoch {
            obj.insert("claim_epoch".to_string(), serde_json::json!(claim_epoch));
        }
        if let Some(resource_keys) = issue.extensions.get("resource_keys") {
            obj.insert("resource_keys".to_string(), resource_keys.clone());
        }
    }

    json_obj
}

/// Load dependencies for an issue from the database
fn load_dependencies(
    conn: &rusqlite::Connection,
    issue_id: &str,
) -> Result<Vec<serde_json::Value>> {
    let mut stmt = conn.prepare_cached(
        "SELECT dependency.blocker_issue_id, dependency.kind, blocker.base_status
         FROM dependencies AS dependency
         LEFT JOIN issues AS blocker ON blocker.id = dependency.blocker_issue_id
         WHERE dependency.blocked_issue_id = ?",
    )?;

    let deps = stmt
        .query_map([issue_id], |row| {
            let blocker: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let blocker_status: Option<String> = row.get(2)?;
            let finished = blocker_status.as_deref() == Some("closed");
            Ok(serde_json::json!({
                "blocker": blocker,
                "kind": kind,
                "blocker_status": blocker_status,
                "finished": finished
            }))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to load dependencies: {}", e)))?;

    Ok(deps)
}

/// Load labels for an issue from the database
fn load_labels(conn: &rusqlite::Connection, issue_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached("SELECT label FROM labels WHERE issue_id = ?")?;

    let labels = stmt
        .query_map([issue_id], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to load labels: {}", e)))?;

    Ok(labels)
}

/// Load comments for an issue from the database based on projection level
///
/// projection: "none" (return empty array), "unresolved" (only unresolved), "all" (all comments)
fn load_comments(
    conn: &rusqlite::Connection,
    issue_id: &str,
    projection: &str,
) -> Result<Vec<serde_json::Value>> {
    let (query, include_body): (&str, bool) = match projection {
        "none" => {
            // For "none", return empty array immediately
            return Ok(Vec::new());
        }
        "unresolved" => (
            "SELECT id, author, body, reply_to_id,
                    COALESCE(resolution_state, 'unresolved') AS resolution_state,
                    created_at
             FROM comments
             WHERE issue_id = ? AND (resolution_state IS NULL OR resolution_state != 'resolved')
             ORDER BY created_at ASC, id ASC",
            true,
        ),
        "all" => (
            "SELECT id, author, body, reply_to_id,
                    COALESCE(resolution_state, 'unresolved') AS resolution_state,
                    created_at
             FROM comments
             WHERE issue_id = ?
             ORDER BY created_at ASC, id ASC",
            true,
        ),
        _ => return Ok(Vec::new()), // Should never happen due to validation
    };

    let mut stmt = conn.prepare_cached(query)?;

    let comments = stmt
        .query_map([issue_id], |row| {
            let id: String = row.get(0)?;
            let author: String = row.get(1)?;
            let body: String = row.get(2)?;
            let reply_to_id: Option<String> = row.get(3)?;
            let resolution_state: String = row.get(4)?;
            let created_at: String = row.get(5)?;

            let mut comment_obj = serde_json::json!({
                "id": id,
                "author": author,
                "created_at": created_at
            });

            if include_body {
                comment_obj["body"] = serde_json::json!(body);
            }

            if let Some(reply_id) = reply_to_id {
                comment_obj["reply_to_id"] = serde_json::json!(reply_id);
            }

            comment_obj["resolution_state"] = serde_json::json!(resolution_state);

            Ok(comment_obj)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to load comments: {}", e)))?;

    Ok(comments)
}

fn cmd_capabilities(opts: cli::CapabilitiesOptions) -> Result<()> {
    if opts.format != "json" {
        return Err(Error::cli_usage(format!(
            "unsupported --format '{}'; capabilities are published as JSON only",
            opts.format
        )));
    }
    let workspace_root = match store::WorkspaceConfig::probe()? {
        store::WorkspaceState::Ready(config) => Some(config.root),
        store::WorkspaceState::Uninitialized { root, .. }
        | store::WorkspaceState::ForeignSchema { root, .. } => Some(root),
        store::WorkspaceState::NotFound | store::WorkspaceState::NotBeadRs { .. } => None,
    };
    let secret_mode = match workspace_root {
        Some(root) => scan::ScanConfig::load_from_workspace_root(&root)
            .map_err(|error| Error::cli_usage(error.to_string()))?
            .mode(),
        None => scan::Mode::Enforce,
    };
    let mut capabilities = service::generate_capabilities(&opts.profile)?;
    if let Some(secret_scan) = capabilities.secret_scan.as_mut() {
        secret_scan.effective_mode = secret_mode.as_str().to_string();
    }

    // Output as JSON
    let output = serde_json::to_string_pretty(&capabilities)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to serialize capabilities: {}", e)))?;

    println!("{}", output);

    Ok(())
}

fn cmd_schema(command: cli::SchemaCommand) -> Result<()> {
    match command {
        cli::SchemaCommand::List(opts) => {
            debug_assert_eq!(opts.format, "json");
            let catalog = service::schema_catalog()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&catalog).map_err(|error| {
                    Error::Internal(anyhow::anyhow!(
                        "Failed to serialize schema catalog: {}",
                        error
                    ))
                })?
            );
            Ok(())
        }
        cli::SchemaCommand::Show(opts) => {
            debug_assert_eq!(opts.format, "json");
            println!(
                "{}",
                serde_json::to_string_pretty(&service::schema_document(&opts.schema_ref)?)?
            );
            Ok(())
        }
        cli::SchemaCommand::Explain(opts) => {
            let explanation = service::schema_explanation(&opts.schema_ref)?;
            if opts.format == "markdown" {
                print!("{}", service::schema_explanation_markdown(&explanation));
            } else {
                println!("{}", serde_json::to_string_pretty(&explanation)?);
            }
            Ok(())
        }
    }
}

fn cmd_query(opts: cli::QueryOptions) -> Result<()> {
    if let Some(checkpoint) = opts.checkpoint.as_deref() {
        if opts.list_views
            || opts.delete_view.is_some()
            || opts.view.is_some()
            || opts.save_as.is_some()
        {
            return Err(Error::cli_usage(
                "--checkpoint is read-only and cannot be combined with saved-view operations",
            ));
        }
        let query_json = read_query_document(opts.file.as_deref(), opts.json.as_deref())?;
        let query = service::parse_query(&query_json)?;
        let report = service::query_checkpoint(std::path::Path::new(checkpoint), &query)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }

    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::cli_usage("No bead workspace found. Run 'bead init' first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Handle list views
    if opts.list_views {
        return cmd_list_views(&conn);
    }

    // Handle delete view
    if let Some(view_name) = opts.delete_view {
        return cmd_delete_view(&conn, &view_name);
    }

    // Handle execute saved view
    if let Some(view_name) = opts.view {
        return cmd_execute_view(&conn, &view_name, opts.output_json);
    }

    // Load query from file or inline JSON
    let query_json = read_query_document(opts.file.as_deref(), opts.json.as_deref())?;

    // Parse and validate query
    let query = service::parse_query(&query_json)?;

    // Execute query
    let issues = service::execute_query(&conn, &query)?;

    // Apply projection if specified
    let results: Vec<serde_json::Value> = if let Some(ref projection) = query.projection {
        issues
            .iter()
            .map(|issue| service::project_issue(issue, projection).unwrap())
            .collect()
    } else {
        issues
            .iter()
            .map(|issue| serde_json::to_value(issue).unwrap())
            .collect()
    };

    // Save as view if requested
    if let Some(view_name) = opts.save_as {
        cmd_save_view(&conn, &view_name, &query, &query_json)?;
        println!("Saved view: {}", view_name);
    }

    // Output results
    if opts.output_json {
        let output = serde_json::to_string_pretty(&results)
            .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to serialize results: {}", e)))?;
        println!("{}", output);
    } else {
        // Human-readable output
        println!("Found {} issues", results.len());
        for result in &results {
            println!("  - {}", result);
        }
    }

    Ok(())
}

fn read_query_document(file: Option<&str>, inline: Option<&str>) -> Result<String> {
    match (file, inline) {
        (Some(_), Some(_)) => Err(Error::cli_usage(
            "Specify exactly one query document source: --file <path> or --json/--query '<query>'",
        )),
        (Some(path), None) => std::fs::read_to_string(path).map_err(|error| {
            Error::Internal(anyhow::anyhow!("Failed to read query file: {error}"))
        }),
        (None, Some(json)) => Ok(json.to_string()),
        (None, None) => Err(Error::cli_usage(
            "Query specification required. Use --file <path> or --json '<query>'",
        )),
    }
}

fn cmd_list_views(conn: &rusqlite::Connection) -> Result<()> {
    let views = service::list_views(conn)?;

    if views.is_empty() {
        println!("No saved views found.");
        return Ok(());
    }

    println!("Saved views ({}):", views.len());
    for view in views {
        println!("  - {} ({})", view.name, view.description);
        println!("    Created: {}", view.created_at);
        println!("    Updated: {}", view.updated_at);
    }

    Ok(())
}

fn cmd_delete_view(conn: &rusqlite::Connection, view_name: &str) -> Result<()> {
    service::delete_view(conn, view_name)?;
    println!("Deleted view: {}", view_name);
    Ok(())
}

fn cmd_execute_view(conn: &rusqlite::Connection, view_name: &str, output_json: bool) -> Result<()> {
    let view = service::get_view(conn, view_name)?;
    let query = service::parse_query(&view.query_json).map_err(|e| {
        Error::validation(format!(
            "Saved view '{}' has an invalid stored query: {}",
            view_name, e
        ))
    })?;

    // Execute query
    let issues = service::execute_query(conn, &query)?;

    // Apply projection if specified
    let results: Vec<serde_json::Value> = if let Some(ref projection) = query.projection {
        issues
            .iter()
            .map(|issue| service::project_issue(issue, projection).unwrap())
            .collect()
    } else {
        issues
            .iter()
            .map(|issue| serde_json::to_value(issue).unwrap())
            .collect()
    };

    // Output results
    if output_json {
        let output = serde_json::to_string_pretty(&results)
            .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to serialize results: {}", e)))?;
        println!("{}", output);
    } else {
        // Human-readable output
        println!("Found {} issues", results.len());
        for result in &results {
            println!("  - {}", result);
        }
    }

    Ok(())
}

fn cmd_save_view(
    conn: &rusqlite::Connection,
    view_name: &str,
    query: &service::Query,
    query_json: &str,
) -> Result<()> {
    let description = format!("Query with {} predicates", query.predicates.len());

    service::save_view(conn, view_name, &description, query_json)?;

    Ok(())
}

fn cmd_changes(opts: cli::ChangesOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // The default contract stays lenient for compatibility with existing
    // fixtures that hold cursors ahead of the event stream; --strict selects
    // the V2 contract, which requests resynchronization for those cursors.
    let contract = if opts.strict {
        service::CursorContract::V2
    } else {
        service::CursorContract::V1
    };

    // Handle different modes
    if opts.latest {
        // Get latest cursor position
        let snapshot = service::get_snapshot_identity(&conn)?;
        if opts.json {
            let output = serde_json::to_string_pretty(&snapshot).map_err(|e| {
                Error::Internal(anyhow::anyhow!("Failed to serialize snapshot: {}", e))
            })?;
            println!("{}", output);
        } else {
            println!("Latest cursor: {}", snapshot.max_sequence);
            println!("Workspace UUID: {}", snapshot.workspace_uuid);
            println!("Checksum: {}", snapshot.checksum);
            println!("Timestamp: {}", snapshot.timestamp);
        }
        return Ok(());
    }

    if opts.snapshot {
        // Get current snapshot identity
        let snapshot = service::get_snapshot_identity(&conn)?;
        if opts.json {
            let output = serde_json::to_string_pretty(&snapshot).map_err(|e| {
                Error::Internal(anyhow::anyhow!("Failed to serialize snapshot: {}", e))
            })?;
            println!("{}", output);
        } else {
            println!("Current snapshot identity:");
            println!("  Workspace UUID: {}", snapshot.workspace_uuid);
            println!("  Max sequence: {}", snapshot.max_sequence);
            println!("  Checksum: {}", snapshot.checksum);
            println!("  Timestamp: {}", snapshot.timestamp);
        }
        return Ok(());
    }

    if let Some(cursor_str) = opts.validate {
        // Validate cursor and check for gaps
        let cursor = service::Cursor::from_string(&cursor_str)?;
        let is_valid = service::validate_cursor_with_contract(&conn, &cursor, contract)?;

        if opts.json {
            let result = serde_json::json!({
                "cursor": cursor_str,
                "valid": is_valid,
                "strict": opts.strict,
            });
            println!("{}", serde_json::to_string_pretty(&result).unwrap());
        } else {
            if is_valid {
                println!("Cursor '{}' is valid - no gaps detected", cursor_str);
            } else {
                println!(
                    "Cursor '{}' is INVALID - resynchronization required",
                    cursor_str
                );
            }

            // Show gap details if available. An invalid cursor with no gap
            // details is ahead of the event stream (strict contract): the
            // consumer holds a position the store never reached.
            if let Some(gap_info) = service::get_gap_info(&conn, &cursor)? {
                println!("  Gap details:");
                println!("    Expected sequence: {}", gap_info.expected);
                println!("    Actual first sequence: {}", gap_info.actual);
                println!("    Gap size: {} events", gap_info.gap_size);
            } else if !is_valid {
                println!(
                    "  The cursor is ahead of the event stream - resynchronize from a full checkpoint."
                );
            }
        }

        return if is_valid {
            Ok(())
        } else {
            Err(Error::validation(
                "Cursor invalid - resynchronization required",
            ))
        };
    }

    if opts.since.is_none() {
        // Default: show current snapshot info
        let snapshot = service::get_snapshot_identity(&conn)?;
        if opts.json {
            let output = serde_json::to_string_pretty(&snapshot).map_err(|e| {
                Error::Internal(anyhow::anyhow!("Failed to serialize snapshot: {}", e))
            })?;
            println!("{}", output);
        } else {
            println!("Current workspace state:");
            println!("  Workspace UUID: {}", snapshot.workspace_uuid);
            println!("  Max sequence: {}", snapshot.max_sequence);
            println!("  Checksum: {}", snapshot.checksum);
            println!("  Timestamp: {}", snapshot.timestamp);
            println!();
            println!("Use --since <cursor> to get changes since a specific position");
            println!("Use --latest to get the latest cursor position");
            println!("Use --validate <cursor> to check for gaps");
        }
        return Ok(());
    }

    // Get changes since cursor
    let cursor_str = opts.since.unwrap();
    let cursor = service::Cursor::from_string(&cursor_str)?;
    let change_feed = service::get_changes_since_with_contract(&conn, &cursor, contract)?;

    if opts.json {
        let output = serde_json::to_string_pretty(&change_feed).map_err(|e| {
            Error::Internal(anyhow::anyhow!("Failed to serialize change feed: {}", e))
        })?;
        println!("{}", output);
    } else {
        println!("Change feed since cursor position {}:", cursor.sequence);
        println!(
            "  Snapshot: {} (seq: {})",
            change_feed.snapshot.workspace_uuid, change_feed.snapshot.max_sequence
        );
        println!("  Total available: {} events", change_feed.total_available);
        println!("  Returned: {} events", change_feed.returned_count);
        println!("  Has gaps: {}", change_feed.has_gaps);
        println!();

        if change_feed.has_gaps {
            println!("WARNING: Gaps detected in event sequence!");
            println!("Consumers should resynchronize from full checkpoint.");
            println!();

            if let Some(gap_info) = service::get_gap_info(&conn, &cursor)? {
                println!("Gap details:");
                println!("  Expected sequence: {}", gap_info.expected);
                println!("  Actual first sequence: {}", gap_info.actual);
                println!("  Gap size: {} events", gap_info.gap_size);
                println!();
            }
        }

        if change_feed.mutations.is_empty() {
            println!("No new mutations since cursor position.");
        } else {
            println!("Mutations:");
            for mutation in &change_feed.mutations {
                println!(
                    "  [{}] {} - {}",
                    mutation.sequence,
                    mutation.kind,
                    mutation
                        .issue_id
                        .as_ref()
                        .unwrap_or(&"(workspace)".to_string())
                );
                println!("    Time: {}", mutation.time);
                if let Some(actor) = &mutation.actor {
                    println!("    Actor: {}", actor);
                }
            }
        }

        println!();
        println!("Next cursor: {}", change_feed.snapshot.max_sequence);
    }

    Ok(())
}

fn cmd_data(opts: cli::DataCommand) -> Result<()> {
    match opts {
        cli::DataCommand::Set(data_opts) => cmd_data_set(data_opts),
        cli::DataCommand::Get(data_opts) => cmd_data_get(data_opts),
        cli::DataCommand::List(data_opts) => cmd_data_list(data_opts),
        cli::DataCommand::Remove(data_opts) => cmd_data_remove(data_opts),
    }
}

fn cmd_data_set(opts: cli::DataSetOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Parse JSON value
    let input = opts
        .value
        .as_deref()
        .ok_or_else(|| Error::cli_usage("exactly one of --value and --value-file is required"))?;
    let value: serde_json::Value = serde_json::from_str(input)
        .map_err(|e| Error::validation(format!("Invalid JSON value: {}", e)))?;

    // Set the data
    service::set_data(
        &mut store,
        &opts.id,
        &opts.namespace,
        &opts.schema_ref,
        &value,
    )?;

    eprintln!("Set structured data:");
    eprintln!("  Issue: {}", opts.id);
    eprintln!("  Namespace: {}", opts.namespace);
    eprintln!("  Schema: {}", opts.schema_ref);

    Ok(())
}

fn cmd_data_get(opts: cli::DataGetOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let result = service::get_data(&mut store, &opts.id, &opts.namespace)?;

    match result {
        Some((schema_ref, value)) => {
            if opts.json {
                let output = serde_json::json!({
                    "issue_id": opts.id,
                    "namespace": opts.namespace,
                    "schema_ref": schema_ref,
                    "value": value
                });
                println!("{}", serde_json::to_string(&output).unwrap());
            } else {
                eprintln!("Structured data:");
                eprintln!("  Issue: {}", opts.id);
                eprintln!("  Namespace: {}", opts.namespace);
                eprintln!("  Schema: {}", schema_ref);
                eprintln!("  Value: {}", serde_json::to_string_pretty(&value).unwrap());
            }
        }
        None => {
            return Err(Error::not_found(format!(
                "No structured data found for namespace '{}' on issue '{}'",
                opts.namespace, opts.id
            )));
        }
    }

    Ok(())
}

fn cmd_data_list(opts: cli::DataListOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let namespaces = service::list_data(&mut store, &opts.id)?;

    if opts.json {
        let output: Vec<serde_json::Value> = namespaces
            .into_iter()
            .map(|(namespace, schema_ref)| {
                serde_json::json!({
                    "namespace": namespace,
                    "schema_ref": schema_ref
                })
            })
            .collect();
        println!("{}", serde_json::to_string(&output).unwrap());
    } else {
        if namespaces.is_empty() {
            eprintln!("No structured data found for issue '{}'", opts.id);
        } else {
            eprintln!("Structured data for issue '{}':", opts.id);
            for (namespace, schema_ref) in namespaces {
                eprintln!("  {} (schema: {})", namespace, schema_ref);
            }
        }
    }

    Ok(())
}

fn cmd_data_remove(opts: cli::DataRemoveOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    service::remove_data(&mut store, &opts.id, &opts.namespace)?;

    eprintln!("Removed structured data:");
    eprintln!("  Issue: {}", opts.id);
    eprintln!("  Namespace: {}", opts.namespace);

    Ok(())
}

fn cmd_recurrence(opts: cli::RecurrenceCommand) -> Result<()> {
    match opts {
        cli::RecurrenceCommand::Create(opts) => cmd_recurrence_create(opts),
        cli::RecurrenceCommand::Show(opts) => cmd_recurrence_show(opts),
        cli::RecurrenceCommand::List(opts) => cmd_recurrence_list(opts),
        cli::RecurrenceCommand::Delete(opts) => cmd_recurrence_delete(opts),
        cli::RecurrenceCommand::Materialize(opts) => cmd_recurrence_materialize(opts),
        cli::RecurrenceCommand::History(opts) => cmd_recurrence_history(opts),
    }
}

fn cmd_recurrence_create(opts: cli::RecurrenceCreateOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Parse labels if provided
    let labels = if let Some(ref labels_str) = opts.labels {
        if labels_str.is_empty() {
            None
        } else {
            Some(
                labels_str
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            )
        }
    } else {
        None
    };

    let request = crate::model::recurrence::CreateTemplateRequest {
        id: opts.id.clone(),
        title: opts.title.clone(),
        description: opts.description.clone(),
        base_title_template: opts.base_title_template.clone(),
        base_description: opts.base_description.clone(),
        priority: opts.priority,
        issue_type: opts.issue_type,
        labels,
    };

    let template = service::create_template(store.conn_mut(), request)?;

    eprintln!("Created recurrence template:");
    eprintln!("  ID: {}", template.id);
    eprintln!("  Title: {}", template.title);
    eprintln!("  Title Template: {}", template.base_title_template);
    eprintln!("  Priority: {}", template.priority);
    eprintln!("  Issue Type: {}", template.issue_type);
    if let Some(ref description) = template.description {
        eprintln!("  Description: {}", description);
    }
    if let Ok(labels_vec) = template.get_labels() {
        if !labels_vec.is_empty() {
            eprintln!("  Labels: {}", labels_vec.join(", "));
        }
    }

    Ok(())
}

fn cmd_recurrence_show(opts: cli::RecurrenceShowOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let template = service::get_template(store.conn(), &opts.id)?;
    let history = service::get_materialization_history(store.conn(), &opts.id)?;

    if opts.json {
        let output = serde_json::json!({
            "template": template,
            "history": history
        });
        println!("{}", output);
    } else {
        eprintln!("Recurrence Template:");
        eprintln!("  ID: {}", template.id);
        eprintln!("  Title: {}", template.title);
        if let Some(ref description) = template.description {
            eprintln!("  Description: {}", description);
        }
        eprintln!("  Title Template: {}", template.base_title_template);
        if let Some(ref base_description) = template.base_description {
            eprintln!("  Description Template: {}", base_description);
        }
        eprintln!("  Priority: {}", template.priority);
        eprintln!("  Issue Type: {}", template.issue_type);
        if let Ok(labels_vec) = template.get_labels() {
            if !labels_vec.is_empty() {
                eprintln!("  Labels: {}", labels_vec.join(", "));
            }
        }
        eprintln!("  Created At: {}", template.created_at);

        eprintln!("\nMaterialization History:");
        if history.is_empty() {
            eprintln!("  No occurrences materialized yet");
        } else {
            for mat in &history {
                eprintln!(
                    "  Sequence {}: Issue {} (materialized {})",
                    mat.series_sequence, mat.occurrence_id, mat.materialized_at
                );
                if let Some(ref actor) = mat.actor {
                    eprintln!("    Actor: {}", actor);
                }
            }
        }
    }

    Ok(())
}

fn cmd_recurrence_list(opts: cli::RecurrenceListOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let templates = service::list_templates(store.conn())?;

    if opts.json {
        let output = serde_json::to_string_pretty(&templates).unwrap();
        println!("{}", output);
    } else {
        if templates.is_empty() {
            eprintln!("No recurrence templates found");
        } else {
            eprintln!("Recurrence Templates:");
            for template in &templates {
                let history = service::get_materialization_history(store.conn(), &template.id)
                    .unwrap_or_default();
                let count = history.len();

                eprintln!(
                    "  {} - {} ({} occurrence(s))",
                    template.id, template.title, count
                );
            }
        }
    }

    Ok(())
}

fn cmd_recurrence_delete(opts: cli::RecurrenceDeleteOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    service::delete_template(store.conn_mut(), &opts.id)?;

    eprintln!("Deleted recurrence template: {}", opts.id);

    Ok(())
}

fn cmd_recurrence_materialize(opts: cli::RecurrenceMaterializeOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let (_issue_id, materialization) =
        service::materialize_next_occurrence(store.conn_mut(), &opts.id, opts.actor.as_deref())?;

    eprintln!("Materialized next occurrence:");
    eprintln!("  Template: {}", materialization.template_id);
    eprintln!("  Sequence: {}", materialization.series_sequence);
    eprintln!("  Issue ID: {}", materialization.occurrence_id);
    if let Some(ref actor) = materialization.actor {
        eprintln!("  Actor: {}", actor);
    }
    eprintln!("  Materialized At: {}", materialization.materialized_at);

    Ok(())
}

fn cmd_why(opts: cli::WhyOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Generate comprehensive why explanation
    let explanation = service::explain_why(&conn, &opts.id)?;

    if opts.json {
        // Output machine-readable JSON
        let output = serde_json::to_string_pretty(&explanation).map_err(|e| {
            Error::Internal(anyhow::anyhow!(
                "Failed to serialize why explanation: {}",
                e
            ))
        })?;
        println!("{}", output);
    } else {
        // Human-readable explanation
        print_human_readable_why(&explanation);
    }

    Ok(())
}

fn print_human_readable_why(why: &service::WhyExplanation) {
    println!("Why explanation for: {}", why.issue_id);

    // Status section
    println!("\n=== Status ===");
    println!("Base Status: {}", why.base_status);
    println!("Effective Status: {}", why.effective_status);
    println!("Ready: {}", if why.is_ready { "Yes" } else { "No" });
    println!(
        "Assigned: {}",
        why.assignee.as_ref().unwrap_or(&"None".to_string())
    );
    println!("Manual Blocked: {}", why.manual_blocked);
    println!("Priority: P{}", why.priority);
    println!("Issue Type: {}", why.issue_type);

    // Timing information
    println!("\n=== Timing ===");
    println!("Created: {}", why.created_at);
    println!("Updated: {}", why.updated_at);
    if let Some(closed_at) = &why.closed_at {
        println!("Closed: {}", closed_at);
        println!(
            "Closed By: {}",
            why.closed_by.as_deref().unwrap_or("unknown")
        );
        println!(
            "Reason: {}",
            why.close_reason.as_deref().unwrap_or("unknown")
        );
    }

    // Blockers section
    println!("\n=== Blockers ===");
    if why.blockers.active_blocker_count > 0 {
        println!("Active Blockers: {}", why.blockers.active_blocker_count);
        for blocker in &why.blockers.active_blockers {
            println!("  - {} ({})", blocker.issue_id, blocker.title);
            println!("    Status: {}", blocker.status);
            if blocker.is_conditional {
                println!(
                    "    Conditional: {}",
                    blocker
                        .condition_explanation
                        .as_ref()
                        .unwrap_or(&"No condition".to_string())
                );
            }
        }
    } else if why.blockers.total_dependency_count > 0 {
        println!(
            "No active blockers (has {} inactive dependencies)",
            why.blockers.total_dependency_count
        );
    } else {
        println!("No dependencies");
    }

    // Ranking factors section
    println!("\n=== Ranking Factors ===");
    println!(
        "Declared Priority: P{}",
        why.ranking_factors.declared_priority
    );
    println!(
        "Effective Priority: P{}",
        why.ranking_factors.effective_priority
    );
    if let Some(age_seconds) = why.ranking_factors.ready_age_seconds {
        let age_minutes = age_seconds / 60;
        println!(
            "Ready Age: {} seconds ({} minutes)",
            age_seconds, age_minutes
        );
    } else {
        println!("Ready Age: Not currently ready");
    }
    println!(
        "Attempt Tier: {}",
        tier_name(why.ranking_factors.attempt_tier)
    );
    println!(
        "Consecutive Failures: {}",
        why.ranking_factors.consecutive_failures
    );
    if let Some(last_claim) = why.ranking_factors.last_claim_sequence {
        println!("Last Claim Sequence: {}", last_claim);
    } else {
        println!("Last Claim Sequence: Never claimed");
    }

    if let Some(impact) = &why.ranking_factors.graph_impact {
        println!("\n=== Graph Impact ===");
        println!("Immediate Unlock Count: {}", impact.immediate_unlock_count);
        println!("Downstream Reach: {}", impact.downstream_reach);
        println!(
            "Critical Path Reduction: {}",
            impact.critical_path_reduction
        );
        if !impact.unlocked_priorities.is_empty() {
            println!("Unlocked Priorities: {:?}", impact.unlocked_priorities);
        }
    }

    // Legal operations section
    println!("\n=== Legal Operations ===");
    println!("Current State: {}", why.base_status);
    for operation in &why.legal_operations {
        let status = if operation.is_valid { "✓" } else { "✗" };
        println!(
            "{} {} - {}",
            status,
            operation.operation,
            operation
                .command_example
                .as_ref()
                .unwrap_or(&"".to_string())
        );
        if let Some(reason) = &operation.invalid_reason {
            println!("    Reason: {}", reason);
        }
    }

    // Attempt information section
    if let Some(attempt_info) = &why.attempt_info {
        println!("\n=== Attempt Information ===");
        println!("Current Tier: {}", attempt_info.current_tier);
        println!(
            "Consecutive Failures: {}",
            attempt_info.consecutive_failures
        );
        println!("Tier Description: {}", attempt_info.tier_description);

        if let Some(last_attempt) = &attempt_info.last_attempt {
            println!("\nLast Attempt:");
            println!("  Attempt ID: {}", last_attempt.attempt_id);
            println!("  Outcome: {}", last_attempt.outcome);
            println!("  Action: {}", last_attempt.action);
            if let Some(reason) = &last_attempt.reason {
                println!("  Reason: {}", reason);
            }
            println!("  Created At: {}", last_attempt.created_at);
            println!("  Receipt ID: {}", last_attempt.receipt_id);
            println!("  Actor: {}", last_attempt.actor);
        }

        if !attempt_info.attempt_history.is_empty() {
            println!(
                "\nAttempt History (most recent {}):",
                attempt_info.attempt_history.len()
            );
            for (i, entry) in attempt_info.attempt_history.iter().enumerate() {
                println!("  {}. {}", i + 1, entry.attempt_id);
                println!("     Outcome: {}", entry.outcome);
                println!("     Resulting Revision: {}", entry.resulting_revision);
                println!("     Resulting Tier: {}", entry.resulting_tier);
                println!("     Created At: {}", entry.created_at);
                println!("     Receipt ID: {}", entry.receipt_id);
            }
        }
    }

    // Reason codes section
    if !why.reasons.is_empty() {
        println!("\n=== Reason Codes ===");
        for reason in &why.reasons {
            println!("  - {:?}", reason);
        }
    }
}

fn cmd_analyze_exclusion(opts: cli::AnalyzeExclusionOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Run exclusion analysis
    let analysis = service::analyze_exclusion(&conn, &opts.limit, opts.show_sql)?;

    // Attach as comment if requested
    if let Some(target_id) = &opts.attach {
        let comment_body = if opts.json {
            serde_json::to_string_pretty(&analysis).map_err(|e| {
                Error::Internal(anyhow::anyhow!(
                    "Failed to serialize exclusion analysis: {}",
                    e
                ))
            })?
        } else {
            // For text output, create a summary
            let mut summary = String::new();
            summary.push_str("# Exclusion Analysis\n\n");
            summary.push_str(&format!("**Total open beads:** {}\n", analysis.total_open));
            summary.push_str(&format!("**Ready frontier:** {}\n", analysis.ready_count));
            summary.push_str(&format!("**Excluded:** {}\n\n", analysis.excluded_count));

            if !analysis.exclusion_summary.is_empty() {
                summary.push_str("**Exclusion breakdown:**\n");
                for (rule, count) in &analysis.exclusion_summary {
                    summary.push_str(&format!("- {}: {}\n", rule, count));
                }
            }

            if !analysis.open_but_invisible.is_empty() {
                summary.push_str("\n**Open but invisible beads:**\n");
                for bead in &analysis.open_but_invisible {
                    summary.push_str(&format!("- {}: ", bead.id));
                    for (i, reason) in bead.exclusion_reasons.iter().enumerate() {
                        if i > 0 {
                            summary.push_str(", ");
                        }
                        summary.push_str(reason);
                    }
                    summary.push('\n');
                }
            }

            summary
        };

        // Use "system" as the default actor for automated comments
        service::add_comment(&conn, target_id, &comment_body, "system")?;
        eprintln!("Analysis attached as comment to bead {}", target_id);
    }

    // Render only after the optional semantic attachment succeeds. A failed
    // attachment must not emit a write-time success summary.
    if opts.json {
        let output = if opts.attach.is_some() {
            serde_json::to_string_pretty(&scan::decorate_mutation(&analysis)?)?
        } else {
            serde_json::to_string_pretty(&analysis)?
        };
        println!("{}", output);
    } else {
        print_human_readable_exclusion_analysis(&analysis);
    }

    Ok(())
}

fn print_human_readable_exclusion_analysis(analysis: &service::ExclusionAnalysis) {
    println!("=== Bead Exclusion Analysis ===");
    println!();
    println!("**Summary:**");
    println!("  Total open beads: {}", analysis.total_open);
    println!("  Ready frontier: {}", analysis.ready_count);
    println!("  Excluded: {}", analysis.excluded_count);

    if !analysis.exclusion_summary.is_empty() {
        println!();
        println!("**Exclusion Rule Summary:**");
        for (rule, count) in &analysis.exclusion_summary {
            println!("  - {}: {} bead(s)", rule, count);
        }
    }

    if !analysis.ready_beads.is_empty() {
        println!();
        println!(
            "**Ready Frontier ({} bead(s))**:",
            analysis.ready_beads.len()
        );
        for bead in &analysis.ready_beads {
            println!("  ✓ {} [{}]", bead.id, bead.title);
            println!("    Priority: P{}", bead.priority);
        }
    }

    if !analysis.excluded_beads.is_empty() {
        println!();
        println!(
            "**Excluded Beads ({} bead(s))**:",
            analysis.excluded_beads.len()
        );
        for bead in &analysis.excluded_beads {
            println!("  ✗ {} [{}]", bead.id, bead.title);
            println!("    Reasons:");
            for reason in &bead.exclusion_reasons {
                println!("      - {}", reason);
            }
        }
    }

    if !analysis.open_but_invisible.is_empty() {
        println!();
        println!(
            "**Open But Invisible ({} bead(s))**:",
            analysis.open_but_invisible.len()
        );
        println!("  (These beads are 'open' but excluded from the ready frontier)");
        for bead in &analysis.open_but_invisible {
            println!("  • {} [{}]", bead.id, bead.title);
            println!("    Excluded by:");
            for reason in &bead.exclusion_reasons {
                println!("      - {}", reason);
            }
        }
    }

    if analysis.ready_count == 0 && analysis.total_open > 0 {
        println!();
        println!("**⚠ STARVATION DETECTED:**");
        println!(
            "  All {} open bead(s) are excluded from the ready frontier.",
            analysis.total_open
        );
        println!("  No work is claimable. Use 'bead analyze-exclusion' to diagnose why.");
    }
}

fn cmd_compare(opts: cli::CompareOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Perform cross-profile comparison
    let comparison = service::compare_issue_profiles(&conn, &opts.id, &opts.source, &opts.target)?;

    if opts.json {
        // Output machine-readable JSON
        let output = serde_json::to_string_pretty(&comparison).map_err(|e| {
            Error::Internal(anyhow::anyhow!(
                "Failed to serialize comparison result: {}",
                e
            ))
        })?;
        println!("{}", output);
    } else {
        // Human-readable comparison
        print_human_readable_comparison(&comparison);
    }

    Ok(())
}

fn print_human_readable_comparison(comparison: &service::ComparisonResult) {
    println!("Cross-profile comparison for: {}", comparison.issue_id);
    println!("Source Profile: {}", comparison.source_profile);
    println!("Target Profile: {}", comparison.target_profile);

    println!("\n=== Comparison Summary ===");
    println!("Total Fields: {}", comparison.summary.total_fields);
    println!("Preserved: {}", comparison.summary.preserved_count);
    println!("Transformed: {}", comparison.summary.transformed_count);
    println!("Omitted: {}", comparison.summary.omitted_count);
    println!("Added: {}", comparison.summary.added_count);
    println!("Unsupported: {}", comparison.summary.unsupported_count);

    println!("\n=== Field-by-Field Comparison ===");
    for field_comparison in &comparison.field_comparisons {
        let status_symbol = match field_comparison.status {
            service::FieldStatus::Preserved => "✓",
            service::FieldStatus::Transformed => "~",
            service::FieldStatus::Omitted => "-",
            service::FieldStatus::Added => "+",
            service::FieldStatus::Unsupported => "?",
        };

        println!(
            "{} [{}] {}",
            status_symbol,
            field_comparison.field_path,
            format_comparison_status(&field_comparison.status)
        );

        if let Some(source_val) = &field_comparison.source_value {
            println!("  Source: {}", truncate_value(source_val));
        }
        if let Some(target_val) = &field_comparison.target_value {
            println!("  Target: {}", truncate_value(target_val));
        }
    }
}

fn format_comparison_status(status: &service::FieldStatus) -> &'static str {
    match status {
        service::FieldStatus::Preserved => "Preserved",
        service::FieldStatus::Transformed => "Transformed",
        service::FieldStatus::Omitted => "Omitted in target",
        service::FieldStatus::Added => "Added in target",
        service::FieldStatus::Unsupported => "Unsupported",
    }
}

fn truncate_value(value: &serde_json::Value) -> String {
    let json_str = value.to_string();
    if json_str.len() > 60 {
        format!("{}...", &json_str[..57])
    } else {
        json_str
    }
}

fn cmd_policy(opts: cli::PolicyCommand) -> Result<()> {
    match opts {
        cli::PolicyCommand::Check(check_opts) => cmd_policy_check(check_opts),
    }
}

fn cmd_policy_check(opts: cli::PolicyCheckOptions) -> Result<()> {
    // Discover workspace
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    // Build workspace configuration for validation
    let workspace_config = build_workspace_config(&conn, &config, &opts)?;

    // Run policy validation
    let diagnostics = validate_workspace_policy(&workspace_config)?;

    // Output results
    if opts.format == "json" {
        let output = serde_json::to_string_pretty(&diagnostics).map_err(|e| {
            Error::Internal(anyhow::anyhow!(
                "Failed to serialize policy diagnostics: {}",
                e
            ))
        })?;
        println!("{}", output);
    } else {
        print_human_readable_policy_diagnostics(&diagnostics);
    }

    Ok(())
}

/// Build workspace configuration for policy validation
fn build_workspace_config(
    _conn: &rusqlite::Connection,
    _config: &store::WorkspaceConfig,
    opts: &cli::PolicyCheckOptions,
) -> Result<WorkspaceConfig> {
    // Use provided policy or default to fifo-v1
    let scheduling_policy = opts.policy.clone().unwrap_or_else(|| "fifo-v1".to_string());

    // Use provided version or default to v1
    let scheduling_policy_version = opts
        .policy_version
        .clone()
        .unwrap_or_else(|| "v1".to_string());

    let config_schema_version = "v1".to_string();

    // Build empty parameters map (could be populated from database in future)
    let scheduling_params = std::collections::HashMap::new();

    Ok(WorkspaceConfig {
        scheduling_policy,
        scheduling_policy_version,
        config_schema_version,
        scheduling_params,
    })
}

/// Print human-readable policy diagnostics
fn print_human_readable_policy_diagnostics(diagnostics: &service::PolicyDiagnostics) {
    println!("Workspace Policy Validation");
    println!("\nConfiguration:");
    println!("  Schema Version: {}", diagnostics.config_schema_version);
    println!("  Policy Version: {}", diagnostics.policy_version);

    println!("\nOverall Status: {}", format_status(&diagnostics.status));

    if !diagnostics.validation_success {
        println!("\n⚠️  Validation failed: Unknown configuration version");
        println!("The workspace configuration uses schema or policy versions that are not");
        println!("recognized by this version of bead-rs. Policy validation cannot continue.");
        return;
    }

    if diagnostics.findings.is_empty() {
        println!("\n✅ No policy issues found");
        return;
    }

    println!("\nFindings ({} total):", diagnostics.summary.total_findings);
    println!(
        "  Critical: {} | Error: {} | Warning: {} | Info: {}",
        diagnostics.summary.critical_count,
        diagnostics.summary.error_count,
        diagnostics.summary.warning_count,
        diagnostics.summary.info_count
    );

    for finding in &diagnostics.findings {
        println!("\n{}", format_severity(&finding.severity));
        println!("  Category: {}", format_category(&finding.category));
        println!("  {}", finding.message);

        if let Some(ref location) = finding.location {
            println!("  Location: {}", location);
        }

        if let Some(ref key) = finding.config_key {
            println!("  Config Key: {}", key);
        }

        if let Some(ref recommendation) = finding.recommendation {
            println!("  Recommendation: {}", recommendation);
        }
    }
}

/// Format diagnostic status
fn format_status(status: &service::PolicyDiagnosticStatus) -> String {
    match status {
        service::PolicyDiagnosticStatus::Healthy => "✅ Healthy".to_string(),
        service::PolicyDiagnosticStatus::Warning => "⚠️  Warning".to_string(),
        service::PolicyDiagnosticStatus::Error => "❌ Error".to_string(),
        service::PolicyDiagnosticStatus::UnknownVersion => "❓ Unknown Version".to_string(),
    }
}

/// Format finding severity
fn format_severity(severity: &service::FindingSeverity) -> String {
    match severity {
        service::FindingSeverity::Critical => "🔴 CRITICAL".to_string(),
        service::FindingSeverity::Error => "❌ ERROR".to_string(),
        service::FindingSeverity::Warning => "⚠️  WARNING".to_string(),
        service::FindingSeverity::Info => "ℹ️  INFO".to_string(),
    }
}

/// Format finding category
fn format_category(category: &service::FindingCategory) -> String {
    match category {
        service::FindingCategory::Contradictory => "Contradictory".to_string(),
        service::FindingCategory::Unreachable => "Unreachable".to_string(),
        service::FindingCategory::Redundant => "Redundant".to_string(),
        service::FindingCategory::InvalidValue => "Invalid Value".to_string(),
        service::FindingCategory::MissingRequired => "Missing Required".to_string(),
        service::FindingCategory::Deprecated => "Deprecated".to_string(),
        service::FindingCategory::VersionCompatibility => "Version Compatibility".to_string(),
        service::FindingCategory::Ineffective => "Ineffective".to_string(),
        service::FindingCategory::Info => "Info".to_string(),
    }
}

/// Convert attempt tier to human-readable name
fn tier_name(tier: i64) -> &'static str {
    match tier {
        0 => "Unproven",
        1 => "Retryable",
        2 => "Struggling",
        3 => "Quarantined",
        _ => "Unknown",
    }
}

fn cmd_recurrence_history(opts: cli::RecurrenceHistoryOptions) -> Result<()> {
    let config = store::WorkspaceConfig::discover()?
        .ok_or_else(|| Error::workspace("No workspace found. Run `bead init` first."))?;

    let db_path = config.database_path();
    let mut store = store::SqliteStore::with_path(&db_path)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to open database: {}", e)))?;

    let template = service::get_template(store.conn(), &opts.id)?;
    let history = service::get_materialization_history(store.conn(), &opts.id)?;

    if opts.json {
        let output = serde_json::to_string_pretty(&history).unwrap();
        println!("{}", output);
    } else {
        eprintln!("Materialization History for: {}", template.title);
        if history.is_empty() {
            eprintln!("  No occurrences materialized yet");
        } else {
            for mat in &history {
                eprintln!(
                    "  Sequence {}: Issue {} (materialized {})",
                    mat.series_sequence, mat.occurrence_id, mat.materialized_at
                );
                if let Some(ref actor) = mat.actor {
                    eprintln!("    Actor: {}", actor);
                }
            }
        }
    }

    Ok(())
}

fn cmd_watchdog(opts: cli::WatchdogOptions) -> Result<()> {
    // Discover workspace
    let config = match store::WorkspaceConfig::probe()? {
        store::WorkspaceState::Ready(config) => config,
        store::WorkspaceState::NotFound => {
            return Err(Error::workspace(
                "No workspace found. Run `bead init` first.",
            ));
        }
        store::WorkspaceState::Uninitialized { root: _, db_path } => {
            return Err(Error::workspace(format!(
                "Workspace database at {} is uninitialized. Run `bead init` first.",
                db_path.display()
            )));
        }
        store::WorkspaceState::NotBeadRs { beads_path } => {
            return Err(Error::workspace(store::foreign_workspace_message(
                &beads_path,
            )));
        }
        store::WorkspaceState::ForeignSchema { db_path, .. } => {
            return Err(Error::workspace(store::foreign_schema_message(&db_path)));
        }
    };

    // Create watchdog configuration
    let watchdog_config =
        service::config_from_options(&opts.threshold, opts.dry_run, opts.force, &config.root)?;

    // Open database connection
    let db_path = config.database_path();
    let conn = store::open_configured_connection(&db_path)?;

    // Run watchdog scan
    let result = service::run_watchdog(&conn, watchdog_config)?;

    // Report results
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
    } else {
        println!("Bead Watchdog Report");
        println!("=====================");
        println!();

        println!("Total in_progress beads scanned: {}", result.total_scanned);
        println!("Stale beads found: {}", result.stale_beads.len());
        println!("Beads auto-released: {}", result.released_beads.len());
        println!(
            "Lease valid but stale: {}",
            result.lease_valid_but_stale.len()
        );
        println!();

        if !result.stale_beads.is_empty() {
            println!("Stale Beads (exceeding threshold):");
            for bead in &result.stale_beads {
                println!(
                    "  - {}: {} ({:.1} hours since update, assignee: {})",
                    bead.id, bead.updated_at, bead.hours_since_update, bead.assignee
                );
            }
            println!();
        }

        if !result.released_beads.is_empty() {
            println!("Auto-Released Beads:");
            for bead in &result.released_beads {
                println!(
                    "  - {}: assignee='{}', reason='{}' ({:.1} hours stale)",
                    bead.id, bead.assignee, bead.reason, bead.hours_since_update
                );
            }
            println!();
        }

        if !result.lease_valid_but_stale.is_empty() {
            println!("Lease Valid But Stale (recommendation-only):");
            for bead in &result.lease_valid_but_stale {
                println!(
                    "  - {}: {} ({:.1} hours since update, assignee: {})",
                    bead.id, bead.updated_at, bead.hours_since_update, bead.assignee
                );
            }
            println!();
            println!("These beads are stale but their workers are still running.");
            println!("Investigate the worker, or use release --override-claim with an operator reason and actor.");
        }

        if result.stale_beads.is_empty() {
            println!("No stale beads found. All in_progress beads are healthy.");
        }
    }

    Ok(())
}

#[cfg(test)]
mod positional_id_tests {
    use super::*;

    fn required_id_leaves(command: &clap::Command, path: Vec<String>, leaves: &mut Vec<String>) {
        if command
            .get_arguments()
            .any(|argument| argument.get_long() == Some("id") && argument.is_required_set())
        {
            leaves.push(path.join(" "));
        }
        for child in command.get_subcommands() {
            let mut child_path = path.clone();
            child_path.push(child.get_name().to_string());
            required_id_leaves(child, child_path, leaves);
        }
    }

    #[test]
    fn every_required_id_leaf_accepts_positional_alias() {
        let cases: &[(&[&str], &[&str])] = &[
            (&["why"], &[]),
            (
                &["compare"],
                &["--source", "native-v1", "--target", "needle-v1"],
            ),
            (
                &["ref", "add"],
                &["--namespace", "github", "--key", "issue", "--value", "42"],
            ),
            (
                &["ref", "remove"],
                &["--namespace", "github", "--key", "issue"],
            ),
            (&["ref", "list"], &[]),
            (
                &["data", "set"],
                &[
                    "--namespace",
                    "config",
                    "--schema-ref",
                    "schema:v1",
                    "--value",
                    "{}",
                ],
            ),
            (&["data", "get"], &["--namespace", "config"]),
            (&["data", "list"], &[]),
            (&["data", "remove"], &["--namespace", "config"]),
            (
                &["recurrence", "create"],
                &["--title", "Daily", "--base-title-template", "Daily {n}"],
            ),
            (&["recurrence", "show"], &[]),
            (&["recurrence", "delete"], &[]),
            (&["recurrence", "materialize"], &[]),
            (&["recurrence", "history"], &[]),
        ];
        let mut actual = Vec::new();
        required_id_leaves(&Cli::command(), Vec::new(), &mut actual);
        actual.sort();
        let mut expected: Vec<String> = cases.iter().map(|(path, _)| path.join(" ")).collect();
        expected.sort();
        assert_eq!(
            actual, expected,
            "update positional coverage when --id help changes"
        );

        for (path, flags) in cases {
            let positional = std::iter::once("bead")
                .chain(path.iter().copied())
                .chain(std::iter::once("test-a1b2c3d4"))
                .chain(flags.iter().copied())
                .map(OsString::from)
                .collect();
            let explicit: Vec<OsString> = std::iter::once("bead")
                .chain(path.iter().copied())
                .chain(["--id", "test-a1b2c3d4"])
                .chain(flags.iter().copied())
                .map(OsString::from)
                .collect();
            let parsed = Cli::try_parse_from(normalize_positional_id(positional).unwrap()).unwrap();
            let baseline = Cli::try_parse_from(explicit).unwrap();
            assert_eq!(
                format!("{parsed:?}"),
                format!("{baseline:?}"),
                "{}",
                path.join(" ")
            );
        }
    }

    #[test]
    fn positional_id_conflict_names_both_values_before_workspace_access() {
        let args = ["bead", "why", "test-a1b2c3d4", "--id", "test-ffffeeee"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(
            normalize_positional_id(args).unwrap_err(),
            "both --id and positional issue ID given and they differ: '--id test-ffffeeee' vs 'test-a1b2c3d4'"
        );
        let args = ["bead", "why", "test-a1b2c3d4", "--id", "test-a1b2c3d4"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(Cli::try_parse_from(normalize_positional_id(args).unwrap()).is_ok());
    }

    #[test]
    fn positional_id_only_rewrites_the_first_issue_shaped_argument() {
        let after_delimiter = ["bead", "why", "--", "test-a1b2c3d4"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(Cli::try_parse_from(normalize_positional_id(after_delimiter).unwrap()).is_ok());

        let unknown_first = ["bead", "why", "unknown", "test-a1b2c3d4"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let normalized = normalize_positional_id(unknown_first).unwrap();
        assert_eq!(normalized[2], "unknown");
        assert_eq!(normalized[3], "test-a1b2c3d4");
        assert_eq!(normalized.len(), 4);
    }
}
