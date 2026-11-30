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

//! Position-state reconciliation.
//!
//! Position simulation, partial-window fill reconstruction, mass-status processing,
//! and final position-match checks. The core invariant maintained here is that the
//! reconstructed position matches the venue's reported position within tolerance
//! (default 0.01%) after reconciliation is applied.

use indexmap::{IndexMap, IndexSet};
use nautilus_common::cache::Cache;
use nautilus_core::{UnixNanos, correctness::CorrectnessResult};
use nautilus_model::{
    enums::{
        AvgPxReconciliation, LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce,
    },
    events::OrderFilled,
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::Order,
    position::Position,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{Money, Price, Quantity, fixed::FIXED_PRECISION},
};
use rust_decimal::{Decimal, RoundingStrategy};
use ustr::Ustr;

use super::{
    RECONCILIATION_ORDER_TAG,
    ids::{create_synthetic_trade_id, create_synthetic_venue_order_id},
    reconciliation_price,
    types::{FillAdjustmentResult, FillSnapshot, ReconciliationResult, VenuePositionSnapshot},
};

const DEFAULT_TOLERANCE: Decimal = Decimal::from_parts(1, 0, 0, false, 4); // 0.0001
const LIFECYCLE_REPLACEMENT: &str = "nautilus.reconciliation_lifecycle_replacement";

/// Process fill reports from a mass status for position reconciliation.
///
/// This is the main entry point for position reconciliation. It:
/// 1. Extracts fills and position for the given instrument
/// 2. Detects position discrepancies
/// 3. Returns adjusted order/fill reports ready for processing
///
/// # Errors
///
/// Returns an error if synthetic report creation fails.
pub fn process_mass_status_for_reconciliation(
    mass_status: &ExecutionMassStatus,
    instrument: &InstrumentAny,
    tolerance: Option<Decimal>,
) -> anyhow::Result<ReconciliationResult> {
    process_mass_status_for_reconciliation_inner(mass_status, instrument, tolerance, true, None)
}

/// Process fill reports from a mass status for startup position reconciliation.
///
/// Behaves as [`process_mass_status_for_reconciliation`], except that a linear synthetic opening
/// is repriced when replaying it in the order [`mass_status_replay_fills`] queues the fills
/// misses the reported average. `order_venue_ids` holds the venue order ID histories the client
/// reports for replaced orders.
///
/// # Errors
///
/// Returns an error if synthetic report creation fails.
pub fn process_mass_status_for_reconciliation_with_venue_order_ids(
    mass_status: &ExecutionMassStatus,
    instrument: &InstrumentAny,
    tolerance: Option<Decimal>,
    order_venue_ids: &IndexMap<ClientOrderId, Vec<VenueOrderId>>,
) -> anyhow::Result<ReconciliationResult> {
    process_mass_status_for_reconciliation_inner(
        mass_status,
        instrument,
        tolerance,
        true,
        Some(order_venue_ids),
    )
}

/// Process fill reports without generating synthetic order or fill reports.
///
/// Non-generating adjustments, such as filtering completed position lifecycles, are still applied.
///
/// # Errors
///
/// Returns an error if report processing fails.
pub fn process_mass_status_for_reconciliation_without_synthetic_reports(
    mass_status: &ExecutionMassStatus,
    instrument: &InstrumentAny,
    tolerance: Option<Decimal>,
) -> anyhow::Result<ReconciliationResult> {
    process_mass_status_for_reconciliation_inner(mass_status, instrument, tolerance, false, None)
}

fn process_mass_status_for_reconciliation_inner(
    mass_status: &ExecutionMassStatus,
    instrument: &InstrumentAny,
    tolerance: Option<Decimal>,
    generate_synthetic_reports: bool,
    order_venue_ids: Option<&IndexMap<ClientOrderId, Vec<VenueOrderId>>>,
) -> anyhow::Result<ReconciliationResult> {
    let instrument_id = instrument.id();
    let account_id = mass_status.account_id;
    let tol = tolerance.unwrap_or(DEFAULT_TOLERANCE);
    let divides_notional_by_price = instrument
        .instrument_class()
        .divides_notional_by_price(instrument.is_inverse());

    let position_reports = mass_status.position_reports();

    let venue_position = match position_reports.get(&instrument_id).and_then(|r| r.first()) {
        Some(report) if report.avg_px_open.is_some() => position_report_to_snapshot(report),
        _ => {
            // Preserve real history when the report cannot price synthetic recovery
            return Ok(extract_instrument_reports(mass_status, instrument_id));
        }
    };

    let extracted =
        extract_fills_for_instrument(mass_status, instrument_id, divides_notional_by_price);
    let fill_snapshots = extracted.snapshots;
    let mut order_map = extracted.orders;
    let mut fill_map = extracted.fills;
    let mut order_only_ids = IndexSet::new();
    let mut order_only_fill_keys = IndexSet::new();
    let mut lifecycle_replacements = IndexMap::new();

    if fill_snapshots.is_empty() {
        return Ok(ReconciliationResult {
            orders: order_map,
            fills: fill_map,
            order_only_ids,
            order_only_fill_keys,
            lifecycle_replacements,
        });
    }

    let mut result = adjust_fills_for_partial_window(
        &fill_snapshots,
        &venue_position,
        tol,
        divides_notional_by_price,
        Some(inverse_reconciliation_price_ceiling(instrument)),
    );

    if generate_synthetic_reports
        && divides_notional_by_price
        && venue_position.avg_px_reconciliation == AvgPxReconciliation::Match
    {
        let opening = match &mut result {
            FillAdjustmentResult::AddSyntheticOpening {
                synthetic_fill,
                existing_fills,
            } => Some((synthetic_fill, existing_fills.as_slice())),
            FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill } => {
                Some((synthetic_fill, &[][..]))
            }
            _ => None,
        };

        if let Some((fill, fills)) = opening
            && !match_inverse_opening_fill(fill, fills, &venue_position, tol, instrument)
        {
            result = FillAdjustmentResult::NoAdjustment;
        }
    }

    if let Some(order_venue_ids) = order_venue_ids
        && !divides_notional_by_price
        && venue_position.avg_px_reconciliation == AvgPxReconciliation::Match
        && let FillAdjustmentResult::AddSyntheticOpening { synthetic_fill, .. } = &mut result
        && let Some(replay_fills) =
            replay_fill_snapshots(&order_map, &fill_map, Some(order_venue_ids))
    {
        reprice_linear_opening(
            synthetic_fill,
            &replay_fills,
            &venue_position,
            tol,
            instrument,
        );
    }

    match result {
        FillAdjustmentResult::NoAdjustment => {}

        FillAdjustmentResult::AddSyntheticOpening { synthetic_fill, .. }
            if generate_synthetic_reports =>
        {
            let venue_order_id = create_synthetic_venue_order_id(&synthetic_fill, instrument_id);

            let order = create_synthetic_order_report(
                &synthetic_fill,
                account_id,
                instrument_id,
                instrument,
                venue_order_id,
            )?;
            let fill = create_synthetic_fill_report(
                &synthetic_fill,
                account_id,
                instrument_id,
                instrument,
                venue_order_id,
            )?;

            order_map.insert(venue_order_id, order);
            fill_map.entry(venue_order_id).or_default().insert(0, fill);
        }

        FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill }
            if generate_synthetic_reports =>
        {
            let venue_order_id = create_synthetic_venue_order_id(&synthetic_fill, instrument_id);

            let order = create_synthetic_order_report(
                &synthetic_fill,
                account_id,
                instrument_id,
                instrument,
                venue_order_id,
            )?;
            let fill = create_synthetic_fill_report(
                &synthetic_fill,
                account_id,
                instrument_id,
                instrument,
                venue_order_id,
            )?;

            // Preserve reported orders for replay deduplication, their prior fills
            // must not add exposure on top of the synthetic fill.
            order_only_ids.extend(order_map.keys().copied());
            fill_map.retain(|id, _| order_only_ids.contains(id));
            lifecycle_replacements.insert(instrument_id, venue_order_id);
            order_map.insert(venue_order_id, order);
            fill_map.insert(venue_order_id, vec![fill]);
        }

        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts,
            current_lifecycle_fills: _,
        } => {
            // Drop orders filled entirely before the current lifecycle. A spanning order keeps
            // its earlier fills as order-only: they settle its filled quantity, not the position
            fill_map.retain(|_, fills| {
                if !fills
                    .iter()
                    .any(|f| f.ts_event.as_u64() > last_zero_crossing_ts)
                {
                    return false;
                }
                order_only_fill_keys.extend(
                    fills
                        .iter()
                        .filter(|f| f.ts_event.as_u64() <= last_zero_crossing_ts)
                        .map(|f| (f.account_id, f.instrument_id, f.trade_id)),
                );
                true
            });

            // Keep only orders that have fills or are still working
            order_map.retain(|id, order| {
                fill_map.contains_key(id)
                    || !matches!(
                        order.order_status,
                        OrderStatus::Denied
                            | OrderStatus::Rejected
                            | OrderStatus::Canceled
                            | OrderStatus::Expired
                            | OrderStatus::Filled
                    )
            });
        }

        FillAdjustmentResult::AddSyntheticOpening { .. }
        | FillAdjustmentResult::ReplaceCurrentLifecycle { .. } => {}
    }

    Ok(ReconciliationResult {
        orders: order_map,
        fills: fill_map,
        order_only_ids,
        order_only_fill_keys,
        lifecycle_replacements,
    })
}

/// Adjust fills for partial reconciliation window to handle incomplete position lifecycles.
///
/// This function analyzes fills and determines if adjustments are needed when the reconciliation
/// window doesn't capture the complete position history (missing opening fills).
/// `divides_notional_by_price` selects inverse averaging, as in [`simulate_position`].
///
/// # Returns
///
/// Returns `FillAdjustmentResult` indicating what adjustments (if any) are needed.
#[must_use]
pub(super) fn adjust_fills_for_partial_window(
    fills: &[FillSnapshot],
    venue_position: &VenuePositionSnapshot,
    tolerance: Decimal,
    divides_notional_by_price: bool,
    max_px: Option<Decimal>,
) -> FillAdjustmentResult {
    if fills.is_empty() || venue_position.qty == Decimal::ZERO {
        return FillAdjustmentResult::NoAdjustment;
    }

    let zero_crossings = detect_zero_crossings(fills);

    // Focus on the current lifecycle after the last zero-crossing
    if let Some(&last_zero_crossing_ts) = zero_crossings.last() {
        // Find the last zero-crossing that lands on FLAT (qty==0)
        // This separates lifecycles; flips within a lifecycle don't count
        let mut last_flat_crossing = None;
        let mut running_qty = Decimal::ZERO;
        for (index, fill) in fills.iter().enumerate() {
            let prev_qty = running_qty;
            running_qty += Decimal::from(fill.direction()) * fill.qty;
            if prev_qty != Decimal::ZERO && running_qty == Decimal::ZERO {
                last_flat_crossing = Some(index);
            }
        }

        let lifecycle_boundary_ts =
            last_flat_crossing.map_or(last_zero_crossing_ts, |index| fills[index].ts_event);

        // A timestamp cutoff would drop a reopening fill tied with a flat close
        if divides_notional_by_price
            && let Some(index) = last_flat_crossing
            && fills
                .get(index + 1)
                .is_some_and(|fill| fill.ts_event == lifecycle_boundary_ts)
        {
            return FillAdjustmentResult::NoAdjustment;
        }

        // Get fills from current lifecycle (after lifecycle boundary)
        let current_lifecycle_fills: Vec<FillSnapshot> = fills
            .iter()
            .filter(|f| f.ts_event > lifecycle_boundary_ts)
            .cloned()
            .collect();

        let Some(first_fill) = current_lifecycle_fills.first() else {
            return FillAdjustmentResult::NoAdjustment;
        };

        let (current_qty, current_value) =
            simulate_position(&current_lifecycle_fills, divides_notional_by_price);

        if check_position_match(current_qty, current_value, venue_position, tolerance) {
            // Current lifecycle matches - filter out old lifecycles
            return FillAdjustmentResult::FilterToCurrentLifecycle {
                last_zero_crossing_ts: lifecycle_boundary_ts,
                current_lifecycle_fills,
            };
        }

        // Current lifecycle doesn't match - replace with synthetic fill
        let synthetic_fill = FillSnapshot::new(
            first_fill.venue_order_id,
            position_to_order_side(venue_position.side),
            venue_position.qty,
            venue_position.avg_px,
            first_fill.ts_event.saturating_sub(1), // Timestamp before first fill
        );

        return FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill };
    }

    let (oldest_qty, oldest_value) = simulate_position(fills, divides_notional_by_price);
    if check_position_match(oldest_qty, oldest_value, venue_position, tolerance) {
        return FillAdjustmentResult::NoAdjustment;
    }

    // Use the simulated position as current and the venue position as target
    let oldest_avg_px = if oldest_qty == Decimal::ZERO {
        None
    } else {
        Some(oldest_value / oldest_qty.abs())
    };

    let Some(synthetic_fill) = synthetic_opening_fill(
        fills,
        oldest_qty,
        oldest_avg_px,
        venue_position,
        tolerance,
        divides_notional_by_price,
        max_px,
    ) else {
        return FillAdjustmentResult::NoAdjustment;
    };

    FillAdjustmentResult::AddSyntheticOpening {
        synthetic_fill,
        existing_fills: fills.to_vec(),
    }
}

fn synthetic_opening_fill(
    fills: &[FillSnapshot],
    window_qty: Decimal,
    window_avg_px: Option<Decimal>,
    venue_position: &VenuePositionSnapshot,
    tolerance: Decimal,
    divides_notional_by_price: bool,
    max_px: Option<Decimal>,
) -> Option<FillSnapshot> {
    let opening_qty = venue_position.signed_qty() - window_qty;
    if opening_qty.is_zero() {
        return None;
    }

    let first_fill = fills.first()?;

    let side = if opening_qty > Decimal::ZERO {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };

    let mut fill = FillSnapshot::new(
        first_fill.venue_order_id,
        side,
        opening_qty.abs(),
        window_avg_px.unwrap_or(venue_position.avg_px),
        first_fill.ts_event.saturating_sub(1),
    );

    fill.px = match venue_position.avg_px_reconciliation {
        AvgPxReconciliation::OpeningOnly => venue_position.avg_px,
        AvgPxReconciliation::Match if divides_notional_by_price => {
            if window_qty.is_sign_negative() == venue_position.signed_qty().is_sign_negative()
                && let Some(window_avg_px) = window_avg_px
                && keeps_current_avg_px(
                    window_avg_px,
                    Some(venue_position.avg_px),
                    AvgPxReconciliation::Match,
                    venue_position.avg_px_precision,
                )
                && inverse_opening_matches(&fill, fills, venue_position, tolerance)
            {
                return Some(fill);
            }

            inverse_synthetic_opening_price(fills, venue_position, max_px)?
        }
        AvgPxReconciliation::Match => calculate_reconciliation_price(
            window_qty,
            window_avg_px,
            venue_position.signed_qty(),
            Some(venue_position.avg_px),
            AvgPxReconciliation::Match,
            venue_position.avg_px_precision,
            false,
        )?,
    };

    Some(fill)
}

fn match_inverse_opening_fill(
    fill: &mut FillSnapshot,
    existing_fills: &[FillSnapshot],
    venue_position: &VenuePositionSnapshot,
    tolerance: Decimal,
    instrument: &InstrumentAny,
) -> bool {
    let Ok(quantity) = Quantity::from_decimal_dp(fill.qty, instrument.size_precision()) else {
        return false;
    };

    if quantity.as_decimal() != fill.qty {
        return false;
    }

    let Some(px) = bound_inverse_reconciliation_price(fill.px, instrument) else {
        return false;
    };

    fill.px = px;

    inverse_opening_matches(fill, existing_fills, venue_position, tolerance)
}

fn inverse_opening_matches(
    opening: &FillSnapshot,
    fills: &[FillSnapshot],
    venue_position: &VenuePositionSnapshot,
    tolerance: Decimal,
) -> bool {
    let fills = std::iter::once(opening).chain(fills);
    let (qty, value) = simulate_position(fills, true);
    check_position_match(qty, value, venue_position, tolerance)
}

fn inverse_synthetic_opening_price(
    fills: &[FillSnapshot],
    venue_position: &VenuePositionSnapshot,
    max_px: Option<Decimal>,
) -> Option<Decimal> {
    let mut qty = venue_position.signed_qty();
    let mut avg_px = Some(venue_position.avg_px);

    // Undo the fills in replay order backwards, since reductions retain the prior average
    for fill in fills.iter().rev() {
        let fill_qty = Decimal::from(fill.direction()) * fill.qty;
        let prior_qty = qty - fill_qty;
        if prior_qty.is_zero() || prior_qty.is_sign_negative() != qty.is_sign_negative() {
            // Closing or flipping erases the average of the earlier position
            return None;
        }

        if fill_qty.is_sign_negative() == qty.is_sign_negative() {
            // The known fill and the earlier position together produce the later average
            avg_px = avg_px.and_then(|avg_px| {
                calculate_reconciliation_price(
                    fill_qty,
                    Some(fill.px),
                    qty,
                    Some(avg_px),
                    AvgPxReconciliation::Match,
                    None,
                    true,
                )
            });
        }

        qty = prior_qty;
    }

    avg_px.filter(|px| *px > Decimal::ZERO).or(max_px)
}

/// Returns the fills each order report replays at startup, in the order startup queues them.
///
/// A report superseded in `order_venue_ids` replays with its replacement: the replacement queues
/// the fills of every venue order ID in its history, oldest first. Startup then sorts the queue
/// by event time, so fills sharing a timestamp keep this order.
#[must_use]
pub fn mass_status_replay_fills<'a>(
    order_reports: &'a IndexMap<VenueOrderId, OrderStatusReport>,
    fill_reports: &'a IndexMap<VenueOrderId, Vec<FillReport>>,
    order_venue_ids: Option<&IndexMap<ClientOrderId, Vec<VenueOrderId>>>,
) -> Vec<(&'a OrderStatusReport, Vec<&'a FillReport>)> {
    order_reports
        .values()
        .filter_map(|report| {
            let history = report
                .client_order_id
                .and_then(|id| order_venue_ids.and_then(|histories| histories.get(&id)));

            if history.is_some_and(|ids| ids.last() != Some(&report.venue_order_id)) {
                return None;
            }

            let fills = history
                .map_or(std::slice::from_ref(&report.venue_order_id), Vec::as_slice)
                .iter()
                .filter_map(|id| fill_reports.get(id))
                .flatten()
                .collect();

            Some((report, fills))
        })
        .collect()
}

/// Returns the fills of an instrument in startup replay order, or `None` when startup infers a
/// fill the reports do not carry.
fn replay_fill_snapshots(
    order_reports: &IndexMap<VenueOrderId, OrderStatusReport>,
    fill_reports: &IndexMap<VenueOrderId, Vec<FillReport>>,
    order_venue_ids: Option<&IndexMap<ClientOrderId, Vec<VenueOrderId>>>,
) -> Option<Vec<FillSnapshot>> {
    let mut snapshots = Vec::new();

    for (report, fills) in mass_status_replay_fills(order_reports, fill_reports, order_venue_ids) {
        // Startup infers a fill for any filled quantity the fill reports leave uncovered
        let filled_qty: Decimal = fills.iter().map(|fill| fill.last_qty.as_decimal()).sum();

        if filled_qty != report.filled_qty.as_decimal() {
            return None;
        }

        snapshots.extend(fills.into_iter().map(|fill| {
            let side = order_reports
                .get(&fill.venue_order_id)
                .and_then(|order| order.order_side)
                .unwrap_or(fill.order_side);

            FillSnapshot::new(
                fill.venue_order_id,
                side,
                fill.last_qty.into(),
                fill.last_px.into(),
                fill.ts_event.as_u64(),
            )
        }));
    }

    snapshots.sort_by_key(|fill| fill.ts_event);
    Some(snapshots)
}

/// Reprices a linear synthetic opening whose startup replay misses the reported average.
///
/// The opening keeps its price whenever replaying it ahead of `replay_fills` already restores the
/// report, and when no price can.
fn reprice_linear_opening(
    opening: &mut FillSnapshot,
    replay_fills: &[FillSnapshot],
    venue_position: &VenuePositionSnapshot,
    tolerance: Decimal,
    instrument: &InstrumentAny,
) {
    let restores_report = |px: Decimal| {
        let mut opening = opening.clone();
        opening.px = synthetic_fill_price(px, instrument).ok()?.as_decimal();
        let fills = std::iter::once(&opening).chain(replay_fills);
        let (qty, value) = simulate_position(fills, false);
        check_position_match(qty, value, venue_position, tolerance).then_some(opening.px)
    };

    // An opening that cannot be emitted fails the adjustment, and startup then reconciles the
    // reported fills alone.
    if synthetic_fill_price(opening.px, instrument).is_err()
        || restores_report(opening.px).is_some()
    {
        return;
    }

    let Ok(quantity) = Quantity::from_decimal_dp(opening.qty, instrument.size_precision()) else {
        return;
    };

    if quantity.as_decimal() != opening.qty {
        return;
    }

    if let Some(px) = linear_opening_price_range(opening, replay_fills, venue_position, tolerance)
        .and_then(|range| representable_price(range, instrument))
        .and_then(restores_report)
    {
        opening.px = px;
    }
}

/// Returns the opening prices whose replay ahead of `fills` lands within the price tolerance of
/// the reported average, as `(lowest, exact, highest)`.
///
/// While the opening stays open, each increase re-weights the average and each reduction keeps
/// it, so the replayed average is `base + weight * opening_px`. Returns `None` when the fills
/// close or flip the opening, which erases its price from the average.
fn linear_opening_price_range(
    opening: &FillSnapshot,
    fills: &[FillSnapshot],
    venue_position: &VenuePositionSnapshot,
    tolerance: Decimal,
) -> Option<(Decimal, Decimal, Decimal)> {
    let direction = Decimal::from(opening.direction());
    let mut qty = opening.qty;
    let mut base = Decimal::ZERO;
    let mut weight = Decimal::ONE;

    for fill in fills {
        if Decimal::from(fill.direction()) == direction {
            let total_qty = qty.checked_add(fill.qty)?;
            base = qty
                .checked_mul(base)?
                .checked_add(fill.qty.checked_mul(fill.px)?)?
                .checked_div(total_qty)?;
            weight = qty.checked_mul(weight)?.checked_div(total_qty)?;
            qty = total_qty;
        } else if fill.qty < qty {
            qty -= fill.qty;
        } else {
            return None;
        }
    }

    // The widest difference `position_prices_match` accepts for the reported average
    let unit = venue_position
        .avg_px_precision
        .and_then(|precision| Decimal::try_new(1, u32::from(precision)).ok())
        .unwrap_or(Decimal::ZERO);
    let allowance = tolerance
        .checked_mul(venue_position.avg_px.abs())?
        .checked_add(unit)?;
    let solve = |avg_px: Decimal| avg_px.checked_sub(base)?.checked_div(weight);

    Some((
        solve(venue_position.avg_px.checked_sub(allowance)?)?,
        solve(venue_position.avg_px)?,
        solve(venue_position.avg_px.checked_add(allowance)?)?,
    ))
}

/// Returns the price nearest `exact` within `lowest..=highest` that a synthetic fill can carry,
/// preferring the instrument's price precision.
///
/// The opening predates the reconciliation window, so today's minimum price and tick size do not
/// bound it.
fn representable_price(
    (lowest, exact, highest): (Decimal, Decimal, Decimal),
    instrument: &InstrumentAny,
) -> Option<Decimal> {
    let highest = cap_price_at_instrument_max(
        highest.min(inverse_reconciliation_price_ceiling(instrument)),
        instrument,
    );
    let in_range = |px: &Decimal| *px > Decimal::ZERO && lowest <= *px && *px <= highest;

    (instrument.price_precision()..=FIXED_PRECISION).find_map(|precision| {
        let precision = u32::from(precision);
        let smallest = Decimal::new(1, precision);
        let px = exact.max(lowest).max(smallest).min(highest);

        [
            px.round_dp(precision),
            px.round_dp_with_strategy(precision, RoundingStrategy::ToNegativeInfinity),
            px.round_dp_with_strategy(precision, RoundingStrategy::ToPositiveInfinity),
        ]
        .into_iter()
        .find(in_range)
    })
}

/// Returns the price a synthetic fill report carries for `px`.
fn synthetic_fill_price(px: Decimal, instrument: &InstrumentAny) -> CorrectnessResult<Price> {
    reconciliation_price(cap_price_at_instrument_max(px, instrument), instrument)
}

/// Check if a cached position matches the venue position report within tolerance.
///
/// Compares the cached signed quantity against the venue-reported signed quantity,
/// allowing a single-unit tolerance at the instrument's size precision when provided.
///
/// # Returns
///
/// Returns `true` when positions match (within tolerance), `false` otherwise. Logs
/// a debug message when values differ but fall within tolerance, and a warning
/// when they fail to reconcile.
pub fn check_position_reconciliation(
    report: &PositionStatusReport,
    cached_signed_qty: Decimal,
    size_precision: Option<u8>,
) -> bool {
    let venue_signed_qty = report.signed_decimal_qty;

    if venue_signed_qty == Decimal::ZERO && cached_signed_qty == Decimal::ZERO {
        return true;
    }

    if let Some(precision) = size_precision
        && is_within_single_unit_tolerance(cached_signed_qty, venue_signed_qty, precision)
    {
        log::debug!(
            "Position for {} within tolerance: cached={}, venue={}",
            report.instrument_id,
            cached_signed_qty,
            venue_signed_qty
        );
        return true;
    }

    if cached_signed_qty == venue_signed_qty {
        return true;
    }

    log::warn!(
        "Position discrepancy for {}: cached={}, venue={}",
        report.instrument_id,
        cached_signed_qty,
        venue_signed_qty
    );

    false
}

/// Returns whether a fill report predates a synthetic correction for its instrument and account.
///
/// The venue position report behind that correction already includes the fill, so applying it
/// to the position would count the execution twice.
#[must_use]
pub fn fill_precedes_snapshot_reconciled_position(cache: &Cache, report: &FillReport) -> bool {
    cache
        .positions_refs(
            None,
            Some(&report.instrument_id),
            None,
            Some(&report.account_id),
            None,
        )
        .into_iter()
        .any(|position| {
            fill_precedes_reconciled_position(cache, &position, report.trade_id, report.ts_event)
        })
}

pub(crate) fn fill_precedes_reconciled_position(
    cache: &Cache,
    position: &Position,
    trade_id: TradeId,
    ts_event: UnixNanos,
) -> bool {
    snapshot_covering_fill(cache, position, trade_id, ts_event).is_some()
}

pub(crate) fn snapshot_covering_fill<'a>(
    cache: &Cache,
    position: &'a Position,
    trade_id: TradeId,
    ts_event: UnixNanos,
) -> Option<&'a OrderFilled> {
    if position.trade_ids.contains(&trade_id) {
        return None;
    }

    position
        .events
        .iter()
        .rev()
        .find(|fill| ts_event < fill.ts_event && is_synthetic_position_fill(cache, fill))
}

pub(crate) fn is_synthetic_position_fill(cache: &Cache, fill: &OrderFilled) -> bool {
    cache.order(&fill.client_order_id).is_some_and(|order| {
        order.tags().is_some_and(|tags| {
            tags.iter()
                .any(|tag| tag.as_str() == RECONCILIATION_ORDER_TAG)
        })
    })
}

/// Records that this synthetic opening starts a replacement lifecycle.
pub fn mark_lifecycle_replacement_fill(fill: &mut OrderFilled) {
    fill.info
        .get_or_insert_with(Default::default)
        .insert(Ustr::from(LIFECYCLE_REPLACEMENT), Ustr::from("true"));
}

pub(crate) fn is_lifecycle_replacement_fill(fill: &OrderFilled) -> bool {
    fill.info
        .as_ref()
        .is_some_and(|info| info.contains_key(&Ustr::from(LIFECYCLE_REPLACEMENT)))
}

/// Caps a price at the instrument's maximum price.
///
/// Reconciliation derives synthetic prices by dividing a notional by a
/// quantity; when that quantity is a dust rounding residual the result blows up
/// far above the instrument's tradeable range. Capping at `max_price` keeps
/// synthetic reports, and the positions derived from them, within range.
/// Because the blown-up price always pairs with a dust quantity (the
/// denominator) the PnL impact is negligible. Only the upper bound is enforced:
/// the blow-up is always on the high side, so the lower bound is left untouched
/// and legitimate negative-price and zero-cost fills pass through unchanged. A
/// missing `max_price` leaves the price unmodified.
///
/// The cap is `max_price` floored to the instrument's price precision, so that
/// rebuilding a `Price` at that precision (which rounds) cannot lift the result
/// back above `max_price`. For example a 2 dp instrument with `max_price = 0.999`
/// caps at `0.99`, since `0.999` (or any value in `(0.99, 1.00)`) rebuilt at 2 dp
/// would round to `1.00`.
pub(super) fn cap_price_at_instrument_max(px: Decimal, instrument: &InstrumentAny) -> Decimal {
    let Some(max) = instrument.max_price() else {
        return px;
    };
    let cap = max.as_decimal().round_dp_with_strategy(
        u32::from(instrument.price_precision()),
        RoundingStrategy::ToZero,
    );
    px.min(cap)
}

/// Returns the maximum synthetic fill price for an inverse instrument.
#[must_use]
pub fn inverse_reconciliation_price_ceiling(instrument: &InstrumentAny) -> Decimal {
    instrument
        .max_price()
        .unwrap_or_else(|| Price::max(instrument.price_precision()))
        .as_decimal()
}

/// Returns the representable inverse fill price within the instrument's price bounds.
///
/// Check the resulting entry average when using the bounded price for reconciliation.
#[must_use]
pub fn bound_inverse_reconciliation_price(
    px: Decimal,
    instrument: &InstrumentAny,
) -> Option<Decimal> {
    if px <= Decimal::ZERO {
        return None;
    }

    let min_px = instrument.min_price().map(|min| min.as_decimal());
    let px = min_px.map_or(px, |min| px.max(min));
    let px = cap_price_at_instrument_max(
        px.min(inverse_reconciliation_price_ceiling(instrument)),
        instrument,
    );
    let px = reconciliation_price(px, instrument).ok()?.as_decimal();
    (px > Decimal::ZERO && min_px.is_none_or(|min| px >= min)).then_some(px)
}

/// Create a synthetic `OrderStatusReport` from a `FillSnapshot`.
///
/// Populates `avg_px` from the fill's price so downstream reconciliation paths
/// (e.g. [`crate::reconciliation::orders::create_inferred_fill`]) can resolve a
/// fill price without falling back to the "no `avg_px`, report price, or order price" warning.
///
/// # Errors
///
/// Returns an error if the fill quantity cannot be converted to f64.
pub(super) fn create_synthetic_order_report(
    fill: &FillSnapshot,
    account_id: AccountId,
    instrument_id: InstrumentId,
    instrument: &InstrumentAny,
    venue_order_id: VenueOrderId,
) -> anyhow::Result<OrderStatusReport> {
    let order_qty = Quantity::from_decimal_dp(fill.qty, instrument.size_precision())?;

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        None, // client_order_id
        venue_order_id,
        fill.side.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        order_qty,
        order_qty, // filled_qty = order_qty (fully filled)
        UnixNanos::from(fill.ts_event),
        UnixNanos::from(fill.ts_event),
        UnixNanos::from(fill.ts_event),
        None, // report_id
    );
    report.avg_px = Some(cap_price_at_instrument_max(fill.px, instrument));
    Ok(report)
}

/// Create a synthetic `FillReport` from a `FillSnapshot`.
///
/// # Errors
///
/// Returns an error if the fill quantity or price cannot be converted.
pub(super) fn create_synthetic_fill_report(
    fill: &FillSnapshot,
    account_id: AccountId,
    instrument_id: InstrumentId,
    instrument: &InstrumentAny,
    venue_order_id: VenueOrderId,
) -> anyhow::Result<FillReport> {
    let trade_id = create_synthetic_trade_id(fill);
    let qty = Quantity::from_decimal_dp(fill.qty, instrument.size_precision())?;
    let px = synthetic_fill_price(fill.px, instrument)?;

    Ok(FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        fill.side,
        qty,
        px,
        Money::zero(instrument.quote_currency()),
        LiquiditySide::NoLiquiditySide,
        None, // client_order_id
        None, // venue_position_id
        fill.ts_event.into(),
        fill.ts_event.into(),
        None, // report_id
    ))
}

/// Convert a position status report to a venue position snapshot.
fn position_report_to_snapshot(report: &PositionStatusReport) -> VenuePositionSnapshot {
    VenuePositionSnapshot {
        side: report.position_side,
        qty: report.quantity.into(),
        avg_px: report.avg_px_open.unwrap_or(Decimal::ZERO),
        avg_px_reconciliation: report.avg_px_open_reconciliation,
        avg_px_precision: report.avg_px_open_precision,
    }
}

/// Map a position side to the order side that would open it.
///
/// Callers must guard `Flat` upstream; reaching it here means a flat venue
/// position slipped past the qty==0 early returns in
/// [`adjust_fills_for_partial_window`].
fn position_to_order_side(side: PositionSide) -> OrderSide {
    match side {
        PositionSide::Long => OrderSide::Buy,
        PositionSide::Short => OrderSide::Sell,
        PositionSide::Flat => {
            unreachable!("flat venue position must be guarded by an earlier check")
        }
    }
}

/// Extract orders and fills for a specific instrument from mass status.
fn extract_instrument_reports(
    mass_status: &ExecutionMassStatus,
    instrument_id: InstrumentId,
) -> ReconciliationResult {
    let mut orders = IndexMap::new();
    let mut fills = IndexMap::new();

    for (id, order) in mass_status.order_reports() {
        if order.instrument_id == instrument_id {
            orders.insert(id, order);
        }
    }

    for (id, fill_list) in mass_status.fill_reports() {
        let filtered: Vec<_> = fill_list
            .iter()
            .filter(|f| {
                if f.instrument_id != instrument_id {
                    return false;
                }

                if f.last_qty.is_zero() {
                    log::warn!("Skipping zero-quantity fill report: {f}");
                    return false;
                }

                true
            })
            .cloned()
            .collect();

        if !filtered.is_empty() {
            fills.insert(id, filtered);
        }
    }

    ReconciliationResult {
        orders,
        fills,
        order_only_ids: IndexSet::new(),
        order_only_fill_keys: IndexSet::new(),
        lifecycle_replacements: IndexMap::new(),
    }
}

/// Extracted fills and reports for an instrument.
struct ExtractedFills {
    snapshots: Vec<FillSnapshot>,
    orders: IndexMap<VenueOrderId, OrderStatusReport>,
    fills: IndexMap<VenueOrderId, Vec<FillReport>>,
}

/// Extract fills for an instrument and convert to snapshots.
fn extract_fills_for_instrument(
    mass_status: &ExecutionMassStatus,
    instrument_id: InstrumentId,
    divides_notional_by_price: bool,
) -> ExtractedFills {
    let mut snapshots = Vec::new();
    let mut order_map = IndexMap::new();
    let mut fill_map = IndexMap::new();

    // Seed order_map
    for (id, order) in mass_status.order_reports() {
        if order.instrument_id == instrument_id {
            order_map.insert(id, order);
        }
    }

    // Extract fills
    for (venue_order_id, fill_reports) in mass_status.fill_reports() {
        for fill in fill_reports {
            if fill.instrument_id == instrument_id {
                if fill.last_qty.is_zero() {
                    log::warn!("Skipping zero-quantity fill report: {fill}");
                    continue;
                }

                let side = mass_status
                    .order_reports()
                    .get(&venue_order_id)
                    .and_then(|order| order.order_side)
                    .unwrap_or(fill.order_side);

                snapshots.push(FillSnapshot::new(
                    venue_order_id,
                    side,
                    fill.last_qty.into(),
                    fill.last_px.into(),
                    fill.ts_event.as_u64(),
                ));

                fill_map
                    .entry(venue_order_id)
                    .or_insert_with(Vec::new)
                    .push(fill);
            }
        }
    }

    if divides_notional_by_price {
        // Startup queues reported orders first and then orphan fills, retaining ties by queue order
        snapshots.sort_by_key(|fill| {
            (
                fill.ts_event,
                order_map
                    .get_index_of(&fill.venue_order_id)
                    .unwrap_or(usize::MAX),
            )
        });
    } else {
        snapshots.sort_by_key(|fill| fill.ts_event);
    }

    ExtractedFills {
        snapshots,
        orders: order_map,
        fills: fill_map,
    }
}

/// Simulate position from chronologically ordered fills using netting logic.
///
/// The value is the open quantity times its average price. When `divides_notional_by_price`, fills
/// average by base currency value, as a non-premium inverse [`Position`] does.
///
/// # Returns
///
/// Returns a tuple of (quantity, value) after applying all fills.
#[must_use]
pub(super) fn simulate_position<'a>(
    fills: impl IntoIterator<Item = &'a FillSnapshot>,
    divides_notional_by_price: bool,
) -> (Decimal, Decimal) {
    let mut qty = Decimal::ZERO;
    let mut value = Decimal::ZERO;

    for fill in fills {
        debug_assert!(
            fill.qty > Decimal::ZERO,
            "fill snapshot qty must be positive, received {}",
            fill.qty,
        );
        let direction = Decimal::from(fill.direction());
        let prior_qty = qty.abs();
        if (qty >= Decimal::ZERO && direction > Decimal::ZERO)
            || (qty <= Decimal::ZERO && direction < Decimal::ZERO)
        {
            if divides_notional_by_price && value > Decimal::ZERO && fill.px > Decimal::ZERO {
                let total_qty = prior_qty + fill.qty;
                let avg_px = value / prior_qty;
                let new_avg_px =
                    total_qty * avg_px * fill.px / (prior_qty * fill.px + fill.qty * avg_px);
                value = total_qty * new_avg_px;
            } else {
                value += fill.qty * fill.px;
            }
        } else if prior_qty >= fill.qty {
            let close_ratio = fill.qty / prior_qty;
            value *= Decimal::ONE - close_ratio;
        } else {
            let remaining = fill.qty - prior_qty;
            value = remaining * fill.px;
        }

        qty += direction * fill.qty;
    }

    debug_assert!(
        value >= Decimal::ZERO,
        "simulated position value must be non-negative, was {value}",
    );
    debug_assert!(
        !(qty != Decimal::ZERO && value.is_sign_negative()),
        "simulated avg price invariant: qty={qty}, value={value}",
    );

    (qty, value)
}

/// Detect zero-crossing timestamps in a sequence of fills.
///
/// A zero-crossing occurs when position quantity crosses through zero (FLAT).
/// This includes both landing exactly on zero and flipping from long to short or vice versa.
///
/// # Returns
///
/// Returns a list of timestamps where position crosses through zero.
#[must_use]
pub(super) fn detect_zero_crossings(fills: &[FillSnapshot]) -> Vec<u64> {
    let mut running_qty = Decimal::ZERO;
    let mut zero_crossings = Vec::new();

    for fill in fills {
        let prev_qty = running_qty;
        running_qty += Decimal::from(fill.direction()) * fill.qty;

        // Detect when position crosses zero
        if prev_qty != Decimal::ZERO {
            if running_qty == Decimal::ZERO {
                // Landed exactly on zero
                zero_crossings.push(fill.ts_event);
            } else if (prev_qty > Decimal::ZERO) != (running_qty > Decimal::ZERO) {
                // Sign changed - crossed through zero (flip)
                zero_crossings.push(fill.ts_event);
            }
        }
    }

    zero_crossings
}

/// Check if simulated position matches venue position within tolerance.
///
/// An [`AvgPxReconciliation::OpeningOnly`] venue average is not comparable, so only
/// quantities must match.
///
/// # Returns
///
/// Returns true if quantities and average prices match within tolerance.
#[must_use]
pub(super) fn check_position_match(
    simulated_qty: Decimal,
    simulated_value: Decimal,
    venue_position: &VenuePositionSnapshot,
    tolerance: Decimal,
) -> bool {
    if simulated_qty != venue_position.signed_qty() {
        return false;
    }

    if simulated_qty == Decimal::ZERO {
        return true; // Both FLAT
    }

    if venue_position.avg_px_reconciliation == AvgPxReconciliation::OpeningOnly {
        return true;
    }

    let simulated_avg_px = simulated_value / simulated_qty.abs();

    position_prices_match(
        simulated_avg_px,
        venue_position.avg_px,
        Some(tolerance),
        venue_position.avg_px_precision,
    )
}

/// Compares average entry prices using relative tolerance (default 0.01%).
///
/// Average entry prices need not fall on instrument price ticks. A zero reported
/// average cannot establish a relative comparison and returns `false`. When the venue
/// rounds or truncates its average to `venue_precision` decimal places, the difference may
/// also span one unit at that precision on top of the relative tolerance; a precision above
/// 28 adds no allowance.
#[must_use]
pub fn position_prices_match(
    cached_avg_px: Decimal,
    venue_avg_px: Decimal,
    tolerance: Option<Decimal>,
    venue_precision: Option<u8>,
) -> bool {
    if venue_avg_px.is_zero() {
        return false;
    }

    let tolerance = tolerance.unwrap_or(DEFAULT_TOLERANCE);
    let diff = (cached_avg_px - venue_avg_px).abs();

    if diff / venue_avg_px.abs() <= tolerance {
        return true;
    }

    venue_precision.is_some_and(|precision| {
        let unit = Decimal::try_new(1, u32::from(precision)).unwrap_or(Decimal::ZERO);
        diff <= tolerance * venue_avg_px.abs() + unit
    })
}

/// Calculate the price needed for a reconciliation order to achieve target position.
///
/// This is a pure function that calculates what price a fill would need to have
/// to move from the current position state to the target position state. By default, a
/// reduction uses the reported average price but cannot change the remaining position's entry
/// average.
///
/// A same-side reduction or accumulation instead keeps the current average as its price when the
/// target average is [`AvgPxReconciliation::OpeningOnly`], or when the target average carries a
/// precision and already matches the current average, so neither a different averaging method
/// nor venue rounding fabricates a fill price. This override takes precedence over scenarios 4
/// and 5 below.
///
/// # Returns
///
/// Returns `Some(Decimal)` if a valid reconciliation price can be calculated, `None` otherwise.
///
/// # Notes
///
/// The function handles five scenarios:
/// 1. Position to flat: `reconciliation_px` = `current_avg_px` (close at current average)
/// 2. Flat to position: `reconciliation_px` = `target_avg_px`
/// 3. Position flip (sign change): `reconciliation_px` = `target_avg_px` (due to value reset in simulation)
/// 4. Reduction: target average price by default (remaining entry average is unchanged)
/// 5. Accumulation: weighted average formula by default, weighted by base currency value
///    (`qty / px`) when `divides_notional_by_price`, as a non-premium inverse [`Position`] averages
pub fn calculate_reconciliation_price(
    current_position_qty: Decimal,
    current_position_avg_px: Option<Decimal>,
    target_position_qty: Decimal,
    target_position_avg_px: Option<Decimal>,
    target_avg_px_reconciliation: AvgPxReconciliation,
    target_avg_px_precision: Option<u8>,
    divides_notional_by_price: bool,
) -> Option<Decimal> {
    let qty_diff = target_position_qty - current_position_qty;

    if qty_diff == Decimal::ZERO {
        return None; // No reconciliation needed
    }

    let is_same_side = current_position_qty != Decimal::ZERO
        && target_position_qty != Decimal::ZERO
        && (current_position_qty > Decimal::ZERO) == (target_position_qty > Decimal::ZERO);

    if is_same_side
        && let Some(current_avg_px) = current_position_avg_px
        && keeps_current_avg_px(
            current_avg_px,
            target_position_avg_px,
            target_avg_px_reconciliation,
            target_avg_px_precision,
        )
    {
        return Some(current_avg_px);
    }

    // Special case: closing to flat (target_position_qty == 0)
    // When flattening, the reconciliation price equals the current position's average price
    if target_position_qty == Decimal::ZERO {
        return current_position_avg_px;
    }

    // If target average price is not provided or zero, we cannot calculate
    let target_avg_px = target_position_avg_px?;
    if target_avg_px == Decimal::ZERO {
        return None;
    }

    // If current position is flat, the reconciliation price equals target avg price
    if current_position_qty == Decimal::ZERO || current_position_avg_px.is_none() {
        return Some(target_avg_px);
    }

    let current_avg_px = current_position_avg_px?;

    // Check if this is a flip scenario (sign change)
    // In simulation, flips reset value to remaining * px, so reconciliation_px = target_avg_px
    let is_flip = (current_position_qty > Decimal::ZERO) != (target_position_qty > Decimal::ZERO)
        && target_position_qty != Decimal::ZERO;

    if is_flip {
        return Some(target_avg_px);
    }

    if target_position_qty.abs() < current_position_qty.abs() {
        return Some(target_avg_px);
    }

    let reconciliation_px = if divides_notional_by_price {
        // Formula: (target_qty / target_avg_px) = (current_qty / current_avg_px) + (qty_diff / reconciliation_px)
        let target_value = target_position_qty.checked_mul(current_avg_px)?;
        let current_value = current_position_qty.checked_mul(target_avg_px)?;
        let base_value_diff = target_value.checked_sub(current_value)?;
        qty_diff
            .checked_mul(target_avg_px)?
            .checked_mul(current_avg_px)?
            .checked_div(base_value_diff)?
    } else {
        // For accumulation, use weighted average formula
        // Formula: (target_qty * target_avg_px) = (current_qty * current_avg_px) + (qty_diff * reconciliation_px)
        let target_value = target_position_qty * target_avg_px;
        let current_value = current_position_qty * current_avg_px;
        let diff_value = target_value - current_value;

        // qty_diff is guaranteed non-zero by the early return above
        diff_value / qty_diff
    };

    // Ensure price is positive
    if reconciliation_px > Decimal::ZERO {
        return Some(reconciliation_px);
    }

    None
}

fn keeps_current_avg_px(
    current_avg_px: Decimal,
    target_avg_px: Option<Decimal>,
    target_avg_px_reconciliation: AvgPxReconciliation,
    target_avg_px_precision: Option<u8>,
) -> bool {
    match target_avg_px_reconciliation {
        AvgPxReconciliation::OpeningOnly => true,
        AvgPxReconciliation::Match => {
            target_avg_px_precision.is_some()
                && target_avg_px.is_some_and(|target_avg_px| {
                    position_prices_match(
                        current_avg_px,
                        target_avg_px,
                        None,
                        target_avg_px_precision,
                    )
                })
        }
    }
}

/// Checks if two decimal values are within a single unit of tolerance for the given precision.
///
/// For integer precision (0), requires exact match.
/// For fractional precision, allows difference of 1 unit at that precision.
#[must_use]
pub(super) fn is_within_single_unit_tolerance(
    value1: Decimal,
    value2: Decimal,
    precision: u8,
) -> bool {
    if precision == 0 {
        return value1 == value2;
    }

    let tolerance = Decimal::new(1, u32::from(precision));
    let difference = (value1 - value2).abs();
    difference <= tolerance
}
