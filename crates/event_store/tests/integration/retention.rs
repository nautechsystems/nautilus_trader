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

#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use indexmap::IndexMap;
use nautilus_core::UnixNanos;
use nautilus_event_store::{
    AppendEntry, EventStore, EventStoreEntry, EventStoreError, Headers, RedbBackend,
    RegisteredComponents, RetentionMode, RetentionRun, RunManifest, RunStatus, SnapshotAnchor,
    SnapshotAnchorStatus, Topic, codec, compute_entry_hash, list_redb_sealed_runs,
    plan_redb_retention, plan_retention,
};
use rstest::rstest;
use tempfile::TempDir;
use ustr::Ustr;

const INSTANCE_ID: &str = "trader-001";

#[rstest]
fn full_mode_returns_no_reclaim_candidates() {
    let plan = plan_retention(
        vec![
            planning_run("run-1", RunStatus::Ended, 1, valid_anchor(1)),
            planning_run("run-2", RunStatus::CrashedRecovered, 2, valid_anchor(1)),
        ],
        RetentionMode::Full,
    );

    assert!(plan.reclaim_candidates.is_empty());
}

#[rstest]
fn plan_retention_sorts_runs_before_selecting_candidates() {
    let plan = plan_retention(
        vec![
            planning_run("newest", RunStatus::Ended, 3, valid_anchor(1)),
            planning_run("oldest", RunStatus::Ended, 1, valid_anchor(1)),
            planning_run("middle", RunStatus::Ended, 2, valid_anchor(1)),
        ],
        RetentionMode::Bounded { keep_last: 1 },
    );

    assert_eq!(
        run_ids(&plan.sealed_runs),
        vec!["oldest", "middle", "newest"]
    );
    assert_eq!(run_ids(&plan.reclaim_candidates), vec!["oldest", "middle"]);
}

#[rstest]
fn plan_retention_breaks_start_time_ties_by_run_id() {
    // Equal start timestamps are routine in Rust backtests (static clock); the
    // keep window and restore point must still resolve deterministically.
    let plan = plan_retention(
        vec![
            planning_run("run-c", RunStatus::Ended, 1, valid_anchor(1)),
            planning_run("run-a", RunStatus::Ended, 1, valid_anchor(1)),
            planning_run("run-b", RunStatus::Ended, 1, valid_anchor(1)),
        ],
        RetentionMode::Bounded { keep_last: 1 },
    );

    assert_eq!(run_ids(&plan.sealed_runs), vec!["run-a", "run-b", "run-c"]);
    assert_eq!(run_ids(&plan.reclaim_candidates), vec!["run-a", "run-b"]);
}

#[rstest]
fn redb_planner_lists_sealed_runs_and_never_selects_running_runs() {
    let tmp = TempDir::new().expect("tempdir");
    write_redb_run(tmp.path(), "run-1", 1, RunStatus::Ended, true);
    write_redb_run(tmp.path(), "run-2", 2, RunStatus::Ended, true);
    write_running_redb_run(tmp.path(), "run-running", 3);

    let plan = plan_redb_retention(
        tmp.path(),
        INSTANCE_ID,
        RetentionMode::Bounded { keep_last: 1 },
    )
    .expect("plan retention");

    assert_eq!(run_ids(&plan.sealed_runs), vec!["run-1", "run-2"]);
    assert_eq!(run_ids(&plan.reclaim_candidates), vec!["run-1"]);
}

#[rstest]
fn plan_retention_filters_running_runs_before_selecting_candidates() {
    let plan = plan_retention(
        vec![
            planning_run("old-good", RunStatus::Ended, 1, valid_anchor(1)),
            planning_run("running", RunStatus::Running, 2, valid_anchor(1)),
            planning_run("new-good", RunStatus::Ended, 3, valid_anchor(1)),
        ],
        RetentionMode::Bounded { keep_last: 1 },
    );

    assert_eq!(run_ids(&plan.sealed_runs), vec!["old-good", "new-good"]);
    assert_eq!(run_ids(&plan.reclaim_candidates), vec!["old-good"]);
}

#[rstest]
fn redb_planner_treats_corrupt_snapshot_anchor_as_invalid() {
    let tmp = TempDir::new().expect("tempdir");
    let path = write_redb_run(tmp.path(), "run-corrupt-anchor", 1, RunStatus::Ended, true);

    overwrite_snapshot_anchor(&path);

    let plan = plan_redb_retention(tmp.path(), INSTANCE_ID, RetentionMode::SnapshotAnchored)
        .expect("plan retention");

    assert_eq!(plan.sealed_runs.len(), 1);
    assert!(plan.reclaim_candidates.is_empty());

    match &plan.sealed_runs[0].snapshot_anchor {
        SnapshotAnchorStatus::Invalid(msg) => {
            assert!(msg.contains("decode snapshot anchor"), "msg was: {msg}");
        }
        other => panic!("expected invalid snapshot anchor, was {other:?}"),
    }
}

#[rstest]
fn bounded_mode_keeps_known_good_restore_point_when_latest_is_quarantined() {
    let plan = plan_retention(
        vec![
            planning_run("old-good", RunStatus::Ended, 1, valid_anchor(1)),
            planning_run(
                "restore-point",
                RunStatus::CrashedRecovered,
                2,
                valid_anchor(1),
            ),
            planning_run("quarantined", RunStatus::Quarantined, 3, valid_anchor(1)),
        ],
        RetentionMode::Bounded { keep_last: 1 },
    );

    assert_eq!(run_ids(&plan.reclaim_candidates), vec!["old-good"]);
}

#[rstest]
fn bounded_mode_returns_no_candidates_without_known_good_restore_point() {
    let plan = plan_retention(
        vec![
            planning_run(
                "missing-anchor",
                RunStatus::Ended,
                1,
                SnapshotAnchorStatus::Missing,
            ),
            planning_run("quarantined", RunStatus::Quarantined, 2, valid_anchor(1)),
        ],
        RetentionMode::Bounded { keep_last: 0 },
    );

    assert!(plan.reclaim_candidates.is_empty());
}

#[rstest]
fn snapshot_anchored_mode_reclaims_only_before_latest_valid_restore_point() {
    let plan = plan_retention(
        vec![
            planning_run("old-good", RunStatus::Ended, 1, valid_anchor(1)),
            planning_run("latest-anchor", RunStatus::Ended, 2, valid_anchor(1)),
            planning_run(
                "newer-missing",
                RunStatus::Ended,
                3,
                SnapshotAnchorStatus::Missing,
            ),
        ],
        RetentionMode::SnapshotAnchored,
    );

    assert_eq!(run_ids(&plan.reclaim_candidates), vec!["old-good"]);
}

#[rstest]
#[case::missing(SnapshotAnchorStatus::Missing)]
#[case::invalid(SnapshotAnchorStatus::Invalid(
    "snapshot anchor high_watermark 2 exceeds durable high_watermark 1".to_string(),
))]
fn snapshot_anchored_mode_handles_unusable_snapshot_anchors_conservatively(
    #[case] snapshot_anchor: SnapshotAnchorStatus,
) {
    let plan = plan_retention(
        vec![planning_run(
            "unusable-anchor",
            RunStatus::Ended,
            1,
            snapshot_anchor,
        )],
        RetentionMode::SnapshotAnchored,
    );

    assert!(plan.reclaim_candidates.is_empty());
}

fn planning_run(
    run_id: &str,
    status: RunStatus,
    start_ts_init: u64,
    snapshot_anchor: SnapshotAnchorStatus,
) -> RetentionRun {
    RetentionRun::new(
        manifest(run_id, start_ts_init, status),
        format!("/event-store/{INSTANCE_ID}/{run_id}.redb"),
        snapshot_anchor,
    )
}

fn valid_anchor(high_watermark: u64) -> SnapshotAnchorStatus {
    SnapshotAnchorStatus::Valid(SnapshotAnchor::new(
        high_watermark,
        format!("cache://snapshots/{high_watermark}"),
        "blake3:abc",
    ))
}

fn write_redb_run(
    base_dir: &Path,
    run_id: &str,
    start_ts_init: u64,
    status: RunStatus,
    record_anchor: bool,
) -> PathBuf {
    let mut backend = RedbBackend::new(base_dir);
    backend
        .open_run(manifest(run_id, start_ts_init, RunStatus::Running))
        .expect("open run");
    backend
        .append_batch(&[append_with(1, start_ts_init)])
        .expect("append");

    if record_anchor {
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(1, "cache://snapshots/1", "blake3:abc"))
            .expect("record anchor");
    }

    let path = backend.current_path().expect("path").to_path_buf();
    backend.seal(status).expect("seal");
    path
}

fn write_running_redb_run(base_dir: &Path, run_id: &str, start_ts_init: u64) {
    let mut backend = RedbBackend::new(base_dir);
    backend
        .open_run(manifest(run_id, start_ts_init, RunStatus::Running))
        .expect("open run");
    backend
        .append_batch(&[append_with(1, start_ts_init)])
        .expect("append");
}

fn manifest(run_id: &str, start_ts_init: u64, status: RunStatus) -> RunManifest {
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
        start_ts_init: UnixNanos::from(start_ts_init),
        end_ts_init: None,
        high_watermark: 1,
        status,
    }
}

fn append_with(seq: u64, ts_init: u64) -> AppendEntry {
    AppendEntry::without_indices(build_entry(seq, Headers::empty(), ts_init))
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

fn overwrite_snapshot_anchor(path: &Path) {
    let snapshot_anchor: redb::TableDefinition<&str, &[u8]> =
        redb::TableDefinition::new("snapshot_anchor");
    let db = redb::Database::create(path).expect("open redb");
    let txn = db.begin_write().expect("begin write");
    {
        let mut table = txn.open_table(snapshot_anchor).expect("open table");
        table
            .insert("latest", b"\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF".as_slice())
            .expect("overwrite latest snapshot anchor");
    }
    txn.commit().expect("commit overwrite");
}

fn run_ids(runs: &[RetentionRun]) -> Vec<&str> {
    runs.iter().map(RetentionRun::run_id).collect()
}

fn write_redb_run_for_instance(
    base_dir: &Path,
    instance_id: &str,
    run_id: &str,
    start_ts_init: u64,
    status: RunStatus,
    record_anchor: bool,
) -> PathBuf {
    let mut run_manifest = manifest(run_id, start_ts_init, RunStatus::Running);
    run_manifest.instance_id = instance_id.to_string();
    let mut backend = RedbBackend::new(base_dir);
    backend.open_run(run_manifest).expect("open run");
    backend
        .append_batch(&[append_with(1, start_ts_init)])
        .expect("append");

    if record_anchor {
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(1, "cache://snapshots/1", "blake3:abc"))
            .expect("record anchor");
    }

    let path = backend.current_path().expect("path").to_path_buf();
    backend.seal(status).expect("seal");
    path
}

fn overwrite_manifest_row(path: &Path, updated: &RunManifest) {
    let manifest_table: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("manifest");
    let encoded = codec::encode_to_vec(updated).expect("encode manifest");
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
fn redb_retention_blocks_traversal_and_absolute_manifest_run_ids() {
    let tmp = TempDir::new().expect("tempdir");

    // Older sealed run in another instance directory that an attacker tries to pull into
    // `reclaim_candidates` via a tampered `manifest.run_id`.
    let victim_path = write_redb_run_for_instance(
        tmp.path(),
        "other-instance",
        "victim",
        1,
        RunStatus::Ended,
        true,
    );
    let victim_abs_run_id = victim_path
        .with_extension("")
        .to_string_lossy()
        .into_owned();

    // Healthy newer run in INSTANCE_ID with a valid snapshot anchor so older runs would be
    // selected for reclamation if they were admitted.
    let good_path = write_redb_run(tmp.path(), "run-good", 100, RunStatus::Ended, true);

    let tampered_rel_path = write_redb_run(tmp.path(), "tampered-rel", 2, RunStatus::Ended, true);
    let rel_manifest = manifest("../other-instance/victim", 2, RunStatus::Ended);
    overwrite_manifest_row(&tampered_rel_path, &rel_manifest);

    let tampered_abs_path = write_redb_run(tmp.path(), "tampered-abs", 3, RunStatus::Ended, true);
    let abs_manifest = manifest(&victim_abs_run_id, 3, RunStatus::Ended);
    overwrite_manifest_row(&tampered_abs_path, &abs_manifest);

    let tampered_stem_path = write_redb_run(tmp.path(), "tampered-stem", 4, RunStatus::Ended, true);
    let stem_manifest = manifest("run-good", 4, RunStatus::Ended);
    overwrite_manifest_row(&tampered_stem_path, &stem_manifest);

    let canonical_instance_dir =
        std::fs::canonicalize(tmp.path().join(INSTANCE_ID)).expect("canonical instance dir");
    let canonical_good = std::fs::canonicalize(&good_path).expect("canonical good path");

    for mode in [
        RetentionMode::Bounded { keep_last: 1 },
        RetentionMode::SnapshotAnchored,
    ] {
        let plan = plan_redb_retention(tmp.path(), INSTANCE_ID, mode).expect("plan retention");

        assert_eq!(run_ids(&plan.sealed_runs), vec!["run-good"]);
        assert_eq!(plan.sealed_runs[0].path, canonical_good);
        assert!(
            plan.sealed_runs[0]
                .path
                .starts_with(&canonical_instance_dir)
        );
        assert!(
            plan.reclaim_candidates.is_empty(),
            "out-of-scope runs must never enter reclaim_candidates, was {:?}",
            plan.reclaim_candidates,
        );
    }
}

#[rstest]
#[case::parent_traversal("../other-instance")]
#[case::empty("")]
#[case::dot_dot("..")]
fn redb_retention_rejects_invalid_instance_id(#[case] instance_id: &str) {
    let tmp = TempDir::new().expect("tempdir");
    write_redb_run_for_instance(
        tmp.path(),
        "other-instance",
        "victim",
        1,
        RunStatus::Ended,
        true,
    );

    match list_redb_sealed_runs(tmp.path(), instance_id) {
        Err(EventStoreError::Backend(msg)) => {
            assert!(msg.contains("single safe path segment"), "msg was: {msg}");
        }
        other => panic!("expected invalid-segment Backend error, was {other:?}"),
    }

    match plan_redb_retention(tmp.path(), instance_id, RetentionMode::SnapshotAnchored) {
        Err(EventStoreError::Backend(msg)) => {
            assert!(msg.contains("single safe path segment"), "msg was: {msg}");
        }
        other => panic!("expected invalid-segment Backend error, was {other:?}"),
    }
}

#[cfg(unix)]
#[rstest]
fn redb_retention_works_with_symlinked_base_dir() {
    let tmp = TempDir::new().expect("tempdir");
    let real_base = tmp.path().join("real-base");
    std::fs::create_dir_all(&real_base).expect("create real base");
    let linked_base = tmp.path().join("linked-base");
    symlink(&real_base, &linked_base).expect("symlink base_dir");

    let old_path = write_redb_run(&linked_base, "run-1", 1, RunStatus::Ended, true);
    let _ = write_redb_run(&linked_base, "run-2", 2, RunStatus::Ended, true);

    let plan = plan_redb_retention(
        &linked_base,
        INSTANCE_ID,
        RetentionMode::Bounded { keep_last: 1 },
    )
    .expect("plan retention through symlinked base_dir");

    assert_eq!(run_ids(&plan.sealed_runs), vec!["run-1", "run-2"]);
    assert_eq!(run_ids(&plan.reclaim_candidates), vec!["run-1"]);
    assert_eq!(
        plan.reclaim_candidates[0].path,
        std::fs::canonicalize(&old_path).expect("canonical old path"),
    );
}

#[cfg(unix)]
#[rstest]
fn redb_retention_excludes_symlink_run_files_and_rejects_symlink_instance_dir() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path().join("base");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&base).expect("create base");

    // Outside sealed run carrying INSTANCE_ID and stem-matching run_id so only symlink
    // containment prevents it from being opened and marked for reclamation.
    let outside_victim =
        write_redb_run_for_instance(&outside, INSTANCE_ID, "victim", 1, RunStatus::Ended, true);

    let good_path = write_redb_run(&base, "run-good", 100, RunStatus::Ended, true);
    let canonical_good = std::fs::canonicalize(&good_path).expect("canonical good path");
    symlink(&outside_victim, base.join(INSTANCE_ID).join("victim.redb"))
        .expect("symlink outside run");

    let plan = plan_redb_retention(&base, INSTANCE_ID, RetentionMode::SnapshotAnchored)
        .expect("plan retention");
    assert_eq!(run_ids(&plan.sealed_runs), vec!["run-good"]);
    assert_eq!(plan.sealed_runs[0].path, canonical_good);
    assert!(plan.reclaim_candidates.is_empty());

    // Symlinked instance directory escaping base_dir must be rejected outright
    symlink(outside.join(INSTANCE_ID), base.join("escaped-instance"))
        .expect("symlink instance dir");
    assert!(list_redb_sealed_runs(&base, "escaped-instance").is_err());
    assert!(
        plan_redb_retention(&base, "escaped-instance", RetentionMode::SnapshotAnchored).is_err()
    );
}
