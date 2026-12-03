// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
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

//! Position snapshot storage for the platform [`Cache`].
//!
//! Three mechanisms share the "position snapshot" name and live here together:
//!
//! - The NETTING archive ([`Cache::snapshot_position`]), which preserves each closed position
//!   cycle before its ID is reused, and backs cross-cycle realized PnL.
//! - The durable correction boundary ([`Cache::snapshot_position_encoded`],
//!   [`Cache::restore_snapshot_blob`]), which produces and restores the encoded frames an event
//!   store anchors.
//! - The routine state snapshot ([`Cache::snapshot_position_state`]), which writes position state
//!   to the backing database, defaulting to open positions.

use std::{cell::OnceCell, str::FromStr};

use ahash::AHashSet;
use bytes::Bytes;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    identifiers::{AccountId, InstrumentId, PositionId},
    position::Position,
    types::{Currency, Money},
};

use super::{Cache, handle_persistence_result, index::PositionPnlBound};

/// Cache-owned reference to a snapshot blob.
///
/// The cache writes and later fetches the blob; external systems persist this opaque reference
/// and may hash the bytes before recording a durable anchor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheSnapshotRef {
    /// Opaque cache-owned snapshot location.
    pub blob_ref: String,
    /// Snapshot bytes stored under [`Self::blob_ref`].
    pub blob: Bytes,
}

impl CacheSnapshotRef {
    /// Prefix for durable position snapshot locations.
    pub const POSITION_PREFIX: &str = "cache://position-snapshots/";

    /// Creates a new [`CacheSnapshotRef`].
    #[must_use]
    pub fn new(blob_ref: impl Into<String>, blob: impl Into<Bytes>) -> Self {
        Self {
            blob_ref: blob_ref.into(),
            blob: blob.into(),
        }
    }

    /// Reads the instrument ID without resolving the snapshot's currency definitions.
    ///
    /// # Errors
    ///
    /// Returns an error if the JSON is malformed or the instrument ID is missing or invalid.
    #[cfg(feature = "defi")]
    pub fn position_instrument_id(blob: &[u8]) -> anyhow::Result<InstrumentId> {
        #[derive(serde::Deserialize)]
        struct Identity {
            instrument_id: InstrumentId,
        }

        Ok(serde_json::from_slice::<Identity>(blob)?.instrument_id)
    }
}

/// One frame in a position's NETTING snapshot history.
///
/// A frame keeps the archived position and encodes it only when a consumer asks for the bytes,
/// so a run with no durable snapshot sink never pays the encode on the order path. A frame
/// restored from durable bytes keeps those exact bytes, since anchors record their content hash.
#[derive(Debug)]
pub(super) struct PositionSnapshotFrame {
    position: Position,
    encoded: OnceCell<Bytes>,
    replayed_closes: Option<Vec<Position>>,
}

impl PositionSnapshotFrame {
    fn new(position: Position, encoded: Option<Bytes>) -> Self {
        Self {
            position,
            encoded: encoded.map_or_else(OnceCell::new, OnceCell::from),
            replayed_closes: None,
        }
    }

    fn encoded(&self) -> anyhow::Result<Bytes> {
        if let Some(encoded) = self.encoded.get() {
            return Ok(encoded.clone());
        }

        let encoded = Bytes::from(serde_json::to_vec(&self.position)?);
        let _ = self.encoded.set(encoded.clone());

        Ok(encoded)
    }
}

impl Cache {
    #[cfg(feature = "defi")]
    pub(crate) fn has_position_history(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<bool> {
        if self
            .positions
            .values()
            .any(|position| position.borrow().instrument_id == *instrument_id)
            || self
                .position_snapshots
                .values()
                .flatten()
                .any(|frame| frame.position.instrument_id == *instrument_id)
        {
            return Ok(true);
        }

        for (key, blob) in &self.general {
            if key.starts_with(CacheSnapshotRef::POSITION_PREFIX)
                && CacheSnapshotRef::position_instrument_id(blob)? == *instrument_id
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Creates a snapshot of the `position` by cloning it, assigning a new ID, and storing it
    /// in the position snapshots.
    ///
    /// The copy excludes `replay_events` and `fill_voids`, which no snapshot consumer reads,
    /// so snapshot size stays independent of the fills applied to the position ID. The copy
    /// encodes only when a consumer asks for the bytes, so this call stays off the encode path
    /// unless a backing database has to persist the frame.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if serializing the snapshot or validating its cache entry fails, or the
    /// backing reports a DeFi currency integrity error.
    pub fn snapshot_position(&mut self, position: &Position) -> anyhow::Result<()> {
        let (blob_ref, snapshot) = self.build_position_snapshot(position);

        let encoded = if self.database.is_some() {
            Some(self.persist_position_snapshot(&blob_ref, &snapshot)?)
        } else {
            None
        };
        self.store_position_snapshot(position.id, snapshot, encoded);

        Ok(())
    }

    /// Creates a snapshot of the `position` and returns its encoded cache-owned reference.
    ///
    /// Behaves as [`Self::snapshot_position`] but encodes the frame eagerly, for callers that
    /// record the bytes or their content hash against a durable anchor.
    ///
    /// Returning the reference does not confirm that its blob has been persisted. A durable
    /// recovery anchor requires separate confirmation of blob storage.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if serializing the snapshot or validating its cache entry fails, or the
    /// backing reports a DeFi currency integrity error.
    pub fn snapshot_position_encoded(
        &mut self,
        position: &Position,
    ) -> anyhow::Result<CacheSnapshotRef> {
        let (blob_ref, snapshot) = self.build_position_snapshot(position);
        let encoded = self.persist_position_snapshot(&blob_ref, &snapshot)?;

        self.store_position_snapshot(position.id, snapshot, Some(encoded.clone()));

        Ok(CacheSnapshotRef::new(blob_ref, encoded))
    }

    /// Replaces every NETTING archive frame held for `position` with the cycles a correction
    /// rebuilt, worth `closed_cycles_pnl`.
    ///
    /// A correction that reaches an earlier cycle moves the boundaries the existing frames
    /// describe, so they cannot be reconciled and are settled into one frame instead. Pass
    /// `None` when no closed cycle precedes the current one, which leaves no archived cycle.
    /// As with [`Self::purge_position`], the durable `cache://position-snapshots/...` entries
    /// stay in general cache state.
    ///
    /// The settled frame drops the fills it copies from `position`, which belong to the current
    /// cycle rather than the settled ones, since consumers match frames to cycles by their fills.
    /// It keeps the current cycle's `position.trade_ids`. Earlier cycles' trade history remains
    /// in `position.replay_events`.
    ///
    /// Requires `closed_cycles_pnl` to account for every frame held, since this removes all of
    /// them. The position's replay log must therefore span every archived cycle for the ID. Any
    /// future retention cap on the log has to preserve that at trim time, either by folding the
    /// trimmed cycles' realized PnL into a baseline the rebuild adds to its banked total, or by
    /// purging the frames those cycles produced in the same operation. Settling cannot detect the
    /// shortfall, because frames carry no cycle identity to match against the retained log.
    ///
    /// Known limitation, shared with [`Self::purge_position`]: frame indices restart from zero,
    /// so a later cycle can overwrite bytes an event store anchor already recorded, failing its
    /// content-hash check on restore. Frames need an identity independent of their vector
    /// position to fix it.
    pub fn settle_position_snapshots(
        &mut self,
        position: &Position,
        closed_cycles_pnl: Option<Money>,
    ) {
        let removed = self.position_snapshots.remove(&position.id).is_some();
        self.bump_position_snapshot_revision(position.id);
        if let Some(closed_cycles_pnl) = closed_cycles_pnl {
            self.invalidate_position_pnl_bound(&position.id);
            let (_, mut settled) = self.build_position_snapshot(position);
            settled.realized_pnl = Some(closed_cycles_pnl);
            settled.events.clear();
            settled.fee_only_fill_id = None;
            let mut frame = PositionSnapshotFrame::new(settled, None);

            match position.replay_closed_cycles() {
                Ok(mut cycles) if !cycles.is_empty() => {
                    for cycle in &mut cycles {
                        cycle.id = snapshot_position_id(position.id);
                    }

                    frame.replayed_closes = Some(cycles);
                }
                Ok(_) => {}
                Err(e) => {
                    log::warn!(
                        "Cannot reconstruct archived trade closes for {}: {e}",
                        position.id
                    );
                }
            }

            self.position_snapshots.insert(position.id, vec![frame]);
        } else if removed && let Some(position) = self.positions.get(&position.id) {
            let instrument_id = position.borrow().instrument_id;
            self.index.position_pnl_bounds.remove(&instrument_id);
        }
    }

    /// Records that the frames held for `position_id` were replaced rather than appended to.
    ///
    /// Consumers cache per-position aggregates keyed off the frame count, which settling and
    /// purging can leave unchanged while the frames behind it differ.
    pub(super) fn bump_position_snapshot_revision(&mut self, position_id: PositionId) {
        *self
            .position_snapshot_revisions
            .entry(position_id)
            .or_default() += 1;
    }

    fn build_position_snapshot(&self, position: &Position) -> (String, Position) {
        let position_id = position.id;

        let mut copied_position = position.clone_for_snapshot();
        copied_position.id = snapshot_position_id(position_id);

        let blob_ref = format!(
            "{}{}/{}",
            CacheSnapshotRef::POSITION_PREFIX,
            position_id.as_str(),
            self.position_snapshot_count(&position_id),
        );

        (blob_ref, copied_position)
    }

    fn persist_position_snapshot(
        &mut self,
        blob_ref: &str,
        snapshot: &Position,
    ) -> anyhow::Result<Bytes> {
        let encoded = Bytes::from(serde_json::to_vec(snapshot)?);
        self.add(blob_ref, encoded.clone())?;

        Ok(encoded)
    }

    // Stores the frame after encoding and any best-effort backing write
    fn store_position_snapshot(
        &mut self,
        position_id: PositionId,
        snapshot: Position,
        encoded: Option<Bytes>,
    ) {
        log::debug!("Snapshot {snapshot}");

        self.invalidate_position_pnl_bound(&position_id);
        self.position_snapshots
            .entry(position_id)
            .or_default()
            .push(PositionSnapshotFrame::new(snapshot, encoded));
    }

    fn position_snapshot_frame(&self, blob_ref: &str) -> Option<&PositionSnapshotFrame> {
        let (position_id, snapshot_index) = parse_position_snapshot_blob_ref(blob_ref).ok()?;

        self.position_snapshots
            .get(&position_id)
            .and_then(|frames| frames.get(snapshot_index))
    }

    /// Loads the cache-owned snapshot blob stored under `blob_ref`.
    ///
    /// The cache first checks in-memory snapshot state. When the blob is not present and a
    /// database adapter exists, the generic cache entries are loaded and checked for the same
    /// opaque reference.
    ///
    /// # Errors
    ///
    /// Returns an error if loading generic cache entries from the backing database fails.
    pub fn load_snapshot_blob(&mut self, blob_ref: &str) -> anyhow::Result<Option<Bytes>> {
        if let Some(blob) = self.snapshot_blob(blob_ref) {
            return Ok(Some(blob));
        }

        if self.database.is_some() {
            self.cache_general()?;
        }

        Ok(self.snapshot_blob(blob_ref))
    }

    /// Restores the cache-owned snapshot blob stored under `blob_ref`.
    ///
    /// Only cache-owned `cache://position-snapshots/...` blobs are currently supported.
    ///
    /// # Errors
    ///
    /// Returns an error if the blob reference is unsupported, malformed, skips earlier
    /// snapshot frames, conflicts with an existing frame, or does not decode to the expected
    /// position snapshot.
    pub fn restore_snapshot_blob(&mut self, blob_ref: &str, blob: Bytes) -> anyhow::Result<()> {
        let (position_id, snapshot_index) = parse_position_snapshot_blob_ref(blob_ref)?;
        let restored = decode_position_snapshot_blob(&position_id, blob.as_ref())?;

        self.invalidate_position_pnl_bound(&position_id);
        let frames = self.position_snapshots.entry(position_id).or_default();
        match frames.get(snapshot_index) {
            Some(existing) if existing.encoded()? == blob => {}
            Some(_) => {
                anyhow::bail!(
                    "position snapshot frame {snapshot_index} for {position_id} already exists with different bytes"
                );
            }
            None if frames.len() == snapshot_index => {
                frames.push(PositionSnapshotFrame::new(restored, Some(blob.clone())));
            }
            None => {
                anyhow::bail!(
                    "position snapshot blob_ref {blob_ref} skips missing frame {}",
                    frames.len()
                );
            }
        }

        self.general.insert(blob_ref.to_string(), blob);
        Ok(())
    }

    fn snapshot_blob(&self, blob_ref: &str) -> Option<Bytes> {
        if let Some(blob) = self.general.get(blob_ref) {
            return Some(blob.clone());
        }

        self.position_snapshot_frame(blob_ref)?
            .encoded()
            .inspect_err(|e| log::warn!("Failed to encode position snapshot {blob_ref}: {e}"))
            .ok()
    }

    /// Creates a snapshot of the `position` state in the database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn snapshot_position_state(
        &mut self,
        position: &Position,
        ts_snapshot: UnixNanos,
        unrealized_pnl: Option<Money>,
        open_only: Option<bool>,
    ) -> anyhow::Result<()> {
        let open_only = open_only.unwrap_or(true);

        if open_only && !position.is_open() {
            return Ok(());
        }

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("snapshot position {}", position.id),
                database.snapshot_position_state(position, ts_snapshot, unrealized_pnl),
            )?;
        } else {
            log::warn!(
                "Cannot snapshot position state for {} (no database configured)",
                position.id
            );
        }

        Ok(())
    }

    /// Gets the serialized position snapshot frames for the `position_id`.
    ///
    /// Each element in the returned vector is one JSON-encoded [`Position`] snapshot,
    /// in the order they were taken. Frames that fail to serialize are skipped with a warning.
    #[must_use]
    pub fn position_snapshot_bytes(&self, position_id: &PositionId) -> Option<Vec<Vec<u8>>> {
        self.position_snapshots.get(position_id).map(|frames| {
            frames
                .iter()
                .filter_map(|frame| match frame.encoded() {
                    Ok(encoded) => Some(encoded.to_vec()),
                    Err(e) => {
                        log::warn!("Failed to encode position snapshot: {e}");
                        None
                    }
                })
                .collect()
        })
    }

    /// Returns the number of stored snapshot frames for the `position_id`.
    ///
    /// Returns `0` when no frames are stored. Does not allocate or copy frame bytes.
    #[must_use]
    pub fn position_snapshot_count(&self, position_id: &PositionId) -> usize {
        self.position_snapshots.get(position_id).map_or(0, Vec::len)
    }

    /// Returns how many times the frames stored for the `position_id` were replaced.
    ///
    /// Pair this with [`Self::position_snapshot_count`] to detect frame changes: settling or
    /// purging can replace the frames without moving the count, so the count alone is not
    /// enough to tell whether cached per-position aggregates are still current.
    #[must_use]
    pub fn position_snapshot_revision(&self, position_id: &PositionId) -> u64 {
        self.position_snapshot_revisions
            .get(position_id)
            .copied()
            .unwrap_or(0)
    }

    /// Returns the position snapshot at `index` for the original `position_id`.
    ///
    /// Index 0 is the first stored frame. Returns `None` when no frame exists at the index.
    #[must_use]
    pub fn position_snapshot_at_index(
        &self,
        position_id: &PositionId,
        index: usize,
    ) -> Option<&Position> {
        self.position_snapshots
            .get(position_id)?
            .get(index)
            .map(|frame| &frame.position)
    }

    /// Returns all position snapshots with the given optional filters.
    ///
    /// When `position_id` is `Some`, only snapshots for that position are returned.
    /// When `account_id` is `Some`, snapshots are filtered to that account.
    #[must_use]
    pub fn position_snapshots(
        &self,
        position_id: Option<&PositionId>,
        account_id: Option<&AccountId>,
    ) -> Vec<Position> {
        let frames: Box<dyn Iterator<Item = &PositionSnapshotFrame> + '_> = match position_id {
            Some(pid) => match self.position_snapshots.get(pid) {
                Some(v) => Box::new(v.iter()),
                None => Box::new(std::iter::empty()),
            },
            None => Box::new(self.position_snapshots.values().flat_map(|v| v.iter())),
        };

        let mut results: Vec<Position> = frames.map(|frame| frame.position.clone()).collect();

        if let Some(aid) = account_id {
            results.retain(|p| p.account_id == *aid);
        }

        results
    }

    /// Returns position snapshots for `position_id` starting from the `skip`th frame.
    ///
    /// Use this to read only newly appended snapshots when the caller already processed
    /// earlier frames. Returns an empty vector when at most `skip` frames are stored.
    #[must_use]
    pub fn position_snapshots_from(&self, position_id: &PositionId, skip: usize) -> Vec<Position> {
        let Some(frames) = self.position_snapshots.get(position_id) else {
            return Vec::new();
        };

        frames
            .iter()
            .skip(skip)
            .map(|frame| frame.position.clone())
            .collect()
    }

    /// Returns position snapshots for `position_id` for trade analysis. Expands frames from
    /// [`Self::settle_position_snapshots`] into their replayed closes when available.
    ///
    /// A settled frame without replayed closes contributes one snapshot holding the settled total.
    #[must_use]
    pub fn position_trade_snapshots(&self, position_id: &PositionId) -> Vec<Position> {
        self.position_snapshots
            .get(position_id)
            .into_iter()
            .flatten()
            .flat_map(|frame| {
                frame
                    .replayed_closes
                    .as_deref()
                    .unwrap_or_else(|| std::slice::from_ref(&frame.position))
            })
            .cloned()
            .collect()
    }

    /// Gets position snapshot IDs for the `instrument_id`.
    #[must_use]
    pub fn position_snapshot_ids(&self, instrument_id: &InstrumentId) -> AHashSet<PositionId> {
        self.position_snapshots
            .keys()
            .filter(|position_id| {
                self.positions
                    .get(position_id)
                    .is_some_and(|position| position.borrow().instrument_id == *instrument_id)
            })
            .copied()
            .collect()
    }

    /// Returns whether the realized PnL sum for `instrument_id` is known to fit in `Money`.
    ///
    /// A true result means none of the instrument's positions have snapshots and all use one
    /// currency, matching `currency` when supplied. A false result requires a full calculation.
    #[must_use]
    pub fn position_realized_pnl_is_bounded(
        &self,
        instrument_id: &InstrumentId,
        currency: Option<Currency>,
    ) -> bool {
        let Some(bound) = self
            .index
            .position_pnl_bounds
            .get(instrument_id)
            .and_then(Option::as_ref)
        else {
            return false;
        };

        self.index
            .instrument_positions
            .get(instrument_id)
            .is_some_and(|positions| bound.covers(currency, positions.len()))
    }

    pub(super) fn refresh_position_pnl_bound(&mut self, position: &Position) {
        let instrument_id = position.instrument_id;
        if let Some(bound) = self.index.position_pnl_bounds.get_mut(&instrument_id) {
            if self.position_snapshots.contains_key(&position.id)
                || bound.as_mut().is_some_and(|bound| !bound.include(position))
            {
                *bound = None;
            }
        } else {
            let bound = self.build_position_pnl_bound(&instrument_id);
            self.index.position_pnl_bounds.insert(instrument_id, bound);
        }
    }

    fn build_position_pnl_bound(&self, instrument_id: &InstrumentId) -> Option<PositionPnlBound> {
        let position_ids = self.index.instrument_positions.get(instrument_id)?;
        if !self.position_snapshot_ids(instrument_id).is_empty() {
            return None;
        }

        let mut bound = None;

        for position_id in position_ids {
            let position = self.positions.get(position_id)?.borrow();
            if position.instrument_id != *instrument_id || position.id != *position_id {
                return None;
            }

            let bound =
                bound.get_or_insert_with(|| PositionPnlBound::new(position.settlement_currency));
            if !bound.include(&position) {
                return None;
            }
        }

        bound
    }

    fn invalidate_position_pnl_bound(&mut self, position_id: &PositionId) {
        if let Some(position) = self.positions.get(position_id) {
            let instrument_id = position.borrow().instrument_id;
            self.index.position_pnl_bounds.insert(instrument_id, None);
        }
    }

    /// Iterates over original position IDs with retained snapshots in arbitrary order.
    ///
    /// Includes IDs whose snapshots were restored without a corresponding current position.
    pub fn position_snapshot_parent_ids(&self) -> impl Iterator<Item = &PositionId> {
        self.position_snapshots
            .iter()
            .filter(|(_, frames)| !frames.is_empty())
            .map(|(position_id, _)| position_id)
    }
}

fn snapshot_position_id(position_id: PositionId) -> PositionId {
    PositionId::new(format!("{}-{}", position_id.as_str(), UUID4::new()))
}

fn parse_position_snapshot_blob_ref(blob_ref: &str) -> anyhow::Result<(PositionId, usize)> {
    let Some(rest) = blob_ref.strip_prefix(CacheSnapshotRef::POSITION_PREFIX) else {
        anyhow::bail!("unsupported cache snapshot blob_ref {blob_ref}");
    };

    let Some((position_id, snapshot_index)) = rest.rsplit_once('/') else {
        anyhow::bail!("malformed position snapshot blob_ref {blob_ref}");
    };

    if position_id.is_empty() {
        anyhow::bail!("position snapshot blob_ref {blob_ref} has empty position id");
    }

    let snapshot_index = snapshot_index.parse::<usize>().map_err(|e| {
        anyhow::anyhow!("position snapshot blob_ref {blob_ref} has invalid frame index: {e}")
    })?;

    Ok((PositionId::new(position_id), snapshot_index))
}

fn decode_position_snapshot_blob(
    position_id: &PositionId,
    blob: &[u8],
) -> anyhow::Result<Position> {
    let snapshot = serde_json::from_slice::<Position>(blob)?;
    let expected_prefix = format!("{}-", position_id.as_str());

    let Some(snapshot_uuid) = snapshot.id.as_str().strip_prefix(&expected_prefix) else {
        anyhow::bail!(
            "position snapshot id {} does not match blob_ref position {position_id}",
            snapshot.id
        );
    };

    if UUID4::from_str(snapshot_uuid).is_err() {
        anyhow::bail!(
            "position snapshot id {} does not match blob_ref position {position_id}",
            snapshot.id
        );
    }

    Ok(snapshot)
}
