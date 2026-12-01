//! Issue service implementation
//!
//! This module provides the business logic for creating, listing, and showing issues.

use crate::error::{Error, Result};
use crate::model::{validate_reference_key, validate_reference_namespace, BaseStatus, Issue};
use crate::service::claim::ReadySort;
use crate::service::resource_locks::{declare_resource_keys, get_resource_keys};
use crate::store::WorkspaceConfig;
use rand::Rng;
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashMap;

/// Fallback-candidate row: (id, title, priority, assignee, manual_blocked)
type FallbackCandidateRow = (String, String, i64, Option<String>, Option<bool>);

/// Open-bead row: (id, title, priority, assignee, manual_blocked, created_at)
type OpenBeadRow = (String, String, i64, Option<String>, Option<bool>, String);

/// R011 key used for the external-reference projection of an R032 binding.
pub const UNIQUE_REF_EXTERNAL_KEY: &str = "unique-ref";

/// Result classification for an idempotent create operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateOutcome {
    /// A new issue and its reference binding were committed.
    Created,
    /// The reference was already bound to an existing issue.
    Existing { closed: bool },
}

/// Issue plus the result classification needed by the CLI output contract.
#[derive(Debug, Clone)]
pub struct CreateIssueResult {
    pub issue: Issue,
    pub outcome: CreateOutcome,
}

/// Create a new issue
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub fn create_issue(
    conn: &Connection,
    config: &WorkspaceConfig,
    title: String,
    description: Option<String>,
    priority: i64,
    issue_type: Option<String>,
    assignee: Option<String>,
    labels: Vec<String>,
    resource_keys: Vec<String>,
) -> Result<Issue> {
    create_issue_with_unique_ref(
        conn,
        config,
        title,
        description,
        priority,
        issue_type,
        assignee,
        labels,
        resource_keys,
        None,
    )
    .map(|result| result.issue)
}

/// Create an issue and, when requested, bind an R032 unique reference in the
/// same caller-owned transaction as the issue insert.
#[allow(clippy::too_many_arguments)]
pub fn create_issue_with_unique_ref(
    conn: &Connection,
    config: &WorkspaceConfig,
    title: String,
    description: Option<String>,
    priority: i64,
    issue_type: Option<String>,
    assignee: Option<String>,
    labels: Vec<String>,
    resource_keys: Vec<String>,
    unique_ref: Option<&str>,
) -> Result<CreateIssueResult> {
    super::secret_boundary::atomic_write(conn, || {
        create_issue_with_unique_ref_inner(
            conn,
            config,
            title,
            description,
            priority,
            issue_type,
            assignee,
            labels,
            resource_keys,
            unique_ref,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn create_issue_with_unique_ref_inner(
    conn: &Connection,
    config: &WorkspaceConfig,
    title: String,
    description: Option<String>,
    priority: i64,
    issue_type: Option<String>,
    assignee: Option<String>,
    labels: Vec<String>,
    resource_keys: Vec<String>,
    unique_ref: Option<&str>,
) -> Result<CreateIssueResult> {
    let mut fields = vec![
        ("title", title.as_str()),
        ("description", description.as_deref().unwrap_or("")),
        ("issue_type", issue_type.as_deref().unwrap_or("")),
        ("assignee", assignee.as_deref().unwrap_or("")),
        ("unique_ref", unique_ref.unwrap_or("")),
    ];
    fields.extend(labels.iter().map(|value| ("labels[]", value.as_str())));
    fields.extend(
        resource_keys
            .iter()
            .map(|value| ("resource_keys[]", value.as_str())),
    );
    let _secret_write = super::secret_boundary::guard_pairs(conn, "issue:new", "cli", &fields)?;
    // Validate inputs
    if title.is_empty() {
        return Err(Error::validation("Title cannot be empty"));
    }

    if title.len() > 4096 {
        return Err(Error::validation("Title cannot exceed 4,096 bytes"));
    }

    if !(0..=4).contains(&priority) {
        return Err(Error::validation("Priority must be between 0 and 4"));
    }

    // Validate assignee if present
    if let Some(ref assignee) = assignee {
        if assignee.is_empty() {
            return Err(Error::validation("assignee cannot be empty"));
        }
    }

    // Validate description if present
    if let Some(ref desc) = description {
        if desc.len() > 4 * 1024 * 1024 {
            return Err(Error::validation("Description cannot exceed 4 MiB"));
        }
    }

    // Validate issue_type if present
    if let Some(ref issue_type) = issue_type {
        if issue_type.is_empty() {
            return Err(Error::validation("issue_type cannot be empty"));
        }
    }

    let unique_ref = unique_ref.map(parse_unique_ref).transpose()?;

    // The caller normally holds an IMMEDIATE transaction. This lookup makes
    // the common ref-hit path read-only; the unique binding primary key below
    // remains the authoritative race guard for callers using a deferred
    // transaction.
    if let Some((namespace, key)) = unique_ref.as_ref() {
        let existing_id: Option<String> = conn
            .query_row(
                "SELECT issue_id FROM unique_reference_bindings
                 WHERE namespace = ?1 AND key = ?2",
                [namespace, key],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(existing_id) = existing_id {
            return existing_create_result(conn, &existing_id);
        }
    }

    // Generate unique issue ID
    let id = generate_unique_id(conn, &config.prefix)?;

    // Create timestamps
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    // Begin transaction
    let mut stmt = conn.prepare_cached("INSERT INTO issues (id, title, description, priority, base_status, assignee, issue_type, created_at, updated_at, revision, schema_ref) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)")?;

    let schema_ref = "urn:bead-rs:schema:issue:native-v1";
    let base_status = "open";
    let issue_type_value = issue_type.as_deref().unwrap_or("task");
    let initial_revision = 1i64;

    stmt.execute((
        &id,
        &title,
        &description,
        priority,
        base_status,
        &assignee,
        &issue_type_value,
        &now,
        &now,
        &initial_revision,
        &schema_ref,
    ))?;

    if let Some((namespace, key)) = unique_ref.as_ref() {
        // INSERT OR IGNORE lets a deferred caller lose the binding race
        // without leaking the issue it tentatively inserted. The command
        // path uses an IMMEDIATE transaction, so this is also the exact
        // transaction boundary that serializes concurrent creates.
        let binding_inserted = conn.execute(
            "INSERT OR IGNORE INTO unique_reference_bindings
             (namespace, key, issue_id) VALUES (?1, ?2, ?3)",
            (namespace, key, &id),
        )?;

        if binding_inserted == 0 {
            conn.execute("DELETE FROM issues WHERE id = ?1", [&id])?;
            let existing_id: String = conn.query_row(
                "SELECT issue_id FROM unique_reference_bindings
                 WHERE namespace = ?1 AND key = ?2",
                [namespace, key],
                |row| row.get(0),
            )?;
            return existing_create_result(conn, &existing_id);
        }

        // R011 represents this shorthand as namespace / unique-ref / value.
        // The dedicated binding table above supplies the namespace/key
        // uniqueness that ordinary R011 rows intentionally do not have.
        conn.execute(
            "INSERT INTO external_references (issue_id, namespace, key, value)
             VALUES (?1, ?2, ?3, ?4)",
            (&id, namespace, UNIQUE_REF_EXTERNAL_KEY, key),
        )?;
    }

    // Record the creation as an audit event on the caller's connection, so it
    // commits (or rolls back) in the same transaction as the insert above. The
    // live event sequence is the dirtiness signal (plan 6.2.1 P3), so an
    // unrecorded creation would silently read as no change.
    append_created_event(conn, &id, &title, priority, issue_type_value, None, &now)?;

    // Add labels if provided
    if !labels.is_empty() {
        let mut label_stmt =
            conn.prepare_cached("INSERT INTO labels (issue_id, label) VALUES (?1, ?2)")?;
        for label in labels {
            label_stmt.execute((&id, &label))?;
        }
    }

    declare_resource_keys(conn, &id, &resource_keys)?;

    // Fetch the created issue
    let issue = get_issue_by_id(conn, &id)?.ok_or_else(|| {
        Error::Internal(anyhow::anyhow!("Failed to retrieve newly created issue"))
    })?;

    Ok(CreateIssueResult {
        issue,
        outcome: CreateOutcome::Created,
    })
}

/// Parse and validate the public `NAMESPACE:KEY` spelling for R032.
fn parse_unique_ref(value: &str) -> Result<(String, String)> {
    let (namespace, key) = value
        .split_once(':')
        .ok_or_else(|| Error::validation("unique-ref must use NAMESPACE:KEY form"))?;
    validate_reference_namespace(namespace).map_err(|e| Error::validation(e.to_string()))?;
    validate_reference_key(key).map_err(|e| Error::validation(e.to_string()))?;
    Ok((namespace.to_string(), key.to_string()))
}

fn existing_create_result(conn: &Connection, issue_id: &str) -> Result<CreateIssueResult> {
    let issue = get_issue_by_id(conn, issue_id)?.ok_or_else(|| {
        Error::Integrity(format!(
            "Unique reference binding points to missing issue {}",
            issue_id
        ))
    })?;
    let closed = issue.base_status.is_closed();
    Ok(CreateIssueResult {
        issue,
        outcome: CreateOutcome::Existing { closed },
    })
}

/// Append the audit event for a newly created issue
///
/// Both create paths (public and recurrence-internal) emit this event through
/// the caller's connection, inside the caller's transaction. A create that
/// fails or rolls back therefore leaves no event row behind.
fn append_created_event(
    conn: &Connection,
    id: &str,
    title: &str,
    priority: i64,
    issue_type: &str,
    actor: Option<&str>,
    now: &str,
) -> Result<()> {
    let actor_value = actor.unwrap_or("system");

    let event_detail = serde_json::json!({
        "actor": actor_value,
        "issue_id": id,
        "title": title,
        "priority": priority,
        "issue_type": issue_type,
    });

    let mut event_stmt = conn.prepare_cached(
        "INSERT INTO events (issue_id, kind, actor, time, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;

    event_stmt.execute((id, "created", actor_value, now, &event_detail.to_string()))?;

    Ok(())
}

/// Diagnostic details about a bead that is starving
#[derive(Debug, Clone)]
struct StarvationDiagnostic {
    bead_id: String,
    title: String,
    priority: i64,
    assignee: Option<String>,
    has_blockers: bool,
    blocker_count: i64,
    has_resource_conflicts: bool,
    conflict_count: i64,
}

/// Detect starvation candidates (read-only diagnostic)
///
/// Returns Some(list of diagnostic details) if starvation is detected, None otherwise.
/// This is a recommendation-only diagnostic that does NOT perform any mutations.
/// Recovery should use explicit commands: `bead watchdog` or `bead doctor --starvation-recovery`.
fn detect_starvation_candidates(conn: &Connection) -> Result<Option<Vec<StarvationDiagnostic>>> {
    // Check if any open beads exist at all
    let open_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM issues WHERE base_status = 'open'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    if open_count == 0 {
        // No open beads exist - this is not starvation, just an empty workspace
        return Ok(None);
    }

    // Find open beads with assignees (potential starvation candidates)
    let mut stmt = conn.prepare_cached(
        "SELECT id, title, priority, assignee, manual_blocked FROM issues
         WHERE base_status = 'open' AND assignee IS NOT NULL
         AND (manual_blocked IS NULL OR manual_blocked = 0)
         ORDER BY priority ASC, created_at ASC, id ASC",
    )?;

    let fallback_candidates: Vec<FallbackCandidateRow> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| {
            Error::Internal(anyhow::anyhow!(
                "Failed to fetch fallback candidates: {}",
                e
            ))
        })?;

    if fallback_candidates.is_empty() {
        // No open beads with assignees - not a starvation situation
        return Ok(None);
    }

    // Collect diagnostic details for each candidate (read-only)
    let now_string = crate::service::resource_locks::now_string();
    let mut diagnostics = Vec::new();

    for (bead_id, title, priority, assignee, _manual_blocked) in &fallback_candidates {
        // Check for blockers
        let blocker_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dependencies
                 WHERE blocked_issue_id = ?1 AND kind = 'blocks'
                 AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')",
                [&bead_id],
                |row| row.get(0),
            )
            .unwrap_or(0);

        // Check for resource conflicts
        let conflict_count: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT held_lock.issue_id)
                 FROM issue_resource_keys candidate_key
                 JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
                 WHERE candidate_key.issue_id = ?1
                   AND held_lock.issue_id != ?1
                   AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                       SELECT 1 FROM leases active_lease
                       WHERE active_lease.issue_id = held_lock.issue_id
                         AND active_lease.fencing_token = held_lock.lease_fencing_token
                         AND active_lease.expires_at > ?2
                   ))",
                [bead_id, &now_string],
                |row| row.get(0),
            )
            .unwrap_or(0);

        diagnostics.push(StarvationDiagnostic {
            bead_id: bead_id.clone(),
            title: title.clone(),
            priority: *priority,
            assignee: assignee.clone(),
            has_blockers: blocker_count > 0,
            blocker_count,
            has_resource_conflicts: conflict_count > 0,
            conflict_count,
        });
    }

    Ok(Some(diagnostics))
}

/// Log starvation diagnostic to a specific path (recommendation-only)
fn log_starvation_diagnostic_to_path(
    diagnostics: &[StarvationDiagnostic],
    log_path: &std::path::Path,
) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write;

    // Create parent directory if it doesn't exist
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            Error::Internal(anyhow::anyhow!(
                "Failed to create diagnostics directory: {}",
                e
            ))
        })?;
    }

    // Append to log file
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| {
            Error::Internal(anyhow::anyhow!(
                "Failed to open starvation diagnostic log: {}",
                e
            ))
        })?;

    let timestamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    // Log summary (diagnostic, not recovery)
    let log_entry = format!(
        "{} | Starvation diagnostic detected | {} candidate(s) identified\n",
        timestamp,
        diagnostics.len()
    );

    file.write_all(log_entry.as_bytes()).map_err(|e| {
        Error::Internal(anyhow::anyhow!(
            "Failed to write to starvation diagnostic log: {}",
            e
        ))
    })?;

    // Log detailed diagnostics for each bead
    for diag in diagnostics {
        let reasons = vec![
            diag.assignee
                .as_ref()
                .map(|assignee| format!("assignee: {}", assignee)),
            if diag.has_blockers {
                Some(format!("{} unclosed blockers", diag.blocker_count))
            } else {
                None
            },
            if diag.has_resource_conflicts {
                Some(format!("{} resource conflicts", diag.conflict_count))
            } else {
                None
            },
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");

        let detail_entry = format!(
            "  - {} [{}] priority={} | {} | remedy: bead update {} --clear-assignee\n",
            diag.bead_id,
            diag.title,
            diag.priority,
            if reasons.is_empty() {
                "no apparent blockers".to_string()
            } else {
                format!("excluded: {}", reasons)
            },
            diag.bead_id
        );

        file.write_all(detail_entry.as_bytes()).map_err(|e| {
            Error::Internal(anyhow::anyhow!("Failed to write diagnostic details: {}", e))
        })?;
    }

    Ok(())
}

/// Internal function to create an issue with a specific ID (used by recurrence service)
#[allow(clippy::too_many_arguments)]
pub fn create_issue_internal(
    conn: &Connection,
    id: &str,
    title: &str,
    description: Option<&str>,
    priority: i64,
    issue_type: &str,
    labels: &[String],
    actor: Option<&str>,
) -> Result<String> {
    let mut fields = vec![
        ("id", id),
        ("title", title),
        ("description", description.unwrap_or("")),
        ("issue_type", issue_type),
        ("actor", actor.unwrap_or("")),
    ];
    fields.extend(labels.iter().map(|value| ("labels[]", value.as_str())));
    let _secret_write =
        super::secret_boundary::guard_pairs(conn, "issue:new", actor.unwrap_or("cli"), &fields)?;
    // Validate inputs
    if title.is_empty() {
        return Err(Error::validation("Title cannot be empty"));
    }

    if title.len() > 4096 {
        return Err(Error::validation("Title cannot exceed 4,096 bytes"));
    }

    if !(0..=4).contains(&priority) {
        return Err(Error::validation("Priority must be between 0 and 4"));
    }

    // Validate issue_type
    if issue_type.is_empty() {
        return Err(Error::validation("issue_type cannot be empty"));
    }

    // Validate labels
    for label in labels {
        crate::model::validate_label(label)?;
    }

    // Create timestamps
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    // Begin transaction
    let mut stmt = conn.prepare_cached("INSERT INTO issues (id, title, description, priority, base_status, issue_type, created_at, updated_at, revision, schema_ref) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)")?;

    let schema_ref = "urn:bead-rs:schema:issue:native-v1";
    let base_status = "open";
    let initial_revision = 1i64;

    stmt.execute((
        id,
        title,
        description.unwrap_or(""),
        priority,
        base_status,
        issue_type,
        &now,
        &now,
        initial_revision,
        schema_ref,
    ))?;

    // Add labels if provided
    if !labels.is_empty() {
        let mut label_stmt =
            conn.prepare_cached("INSERT INTO labels (issue_id, label) VALUES (?1, ?2)")?;
        for label in labels {
            label_stmt.execute((id, label))?;
        }
    }

    // Create audit event for the issue creation
    append_created_event(conn, id, title, priority, issue_type, actor, &now)?;

    Ok(id.to_string())
}

/// Structured diagnostic output for pluck operations
#[derive(Debug, Clone, serde::Serialize)]
struct PluckDiagnostics {
    timestamp: String,
    total_open_beads: i64,
    exclusion_criteria: ExclusionCriteria,
    final_candidate_count: i64,
    excluded_beads: Vec<ExcludedBead>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ExclusionCriteria {
    has_assignee: i64,
    manually_blocked: i64,
    has_dependencies: i64,
    resource_conflicts: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ExcludedBead {
    bead_id: String,
    title: String,
    priority: i64,
    assignee: Option<String>,
    manual_blocked: bool,
    has_blockers: bool,
    blocker_count: i64,
    has_resource_conflicts: bool,
    conflict_count: i64,
}

/// Write structured JSON diagnostics to .beads/pluck-diagnostics.json
fn write_pluck_diagnostics(
    conn: &Connection,
    limit: &i64,
    final_candidates: &[Issue],
) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    let now_string = crate::service::resource_locks::now_string();

    // Get total open beads
    let total_open: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM issues WHERE base_status = 'open'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    // Count beads excluded by each criterion
    let has_assignee: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM issues WHERE base_status = 'open' AND assignee IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let manually_blocked: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM issues WHERE base_status = 'open' AND (manual_blocked = 1)",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    // Count open beads with dependencies
    let has_dependencies: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT blocked_issue_id) FROM dependencies WHERE kind = 'blocks'
             AND blocked_issue_id IN (SELECT id FROM issues WHERE base_status = 'open')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    // Count beads with resource conflicts
    let resource_conflicts: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT candidate_key.issue_id)
             FROM issue_resource_keys candidate_key
             JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
             WHERE candidate_key.issue_id IN (SELECT id FROM issues WHERE base_status = 'open')
               AND held_lock.issue_id != candidate_key.issue_id
               AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                   SELECT 1 FROM leases active_lease
                   WHERE active_lease.issue_id = held_lock.issue_id
                     AND active_lease.fencing_token = held_lock.lease_fencing_token
                     AND active_lease.expires_at > ?
               ))",
            [&now_string],
            |row| row.get(0),
        )
        .unwrap_or(0);

    // Get details of excluded beads
    let mut stmt = conn.prepare_cached(
        "SELECT id, title, priority, assignee, manual_blocked
         FROM issues
         WHERE base_status = 'open'
         ORDER BY priority ASC, created_at ASC, id ASC
         LIMIT ?1",
    )?;

    let beads: Vec<FallbackCandidateRow> = stmt
        .query_map([limit], |row| {
            Ok((
                row.get(0)?, // id
                row.get(1)?, // title
                row.get(2)?, // priority
                row.get(3)?, // assignee
                row.get(4)?, // manual_blocked
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to fetch beads: {}", e)))?;

    let mut excluded_beads = Vec::new();
    let final_candidate_ids: std::collections::HashSet<String> =
        final_candidates.iter().map(|i| i.id.clone()).collect();

    for (id, title, priority, assignee, manual_blocked) in beads {
        // Skip if this is a final candidate
        if final_candidate_ids.contains(&id) {
            continue;
        }

        // Check for blockers
        let blocker_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dependencies
                 WHERE blocked_issue_id = ?1 AND kind = 'blocks'
                 AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(0);

        // Check for resource conflicts
        let conflict_count: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT held_lock.issue_id)
                 FROM issue_resource_keys candidate_key
                 JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
                 WHERE candidate_key.issue_id = ?1
                   AND held_lock.issue_id != ?1
                   AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                       SELECT 1 FROM leases active_lease
                       WHERE active_lease.issue_id = held_lock.issue_id
                         AND active_lease.fencing_token = held_lock.lease_fencing_token
                         AND active_lease.expires_at > ?
                   ))",
                [&id, &now_string],
                |row| row.get(0),
            )
            .unwrap_or(0);

        excluded_beads.push(ExcludedBead {
            bead_id: id,
            title,
            priority,
            assignee,
            manual_blocked: manual_blocked.unwrap_or(false),
            has_blockers: blocker_count > 0,
            blocker_count,
            has_resource_conflicts: conflict_count > 0,
            conflict_count,
        });
    }

    let diagnostics = PluckDiagnostics {
        timestamp: now,
        total_open_beads: total_open,
        exclusion_criteria: ExclusionCriteria {
            has_assignee,
            manually_blocked,
            has_dependencies,
            resource_conflicts,
        },
        final_candidate_count: final_candidates.len() as i64,
        excluded_beads,
    };

    // Get database path to resolve diagnostics file location
    let db_path: Option<String> = conn
        .query_row("PRAGMA database_list", [], |row| {
            let name: String = row.get(1)?;
            let path: String = row.get(2)?;
            if name == "main" && !path.is_empty() {
                Ok(path)
            } else {
                Err(rusqlite::Error::InvalidQuery)
            }
        })
        .optional()
        .unwrap_or_default();

    if let Some(db_path_str) = db_path {
        let db_path = std::path::Path::new(&db_path_str);
        if let Some(workspace_dir) = db_path.parent() {
            let diagnostics_dir = workspace_dir.join("diagnostics");
            std::fs::create_dir_all(&diagnostics_dir).map_err(|e| {
                Error::Internal(anyhow::anyhow!(
                    "Failed to create diagnostics directory: {}",
                    e
                ))
            })?;

            let log_path = diagnostics_dir.join("pluck-diagnostics.json");
            let json_output = serde_json::to_string_pretty(&diagnostics).map_err(|e| {
                Error::Internal(anyhow::anyhow!("Failed to serialize diagnostics: {}", e))
            })?;

            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&log_path)
                .map_err(|e| {
                    Error::Internal(anyhow::anyhow!("Failed to open diagnostics file: {}", e))
                })?;

            file.write_all(json_output.as_bytes()).map_err(|e| {
                Error::Internal(anyhow::anyhow!("Failed to write diagnostics: {}", e))
            })?;

            eprintln!("Structured diagnostics written to: {}", log_path.display());
        }
    }

    Ok(())
}

/// Show exclusion reasons for beads not in the ready frontier
fn show_exclusion_reasons(conn: &Connection, limit: &i64) -> Result<()> {
    let now_string = crate::service::resource_locks::now_string();

    // Get all open beads with their details
    let mut stmt = conn.prepare_cached(
        "SELECT id, title, priority, assignee, manual_blocked, created_at
         FROM issues
         WHERE base_status = 'open'
         ORDER BY priority ASC, created_at ASC, id ASC
         LIMIT ?1",
    )?;

    let beads: Vec<OpenBeadRow> = stmt
        .query_map([limit], |row| {
            Ok((
                row.get(0)?, // id
                row.get(1)?, // title
                row.get(2)?, // priority
                row.get(3)?, // assignee
                row.get(4)?, // manual_blocked
                row.get(5)?, // created_at
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to fetch beads: {}", e)))?;

    if beads.is_empty() {
        eprintln!("No open beads found in workspace");
        return Ok(());
    }

    eprintln!("Analyzing {} open bead(s):", beads.len());

    for (id, title, _priority, assignee, manual_blocked, _created_at) in beads {
        let mut reasons = Vec::new();

        // Check assignee
        if let Some(assignee) = &assignee {
            reasons.push(format!("has assignee: {}", assignee));
        }

        // Check manual block
        if manual_blocked.unwrap_or(false) {
            reasons.push("manually blocked".to_string());
        }

        // Check dependencies
        let has_blockers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dependencies
                 WHERE blocked_issue_id = ?1 AND kind = 'blocks'
                 AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if has_blockers > 0 {
            // Get blocker IDs
            let mut blocker_stmt = conn.prepare_cached(
                "SELECT blocker_issue_id FROM dependencies
                 WHERE blocked_issue_id = ?1 AND kind = 'blocks'
                 AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')
                 LIMIT 5",
            )?;

            let blocker_ids: Vec<String> = blocker_stmt
                .query_map([&id], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap_or_default();

            if blocker_ids.len() < has_blockers as usize {
                reasons.push(format!(
                    "blocked by {}+ unclosed issues (including: {})",
                    has_blockers,
                    blocker_ids.join(", ")
                ));
            } else {
                reasons.push(format!(
                    "blocked by {} unclosed issue(s): {}",
                    has_blockers,
                    blocker_ids.join(", ")
                ));
            }
        }

        // Check resource conflicts
        let has_conflicts: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT held_lock.issue_id)
                 FROM issue_resource_keys candidate_key
                 JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
                 WHERE candidate_key.issue_id = ?1
                   AND held_lock.issue_id != ?1
                   AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                       SELECT 1 FROM leases active_lease
                       WHERE active_lease.issue_id = held_lock.issue_id
                         AND active_lease.fencing_token = held_lock.lease_fencing_token
                         AND active_lease.expires_at > ?2
                   ))",
                [&id, &now_string],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if has_conflicts > 0 {
            reasons.push(format!(
                "resource conflicts with {} other issue(s)",
                has_conflicts
            ));
        }

        // Print result
        if reasons.is_empty() {
            eprintln!("  ✓ {} [{}] - READY", id, title);
        } else {
            eprintln!("  ✗ {} [{}] - EXCLUDED:", id, title);
            for reason in reasons {
                eprintln!("      - {}", reason);
            }
        }
    }

    Ok(())
}

/// List issues with optional filtering
#[allow(dead_code)]
pub fn list_issues(
    conn: &Connection,
    status_filter: Option<&str>,
    assignee_filter: Option<&str>,
    ready_only: bool,
    blocked_only: bool,
    limit: i64,
    verbose: bool,
) -> Result<Vec<Issue>> {
    list_issues_with_sort(
        conn,
        status_filter,
        assignee_filter,
        ready_only,
        blocked_only,
        None,
        limit,
        false,
        verbose,
        ReadySort::Fifo,
    )
}

/// Build the shared `WHERE` clause and positional parameters used by both
/// `list_issues_with_sort` and `count_issues`, so the two queries can never
/// drift in which rows they consider a match.
#[allow(clippy::too_many_arguments)]
fn build_list_filter_sql(
    status_filter: Option<&str>,
    assignee_filter: Option<&str>,
    ready_only: bool,
    blocked_only: bool,
    search: Option<&str>,
) -> Result<(String, Vec<String>)> {
    let mut clause = String::from(" WHERE 1=1");
    let mut params: Vec<String> = vec![];

    // Add status filter if specified
    if let Some(status) = status_filter {
        // Special case: "blocked" is an alias for manually blocked open issues
        if status == "blocked" {
            // This will be handled by the blocked_only filter below
            // Don't add it to the base_status filter
        } else {
            // Validate status value
            BaseStatus::parse(status)?;
            clause.push_str(" AND base_status = ?");
            params.push(status.to_string());
        }
    }

    // Add blocked filter
    if blocked_only {
        clause.push_str(" AND base_status = 'open' AND (manual_blocked = 1)");
    }

    // Add assignee filter if specified
    if let Some(assignee) = assignee_filter {
        if assignee.is_empty() {
            clause.push_str(" AND assignee IS NULL");
        } else {
            clause.push_str(" AND assignee = ?");
            params.push(assignee.to_string());
        }
    }

    // Add ready frontier filter
    if ready_only {
        // A ready issue must be: open, unassigned, not manually blocked, and has no unfinished blockers
        // A blocker is unfinished unless its base state is 'closed'
        clause.push_str(" AND base_status = 'open' AND (manual_blocked IS NULL OR manual_blocked = 0) AND assignee IS NULL AND NOT EXISTS (
            SELECT 1 FROM dependencies WHERE blocked_issue_id = issues.id AND kind = 'blocks'
            AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')
        ) AND NOT EXISTS (
            SELECT 1 FROM issue_resource_keys candidate_key
            JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
            WHERE candidate_key.issue_id = issues.id
              AND held_lock.issue_id != issues.id
              AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                  SELECT 1 FROM leases active_lease
                  WHERE active_lease.issue_id = held_lock.issue_id
                    AND active_lease.fencing_token = held_lock.lease_fencing_token
                    AND active_lease.expires_at > ?
              ))
        )");
        params.push(crate::service::resource_locks::now_string());
    }

    // Add free-text search, matched case-insensitively against title,
    // description, and notes. User-supplied `%`/`_` are escaped so they are
    // matched literally rather than as SQL LIKE wildcards.
    if let Some(text) = search {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{}%", escaped);
        clause.push_str(
            " AND (LOWER(title) LIKE LOWER(?) ESCAPE '\\' \
               OR LOWER(COALESCE(description, '')) LIKE LOWER(?) ESCAPE '\\' \
               OR LOWER(COALESCE(notes, '')) LIKE LOWER(?) ESCAPE '\\')",
        );
        params.push(pattern.clone());
        params.push(pattern.clone());
        params.push(pattern);
    }

    Ok((clause, params))
}

/// Count issues matching the same filters `list_issues_with_sort` accepts,
/// ignoring any display limit: a count is the size of the whole match set,
/// not of one page of it.
pub fn count_issues(
    conn: &Connection,
    status_filter: Option<&str>,
    assignee_filter: Option<&str>,
    ready_only: bool,
    blocked_only: bool,
    search: Option<&str>,
) -> Result<i64> {
    let (where_clause, params) = build_list_filter_sql(
        status_filter,
        assignee_filter,
        ready_only,
        blocked_only,
        search,
    )?;
    let query = format!("SELECT COUNT(*) FROM issues{}", where_clause);
    let mut stmt = conn.prepare_cached(&query)?;
    let params_refs: Vec<&dyn rusqlite::ToSql> =
        params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let count: i64 = stmt
        .query_row(params_refs.as_slice(), |row| row.get(0))
        .map_err(|e| Error::Internal(anyhow::anyhow!("Count query failed: {}", e)))?;
    Ok(count)
}

/// List issues with an explicit ready-frontier ordering.
///
/// The ordering option is intentionally effective only for a ready query;
/// all other list modes retain the historical FIFO ordering.
#[allow(clippy::too_many_arguments)]
pub fn list_issues_with_sort(
    conn: &Connection,
    status_filter: Option<&str>,
    assignee_filter: Option<&str>,
    ready_only: bool,
    blocked_only: bool,
    search: Option<&str>,
    limit: i64,
    unlimited: bool,
    verbose: bool,
    ready_sort: ReadySort,
) -> Result<Vec<Issue>> {
    list_issues_with_sort_and_columns(
        conn,
        status_filter,
        assignee_filter,
        ready_only,
        blocked_only,
        search,
        limit,
        unlimited,
        verbose,
        ready_sort,
        None,
    )
}

/// List issues, reading only the issue-row columns a compiled `--fields`
/// column plan selects (beadrs-0a13acf5).
///
/// `Some(plan)` narrows the SELECT to the plan's expressions, skips the
/// per-issue resource-key extension read (resource_keys is not a requestable
/// member, so the extension could never reach a projected document), and maps
/// the narrowed rows onto `Issue`; every member that survives the caller's
/// projection was selected, so the defaults carried for skipped columns never
/// reach emitted output. `None` is the historical full-column read, byte for
/// byte.
#[allow(clippy::too_many_arguments)]
pub fn list_issues_with_sort_and_columns(
    conn: &Connection,
    status_filter: Option<&str>,
    assignee_filter: Option<&str>,
    ready_only: bool,
    blocked_only: bool,
    search: Option<&str>,
    limit: i64,
    unlimited: bool,
    verbose: bool,
    ready_sort: ReadySort,
    columns: Option<&IssueColumnPlan>,
) -> Result<Vec<Issue>> {
    // Log total open beads if verbose
    if verbose {
        let total_open: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM issues WHERE base_status = 'open'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        let total_with_assignee: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM issues WHERE base_status = 'open' AND assignee IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        let total_blocked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM issues WHERE base_status = 'open' AND (manual_blocked = 1)",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        let total_with_dependencies: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT blocked_issue_id) FROM dependencies WHERE kind = 'blocks'
                 AND blocked_issue_id IN (SELECT id FROM issues WHERE base_status = 'open')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        eprintln!("=== VERBOSE: Ready Frontier Diagnostics ===");
        eprintln!("Total open beads: {}", total_open);
        eprintln!("Open beads with assignee: {}", total_with_assignee);
        eprintln!("Open beads manually blocked: {}", total_blocked);
        eprintln!("Open beads with dependencies: {}", total_with_dependencies);
    }

    // Build query based on filters
    let (where_clause, mut params) = build_list_filter_sql(
        status_filter,
        assignee_filter,
        ready_only,
        blocked_only,
        search,
    )?;

    let mut query = match columns {
        Some(plan) => format!(
            "SELECT {} FROM issues",
            plan.select_expressions().join(", ")
        ),
        None => String::from(
            "SELECT id, title, description, priority, base_status, assignee, issue_type,
         created_at, updated_at, closed_at, close_reason, manual_blocked, source_repo,
         profile, schema_ref, notes, revision, NULLIF(claim_epoch, 0)
         FROM issues",
        ),
    };
    query.push_str(&where_clause);

    // Preserve the existing query text exactly unless the ready-only attempts
    // mode was explicitly requested.
    if ready_only && ready_sort == ReadySort::Attempts {
        query.push_str(" ORDER BY priority ASC, consecutive_failures ASC, created_at ASC, id ASC");
    } else {
        query.push_str(" ORDER BY priority ASC, created_at ASC, id ASC");
    }

    // Add limit, unless --all asked for every matching issue
    if !unlimited {
        query.push_str(" LIMIT ?");
        params.push(limit.to_string());
    }

    // Log filter criteria and SQL query if verbose
    if verbose {
        eprintln!("=== Filter Criteria ===");
        if let Some(status) = status_filter {
            eprintln!("Status filter: {}", status);
        } else {
            eprintln!("Status filter: None");
        }
        if let Some(assignee) = assignee_filter {
            if assignee.is_empty() {
                eprintln!("Assignee filter: NULL (unassigned)");
            } else {
                eprintln!("Assignee filter: {}", assignee);
            }
        } else {
            eprintln!("Assignee filter: None");
        }
        eprintln!("Ready only: {}", ready_only);
        eprintln!("Blocked only: {}", blocked_only);
        eprintln!("Limit: {}", limit);

        eprintln!("=== SQL Query ===");
        eprintln!("{}", query);
        eprintln!("Parameters: {:?}", params);
    }

    // For ready frontier queries, check for starvation before executing
    if ready_only {
        // Build a simple count query for the ready frontier
        let count_query = String::from("SELECT COUNT(*) FROM issues WHERE base_status = 'open' AND (manual_blocked IS NULL OR manual_blocked = 0) AND assignee IS NULL AND NOT EXISTS (
            SELECT 1 FROM dependencies WHERE blocked_issue_id = issues.id AND kind = 'blocks'
            AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')
        ) AND NOT EXISTS (
            SELECT 1 FROM issue_resource_keys candidate_key
            JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
            WHERE candidate_key.issue_id = issues.id
              AND held_lock.issue_id != issues.id
              AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                  SELECT 1 FROM leases active_lease
                  WHERE active_lease.issue_id = held_lock.issue_id
                    AND active_lease.fencing_token = held_lock.lease_fencing_token
                    AND active_lease.expires_at > ?
              ))
        )");

        let now_string = crate::service::resource_locks::now_string();
        let mut count_stmt = conn.prepare_cached(&count_query)?;
        let count_params_refs: Vec<&dyn rusqlite::ToSql> =
            vec![&now_string as &dyn rusqlite::ToSql];

        let primary_count: i64 = count_stmt
            .query_row(count_params_refs.as_slice(), |row| row.get(0))
            .unwrap_or(0);

        // If primary query returns empty, check for starvation and emit recommendations
        if primary_count == 0 {
            if let Some(diagnostics) = detect_starvation_candidates(conn)? {
                // Get database path for log file resolution
                let db_path = conn
                    .query_row("PRAGMA database_list", [], |row| {
                        let name: String = row.get(1)?;
                        let path: String = row.get(2)?;
                        if name == "main" && !path.is_empty() {
                            Ok(path)
                        } else {
                            Err(rusqlite::Error::InvalidQuery)
                        }
                    })
                    .optional()
                    .unwrap_or_default();

                if let Some(db_path_str) = db_path {
                    let db_path = std::path::Path::new(&db_path_str);
                    if let Some(workspace_dir) = db_path.parent() {
                        let log_path =
                            workspace_dir.join("diagnostics/pluck-starvation-diagnostic.log");
                        log_starvation_diagnostic_to_path(&diagnostics, &log_path)?;
                    }
                }

                // Print enhanced diagnostic to stderr
                eprintln!("=== Ready Frontier Starvation Detected ===");
                eprintln!(
                    "Found {} open bead(s) with stale assignees",
                    diagnostics.len()
                );
                eprintln!("Recommendation: Use explicit recovery commands:");
                eprintln!("  - 'bead watchdog --threshold 4h' to auto-release stale leased claims");
                eprintln!("  - 'bead doctor --starvation-recovery' to diagnose and repair");
                eprintln!("Details logged to: .beads/diagnostics/pluck-starvation-diagnostic.log");
            }
        }
    }

    // Execute query
    let mut stmt = conn.prepare_cached(&query)?;

    // Convert String params to &dyn ToSql
    let params_refs: Vec<&dyn rusqlite::ToSql> =
        params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();

    let issue_iter = stmt
        .query_map(params_refs.as_slice(), |row| match columns {
            Some(plan) => map_projected_row(row, plan),
            None => Ok(Issue {
                id: row.get(0)?,
                title: row.get(1)?,
                description: row.get(2)?,
                priority: row.get(3)?,
                base_status: parse_base_status(row.get(4)?),
                assignee: row.get(5)?,
                issue_type: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
                closed_at: row.get(9)?,
                close_reason: row.get(10)?,
                manual_blocked: row.get(11)?,
                source_repo: row.get(12)?,
                profile: row.get(13)?,
                schema_ref: row.get(14)?,
                notes: row.get(15)?,
                revision: row.get(16)?,
                claim_epoch: row.get(17)?,
                data: None,                 // Will be loaded separately if needed
                extensions: HashMap::new(), // Will be loaded separately if needed
            }),
        })
        .map_err(|e| Error::Internal(anyhow::anyhow!("Query failed: {}", e)))?;

    let mut issues = Vec::new();
    for issue_result in issue_iter {
        let mut issue =
            issue_result.map_err(|e| Error::Internal(anyhow::anyhow!("Row error: {}", e)))?;
        // Projected listings skip this per-issue related-table read:
        // `resource_keys` is not a requestable `--fields` member, so the
        // extension could never reach a projected document.
        if columns.is_none() {
            let keys = get_resource_keys(conn, &issue.id)?;
            if !keys.is_empty() {
                issue.extensions.insert(
                    crate::service::resource_locks::RESOURCE_KEYS_EXTENSION.to_string(),
                    serde_json::json!(keys),
                );
            }
        }
        issues.push(issue);
    }

    // Log result set size if verbose
    if verbose {
        eprintln!("=== Query Results ===");
        eprintln!("Result set size: {}", issues.len());
        if ready_only && issues.is_empty() {
            eprintln!("WARNING: No ready beads found!");
            eprintln!("This may indicate starvation - check diagnostics/pluck-fallback.log");
        }
    }

    // When verbose and ready-only, show exclusion reasons for each bead
    if verbose && ready_only {
        eprintln!("=== Bead Exclusion Analysis ===");
        show_exclusion_reasons(conn, &limit)?;
    }

    // Write structured JSON diagnostics for pluck operations
    if ready_only {
        write_pluck_diagnostics(conn, &limit, &issues)?;
    }

    Ok(issues)
}

/// Get a single issue by ID
pub fn get_issue_by_id(conn: &Connection, id: &str) -> Result<Option<Issue>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, title, description, priority, base_status, assignee, issue_type,
         created_at, updated_at, closed_at, close_reason, manual_blocked, source_repo,
         profile, schema_ref, notes, revision, NULLIF(claim_epoch, 0)
         FROM issues WHERE id = ?",
    )?;

    let issue = stmt
        .query_row([id], |row| {
            Ok(Issue {
                id: row.get(0)?,
                title: row.get(1)?,
                description: row.get(2)?,
                priority: row.get(3)?,
                base_status: parse_base_status(row.get(4)?),
                assignee: row.get(5)?,
                issue_type: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
                closed_at: row.get(9)?,
                close_reason: row.get(10)?,
                manual_blocked: row.get(11)?,
                source_repo: row.get(12)?,
                profile: row.get(13)?,
                schema_ref: row.get(14)?,
                notes: row.get(15)?,
                revision: row.get(16)?,
                claim_epoch: row.get(17)?,
                data: None,
                extensions: HashMap::new(),
            })
        })
        .optional()?;

    issue
        .map(|mut issue| {
            let keys = get_resource_keys(conn, &issue.id)?;
            if !keys.is_empty() {
                issue.extensions.insert(
                    crate::service::resource_locks::RESOURCE_KEYS_EXTENSION.to_string(),
                    serde_json::json!(keys),
                );
            }
            Ok(issue)
        })
        .transpose()
}

/// Actor recorded by the latest close event, for the close-record projection
/// (agent-ergonomics-v1 §2.6). `None` when no close event exists — the member
/// then stays JSON null and text views render the closer as `unknown`. A close
/// event that exists but names no actor reports `system`, the same
/// normalization the history feed applies to a NULL event actor.
pub fn latest_close_actor(conn: &Connection, issue_id: &str) -> Result<Option<String>> {
    let actor: Option<Option<String>> = conn
        .query_row(
            "SELECT actor FROM events WHERE issue_id = ?1 AND kind = 'closed'
             ORDER BY sequence DESC LIMIT 1",
            [issue_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| {
            Error::Internal(anyhow::anyhow!("Failed to query close event actor: {}", e))
        })?;
    Ok(match actor {
        Some(Some(actor)) if actor.trim().is_empty() => Some("system".to_string()),
        Some(Some(actor)) => Some(actor),
        Some(None) => Some("system".to_string()),
        None => None,
    })
}

/// Generate a unique issue ID
fn generate_unique_id(conn: &Connection, prefix: &str) -> Result<String> {
    let max_attempts = 5;

    for _attempt in 0..max_attempts {
        // Generate random suffix. 4 bytes (8 hex chars) keeps ids short and
        // readable; collisions are checked below and retried, so this is
        // not relying on the birthday bound alone.
        let mut rng = rand::thread_rng();
        let bytes: [u8; 4] = rng.r#gen();
        let suffix = hex::encode(bytes);

        let id = format!("{}-{}", prefix, suffix);

        // Check if ID already exists
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM issues WHERE id = ?",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(false);

        if !exists {
            return Ok(id);
        }
    }

    Err(Error::Internal(anyhow::anyhow!(
        "Failed to generate unique ID after {} attempts",
        max_attempts
    )))
}

/// Parse base status from database string
fn parse_base_status(s: String) -> BaseStatus {
    match s.to_lowercase().as_str() {
        "open" => BaseStatus::Open,
        "in_progress" => BaseStatus::InProgress,
        "deferred" => BaseStatus::Deferred,
        "closed" => BaseStatus::Closed,
        _ => BaseStatus::Open, // Default to open for now
    }
}

/// Result of bead exclusion analysis
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExclusionAnalysis {
    pub total_open: i64,
    pub ready_count: i64,
    pub excluded_count: i64,
    pub exclusion_summary: HashMap<String, i64>,
    pub ready_beads: Vec<BeadExclusionResult>,
    pub excluded_beads: Vec<BeadExclusionResult>,
    pub open_but_invisible: Vec<BeadExclusionResult>,
    pub sql_query: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BeadExclusionResult {
    pub id: String,
    pub title: String,
    pub priority: i64,
    pub assignee: Option<String>,
    pub manual_blocked: bool,
    pub is_ready: bool,
    pub exclusion_reasons: Vec<String>,
    pub created_at: String,
}

/// Analyze bead exclusion from the ready frontier
pub fn analyze_exclusion(
    conn: &Connection,
    limit: &i64,
    show_sql: bool,
) -> Result<ExclusionAnalysis> {
    let now_string = crate::service::resource_locks::now_string();

    // Get all open beads
    let mut stmt = conn.prepare_cached(
        "SELECT id, title, priority, assignee, manual_blocked, created_at
         FROM issues
         WHERE base_status = 'open'
         ORDER BY priority ASC, created_at ASC, id ASC
         LIMIT ?1",
    )?;

    let beads: Vec<OpenBeadRow> = stmt
        .query_map([limit], |row| {
            Ok((
                row.get(0)?, // id
                row.get(1)?, // title
                row.get(2)?, // priority
                row.get(3)?, // assignee
                row.get(4)?, // manual_blocked
                row.get(5)?, // created_at
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to fetch beads: {}", e)))?;

    let mut ready_beads = Vec::new();
    let mut excluded_beads = Vec::new();
    let mut exclusion_summary = HashMap::new();

    for (id, title, priority, assignee, manual_blocked, created_at) in beads {
        let mut reasons = Vec::new();
        let mut is_ready = true;

        // Check assignee
        if let Some(assignee) = &assignee {
            reasons.push(format!("has assignee: {}", assignee));
            *exclusion_summary
                .entry("has assignee".to_string())
                .or_insert(0) += 1;
            is_ready = false;
        }

        // Check manual block
        if manual_blocked.unwrap_or(false) {
            reasons.push("manually blocked".to_string());
            *exclusion_summary
                .entry("manually blocked".to_string())
                .or_insert(0) += 1;
            is_ready = false;
        }

        // Check dependencies
        let has_blockers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dependencies
                 WHERE blocked_issue_id = ?1 AND kind = 'blocks'
                 AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')",
                [&id],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if has_blockers > 0 {
            // Get blocker IDs
            let mut blocker_stmt = conn.prepare_cached(
                "SELECT blocker_issue_id FROM dependencies
                 WHERE blocked_issue_id = ?1 AND kind = 'blocks'
                 AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')
                 LIMIT 5",
            )?;

            let blocker_ids: Vec<String> = blocker_stmt
                .query_map([&id], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap_or_default();

            if blocker_ids.len() < has_blockers as usize {
                reasons.push(format!(
                    "blocked by {}+ unclosed issues (including: {})",
                    has_blockers,
                    blocker_ids.join(", ")
                ));
            } else {
                reasons.push(format!(
                    "blocked by {} unclosed issue(s): {}",
                    has_blockers,
                    blocker_ids.join(", ")
                ));
            }
            *exclusion_summary
                .entry("has blocking dependencies".to_string())
                .or_insert(0) += 1;
            is_ready = false;
        }

        // Check resource conflicts
        let has_conflicts: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT held_lock.issue_id)
                 FROM issue_resource_keys candidate_key
                 JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
                 WHERE candidate_key.issue_id = ?1
                   AND held_lock.issue_id != ?1
                   AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                       SELECT 1 FROM leases active_lease
                       WHERE active_lease.issue_id = held_lock.issue_id
                         AND active_lease.fencing_token = held_lock.lease_fencing_token
                         AND active_lease.expires_at > ?2
                   ))",
                [&id, &now_string],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if has_conflicts > 0 {
            reasons.push(format!(
                "resource conflicts with {} other issue(s)",
                has_conflicts
            ));
            *exclusion_summary
                .entry("resource conflicts".to_string())
                .or_insert(0) += 1;
            is_ready = false;
        }

        let result = BeadExclusionResult {
            id: id.clone(),
            title: title.clone(),
            priority,
            assignee: assignee.clone(),
            manual_blocked: manual_blocked.unwrap_or(false),
            is_ready,
            exclusion_reasons: reasons.clone(),
            created_at: created_at.clone(),
        };

        if is_ready {
            ready_beads.push(result);
        } else {
            excluded_beads.push(result);
        }
    }

    // Calculate counts
    let total_open = ready_beads.len() + excluded_beads.len();
    let ready_count = ready_beads.len() as i64;
    let excluded_count = excluded_beads.len() as i64;

    // Identify "open but invisible" beads (all excluded beads are open but not ready)
    let open_but_invisible = excluded_beads.clone();

    // Build SQL query for reference
    let sql_query = if show_sql {
        Some(format!(
            "SELECT id, title, priority, assignee, manual_blocked, created_at
             FROM issues
             WHERE base_status = 'open'
               AND (manual_blocked IS NULL OR manual_blocked = 0)
               AND assignee IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM dependencies
                   WHERE blocked_issue_id = issues.id
                     AND kind = 'blocks'
                     AND blocker_issue_id IN (SELECT id FROM issues WHERE base_status != 'closed')
               )
               AND NOT EXISTS (
                   SELECT 1 FROM issue_resource_keys candidate_key
                   JOIN resource_locks held_lock ON held_lock.resource_key = candidate_key.resource_key
                   WHERE candidate_key.issue_id = issues.id
                     AND held_lock.issue_id != issues.id
                     AND (held_lock.lease_fencing_token IS NULL OR EXISTS (
                         SELECT 1 FROM leases active_lease
                         WHERE active_lease.issue_id = held_lock.issue_id
                           AND active_lease.fencing_token = held_lock.lease_fencing_token
                           AND active_lease.expires_at > '{}'
                       ))
               )
             ORDER BY priority ASC, created_at ASC, id ASC
             LIMIT {}",
            now_string, limit
        ))
    } else {
        None
    };

    Ok(ExclusionAnalysis {
        total_open: total_open as i64,
        ready_count,
        excluded_count,
        exclusion_summary,
        ready_beads,
        excluded_beads,
        open_but_invisible,
        sql_query,
    })
}

/// Add a comment to an issue
pub fn add_comment(conn: &Connection, issue_id: &str, body: &str, actor: &str) -> Result<()> {
    let _secret_write = super::secret_boundary::guard_pairs(
        conn,
        &super::secret_boundary::selector("issue", issue_id),
        actor,
        &[("id", issue_id), ("body", body), ("actor", actor)],
    )?;
    // Validate issue exists
    let exists: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM issues WHERE id = ?",
            [issue_id],
            |row| row.get(0),
        )
        .unwrap_or(false);

    if !exists {
        return Err(Error::not_found(format!("Issue {} not found", issue_id)));
    }

    // Generate a unique comment ID
    let random_bytes: [u8; 4] = rand::random();
    let comment_id = format!("comment-{}", hex::encode(random_bytes));

    // The shared transaction helper rechecks the maintenance hold after
    // obtaining the write lock. The event and acknowledgment audit commit
    // with the comment, including for standalone library callers.
    super::secret_boundary::atomic_write(conn, || {
        conn.execute(
            "INSERT INTO comments (id, issue_id, author, body, created_at)
             VALUES (?1, ?2, ?3, ?4, datetime('now'))",
            [&comment_id, issue_id, actor, body],
        )?;
        conn.execute(
            "INSERT INTO events (issue_id, kind, actor, time, detail)
             VALUES (?1, 'comment_added', ?2, datetime('now'), ?3)",
            [
                issue_id,
                actor,
                &serde_json::json!({"comment_id": comment_id}).to_string(),
            ],
        )?;
        Ok(())
    })
}

/// Which issue-row columns a projected listing must read, compiled from a
/// validated `--fields` selection (beadrs-0a13acf5).
///
/// The plan exists so a narrow listing touches neither unrequested columns of
/// the issue row nor any related table: `id` is always selected as the row
/// identity (it keys every related read and is the ORDER BY tiebreaker), and
/// every other member's column is selected only when that member was
/// requested. `status`, `effective_status` and `closed_by` all need
/// `base_status`, and `effective_status` additionally needs `manual_blocked`,
/// so the plan records those internal dependencies. `dependencies`, `labels`,
/// `comments` and `attempts` live in related tables the document builder
/// reads on demand; `issue_type`, `source_repo`, `profile` and `schema_ref`
/// are not requestable members at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IssueColumnPlan {
    pub title: bool,
    pub description: bool,
    pub priority: bool,
    pub base_status: bool,
    pub assignee: bool,
    pub created_at: bool,
    pub updated_at: bool,
    pub closed_at: bool,
    pub close_reason: bool,
    pub manual_blocked: bool,
    pub notes: bool,
    pub revision: bool,
    pub claim_epoch: bool,
}

impl IssueColumnPlan {
    /// The plan that reads nothing beyond the row identity.
    pub fn id_only() -> Self {
        Self {
            title: false,
            description: false,
            priority: false,
            base_status: false,
            assignee: false,
            created_at: false,
            updated_at: false,
            closed_at: false,
            close_reason: false,
            manual_blocked: false,
            notes: false,
            revision: false,
            claim_epoch: false,
        }
    }

    /// Compile a validated `--fields` selection into the row columns it needs.
    pub fn for_fields(fields: &[&str]) -> Self {
        let mut plan = Self::id_only();
        for field in fields {
            match *field {
                "title" => plan.title = true,
                "description" => plan.description = true,
                "notes" => plan.notes = true,
                "priority" => plan.priority = true,
                // effective_status derives from manual_blocked and status;
                // closed_by is only computed for a closed issue.
                "status" | "closed_by" => plan.base_status = true,
                "effective_status" => {
                    plan.base_status = true;
                    plan.manual_blocked = true;
                }
                "assignee" => plan.assignee = true,
                "created_at" => plan.created_at = true,
                "updated_at" => plan.updated_at = true,
                "closed_at" => plan.closed_at = true,
                "close_reason" => plan.close_reason = true,
                "manual_blocked" => plan.manual_blocked = true,
                "revision" => plan.revision = true,
                "claim_epoch" => plan.claim_epoch = true,
                // `id` needs no column beyond the identity always selected.
                _ => {}
            }
        }
        plan
    }

    /// The SELECT expressions, in the canonical column order
    /// [`map_projected_row`] reads back. `id` is always selected.
    pub fn select_expressions(&self) -> Vec<&'static str> {
        let mut columns = vec!["id"];
        if self.title {
            columns.push("title");
        }
        if self.description {
            columns.push("description");
        }
        if self.priority {
            columns.push("priority");
        }
        if self.base_status {
            columns.push("base_status");
        }
        if self.assignee {
            columns.push("assignee");
        }
        if self.created_at {
            columns.push("created_at");
        }
        if self.updated_at {
            columns.push("updated_at");
        }
        if self.closed_at {
            columns.push("closed_at");
        }
        if self.close_reason {
            columns.push("close_reason");
        }
        if self.manual_blocked {
            columns.push("manual_blocked");
        }
        if self.notes {
            columns.push("notes");
        }
        if self.revision {
            columns.push("revision");
        }
        if self.claim_epoch {
            columns.push("NULLIF(claim_epoch, 0)");
        }
        columns
    }
}

/// Map one row of a projected listing back onto `Issue`.
///
/// Columns the plan skipped carry their neutral defaults (`None`, empty
/// string, `Open`, priority 0). Every member that survives the caller's
/// `--fields` projection was selected, so those defaults never reach emitted
/// output.
fn map_projected_row(row: &rusqlite::Row<'_>, plan: &IssueColumnPlan) -> rusqlite::Result<Issue> {
    // Positions follow `select_expressions()`' canonical order; `id` is 0.
    let mut next = 1usize;
    let mut position = |selected: bool| {
        let found = selected.then_some(next);
        if selected {
            next += 1;
        }
        found
    };
    let title_pos = position(plan.title);
    let description_pos = position(plan.description);
    let priority_pos = position(plan.priority);
    let base_status_pos = position(plan.base_status);
    let assignee_pos = position(plan.assignee);
    let created_at_pos = position(plan.created_at);
    let updated_at_pos = position(plan.updated_at);
    let closed_at_pos = position(plan.closed_at);
    let close_reason_pos = position(plan.close_reason);
    let manual_blocked_pos = position(plan.manual_blocked);
    let notes_pos = position(plan.notes);
    let revision_pos = position(plan.revision);
    let claim_epoch_pos = position(plan.claim_epoch);

    Ok(Issue {
        id: row.get(0)?,
        title: match title_pos {
            Some(index) => row.get(index)?,
            None => String::new(),
        },
        revision: match revision_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        description: match description_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        notes: match notes_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        priority: match priority_pos {
            Some(index) => row.get(index)?,
            None => 0,
        },
        base_status: match base_status_pos {
            Some(index) => parse_base_status(row.get(index)?),
            None => BaseStatus::Open,
        },
        manual_blocked: match manual_blocked_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        assignee: match assignee_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        claim_epoch: match claim_epoch_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        issue_type: None,
        created_at: match created_at_pos {
            Some(index) => row.get(index)?,
            None => String::new(),
        },
        updated_at: match updated_at_pos {
            Some(index) => row.get(index)?,
            None => String::new(),
        },
        closed_at: match closed_at_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        close_reason: match close_reason_pos {
            Some(index) => row.get(index)?,
            None => None,
        },
        source_repo: None,
        profile: None,
        schema_ref: None,
        data: None,
        extensions: HashMap::new(),
    })
}

/// Load dependencies for an issue from the database
pub fn load_dependencies(conn: &Connection, issue_id: &str) -> Result<Vec<serde_json::Value>> {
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
pub fn load_labels(conn: &Connection, issue_id: &str) -> Result<Vec<String>> {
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
pub fn load_comments(
    conn: &Connection,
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

/// Serialize one issue with the common CLI projection used by list, show, and
/// create JSON output. `dependencies`, `labels`, `comments` and `attempts`
/// are the caller's already-loaded values; `closed_by` is resolved only for a
/// closed issue.
#[allow(clippy::too_many_arguments)]
pub fn to_needle_json(
    issue: &Issue,
    dependencies: &[serde_json::Value],
    labels: &[String],
    comments: &[serde_json::Value],
    attempts: &crate::service::attempt::AttemptSummary,
    closed_by: Option<&str>,
) -> serde_json::Value {
    let status_str = match issue.base_status {
        BaseStatus::Open => "open",
        BaseStatus::InProgress => "in_progress",
        BaseStatus::Deferred => "deferred",
        BaseStatus::Closed => "closed",
    };

    let manual_blocked = issue.manual_blocked.unwrap_or(false);

    // Effective status is "blocked" when manual_blocked is true and base_status is not closed
    let effective_status = if manual_blocked && issue.base_status != BaseStatus::Closed {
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

/// Build the complete cli_issue document for one issue: every member, with
/// every related table read. This is the no-`--fields` path.
pub fn issue_document(
    conn: &Connection,
    issue: &Issue,
    comments_projection: &str,
) -> Result<serde_json::Value> {
    let dependencies = load_dependencies(conn, &issue.id)?;
    let labels = load_labels(conn, &issue.id)?;
    let comments = load_comments(conn, &issue.id, comments_projection)?;
    let attempts = crate::service::attempt::get_attempt_summary(conn, &issue.id)?;
    let closed_by = if issue.base_status == BaseStatus::Closed {
        latest_close_actor(conn, &issue.id)?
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

/// Build the cli_issue document for one issue, loading only what the
/// requested `--fields` members need (beadrs-0a13acf5).
///
/// Row members already travel on the projected `Issue`; dependencies, labels,
/// comments and attempts are read here only when requested, and `closed_by`
/// only for a closed issue. Members outside the requested set are filled with
/// their neutral defaults and then dropped by `project_document`, so emitted
/// output is identical to the full path's: a requested empty collection
/// serializes as `[]`, a requested never-set scalar as null (empty string for
/// description/notes, matching the full path's convention), and a conditional
/// member such as `claim_epoch` stays absent rather than materializing as
/// null.
pub fn issue_document_with_fields(
    conn: &Connection,
    issue: &Issue,
    comments_projection: &str,
    fields: &[&str],
) -> Result<serde_json::Value> {
    let requested = |member: &str| fields.contains(&member);

    let dependencies = if requested("dependencies") {
        load_dependencies(conn, &issue.id)?
    } else {
        Vec::new()
    };
    let labels = if requested("labels") {
        load_labels(conn, &issue.id)?
    } else {
        Vec::new()
    };
    let comments = if requested("comments") {
        load_comments(conn, &issue.id, comments_projection)?
    } else {
        Vec::new()
    };
    let attempts = if requested("attempts") {
        crate::service::attempt::get_attempt_summary(conn, &issue.id)?
    } else {
        crate::service::attempt::AttemptSummary {
            count: 0,
            consecutive_failures: 0,
            last_outcomes: Vec::new(),
        }
    };
    let closed_by = if requested("closed_by") && issue.base_status == BaseStatus::Closed {
        latest_close_actor(conn, &issue.id)?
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_base_status() {
        assert_eq!(parse_base_status("open".to_string()), BaseStatus::Open);
        assert_eq!(
            parse_base_status("in_progress".to_string()),
            BaseStatus::InProgress
        );
        assert_eq!(
            parse_base_status("deferred".to_string()),
            BaseStatus::Deferred
        );
        assert_eq!(parse_base_status("closed".to_string()), BaseStatus::Closed);
    }
}
