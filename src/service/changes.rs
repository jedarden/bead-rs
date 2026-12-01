//! Cursor-based local change feed for incremental local indexes and adapters
//!
//! This module implements R013's cursor-based change feed, which allows consumers
//! to track changes to the workspace incrementally without needing a daemon or
//! network service. The change feed provides deterministic public mutation records,
//! snapshot identity for position tracking, and explicit gap detection.
//!
//! Cursor validation is versioned: the unversioned entry points
//! ([`get_changes_since`], [`validate_cursor`]) keep the legacy lenient
//! behavior for existing clients, while [`get_changes_since_with_contract`]
//! and [`validate_cursor_with_contract`] take a [`CursorContract`] —
//! [`CursorContract::V2`] refuses cursors ahead of the event stream and
//! requests resynchronization instead of reporting them as caught up.
//! Negative cursor sequences are rejected under both contracts, and
//! `total_available` is clamped at zero under both contracts.

use crate::error::Error;
use serde::{Deserialize, Serialize};

/// Change feed cursor position
///
/// Cursors represent a specific position in the event sequence and are used
/// to request only the changes that occurred after that position.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Cursor {
    /// The last event sequence number the consumer has processed
    pub sequence: i64,
    /// Optional checksum for gap detection
    pub checksum: Option<String>,
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.checksum {
            Some(checksum) => write!(f, "{}:{}", self.sequence, checksum),
            None => write!(f, "{}", self.sequence),
        }
    }
}

impl Cursor {
    /// Create a new cursor at the beginning of the event stream
    #[allow(dead_code)]
    pub fn at_beginning() -> Self {
        Self {
            sequence: 0,
            checksum: None,
        }
    }

    /// Create a new cursor at a specific sequence number
    #[allow(dead_code)]
    pub fn at_sequence(sequence: i64) -> Self {
        Self {
            sequence,
            checksum: None,
        }
    }

    /// Create a cursor from a serialized string
    pub fn from_string(s: &str) -> Result<Self, Error> {
        let parts: Vec<&str> = s.splitn(2, ':').collect();
        let sequence = parts
            .first()
            .ok_or_else(|| Error::validation("Invalid cursor format"))?
            .parse::<i64>()
            .map_err(|_| Error::validation("Invalid cursor sequence number"))?;

        let checksum = parts.get(1).map(|s| s.to_string());

        Ok(Self { sequence, checksum })
    }
}

/// Snapshot identity for the current workspace state
///
/// This uniquely identifies a specific point in time in the workspace's
/// event stream, allowing consumers to detect gaps and resynchronize.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotIdentity {
    /// Workspace UUID
    pub workspace_uuid: String,
    /// Current maximum event sequence number
    pub max_sequence: i64,
    /// Checksum of the current snapshot state
    pub checksum: String,
    /// When this snapshot was taken
    pub timestamp: String,
}

/// Public mutation record in the change feed
///
/// These records represent individual state changes that can be consumed
/// incrementally by local indexes and adapters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MutationRecord {
    /// Event sequence number (cursor position)
    pub sequence: i64,
    /// Optional issue ID this event relates to
    pub issue_id: Option<String>,
    /// Event kind (created, updated, claimed, etc.)
    pub kind: String,
    /// Actor who performed this mutation
    pub actor: Option<String>,
    /// When this mutation occurred
    pub time: String,
    /// Detailed event data as JSON
    pub detail: serde_json::Value,
}

/// Change feed result containing mutations and snapshot metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeFeed {
    /// Current snapshot identity
    pub snapshot: SnapshotIdentity,
    /// Whether gaps were detected in the sequence
    pub has_gaps: bool,
    /// Total number of events available
    pub total_available: i64,
    /// Number of events returned in this batch
    pub returned_count: usize,
    /// Mutation records since the cursor
    pub mutations: Vec<MutationRecord>,
}

/// Gap detection information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GapInfo {
    /// Expected sequence number
    pub expected: i64,
    /// Actual first sequence number found
    pub actual: i64,
    /// Size of the gap
    pub gap_size: i64,
}

/// Get the current snapshot identity for the workspace
///
/// This returns the current position in the event stream that can be used
/// for gap detection and cursor validation.
pub fn get_snapshot_identity(conn: &rusqlite::Connection) -> Result<SnapshotIdentity, Error> {
    // Get workspace UUID
    let workspace_uuid: String = conn
        .query_row("SELECT uuid FROM workspace WHERE id = 1", [], |row| {
            row.get(0)
        })
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to load workspace UUID: {}", e)))?;

    // Get maximum event sequence
    let max_sequence: i64 = conn
        .query_row("SELECT COALESCE(MAX(sequence), 0) FROM events", [], |row| {
            row.get(0)
        })
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to query max sequence: {}", e)))?;

    // Get current time
    let current_time = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());

    // Create checksum from key state identifiers
    let checksum_input = format!("{}:{}:{}", workspace_uuid, max_sequence, current_time);
    let checksum = sha256_checksum(&checksum_input);

    Ok(SnapshotIdentity {
        workspace_uuid,
        max_sequence,
        checksum,
        timestamp: current_time,
    })
}

/// Cursor-validation contract for change-feed reads and validation requests
///
/// The stricter behavior is versioned so clients and fixtures that
/// legitimately hold a cursor ahead of the event stream keep working while
/// new clients get fail-closed validation. Migrate by selecting
/// [`CursorContract::V2`] through [`get_changes_since_with_contract`] and
/// [`validate_cursor_with_contract`]; the unversioned entry points keep the
/// legacy behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorContract {
    /// Legacy lenient contract: any non-negative cursor is accepted and a
    /// cursor ahead of the advertised watermark reads as caught up (empty
    /// batch, zero available). Retained for existing R013 clients; new
    /// clients should use [`CursorContract::V2`].
    V1,
    /// Strict contract: a cursor ahead of the advertised watermark is
    /// refused and requests resynchronization from a full checkpoint
    /// instead of being silently accepted as caught up. Negative sequences
    /// are rejected under both contracts.
    V2,
}

/// Reject cursors with a negative sequence under every contract
///
/// Event sequences are assigned from 0 upward, so a negative cursor cannot
/// address any position in the stream. Accepting one silently corrupts the
/// availability arithmetic (`watermark - sequence` over-reports) instead of
/// failing.
fn ensure_sequence_not_negative(cursor: &Cursor) -> Result<(), Error> {
    if cursor.sequence < 0 {
        return Err(Error::validation(format!(
            "Cursor sequence {} is negative; event sequences start at 0",
            cursor.sequence
        )));
    }
    Ok(())
}

/// Error for a strict-contract read with a cursor ahead of the stream
///
/// The message names the resynchronization path so the consumer cannot
/// mistake the refusal for an empty-but-healthy stream.
fn ahead_of_stream_error(cursor_sequence: i64, watermark: i64) -> Error {
    Error::validation(format!(
        "Cursor sequence {} is ahead of the event stream (watermark {}); \
         the consumer's state no longer matches this workspace - \
         resynchronize from a full checkpoint before reading incrementally",
        cursor_sequence, watermark
    ))
}

/// Get changes since a cursor position
///
/// Legacy lenient contract ([`CursorContract::V1`]): this returns all
/// mutation records that occurred after the given cursor. If gaps are
/// detected in the sequence, has_gaps will be true and consumers should
/// resynchronize from a full checkpoint. A cursor ahead of the advertised
/// watermark reads as caught up; strict clients should call
/// [`get_changes_since_with_contract`] with [`CursorContract::V2`].
///
/// `total_available` is clamped at zero under every contract: it is never
/// negative, even for a cursor ahead of the stream.
///
/// The advertised snapshot identity, the gap counts and the event rows are all
/// read inside one short SQLite read transaction, so a writer appending events
/// during the read can never make the emitted rows disagree with the
/// advertised watermark: every emitted sequence is at or below
/// `snapshot.max_sequence`. The transaction is dropped before the returned
/// batch is decoded, so a slow consumer cannot keep the read snapshot (and the
/// old WAL pages it pins) alive.
///
/// `conn` must not have a transaction open; this function opens its own.
///
/// Retained (and exercised by the unit tests below) for existing R013
/// clients; new clients should call [`get_changes_since_with_contract`].
#[allow(dead_code)]
pub fn get_changes_since(
    conn: &rusqlite::Connection,
    cursor: &Cursor,
) -> Result<ChangeFeed, Error> {
    get_changes_since_with_contract(conn, cursor, CursorContract::V1)
}

/// Get changes since a cursor position under an explicit cursor contract
///
/// Behaves like [`get_changes_since`], with the validation contract selected
/// by the caller. Under [`CursorContract::V2`] a cursor ahead of the
/// advertised watermark is refused with an error that requests
/// resynchronization, so a future cursor can never be reported as a healthy
/// empty read. `total_available` is clamped at zero under every contract.
///
/// `conn` must not have a transaction open; this function opens its own.
pub fn get_changes_since_with_contract(
    conn: &rusqlite::Connection,
    cursor: &Cursor,
    contract: CursorContract,
) -> Result<ChangeFeed, Error> {
    ensure_sequence_not_negative(cursor)?;

    // One deferred read transaction pins a single snapshot of the database for
    // every read below. Previously the metadata, the gap counts and the event
    // rows each observed a fresh snapshot, so an interleaved writer could make
    // the returned batch disagree with the advertised watermark.
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to begin read transaction: {}", e)))?;

    let snapshot = get_snapshot_identity(&tx)?;
    let watermark = snapshot.max_sequence;

    // Strict contract: a cursor ahead of the advertised watermark can never
    // be served incrementally. Fail closed and request resynchronization
    // instead of reporting a healthy empty read (the legacy behavior).
    if contract == CursorContract::V2 && cursor.sequence > watermark {
        drop(tx);
        return Err(ahead_of_stream_error(cursor.sequence, watermark));
    }

    // Check for gaps in the sequence against the advertised watermark
    let has_gaps = detect_gaps_within(&tx, cursor.sequence, watermark)?;

    // Get total count of available events; clamped at zero so a future
    // cursor can never produce a negative available count under any contract.
    let total_available = (watermark - cursor.sequence).max(0);

    // Fetch raw rows capped at the advertised watermark: every emitted
    // sequence is at or below it by construction, even if rows above it are
    // already committed inside this snapshot.
    let raw_rows = read_event_rows_capped(&tx, cursor.sequence, watermark)?;

    // End the read transaction before decoding: decoding cost scales with the
    // batch, and keeping the transaction short lets WAL checkpointing advance
    // while the consumer processes the returned records.
    drop(tx);

    let mutations = decode_event_rows(raw_rows)?;
    let returned_count = mutations.len();

    Ok(ChangeFeed {
        snapshot,
        has_gaps,
        total_available,
        returned_count,
        mutations,
    })
}

/// Raw event row fetched inside the read snapshot
///
/// `detail` is kept as JSON text so it is decoded after the read transaction
/// has been dropped.
struct RawEventRow {
    sequence: i64,
    issue_id: Option<String>,
    kind: String,
    actor: Option<String>,
    time: String,
    detail: String,
}

/// Fetch the raw event rows in `(cursor_sequence, watermark]`
///
/// Runs inside the caller's read snapshot; the upper bound caps the batch at
/// the snapshot's advertised watermark.
fn read_event_rows_capped(
    conn: &rusqlite::Connection,
    cursor_sequence: i64,
    watermark: i64,
) -> Result<Vec<RawEventRow>, Error> {
    let mut stmt = conn
        .prepare(
            "SELECT sequence, issue_id, kind, actor, time, detail
             FROM events
             WHERE sequence > ?1 AND sequence <= ?2
             ORDER BY sequence ASC",
        )
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to prepare query: {}", e)))?;

    let rows = stmt
        .query_map([cursor_sequence, watermark], |row| {
            Ok(RawEventRow {
                sequence: row.get(0)?,
                issue_id: row.get(1)?,
                kind: row.get(2)?,
                actor: row.get(3)?,
                time: row.get(4)?,
                detail: row.get(5)?,
            })
        })
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to query events: {}", e)))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to collect events: {}", e)))?;

    Ok(rows)
}

/// Decode raw event rows into public mutation records
///
/// Runs after the read transaction has been dropped, so JSON decoding cost
/// does not extend the pinned snapshot.
fn decode_event_rows(rows: Vec<RawEventRow>) -> Result<Vec<MutationRecord>, Error> {
    rows.into_iter()
        .map(|row| {
            let detail = serde_json::from_str(&row.detail).map_err(|e| {
                Error::Internal(anyhow::anyhow!(
                    "Invalid JSON in event detail at sequence {}: {}",
                    row.sequence,
                    e
                ))
            })?;
            Ok(MutationRecord {
                sequence: row.sequence,
                issue_id: row.issue_id,
                kind: row.kind,
                actor: row.actor,
                time: row.time,
                detail,
            })
        })
        .collect()
}

/// Detect gaps in the event sequence
///
/// Returns true if there are missing sequence numbers between the cursor
/// position and the current maximum sequence.
fn detect_gaps(conn: &rusqlite::Connection, cursor_sequence: i64) -> Result<bool, Error> {
    let max_sequence: i64 = conn
        .query_row("SELECT COALESCE(MAX(sequence), 0) FROM events", [], |row| {
            row.get(0)
        })
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to query max sequence: {}", e)))?;

    detect_gaps_within(conn, cursor_sequence, max_sequence)
}

/// Detect gaps between `cursor_sequence` and `watermark`
///
/// The upper bound is supplied by the caller so the count always describes the
/// same snapshot that produced the watermark; reading a fresh MAX(sequence)
/// here would let an interleaved writer change the answer mid-read.
fn detect_gaps_within(
    conn: &rusqlite::Connection,
    cursor_sequence: i64,
    watermark: i64,
) -> Result<bool, Error> {
    if cursor_sequence >= watermark {
        return Ok(false);
    }

    // Check if we have all expected sequence numbers
    let expected_count = watermark - cursor_sequence;
    let actual_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE sequence > ?1 AND sequence <= ?2",
            [cursor_sequence, watermark],
            |row| row.get(0),
        )
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to count events: {}", e)))?;

    Ok(actual_count != expected_count)
}

/// Get detailed gap information
///
/// Returns information about any gaps in the sequence between the cursor
/// and current position. Returns None if no gaps were detected.
pub fn get_gap_info(
    conn: &rusqlite::Connection,
    cursor: &Cursor,
) -> Result<Option<GapInfo>, Error> {
    ensure_sequence_not_negative(cursor)?;

    if !detect_gaps(conn, cursor.sequence)? {
        return Ok(None);
    }

    // Find the first actual sequence number after the cursor
    let first_actual: i64 = conn
        .query_row(
            "SELECT MIN(sequence) FROM events WHERE sequence > ?1",
            [cursor.sequence],
            |row| row.get(0),
        )
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to find first sequence: {}", e)))?;

    let expected = cursor.sequence + 1;
    let gap_size = first_actual - expected;

    Ok(Some(GapInfo {
        expected,
        actual: first_actual,
        gap_size,
    }))
}

/// Validate that a cursor is still valid (no gaps have occurred)
///
/// Legacy lenient contract ([`CursorContract::V1`]): returns true if the
/// cursor position is still valid for incremental reading, false if gaps
/// have been detected and the consumer should resynchronize. A cursor ahead
/// of the event stream validates as caught up; strict clients should call
/// [`validate_cursor_with_contract`] with [`CursorContract::V2`].
///
/// Retained (and exercised by the unit tests below) for existing R013
/// clients.
#[allow(dead_code)]
pub fn validate_cursor(conn: &rusqlite::Connection, cursor: &Cursor) -> Result<bool, Error> {
    validate_cursor_with_contract(conn, cursor, CursorContract::V1)
}

/// Validate that a cursor is still valid under an explicit cursor contract
///
/// Returns true if the cursor position is still valid for incremental
/// reading, false if the consumer should resynchronize. Under
/// [`CursorContract::V2`] a cursor ahead of the advertised watermark is
/// invalid: the consumer's state predates a stream the store does not
/// contain, so incremental reading is impossible and resynchronization is
/// required. Negative sequences are rejected with an error under both
/// contracts.
pub fn validate_cursor_with_contract(
    conn: &rusqlite::Connection,
    cursor: &Cursor,
    contract: CursorContract,
) -> Result<bool, Error> {
    ensure_sequence_not_negative(cursor)?;

    // Strict contract: refuse a cursor ahead of the advertised watermark
    // before the gap checks, which cannot see a future cursor (there is
    // nothing missing between it and the watermark).
    if contract == CursorContract::V2 {
        let watermark: i64 = conn
            .query_row("SELECT COALESCE(MAX(sequence), 0) FROM events", [], |row| {
                row.get(0)
            })
            .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to query max sequence: {}", e)))?;
        if cursor.sequence > watermark {
            return Ok(false);
        }
    }

    // Check if there are any events at or before the cursor position
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE sequence <= ?1)",
            [cursor.sequence],
            |row| row.get(0),
        )
        .map_err(|e| Error::Internal(anyhow::anyhow!("Failed to validate cursor: {}", e)))?;

    if !exists {
        // Cursor is before the first event, still valid
        return Ok(true);
    }

    // Check for gaps
    Ok(!detect_gaps(conn, cursor.sequence)?)
}

/// Calculate SHA-256 checksum
fn sha256_checksum(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cursor_at_beginning() {
        let cursor = Cursor::at_beginning();
        assert_eq!(cursor.sequence, 0);
        assert!(cursor.checksum.is_none());
    }

    #[test]
    fn test_cursor_at_sequence() {
        let cursor = Cursor::at_sequence(42);
        assert_eq!(cursor.sequence, 42);
        assert!(cursor.checksum.is_none());
    }

    #[test]
    fn test_cursor_serialization() {
        let cursor = Cursor::at_sequence(100);
        assert_eq!(cursor.to_string(), "100");

        let cursor_with_checksum = Cursor {
            sequence: 100,
            checksum: Some("abc123".to_string()),
        };
        assert_eq!(cursor_with_checksum.to_string(), "100:abc123");
    }

    #[test]
    fn test_cursor_from_string() {
        let cursor = Cursor::from_string("42").unwrap();
        assert_eq!(cursor.sequence, 42);
        assert!(cursor.checksum.is_none());

        let cursor_with_checksum = Cursor::from_string("42:abc123").unwrap();
        assert_eq!(cursor.sequence, 42);
        assert_eq!(cursor_with_checksum.checksum, Some("abc123".to_string()));
    }

    #[test]
    fn test_cursor_invalid_format() {
        assert!(Cursor::from_string("invalid").is_err());
        assert!(Cursor::from_string("").is_err());
    }

    mod feed {
        use super::*;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        /// In-memory store with the real schema and one workspace row
        fn test_conn() -> rusqlite::Connection {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            crate::store::migrations::apply_migrations(&conn).unwrap();
            conn.execute(
                "INSERT INTO workspace (id, uuid, prefix, layout_version, created_at)
                 VALUES (1, 'test-uuid', 'bd', 1, '2026-12-01T00:00:00Z')",
                [],
            )
            .unwrap();
            conn
        }

        fn insert_event(conn: &rusqlite::Connection, sequence: i64) {
            conn.execute(
                "INSERT INTO events (sequence, kind, actor, time, detail)
                 VALUES (?1, 'updated', 'test-actor', '2026-12-01T00:00:00Z', '{\"n\":1}')",
                [sequence],
            )
            .unwrap();
        }

        #[test]
        fn get_changes_since_returns_rows_matching_the_advertised_watermark() {
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }

            let feed = get_changes_since(&conn, &Cursor::at_sequence(2)).unwrap();
            assert_eq!(feed.snapshot.max_sequence, 5);
            assert_eq!(feed.total_available, 3);
            assert_eq!(feed.returned_count, 3);
            let sequences: Vec<i64> = feed.mutations.iter().map(|m| m.sequence).collect();
            assert_eq!(sequences, vec![3, 4, 5]);
            assert!(!feed.has_gaps);
        }

        #[test]
        fn rows_above_the_advertised_watermark_are_never_emitted() {
            // Deterministic model of the interleaving the pinned snapshot
            // removes: the watermark was read first, then a writer appended
            // sequences 4 and 5 before the rows were fetched. Whatever the
            // watermark is when the rows are read, nothing above it may be
            // emitted.
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }

            let watermark = 3;
            assert!(!detect_gaps_within(&conn, 0, watermark).unwrap());

            let raw_rows = read_event_rows_capped(&conn, 0, watermark).unwrap();
            let mutations = decode_event_rows(raw_rows).unwrap();
            let sequences: Vec<i64> = mutations.iter().map(|m| m.sequence).collect();
            assert_eq!(sequences, vec![1, 2, 3]);
            assert!(sequences.iter().all(|s| *s <= watermark));
        }

        #[test]
        fn get_changes_since_flags_real_gaps_and_stays_within_the_watermark() {
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }
            conn.execute("DELETE FROM events WHERE sequence = 3", [])
                .unwrap();

            let feed = get_changes_since(&conn, &Cursor::at_sequence(0)).unwrap();
            assert!(feed.has_gaps);
            assert_eq!(feed.snapshot.max_sequence, 5);
            assert_eq!(feed.total_available, 5);
            assert_eq!(feed.returned_count, 4);
            let sequences: Vec<i64> = feed.mutations.iter().map(|m| m.sequence).collect();
            assert_eq!(sequences, vec![1, 2, 4, 5]);
            assert!(
                sequences.iter().all(|s| *s <= feed.snapshot.max_sequence),
                "emitted sequences must stay at or below the advertised watermark"
            );
        }

        #[test]
        fn get_changes_since_at_or_above_the_watermark_is_empty() {
            let conn = test_conn();
            for seq in 1..=3 {
                insert_event(&conn, seq);
            }

            let feed = get_changes_since(&conn, &Cursor::at_sequence(3)).unwrap();
            assert_eq!(feed.returned_count, 0);
            assert_eq!(feed.total_available, 0);
            assert_eq!(feed.mutations.len(), 0);
            assert!(!feed.has_gaps);
        }

        #[test]
        fn get_changes_since_on_empty_workspace_is_empty() {
            let conn = test_conn();
            let feed = get_changes_since(&conn, &Cursor::at_beginning()).unwrap();
            assert_eq!(feed.snapshot.max_sequence, 0);
            assert_eq!(feed.returned_count, 0);
            assert_eq!(feed.total_available, 0);
            assert!(!feed.has_gaps);
        }

        /// Acceptance check: against a five-event store, a strict read of
        /// sequence 105 is refused with an error that requests
        /// resynchronization.
        #[test]
        fn strict_read_rejects_a_cursor_ahead_of_the_stream() {
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }

            let err = get_changes_since_with_contract(
                &conn,
                &Cursor::at_sequence(105),
                CursorContract::V2,
            )
            .unwrap_err();
            let message = err.to_string();
            assert!(
                message.contains("resynchronize"),
                "the error must request resynchronization: {}",
                message
            );
            assert!(
                message.contains("105") && message.contains("watermark 5"),
                "the error must name the cursor and the watermark: {}",
                message
            );
        }

        /// Acceptance check: a future cursor can never produce a negative
        /// available count. The legacy contract clamps the count to zero
        /// instead of reporting `watermark - 105 = -100`.
        #[test]
        fn availability_never_goes_negative_for_a_future_cursor() {
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }

            let feed = get_changes_since(&conn, &Cursor::at_sequence(105)).unwrap();
            assert_eq!(feed.total_available, 0);
            assert_eq!(feed.returned_count, 0);
            assert!(!feed.has_gaps);
        }

        /// The strict contract turns a future cursor into a resynchronization
        /// request on validation; the legacy contract still accepts it,
        /// which existing fixtures rely on.
        #[test]
        fn strict_validation_requests_resync_for_a_future_cursor() {
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }

            assert!(!validate_cursor_with_contract(
                &conn,
                &Cursor::at_sequence(105),
                CursorContract::V2
            )
            .unwrap());
            assert!(validate_cursor(&conn, &Cursor::at_sequence(105)).unwrap());
        }

        /// Delivery consideration: existing R013 fixtures deliberately
        /// validate cursor 42 on an empty store and must keep passing under
        /// the default contract; the strict contract refuses it.
        #[test]
        fn legacy_contract_keeps_accepting_a_future_cursor_on_an_empty_store() {
            let conn = test_conn();

            assert!(validate_cursor(&conn, &Cursor::at_sequence(42)).unwrap());
            assert!(validate_cursor_with_contract(
                &conn,
                &Cursor::at_sequence(42),
                CursorContract::V1
            )
            .unwrap());
            assert!(!validate_cursor_with_contract(
                &conn,
                &Cursor::at_sequence(42),
                CursorContract::V2
            )
            .unwrap());

            let err = get_changes_since_with_contract(
                &conn,
                &Cursor::at_sequence(42),
                CursorContract::V2,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("resynchronize"),
                "strict reads of a future cursor request resynchronization: {}",
                err
            );
        }

        /// Negative sequences are malformed in every contract: they cannot
        /// address any stream position and they corrupt availability math.
        #[test]
        fn negative_sequences_are_rejected_on_reads_and_validation() {
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }

            for contract in [CursorContract::V1, CursorContract::V2] {
                let err =
                    get_changes_since_with_contract(&conn, &Cursor::at_sequence(-1), contract)
                        .unwrap_err();
                assert!(
                    err.to_string().contains("negative"),
                    "reads reject negative cursors: {}",
                    err
                );

                let err = validate_cursor_with_contract(&conn, &Cursor::at_sequence(-1), contract)
                    .unwrap_err();
                assert!(
                    err.to_string().contains("negative"),
                    "validation rejects negative cursors: {}",
                    err
                );
            }

            let err = get_gap_info(&conn, &Cursor::at_sequence(-1)).unwrap_err();
            assert!(err.to_string().contains("negative"));
        }

        /// Within the stream, the strict contract reads exactly like the
        /// legacy one: the versioning only changes out-of-stream behavior.
        #[test]
        fn strict_read_matches_legacy_within_the_stream() {
            let conn = test_conn();
            for seq in 1..=5 {
                insert_event(&conn, seq);
            }

            let strict =
                get_changes_since_with_contract(&conn, &Cursor::at_sequence(2), CursorContract::V2)
                    .unwrap();
            assert_eq!(strict.snapshot.max_sequence, 5);
            assert_eq!(strict.total_available, 3);
            assert_eq!(strict.returned_count, 3);
            let sequences: Vec<i64> = strict.mutations.iter().map(|m| m.sequence).collect();
            assert_eq!(sequences, vec![3, 4, 5]);
            assert!(!strict.has_gaps);

            let legacy = get_changes_since(&conn, &Cursor::at_sequence(2)).unwrap();
            assert_eq!(legacy.total_available, strict.total_available);
            assert_eq!(legacy.returned_count, strict.returned_count);
        }

        /// Sets the shared writer-done flag on drop, including during panic
        /// unwinding, so the reader loop below can never spin forever on a
        /// failed writer thread.
        struct WriterDone(Arc<AtomicBool>);

        impl Drop for WriterDone {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        /// Acceptance check: with a writer appending events during the read,
        /// every emitted sequence is at or below the advertised watermark, and
        /// a gap-free store never reports gaps.
        #[test]
        fn concurrent_writer_keeps_emitted_sequences_within_the_watermark() {
            let dir = tempfile::TempDir::new().unwrap();
            let db_path = dir.path().join("beads.db");

            let writer = rusqlite::Connection::open(&db_path).unwrap();
            writer.busy_timeout(Duration::from_secs(5)).unwrap();
            let journal_mode: String = writer
                .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                .unwrap();
            assert_eq!(journal_mode, "wal", "the concurrency test needs WAL mode");
            crate::store::migrations::apply_migrations(&writer).unwrap();
            writer
                .execute(
                    "INSERT INTO workspace (id, uuid, prefix, layout_version, created_at)
                     VALUES (1, 'test-uuid', 'bd', 1, '2026-12-01T00:00:00Z')",
                    [],
                )
                .unwrap();

            let reader = rusqlite::Connection::open(&db_path).unwrap();
            reader.busy_timeout(Duration::from_secs(5)).unwrap();

            for seq in 1..=3 {
                insert_event(&writer, seq);
            }

            let done = Arc::new(AtomicBool::new(false));
            let handle = {
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    let _done_on_any_exit = WriterDone(done);
                    for seq in 4..=203 {
                        insert_event(&writer, seq);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                })
            };

            let mut reads = 0usize;
            let mut cursor = Cursor::at_sequence(0);
            while !done.load(Ordering::Acquire) && reads < 20_000 {
                let feed = get_changes_since(&reader, &cursor).unwrap();
                for mutation in &feed.mutations {
                    assert!(
                        mutation.sequence <= feed.snapshot.max_sequence,
                        "emitted sequence {} above advertised watermark {}",
                        mutation.sequence,
                        feed.snapshot.max_sequence
                    );
                }
                assert!(
                    !feed.has_gaps,
                    "no deletions happen during this test, so gaps must never be reported"
                );
                cursor = Cursor::at_sequence(feed.snapshot.max_sequence);
                reads += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            handle.join().unwrap();
            assert!(reads > 0, "the reader must have read while the writer ran");

            // After the writer finished, one read must cover the whole batch:
            // no events lost, no phantom gaps, counts consistent with the
            // advertised watermark.
            let feed = get_changes_since(&reader, &Cursor::at_sequence(0)).unwrap();
            assert_eq!(feed.snapshot.max_sequence, 203);
            assert_eq!(feed.total_available, 203);
            assert_eq!(feed.returned_count, 203);
            assert!(!feed.has_gaps);
            let sequences: Vec<i64> = feed.mutations.iter().map(|m| m.sequence).collect();
            assert_eq!(sequences, (1..=203).collect::<Vec<i64>>());
        }
    }
}
