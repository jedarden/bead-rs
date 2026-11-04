//! Lifecycle service implementation
//!
//! This module provides the business logic for update, release, close, and reopen operations.
//! All operations are atomic and include proper audit events and lease validation.

use crate::error::{Error, Result};
use crate::model::{BaseStatus, Issue};
use crate::service::leases::{
    current_claim_epoch, validate_claim_epoch_for_mutation, validate_lease_for_mutation,
};
use crate::service::resource_locks::{release_issue_locks, sync_issue_locks};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::json;

/// Begin the write transaction every lifecycle mutation runs in.
///
/// The transaction is taken IMMEDIATE -- before the issue is read -- and the
/// revision precondition and lease are validated inside it. A deferred
/// transaction (or validation outside any transaction) leaves a TOCTOU window
/// in the multi-worker shared-workspace model: a concurrent process commits
/// between the read and the write, the guard passes against the stale
/// revision, and the unconditional UPDATE silently clobbers the newer state --
/// the lost update `--if-revision` exists to fail with exit 4. Holding the
/// write lock across read-validate-write pins the snapshot the guard checks
/// to the one the UPDATE lands on.
fn begin_lifecycle_transaction(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// Fail a mutation whose UPDATE did not touch the row it validated.
///
/// Every lifecycle UPDATE carries `AND revision = ?` for the revision its
/// transaction validated, so an affected-row count of zero means the row
/// moved underneath a snapshot that was somehow taken without holding the
/// write lock. That is the same lost update the revision guard rejects, so
/// it maps to the same conflict (exit 4) rather than to success.
fn ensure_revision_row_affected(changed: usize, expected_revision: i64) -> Result<()> {
    if changed == 0 {
        return Err(Error::conflict(format!(
            "Revision mismatch: expected {}. The issue has been modified since you retrieved it.",
            expected_revision
        )));
    }
    Ok(())
}

/// Enforce the claim-epoch credential on a mutation of a claimed issue.
///
/// This is the single gate every claimant-owned lifecycle mutation
/// (update, release, close, reopen) and every claimant-owned attempt resolve
/// runs, inside the caller's IMMEDIATE transaction and before any row is
/// written:
///
/// - Unowned issue (`assignee` is NULL) -> nothing is fenced, allow. This is
///   also the recovery path: once release/reopen clears the holder, anyone may
///   mutate, and the next claim mints the next epoch.
/// - `--override-claim <reason>` present -> the mutation proceeds and a
///   distinct `claim_override` event is appended in the same transaction, so
///   the bypass is auditable in the change feed. An empty reason is rejected:
///   the override is reason-bearing by contract. Omission of the flag is never
///   an override.
/// - Otherwise both fencing dimensions must pass: lease expiry first (so an
///   expired lease is reported as an expiry), then the claim-epoch credential
///   (so a missing or stale credential is reported as a credential conflict).
///
/// The event carries the epoch being overridden, the credential the caller
/// presented (if any), and the reason.
fn validate_claimant_credential(
    tx: &Transaction,
    id: &str,
    issue: &Issue,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<()> {
    enforce_claimant_credential(
        tx,
        id,
        issue.assignee.as_deref(),
        fencing_token,
        override_claim,
    )
}

/// Transaction-facing form of [`validate_claimant_credential`] for callers
/// outside this module -- the attempt resolver and the resource-lock
/// mutation path -- that hold the issue's assignee rather than a whole
/// `Issue` row. Same gate, same audited override, same IMMEDIATE-transaction
/// requirement.
pub fn enforce_claimant_credential(
    tx: &Transaction,
    id: &str,
    assignee: Option<&str>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<()> {
    enforce_claimant_credential_as(tx, id, assignee, fencing_token, override_claim, "operator")
}

fn enforce_claimant_credential_as(
    tx: &Transaction,
    id: &str,
    assignee: Option<&str>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
    actor: &str,
) -> Result<()> {
    let _scan = super::secret_boundary::guard_pairs(
        tx,
        &super::secret_boundary::selector("issue", id),
        "operator",
        &[("override_claim", override_claim.unwrap_or(""))],
    )?;
    if let Some(reason) = override_claim {
        let trimmed = reason.trim();
        if trimmed.is_empty() {
            return Err(Error::validation(
                "--override-claim requires a non-empty recovery reason",
            ));
        }
        let actor = actor.trim();
        if actor.is_empty() {
            return Err(Error::validation(
                "--actor requires a non-empty operator identity",
            ));
        }
    }

    let Some(current_assignee) = assignee else {
        if override_claim.is_some() {
            return Err(Error::validation(
                "--override-claim requires a claimed issue",
            ));
        }
        return Ok(());
    };

    if let Some(reason) = override_claim {
        let trimmed = reason.trim();
        let actor = actor.trim();

        let epoch = current_claim_epoch(tx, id)?;
        if epoch <= 0 {
            return Err(Error::validation("--override-claim requires a claim epoch"));
        }
        let now = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "unknown".to_string());
        let detail = json!({
            "prior_assignee": current_assignee,
            "claim_epoch": epoch,
            "presented_fencing_token": fencing_token,
            "reason": trimmed,
            "actor": actor,
        });
        tx.execute(
            "INSERT INTO events (issue_id, kind, actor, detail, time) VALUES (?1, 'claim_override', ?2, ?3, ?4)",
            (id, actor, serde_json::to_string(&detail)?, &now),
        )?;
        return Ok(());
    }

    validate_lease_for_mutation(tx, id, current_assignee, fencing_token)?;
    validate_claim_epoch_for_mutation(tx, id, fencing_token)
}

/// Update an issue
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub fn update_issue(
    conn: &Connection,
    id: &str,
    status: Option<&str>,
    assignee: Option<&str>,
    clear_assignee: bool,
    notes: Option<&str>,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
) -> Result<String> {
    update_issue_with_append(
        conn,
        id,
        status,
        assignee,
        clear_assignee,
        notes,
        None,
        if_revision,
        fencing_token,
    )
}

/// Update an issue, optionally appending notes inside the mutation
/// transaction. The existing `update_issue` API remains replacement-only for
/// callers that do not need the CLI's append form.
#[allow(clippy::too_many_arguments)]
pub fn update_issue_with_append(
    conn: &Connection,
    id: &str,
    status: Option<&str>,
    assignee: Option<&str>,
    clear_assignee: bool,
    notes: Option<&str>,
    append_notes: Option<&str>,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
) -> Result<String> {
    update_issue_with_append_override(
        conn,
        id,
        status,
        assignee,
        clear_assignee,
        notes,
        append_notes,
        if_revision,
        fencing_token,
        None,
    )
}

/// Update an issue, optionally using an audited claim-recovery override.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub fn update_issue_with_override(
    conn: &Connection,
    id: &str,
    status: Option<&str>,
    assignee: Option<&str>,
    clear_assignee: bool,
    notes: Option<&str>,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    update_issue_with_append_override(
        conn,
        id,
        status,
        assignee,
        clear_assignee,
        notes,
        None,
        if_revision,
        fencing_token,
        override_claim,
    )
}

/// Update an issue, optionally using an audited claim-recovery override and
/// an atomic notes append.
#[allow(clippy::too_many_arguments)]
fn update_issue_with_append_override(
    conn: &Connection,
    id: &str,
    status: Option<&str>,
    assignee: Option<&str>,
    clear_assignee: bool,
    notes: Option<&str>,
    append_notes: Option<&str>,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    // Process in a write transaction taken before the read, so the revision
    // precondition and lease are validated against the snapshot the UPDATE
    // lands on (see begin_lifecycle_transaction)
    let mut tx = begin_lifecycle_transaction(conn)?;

    let result = update_issue_in_tx_with_append(
        &mut tx,
        id,
        status,
        assignee,
        clear_assignee,
        notes,
        append_notes,
        if_revision,
        fencing_token,
        override_claim,
    )?;

    tx.commit()?;
    Ok(result)
}

/// Run one `bead update` against a caller-owned transaction (R033).
///
/// This is the entire command body between begin and commit, so the
/// manifest composer and the command run the identical validation and
/// apply path against whatever transaction holds the write lock.
#[allow(clippy::too_many_arguments)]
pub fn update_issue_in_tx(
    tx: &mut Transaction,
    id: &str,
    status: Option<&str>,
    assignee: Option<&str>,
    clear_assignee: bool,
    notes: Option<&str>,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    update_issue_in_tx_with_append(
        tx,
        id,
        status,
        assignee,
        clear_assignee,
        notes,
        None,
        if_revision,
        fencing_token,
        override_claim,
    )
}

/// Run an update with an optional atomic notes append against a caller-owned
/// transaction.
#[allow(clippy::too_many_arguments)]
pub fn update_issue_in_tx_with_append(
    tx: &mut Transaction,
    id: &str,
    status: Option<&str>,
    assignee: Option<&str>,
    clear_assignee: bool,
    notes: Option<&str>,
    append_notes: Option<&str>,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    let _secret_write = super::secret_boundary::guard_pairs(
        tx,
        &super::secret_boundary::selector("issue", id),
        "cli",
        &[
            ("id", id),
            ("status", status.unwrap_or("")),
            ("assignee", assignee.unwrap_or("")),
            ("notes", notes.unwrap_or("")),
            ("append_notes", append_notes.unwrap_or("")),
            ("override_claim", override_claim.unwrap_or("")),
        ],
    )?;
    if notes.is_some() && append_notes.is_some() {
        return Err(Error::cli_usage(
            "exactly one of --notes, --append-notes, or --notes-file may be supplied",
        ));
    }
    // Validate that assignee and clear_assignee are not both specified
    if assignee.is_some() && clear_assignee {
        return Err(Error::validation(
            "Cannot specify both --assignee and --clear-assignee",
        ));
    }

    // Get current issue state
    let issue = get_issue_for_update(tx, id)?.ok_or_else(|| Error::not_found(id))?;

    // Validate revision precondition if provided
    if let Some(expected_revision) = if_revision {
        let current_revision = issue.revision.unwrap_or(1);
        if current_revision != expected_revision {
            return Err(Error::conflict(format!(
                "Revision mismatch: expected {}, found {}. The issue has been modified since you retrieved it.",
                expected_revision, current_revision
            )));
        }
    }

    // Enforce the claim-epoch credential (or apply the audited override) while
    // the issue is claimed
    validate_claimant_credential(tx, id, &issue, fencing_token, override_claim)?;

    // Validate assignee value if present
    if let Some(assignee_value) = assignee {
        if assignee_value.is_empty() {
            return Err(Error::validation("assignee cannot be empty"));
        }
    }

    // Validate notes length if present
    if let Some(notes_value) = notes {
        if notes_value.len() > 4 * 1024 * 1024 {
            return Err(Error::validation("Notes cannot exceed 4 MiB"));
        }
    }

    if let Some(append_value) = append_notes {
        let old = issue.notes.as_deref().filter(|value| !value.is_empty());
        let resulting_len =
            old.map_or(0, str::len) + if old.is_some() { 2 } else { 0 } + append_value.len();
        if resulting_len > 4 * 1024 * 1024 {
            return Err(Error::cli_usage("notes exceed the 4194304-byte limit"));
        }
    }

    update_issue_impl(
        tx,
        &issue,
        status,
        assignee,
        clear_assignee,
        notes,
        append_notes,
    )
}

/// Release an issue
#[allow(dead_code)]
pub fn release_issue(
    conn: &Connection,
    id: &str,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
) -> Result<String> {
    release_issue_with_override(conn, id, if_revision, fencing_token, None, None)
}

/// Release an issue, optionally using an audited claim-recovery override.
pub fn release_issue_with_override(
    conn: &Connection,
    id: &str,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
    actor: Option<&str>,
) -> Result<String> {
    let _scan = super::secret_boundary::guard_pairs(
        conn,
        &super::secret_boundary::selector("issue", id),
        "cli",
        &[("id", id), ("override_claim", override_claim.unwrap_or(""))],
    )?;
    // Process in a write transaction taken before the read, so the revision
    // precondition and lease are validated against the snapshot the UPDATE
    // lands on (see begin_lifecycle_transaction)
    let mut tx = begin_lifecycle_transaction(conn)?;

    // Get current issue state
    let issue = get_issue_for_update(&tx, id)?.ok_or_else(|| Error::not_found(id))?;

    // Validate revision precondition if provided
    if let Some(expected_revision) = if_revision {
        let current_revision = issue.revision.unwrap_or(1);
        if current_revision != expected_revision {
            return Err(Error::conflict(format!(
                "Revision mismatch: expected {}, found {}. The issue has been modified since you retrieved it.",
                expected_revision, current_revision
            )));
        }
    }

    // Enforce the claim-epoch credential (or apply the audited override) while
    // the issue is claimed
    if let Some(reason) = override_claim {
        let actor = actor.ok_or_else(|| Error::validation("--override-claim requires --actor"))?;
        enforce_claimant_credential_as(
            &tx,
            id,
            issue.assignee.as_deref(),
            fencing_token,
            Some(reason),
            actor,
        )?;
    } else {
        validate_claimant_credential(&tx, id, &issue, fencing_token, None)?;
    }

    let result = release_issue_impl(&mut tx, &issue)?;

    tx.commit()?;
    Ok(result)
}

/// Close an issue
#[allow(dead_code)]
pub fn close_issue(
    conn: &Connection,
    id: &str,
    reason: &str,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
) -> Result<String> {
    close_issue_with_override(conn, id, reason, if_revision, fencing_token, None)
}

/// Close an issue, optionally using an audited claim-recovery override.
pub fn close_issue_with_override(
    conn: &Connection,
    id: &str,
    reason: &str,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    // Process in a write transaction taken before the read, so the revision
    // precondition and lease are validated against the snapshot the UPDATE
    // lands on (see begin_lifecycle_transaction)
    let mut tx = begin_lifecycle_transaction(conn)?;

    let result = close_issue_in_tx(
        &mut tx,
        id,
        reason,
        if_revision,
        fencing_token,
        override_claim,
    )?;

    tx.commit()?;
    Ok(result)
}

/// Run one `bead close` against a caller-owned transaction (R033).
///
/// As with `update_issue_in_tx`, this is the command body between begin and
/// commit, so the manifest composer cannot drift from the command.
pub fn close_issue_in_tx(
    tx: &mut Transaction,
    id: &str,
    reason: &str,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    let _secret_write = super::secret_boundary::guard_pairs(
        tx,
        &super::secret_boundary::selector("issue", id),
        "cli",
        &[
            ("id", id),
            ("close_reason", reason),
            ("override_claim", override_claim.unwrap_or("")),
        ],
    )?;
    // Validate reason
    if reason.trim().is_empty() {
        return Err(Error::validation("Close reason cannot be empty"));
    }

    // Get current issue state
    let issue = get_issue_for_update(tx, id)?.ok_or_else(|| Error::not_found(id))?;

    // Validate revision precondition if provided
    if let Some(expected_revision) = if_revision {
        let current_revision = issue.revision.unwrap_or(1);
        if current_revision != expected_revision {
            return Err(Error::conflict(format!(
                "Revision mismatch: expected {}, found {}. The issue has been modified since you retrieved it.",
                expected_revision, current_revision
            )));
        }
    }

    // Enforce the claim-epoch credential (or apply the audited override) while
    // the issue is claimed
    validate_claimant_credential(tx, id, &issue, fencing_token, override_claim)?;

    close_issue_impl(tx, &issue, reason, fencing_token)
}

/// Run one `bead release` against a caller-owned transaction (R033).
///
/// As with `close_issue_in_tx`, this is the command body between begin and
/// commit, so a caller that is already inside a write transaction (the
/// attempt resolver) can apply the transition without opening a nested one.
pub fn release_issue_in_tx(
    tx: &mut Transaction,
    id: &str,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    let _secret_write = super::secret_boundary::guard_pairs(
        tx,
        &super::secret_boundary::selector("issue", id),
        "cli",
        &[("id", id), ("override_claim", override_claim.unwrap_or(""))],
    )?;
    // Get current issue state
    let issue = get_issue_for_update(tx, id)?.ok_or_else(|| Error::not_found(id))?;

    // Enforce the claim-epoch credential (or apply the audited override) while
    // the issue is claimed
    validate_claimant_credential(tx, id, &issue, fencing_token, override_claim)?;

    release_issue_impl(tx, &issue)
}

/// Reopen an issue
#[allow(dead_code)]
pub fn reopen_issue(
    conn: &Connection,
    id: &str,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
) -> Result<String> {
    reopen_issue_with_override(conn, id, if_revision, fencing_token, None)
}

/// Reopen an issue, optionally using an audited claim-recovery override.
pub fn reopen_issue_with_override(
    conn: &Connection,
    id: &str,
    if_revision: Option<i64>,
    fencing_token: Option<i64>,
    override_claim: Option<&str>,
) -> Result<String> {
    let _secret_write = super::secret_boundary::guard_pairs(
        conn,
        &super::secret_boundary::selector("issue", id),
        "cli",
        &[("id", id), ("override_claim", override_claim.unwrap_or(""))],
    )?;
    // Process in a write transaction taken before the read, so the revision
    // precondition and lease are validated against the snapshot the UPDATE
    // lands on (see begin_lifecycle_transaction)
    let mut tx = begin_lifecycle_transaction(conn)?;

    // Get current issue state
    let issue = get_issue_for_update(&tx, id)?.ok_or_else(|| Error::not_found(id))?;

    // Validate revision precondition if provided
    if let Some(expected_revision) = if_revision {
        let current_revision = issue.revision.unwrap_or(1);
        if current_revision != expected_revision {
            return Err(Error::conflict(format!(
                "Revision mismatch: expected {}, found {}. The issue has been modified since you retrieved it.",
                expected_revision, current_revision
            )));
        }
    }

    // Enforce the claim-epoch credential (or apply the audited override) while
    // the issue is claimed
    validate_claimant_credential(&tx, id, &issue, fencing_token, override_claim)?;

    let result = reopen_issue_impl(&mut tx, &issue)?;

    tx.commit()?;
    Ok(result)
}

/// Implementation of update issue within a transaction
fn update_issue_impl(
    tx: &mut Transaction,
    issue: &Issue,
    status: Option<&str>,
    assignee: Option<&str>,
    clear_assignee: bool,
    notes: Option<&str>,
    append_notes: Option<&str>,
) -> Result<String> {
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    let mut needs_update = false;
    let mut sql_parts = Vec::new();
    let mut params: Vec<String> = vec![];

    // Handle status update
    if let Some(new_status) = status {
        // Special handling for "blocked" status: it is not a BaseStatus
        // variant (BaseStatus::parse would always reject it), it's an
        // overlay flag on top of whatever base_status the issue already
        // has. Must be checked before parsing as a BaseStatus.
        if new_status.eq_ignore_ascii_case("blocked") {
            if issue.base_status == BaseStatus::Closed {
                return Err(Error::conflict(
                    "Cannot set manual blocked flag on closed issue",
                ));
            }
            sql_parts.push("manual_blocked = 1");
            needs_update = true;
        } else {
            let target_status = BaseStatus::parse(new_status)?;

            // Closing has mandatory audit metadata and must go through the
            // dedicated close operation. Allowing generic update to select
            // Closed would bypass closed_at and close_reason invariants.
            if target_status == BaseStatus::Closed {
                return Err(Error::conflict(
                    "Use 'close' command to transition an issue to closed",
                ));
            }

            // Validate transition
            if !issue.base_status.can_transition_to(&target_status) {
                return Err(Error::conflict(format!(
                    "Invalid status transition from {} to {}",
                    issue.base_status, target_status
                )));
            }

            // Check if this is actually trying to reopen a closed issue
            if issue.base_status == BaseStatus::Closed && target_status == BaseStatus::Open {
                return Err(Error::conflict(
                    "Use 'reopen' command to transition from closed to open",
                ));
            }

            sql_parts.push("base_status = ?");
            params.push(new_status.to_string());
            // An explicit non-blocked status transition clears any manual
            // block, mirroring close/reopen's existing manual_blocked = 0
            // reset -- otherwise "blocked" would be settable but never
            // clearable via `update`.
            sql_parts.push("manual_blocked = 0");
            needs_update = true;
        }
    }

    // Handle assignee update
    if let Some(new_assignee) = assignee {
        sql_parts.push("assignee = ?");
        params.push(new_assignee.to_string());
        needs_update = true;

        // A change of holder is a new ownership tenure, so it mints the next
        // claim epoch even though this path is not `bead claim`. Without the
        // bump the reassignee inherits the previous holder's epoch, and that
        // holder's still-matching credential would open the new claim -- the
        // release-and-reassign hole this fence exists to close. The same
        // statement that takes the assignment also mints the epoch, so both
        // land or neither does under the revision guard below. The new holder
        // reads the epoch back from `bead show --json`; `update` returns only
        // the issue id. A legacy claim whose epoch is still 0 starts fencing
        // from 1 here, so assignment fences exactly as a fresh claim does.
        if issue.assignee.as_deref() != Some(new_assignee) {
            sql_parts.push("claim_epoch = claim_epoch + 1");
        }
    } else if clear_assignee {
        // clear-assignee only works on open assigned issues
        match issue.base_status {
            BaseStatus::Open => {
                if issue.assignee.is_some() {
                    sql_parts.push("assignee = NULL");
                    needs_update = true;

                    // Append assignment_cleared event
                    let mut changed_fields = vec!["assignee"];
                    if let Some(value) = status {
                        changed_fields.push(if value.eq_ignore_ascii_case("blocked") {
                            "manual_blocked"
                        } else {
                            "base_status"
                        });
                    }
                    if notes.is_some() || append_notes.is_some() {
                        changed_fields.push("notes");
                    }
                    append_event(
                        tx,
                        Some(&issue.id),
                        "assignment_cleared",
                        &json!({
                            "prior_assignee": issue.assignee,
                            "resulting_base_status": "open",
                            "revision": issue.revision.unwrap_or(1) + 1,
                            "changed_fields": changed_fields,
                        }),
                        &now,
                    )?;
                }
                // If already unassigned, succeed idempotently without event
            }
            BaseStatus::InProgress => {
                return Err(Error::conflict(
                    "Use 'release' command for in-progress issues",
                ));
            }
            BaseStatus::Deferred => {
                return Err(Error::conflict(
                    "Cannot clear assignee on deferred issue - update status to open first",
                ));
            }
            BaseStatus::Closed => {
                return Err(Error::conflict(
                    "Cannot modify closed issue - use 'reopen' first",
                ));
            }
        }
    }

    // Handle notes update
    if let Some(notes_value) = notes {
        sql_parts.push("notes = ?");
        params.push(notes_value.to_string());
        needs_update = true;
    }

    if let Some(append_value) = append_notes {
        let resulting_notes = match issue.notes.as_deref().filter(|value| !value.is_empty()) {
            Some(old) => format!("{old}\n\n{append_value}"),
            None => append_value.to_string(),
        };
        sql_parts.push("notes = ?");
        params.push(resulting_notes);
        needs_update = true;
    }

    if !needs_update {
        // No actual changes - succeed idempotently
        return Ok(issue.id.clone());
    }

    // Add updated_at timestamp and increment revision
    sql_parts.push("updated_at = ?");
    params.push(now.clone());
    sql_parts.push("revision = revision + 1");

    // The UPDATE is conditional on the revision the caller's transaction
    // validated, so a row that moved anyway (a snapshot taken without the
    // write lock) affects zero rows and fails as a conflict instead of
    // overwriting the newer state.
    let expected_revision = issue.revision.unwrap_or(1);
    let sql = format!(
        "UPDATE issues SET {} WHERE id = ? AND revision = ?",
        sql_parts.join(", ")
    );

    // Convert String params to &dyn ToSql for execution
    let params_refs: Vec<&dyn rusqlite::ToSql> =
        params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();

    {
        let mut stmt = tx.prepare_cached(&sql)?;
        let mut all_params = params_refs;
        all_params.push(&issue.id as &dyn rusqlite::ToSql);
        all_params.push(&expected_revision as &dyn rusqlite::ToSql);
        let changed = stmt.execute(all_params.as_slice())?;
        ensure_revision_row_affected(changed, expected_revision)?;
    }

    // Resource ownership follows the resulting lifecycle state. If an update
    // enters or leaves in_progress, this reconciliation remains in the same
    // transaction as the issue update and rolls back on a key conflict.
    sync_issue_locks(tx, &issue.id)?;

    // Append general update event if we made semantic changes
    // (assignment_cleared already handled above)
    if clear_assignee && issue.assignee.is_some() {
        // Event already added
    } else if status.is_some() || assignee.is_some() || notes.is_some() || append_notes.is_some() {
        let mut changed_fields = Vec::new();
        if status.is_some() {
            changed_fields.push(
                if status.is_some_and(|value| value.eq_ignore_ascii_case("blocked")) {
                    "manual_blocked"
                } else {
                    "base_status"
                },
            );
        }
        if assignee.is_some() {
            changed_fields.push("assignee");
        }
        if notes.is_some() || append_notes.is_some() {
            changed_fields.push("notes");
        }
        append_event(
            tx,
            Some(&issue.id),
            "updated",
            &json!({"revision": expected_revision + 1, "changed_fields": changed_fields}),
            &now,
        )?;
    }

    Ok(issue.id.clone())
}

/// Implementation of release issue within a transaction
fn release_issue_impl(tx: &mut Transaction, issue: &Issue) -> Result<String> {
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    match issue.base_status {
        BaseStatus::InProgress => {
            // Semantic release: transition to open and clear assignee.
            // Conditional on the validated revision -- see
            // ensure_revision_row_affected.
            //
            // Deliberately no claim_epoch bump here. Release leaves the issue
            // unowned, so nothing is fenced until someone owns it again, and
            // any re-assignment -- including back to this same holder -- takes
            // the `issue.assignee != new_assignee` arm in `update_issue_impl`
            // and mints the next epoch. Bumping here as well would burn an
            // epoch on every watchdog release and make the credential a
            // single-use token rather than an ownership tenure.
            let expected_revision = issue.revision.unwrap_or(1);
            {
                let mut stmt = tx.prepare_cached(
                    "UPDATE issues SET base_status = 'open', assignee = NULL, updated_at = ?, revision = revision + 1 WHERE id = ? AND revision = ?"
                )?;
                let changed = stmt.execute((&now, &issue.id, expected_revision))?;
                ensure_revision_row_affected(changed, expected_revision)?;
            }

            release_issue_locks(tx, &issue.id)?;

            // Append release event
            append_event(
                tx,
                Some(&issue.id),
                "released",
                &json!({
                    "prior_assignee": issue.assignee,
                    "resulting_base_status": "open"
                }),
                &now,
            )?;

            Ok(issue.id.clone())
        }
        BaseStatus::Open => {
            if issue.assignee.is_some() {
                // Conflict: open but assigned
                return Err(Error::conflict(
                    "Cannot release assigned open issue - use 'update --clear-assignee' instead",
                ));
            }
            // Idempotent: already open and unassigned
            Ok(issue.id.clone())
        }
        BaseStatus::Deferred | BaseStatus::Closed => Err(Error::conflict(format!(
            "Cannot release issue in {} status - only in-progress issues can be released",
            issue.base_status
        ))),
    }
}

/// Implementation of close issue within a transaction
///
/// `presented_credential` is the claim-epoch credential the caller named (the
/// same value the gate above just validated). It is recorded on the `closed`
/// event -- alongside the epoch it was checked against, read back inside this
/// transaction -- so the audit trail names the credential that authorized the
/// close rather than leaving the reader to infer it from the claim the issue
/// happened to still carry afterwards. Both are null when no claim fenced the
/// close.
fn close_issue_impl(
    tx: &mut Transaction,
    issue: &Issue,
    reason: &str,
    presented_credential: Option<i64>,
) -> Result<String> {
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    match issue.base_status {
        BaseStatus::Closed => {
            // Check if reason matches (idempotent case)
            if let Some(existing_reason) = &issue.close_reason {
                if existing_reason.trim() == reason.trim() {
                    // Idempotent - same reason
                    return Ok(issue.id.clone());
                }
            }
            // Conflict - different reason
            Err(Error::conflict(
                "Issue already closed with different reason",
            ))
        }
        BaseStatus::Open | BaseStatus::InProgress | BaseStatus::Deferred => {
            // Semantic close. Conditional on the validated revision -- see
            // ensure_revision_row_affected.
            let normalized_reason = reason.trim();
            let expected_revision = issue.revision.unwrap_or(1);

            // The epoch the credential was checked against, read inside the
            // transaction the close commits in. A claim survives a close (only
            // reopen hands it back), so this is the epoch the event names --
            // but it is read before the UPDATE rather than assumed from
            // `issue`, which is the snapshot the guard validated rather than
            // necessarily the row.
            let claim_epoch = current_claim_epoch(tx, &issue.id)?;

            {
                let mut stmt = tx.prepare_cached(
                    "UPDATE issues SET base_status = 'closed', closed_at = ?, close_reason = ?,
                     manual_blocked = 0, updated_at = ?, revision = revision + 1 WHERE id = ? AND revision = ?",
                )?;
                let changed =
                    stmt.execute((&now, &normalized_reason, &now, &issue.id, expected_revision))?;
                ensure_revision_row_affected(changed, expected_revision)?;
            }

            release_issue_locks(tx, &issue.id)?;

            // Append closed event, carrying the claim credential that
            // authorized it. Same field vocabulary as the `claim_override`
            // event: the epoch that fenced the mutation plus the token the
            // caller presented. An override close presents no token of its
            // own, which is exactly the gap the second field records.
            append_event(
                tx,
                Some(&issue.id),
                "closed",
                &json!({
                    "prior_base_status": format!("{}", issue.base_status),
                    "reason": normalized_reason,
                    "claim_epoch": (claim_epoch > 0).then_some(claim_epoch),
                    "presented_fencing_token": presented_credential,
                }),
                &now,
            )?;

            Ok(issue.id.clone())
        }
    }
}

/// Implementation of reopen issue within a transaction
fn reopen_issue_impl(tx: &mut Transaction, issue: &Issue) -> Result<String> {
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    match issue.base_status {
        BaseStatus::Closed => {
            // Semantic reopen. Conditional on the validated revision -- see
            // ensure_revision_row_affected.
            let expected_revision = issue.revision.unwrap_or(1);
            {
                let mut stmt = tx.prepare_cached(
                    "UPDATE issues SET base_status = 'open', closed_at = NULL, close_reason = NULL,
                     manual_blocked = 0, assignee = NULL, updated_at = ?, revision = revision + 1 WHERE id = ? AND revision = ?",
                )?;
                let changed = stmt.execute((&now, &issue.id, expected_revision))?;
                ensure_revision_row_affected(changed, expected_revision)?;
            }

            release_issue_locks(tx, &issue.id)?;

            // Append reopened event
            append_event(
                tx,
                Some(&issue.id),
                "reopened",
                &json!({
                    "prior_base_status": "closed",
                    "resulting_base_status": "open",
                    "prior_assignee": issue.assignee
                }),
                &now,
            )?;

            Ok(issue.id.clone())
        }
        BaseStatus::Open => {
            // Idempotent - already open
            Ok(issue.id.clone())
        }
        BaseStatus::InProgress | BaseStatus::Deferred => Err(Error::conflict(format!(
            "Cannot reopen issue in {} status - only closed issues can be reopened",
            issue.base_status
        ))),
    }
}

/// Get issue for update operations
fn get_issue_for_update(conn: &Connection, id: &str) -> Result<Option<Issue>> {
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
                extensions: Default::default(),
            })
        })
        .optional()?;

    Ok(issue)
}

/// Append an audit event
fn append_event(
    tx: &Transaction,
    issue_id: Option<&str>,
    kind: &str,
    detail: &serde_json::Value,
    time: &str,
) -> Result<()> {
    let detail_json = serde_json::to_string(detail)
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to serialize event detail: {}", e)))?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO events (issue_id, kind, detail, time) VALUES (?1, ?2, ?3, ?4)",
    )?;

    stmt.execute((issue_id, kind, &detail_json, time))?;
    Ok(())
}

/// Parse base status from database string
fn parse_base_status(s: String) -> BaseStatus {
    match s.to_lowercase().as_str() {
        "open" => BaseStatus::Open,
        "in_progress" => BaseStatus::InProgress,
        "deferred" => BaseStatus::Deferred,
        "closed" => BaseStatus::Closed,
        _ => BaseStatus::Open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_base_status_in_lifecycle() {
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
