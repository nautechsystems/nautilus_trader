// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Integration tests for the [`RedbBackend`] against a tempdir-backed run file.
//!
//! Mirrors the in-memory backend's behavior matrix and exercises the on-disk specifics:
//! file layout, durability across `RedbBackend` instances (cross-process crash recovery),
//! and the manifest's status-driven open-time crash check.

#[cfg(unix)]
use std::os::unix::fs::symlink;

use bytes::Bytes;
use indexmap::IndexMap;
use nautilus_common::cache::Cache;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_event_store::{
    AppendEntry, EventStore, EventStoreEntry, EventStoreError, EventStoreReader, Headers, IndexKey,
    IndexKind, MemoryBackend, PAYLOAD_TYPE_ACCOUNT_STATE, RedbBackend, RegisteredComponents,
    RunManifest, RunStatus, ScanDirection, SnapshotAnchor, Topic,
    capture::builtins::encode_order_event_any, codec, compute_entry_hash, encode_account_state,
    replay_cache_snapshot_tail,
};
use nautilus_model::{
    enums::{OmsType, OrderStatus},
    events::{
        AccountState, OrderEventAny, OrderFilled,
        account::stubs::cash_account_state_million_usd,
        order::spec::{
            OrderAcceptedSpec, OrderFilledSpec, OrderInitializedSpec, OrderSubmittedSpec,
        },
    },
    identifiers::{AccountId, ClientOrderId, PositionId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
    orders::{Order, OrderAny},
    position::Position,
    types::Money,
};
use proptest::{prelude::*, test_runner::Config as ProptestConfig};
use rstest::rstest;
use tempfile::TempDir;
use ustr::Ustr;

const INSTANCE_ID: &str = "trader-001";

fn manifest(run_id: &str) -> RunManifest {
    RunManifest {
        run_id: run_id.to_string(),
        parent_run_id: None,
        instance_id: INSTANCE_ID.to_string(),
        binary_hash: "deadbeef".to_string(),
        schema_version: 1,
        crate_versions: "feedface".to_string(),
        feature_flags: Vec::new(),
        adapter_versions: IndexMap::new(),
        config_hash: "cafebabe".to_string(),
        registered_components: RegisteredComponents::default(),
        seed: None,
        start_ts_init: UnixNanos::from(0),
        end_ts_init: None,
        high_watermark: 0,
        status: RunStatus::Running,
    }
}

fn raw_run_path(base: &std::path::Path, run_id: &str) -> std::path::PathBuf {
    let dir = base.join(INSTANCE_ID);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.join(format!("{run_id}.redb"))
}

fn create_pre_codec_run_file(path: &std::path::Path) {
    let entries: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("entries");
    let manifest: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("manifest");
    let db = redb::Database::create(path).expect("create redb");
    let txn = db.begin_write().expect("begin write");
    {
        txn.open_table(entries).expect("open entries");
        let mut manifest_table = txn.open_table(manifest).expect("open manifest");
        manifest_table
            .insert("current", b"old-format".as_slice())
            .expect("insert manifest");
    }
    txn.commit().expect("commit");
}

fn create_future_format_run_file(path: &std::path::Path) {
    let entries: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("entries");
    let manifest: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("manifest");
    let store_format: redb::TableDefinition<&str, u32> = redb::TableDefinition::new("store_format");
    let db = redb::Database::create(path).expect("create redb");
    let txn = db.begin_write().expect("begin write");
    {
        txn.open_table(entries).expect("open entries");
        let mut format_table = txn.open_table(store_format).expect("open store format");
        format_table.insert("codec", 2_u32).expect("insert format");
        let mut manifest_table = txn.open_table(manifest).expect("open manifest");
        manifest_table
            .insert("current", b"future-format".as_slice())
            .expect("insert manifest");
    }
    txn.commit().expect("commit");
}

fn assert_corrupted_regenerated<T: std::fmt::Debug>(result: Result<T, EventStoreError>) {
    match result {
        Err(EventStoreError::Corrupted(msg)) => {
            assert!(msg.contains("regenerated"), "msg was: {msg}");
        }
        other => panic!("expected Corrupted regeneration error, was {other:?}"),
    }
}

fn assert_corrupted<T: std::fmt::Debug>(result: Result<T, EventStoreError>) {
    match result {
        Err(EventStoreError::Corrupted(_)) => {}
        other => panic!("expected Corrupted error, was {other:?}"),
    }
}

fn build_entry(seq: u64, headers: Headers, ts_init: u64) -> EventStoreEntry {
    let topic: Topic = "exec.command.SubmitOrder".into();
    let payload_type = Ustr::from("SubmitOrder");
    let payload = Bytes::from_static(b"\x01\x02\x03\x04");
    let ts_publish = UnixNanos::from(ts_init + 1);
    let ts_init = UnixNanos::from(ts_init);
    let hash = compute_entry_hash(
        seq,
        ts_init,
        ts_publish,
        topic.as_ref(),
        payload_type.as_str(),
        &payload,
        &headers,
    );

    EventStoreEntry::new(
        hash,
        seq,
        headers,
        topic,
        payload_type,
        payload,
        ts_init,
        ts_publish,
    )
}

#[rstest]
fn open_rejects_store_without_format_marker() {
    let tmp = TempDir::new().expect("tempdir");
    let path = raw_run_path(tmp.path(), "run-old-format");
    create_pre_codec_run_file(&path);

    let mut backend = RedbBackend::new(tmp.path());
    assert_corrupted_regenerated(backend.open_run(manifest("run-old-format")));
    assert_corrupted_regenerated(RedbBackend::open_sealed_file(&path));
}

#[rstest]
fn open_rejects_store_with_future_format_marker() {
    let tmp = TempDir::new().expect("tempdir");
    let path = raw_run_path(tmp.path(), "run-future-format");
    create_future_format_run_file(&path);

    let mut backend = RedbBackend::new(tmp.path());
    assert_corrupted(backend.open_run(manifest("run-future-format")));
    assert_corrupted(RedbBackend::open_sealed_file(&path));
}

#[rstest]
fn list_runs_rejects_store_without_format_marker() {
    let tmp = TempDir::new().expect("tempdir");
    let path = raw_run_path(tmp.path(), "run-old-format");
    create_pre_codec_run_file(&path);

    assert_corrupted_regenerated(RedbBackend::list_runs(tmp.path(), INSTANCE_ID));
}

#[rstest]
fn list_runs_rejects_store_with_future_format_marker() {
    let tmp = TempDir::new().expect("tempdir");
    let path = raw_run_path(tmp.path(), "run-future-format");
    create_future_format_run_file(&path);

    assert_corrupted(RedbBackend::list_runs(tmp.path(), INSTANCE_ID));
}

#[rstest]
fn list_runs_rejects_unsupported_store_even_with_healthy_run() {
    let tmp = TempDir::new().expect("tempdir");
    let mut backend = RedbBackend::new(tmp.path());
    backend.open_run(manifest("run-good")).expect("open run");
    backend.seal(RunStatus::Ended).expect("seal");
    drop(backend);

    let path = raw_run_path(tmp.path(), "run-old-format");
    create_pre_codec_run_file(&path);

    assert_corrupted_regenerated(RedbBackend::list_runs(tmp.path(), INSTANCE_ID));
}

fn append_with(seq: u64, ts_init: u64, index_keys: Vec<IndexKey>) -> AppendEntry {
    AppendEntry::new(build_entry(seq, Headers::empty(), ts_init), index_keys)
}

fn fresh_backend() -> (TempDir, RedbBackend) {
    let tmp = TempDir::new().expect("tempdir");
    let backend = RedbBackend::new(tmp.path());
    (tmp, backend)
}

fn open_backend() -> (TempDir, RedbBackend) {
    let (tmp, mut backend) = fresh_backend();
    backend
        .open_run(manifest("1700000000-aaaa1111"))
        .expect("open run");
    (tmp, backend)
}

#[rstest]
fn manifest_errors_when_no_run_open() {
    let (_tmp, backend) = fresh_backend();

    match backend.manifest() {
        Err(EventStoreError::Backend(msg)) => {
            assert!(msg.contains("no run open"), "msg was: {msg}");
        }
        other => panic!("expected Backend, was {other:?}"),
    }

    match backend.high_watermark() {
        Err(EventStoreError::Backend(msg)) => {
            assert!(msg.contains("no run open"), "msg was: {msg}");
        }
        other => panic!("expected Backend, was {other:?}"),
    }
}

#[rstest]
#[case::append_batch("append_batch")]
#[case::scan_range("scan_range")]
#[case::scan_seq("scan_seq")]
#[case::lookup("lookup")]
#[case::record_snapshot_anchor("record_snapshot_anchor")]
#[case::latest_snapshot_anchor("latest_snapshot_anchor")]
#[case::seal("seal")]
fn methods_error_when_no_run_open(#[case] op: &str) {
    let (_tmp, mut backend) = fresh_backend();
    let err = match op {
        "append_batch" => backend.append_batch(&[]).unwrap_err(),
        "scan_range" => backend
            .scan_range(1, 1, ScanDirection::Forward)
            .unwrap_err(),
        "scan_seq" => backend.scan_seq(1).unwrap_err(),
        "lookup" => backend.lookup(IndexKind::ClientOrderId, "k").unwrap_err(),
        "record_snapshot_anchor" => backend
            .record_snapshot_anchor(SnapshotAnchor::new(0, "blob", "hash"))
            .unwrap_err(),
        "latest_snapshot_anchor" => backend.latest_snapshot_anchor().unwrap_err(),
        "seal" => backend.seal(RunStatus::Ended).unwrap_err(),
        _ => unreachable!(),
    };

    match err {
        EventStoreError::Backend(msg) => {
            assert!(msg.contains("no run open"), "msg was: {msg}");
        }
        other => panic!("expected Backend, was {other:?}"),
    }
}

#[rstest]
fn open_run_creates_file_at_expected_path() {
    let (tmp, mut backend) = fresh_backend();
    backend
        .open_run(manifest("1700000000-aaaa1111"))
        .expect("open run");

    let expected = tmp
        .path()
        .join(INSTANCE_ID)
        .join("1700000000-aaaa1111.redb");
    assert!(
        expected.exists(),
        "expected redb file at {}",
        expected.display()
    );
    assert_eq!(backend.current_path().expect("path"), expected.as_path());
}

#[rstest]
fn open_run_normalizes_status_and_zeroes_progress() {
    let (_tmp, backend) = open_backend();
    let m = backend.manifest().expect("manifest");

    assert_eq!(m.status, RunStatus::Running);
    assert_eq!(m.high_watermark, 0);
    assert!(m.end_ts_init.is_none());
    assert_eq!(backend.high_watermark().expect("hwm"), 0);
}

#[rstest]
fn append_advances_high_watermark() {
    let (_tmp, mut backend) = open_backend();
    let batch = vec![
        append_with(1, 10, Vec::new()),
        append_with(2, 11, Vec::new()),
        append_with(3, 12, Vec::new()),
    ];

    let hwm = backend.append_batch(&batch).expect("append");

    assert_eq!(hwm, 3);
    assert_eq!(backend.high_watermark().expect("hwm"), 3);
    assert_eq!(backend.manifest().expect("m").high_watermark, 3);
}

#[rstest]
fn append_rejects_first_seq_not_at_watermark_plus_one() {
    let (_tmp, mut backend) = open_backend();
    let batch = vec![append_with(2, 10, Vec::new())];

    let err = backend.append_batch(&batch).expect_err("must reject");

    assert!(matches!(
        err,
        EventStoreError::OutOfOrder {
            high_watermark: 0,
            seq: 2,
        }
    ));
}

#[rstest]
fn append_rejects_within_batch_seq_gap() {
    let (_tmp, mut backend) = open_backend();
    let batch = vec![
        append_with(1, 10, Vec::new()),
        append_with(3, 11, Vec::new()),
    ];

    let err = backend.append_batch(&batch).expect_err("must reject");

    // Atomically rejected: durable hwm is still 0, not the within-batch cursor.
    assert!(matches!(
        err,
        EventStoreError::OutOfOrder {
            high_watermark: 0,
            seq: 3,
        }
    ));
    assert_eq!(backend.high_watermark().expect("hwm"), 0);
    // Failed batch must not have partially landed on disk either.
    assert!(backend.scan_seq(1).expect("scan").is_none());
}

#[rstest]
fn append_after_seal_returns_closed() {
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[append_with(1, 10, Vec::new())])
        .expect("append");
    backend.seal(RunStatus::Ended).expect("seal");

    let err = backend
        .append_batch(&[append_with(2, 11, Vec::new())])
        .expect_err("must reject");

    assert!(matches!(err, EventStoreError::Closed));
}

#[rstest]
fn empty_batch_is_a_noop() {
    let (_tmp, mut backend) = open_backend();
    let hwm = backend.append_batch(&[]).expect("append");

    assert_eq!(hwm, 0);
    assert_eq!(backend.high_watermark().expect("hwm"), 0);
}

#[rstest]
fn snapshot_anchor_is_none_until_recorded() {
    let (_tmp, backend) = open_backend();

    assert!(
        backend
            .latest_snapshot_anchor()
            .expect("latest anchor")
            .is_none()
    );
}

#[rstest]
fn snapshot_anchor_round_trips_and_persists_for_sealed_reader() {
    let (tmp, mut backend) = open_backend();
    backend
        .append_batch(&[
            append_with(1, 10, Vec::new()),
            append_with(2, 11, Vec::new()),
        ])
        .expect("append");
    let anchor = SnapshotAnchor::new(2, "cache://snapshots/run-1/2", "blake3:abc");

    backend
        .record_snapshot_anchor(anchor.clone())
        .expect("record anchor");
    assert_eq!(
        backend.latest_snapshot_anchor().expect("latest anchor"),
        Some(anchor.clone()),
    );

    backend.seal(RunStatus::Ended).expect("seal");
    drop(backend);

    let reader = RedbBackend::open_sealed(tmp.path(), INSTANCE_ID, "1700000000-aaaa1111")
        .expect("open sealed");
    assert_eq!(
        reader.latest_snapshot_anchor().expect("latest anchor"),
        Some(anchor),
    );
}

#[rstest]
fn snapshot_anchor_rejects_watermark_past_durable_hwm() {
    let (_tmp, mut backend) = open_backend();

    let err = backend
        .record_snapshot_anchor(SnapshotAnchor::new(1, "blob", "hash"))
        .expect_err("must reject");

    match err {
        EventStoreError::Backend(msg) => {
            assert!(
                msg.contains("exceeds durable high_watermark"),
                "msg was: {msg}",
            );
        }
        other => panic!("expected Backend, was {other:?}"),
    }
}

#[rstest]
fn snapshot_anchor_rejects_backward_move() {
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[
            append_with(1, 10, Vec::new()),
            append_with(2, 11, Vec::new()),
        ])
        .expect("append");
    backend
        .record_snapshot_anchor(SnapshotAnchor::new(2, "latest", "hash-latest"))
        .expect("record latest");

    let err = backend
        .record_snapshot_anchor(SnapshotAnchor::new(1, "older", "hash-older"))
        .expect_err("must reject");

    match err {
        EventStoreError::Backend(msg) => {
            assert!(msg.contains("older than latest anchor"), "msg was: {msg}",);
        }
        other => panic!("expected Backend, was {other:?}"),
    }
}

#[rstest]
fn snapshot_anchor_after_seal_returns_closed() {
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[append_with(1, 10, Vec::new())])
        .expect("append");
    backend.seal(RunStatus::Ended).expect("seal");

    let err = backend
        .record_snapshot_anchor(SnapshotAnchor::new(1, "blob", "hash"))
        .expect_err("must reject");

    assert!(matches!(err, EventStoreError::Closed));
}

#[rstest]
fn latest_snapshot_anchor_returns_corrupted_when_anchor_bytes_are_garbled() {
    let run_id = "run-anchor-decode";
    let tmp = TempDir::new().expect("tempdir");
    let path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest(run_id)).expect("open run");
        backend
            .append_batch(&[append_with(1, 10, Vec::new())])
            .expect("append");
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(1, "blob", "hash"))
            .expect("record anchor");
        backend.seal(RunStatus::Ended).expect("seal");
        backend.current_path().expect("path").to_path_buf()
    };

    {
        let snapshot_anchor: redb::TableDefinition<&str, &[u8]> =
            redb::TableDefinition::new("snapshot_anchor");
        let db = redb::Database::create(&path).expect("open redb");
        let txn = db.begin_write().expect("begin write");
        {
            let mut table = txn.open_table(snapshot_anchor).expect("open table");
            table
                .insert("latest", b"\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF".as_slice())
                .expect("overwrite latest snapshot anchor");
        }
        txn.commit().expect("commit overwrite");
    }

    let reader = RedbBackend::open_sealed(tmp.path(), INSTANCE_ID, run_id).expect("open sealed");
    let err = reader
        .latest_snapshot_anchor()
        .expect_err("must flag corruption");

    match err {
        EventStoreError::Corrupted(msg) => {
            assert!(msg.contains("decode snapshot anchor"), "msg was: {msg}");
        }
        other => panic!("expected Corrupted, was {other:?}"),
    }
}

#[rstest]
fn scan_seq_returns_committed_entry() {
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[
            append_with(1, 10, Vec::new()),
            append_with(2, 11, Vec::new()),
        ])
        .expect("append");

    let entry = backend.scan_seq(2).expect("scan").expect("present");

    assert_eq!(entry.seq, 2);
    assert_eq!(entry.ts_init, UnixNanos::from(11));
}

#[rstest]
fn scan_seq_returns_none_outside_watermark() {
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[append_with(1, 10, Vec::new())])
        .expect("append");

    assert!(backend.scan_seq(0).expect("scan").is_none());
    assert!(backend.scan_seq(2).expect("scan").is_none());
}

#[rstest]
#[case::forward_full(1, 3, ScanDirection::Forward, vec![1, 2, 3])]
#[case::reverse_full(1, 3, ScanDirection::Reverse, vec![3, 2, 1])]
#[case::forward_window(2, 3, ScanDirection::Forward, vec![2, 3])]
#[case::reverse_window(2, 3, ScanDirection::Reverse, vec![3, 2])]
#[case::clipped_to_watermark(2, 99, ScanDirection::Forward, vec![2, 3])]
#[case::reverse_clipped(2, 99, ScanDirection::Reverse, vec![3, 2])]
#[case::empty_inverted(3, 1, ScanDirection::Forward, vec![])]
#[case::empty_zero(0, 0, ScanDirection::Forward, vec![])]
fn scan_range_yields_expected_seqs(
    #[case] from: u64,
    #[case] to: u64,
    #[case] direction: ScanDirection,
    #[case] expected: Vec<u64>,
) {
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[
            append_with(1, 10, Vec::new()),
            append_with(2, 11, Vec::new()),
            append_with(3, 12, Vec::new()),
        ])
        .expect("append");

    let seqs: Vec<u64> = backend
        .scan_range(from, to, direction)
        .expect("scan")
        .into_iter()
        .map(|e| e.seq)
        .collect();

    assert_eq!(seqs, expected);
}

#[rstest]
fn lookup_records_first_occurrence_per_kind() {
    let (_tmp, mut backend) = open_backend();
    let cl_ord = "O-1".to_string();
    let venue = "V-1".to_string();
    backend
        .append_batch(&[
            AppendEntry::new(
                build_entry(1, Headers::empty(), 10),
                vec![
                    IndexKey::new(IndexKind::ClientOrderId, cl_ord.clone()),
                    IndexKey::new(IndexKind::VenueOrderId, venue.clone()),
                ],
            ),
            AppendEntry::new(
                build_entry(2, Headers::empty(), 11),
                vec![
                    IndexKey::new(IndexKind::ClientOrderId, cl_ord.clone()),
                    IndexKey::new(IndexKind::VenueOrderId, venue.clone()),
                ],
            ),
        ])
        .expect("append");

    assert_eq!(
        backend
            .lookup(IndexKind::ClientOrderId, &cl_ord)
            .expect("lookup"),
        Some(1),
    );
    assert_eq!(
        backend
            .lookup(IndexKind::VenueOrderId, &venue)
            .expect("lookup"),
        Some(1),
    );
    assert!(
        backend
            .lookup(IndexKind::ClientOrderId, "missing")
            .expect("lookup")
            .is_none(),
    );
}

#[rstest]
fn within_entry_duplicate_keys_resolve_to_first_seq() {
    let (_tmp, mut backend) = open_backend();
    let key = "O-1".to_string();
    backend
        .append_batch(&[
            AppendEntry::new(
                build_entry(1, Headers::empty(), 10),
                vec![
                    IndexKey::new(IndexKind::ClientOrderId, key.clone()),
                    IndexKey::new(IndexKind::ClientOrderId, key.clone()),
                ],
            ),
            AppendEntry::new(
                build_entry(2, Headers::empty(), 11),
                vec![IndexKey::new(IndexKind::ClientOrderId, key.clone())],
            ),
        ])
        .expect("append");

    assert_eq!(
        backend
            .lookup(IndexKind::ClientOrderId, &key)
            .expect("lookup"),
        Some(1),
    );
}

#[rstest]
fn lookup_isolates_keys_by_kind() {
    let (_tmp, mut backend) = open_backend();
    let key = "shared".to_string();
    backend
        .append_batch(&[AppendEntry::new(
            build_entry(1, Headers::empty(), 10),
            vec![IndexKey::new(IndexKind::ClientOrderId, key.clone())],
        )])
        .expect("append");

    assert_eq!(
        backend
            .lookup(IndexKind::ClientOrderId, &key)
            .expect("lookup"),
        Some(1),
    );
    assert!(
        backend
            .lookup(IndexKind::VenueOrderId, &key)
            .expect("lookup")
            .is_none(),
    );
}

#[rstest]
#[case::ended(RunStatus::Ended)]
#[case::crashed_recovered(RunStatus::CrashedRecovered)]
#[case::quarantined(RunStatus::Quarantined)]
fn seal_stamps_end_ts_and_blocks_re_seal(#[case] status: RunStatus) {
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[
            append_with(1, 10, Vec::new()),
            append_with(2, 25, Vec::new()),
            append_with(3, 17, Vec::new()),
        ])
        .expect("append");

    backend.seal(status).expect("seal");

    let m = backend.manifest().expect("manifest");
    assert_eq!(m.status, status);
    assert_eq!(m.high_watermark, 3);
    assert_eq!(m.end_ts_init, Some(UnixNanos::from(25)));

    let err = backend.seal(RunStatus::Ended).expect_err("re-seal");
    assert!(matches!(err, EventStoreError::Closed));
}

#[rstest]
fn seal_rejects_running_status() {
    let (_tmp, mut backend) = open_backend();
    let err = backend.seal(RunStatus::Running).expect_err("must reject");

    match err {
        EventStoreError::Backend(msg) => {
            assert!(msg.contains("Running"), "msg was: {msg}");
        }
        other => panic!("expected Backend, was {other:?}"),
    }
    assert!(!backend.manifest().expect("manifest").is_sealed());
    backend
        .append_batch(&[append_with(1, 10, Vec::new())])
        .expect("append");
}

#[rstest]
fn seal_with_no_entries_leaves_end_ts_unset() {
    let (_tmp, mut backend) = open_backend();
    backend.seal(RunStatus::Ended).expect("seal");

    let m = backend.manifest().expect("manifest");
    assert_eq!(m.status, RunStatus::Ended);
    assert!(m.end_ts_init.is_none());
    assert_eq!(m.high_watermark, 0);
}

#[rstest]
fn reopening_running_run_returns_crashed_predecessor_in_same_backend() {
    let (_tmp, mut backend) = fresh_backend();
    backend.open_run(manifest("run-1")).expect("open 1");
    backend
        .append_batch(&[append_with(1, 10, Vec::new())])
        .expect("append");

    let err = backend.open_run(manifest("run-2")).expect_err("must flag");
    assert!(matches!(err, EventStoreError::CrashedPredecessor));

    assert!(
        backend.scan_seq(1).expect("scan").is_some(),
        "predecessor entry must survive failed open_run",
    );

    backend.seal(RunStatus::CrashedRecovered).expect("seal");
    backend.open_run(manifest("run-2")).expect("open 2");
    assert_eq!(
        backend.manifest().expect("manifest").run_id,
        "run-2".to_string(),
    );
    assert_eq!(backend.high_watermark().expect("hwm"), 0);
}

#[rstest]
fn reopening_after_clean_seal_succeeds() {
    let (_tmp, mut backend) = fresh_backend();
    backend.open_run(manifest("run-1")).expect("open 1");
    backend.seal(RunStatus::Ended).expect("seal");

    backend.open_run(manifest("run-2")).expect("open 2");
    assert_eq!(
        backend.manifest().expect("manifest").run_id,
        "run-2".to_string(),
    );
}

#[rstest]
fn cross_backend_crash_recovery_replays_progress() {
    // Simulates the cross-process crash path: backend writes entries, drops without
    // sealing, a new backend instance opens the same run id and surfaces it as a
    // crashed predecessor with the durable high-watermark and max ts_init recovered
    // from the redb file.
    let tmp = TempDir::new().expect("tempdir");
    {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("run-1")).expect("open 1");
        backend
            .append_batch(&[
                append_with(1, 10, Vec::new()),
                append_with(2, 25, Vec::new()),
                append_with(3, 17, Vec::new()),
            ])
            .expect("append");
        // Backend dropped here without sealing.
    }

    {
        let mut recovered = RedbBackend::new(tmp.path());
        let err = recovered
            .open_run(manifest("run-1"))
            .expect_err("must flag crashed predecessor");
        assert!(matches!(err, EventStoreError::CrashedPredecessor));

        assert_eq!(recovered.high_watermark().expect("hwm"), 3);
        let pre_seal = recovered.manifest().expect("manifest");
        assert_eq!(pre_seal.status, RunStatus::Running);
        assert_eq!(pre_seal.high_watermark, 3);

        recovered.seal(RunStatus::CrashedRecovered).expect("seal");
        let sealed = recovered.manifest().expect("manifest");
        assert_eq!(sealed.status, RunStatus::CrashedRecovered);
        assert_eq!(sealed.high_watermark, 3);
        assert_eq!(sealed.end_ts_init, Some(UnixNanos::from(25)));
        // recovered drops here, releasing the redb file lock so the next backend
        // can open the same path without DatabaseAlreadyOpen.
    }

    // After sealing, a brand new backend opening the same file sees a sealed manifest
    // and rejects the open with a Backend error rather than CrashedPredecessor.
    let mut after = RedbBackend::new(tmp.path());
    let err = after.open_run(manifest("run-1")).expect_err("must reject");

    match err {
        EventStoreError::Backend(msg) => {
            assert!(msg.contains("already sealed"), "msg was: {msg}");
            assert!(msg.contains("run-1.redb"), "msg was: {msg}");
        }
        other => panic!("expected Backend, was {other:?}"),
    }
}

#[rstest]
fn cross_backend_seal_persists_to_disk() {
    let tmp = TempDir::new().expect("tempdir");
    {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("run-1")).expect("open 1");
        backend
            .append_batch(&[append_with(1, 10, Vec::new())])
            .expect("append");
        backend.seal(RunStatus::Ended).expect("seal");
    }

    // Open a second backend instance with a fresh run id; the prior file remains on
    // disk, but the new run gets its own .redb file.
    let mut backend = RedbBackend::new(tmp.path());
    backend.open_run(manifest("run-2")).expect("open 2");
    assert_eq!(backend.high_watermark().expect("hwm"), 0);

    let prior = tmp.path().join(INSTANCE_ID).join("run-1.redb");
    assert!(prior.exists(), "sealed predecessor file must persist");
}

#[rstest]
fn scan_recomputes_hash_and_quarantines_on_mismatch() {
    // Trust the writer: the entry's `entry_hash` field is what gets stored. By
    // tampering with the payload before append, the stored hash no longer matches the
    // recomputed hash, and scan must surface HashMismatch rather than the corrupted
    // row.
    let (_tmp, mut backend) = open_backend();
    let mut tampered = build_entry(1, Headers::empty(), 10);
    tampered.payload = Bytes::from_static(b"\xFF\xFF");
    backend
        .append_batch(&[AppendEntry::without_indices(tampered)])
        .expect("append");

    assert!(matches!(
        backend.scan_seq(1),
        Err(EventStoreError::HashMismatch { seq: 1 }),
    ));
    assert!(matches!(
        backend.scan_range(1, 1, ScanDirection::Forward),
        Err(EventStoreError::HashMismatch { seq: 1 }),
    ));
}

#[rstest]
fn scan_seq_returns_gap_for_missing_in_watermark_row() {
    // Manufacture corruption: append three entries, drop the backend without sealing,
    // then open the redb file directly and remove seq=2 so the entries table has a
    // hole inside the durable watermark. Reopening via the backend surfaces the run
    // as a crashed predecessor (high_watermark recovered from `last()`), and any read
    // of seq=2 must report a Gap rather than silently returning None.
    let tmp = TempDir::new().expect("tempdir");
    let path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("run-gap")).expect("open run");
        backend
            .append_batch(&[
                append_with(1, 10, Vec::new()),
                append_with(2, 11, Vec::new()),
                append_with(3, 12, Vec::new()),
            ])
            .expect("append");
        backend.current_path().expect("path").to_path_buf()
    };

    {
        let entries: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("entries");
        let db = redb::Database::create(&path).expect("open redb");
        let txn = db.begin_write().expect("begin write");
        {
            let mut table = txn.open_table(entries).expect("open table");
            table.remove(2_u64).expect("remove seq 2");
        }
        txn.commit().expect("commit removal");
    }

    let mut recovered = RedbBackend::new(tmp.path());
    let err = recovered
        .open_run(manifest("run-gap"))
        .expect_err("must flag crashed predecessor");
    assert!(matches!(err, EventStoreError::CrashedPredecessor));

    // high_watermark recovered from redb's `last()` is still 3 even though seq=2 is gone.
    assert_eq!(recovered.high_watermark().expect("hwm"), 3);

    match recovered.scan_seq(2) {
        Err(EventStoreError::Gap {
            prev: 1,
            next: 3,
            missing: 2,
        }) => {}
        other => panic!("expected Gap{{prev:1,next:3,missing:2}}, was {other:?}"),
    }

    match recovered.scan_range(1, 3, ScanDirection::Forward) {
        Err(EventStoreError::Gap {
            prev: 1,
            next: 3,
            missing: 2,
        }) => {}
        other => panic!("expected Gap{{prev:1,next:3,missing:2}}, was {other:?}"),
    }
}

#[rstest]
fn list_runs_breaks_start_time_ties_by_run_id() {
    // Every `RunManifest` returned by `manifest` has start_ts_init = 0, so the listing must
    // fall back to the run id rather than `read_dir` order.
    let tmp = TempDir::new().expect("tempdir");

    for run_id in ["run-b", "run-a"] {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest(run_id)).expect("open run");
        backend.seal(RunStatus::Ended).expect("seal");
    }

    let manifests = RedbBackend::list_runs(tmp.path(), INSTANCE_ID).expect("list runs");
    let run_ids: Vec<String> = manifests.into_iter().map(|m| m.run_id).collect();

    assert_eq!(run_ids, vec!["run-a".to_string(), "run-b".to_string()]);
}

#[rstest]
fn scan_surfaces_seq_mismatch_when_rows_are_swapped_between_keys() {
    // Manufacture tampering: swap the stored values under keys 1 and 2 directly in
    // redb. Each row still hashes correctly (the hash covers the embedded seq), so
    // only the key cross-check can refuse the read.
    let tmp = TempDir::new().expect("tempdir");
    let path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend
            .open_run(manifest("run-seq-swap"))
            .expect("open run");
        backend
            .append_batch(&[
                append_with(1, 10, Vec::new()),
                append_with(2, 11, Vec::new()),
            ])
            .expect("append");
        backend.current_path().expect("path").to_path_buf()
    };

    {
        let entries: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("entries");
        let db = redb::Database::create(&path).expect("open redb");
        let txn = db.begin_write().expect("begin write");
        {
            let mut table = txn.open_table(entries).expect("open table");
            let bytes_1 = table
                .remove(1_u64)
                .expect("remove seq 1")
                .expect("seq 1 present")
                .value()
                .to_vec();
            let bytes_2 = table
                .remove(2_u64)
                .expect("remove seq 2")
                .expect("seq 2 present")
                .value()
                .to_vec();
            table
                .insert(1_u64, bytes_2.as_slice())
                .expect("insert under key 1");
            table
                .insert(2_u64, bytes_1.as_slice())
                .expect("insert under key 2");
        }
        txn.commit().expect("commit swap");
    }

    let mut recovered = RedbBackend::new(tmp.path());
    let err = recovered
        .open_run(manifest("run-seq-swap"))
        .expect_err("must flag crashed predecessor");
    assert!(matches!(err, EventStoreError::CrashedPredecessor));

    assert!(matches!(
        recovered.scan_seq(1),
        Err(EventStoreError::SeqMismatch {
            table_key: 1,
            embedded_seq: 2,
        }),
    ),);
    assert!(matches!(
        recovered.scan_range(1, 2, ScanDirection::Forward),
        Err(EventStoreError::SeqMismatch {
            table_key: 1,
            embedded_seq: 2,
        }),
    ),);
    assert!(matches!(
        recovered.scan_seq(2),
        Err(EventStoreError::SeqMismatch {
            table_key: 2,
            embedded_seq: 1,
        }),
    ),);
}

#[rstest]
fn scan_range_reports_gap_at_tail_when_iter_ends_early() {
    // Tail gap branch: the iterator runs out of rows before reaching `hi`, but
    // `high_watermark` is still high because rows exist *beyond* the requested
    // window. To trigger this, append seqs 1..=5, remove 3 and 4 (keep 5 so
    // last() still returns 5), then scan [1, 4]: redb yields {1, 2}, then the
    // iter ends at expected=3 with hi=4 still unmet.
    let tmp = TempDir::new().expect("tempdir");
    let path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend
            .open_run(manifest("run-tail-gap"))
            .expect("open run");
        backend
            .append_batch(&[
                append_with(1, 10, Vec::new()),
                append_with(2, 11, Vec::new()),
                append_with(3, 12, Vec::new()),
                append_with(4, 13, Vec::new()),
                append_with(5, 14, Vec::new()),
            ])
            .expect("append");
        backend.current_path().expect("path").to_path_buf()
    };

    {
        let entries: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("entries");
        let db = redb::Database::create(&path).expect("open redb");
        let txn = db.begin_write().expect("begin write");
        {
            let mut table = txn.open_table(entries).expect("open table");
            table.remove(3_u64).expect("remove seq 3");
            table.remove(4_u64).expect("remove seq 4");
        }
        txn.commit().expect("commit removal");
    }

    let mut recovered = RedbBackend::new(tmp.path());
    let err = recovered
        .open_run(manifest("run-tail-gap"))
        .expect_err("must flag crashed predecessor");
    assert!(matches!(err, EventStoreError::CrashedPredecessor));

    // last() = 5, so the recovered high_watermark stays at 5 even though the
    // middle rows are gone.
    assert_eq!(recovered.high_watermark().expect("hwm"), 5);

    match recovered.scan_range(1, 4, ScanDirection::Forward) {
        Err(EventStoreError::Gap {
            prev: 2,
            next: 5,
            missing: 3,
        }) => {}
        other => panic!("expected Gap{{prev:2,next:5,missing:3}}, was {other:?}"),
    }
}

#[rstest]
fn append_extracts_no_indices_when_keys_empty() {
    let (_tmp, mut backend) = open_backend();
    let headers = Headers {
        correlation_id: Some(UUID4::new()),
        ..Headers::empty()
    };
    backend
        .append_batch(&[AppendEntry::without_indices(build_entry(1, headers, 10))])
        .expect("append");

    assert!(
        backend
            .lookup(IndexKind::ClientOrderId, "any")
            .expect("lookup")
            .is_none(),
    );
}

#[rstest]
fn parity_with_memory_backend_for_indices() {
    // Sanity check that the redb backend's index visibility matches the memory backend
    // for the same input: guards against a silent storage divergence (e.g. lookup
    // returning a stringly-similar but non-identical match).
    let (_tmp, mut redb) = open_backend();
    let mut memory = MemoryBackend::new();
    memory
        .open_run(manifest("1700000000-aaaa1111"))
        .expect("memory open");

    let cl_ord = "O-1".to_string();
    let venue = "V-1".to_string();
    let key_set = vec![
        IndexKey::new(IndexKind::ClientOrderId, cl_ord.clone()),
        IndexKey::new(IndexKind::VenueOrderId, venue.clone()),
    ];

    let batch = vec![AppendEntry::new(
        build_entry(1, Headers::empty(), 10),
        key_set,
    )];
    redb.append_batch(&batch).expect("redb append");
    memory.append_batch(&batch).expect("memory append");

    for kind in [IndexKind::ClientOrderId, IndexKind::VenueOrderId] {
        let key = match kind {
            IndexKind::ClientOrderId => &cl_ord,
            IndexKind::VenueOrderId => &venue,
        };
        assert_eq!(
            redb.lookup(kind, key).expect("redb lookup"),
            memory.lookup(kind, key).expect("memory lookup"),
            "mismatch for kind {kind:?}",
        );
    }
}

#[rstest]
fn scan_returns_corrupted_when_entry_bytes_are_garbled() {
    // Garbled codec payload at a known seq must surface as Corrupted, not Backend
    // or Gap. Drives the decode->Corrupted classification on both scan paths.
    let tmp = TempDir::new().expect("tempdir");
    let path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("run-decode")).expect("open run");
        backend
            .append_batch(&[
                append_with(1, 10, Vec::new()),
                append_with(2, 11, Vec::new()),
                append_with(3, 12, Vec::new()),
            ])
            .expect("append");
        backend.current_path().expect("path").to_path_buf()
    };

    {
        let entries: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("entries");
        let db = redb::Database::create(&path).expect("open redb");
        let txn = db.begin_write().expect("begin write");
        {
            let mut table = txn.open_table(entries).expect("open table");
            // Replace seq=2's bytes with something that is not a valid codec envelope.
            table
                .insert(2_u64, b"\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF".as_slice())
                .expect("overwrite seq 2");
        }
        txn.commit().expect("commit overwrite");
    }

    let mut recovered = RedbBackend::new(tmp.path());
    let err = recovered
        .open_run(manifest("run-decode"))
        .expect_err("must flag crashed predecessor");
    // A malformed row must not make the run unopenable: open_run recovers progress
    // leniently and surfaces the crashed-predecessor handshake; the corruption itself
    // classifies as Corrupted on the scan paths, where the recovery sweep keys
    // quarantine off it.
    assert!(
        matches!(err, EventStoreError::CrashedPredecessor),
        "err was: {err:?}",
    );

    match recovered.scan_seq(2).expect_err("scan_seq must reject") {
        EventStoreError::Corrupted(msg) => {
            assert!(msg.contains("decode entry seq=2"), "msg was: {msg}");
        }
        other => panic!("expected Corrupted, was {other:?}"),
    }

    match recovered
        .scan_range(1, 3, ScanDirection::Forward)
        .expect_err("scan_range must reject")
    {
        EventStoreError::Corrupted(msg) => {
            assert!(msg.contains("decode entry seq=2"), "msg was: {msg}");
        }
        other => panic!("expected Corrupted, was {other:?}"),
    }
}

#[rstest]
fn open_run_returns_corrupted_when_manifest_key_missing() {
    // Manifest table present but the "current" key has been cleared. open_run
    // must surface this as Corrupted (the run file existed, so the missing key
    // is structural damage), not as a fresh-run open or a Backend error.
    let tmp = TempDir::new().expect("tempdir");
    let path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("run-no-mk")).expect("open run");
        backend.current_path().expect("path").to_path_buf()
    };

    {
        let manifest_table: redb::TableDefinition<&str, &[u8]> =
            redb::TableDefinition::new("manifest");
        let db = redb::Database::create(&path).expect("open redb");
        let txn = db.begin_write().expect("begin write");
        {
            let mut table = txn.open_table(manifest_table).expect("open table");
            table.remove("current").expect("remove current key");
        }
        txn.commit().expect("commit removal");
    }

    let mut recovered = RedbBackend::new(tmp.path());
    let err = recovered
        .open_run(manifest("run-no-mk"))
        .expect_err("must flag corruption");

    match err {
        EventStoreError::Corrupted(msg) => {
            assert!(msg.contains("missing manifest"), "msg was: {msg}");
        }
        other => panic!("expected Corrupted, was {other:?}"),
    }
}

#[rstest]
fn open_run_returns_corrupted_for_table_type_mismatch() {
    // Hand-built file where the "manifest" table exists with the wrong value
    // type (`u64` instead of `&[u8]`). redb returns TableTypeMismatch on the
    // first read; our map_table_err must classify it as Corrupted, not Backend.
    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path().join(INSTANCE_ID);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("run-typemismatch.redb");

    {
        let manifest_wrong: redb::TableDefinition<&str, u64> =
            redb::TableDefinition::new("manifest");
        let store_format: redb::TableDefinition<&str, u32> =
            redb::TableDefinition::new("store_format");
        let db = redb::Database::create(&path).expect("create redb");
        let txn = db.begin_write().expect("begin write");
        {
            let mut format_table = txn.open_table(store_format).expect("open store format");
            format_table.insert("codec", 1_u32).expect("insert format");
            let mut table = txn.open_table(manifest_wrong).expect("open table");
            table.insert("current", 42_u64).expect("insert");
        }
        txn.commit().expect("commit");
    }

    let mut backend = RedbBackend::new(tmp.path());
    let err = backend
        .open_run(manifest("run-typemismatch"))
        .expect_err("must flag corruption");

    match err {
        EventStoreError::Corrupted(_) => {}
        other => panic!("expected Corrupted from TableTypeMismatch, was {other:?}"),
    }
}

fn build_payload_entry(seq: u64, ts_init: u64, payload: &[u8]) -> EventStoreEntry {
    let topic: Topic = "prop.topic".into();
    let payload_type = Ustr::from("PropPayload");
    let payload_bytes = Bytes::copy_from_slice(payload);
    let headers = Headers::empty();
    let ts_init = UnixNanos::from(ts_init);
    let ts_publish = UnixNanos::from(ts_init.as_u64().saturating_add(1));
    let hash = compute_entry_hash(
        seq,
        ts_init,
        ts_publish,
        topic.as_ref(),
        payload_type.as_str(),
        &payload_bytes,
        &headers,
    );

    EventStoreEntry::new(
        hash,
        seq,
        headers,
        topic,
        payload_type,
        payload_bytes,
        ts_init,
        ts_publish,
    )
}

#[derive(Clone, Debug)]
enum GeneratedReplayAction {
    Account { balance: u32 },
    Order { stage: u8 },
}

#[derive(Debug, PartialEq)]
struct ObservedCacheState {
    account_events: Vec<AccountState>,
    orders: Vec<ObservedOrder>,
    positions: Vec<ObservedPosition>,
}

#[derive(Debug, PartialEq)]
struct ObservedOrder {
    client_order_id: ClientOrderId,
    status: OrderStatus,
    event_count: usize,
    last_event: OrderEventAny,
    position_id: Option<PositionId>,
}

#[derive(Debug, PartialEq)]
struct ObservedPosition {
    position_id: PositionId,
    event_count: usize,
    trade_ids: Vec<TradeId>,
    commissions: Vec<Money>,
    last_event: Option<OrderFilled>,
}

fn generated_replay_actions() -> impl Strategy<Value = Vec<GeneratedReplayAction>> {
    (
        1_u32..1_000_000,
        proptest::collection::vec(
            prop_oneof![
                (1_u32..1_000_000).prop_map(|balance| GeneratedReplayAction::Account { balance }),
                (1_u8..=4).prop_map(|stage| GeneratedReplayAction::Order { stage }),
            ],
            0..8,
        ),
    )
        .prop_map(|(balance, mut tail)| {
            let mut actions = vec![
                GeneratedReplayAction::Account { balance },
                // The three forced fills share a position. The first creates it, the
                // second reuses the first trade id so replay must take the
                // duplicate-fill no-op branch, and the third applies a distinct update.
                GeneratedReplayAction::Order { stage: 4 },
                GeneratedReplayAction::Order { stage: 4 },
                GeneratedReplayAction::Order { stage: 4 },
            ];
            actions.append(&mut tail);
            actions
        })
}

fn append_replay_payload(seq: u64, payload_type: &str, payload: Bytes) -> AppendEntry {
    let topic: Topic = "replay.fidelity".into();
    let ts = UnixNanos::from(seq);
    let headers = Headers::empty();
    let hash = compute_entry_hash(
        seq,
        ts,
        ts,
        topic.as_ref(),
        payload_type,
        &payload,
        &headers,
    );
    let entry = EventStoreEntry::new(
        hash,
        seq,
        headers,
        topic,
        Ustr::from(payload_type),
        payload,
        ts,
        ts,
    );
    AppendEntry::without_indices(entry)
}

fn append_replay_account_state(seq: u64, state: &AccountState) -> AppendEntry {
    let encoded = encode_account_state(state).expect("encode account state");
    append_replay_payload(seq, PAYLOAD_TYPE_ACCOUNT_STATE, encoded.payload)
}

fn append_replay_order_event(seq: u64, event: &OrderEventAny) -> AppendEntry {
    let encoded = encode_order_event_any(event).expect("encode order event");
    let payload_type = encoded.payload_type.expect("order event payload type");
    append_replay_payload(seq, payload_type.as_str(), encoded.payload)
}

fn generated_account_state(balance: u32) -> AccountState {
    let amount = format!("{balance} USD");
    cash_account_state_million_usd(&amount, "0 USD", &amount)
}

fn generated_order_events(index: usize, stage: u8) -> Vec<OrderEventAny> {
    let instrument_id = audusd_sim().id();
    let client_order_id = ClientOrderId::from(format!("O-{index:03}").as_str());
    let venue_order_id = VenueOrderId::from(format!("V-{index:03}").as_str());
    let position_id = PositionId::from("P-shared");
    let trade_id = if index == 2 {
        TradeId::from("T-001")
    } else {
        TradeId::from(format!("T-{index:03}").as_str())
    };
    let base_ts = u64::try_from(index).expect("index fits") * 10;
    let initialized = OrderInitializedSpec::builder()
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .ts_event(UnixNanos::from(base_ts + 1))
        .ts_init(UnixNanos::from(base_ts + 1))
        .build();

    let mut events = vec![OrderEventAny::Initialized(initialized)];

    if stage >= 2 {
        let submitted = OrderSubmittedSpec::builder()
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .ts_event(UnixNanos::from(base_ts + 2))
            .ts_init(UnixNanos::from(base_ts + 2))
            .build();
        events.push(OrderEventAny::Submitted(submitted));
    }

    if stage >= 3 {
        let accepted = OrderAcceptedSpec::builder()
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .venue_order_id(venue_order_id)
            .ts_event(UnixNanos::from(base_ts + 3))
            .ts_init(UnixNanos::from(base_ts + 3))
            .build();
        events.push(OrderEventAny::Accepted(accepted));
    }

    if stage >= 4 {
        let filled = OrderFilledSpec::builder()
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .venue_order_id(venue_order_id)
            .trade_id(trade_id)
            .position_id(position_id)
            .commission(Money::from("1 USD"))
            .ts_event(UnixNanos::from(base_ts + 4))
            .ts_init(UnixNanos::from(base_ts + 4))
            .build();
        events.push(OrderEventAny::Filled(filled));
    }

    events
}

fn apply_live_order_event(cache: &mut Cache, event: &OrderEventAny) {
    match event {
        OrderEventAny::Initialized(_) => {
            let order =
                OrderAny::from_events(vec![event.clone()]).expect("build initialized order");
            cache
                .add_order(order, None, None, false)
                .expect("add live order");
        }
        OrderEventAny::Filled(fill) => {
            cache.update_order(event).expect("update live order");
            apply_live_fill_to_position(cache, fill);
        }
        _ => {
            cache.update_order(event).expect("update live order");
        }
    }
}

fn apply_live_fill_to_position(cache: &mut Cache, fill: &OrderFilled) {
    let Some(position_id) = fill.position_id else {
        return;
    };

    if let Some(mut position) = cache.position_owned(&position_id) {
        if position.trade_ids().contains(&fill.trade_id) {
            return;
        }

        position.apply(fill);
        cache.update_position(&position).expect("update position");
        return;
    }

    let Some(instrument) = cache.instrument(&fill.instrument_id).cloned() else {
        return;
    };

    let position = Position::new(&instrument, fill.clone());
    cache
        .add_position(&position, OmsType::Unspecified)
        .expect("add position");
}

fn observed_cache_state(
    cache: &Cache,
    account_id: &AccountId,
    client_order_ids: &[ClientOrderId],
    position_ids: &[PositionId],
) -> ObservedCacheState {
    let account_events = cache
        .account_owned(account_id)
        .map_or_default(|account| account.events());

    let orders = client_order_ids
        .iter()
        .filter_map(|client_order_id| {
            let order = cache.order_owned(client_order_id)?;
            Some(ObservedOrder {
                client_order_id: *client_order_id,
                status: order.status(),
                event_count: order.event_count(),
                last_event: order.last_event().clone(),
                position_id: order.position_id(),
            })
        })
        .collect();
    let positions = position_ids
        .iter()
        .filter_map(|position_id| {
            let position = cache.position_owned(position_id)?;
            Some(ObservedPosition {
                position_id: *position_id,
                event_count: position.event_count(),
                trade_ids: position.trade_ids(),
                commissions: position.commissions(),
                last_event: position.last_event(),
            })
        })
        .collect();

    ObservedCacheState {
        account_events,
        orders,
        positions,
    }
}

proptest! {
    // Each case spawns a tempdir + redb file, so the filesystem ops dominate
    // runtime. The redb append/scan path is deterministic in input, so 8 cases
    // is plenty to exercise codec round-tripping without minute-long runs.
    #![proptest_config(ProptestConfig {
        cases: 8,
        ..ProptestConfig::default()
    })]

    /// For any batch of valid entries, append-then-scan returns the same payload
    /// bytes and hashes in sequence order, and `high_watermark` equals the batch length.
    #[rstest]
    fn prop_append_then_scan_roundtrip(
        payloads in proptest::collection::vec(
            proptest::collection::vec(any::<u8>(), 0..32),
            1..16,
        ),
        ts_init_seed in any::<u64>(),
    ) {
        let n = payloads.len();
        let mut appends = Vec::with_capacity(n);

        for (i, payload) in payloads.iter().enumerate() {
            let seq = u64::try_from(i + 1).expect("seq fits");
            let ts_init = ts_init_seed.wrapping_add(i as u64);
            let entry = build_payload_entry(seq, ts_init, payload);
            appends.push(AppendEntry::without_indices(entry));
        }

        let tmp = TempDir::new().expect("tempdir");
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("prop-run")).expect("open");
        let hwm = backend.append_batch(&appends).expect("append");

        let total = u64::try_from(n).expect("len fits");
        prop_assert_eq!(hwm, total);
        prop_assert_eq!(backend.high_watermark().expect("hwm"), total);

        let scanned = backend
            .scan_range(1, total, ScanDirection::Forward)
            .expect("scan");
        prop_assert_eq!(scanned.len(), n);

        for (got, expected) in scanned.iter().zip(appends.iter()) {
            prop_assert_eq!(got.seq, expected.entry.seq);
            prop_assert_eq!(got.payload.as_ref(), expected.entry.payload.as_ref());
            prop_assert_eq!(got.entry_hash, expected.entry.entry_hash);
            prop_assert_eq!(got.ts_init, expected.entry.ts_init);
        }

        // Reverse scan returns the same entries in reverse order.
        let reversed = backend
            .scan_range(1, total, ScanDirection::Reverse)
            .expect("reverse scan");
        let reversed_seqs: Vec<u64> = reversed.iter().map(|e| e.seq).collect();
        let mut expected_reversed: Vec<u64> = (1..=total).collect();
        expected_reversed.reverse();
        prop_assert_eq!(reversed_seqs, expected_reversed);
    }

    /// For generated cache-affecting event sequences, replaying the redb run
    /// reconstructs the same account, order, and position state as the live cache.
    #[rstest]
    fn prop_replay_reconstructs_live_cache_state(
        actions in generated_replay_actions(),
    ) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let mut live_cache = Cache::default();
        let mut replayed_cache = Cache::default();
        live_cache
            .add_instrument(instrument.clone())
            .expect("add live instrument");
        replayed_cache
            .add_instrument(instrument)
            .expect("add replay instrument");

        let mut appends = Vec::new();
        let mut client_order_ids = Vec::new();
        let mut position_ids = Vec::new();
        let mut account_id: Option<AccountId> = None;
        let mut seq = 1_u64;

        for (index, action) in actions.iter().enumerate() {
            match action {
                GeneratedReplayAction::Account { balance } => {
                    let state = generated_account_state(*balance);
                    account_id = Some(state.account_id);
                    live_cache
                        .update_account_state(&state)
                        .expect("update live account");
                    appends.push(append_replay_account_state(seq, &state));
                    seq += 1;
                }
                GeneratedReplayAction::Order { stage } => {
                    let events = generated_order_events(index, *stage);
                    let client_order_id = match events.first().expect("order event") {
                        OrderEventAny::Initialized(event) => event.client_order_id,
                        _ => unreachable!("first order event must initialize"),
                    };
                    client_order_ids.push(client_order_id);

                    for event in &events {
                        if let OrderEventAny::Filled(fill) = event
                            && let Some(position_id) = fill.position_id
                        {
                            position_ids.push(position_id);
                        }

                        apply_live_order_event(&mut live_cache, event);
                        appends.push(append_replay_order_event(seq, event));
                        seq += 1;
                    }
                }
            }
        }

        let tmp = TempDir::new().expect("tempdir");
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("prop-replay-run")).expect("open");
        backend.append_batch(&appends).expect("append");

        let reader = EventStoreReader::new(backend);
        let report = replay_cache_snapshot_tail(&mut replayed_cache, &reader).expect("replay");
        let account_id = account_id.unwrap_or_else(|| AccountId::from("SIM-001"));

        prop_assert_eq!(report.applied_entries, appends.len());
        prop_assert_eq!(report.ignored_entries, 0);
        prop_assert_eq!(
            observed_cache_state(&replayed_cache, &account_id, &client_order_ids, &position_ids),
            observed_cache_state(&live_cache, &account_id, &client_order_ids, &position_ids),
        );
    }
}

#[rstest]
fn iter_index_keys_enumerates_first_write_wins_pairs() {
    // RedbBackend pins the same iter_index_keys contract MemoryBackend has: the
    // verifier's cross-check depends on enumerating every (key, seq) under each
    // sidecar table, with first-write-wins on duplicate keys and per-kind
    // isolation. Direct coverage so a backend regression cannot hide behind the
    // verifier's transitive use.
    let (_tmp, mut backend) = open_backend();
    backend
        .append_batch(&[
            AppendEntry::new(
                build_entry(1, Headers::empty(), 10),
                vec![
                    IndexKey::new(IndexKind::ClientOrderId, "O-1".to_string()),
                    IndexKey::new(IndexKind::VenueOrderId, "V-1".to_string()),
                ],
            ),
            AppendEntry::new(
                build_entry(2, Headers::empty(), 11),
                vec![
                    IndexKey::new(IndexKind::ClientOrderId, "O-1".to_string()),
                    IndexKey::new(IndexKind::ClientOrderId, "O-2".to_string()),
                ],
            ),
        ])
        .expect("append");

    let mut client = backend
        .iter_index_keys(IndexKind::ClientOrderId)
        .expect("iter");
    client.sort();
    assert_eq!(
        client,
        vec![("O-1".to_string(), 1_u64), ("O-2".to_string(), 2_u64)],
    );

    let venue = backend
        .iter_index_keys(IndexKind::VenueOrderId)
        .expect("iter");
    assert_eq!(venue, vec![("V-1".to_string(), 1_u64)]);
}

#[rstest]
fn iter_index_keys_errors_when_no_run_open() {
    let (_tmp, backend) = fresh_backend();

    match backend.iter_index_keys(IndexKind::ClientOrderId) {
        Err(EventStoreError::Backend(msg)) => {
            assert!(msg.contains("no run open"), "msg was: {msg}");
        }
        other => panic!("expected Backend, was {other:?}"),
    }
}

fn assert_invalid_segment<T: std::fmt::Debug>(result: Result<T, EventStoreError>) {
    match result {
        Err(EventStoreError::Backend(msg)) => {
            assert!(
                msg.contains("single safe path segment"),
                "expected invalid path segment error, was: {msg}",
            );
        }
        other => panic!("expected invalid-segment Backend error, was {other:?}"),
    }
}

fn overwrite_manifest_row(path: &std::path::Path, manifest: &RunManifest) {
    let manifest_table: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("manifest");
    let encoded = codec::encode_to_vec(manifest).expect("encode manifest");
    let db = redb::Database::create(path).expect("open redb");
    let txn = db.begin_write().expect("begin write");

    {
        let mut table = txn.open_table(manifest_table).expect("open table");
        table
            .insert("current", encoded.as_slice())
            .expect("overwrite manifest");
    }

    txn.commit().expect("commit overwrite");
}

#[rstest]
#[case::empty("")]
#[case::dot(".")]
#[case::dot_dot("..")]
#[case::parent_traversal("../other")]
#[case::nested_slash("a/b")]
#[case::nested_backslash("a\\b")]
#[case::unix_abs("/abs")]
#[case::windows_abs("\\abs")]
#[case::drive_relative("C:run")]
#[case::drive_slash("C:/run")]
#[case::drive_backslash("C:\\run")]
#[case::unc("\\\\server\\share")]
#[case::colon("run:stream")]
#[case::nul_byte("run\0id")]
#[case::windows_nul("NUL")]
#[case::windows_con("con")]
#[case::windows_com1("COM1")]
#[case::windows_lpt9("lpt9")]
#[case::windows_com_sup1("COM\u{00B9}")]
#[case::windows_lpt_sup2("lpt\u{00B2}")]
#[case::windows_conin("CONIN$")]
#[case::windows_conout("conout$")]
#[case::trailing_dot("alias.")]
#[case::trailing_space("alias ")]
fn redb_entry_points_reject_unsafe_instance_and_run_ids(#[case] invalid: &str) {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path().join("store");
    let backend = RedbBackend::new(&base);

    assert_invalid_segment(backend.run_dir(invalid));
    assert_invalid_segment(backend.run_path(invalid, "run-1"));
    assert_invalid_segment(backend.run_path(INSTANCE_ID, invalid));
    assert_invalid_segment(RedbBackend::list_runs(&base, invalid));
    assert_invalid_segment(RedbBackend::open_sealed(&base, invalid, "run-1"));
    assert_invalid_segment(RedbBackend::open_sealed(&base, INSTANCE_ID, invalid));

    let mut bad_instance = manifest("run-1");
    bad_instance.instance_id = invalid.to_string();
    let mut writer = RedbBackend::new(&base);
    assert_invalid_segment(writer.open_run(bad_instance));

    let bad_run = manifest(invalid);
    assert_invalid_segment(writer.open_run(bad_run));
    assert!(
        !base.exists(),
        "invalid IDs must be rejected before creating any directories",
    );
}

#[rstest]
fn redb_entry_points_reject_traversal_and_absolute_paths_to_existing_runs() {
    let tmp = TempDir::new().expect("tempdir");
    let mut other_manifest = manifest("victim");
    other_manifest.instance_id = "other-instance".to_string();

    let victim_path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(other_manifest).expect("open victim");
        backend.seal(RunStatus::Ended).expect("seal victim");
        backend.current_path().expect("victim path").to_path_buf()
    };

    let victim_stem_path = victim_path.with_extension("");
    let abs_run_id = victim_stem_path.to_string_lossy().into_owned();
    let abs_instance_id = victim_path
        .parent()
        .expect("victim parent")
        .to_string_lossy()
        .into_owned();

    for bad_run_id in ["../other-instance/victim", abs_run_id.as_str()] {
        assert_invalid_segment(RedbBackend::open_sealed(
            tmp.path(),
            INSTANCE_ID,
            bad_run_id,
        ));
        let mut writer = RedbBackend::new(tmp.path());
        assert_invalid_segment(writer.open_run(manifest(bad_run_id)));
    }

    for bad_instance_id in ["../other-instance", abs_instance_id.as_str()] {
        assert_invalid_segment(RedbBackend::list_runs(tmp.path(), bad_instance_id));
        assert_invalid_segment(RedbBackend::open_sealed(
            tmp.path(),
            bad_instance_id,
            "victim",
        ));
    }
}

#[rstest]
fn list_runs_skips_mismatched_and_traversal_manifest_identities() {
    let tmp = TempDir::new().expect("tempdir");

    let mut good = RedbBackend::new(tmp.path());
    good.open_run(manifest("run-good")).expect("open good");
    good.seal(RunStatus::Ended).expect("seal good");
    drop(good);

    // Invalid filename stems (`..redb` -> ".", `...redb` -> "..") must be skipped before opening
    let instance_dir = tmp.path().join(INSTANCE_ID);
    create_pre_codec_run_file(&instance_dir.join("..redb"));
    create_pre_codec_run_file(&instance_dir.join("...redb"));

    let cases = [
        ("tampered-rel", INSTANCE_ID, "../other-instance/victim"),
        ("tampered-abs", INSTANCE_ID, "/tmp/other-instance/victim"),
        ("tampered-stem", INSTANCE_ID, "different-run-id"),
        ("tampered-instance", "other-instance", "tampered-instance"),
    ];

    for (file_stem, manifest_instance_id, manifest_run_id) in cases {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest(file_stem)).expect("open seed");
        backend.seal(RunStatus::Ended).expect("seal seed");
        let path = backend.current_path().expect("path").to_path_buf();
        drop(backend);

        let mut forged = manifest(manifest_run_id);
        forged.instance_id = manifest_instance_id.to_string();
        forged.status = RunStatus::Ended;
        overwrite_manifest_row(&path, &forged);
    }

    let listed = RedbBackend::list_runs(tmp.path(), INSTANCE_ID).expect("list runs");
    let run_ids: Vec<&str> = listed.iter().map(|m| m.run_id.as_str()).collect();
    assert_eq!(run_ids, vec!["run-good"]);

    let err = RedbBackend::open_sealed(tmp.path(), INSTANCE_ID, "tampered-stem")
        .expect_err("open_sealed must reject mismatched manifest run_id");
    assert!(matches!(err, EventStoreError::Corrupted(_)));
}

#[rstest]
fn open_run_rejects_existing_file_with_mismatched_manifest_identity() {
    let tmp = TempDir::new().expect("tempdir");

    let path = {
        let mut backend = RedbBackend::new(tmp.path());
        backend.open_run(manifest("run-unsealed")).expect("open");
        backend.current_path().expect("path").to_path_buf()
    };

    let forged = manifest("../other-instance/victim");
    overwrite_manifest_row(&path, &forged);

    let mut reopen = RedbBackend::new(tmp.path());
    assert_invalid_segment(reopen.open_run(manifest("run-unsealed")));

    let forged_stem = manifest("different-run-id");
    overwrite_manifest_row(&path, &forged_stem);
    let err = reopen
        .open_run(manifest("run-unsealed"))
        .expect_err("open_run must reject mismatched on-disk run_id");
    assert!(matches!(err, EventStoreError::Corrupted(_)));
}

#[rstest]
fn redb_entry_points_reject_non_dir_instance_and_non_file_run_paths() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path().join("base");
    std::fs::create_dir_all(&base).expect("create base");

    // Regular file occupying `<base_dir>/<instance_id>`
    std::fs::write(base.join("file-instance"), b"not-a-dir").expect("write file instance");
    let mut writer = RedbBackend::new(&base);
    assert!(writer.run_dir("file-instance").is_err());
    assert!(writer.run_path("file-instance", "run-1").is_err());
    assert!(RedbBackend::list_runs(&base, "file-instance").is_err());
    assert!(RedbBackend::open_sealed(&base, "file-instance", "run-1").is_err());
    let mut file_instance_manifest = manifest("run-1");
    file_instance_manifest.instance_id = "file-instance".to_string();
    assert!(writer.open_run(file_instance_manifest).is_err());

    // Directory occupying `<base_dir>/<instance_id>/<run_id>.redb`
    let mut good = RedbBackend::new(&base);
    good.open_run(manifest("run-good")).expect("open good");
    good.seal(RunStatus::Ended).expect("seal good");
    drop(good);

    let dir_run_path = base.join(INSTANCE_ID).join("dir-run.redb");
    std::fs::create_dir_all(&dir_run_path).expect("create dir at run path");

    let listed = RedbBackend::list_runs(&base, INSTANCE_ID).expect("list runs");
    let run_ids: Vec<&str> = listed.iter().map(|m| m.run_id.as_str()).collect();
    assert_eq!(run_ids, vec!["run-good"]);

    assert!(writer.run_path(INSTANCE_ID, "dir-run").is_err());
    assert!(RedbBackend::open_sealed(&base, INSTANCE_ID, "dir-run").is_err());
    assert!(writer.open_run(manifest("dir-run")).is_err());
}

#[cfg(unix)]
#[rstest]
fn redb_entry_points_reject_symlink_escapes() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path().join("base");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&base).expect("create base");

    // Seed an outside sealed run that matches INSTANCE_ID so only containment stops it
    let outside_run = {
        let mut backend = RedbBackend::new(&outside);
        backend.open_run(manifest("victim")).expect("open outside");
        backend.seal(RunStatus::Ended).expect("seal outside");
        backend.current_path().expect("path").to_path_buf()
    };

    let outside_pre_codec = outside.join("pre-codec.redb");
    create_pre_codec_run_file(&outside_pre_codec);

    let escaping_instance = base.join("symlink-instance");
    symlink(outside.join(INSTANCE_ID), &escaping_instance).expect("symlink instance dir");
    let mut writer = RedbBackend::new(&base);
    assert!(writer.run_dir("symlink-instance").is_err());
    assert!(writer.run_path("symlink-instance", "victim").is_err());
    assert!(RedbBackend::list_runs(&base, "symlink-instance").is_err());
    assert!(RedbBackend::open_sealed(&base, "symlink-instance", "victim").is_err());
    let mut symlink_manifest = manifest("new-run");
    symlink_manifest.instance_id = "symlink-instance".to_string();
    assert!(writer.open_run(symlink_manifest).is_err());
    assert!(!outside.join(INSTANCE_ID).join("new-run.redb").exists());

    let dangling_instance = base.join("dangling-instance");
    symlink(tmp.path().join("does-not-exist"), &dangling_instance).expect("dangling dir symlink");
    assert!(writer.run_dir("dangling-instance").is_err());
    assert!(writer.run_path("dangling-instance", "new-run").is_err());
    assert!(RedbBackend::list_runs(&base, "dangling-instance").is_err());
    let mut dangling_manifest = manifest("new-run");
    dangling_manifest.instance_id = "dangling-instance".to_string();
    assert!(writer.open_run(dangling_manifest).is_err());
    assert!(!tmp.path().join("does-not-exist").exists());

    let mut good = RedbBackend::new(&base);
    good.open_run(manifest("run-good")).expect("open good");
    good.seal(RunStatus::Ended).expect("seal good");
    drop(good);

    let real_instance_dir = base.join(INSTANCE_ID);
    symlink(&real_instance_dir, base.join("alias-instance")).expect("sibling dir symlink");
    assert!(writer.run_dir("alias-instance").is_err());
    assert!(writer.run_path("alias-instance", "run-good").is_err());
    assert!(RedbBackend::list_runs(&base, "alias-instance").is_err());
    assert!(RedbBackend::open_sealed(&base, "alias-instance", "run-good").is_err());

    symlink(&outside_run, real_instance_dir.join("victim.redb")).expect("symlink run file");
    // Symlink to an outside pre-codec file must be skipped before opening or format verification
    symlink(&outside_pre_codec, real_instance_dir.join("pre-codec.redb"))
        .expect("symlink pre-codec run file");
    let dangling_target = tmp.path().join("outside-created.redb");
    symlink(&dangling_target, real_instance_dir.join("dangling.redb"))
        .expect("dangling file symlink");

    let listed = RedbBackend::list_runs(&base, INSTANCE_ID).expect("list runs");
    let run_ids: Vec<&str> = listed.iter().map(|m| m.run_id.as_str()).collect();
    assert_eq!(run_ids, vec!["run-good"]);

    assert!(writer.run_path(INSTANCE_ID, "victim").is_err());
    assert!(writer.run_path(INSTANCE_ID, "dangling").is_err());
    assert!(RedbBackend::open_sealed(&base, INSTANCE_ID, "victim").is_err());
    assert!(writer.open_run(manifest("victim")).is_err());
    assert!(writer.open_run(manifest("dangling")).is_err());
    assert!(
        !dangling_target.exists(),
        "open_run must not create files through a dangling symlink",
    );
}

#[cfg(unix)]
#[rstest]
fn redb_entry_points_allow_symlinked_base_dir() {
    let tmp = TempDir::new().expect("tempdir");
    let real_base = tmp.path().join("real-base");
    std::fs::create_dir_all(&real_base).expect("create real base");
    let linked_base = tmp.path().join("linked-base");
    symlink(&real_base, &linked_base).expect("symlink base_dir");

    let mut backend = RedbBackend::new(&linked_base);
    backend.open_run(manifest("run-1")).expect("open run");
    backend.seal(RunStatus::Ended).expect("seal run");
    drop(backend);

    let listed = RedbBackend::list_runs(&linked_base, INSTANCE_ID).expect("list runs");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].run_id, "run-1");

    let sealed = RedbBackend::open_sealed(&linked_base, INSTANCE_ID, "run-1")
        .expect("open sealed through symlinked base_dir");
    assert_eq!(sealed.manifest().expect("manifest").run_id, "run-1");
}
