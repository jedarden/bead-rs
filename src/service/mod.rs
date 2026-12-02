//! Service layer for bead operations
//!
//! This module provides business logic for issue operations, claiming,
//! dependencies, checkpoint management, diagnostics, read-only Git
//! reachability reporting (ADR-013), and capabilities.

pub mod archaeology;
pub mod attempt;
pub mod capabilities;
pub mod changes;
pub mod checkpoint;
pub mod checkpoint_configure;
pub mod claim;
pub mod comments;
pub mod comparison;
pub mod conditions;
pub mod data;
pub mod dependencies;
pub mod doctor;
pub mod dryrun;
pub mod external_refs;
// Reporting-only Git inspection used by `sync status` (ADR-013).
pub mod git;
// Best-effort Git index staging of the published checkpoint fileset
// (ADR-018) -- the write-side counterpart to the probe above; staging
// never commits (ADR-003 stands), and `checkpoint.auto_stage` is the
// durable opt-out.
pub mod git_stage;
// The explicit checkpoint commit (`bead sync commit`, ADR-019): stages the
// verified set, refuses a dirty or ahead checkpoint, and records the
// commit with a bead-only pathspec. The one sanctioned commit half that
// ADR-018's staging deliberately stopped short of.
pub mod git_commit;
pub mod issues;
pub mod leases;
pub mod lifecycle;
pub mod manifest;
pub mod query;
#[allow(dead_code)]
pub mod redaction;
pub mod watchdog;

pub mod reconcile;
pub mod recurrence;
pub mod rehearsal;
pub mod resource_locks;
pub mod scheduling;
pub mod schema;
pub mod secret_boundary;
pub mod secret_diagnostics;
pub mod secret_maintenance;
mod secret_rekey;
pub mod why;

// Archaeology report types are public library API; the binary uses the command
// functions but not every exported report type directly.
#[allow(unused_imports)]
pub use archaeology::{
    bisect_checkpoints, diff_checkpoints, query_checkpoint, reject_archaeology_input,
    ArchaeologyBisectReport, ArchaeologyDiffReport, ArchaeologyQueryReport,
    ARCHAEOLOGY_ARTIFACT_KIND,
};
#[allow(unused_imports)]
pub use attempt::{get_attempt_summary, resolve_attempt, AttemptSummary};
pub use capabilities::generate_capabilities;
pub use changes::{
    get_changes_since_with_contract, get_gap_info, get_snapshot_identity,
    validate_cursor_with_contract, Cursor, CursorContract,
};
pub use checkpoint::{
    acquire_checkpoint_publication_lock, flush_checkpoint, forensic_checkpoint_status,
    fork_workspace_identity, import_checkpoint_with_diagnostics, import_forensic_checkpoint,
    load_checkpoint_config, publish_forensic_checkpoint, publish_forensic_checkpoint_holding,
    publish_redaction_checkpoint_holding, publish_sanitized_recovery_checkpoint_holding,
    read_covered_event_sequence, read_live_event_sequence, restore_verified_generation,
    verify_restore_source, CheckpointConfig,
};
// The fork report type is public library API (callers of
// `fork_workspace_identity` name it) but the binary holds it only as a
// value and never names the type.
#[allow(unused_imports)]
pub use checkpoint::ForkReport;
// The publication-lock guard type is public library API (callers that
// publish through `publish_forensic_checkpoint_holding` name it) but the
// binary holds it only as a value and never names the type.
#[allow(unused_imports)]
pub use checkpoint::CheckpointPublicationLock;
// The compiled automatic-flush default is public library API (the capability
// document keys its `auto_flush` advertisement on it, plan 6.2.1 and section
// 11) but the binary reaches it only through
// `CheckpointConfig::auto_flush_enabled`.
#[allow(unused_imports)]
pub use checkpoint::AUTO_FLUSH_COMPILED_DEFAULT;
// claim_issue_with_trace is public library API but unused by the binary
#[allow(unused_imports)]
pub use claim::{
    claim_issue_with_lease, claim_issue_with_lease_and_sort, claim_issue_with_policy,
    claim_issue_with_trace, load_claim_ready_sort, EnhancedClaimResult, ReadySort,
};
pub use conditions::ConditionExpr;
pub use data::{get_data, list_data, remove_data, set_data};
pub use dependencies::{add_dependency, add_label, remove_dependency, remove_label};
pub use doctor::{run_diagnostics, run_diagnostics_with_scopes, run_repairs, DiagnosticStatus};
#[allow(unused_imports)]
pub use dryrun::{
    add_dependency_dryrun, close_issue_dryrun, release_issue_dryrun, remove_dependency_dryrun,
    reopen_issue_dryrun, update_issue_dryrun, update_issue_dryrun_with_append,
};
pub use external_refs::{
    add_external_reference, find_issues_by_reference, list_external_references,
    remove_external_reference,
};
pub use issues::{add_comment, analyze_exclusion, ExclusionAnalysis};
#[allow(unused_imports)]
pub use issues::{count_issues, list_issues, list_issues_with_sort};
#[allow(unused_imports)]
pub use issues::{create_issue, create_issue_with_unique_ref, CreateOutcome};
pub use issues::{get_issue_by_id, latest_close_actor};
#[allow(unused_imports)]
pub use issues::{
    issue_document, issue_document_with_fields, list_issues_with_sort_and_columns, load_comments,
    load_dependencies, load_labels, to_needle_json, IssueColumnPlan,
};
#[allow(unused_imports)]
pub use leases::{
    current_claim_epoch, validate_claim_epoch_for_mutation, validate_lease_for_mutation,
    LeaseClaimResult,
};
#[allow(unused_imports)]
pub use lifecycle::enforce_claimant_credential;
#[allow(unused_imports)]
pub use lifecycle::{
    close_issue, close_issue_with_override, release_issue, release_issue_with_override,
    reopen_issue, reopen_issue_with_override, update_issue, update_issue_with_append,
    update_issue_with_override,
};
pub use manifest::{load_manifest, manifest_commit, manifest_dry_run, ManifestReport};
pub use query::{
    delete_view, execute_query, get_view, list_views, parse_query, project_issue, save_view, Query,
};
pub use recurrence::{
    create_template, delete_template, get_materialization_history, get_template, list_templates,
    materialize_next_occurrence,
};
#[allow(unused_imports)]
pub use redaction::{
    acquire_redaction_locks, load_redaction_receipt, preview_redaction_holding, redact_finding,
    redact_finding_holding, redact_findings_holding,
    retained_finding_needs_sanitized_republish_holding, select_all_blocking_holding,
    RedactionLocks, RedactionOutcome, RedactionPreview,
};
pub use rehearsal::run_recovery_rehearsal;
pub use schema::{
    schema_catalog, schema_document, schema_explanation, schema_explanation_markdown,
};
// Scheduling types are part of R019 public API but may show as unused during compilation
#[allow(unused_imports)]
pub use comparison::{
    compare_issue_profiles, ComparisonResult, ComparisonSummary, FieldComparison, FieldStatus,
};
#[allow(unused_imports)]
pub use scheduling::{AttemptTier, GraphMetrics, SchedulingPolicy, SchedulingState};
pub use watchdog::{config_from_options, run_watchdog};
pub use why::{explain_why, WhyExplanation};

pub mod policy;
#[allow(unused_imports)]
pub use policy::{FindingCategory, FindingSeverity, PolicyDiagnosticStatus, PolicyDiagnostics};
// The active-prerequisite traversal is public library API for later
// analysis consumers; the binary does not call it yet, and the bin's own
// `mod service` copy would otherwise flag every item as dead — the same
// module-level allowance `mod profile` and `mod scan` get in main.rs.
#[allow(dead_code)]
pub mod prerequisites;
#[allow(unused_imports)]
pub use prerequisites::{
    active_prerequisite_paths, low_priority_ready_blockers, LowPriorityBlockerFinding,
    PrerequisitePath, UrgentDependentPath,
};
pub mod projection;
