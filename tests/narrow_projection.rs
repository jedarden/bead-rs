//! Narrow projections read only what `--fields` asks for (beadrs-0a13acf5).
//!
//! Three properties, each proven against a real store:
//!
//! * An ID-only listing issues exactly one bounded statement against
//!   `issues` and none against the related tables the full document used to
//!   read per issue (comments, labels, dependencies, attempt_outcomes,
//!   events, resource keys). rusqlite's `trace` records every statement the
//!   connection executes, so the claim is measured, not asserted.
//! * The narrow documents are identical to the full documents run through
//!   the same `--fields` projection: list order, member shape, and the
//!   distinction between an absent member, null, and an empty collection.
//! * Requested related members still load: labels, dependencies, comments
//!   and the close actor requested over issues that have them match the
//!   full path exactly.

use bead_rs::service::claim::ReadySort;
use bead_rs::service::dependencies::add_dependency;
use bead_rs::service::issues::{
    create_issue_with_unique_ref, issue_document, issue_document_with_fields,
    list_issues_with_sort, list_issues_with_sort_and_columns, IssueColumnPlan,
};
use bead_rs::service::projection::project_document;
use bead_rs::store::{open_configured_connection, SqliteStore, WorkspaceConfig};
use serde_json::Value;
use std::cell::RefCell;
use std::path::Path;
use std::process::Command;

fn run(workspace: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_bead"))
        .current_dir(workspace)
        .arg("--skip-foreign-workspace")
        .args(args)
        .output()
        .expect("bead command should start")
}

fn setup_workspace(prefix: &str) -> tempfile::TempDir {
    let workspace = tempfile::tempdir().unwrap();
    let output = run(workspace.path(), &["init", "--prefix", prefix]);
    assert!(output.status.success(), "init failed: {output:?}");
    workspace
}

/// A workspace config for direct library calls. Only the prefix reaches the
/// create path, and it is the prefix `setup_workspace` initialized the store
/// with. Built directly so a test's cwd can never discover the wrong store.
fn config_for(workspace: &Path, prefix: &str) -> WorkspaceConfig {
    WorkspaceConfig {
        root: workspace.to_path_buf(),
        uuid: "fixture-workspace-uuid".to_string(),
        prefix: prefix.to_string(),
    }
}

thread_local! {
    static TRACED_SQL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn record_sql(sql: &str) {
    TRACED_SQL.with(|log| log.borrow_mut().push(sql.to_string()));
}

fn traced_sql() -> Vec<String> {
    TRACED_SQL.with(|log| log.borrow().clone())
}

/// Seed: three issues with distinct priorities so the listing order is
/// deterministic; labels + assignee + description on the first, a dependency
/// edge into it, a comment on it; the third closed with a reason.
fn seed_store(workspace: &Path) -> (Vec<String>, rusqlite::Connection) {
    let config = config_for(workspace, "np");
    let conn = open_configured_connection(&config.database_path()).expect("open should succeed");
    let mut seeded = Vec::new();
    {
        let mut create = |title: &str,
                          description: Option<&str>,
                          priority: i64,
                          assignee: Option<&str>,
                          labels: Vec<String>| {
            let result = create_issue_with_unique_ref(
                &conn,
                &config,
                title.to_string(),
                description.map(str::to_string),
                priority,
                None,
                assignee.map(str::to_string),
                labels,
                Vec::new(),
                None,
            )
            .expect("create should succeed");
            let id = result.issue.id.clone();
            seeded.push(id);
        };

        create(
            "Loaded issue",
            Some("a description body"),
            1,
            Some("worker-a"),
            vec!["alpha".to_string(), "beta".to_string()],
        );
        create("Bare issue", None, 0, None, Vec::new());
        create("Closing issue", None, 2, None, Vec::new());
    }

    // A real dependency edge: seeded[0] is blocked by seeded[1].
    let store_conn =
        open_configured_connection(&config.database_path()).expect("open should succeed");
    let mut store = SqliteStore::from_conn(store_conn);
    let blocked = seeded[0].clone();
    let blocker = seeded[1].clone();
    add_dependency(&mut store, &blocked, &blocker, "blocks", None)
        .expect("dependency should attach");

    bead_rs::service::add_comment(&conn, &seeded[0], "a comment body", "worker-a")
        .expect("comment should attach");

    let id = seeded[2].clone();
    bead_rs::service::close_issue(&conn, &id, "done with this", None, None)
        .expect("close should succeed");
    (seeded, conn)
}

fn narrow_documents(
    conn: &rusqlite::Connection,
    fields: &'static [&'static str],
) -> (Vec<String>, Vec<Value>) {
    let plan = IssueColumnPlan::for_fields(fields);
    let narrow_issues = list_issues_with_sort_and_columns(
        conn,
        None,
        None,
        false,
        false,
        None,
        50,
        false,
        false,
        ReadySort::Fifo,
        Some(&plan),
    )
    .expect("narrow listing should succeed");
    let narrow: Vec<Value> = narrow_issues
        .iter()
        .map(|issue| {
            project_document(
                &issue_document_with_fields(conn, issue, "none", fields)
                    .expect("narrow document should build"),
                fields,
            )
        })
        .collect();
    let narrow_ids = narrow_issues
        .into_iter()
        .map(|issue| issue.id)
        .collect::<Vec<_>>();
    (narrow_ids, narrow)
}

fn full_documents(
    conn: &rusqlite::Connection,
    fields: &'static [&'static str],
) -> (Vec<String>, Vec<Value>) {
    let issues = list_issues_with_sort(
        conn,
        None,
        None,
        false,
        false,
        None,
        50,
        false,
        false,
        ReadySort::Fifo,
    )
    .expect("full listing should succeed");
    let ids = issues.iter().map(|issue| issue.id.clone()).collect();
    let documents: Vec<Value> = issues
        .iter()
        .map(|issue| {
            project_document(
                &issue_document(conn, issue, "none").expect("full document should build"),
                fields,
            )
        })
        .collect();
    (ids, documents)
}

#[test]
fn id_only_listing_runs_one_bounded_issue_query_and_no_related_reads() {
    let workspace = setup_workspace("narrowtrace");
    let (_ids, mut conn) = seed_store(workspace.path());

    TRACED_SQL.with(|log| log.borrow_mut().clear());
    #[allow(deprecated)] // trace_v2's event enum buys nothing for one-line SQL capture
    conn.trace(Some(record_sql));
    let plan = IssueColumnPlan::for_fields(&["id"]);
    let issues = list_issues_with_sort_and_columns(
        &conn,
        None,
        None,
        false,
        false,
        None,
        50,
        false,
        false,
        ReadySort::Fifo,
        Some(&plan),
    )
    .expect("narrow listing should succeed");
    #[allow(deprecated)] // trace_v2's event enum buys nothing for one-line SQL capture
    conn.trace(None);

    assert_eq!(issues.len(), 3, "every seeded issue is listed");
    let statements = traced_sql();
    assert_eq!(
        statements.len(),
        1,
        "an ID-only listing must run exactly one statement, traced: {statements:?}"
    );
    let lowered = statements[0].to_lowercase();
    assert!(
        lowered.starts_with("select id from issues"),
        "statement must select only the id column from issues: {}",
        statements[0]
    );
    assert!(
        lowered.contains("limit"),
        "the issue query must be bounded: {}",
        statements[0]
    );
    for table in [
        "comments",
        "labels",
        "dependencies",
        "attempt_outcomes",
        "events",
        "resource",
        "leases",
        "join",
    ] {
        assert!(
            !lowered.contains(table),
            "ID-only listing must not touch {table}: {}",
            statements[0]
        );
    }
}

#[test]
fn narrow_listing_matches_full_projection_for_every_field_bundle() {
    let workspace = setup_workspace("narrowmatch");
    let (_ids, conn) = seed_store(workspace.path());

    let bundles: Vec<&'static [&'static str]> = vec![
        &["id"],
        &["id", "title", "priority"],
        &[
            "id",
            "title",
            "description",
            "assignee",
            "labels",
            "dependencies",
            "comments",
            "attempts",
            "created_at",
            "updated_at",
            "status",
            "effective_status",
            "manual_blocked",
            "revision",
            "claim_epoch",
            "closed_at",
            "close_reason",
            "closed_by",
            "notes",
        ],
        &["closed_by", "closed_at", "close_reason"],
        &["effective_status"],
    ];

    for fields in bundles {
        let (narrow_ids, narrow_docs) = narrow_documents(&conn, fields);
        let (full_ids, full_docs) = full_documents(&conn, fields);
        assert_eq!(
            narrow_ids, full_ids,
            "narrow listing must preserve output ordering for {fields:?}"
        );
        assert_eq!(
            narrow_docs, full_docs,
            "narrow documents must match the projected full documents for {fields:?}"
        );
    }
}

#[test]
fn narrow_projection_keeps_absent_null_and_empty_distinct() {
    let workspace = setup_workspace("narrownil");
    let (ids, conn) = seed_store(workspace.path());

    // The bare issue: never assigned, never described, never labelled, never
    // claimed, never closed.
    let bare = &ids[1];
    let bare_issue = bead_rs::service::get_issue_by_id(&conn, bare)
        .expect("lookup should succeed")
        .expect("seeded issue should exist");

    let fields: &[&'static str] = &[
        "id",
        "assignee",
        "description",
        "notes",
        "labels",
        "dependencies",
        "comments",
        "attempts",
        "claim_epoch",
        "closed_at",
        "closed_by",
    ];
    let document = issue_document_with_fields(&conn, &bare_issue, "none", fields)
        .expect("narrow document should build");
    let projected = project_document(&document, fields);
    let object = projected.as_object().expect("document is an object");

    // Conditional member: an issue that has never been claimed has no
    // claim_epoch, and projection must not materialize it as null.
    assert!(
        !object.contains_key("claim_epoch"),
        "unclaimed issue must keep claim_epoch absent, got {:?}",
        object.get("claim_epoch")
    );
    // closed_by is an always-present member of the document contract: an
    // open issue carries it as null (the full path does the same), while
    // claim_epoch above is the conditional member that stays absent.
    assert_eq!(
        object.get("closed_by"),
        Some(&Value::Null),
        "open issue must carry closed_by as null, matching the full path"
    );

    // Requested never-set scalars stay present with the full path's value
    // conventions: assignee is null, description and notes are empty strings.
    assert_eq!(object.get("assignee"), Some(&Value::Null));
    assert_eq!(
        object.get("description"),
        Some(&Value::String(String::new())),
        "a null description projects as the empty string, not null"
    );
    assert_eq!(object.get("notes"), Some(&Value::String(String::new())));

    // Requested collections that are empty serialize as empty arrays, never
    // null and never absent.
    for member in ["labels", "dependencies", "comments"] {
        assert_eq!(
            object.get(member),
            Some(&Value::Array(Vec::new())),
            "{member} must be an empty array"
        );
    }
    let attempts = object.get("attempts").expect("attempts requested");
    assert_eq!(attempts["count"], 0);
    assert_eq!(attempts["last_outcomes"], Value::Array(Vec::new()));

    // The loaded issue has real values where the bare one had defaults.
    let loaded_issue = bead_rs::service::get_issue_by_id(&conn, &ids[0])
        .expect("lookup should succeed")
        .expect("seeded issue should exist");
    let fields: &[&'static str] = &[
        "id",
        "assignee",
        "description",
        "labels",
        "dependencies",
        "comments",
    ];
    let document = issue_document_with_fields(&conn, &loaded_issue, "all", fields)
        .expect("narrow document should build");
    let object = document.as_object().expect("document is an object");
    assert_eq!(
        object.get("assignee"),
        Some(&Value::String("worker-a".to_string()))
    );
    assert_eq!(
        object.get("description"),
        Some(&Value::String("a description body".to_string()))
    );
    let labels = object.get("labels").and_then(Value::as_array).unwrap();
    assert_eq!(labels.len(), 2, "requested labels must be genuinely loaded");
    let dependencies = object
        .get("dependencies")
        .and_then(Value::as_array)
        .unwrap();
    assert_eq!(
        dependencies.len(),
        1,
        "requested dependencies must be genuinely loaded"
    );
    let comments = object.get("comments").and_then(Value::as_array).unwrap();
    assert_eq!(
        comments.len(),
        1,
        "requested comments must be genuinely loaded"
    );

    // The closed issue carries a resolved close actor, time and reason.
    let closed_issue = bead_rs::service::get_issue_by_id(&conn, &ids[2])
        .expect("lookup should succeed")
        .expect("seeded issue should exist");
    let fields: &[&'static str] = &["id", "closed_by", "closed_at", "close_reason", "status"];
    let document = issue_document_with_fields(&conn, &closed_issue, "none", fields)
        .expect("narrow document should build");
    let object = document.as_object().expect("document is an object");
    let closed_by = object
        .get("closed_by")
        .and_then(Value::as_str)
        .expect("a closed issue must resolve a close actor");
    assert!(!closed_by.is_empty(), "close actor must be non-empty");
    assert!(object.get("closed_at").and_then(Value::as_str).is_some());
    assert_eq!(
        object.get("close_reason"),
        Some(&Value::String("done with this".to_string()))
    );
    assert_eq!(
        object.get("status"),
        Some(&Value::String("closed".to_string()))
    );
}

#[test]
fn cli_id_only_json_emits_only_the_requested_member() {
    let workspace = setup_workspace("narrowcli");
    let output = run(workspace.path(), &["create", "--title", "Shape probe"]);
    assert!(output.status.success(), "create failed: {output:?}");
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    let output = run(workspace.path(), &["list", "--fields", "id", "--json"]);
    assert!(output.status.success(), "list failed: {output:?}");
    let documents: Vec<Value> =
        serde_json::from_slice(&output.stdout).expect("list --json emits a JSON array");
    assert_eq!(documents.len(), 1);
    let object = documents[0].as_object().expect("document is an object");
    let keys: Vec<&String> = object.keys().collect();
    assert_eq!(
        keys,
        [&"id".to_string()],
        "only the requested member: {object:?}"
    );
    assert_eq!(object["id"], id.as_str());

    let output = run(workspace.path(), &["list", "--fields", "id", "--jsonl"]);
    assert!(output.status.success(), "jsonl list failed: {output:?}");
    let line = String::from_utf8_lossy(&output.stdout);
    let document: Value =
        serde_json::from_str(line.trim()).expect("jsonl emits one JSON object per line");
    assert_eq!(
        document
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
            .len(),
        1
    );

    let output = run(workspace.path(), &["list", "--fields", "id"]);
    assert!(output.status.success(), "text list failed: {output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("ID: {id}")
    );
}
