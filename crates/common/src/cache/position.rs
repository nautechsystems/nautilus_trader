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

use std::{cell::OnceCell, collections::BTreeMap, str::FromStr};

use ahash::{AHashMap, AHashSet};
use bytes::Bytes;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    identifiers::{AccountId, InstrumentId, PositionId},
    position::{Position, PositionReplayEvent},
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
///
/// `index` is the frame index in its `blob_ref`. It exceeds the frame's offset in the history when
/// earlier frames were settled into one or could not be restored.
#[derive(Debug)]
pub(super) struct PositionSnapshotFrame {
    index: usize,
    position: Position,
    encoded: OnceCell<Bytes>,
    replayed_closes: Option<Vec<Position>>,
}

impl PositionSnapshotFrame {
    fn new(index: usize, position: Position, encoded: Option<Bytes>) -> Self {
        Self {
            index,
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
    /// Adds no frame when the last one already archives the closed cycle in `position`, but writes
    /// that frame to the backing again. A backing can hold both after it stores the frame but not
    /// the position that replaces the cycle.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if serializing the snapshot or validating its cache entry fails, or the
    /// backing reports a DeFi currency integrity error.
    pub fn snapshot_position(&mut self, position: &Position) -> anyhow::Result<()> {
        if self.database.is_some() {
            return self.snapshot_position_encoded(position).map(drop);
        }

        if self.archived_position_cycle(position).is_none() {
            let (index, snapshot) = self.build_position_snapshot(position);
            self.store_position_snapshot(position.id, index, snapshot, None);
        }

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
        if let Some(frame) = self.archived_position_cycle(position) {
            let blob_ref = position_snapshot_blob_ref(position.id, frame.index);
            let encoded = frame.encoded()?;
            self.add(&blob_ref, encoded.clone())?;
            return Ok(CacheSnapshotRef::new(blob_ref, encoded));
        }

        let (index, snapshot) = self.build_position_snapshot(position);
        let blob_ref = position_snapshot_blob_ref(position.id, index);
        let encoded = self.persist_position_snapshot(&blob_ref, &snapshot)?;

        self.store_position_snapshot(position.id, index, snapshot, Some(encoded.clone()));

        Ok(CacheSnapshotRef::new(blob_ref, encoded))
    }

    /// Replaces the NETTING archive frames that the replay log of `position` covers with the cycles
    /// a correction rebuilt from it, worth `closed_cycles_pnl`.
    ///
    /// A correction that reaches an earlier cycle moves the boundaries those frames describe, so
    /// they cannot be reconciled and are settled into one frame instead. Pass `None` when no closed
    /// cycle in the log precedes the current one, which leaves no frame for the log.
    /// As with [`Self::purge_position`], the durable `cache://position-snapshots/...` entries
    /// stay in general cache state.
    ///
    /// The settled frame drops the fills and adjustments it copies from `position`, which belong to
    /// the current cycle rather than the settled ones, since consumers match frames to cycles by them.
    /// It keeps the current cycle's `position.trade_ids`. Earlier cycles' trade history remains
    /// in `position.replay_events`.
    ///
    /// The log can start after the oldest frame, since a restart restores every archived cycle but
    /// only the current cycle's fills. A frame stays when it identifies its fills or adjustments and
    /// the log holds none of them.
    ///
    /// Known limitation: this changes the archive only in memory, so loading the cache from the
    /// database restores the persisted frames, even when the correction leaves no archived cycle.
    pub fn settle_position_snapshots(
        &mut self,
        position: &Position,
        closed_cycles_pnl: Option<Money>,
    ) {
        let mut frames = self
            .position_snapshots
            .remove(&position.id)
            .unwrap_or_default();
        let last_index = frames.last().map(|frame| frame.index);

        let replayed_ids: AHashSet<_> = position
            .replay_events
            .iter()
            .filter_map(|event| match event {
                PositionReplayEvent::Filled(fill) => Some(fill.event_id),
                PositionReplayEvent::Adjusted(adjustment) => Some(adjustment.event_id),
                _ => None,
            })
            .collect();

        frames.retain(|frame| {
            let mut ids = position_cycle_event_ids(&frame.position).peekable();
            ids.peek().is_some() && !ids.any(|id| replayed_ids.contains(&id))
        });

        self.bump_position_snapshot_revision(position.id);
        if let Some(closed_cycles_pnl) = closed_cycles_pnl {
            self.invalidate_position_pnl_bound(&position.id);
            let index = next_position_snapshot_index(&frames).max(last_index.unwrap_or_default());
            let mut settled = copy_position_for_snapshot(position);
            settled.realized_pnl = Some(closed_cycles_pnl);
            settled.events.clear();
            settled.adjustments.clear();
            settled.fee_only_fill_id = None;
            let mut frame = PositionSnapshotFrame::new(index, settled, None);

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

            frames.push(frame);
        } else if last_index.is_some()
            && let Some(position) = self.positions.get(&position.id)
        {
            let instrument_id = position.borrow().instrument_id;
            self.index.position_pnl_bounds.remove(&instrument_id);
        }

        if !frames.is_empty() {
            self.position_snapshots.insert(position.id, frames);
        }
    }

    /// Removes the last frame when a fill void in `position` corrects the closed cycle it holds.
    ///
    /// An interrupted reopen leaves the closed cycle both archived and cached as `prior`.
    pub(super) fn remove_corrected_position_snapshot(
        &mut self,
        prior: &Position,
        position: &Position,
    ) {
        if position.fill_voids.len() <= prior.fill_voids.len()
            || self.archived_position_cycle(prior).is_none()
            || self.archived_position_cycle(position).is_some()
        {
            return;
        }

        if let Some(mut frames) = self.position_snapshots.remove(&position.id) {
            frames.pop();
            if !frames.is_empty() {
                self.position_snapshots.insert(position.id, frames);
            }

            self.bump_position_snapshot_revision(position.id);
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

    // Returns the last frame when it holds the same closed cycle as `position`
    fn archived_position_cycle(&self, position: &Position) -> Option<&PositionSnapshotFrame> {
        let frame = self.position_snapshots.get(&position.id)?.last()?;
        let archived = &frame.position;
        let is_same_cycle = position.is_closed()
            && archived.is_closed()
            && archived.realized_pnl == position.realized_pnl
            && position_cycle_event_ids(position).next().is_some()
            && position_cycle_event_ids(archived).eq(position_cycle_event_ids(position));

        is_same_cycle.then_some(frame)
    }

    fn build_position_snapshot(&self, position: &Position) -> (usize, Position) {
        let position_id = position.id;
        let mut index = self
            .position_snapshots
            .get(&position_id)
            .map_or(0, |frames| next_position_snapshot_index(frames));

        // Persisted entries outlive purged frames and include unreadable ones
        while self
            .general
            .contains_key(&position_snapshot_blob_ref(position_id, index))
        {
            index += 1;
        }

        (index, copy_position_for_snapshot(position))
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
        index: usize,
        snapshot: Position,
        encoded: Option<Bytes>,
    ) {
        log::debug!("Snapshot {snapshot}");

        self.invalidate_position_pnl_bound(&position_id);
        self.position_snapshots
            .entry(position_id)
            .or_default()
            .push(PositionSnapshotFrame::new(index, snapshot, encoded));
    }

    /// Replaces all frames with those of each cached position that has persisted entries.
    pub(super) fn restore_position_snapshots(&mut self) {
        let mut replaced = std::mem::take(&mut self.position_snapshots);

        for (position_id, blobs) in self.persisted_position_snapshots() {
            let expected = blobs
                .last_key_value()
                .map_or(0, |(snapshot_index, _)| snapshot_index.saturating_add(1));
            let mut frames = Vec::with_capacity(blobs.len());

            for (snapshot_index, blob) in blobs {
                match decode_position_snapshot_blob(&position_id, blob.as_ref()) {
                    Ok(snapshot) => frames.push(PositionSnapshotFrame::new(
                        snapshot_index,
                        snapshot,
                        Some(blob),
                    )),
                    Err(e) => log::error!(
                        "Cannot restore position snapshot {snapshot_index} for {position_id}: {e}"
                    ),
                }
            }

            if frames.len() < expected {
                log::error!(
                    "Restored {} of {expected} position snapshots for {position_id}, \
                    historical realized PnL is incomplete",
                    frames.len()
                );
            }

            if !frames.is_empty() {
                self.position_snapshots.insert(position_id, frames);
            }

            replaced.remove(&position_id);
            self.bump_position_snapshot_revision(position_id);
        }

        for position_id in replaced.into_keys() {
            self.bump_position_snapshot_revision(position_id);
        }
    }

    // Groups persisted entries by cached position, in index order
    fn persisted_position_snapshots(&self) -> AHashMap<PositionId, BTreeMap<usize, Bytes>> {
        let mut persisted: AHashMap<_, BTreeMap<_, _>> = AHashMap::new();

        for (blob_ref, blob) in &self.general {
            if !blob_ref.starts_with(CacheSnapshotRef::POSITION_PREFIX) {
                continue;
            }

            match parse_position_snapshot_blob_ref(blob_ref) {
                Ok((position_id, snapshot_index)) if self.positions.contains_key(&position_id) => {
                    persisted
                        .entry(position_id)
                        .or_default()
                        .insert(snapshot_index, blob.clone());
                }
                Ok(_) => {}
                Err(e) => log::error!("Cannot restore position snapshot: {e}"),
            }
        }

        persisted
    }

    fn position_snapshot_frame(&self, blob_ref: &str) -> Option<&PositionSnapshotFrame> {
        let (position_id, snapshot_index) = parse_position_snapshot_blob_ref(blob_ref).ok()?;

        let frames = self.position_snapshots.get(&position_id)?;
        find_position_snapshot_frame(frames, snapshot_index)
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
        let held = find_position_snapshot_frame(frames, snapshot_index);
        let next_index = next_position_snapshot_index(frames);

        match held {
            Some(existing) if existing.encoded()? == blob => {}
            Some(_) => {
                anyhow::bail!(
                    "position snapshot frame {snapshot_index} for {position_id} already exists with different bytes"
                );
            }
            None if next_index == snapshot_index => {
                frames.push(PositionSnapshotFrame::new(
                    snapshot_index,
                    restored,
                    Some(blob.clone()),
                ));
            }
            None => {
                anyhow::bail!(
                    "position snapshot blob_ref {blob_ref} skips missing frame {next_index}"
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

fn copy_position_for_snapshot(position: &Position) -> Position {
    let mut copied_position = position.clone_for_snapshot();
    copied_position.id = snapshot_position_id(position.id);
    copied_position
}

fn position_cycle_event_ids(position: &Position) -> impl Iterator<Item = UUID4> + '_ {
    position
        .events
        .iter()
        .map(|fill| fill.event_id)
        .chain(position.fee_only_fill_id())
        .chain(
            position
                .adjustments
                .iter()
                .map(|adjustment| adjustment.event_id),
        )
}

fn next_position_snapshot_index(frames: &[PositionSnapshotFrame]) -> usize {
    frames.last().map_or(0, |frame| frame.index + 1)
}

fn find_position_snapshot_frame(
    frames: &[PositionSnapshotFrame],
    index: usize,
) -> Option<&PositionSnapshotFrame> {
    let offset = frames
        .binary_search_by_key(&index, |frame| frame.index)
        .ok()?;
    frames.get(offset)
}

fn position_snapshot_blob_ref(position_id: PositionId, snapshot_index: usize) -> String {
    format!(
        "{}{position_id}/{snapshot_index}",
        CacheSnapshotRef::POSITION_PREFIX
    )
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

    let position_id = PositionId::new_checked(position_id)?;

    // Aliases such as `/01` would otherwise share an index with the entry the cache wrote
    if position_snapshot_blob_ref(position_id, snapshot_index) != blob_ref {
        anyhow::bail!("position snapshot blob_ref {blob_ref} has non-canonical frame index");
    }

    Ok((position_id, snapshot_index))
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
