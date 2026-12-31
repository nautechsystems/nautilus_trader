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

//! Position snapshot types and fill-void correction preparation for
//! [`ExecutionEngine`](super::ExecutionEngine).

use std::rc::Rc;

use indexmap::IndexMap;
use nautilus_common::cache::CacheSnapshotRef;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    events::OrderFillVoided,
    identifiers::{PositionId, TradeId},
    position::{Position, PositionReplayEvent},
    types::{Money, Quantity},
};

/// Position state snapshot published to the `snapshots.position.{position_id}` topic.
#[derive(Clone, Debug)]
pub struct PositionStateSnapshot {
    /// The position state at the time of the snapshot.
    pub position: Position,
    /// The unrealized PnL for the position, when a current quote is available.
    pub unrealized_pnl: Option<Money>,
    /// UNIX timestamp (nanoseconds) when the snapshot was taken.
    pub ts_snapshot: UnixNanos,
}

/// Callback that anchors cache snapshot metadata in an external store.
pub type SnapshotAnchorer = Rc<dyn Fn(CacheSnapshotRef) -> anyhow::Result<()>>;

/// A position rebuilt by a fill void, with the quantity that correction removed.
///
/// `absorbed_prior_cycles` is set when the voided fill sits outside the current NETTING cycle
/// or, with replay retention enabled, the rebuild rolls back to fills from an earlier cycle.
/// The archive frames then no longer match the corrected history. `closed_cycles_pnl` holds the PnL of
/// whatever cycles the corrected history does close before the current one, which settles those
/// frames. It is `None` when no closed cycle precedes the current one, including when the
/// corrected history never goes flat or its only closed cycle is the current one.
///
/// Known limitation: a second correction to the same trade that revises only the voided
/// commission without changing cycle membership leaves the flag unset, and the settled frame keeps
/// the realized PnL banked by the first. No in-tree emitter produces that shape, since
/// reconciliation always advances the quantity and the adapters void a fill once.
pub(super) struct CorrectedPosition {
    pub(super) position: Position,
    pub(super) corrected_qty: Quantity,
    pub(super) absorbed_prior_cycles: bool,
    pub(super) closed_cycles_pnl: Option<Money>,
}

struct FillVoidFragment {
    position_id: PositionId,
    split_rank: u8,
    qty: Quantity,
    commission: Option<Money>,
}

#[derive(Clone, Copy)]
struct FillVoidAllocation {
    voided_qty: Quantity,
    commission_voided: Option<Money>,
}

pub(super) fn prepare_fill_void_positions(
    positions: &[Position],
    event: &OrderFillVoided,
    source_event_id: UUID4,
    carry_replay_events_on_reopen: bool,
) -> anyhow::Result<Vec<CorrectedPosition>> {
    let fragments = collect_fill_void_fragments(positions, event, source_event_id)?;
    let precision = fill_void_precision(&fragments, positions, event);
    let mut allocations = allocate_fill_void_quantities(&fragments, event, precision)?;

    if let Some(commission_voided) = event.commission_voided {
        allocate_fill_void_commissions(
            &mut allocations,
            &fragments,
            event.trade_id,
            commission_voided,
            precision,
        )?;
    }

    let mut corrected_positions = Vec::new();

    for (position_id, allocation) in allocations {
        if let Some(corrected) = rebuild_voided_position(
            positions,
            position_id,
            allocation,
            event,
            precision,
            carry_replay_events_on_reopen,
        )? {
            corrected_positions.push(corrected);
        }
    }

    Ok(corrected_positions)
}

fn collect_fill_void_fragments(
    positions: &[Position],
    event: &OrderFillVoided,
    source_event_id: UUID4,
) -> anyhow::Result<Vec<FillVoidFragment>> {
    let mut fragments = Vec::new();

    for position in positions {
        for replay_event in &position.replay_events {
            let PositionReplayEvent::Filled(fill) = replay_event else {
                continue;
            };

            if fill.client_order_id != event.client_order_id || fill.trade_id != event.trade_id {
                continue;
            }

            let split_rank = if fill.event_id == source_event_id {
                0
            } else if fill.causation_id == Some(source_event_id) {
                1
            } else {
                continue;
            };

            fragments.push(FillVoidFragment {
                position_id: position.id,
                split_rank,
                qty: fill.last_qty,
                commission: fill.commission,
            });
        }
    }

    anyhow::ensure!(
        !fragments.is_empty(),
        "no position fragments found for fill {}",
        event.trade_id
    );
    fragments.sort_by_key(|fragment| fragment.split_rank);
    Ok(fragments)
}

fn fill_void_precision(
    fragments: &[FillVoidFragment],
    positions: &[Position],
    event: &OrderFillVoided,
) -> u8 {
    fragments
        .iter()
        .map(|fragment| fragment.qty.precision)
        .chain(positions.iter().flat_map(|position| {
            position
                .fill_voids
                .iter()
                .filter(|record| {
                    (record.event.client_order_id, record.event.trade_id)
                        == (event.client_order_id, event.trade_id)
                })
                .map(|record| record.voided_qty.precision)
        }))
        .chain([event.voided_qty.precision])
        .max()
        .unwrap_or(event.voided_qty.precision)
}

fn allocate_fill_void_quantities(
    fragments: &[FillVoidFragment],
    event: &OrderFillVoided,
    precision: u8,
) -> anyhow::Result<IndexMap<PositionId, FillVoidAllocation>> {
    let mut allocations = IndexMap::<PositionId, FillVoidAllocation>::new();
    let mut remaining_qty = rescale_fill_void_qty(event.voided_qty, precision)?;
    for fragment in fragments.iter().rev() {
        if remaining_qty.is_zero() {
            break;
        }

        let qty = rescale_fill_void_qty(fragment.qty, precision)?;
        let removed = remaining_qty.min(qty);

        let allocation = allocations
            .entry(fragment.position_id)
            .or_insert(FillVoidAllocation {
                voided_qty: Quantity::zero(precision),
                commission_voided: None,
            });

        allocation.voided_qty = allocation
            .voided_qty
            .checked_add(removed)
            .ok_or_else(|| anyhow::anyhow!("position fill void allocation overflow"))?;
        remaining_qty = remaining_qty
            .checked_sub(removed)
            .ok_or_else(|| anyhow::anyhow!("position fill void quantity underflow"))?;
    }

    anyhow::ensure!(
        remaining_qty.is_zero(),
        "position fragments do not cover voided quantity for fill {}",
        event.trade_id
    );
    Ok(allocations)
}

fn allocate_fill_void_commissions(
    allocations: &mut IndexMap<PositionId, FillVoidAllocation>,
    fragments: &[FillVoidFragment],
    trade_id: TradeId,
    mut remaining_commission: Money,
    precision: u8,
) -> anyhow::Result<()> {
    for fragment in fragments.iter().rev() {
        if remaining_commission.is_zero() {
            break;
        }

        let Some(commission) = fragment.commission else {
            continue;
        };

        anyhow::ensure!(
            commission.currency == remaining_commission.currency,
            "position commission currency differs for fill {trade_id}",
        );

        let magnitude = remaining_commission.abs().min(commission.abs());
        let removed = if remaining_commission.is_negative() {
            -magnitude
        } else {
            magnitude
        };

        let allocation = allocations
            .entry(fragment.position_id)
            .or_insert(FillVoidAllocation {
                voided_qty: Quantity::zero(precision),
                commission_voided: None,
            });

        allocation.commission_voided =
            Some(allocation.commission_voided.map_or(Ok(removed), |total| {
                total
                    .checked_add(removed)
                    .ok_or_else(|| anyhow::anyhow!("position fill void commission overflow"))
            })?);

        remaining_commission = remaining_commission
            .checked_sub(removed)
            .ok_or_else(|| anyhow::anyhow!("position fill void commission underflow"))?;
    }

    anyhow::ensure!(
        remaining_commission.is_zero(),
        "position fragments do not cover voided commission for fill {trade_id}",
    );
    Ok(())
}

fn rebuild_voided_position(
    positions: &[Position],
    position_id: PositionId,
    allocation: FillVoidAllocation,
    event: &OrderFillVoided,
    precision: u8,
    carry_replay_events_on_reopen: bool,
) -> anyhow::Result<Option<CorrectedPosition>> {
    let FillVoidAllocation {
        voided_qty,
        commission_voided,
    } = allocation;

    if voided_qty.is_zero() {
        anyhow::bail!(
            "commission-only position correction requires authoritative reconciliation for fill {}",
            event.trade_id
        );
    }

    let prior = positions
        .iter()
        .find(|position| position.id == position_id)
        .ok_or_else(|| anyhow::anyhow!("position {position_id} is not cached"))?;
    let mut position = prior.clone();

    let previous = position
        .fill_voids
        .iter()
        .rev()
        .find(|record| {
            record.event.client_order_id == event.client_order_id
                && record.event.trade_id == event.trade_id
        })
        .map(|record| (record.voided_qty, record.commission_voided));

    if previous == Some((voided_qty, commission_voided)) {
        return Ok(None);
    }

    let prior_qty = previous.map_or(Quantity::zero(precision), |(qty, _)| qty);
    let prior_qty = rescale_fill_void_qty(prior_qty, precision)?;
    let corrected_qty = voided_qty
        .checked_sub(prior_qty)
        .ok_or_else(|| anyhow::anyhow!("stale position fill void quantity"))?;

    // `events` holds the fills since the position was last flat, because `apply_fill`
    // clears it when reopening from flat. A NETTING flip splits one fill across the
    // closing and reopening cycles under the same trade, so compare quantities rather
    // than presence: the correction reaches an earlier cycle once it exceeds what the
    // current cycle originally held. Earlier corrections have already shrunk the
    // fragments in `events` while `voided_qty` stays cumulative, so add back what this
    // position already voided. Read this before `apply_fill_void`, whose rebuild
    // re-derives `events` and can move that boundary.
    let current_cycle_qty = position
        .events
        .iter()
        .filter(|fill| {
            fill.client_order_id == event.client_order_id && fill.trade_id == event.trade_id
        })
        .try_fold(prior_qty, |total, fill| {
            let qty = rescale_fill_void_qty(fill.last_qty, precision)?;
            total
                .checked_add(qty)
                .ok_or_else(|| anyhow::anyhow!("position current cycle quantity overflow"))
        })?;

    let closed_cycles_pnl =
        position.apply_fill_void(event.clone(), voided_qty, commission_voided)?;
    let absorbed_prior_cycles = requires_snapshot_settlement(
        prior,
        &position,
        voided_qty,
        current_cycle_qty,
        carry_replay_events_on_reopen,
    );

    Ok(Some(CorrectedPosition {
        position,
        corrected_qty,
        absorbed_prior_cycles,
        closed_cycles_pnl,
    }))
}

fn rescale_fill_void_qty(qty: Quantity, precision: u8) -> anyhow::Result<Quantity> {
    qty.checked_rescale(precision)
        .ok_or_else(|| anyhow::anyhow!("fill void quantity rescaling overflow or precision loss"))
}

fn requires_snapshot_settlement(
    prior: &Position,
    rebuilt: &Position,
    voided_qty: Quantity,
    current_cycle_qty: Quantity,
    carry_replay_events_on_reopen: bool,
) -> bool {
    voided_qty > current_cycle_qty
        || (carry_replay_events_on_reopen
            && rebuilt.events.first().is_some_and(|opening| {
                !prior
                    .events
                    .iter()
                    .any(|fill| fill.event_id == opening.event_id)
            }))
}
