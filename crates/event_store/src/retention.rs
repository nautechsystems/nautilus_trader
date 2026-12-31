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

//! Non-destructive retention planning for sealed event-store run files.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use nautilus_system::event_store::RetentionMode;

use crate::{EventStore, EventStoreError, RedbBackend, RunManifest, RunStatus, SnapshotAnchor};

/// A retention decision for one sealed run file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetentionRun {
    /// The manifest stored in the run file.
    pub manifest: RunManifest,
    /// The on-disk run file path.
    pub path: PathBuf,
    /// The latest snapshot anchor state observed for the run.
    pub snapshot_anchor: SnapshotAnchorStatus,
}

impl RetentionRun {
    /// Creates a retention planning record for a sealed run file.
    #[must_use]
    pub fn new(
        manifest: RunManifest,
        path: impl Into<PathBuf>,
        snapshot_anchor: SnapshotAnchorStatus,
    ) -> Self {
        Self {
            manifest,
            path: path.into(),
            snapshot_anchor,
        }
    }

    /// Returns the run id recorded in the manifest.
    #[must_use]
    pub fn run_id(&self) -> &str {
        self.manifest.run_id.as_str()
    }

    /// Returns whether this run can serve as a conservative restore point.
    #[must_use]
    pub fn is_known_good_restore_point(&self) -> bool {
        !matches!(
            self.manifest.status,
            RunStatus::Running | RunStatus::Quarantined
        ) && matches!(&self.snapshot_anchor, SnapshotAnchorStatus::Valid(_))
    }
}

/// Snapshot-anchor state used by the retention planner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotAnchorStatus {
    /// The run has no recorded snapshot anchor.
    Missing,
    /// The run has a snapshot anchor that matches the sealed manifest.
    Valid(SnapshotAnchor),
    /// The run has an anchor, but retention must not rely on it.
    Invalid(String),
}

/// A non-destructive retention plan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionPlan {
    /// Sealed runs visible to the planner, sorted by manifest start time.
    pub sealed_runs: Vec<RetentionRun>,
    /// Whole run files the selected policy may reclaim later.
    pub reclaim_candidates: Vec<RetentionRun>,
}

/// Lists sealed redb run files and computes the non-destructive retention plan.
///
/// # Errors
///
/// Returns an error if the run directory cannot be listed, a manifest cannot be decoded, or a
/// sealed run file cannot be opened to inspect its snapshot anchor.
pub fn plan_redb_retention(
    base_dir: &Path,
    instance_id: &str,
    mode: RetentionMode,
) -> Result<RetentionPlan, EventStoreError> {
    Ok(plan_retention(
        list_redb_sealed_runs(base_dir, instance_id)?,
        mode,
    ))
}

/// Lists sealed redb run files with their latest snapshot-anchor status.
///
/// Opens and records only verified regular run files contained within `<base_dir>/<instance_id>/`,
/// excluding `Running` manifests so a later destructive phase cannot reclaim an active or
/// unrecovered run. Listing via [`RedbBackend::list_runs`] skips symlinks, non-regular or
/// uncontained files, invalid filename stems, unreadable files, and manifests whose
/// `(instance_id, run_id)` disagrees with the directory and `.redb` stem. A corrupted snapshot
/// anchor is recorded as [`SnapshotAnchorStatus::Invalid`] rather than failing the listing.
///
/// # Errors
///
/// Returns an error if:
/// - `instance_id` is not a single safe path segment.
/// - `<base_dir>/<instance_id>` is a symlink, is not a directory, or resolves outside `base_dir`.
/// - Directory iteration fails or a run file uses an unsupported store format in
///   [`RedbBackend::list_runs`].
/// - Reopening a listed sealed run via [`RedbBackend::open_sealed`] fails.
/// - Reading the durable watermark or snapshot anchor fails with a non-corruption error.
pub fn list_redb_sealed_runs(
    base_dir: &Path,
    instance_id: &str,
) -> Result<Vec<RetentionRun>, EventStoreError> {
    let manifests = RedbBackend::list_runs(base_dir, instance_id)?;
    let mut runs = Vec::new();

    for manifest in manifests {
        if !manifest.is_sealed() {
            continue;
        }

        let reader = RedbBackend::open_sealed(base_dir, instance_id, manifest.run_id.as_str())?;
        let verified_manifest = reader.manifest()?;
        let path = reader.current_path()?.to_path_buf();
        let durable_high_watermark = reader.high_watermark()?;
        let snapshot_anchor = match reader.latest_snapshot_anchor() {
            Ok(anchor) => snapshot_anchor_status(durable_high_watermark, anchor),
            Err(EventStoreError::Corrupted(msg)) => SnapshotAnchorStatus::Invalid(msg),
            Err(e) => return Err(e),
        };

        let run = RetentionRun::new(verified_manifest, path, snapshot_anchor);

        runs.push(run);
    }

    Ok(runs)
}

/// Computes reclaim candidates from sealed runs without deleting anything.
#[must_use]
pub fn plan_retention(mut sealed_runs: Vec<RetentionRun>, mode: RetentionMode) -> RetentionPlan {
    sealed_runs.retain(|run| run.manifest.is_sealed());
    // Match `list_runs` ordering: break start-time ties on the run id so the keep
    // window and restore-point selection stay deterministic.
    sealed_runs.sort_by(|a, b| {
        a.manifest
            .start_ts_init
            .cmp(&b.manifest.start_ts_init)
            .then_with(|| a.manifest.run_id.cmp(&b.manifest.run_id))
    });

    let reclaim_candidates = match mode {
        RetentionMode::Full => Vec::new(),
        RetentionMode::Bounded { keep_last } => bounded_reclaim_candidates(&sealed_runs, keep_last),
        RetentionMode::SnapshotAnchored => snapshot_anchored_reclaim_candidates(&sealed_runs),
    };

    RetentionPlan {
        sealed_runs,
        reclaim_candidates,
    }
}

fn bounded_reclaim_candidates(sealed_runs: &[RetentionRun], keep_last: usize) -> Vec<RetentionRun> {
    let Some(latest_restore_point) = latest_known_good_restore_point(sealed_runs) else {
        return Vec::new();
    };

    let keep_last = keep_last.min(sealed_runs.len());
    let mut retained = BTreeSet::new();
    retained.insert(latest_restore_point);

    if keep_last > 0 {
        for index in sealed_runs.len() - keep_last..sealed_runs.len() {
            retained.insert(index);
        }
    }

    sealed_runs
        .iter()
        .enumerate()
        .filter(|(index, _)| !retained.contains(index))
        .map(|(_, run)| run.clone())
        .collect()
}

fn snapshot_anchored_reclaim_candidates(sealed_runs: &[RetentionRun]) -> Vec<RetentionRun> {
    let Some(latest_restore_point) = latest_known_good_restore_point(sealed_runs) else {
        return Vec::new();
    };

    sealed_runs[..latest_restore_point].to_vec()
}

fn latest_known_good_restore_point(sealed_runs: &[RetentionRun]) -> Option<usize> {
    sealed_runs
        .iter()
        .rposition(RetentionRun::is_known_good_restore_point)
}

fn snapshot_anchor_status(
    durable_high_watermark: u64,
    anchor: Option<SnapshotAnchor>,
) -> SnapshotAnchorStatus {
    let Some(anchor) = anchor else {
        return SnapshotAnchorStatus::Missing;
    };

    // Validate against the durable watermark, not the manifest's: a tail-trimmed run
    // keeps its manifest value, and trusting it could anoint a restore point the
    // restore path itself rejects while everything else is reclaimed.
    if anchor.high_watermark <= durable_high_watermark {
        return SnapshotAnchorStatus::Valid(anchor);
    }

    SnapshotAnchorStatus::Invalid(format!(
        "snapshot anchor high_watermark {} exceeds durable high_watermark {durable_high_watermark}",
        anchor.high_watermark,
    ))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn snapshot_anchor_status_rejects_anchor_past_durable_watermark() {
        let status = snapshot_anchor_status(
            1,
            Some(SnapshotAnchor::new(2, "cache://snapshots/2", "blake3:abc")),
        );

        match status {
            SnapshotAnchorStatus::Invalid(msg) => {
                assert!(
                    msg.contains("exceeds durable high_watermark"),
                    "msg was: {msg}",
                );
            }
            other => panic!("expected Invalid, was {other:?}"),
        }
    }
}
