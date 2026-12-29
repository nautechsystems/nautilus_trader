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

//! Parsing utilities for converting IB execution data to Nautilus reports.

use std::str::FromStr;

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use ibapi::{
    contracts::{Expiry, SecurityType},
    orders::{
        Execution, Liquidity, OptionExerciseType, Order as IbOrder, OrderData, OrderStatus,
        OrderStatusKind, OrderType as IbApiOrderType, TrailLimit, builder::TrailBy,
    },
};
use jiff::{
    Timestamp,
    civil::DateTime,
    tz::{AmbiguousOffset, Offset, TimeZone},
};
use nautilus_core::{UnixNanos, datetime::get_timezone};
use nautilus_model::{
    enums::{
        AvgPxReconciliation, ContingencyType, LiquiditySide, OrderSide,
        OrderStatus as NautilusOrderStatus, OrderType, TimeInForce, TrailingOffsetType,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, VenueOrderId},
    instruments::Instrument,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Currency, Money, Price, Quantity},
};
use rust_decimal::Decimal;

use super::{
    fill_matcher::{Fill, FillMatcher},
    order_meaning::{OrderContext, OrderFrame, OrderMeaning, order_meaning},
    order_references::{OrderReference, Unidentified},
};
use crate::{
    common::{
        enums::{IbAction, IbOrderStatus, IbOrderType, IbTimeInForce},
        spreads::is_spread_instrument_id,
    },
    data::convert::ib_timestamp_to_unix_nanos,
    execution::transform::{from_ib_price, ib_trigger_method_to_trigger_type},
    providers::instruments::InteractiveBrokersInstrumentProvider,
};

/// Parses an IB order record to an order status report.
///
/// `completed` marks a record from a completed-orders request. IB reports the unfilled quantity
/// as its total quantity, and its status is final, so fills do not promote it.
pub(super) fn parse_order_data_to_report(
    data: &OrderData,
    completed: bool,
    instrument_id: InstrumentId,
    account_id: AccountId,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    ts_init: UnixNanos,
) -> anyhow::Result<Unidentified<OrderStatusReport>> {
    anyhow::ensure!(
        data.order.total_quantity.is_finite()
            && data.order.total_quantity >= 0.0
            && data.order.filled_quantity.is_finite()
            && data.order.filled_quantity >= 0.0,
        "IB order {} has invalid quantities",
        data.order.order_id
    );

    let remaining = if completed {
        data.order.total_quantity
    } else {
        (data.order.total_quantity - data.order.filled_quantity).max(0.0)
    };

    let mut unidentified = parse_order_status_to_unidentified_report(
        &OrderStatus {
            order_id: data.order.order_id,
            status: data.order_state.status.clone(),
            filled: data.order.filled_quantity,
            remaining,
            average_fill_price: data
                .order_state
                .average_price
                .filter(|_| data.order.filled_quantity > 0.0),
            perm_id: data.order.perm_id,
            parent_id: 0,
            last_fill_price: None,
            client_id: data.order.client_id,
            why_held: String::new(),
            market_cap_price: None,
        },
        Some(&data.order),
        instrument_id,
        account_id,
        instrument_provider,
        ts_init,
    )?;
    // Some completed rows carry neither ID, which decodes as zero
    if completed && data.order.client_id == 0 && data.order.order_id == 0 {
        unidentified.set_route(None);
    }
    let report = unidentified.report_mut();

    if completed && let Some(reason) = completed_rejection_reason(data) {
        report.order_status = NautilusOrderStatus::Rejected;
        report.cancel_reason = Some(reason.to_string());
    } else if completed {
        report.order_status = match IbOrderStatus::try_from(&data.order_state.status) {
            // A partially filled order cannot be rejected, so an Inactive remainder is canceled
            Ok(IbOrderStatus::Inactive) if data.order.filled_quantity > 0.0 => {
                NautilusOrderStatus::Canceled
            }
            Ok(status) => status.nautilus_status(),
            Err(_) => NautilusOrderStatus::Submitted,
        };
    }

    // Open orders carry no venue time; a completed order reports when it finished
    if !data.order_state.completed_time.is_empty() {
        match completed_order_time(data) {
            Ok(completed) => report.ts_last = completed,
            Err(e) => log::debug!(
                "Cannot parse completed time of IB order {}: {e}",
                data.order.order_id
            ),
        }
    }

    Ok(unidentified)
}

pub(super) fn completed_order_time(data: &OrderData) -> anyhow::Result<UnixNanos> {
    match data.order_state.completed_time_utc() {
        Some(completed) => Ok(ib_timestamp_to_unix_nanos(&completed)),
        None => parse_execution_time(&data.order_state.completed_time),
    }
}

/// Rejection reason of an order IB lists as `Inactive` with nothing filled after a notice or a
/// cancel that went unanswered.
pub(crate) const INACTIVE_REJECTION: &str = "IB reports Inactive after a venue notice";

/// What a finished order's listing means for the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListedOutcome<'a> {
    Rejected(&'a str),
    Canceled,
    Filled,
    /// Not finished: no terminal event follows from the listing.
    Open,
}

/// Classifies an order IB lists with `status` and `filled`, given the reason of a rejection a
/// notice or the completed status text gives.
///
/// TWS lists an order it rejected, also after accepting it (201), as `Cancelled` with nothing
/// filled. A partially filled order cannot be rejected, so an `Inactive` remainder is canceled.
pub(crate) fn listed_outcome<'a>(
    status: &OrderStatusKind,
    filled: f64,
    rejection: Option<&'a str>,
) -> ListedOutcome<'a> {
    let unfilled = filled <= 0.0;

    match (status, rejection) {
        (
            OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled | OrderStatusKind::Inactive,
            Some(reason),
        ) if unfilled => ListedOutcome::Rejected(reason),
        (OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled, _) => ListedOutcome::Canceled,
        (OrderStatusKind::Inactive, _) if unfilled => ListedOutcome::Rejected(INACTIVE_REJECTION),
        (OrderStatusKind::Inactive, _) => ListedOutcome::Canceled,
        (OrderStatusKind::Filled, _) => ListedOutcome::Filled,
        (
            OrderStatusKind::ApiPending
            | OrderStatusKind::PendingSubmit
            | OrderStatusKind::PendingCancel
            | OrderStatusKind::PreSubmitted
            | OrderStatusKind::Submitted
            | OrderStatusKind::Unknown(_),
            _,
        ) => ListedOutcome::Open,
    }
}

/// Returns the completed status text when it gives a rejection: `"Rejected by System:"`
/// followed by the rejection text. A user cancel reads `"Cancelled by Trader"`.
pub(crate) fn completed_rejection_text(completed_status: &str) -> Option<&str> {
    completed_status
        .starts_with("Rejected")
        .then_some(completed_status)
}

/// Returns TWS's reason for a completed order it rejected with nothing filled.
///
/// `order_meaning` reads a completed row with no context. A row it calls `Rejected`, `Filled`, or
/// `Cancelled` is final. A `Finished` row is classified by `listed_outcome` and the status text.
pub(crate) fn completed_rejection_reason(data: &OrderData) -> Option<&str> {
    match order_meaning(OrderFrame::Completed(data), &OrderContext::default()) {
        Some(OrderMeaning::Rejected { .. }) => Some(&data.order_state.completed_status),
        Some(OrderMeaning::Filled | OrderMeaning::Cancelled { .. }) => None,
        _ => finished_rejection_reason(data),
    }
}

fn finished_rejection_reason(data: &OrderData) -> Option<&str> {
    let text = completed_rejection_text(&data.order_state.completed_status)?;
    let outcome = listed_outcome(
        &data.order_state.status,
        data.order.filled_quantity,
        Some(text),
    );
    (outcome == ListedOutcome::Rejected(text)).then_some(text)
}

/// Links the contingencies IB reports across one batch of order status reports.
///
/// IB keeps bracket parents (`parent_id`) and OCA groups on its side; a status report parsed on
/// its own cannot name the related orders. Each report is matched to its IB order by index.
/// Reports whose OCA type IB does not model keep no contingency, and a contingency is only set
/// when at least one related order is present in the batch.
/// Sets the average price of filled order reports that lack one from their fill reports.
///
/// IB completed orders carry no average fill price, which reconciliation needs to rebuild a
/// filled order before applying its fills.
pub(crate) fn fill_missing_avg_px(
    order_reports: &mut [OrderStatusReport],
    fill_reports: &[FillReport],
) {
    for report in order_reports
        .iter_mut()
        .filter(|report| report.avg_px.is_none() && !report.filled_qty.is_zero())
    {
        let (notional, quantity) = fill_reports
            .iter()
            .filter(|fill| fill.venue_order_id == report.venue_order_id)
            .fold(
                (Decimal::ZERO, Decimal::ZERO),
                |(notional, quantity), fill| {
                    (
                        notional + fill.last_px.as_decimal() * fill.last_qty.as_decimal(),
                        quantity + fill.last_qty.as_decimal(),
                    )
                },
            );

        if !quantity.is_zero() {
            report.avg_px = Some(notional / quantity);
        }
    }
}

/// Fill reports for an execution window, with the evidence an entry price rebuild needs.
#[derive(Debug)]
pub(crate) struct FillEvidence<F = FillReport> {
    pub(crate) reports: Vec<F>,
    /// Leg executions of combo orders, which `reports` drops in favor of the spread fill. They
    /// still change the leg positions.
    pub(crate) combo_leg_reports: Vec<F>,
    /// Whether an execution of an unknown instrument could not be turned into a fill report.
    pub(crate) missing_all: bool,
    /// Instruments with an execution that could not be turned into a fill report.
    pub(crate) missing_instruments: AHashSet<InstrumentId>,
    /// Orders with a reported execution whose expected commission has not arrived.
    pub(crate) missing_commission_orders: AHashSet<VenueOrderId>,
    /// Venue order IDs of the orders IB reports for option exercises, assignments, and lapses.
    /// Their executions are in `reports` under their own venue order IDs.
    pub(crate) exercise_venue_order_ids: AHashSet<VenueOrderId>,
    /// The IDs of every execution IB listed, whether or not it became a fill report.
    pub(crate) execution_ids: AHashSet<String>,
}

impl<F> Default for FillEvidence<F> {
    fn default() -> Self {
        Self {
            reports: Vec::new(),
            combo_leg_reports: Vec::new(),
            missing_all: false,
            missing_instruments: AHashSet::new(),
            missing_commission_orders: AHashSet::new(),
            exercise_venue_order_ids: AHashSet::new(),
            execution_ids: AHashSet::new(),
        }
    }
}

impl FillEvidence {
    fn is_complete_for(&self, instrument_id: &InstrumentId) -> bool {
        !self.missing_all && !self.missing_instruments.contains(instrument_id)
    }
}

/// Names each fill by the instrument its order report names when both are loaded IDs routed
/// to different exchanges under one contract ID, such as AAPL.ARCA and AAPL.NASDAQ.
///
/// An order report takes the instrument routed to the exchange IB echoes for the order, while
/// an execution's exchange is the one that filled it, so without its cached order a fill takes
/// the instrument routed by SMART. The order report's instrument is the order's.
pub(crate) fn align_fill_instruments_to_orders<'a>(
    order_reports: &[OrderStatusReport],
    fill_reports: impl IntoIterator<Item = &'a mut FillReport>,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
) {
    for fill in fill_reports {
        let Some(order) = order_reports.iter().find(|order| {
            order.venue_order_id == fill.venue_order_id && order.account_id == fill.account_id
        }) else {
            continue;
        };

        if order.instrument_id != fill.instrument_id
            && instrument_provider
                .routes(&order.instrument_id)
                .iter()
                .any(|(id, _)| *id == fill.instrument_id)
        {
            fill.instrument_id = order.instrument_id;
        }
    }
}

/// Moves a stock position report to the routed stock ID whose fills hold the position.
///
/// IB holds one position per contract, while a stock loaded under IDs routed to different
/// exchanges (SAP.IBIS by SMART, SAP.FWB to FWB) shares one contract ID. The engine rebuilds a
/// position per ID from the fills, so when the window's fills net to a quantity on exactly one of
/// the IDs and to flat on the others, the report moves to that ID, and reconciliation finds no
/// second position on another ID. A report whose IDs include one in `held`, the IDs of the
/// cache's open positions, keeps its ID.
pub(crate) fn attribute_stock_positions_to_fills(
    position_reports: &mut [PositionStatusReport],
    evidence: &FillEvidence,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    held: &AHashSet<InstrumentId>,
) {
    for report in position_reports
        .iter_mut()
        .filter(|report| !report.signed_decimal_qty.is_zero())
    {
        let routes = instrument_provider.routes(&report.instrument_id);
        if routes.len() < 2
            || routes
                .iter()
                .any(|(id, _)| held.contains(id) || !evidence.is_complete_for(id))
        {
            continue;
        }

        let holding: Vec<InstrumentId> = routes
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| {
                let net: Decimal = evidence
                    .reports
                    .iter()
                    .chain(&evidence.combo_leg_reports)
                    .filter(|fill| {
                        fill.account_id == report.account_id && fill.instrument_id == *id
                    })
                    .map(signed_fill_qty)
                    .sum();
                !net.is_zero()
            })
            .collect();

        if let [id] = holding.as_slice()
            && instrument_provider.has_position_report_coverage(*id)
        {
            report.instrument_id = *id;
        }
    }
}

/// Replaces IB's position average cost with the entry price of the fills that built the position.
///
/// IB's `avgCost` includes commissions, while a position rebuilt from fills has the average of
/// their prices. The fills in the mass status cover only the current window, so the replay
/// starts from the quantity the position must have held before the window: the reported
/// quantity minus the window's net quantity. Once that replay passes through flat, or flips,
/// every later fill is known, and the entry price is the netting average of the fills after the
/// last flat crossing. Fill reports arrive in commission order, so fills sharing a timestamp
/// have no known execution order: when they include opposite sides or flip the position, the
/// entry price is unknown until a later fill opens from flat or flips.
///
/// The replay infers the pre-window quantity, so a missing execution would be read as part of
/// it. The entry price therefore replaces IB's average cost only when every execution of the
/// instrument was parsed and the entry price plus the opening commissions per unit reproduces
/// IB's average cost, within the rounding of the average cost and of each commission. Otherwise
/// the position keeps IB's average cost, which position recovery prices from, with the
/// one-tick precision the report was built with. A replaced average is the fills' own,
/// unrounded, so its precision is cleared and reconciliation uses only the relative tolerance.
pub(crate) fn fill_position_avg_px_from_fills(
    position_reports: &mut [PositionStatusReport],
    evidence: &FillEvidence,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
) {
    for report in position_reports
        .iter_mut()
        .filter(|report| !report.signed_decimal_qty.is_zero())
    {
        let instrument_id = report.instrument_id;
        let Some(instrument) = instrument_provider.find(&instrument_id) else {
            continue;
        };

        if !evidence.is_complete_for(&instrument_id) {
            continue;
        }

        let mut fills: Vec<_> = evidence
            .reports
            .iter()
            .chain(&evidence.combo_leg_reports)
            .filter(|fill| {
                fill.account_id == report.account_id && fill.instrument_id == instrument_id
            })
            .collect();

        // IB's average cost is in the instrument's quote currency
        if fills
            .iter()
            .any(|fill| fill.commission.currency != instrument.quote_currency())
        {
            continue;
        }

        fills.sort_by_key(|fill| fill.ts_event);

        let window_qty: Decimal = fills.iter().map(|fill| signed_fill_qty(fill)).sum();
        let pre_window_qty = report.signed_decimal_qty - window_qty;

        let Some(lot) = entry_after_window(pre_window_qty, &fills) else {
            continue;
        };

        // IB can report an average cost that is not a price, such as a negative one, until its
        // daily reset; the fills then give the entry
        let Some(venue_avg_px) = report.avg_px_open else {
            report.avg_px_open = Some(lot.avg_px);
            report.avg_px_open_precision = None;
            report.avg_px_open_reconciliation = AvgPxReconciliation::Match;
            continue;
        };

        let units = report.signed_decimal_qty.abs() * instrument.multiplier().as_decimal();
        let commission_px = lot.commission / units;
        let venue_avg_px_expected = if report.signed_decimal_qty.is_sign_positive() {
            lot.avg_px + commission_px
        } else {
            lot.avg_px - commission_px
        };

        // IB's average cost is rounded to the price precision, and each opening commission is
        // rounded to its currency's precision, which moves the expected average cost by up to
        // half an increment per retained commission over the lot's units
        let tick = Decimal::new(1, u32::from(instrument.price_precision()));
        let half_increment = Decimal::new(5, u32::from(instrument.quote_currency().precision) + 1);
        let tolerance = tick + half_increment * lot.commissions / units;

        if (venue_avg_px - venue_avg_px_expected).abs() <= tolerance {
            report.avg_px_open = Some(lot.avg_px);
            report.avg_px_open_precision = None;
            report.avg_px_open_reconciliation = AvgPxReconciliation::Match;
        } else {
            log::debug!(
                "Keeping IB average cost {venue_avg_px} for {instrument_id}: fills give entry \
                 {} with average cost {venue_avg_px_expected}",
                lot.avg_px,
            );
        }
    }
}

fn signed_fill_qty(fill: &FillReport) -> Decimal {
    let last_qty = fill.last_qty.as_decimal();

    match fill.order_side {
        OrderSide::Buy => last_qty,
        OrderSide::Sell => -last_qty,
    }
}

// The open lot left by the replay: its netting average price, the commissions IB includes in
// its average cost, and how many fill commissions that sum carries, both scaled down as the lot
// is reduced
struct EntryLot {
    avg_px: Decimal,
    commission: Decimal,
    commissions: Decimal,
}

// Replays the window fills with netting semantics from `pre_window_qty` and returns the lot
// left at the end, when that lot was opened within the window. Fills on the open side average
// in, reducing fills keep the entry price, and a flip opens at the flipping fill's price; a lot
// that predates the window is unknown until the replay passes through flat. IB leaves the
// commission of a flipping fill out of the new lot's average cost, so that lot starts with none. Fills sharing a timestamp have no known order, so a
// group of them that mixes sides or flips the position leaves the lot unknown until a later
// fill opens from flat or flips.
fn entry_after_window(pre_window_qty: Decimal, fills: &[&FillReport]) -> Option<EntryLot> {
    let mut quantity = pre_window_qty;
    let mut lot: Option<EntryLot> = None;

    for group in fills.chunk_by(|a, b| a.ts_event == b.ts_event) {
        if group.len() > 1 {
            let group_qty: Decimal = group.iter().map(|fill| signed_fill_qty(fill)).sum();
            let end_qty = quantity + group_qty;
            let mixes_sides = group
                .iter()
                .any(|fill| fill.order_side != group[0].order_side);
            let flips = !quantity.is_zero()
                && !end_qty.is_zero()
                && quantity.is_sign_negative() != end_qty.is_sign_negative();

            if mixes_sides || flips {
                quantity = end_qty;
                lot = None;
                continue;
            }
        }

        for fill in group {
            let last_qty = fill.last_qty.as_decimal();
            let last_px = fill.last_px.as_decimal();
            let commission = fill.commission.as_decimal();
            let signed_qty = signed_fill_qty(fill);
            let open_qty = quantity.abs();

            if quantity.is_zero() {
                lot = Some(EntryLot {
                    avg_px: last_px,
                    commission,
                    commissions: Decimal::ONE,
                });
            } else if quantity.is_sign_negative() == signed_qty.is_sign_negative() {
                lot = lot.map(|lot| EntryLot {
                    avg_px: (lot.avg_px * open_qty + last_px * last_qty) / (open_qty + last_qty),
                    commission: lot.commission + commission,
                    commissions: lot.commissions + Decimal::ONE,
                });
            } else if last_qty > open_qty {
                lot = Some(EntryLot {
                    avg_px: last_px,
                    commission: Decimal::ZERO,
                    commissions: Decimal::ZERO,
                });
            } else if last_qty < open_qty {
                let retained = (open_qty - last_qty) / open_qty;
                lot = lot.map(|lot| EntryLot {
                    avg_px: lot.avg_px,
                    commission: lot.commission * retained,
                    commissions: lot.commissions * retained,
                });
            }

            quantity += signed_qty;
        }
    }

    if quantity.is_zero() {
        return None;
    }

    lot
}

/// Returns whether an execution is the combo-level (BAG) execution of a spread order.
///
/// IB sends commission reports only for the leg executions of a combo; the combo-level
/// execution carries none, so its fill has zero commission.
pub(crate) fn is_combo_execution(exec_data: &ibapi::orders::ExecutionData) -> bool {
    matches!(
        exec_data.contract.security_type,
        Some(ibapi::contracts::SecurityType::Spread)
    )
}

/// Returns the BAG contract of a combo fill with its legs.
///
/// The combo-level execution carries a generic BAG contract without its legs.
pub(super) fn combo_contract(fill: &Fill) -> ibapi::contracts::Contract {
    ibapi::contracts::Contract {
        combo_legs: fill.combo_legs(),
        ..fill.execution.contract.clone()
    }
}

pub(crate) fn link_order_contingencies(
    reports: &mut [OrderStatusReport],
    orders: &[ibapi::orders::Order],
) {
    debug_assert_eq!(reports.len(), orders.len());

    let order_ids: Vec<ClientOrderId> = reports
        .iter()
        .map(|report| {
            report
                .client_order_id
                .unwrap_or_else(|| ClientOrderId::from(report.venue_order_id.as_str()))
        })
        .collect();

    let mut oca_groups: AHashMap<(&str, &str), Vec<usize>> = AHashMap::new();

    for (index, order) in orders.iter().enumerate() {
        if !order.oca_group.is_empty() {
            oca_groups
                .entry((order.account.as_str(), order.oca_group.as_str()))
                .or_default()
                .push(index);
        }
    }

    let mut children: AHashMap<usize, Vec<usize>> = AHashMap::new();

    for (index, order) in orders.iter().enumerate() {
        let parent = orders.iter().position(|candidate| {
            order
                .parent_perm_id
                .is_some_and(|perm_id| perm_id != 0 && candidate.perm_id == perm_id)
                || (order.parent_id != 0
                    && candidate.order_id == order.parent_id
                    && candidate.client_id == order.client_id)
        });

        if let Some(parent) = parent.filter(|parent| *parent != index) {
            reports[index].parent_order_id = Some(order_ids[parent]);
            children.entry(parent).or_default().push(index);
        }
    }

    for (index, order) in orders.iter().enumerate() {
        if let Some(members) = oca_groups.get(&(order.account.as_str(), order.oca_group.as_str())) {
            let contingency_type = match order.oca_type {
                ibapi::orders::OcaType::CancelWithBlock => Some(ContingencyType::Oco),
                ibapi::orders::OcaType::ReduceWithBlock
                | ibapi::orders::OcaType::ReduceWithoutBlock => Some(ContingencyType::Ouo),
                _ => None,
            };

            let linked: Vec<ClientOrderId> = members
                .iter()
                .filter(|member| **member != index)
                .map(|member| order_ids[*member])
                .collect();

            if let Some(contingency_type) = contingency_type
                && !linked.is_empty()
            {
                reports[index].contingency_type = Some(contingency_type);
                reports[index].linked_order_ids = Some(linked);
                continue;
            }
        }

        if let Some(child_indices) = children.get(&index) {
            reports[index].contingency_type = Some(ContingencyType::Oto);
            reports[index].linked_order_ids = Some(
                child_indices
                    .iter()
                    .map(|child| order_ids[*child])
                    .collect(),
            );
        }
    }
}

pub(crate) fn should_use_avg_fill_price(avg_fill_price: f64, instrument_id: &InstrumentId) -> bool {
    avg_fill_price.is_finite()
        && avg_fill_price != f64::MAX
        && avg_fill_price != 0.0
        && (avg_fill_price > 0.0 || is_spread_instrument_id(instrument_id))
}

pub(crate) fn ib_venue_order_id(order_id: i32, perm_id: i64) -> VenueOrderId {
    if perm_id != 0 {
        VenueOrderId::new(format!("PERM-{perm_id}"))
    } else {
        VenueOrderId::new(order_id.to_string())
    }
}

/// Removes the order reports of option exercises, assignments, and lapses.
///
/// IB lists an exercise among completed orders as a filled buy of the option, whatever the
/// exercise did. Its executions reach the engine as fills, and the order would add a wrong one.
pub(crate) fn drop_exercise_order_reports(
    order_reports: &mut Vec<OrderStatusReport>,
    fill_evidence: &FillEvidence,
) {
    order_reports.retain(|report| {
        !fill_evidence
            .exercise_venue_order_ids
            .contains(&report.venue_order_id)
    });
}

/// Returns whether IB reports `execution` as an option exercise, assignment, or lapse rather
/// than an order fill.
///
/// IB sends no commission report for these executions, so their fills have zero commission.
pub(crate) fn is_option_exercise_execution(execution: &Execution) -> bool {
    execution.option_exercise_type != OptionExerciseType::None
}

/// Returns a matcher that pairs executions with their commission reports, handing out at once
/// the executions IB sends no report for ([`expects_commission_report`]).
pub(super) fn fill_matcher() -> FillMatcher {
    FillMatcher::new()
}

/// Returns the commission as money, or zero with an error logged when `commission` is not finite
/// or exceeds the range of money, as for a commission no report gave.
pub(super) fn commission_money(commission: f64, currency: Currency, execution_id: &str) -> Money {
    Money::new_checked(commission, currency).unwrap_or_else(|e| {
        log::error!(
            "IB commission {commission} of execution {execution_id} is not valid money, using zero: {e}"
        );
        Money::zero(currency)
    })
}

/// Returns whether IB sends a commission report for an execution.
///
/// IB sent no report for either execution of an exercise, within 40 s or from `executions` later
/// the same day (live 2026-11-13, paper TWS, server 223), and none for a combo's own execution
/// (security type spread): it reports the commissions on the leg executions only (live
/// 2026-11-23, ES calendars on CME, paper TWS, server 223). An assignment or lapse is not
/// checked and is handed out at once like an exercise. Every other execution is expected to
/// have one.
pub(crate) fn expects_commission_report(data: &ibapi::orders::ExecutionData) -> bool {
    data.contract.security_type != Some(ibapi::contracts::SecurityType::Spread)
        && !is_option_exercise_execution(&data.execution)
}

/// Returns whether `data` closes an option that has expired: a price of 0 on or after its last
/// trade date, which TWS may not mark as a lapse. No order can be working that option.
pub(super) fn is_expired_option_settlement(data: &ibapi::orders::ExecutionData) -> bool {
    let is_option = matches!(
        data.contract.security_type,
        Some(SecurityType::Option | SecurityType::FuturesOption)
    );
    let Some(Expiry::Date(last_trade_date)) = &data.contract.last_trade_date_or_contract_month
    else {
        return false;
    };

    is_option
        && data.execution.price == 0.0
        && data
            .execution
            .time
            .get(..8)
            .is_some_and(|day| day >= last_trade_date.to_string().as_str())
}

// No order stands behind an exercise, assignment, or lapse, so each of its executions (the
// option and the underlying) reports under its own venue order ID
pub(super) fn fill_venue_order_id(execution: &Execution) -> VenueOrderId {
    if is_option_exercise_execution(execution) {
        VenueOrderId::new(format!("EXERCISE-{}", execution.execution_id))
    } else {
        ib_venue_order_id(execution.order_id, execution.perm_id)
    }
}

/// Returns the order reference IB carries, read as [`normalized_order_ref`] reads it.
pub(super) fn order_reference(order_ref: &str) -> Option<OrderReference> {
    normalized_order_ref(order_ref).map(OrderReference::from)
}

/// Whether IB reads `order_ref` back as the same client order ID.
pub(super) fn order_ref_reads_back(order_ref: &str) -> bool {
    normalized_order_ref(order_ref).is_some_and(|id| id.as_str() == order_ref)
}

/// Returns the client order ID from a broker reference, dropping a decimal suffix such as `:123`.
/// An invalid reference supplies no client order ID.
fn normalized_order_ref(order_ref: &str) -> Option<ClientOrderId> {
    let reference = if let Some((base, suffix)) = order_ref.rsplit_once(':')
        && !base.is_empty()
        && !suffix.is_empty()
        && suffix.bytes().all(|byte| byte.is_ascii_digit())
    {
        base
    } else {
        order_ref
    };

    ClientOrderId::new_checked(reference).ok()
}

/// [`parse_execution_to_fill_report`], with the order reference still to be identified.
#[expect(clippy::too_many_arguments, reason = "mirrors the public parser")]
pub(super) fn parse_execution_to_unidentified_fill_report(
    execution: &Execution,
    contract: &ibapi::contracts::Contract,
    commission: f64,
    commission_currency: &str,
    instrument_id: InstrumentId,
    account_id: AccountId,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    ts_init: UnixNanos,
    avg_px: Option<Price>,
) -> anyhow::Result<Unidentified<FillReport>> {
    parse_execution_to_fill_report(
        execution,
        contract,
        commission,
        commission_currency,
        instrument_id,
        account_id,
        instrument_provider,
        ts_init,
        avg_px,
    )
    .map(|report| Unidentified::new(report, (execution.client_id, execution.order_id)))
}

/// Parse an IB execution to a Nautilus `FillReport`.
///
/// # Errors
///
/// Returns an error if parsing fails.
///
/// # Note
///
/// The `avg_px` parameter is stored from order status updates and is available for
/// future use when `FillReport` supports additional metadata fields.
#[allow(clippy::too_many_arguments)]
pub fn parse_execution_to_fill_report(
    execution: &Execution,
    _contract: &ibapi::contracts::Contract,
    commission: f64,
    commission_currency: &str,
    instrument_id: InstrumentId,
    account_id: AccountId,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    ts_init: UnixNanos,
    avg_px: Option<Price>,
) -> anyhow::Result<FillReport> {
    let price_magnifier = instrument_provider.get_price_magnifier(&instrument_id);

    let execution_price = from_ib_price(execution.price, price_magnifier);

    let order_side = IbAction::from(execution.side).order_side();

    let instrument = instrument_provider
        .find(&instrument_id)
        .context("Instrument not found")?;

    let last_qty = Quantity::new(execution.shares, instrument.size_precision());
    let last_px = Price::new(execution_price, instrument.price_precision());

    let commission_money = commission_money(
        commission,
        Currency::from_str(commission_currency)?,
        &execution.execution_id,
    );

    let ts_event = parse_execution_ts(execution, ts_init)?;

    let trade_id = TradeId::new(&execution.execution_id);

    let venue_order_id = fill_venue_order_id(execution);

    let client_order_id = normalized_order_ref(&execution.order_ref);
    let liquidity_side = execution_liquidity_side(&execution.last_liquidity);

    let mut report = FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        order_side,
        last_qty,
        last_px,
        commission_money,
        liquidity_side,
        client_order_id,
        None, // venue_position_id
        ts_event,
        ts_init,
        Some(nautilus_core::UUID4::new()),
    );
    report.avg_px = avg_px.map(|price: Price| price.as_decimal());

    Ok(report)
}

fn execution_liquidity_side(liquidity: &Liquidity) -> LiquiditySide {
    match liquidity {
        Liquidity::AddedLiquidity => LiquiditySide::Maker,
        Liquidity::RemovedLiquidity => LiquiditySide::Taker,
        Liquidity::None => LiquiditySide::NoLiquiditySide,
        Liquidity::LiquidityRoutedOut => {
            log::warn!(
                "IB execution liquidity was routed out and has no maker/taker representation"
            );
            LiquiditySide::NoLiquiditySide
        }
        Liquidity::Unknown(code) => {
            log::warn!("IB execution used unknown liquidity code {code}");
            LiquiditySide::NoLiquiditySide
        }
    }
}

/// Whether IB reports the order complete at its filled quantity while its remaining quantity is
/// above 0.
///
/// IB measures a cash quantity order's remaining quantity against its own estimate of the base
/// quantity, so a filled forex `cashQty` order reports `Filled` with `remaining` above 0.
pub(crate) fn is_filled_below_estimate(order_status: &OrderStatus) -> bool {
    IbOrderStatus::try_from(&order_status.status)
        .is_ok_and(|status| status == IbOrderStatus::Filled)
        && order_status.filled > 0.0
        && order_status.remaining > 0.0
}

/// [`parse_order_status_to_report`], with the order reference still to be identified.
pub(super) fn parse_order_status_to_unidentified_report(
    order_status: &OrderStatus,
    order: Option<&IbOrder>,
    instrument_id: InstrumentId,
    account_id: AccountId,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    ts_init: UnixNanos,
) -> anyhow::Result<Unidentified<OrderStatusReport>> {
    parse_order_status_to_report(
        order_status,
        order,
        instrument_id,
        account_id,
        instrument_provider,
        ts_init,
    )
    .map(|report| Unidentified::new(report, (order_status.client_id, order_status.order_id)))
}

/// Parse an IB order status to a Nautilus `OrderStatusReport`.
///
/// An `Inactive` order reports `ACCEPTED`: TWS can still work it, as one it holds for a short-sale
/// locate, and a rejection would free a strategy to send it again.
///
/// # Errors
///
/// Returns an error if parsing fails.
pub fn parse_order_status_to_report(
    order_status: &OrderStatus,
    order: Option<&ibapi::orders::Order>,
    instrument_id: InstrumentId,
    account_id: AccountId,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let price_magnifier = instrument_provider.get_price_magnifier(&instrument_id);

    let mut nautilus_status = match IbOrderStatus::try_from(&order_status.status) {
        Ok(IbOrderStatus::Inactive) => NautilusOrderStatus::Accepted,
        Ok(status) => status.nautilus_status(),
        _ => {
            log::warn!(
                "Unknown order status: {}, defaulting to SUBMITTED",
                order_status.status.as_str()
            );
            NautilusOrderStatus::Submitted
        }
    };

    let order_side = if let Some(order) = order {
        IbAction::from(order.action).order_side()
    } else {
        // Default to Buy if order not available
        OrderSide::Buy
    };

    let instrument = instrument_provider.find(&instrument_id);

    let size_precision = instrument
        .as_ref()
        .map_or(0, |instr| instr.size_precision());
    let price_precision = instrument
        .as_ref()
        .map_or(0, |instr| instr.price_precision());

    let total_quantity = order.map_or(0.0, |order| order.total_quantity);

    let filled_below_estimate = is_filled_below_estimate(order_status);
    let quantity = if filled_below_estimate {
        Quantity::new(order_status.filled, size_precision)
    } else {
        Quantity::new(
            total_quantity.max(order_status.filled + order_status.remaining),
            size_precision,
        )
    };

    let filled_qty = Quantity::new(order_status.filled, size_precision);

    let average_fill_price = order_status.average_fill_price.unwrap_or(0.0);
    let include_avg_px = should_use_avg_fill_price(average_fill_price, &instrument_id);
    let avg_px = if include_avg_px {
        let avg_px = decimal_from_f64(average_fill_price)?
            .checked_div(Decimal::from(price_magnifier.max(1)))
            .context("IB average fill price out of range")?;
        Some(avg_px)
    } else {
        None
    };

    // IB can list a fully filled order, such as an IOC, as PendingCancel until its daily reset
    if filled_below_estimate
        || (order_status.filled > 0.0
            && order_status.remaining == 0.0
            && order_status.filled >= total_quantity)
    {
        nautilus_status = NautilusOrderStatus::Filled;
    } else if nautilus_status != NautilusOrderStatus::Canceled
        && order_status.filled > 0.0
        && (order_status.remaining > 0.0
            || order.is_some_and(|order| order.total_quantity > order_status.filled))
    {
        nautilus_status = NautilusOrderStatus::PartiallyFilled;
    }

    let venue_order_id = ib_venue_order_id(order_status.order_id, order_status.perm_id);

    let client_order_id = order.and_then(|order| normalized_order_ref(&order.order_ref));

    // Map order type from IB order if available
    let order_type = order.map_or(OrderType::Market, |order| {
        map_ib_order_type(ib_order_type_code(order), order.limit_price)
    });

    // A GTD order needs its expiry to be rebuilt from the report; IB still enforces the date,
    // so an unparsable one degrades to GTC rather than failing the whole report set
    let expire_time = order
        .filter(|order| !order.good_till_date.is_empty())
        .and_then(|order| match parse_execution_time(&order.good_till_date) {
            Ok(expire_time) => Some(expire_time),
            Err(e) => {
                log::warn!(
                    "Reporting IB order {} as GTC: cannot parse goodTillDate: {e}",
                    order_status.order_id
                );
                None
            }
        });

    // Map time in force from IB order if available
    let time_in_force = if let Some(order) = order {
        let ib_time_in_force = IbTimeInForce::from(order.tif.clone());

        if expire_time.is_some() {
            TimeInForce::Gtd
        } else if ib_time_in_force == IbTimeInForce::GoodTilDate {
            TimeInForce::Gtc
        } else {
            ib_time_in_force.nautilus_time_in_force()
        }
    } else {
        TimeInForce::Day // Default when order not available
    };

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        client_order_id,
        venue_order_id,
        order_side.into(),
        order_type,
        time_in_force,
        nautilus_status,
        quantity,
        filled_qty,
        ts_init, // ts_accepted
        ts_init, // ts_last
        ts_init,
        Some(nautilus_core::UUID4::new()), // report_id
    );

    if let Some(expire_time) = expire_time {
        report = report.with_expire_time(expire_time);
    }

    if let Some(order) = order {
        // IB reports a zero limit price on market-type orders, which reconciliation would
        // otherwise take as the fill price of an order it has no fills for
        if let Some(limit_price) = order.limit_price
            && matches!(
                order_type,
                OrderType::Limit
                    | OrderType::StopLimit
                    | OrderType::LimitIfTouched
                    | OrderType::TrailingStopLimit
                    | OrderType::MarketToLimit
            )
        {
            let converted = from_ib_price(limit_price, price_magnifier);
            report = report.with_price(Price::new(converted, price_precision));
        }

        let (trigger_price, limit_offset, trailing_offset, trailing_offset_type) =
            parse_ib_order_pricing_fields(order, order_type, price_magnifier, price_precision)?;

        if let Some(trigger_price) = trigger_price {
            report = report.with_trigger_price(trigger_price);
        }

        if matches!(
            order_type,
            OrderType::LimitIfTouched
                | OrderType::MarketIfTouched
                | OrderType::StopLimit
                | OrderType::StopMarket
                | OrderType::TrailingStopLimit
                | OrderType::TrailingStopMarket
        ) {
            report =
                report.with_trigger_type(ib_trigger_method_to_trigger_type(order.trigger_method));
        }

        if let Some(limit_offset) = limit_offset {
            report = report.with_limit_offset(limit_offset);
        }

        if let Some(trailing_offset) = trailing_offset {
            report = report.with_trailing_offset(trailing_offset);
        }

        if let Some(trailing_offset_type) = trailing_offset_type {
            report = report.with_trailing_offset_type(trailing_offset_type);
        }
    }

    if let Some(avg_px) = avg_px {
        report = report.with_avg_px(avg_px);
    }

    if let Some(display_size) = order
        .and_then(|order| order.display_size)
        .filter(|size| *size > 0 && f64::from(*size) < quantity.as_f64())
    {
        report = report.with_display_qty(Quantity::new(f64::from(display_size), size_precision));
    }

    Ok(report)
}

/// Returns the IB order type code of `order` (`LMT`, `TRAIL LIMIT`), or an empty string when unset.
pub(crate) fn ib_order_type_code(order: &IbOrder) -> &str {
    order.order_type.as_ref().map_or("", IbApiOrderType::as_str)
}

fn map_ib_order_type(order_type: &str, limit_price: Option<f64>) -> OrderType {
    if order_type == "IBALGO" && limit_price.is_some_and(|price| price != 0.0) {
        OrderType::Limit
    } else {
        IbOrderType::from_str(order_type)
            .map_or(OrderType::Market, IbOrderType::nautilus_order_type)
    }
}

#[allow(clippy::type_complexity)] // The tuple mirrors the four optional IB pricing fields.
fn parse_ib_order_pricing_fields(
    order: &ibapi::orders::Order,
    order_type: OrderType,
    price_magnifier: i32,
    price_precision: u8,
) -> anyhow::Result<(
    Option<Price>,
    Option<Decimal>,
    Option<Decimal>,
    Option<TrailingOffsetType>,
)> {
    if matches!(
        order_type,
        OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
    ) {
        let Some(trailing) = order.trailing() else {
            return Ok((None, None, None, None));
        };
        let trigger_price = trailing
            .stop_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));
        let (trailing_offset, trailing_offset_type) = match trailing.trail {
            TrailBy::Amount(amount) => (
                decimal_from_f64(amount)? / Decimal::from(price_magnifier),
                TrailingOffsetType::Price,
            ),
            TrailBy::Percent(percent) => (
                decimal_from_f64(percent)? * Decimal::from(100),
                TrailingOffsetType::BasisPoints,
            ),
        };
        let limit_offset = match trailing.limit {
            Some(TrailLimit::Offset(offset)) => {
                Some(decimal_from_f64(offset)? / Decimal::from(price_magnifier))
            }
            Some(TrailLimit::Price(_)) | None => None,
        };

        return Ok((
            trigger_price,
            limit_offset,
            Some(trailing_offset),
            Some(trailing_offset_type),
        ));
    }

    let trigger_price = order
        .aux_price
        .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));

    Ok((trigger_price, None, None, None))
}

fn decimal_from_f64(value: f64) -> anyhow::Result<Decimal> {
    Decimal::from_str(&value.to_string())
        .with_context(|| format!("Failed to convert IB floating-point value {value} to Decimal"))
}

/// Returns when IB executed `execution`, or `ts_init`, with a warning, when the time names a
/// time zone the adapter does not know.
///
/// # Errors
///
/// Returns an error if the time is malformed or does not exist in its time zone.
pub fn parse_execution_ts(execution: &Execution, ts_init: UnixNanos) -> anyhow::Result<UnixNanos> {
    Ok(read_execution_ts(execution)?.unwrap_or_else(|| {
        log::warn!(
            "IB execution {} has an unknown time zone in '{}', using the time it was received",
            execution.execution_id,
            execution.time
        );
        ts_init
    }))
}

/// Returns when IB executed `execution`, or `None` when the time names a time zone the adapter
/// does not know.
///
/// ibapi reads only the gateway's UTC rendering of the time, so a zone-named rendering is
/// resolved here.
///
/// # Errors
///
/// Returns an error if the time is malformed or does not exist in its time zone.
pub(crate) fn read_execution_ts(execution: &Execution) -> anyhow::Result<Option<UnixNanos>> {
    if let Some(time) = execution.time_utc() {
        return Ok(Some(ib_timestamp_to_unix_nanos(&time)));
    }

    let (wall_clock, tz_str) = split_ib_time(&execution.time)?;
    resolve_ib_time_zone(tz_str)
        .map(|zone| localize(wall_clock, &zone, tz_str, &execution.time))
        .transpose()
}

/// Parse IB execution time to `UnixNanos`.
///
/// Supported IB formats:
/// - `20230223 00:43:36 Universal`
/// - `20230223 00:43:36 UTC`
/// - `20230223 00:43:36 MET`
/// - `20230223 00:43:36 America/New_York`
/// - `20230223 00:43:36 EDT`
/// - `20230223 00:43:36 Eastern Standard Time`
/// - `20230223 00:43:36` (assumed UTC)
/// - `20250225-15:15:00` (assumed UTC)
///
/// A zone is looked up in Jiff's bundled IANA tz database first, which covers names such as
/// `MET`, `EST` and `America/New_York`. IB can also send an abbreviation, a Windows time zone ID,
/// or another zone name that the database lacks. `WEST`, `CEST`, `EEST`, `EDT`, `CDT`, `CST`,
/// `MDT`, `PDT`, `PST`, `AKST`, and `AKDT` name one offset on any date, and `CDT`, `CST` and `PST`
/// are read as the North American zones. A Windows time zone ID, or a name such as `BRT` or
/// `British Summer Time`, follows the daylight saving time of its region. Other ambiguous
/// abbreviations, such as `IST`, stay unknown.
///
/// # Errors
///
/// Returns an error if the timestamp is malformed, the timezone is
/// unrecognized, or the local time is non-existent (a DST spring-forward gap).
/// DST fall-back folds resolve to the earliest matching instant.
pub fn parse_execution_time(time_str: &str) -> anyhow::Result<UnixNanos> {
    let (wall_clock, tz_str) = split_ib_time(time_str)?;
    let zone = resolve_ib_time_zone(tz_str).ok_or_else(|| {
        anyhow::anyhow!(
            "Unrecognized execution timezone '{tz_str}' in '{time_str}'. Configure TWS / IB Gateway to emit a standard timezone (e.g. UTC)"
        )
    })?;
    localize(wall_clock, &zone, tz_str, time_str)
}

// The wall clock and the zone name of an IB time, with an empty name for UTC
fn split_ib_time(time_str: &str) -> anyhow::Result<(DateTime, &str)> {
    const NAIVE_FORMAT: &str = "%Y%m%d %H:%M:%S";

    let parse = |naive: &str| {
        DateTime::strptime(NAIVE_FORMAT, naive)
            .map_err(|e| anyhow::anyhow!("Failed to parse execution timestamp '{time_str}': {e}"))
    };

    // Hyphenated, space-less form (e.g. "20250225-15:15:00") is always UTC.
    if !time_str.contains(' ') {
        return Ok((parse(&time_str.replace('-', " "))?, ""));
    }

    // Split into at most three parts: date, time, and the optional zone name, which can hold
    // spaces, as a Windows time zone ID does
    let mut parts = time_str.splitn(3, ' ');

    let (Some(date), Some(time)) = (parts.next(), parts.next()) else {
        anyhow::bail!("Invalid execution time format: {time_str}");
    };

    let tz_str = parts.next().unwrap_or("").trim();
    Ok((parse(&format!("{date} {time}"))?, tz_str))
}

// Unicode CLDR `windowsZones`, territory 001
const WINDOWS_TIME_ZONES: &[(&str, &str)] = &[
    ("Hawaiian Standard Time", "Pacific/Honolulu"),
    ("Alaskan Standard Time", "America/Anchorage"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("US Mountain Standard Time", "America/Phoenix"),
    ("Mountain Standard Time", "America/Denver"),
    ("Central Standard Time", "America/Chicago"),
    ("Eastern Standard Time", "America/New_York"),
    ("Atlantic Standard Time", "America/Halifax"),
    ("GMT Standard Time", "Europe/London"),
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("India Standard Time", "Asia/Kolkata"),
    ("China Standard Time", "Asia/Shanghai"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("W. Australia Standard Time", "Australia/Perth"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("Cen. Australia Standard Time", "Australia/Adelaide"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("New Zealand Standard Time", "Pacific/Auckland"),
];

// Gateway zone names from ibapi's alias table, which ibapi does not export
const GATEWAY_TIME_ZONES: &[(&str, &str)] = &[
    (
        "\u{4e2d}\u{56fd}\u{6807}\u{51c6}\u{65f6}\u{95f4}",
        "Asia/Shanghai",
    ),
    ("\u{5317}\u{4eac}\u{65f6}\u{95f4}", "Asia/Shanghai"),
    ("Greenwich Mean Time", "Europe/London"),
    ("British Summer Time", "Europe/London"),
    ("SGT", "Asia/Singapore"),
    ("BRT", "America/Sao_Paulo"),
    ("Brasilia Standard Time", "America/Sao_Paulo"),
    ("Eastern European Standard Time", "Europe/Athens"),
    ("Eastern European Summer Time", "Europe/Athens"),
    ("FLE Standard Time", "Europe/Helsinki"),
    ("Central European Summer Time", "Europe/Warsaw"),
];

fn resolve_ib_time_zone(tz_str: &str) -> Option<TimeZone> {
    if tz_str.is_empty() || tz_str.eq_ignore_ascii_case("Z") {
        return Some(TimeZone::UTC);
    }

    if let Ok(zone) = get_timezone(tz_str) {
        return Some(zone);
    }

    let hours = match tz_str.to_ascii_uppercase().as_str() {
        "WEST" => 1,
        "CEST" => 2,
        "EEST" => 3,
        "EDT" => -4,
        "CDT" => -5,
        "CST" | "MDT" => -6,
        "PDT" => -7,
        "PST" | "AKDT" => -8,
        "AKST" => -9,
        _ => {
            let (_, iana) = WINDOWS_TIME_ZONES
                .iter()
                .chain(GATEWAY_TIME_ZONES)
                .find(|(name, _)| name.eq_ignore_ascii_case(tz_str))?;
            return get_timezone(iana).ok();
        }
    };
    Offset::from_hours(hours).ok().map(TimeZone::fixed)
}

fn localize(
    wall_clock: DateTime,
    zone: &TimeZone,
    tz_str: &str,
    time_str: &str,
) -> anyhow::Result<UnixNanos> {
    let ambiguous = zone.to_ambiguous_timestamp(wall_clock);
    let utc = match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { .. } => ambiguous.unambiguous()?,
        // Fall-back fold: take the earliest instant (worst case ~1h skew).
        AmbiguousOffset::Fold { .. } => ambiguous.earlier()?,
        AmbiguousOffset::Gap { .. } => {
            anyhow::bail!("Execution timestamp '{time_str}' is non-existent in timezone '{tz_str}'")
        }
    };
    datetime_to_unix_nanos(utc, time_str)
}

fn datetime_to_unix_nanos(dt: Timestamp, time_str: &str) -> anyhow::Result<UnixNanos> {
    let nanos: u64 = dt
        .as_nanosecond()
        .try_into()
        .map_err(|_| anyhow::anyhow!("Execution timestamp '{time_str}' was before Unix epoch"))?;
    Ok(UnixNanos::new(nanos))
}

#[cfg(test)]
mod tests {
    use ibapi::{
        contracts::Contract,
        orders::{Action, ExecutionSide, Liquidity, OptionExerciseType, Order, OrderStatusKind},
    };
    #[cfg(feature = "execution")]
    use nautilus_execution::reconciliation::{
        generate_external_order_status_events, generate_reconciliation_order_events,
    };
    use nautilus_model::{
        enums::{AssetClass, PositionSide, TrailingOffsetType, TriggerType},
        identifiers::{Symbol, Venue},
        instruments::{
            CurrencyPair, FuturesContract, InstrumentAny,
            stubs::{equity_aapl, equity_aapl_itch},
        },
    };
    #[cfg(feature = "execution")]
    use nautilus_model::{
        events::OrderEventAny,
        orders::{Order as NautilusOrder, OrderTestBuilder},
    };
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use super::*;
    use crate::{
        config::InteractiveBrokersInstrumentProviderConfig,
        execution::{order_references::OrderReferences, reports::IbReportContext},
        providers::instruments::InteractiveBrokersInstrumentProvider,
    };

    // The report under the client order ID its order reference identifies on its own
    fn identify_report(report: Unidentified<OrderStatusReport>) -> OrderStatusReport {
        let (mut reports, _) = OrderReferences::default().identify(None, vec![report], Vec::new());
        reports.remove(0)
    }

    fn create_test_instrument_provider() -> InteractiveBrokersInstrumentProvider {
        let config = InteractiveBrokersInstrumentProviderConfig::default();
        InteractiveBrokersInstrumentProvider::new(config).unwrap()
    }

    fn create_test_instrument_id() -> InstrumentId {
        InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"))
    }

    use rstest::rstest;

    fn create_test_avg_px_provider() -> InteractiveBrokersInstrumentProvider {
        let provider = InteractiveBrokersInstrumentProvider::new(
            crate::config::InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(InstrumentAny::Equity(equity_aapl()), 265_598, 1);
        provider
    }

    // A fill with a 1.00 commission, so IB's average cost differs from the entry price and a
    // test tells an accepted entry price from a kept average cost
    fn create_test_entry_fill(
        side: OrderSide,
        qty: &str,
        px: &str,
        trade_id: &str,
        ts_event: u64,
    ) -> FillReport {
        FillReport::new(
            AccountId::from("IB-DU001"),
            equity_aapl().id,
            VenueOrderId::new(format!("PERM-{trade_id}")),
            TradeId::new(trade_id),
            side,
            Quantity::from(qty),
            Price::from(px),
            Money::from("1.00 USD"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(ts_event),
            UnixNanos::default(),
            None,
        )
    }

    fn create_test_entry_position_report(
        side: PositionSide,
        qty: &str,
        venue_avg_px: &str,
    ) -> PositionStatusReport {
        PositionStatusReport::new(
            AccountId::from("IB-DU001"),
            equity_aapl().id,
            side,
            Quantity::from(qty),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
            None,
            Some(Decimal::from_str(venue_avg_px).unwrap()),
        )
        // As `generate_position_status_reports` builds it
        .with_avg_px_open_precision(equity_aapl().price_precision())
        .with_avg_px_open_reconciliation(AvgPxReconciliation::OpeningOnly)
    }

    fn rebuild_avg_px_open(
        position_report: PositionStatusReport,
        evidence: &FillEvidence,
    ) -> Option<Decimal> {
        let mut position_reports = vec![position_report];
        fill_position_avg_px_from_fills(
            &mut position_reports,
            evidence,
            &create_test_avg_px_provider(),
        );
        position_reports[0].avg_px_open
    }

    #[rstest]
    // IB's average cost is the entry price plus the opening commissions per unit for a long,
    // minus them for a short, rounded to the price precision
    #[case::fills_open_position(
        PositionSide::Long,
        vec![(OrderSide::Buy, "7", "229.67")],
        "229.81",
        "229.67"
    )]
    #[case::fills_average_in(
        PositionSide::Long,
        vec![(OrderSide::Buy, "5", "229.00"), (OrderSide::Buy, "2", "232.50")],
        "230.29",
        "230.00"
    )]
    #[case::reduce_keeps_entry(
        PositionSide::Long,
        vec![(OrderSide::Buy, "4", "229.00"), (OrderSide::Buy, "4", "231.00"), (OrderSide::Sell, "1", "235.00")],
        "230.25",
        "230.00"
    )]
    #[case::flip_carries_no_commission(
        PositionSide::Short,
        vec![(OrderSide::Buy, "2", "230.00"), (OrderSide::Sell, "8", "228.00"), (OrderSide::Sell, "1", "221.00")],
        "226.86",
        "227.00"
    )]
    #[case::fills_partial_history(
        PositionSide::Long,
        vec![(OrderSide::Buy, "2", "230.00")],
        "229.81",
        "229.81"
    )]
    #[case::remnant_closed_then_reopened(
        PositionSide::Long,
        vec![(OrderSide::Sell, "7", "229.00"), (OrderSide::Buy, "7", "231.00")],
        "231.14",
        "231.00"
    )]
    #[case::remnant_flipped_in_window(
        PositionSide::Short,
        vec![(OrderSide::Sell, "7", "228.00"), (OrderSide::Sell, "1", "221.00")],
        "226.86",
        "227.00"
    )]
    #[case::remnant_reduced_in_window(
        PositionSide::Long,
        vec![(OrderSide::Sell, "2", "235.00")],
        "229.81",
        "229.81"
    )]
    #[case::no_fills(PositionSide::Long, vec![], "229.81", "229.81")]
    // A missing execution that IB never returned leaves no parse gap, but the fills then
    // disagree with IB's average cost
    #[case::average_cost_disagrees(
        PositionSide::Long,
        vec![(OrderSide::Buy, "7", "229.67")],
        "230.50",
        "230.50"
    )]
    fn test_fill_position_avg_px_from_fills(
        #[case] position_side: PositionSide,
        #[case] fills: Vec<(OrderSide, &str, &str)>,
        #[case] venue_avg_px: &str,
        #[case] expected: &str,
    ) {
        let other_fill = FillReport::new(
            AccountId::from("IB-DU001"),
            InstrumentId::from("MSFT.NASDAQ"),
            VenueOrderId::new("PERM-9"),
            TradeId::new("T-OTHER"),
            OrderSide::Sell,
            Quantity::from(7),
            Price::from("150.00"),
            Money::from("1.00 USD"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1),
            UnixNanos::default(),
            None,
        );
        let mut reports: Vec<_> = fills
            .into_iter()
            .enumerate()
            .rev()
            .map(|(index, (side, qty, px))| {
                create_test_entry_fill(side, qty, px, &format!("T-{index}"), index as u64 + 10)
            })
            .collect();
        reports.push(other_fill);
        let evidence = FillEvidence {
            reports,
            ..Default::default()
        };

        let avg_px_open = rebuild_avg_px_open(
            create_test_entry_position_report(position_side, "7", venue_avg_px),
            &evidence,
        );

        assert_eq!(avg_px_open, Some(Decimal::from_str(expected).unwrap()));
    }

    // SAP.IBIS routes by SMART and SAP.FWB to FWB under one contract ID; IB reports the one SAP
    // position under SAP.IBIS
    #[rstest]
    #[case::fills_hold_other_route(&[("SAP.FWB", OrderSide::Buy), ("SAP.IBIS", OrderSide::Buy), ("SAP.IBIS", OrderSide::Sell)], &[], &[], "SAP.FWB")]
    #[case::no_fills(&[], &[], &[], "SAP.IBIS")]
    #[case::fills_hold_both(&[("SAP.FWB", OrderSide::Buy), ("SAP.IBIS", OrderSide::Buy)], &[], &[], "SAP.IBIS")]
    #[case::cached_position(&[("SAP.FWB", OrderSide::Buy)], &["SAP.IBIS"], &[], "SAP.IBIS")]
    #[case::fills_incomplete(&[("SAP.FWB", OrderSide::Buy)], &[], &["SAP.FWB"], "SAP.IBIS")]
    fn test_attribute_stock_positions_to_fills(
        #[case] fills: &[(&str, OrderSide)],
        #[case] held: &[&str],
        #[case] missing: &[&str],
        #[case] expected: &str,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            crate::config::InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        for (id, route) in [("SAP.IBIS", "SMART"), ("SAP.FWB", "FWB")] {
            let instrument_id = InstrumentId::from(id);
            let mut equity = equity_aapl();
            equity.id = instrument_id;
            provider.insert_test_instrument(InstrumentAny::Equity(equity), 14_204, 1);
            provider.insert_test_contract(
                instrument_id,
                Contract {
                    contract_id: 14_204,
                    security_type: Some(ibapi::contracts::SecurityType::Stock),
                    exchange: ibapi::contracts::Exchange::from(route),
                    ..Default::default()
                },
            );
        }
        let reports = fills
            .iter()
            .enumerate()
            .map(|(index, (id, side))| {
                let mut fill =
                    create_test_entry_fill(*side, "1", "190.00", &format!("T-{index}"), 10);
                fill.instrument_id = InstrumentId::from(*id);
                fill
            })
            .collect();
        let evidence = FillEvidence {
            reports,
            missing_instruments: missing.iter().map(|id| InstrumentId::from(*id)).collect(),
            ..Default::default()
        };
        let mut report = create_test_entry_position_report(PositionSide::Long, "1", "190.00");
        report.instrument_id = InstrumentId::from("SAP.IBIS");
        let mut position_reports = vec![report];
        let held = held.iter().map(|id| InstrumentId::from(*id)).collect();

        attribute_stock_positions_to_fills(&mut position_reports, &evidence, &provider, &held);

        assert_eq!(
            position_reports[0].instrument_id,
            InstrumentId::from(expected)
        );
    }

    // AAPL.NASDAQ routes by SMART and AAPL.ARCA to ARCA under one contract ID. An order sent to
    // ARCA is reported as AAPL.ARCA from its echo, and its fills, named by the SMART route since
    // an execution's exchange is the one that filled it, follow the order; a fill of an order on
    // an instrument that shares no contract ID keeps its instrument
    #[rstest]
    #[case::routed_sibling("AAPL.ARCA", "AAPL.ARCA")]
    #[case::other_contract("MSFT.NASDAQ", "AAPL.NASDAQ")]
    fn test_align_fill_instruments_to_orders(#[case] order_id: &str, #[case] expected: &str) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            crate::config::InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        for (id, route) in [("AAPL.NASDAQ", "SMART"), ("AAPL.ARCA", "ARCA")] {
            let instrument_id = InstrumentId::from(id);
            let mut equity = equity_aapl();
            equity.id = instrument_id;
            provider.insert_test_instrument(InstrumentAny::Equity(equity), 265_598, 1);
            provider.insert_test_contract(
                instrument_id,
                Contract {
                    contract_id: 265_598,
                    security_type: Some(ibapi::contracts::SecurityType::Stock),
                    exchange: ibapi::contracts::Exchange::from(route),
                    ..Default::default()
                },
            );
        }
        let mut fill = create_test_entry_fill(OrderSide::Buy, "1", "190.00", "T-1", 10);
        fill.instrument_id = InstrumentId::from("AAPL.NASDAQ");
        let order = OrderStatusReport::new(
            fill.account_id,
            InstrumentId::from(order_id),
            None,
            fill.venue_order_id,
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Day,
            NautilusOrderStatus::Filled,
            Quantity::from(1),
            Quantity::from(1),
            UnixNanos::from(10),
            UnixNanos::from(10),
            UnixNanos::from(10),
            None,
        );
        let mut fills = vec![fill];

        align_fill_instruments_to_orders(&[order], &mut fills, &provider);

        assert_eq!(fills[0].instrument_id, InstrumentId::from(expected));
    }

    // A ZC-like contract: IB prices it in cents (magnifier 100) and its multiplier is 5000
    #[rstest]
    fn test_fill_position_avg_px_from_fills_for_magnified_contract() {
        let instrument = InstrumentAny::from(
            FuturesContract::builder()
                .instrument_id(InstrumentId::from("ZCZ6.CBOT"))
                .raw_symbol(Symbol::from("ZCZ6"))
                .asset_class(AssetClass::Commodity)
                .exchange(Ustr::from("CBOT"))
                .underlying(Ustr::from("ZC"))
                .activation_ns(UnixNanos::default())
                .expiration_ns(UnixNanos::from(1_800_000_000_000_000_000_u64))
                .currency(Currency::USD())
                .price_precision(4)
                .price_increment(Price::from("0.0025"))
                .multiplier(Quantity::from(5000))
                .lot_size(Quantity::from(1))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );
        let instrument_id = instrument.id();
        let provider = create_test_instrument_provider();
        provider.insert_test_instrument(instrument.clone(), 265_598, 100);

        // IB's average cost is the price in the contract's currency times the multiplier, so the
        // multiplier alone converts it, and the magnifier does not
        let avg_px_open = IbReportContext::position_avg_px_open(&instrument, 24_340.51);
        assert_eq!(avg_px_open, Some(Decimal::from_str("4.8681").unwrap()));

        let fill = FillReport::new(
            AccountId::from("IB-DU001"),
            instrument_id,
            VenueOrderId::new("PERM-1"),
            TradeId::new("T-1"),
            OrderSide::Buy,
            Quantity::from(1),
            Price::from("4.8675"),
            Money::from("3.01 USD"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(10),
            UnixNanos::default(),
            None,
        );
        let mut position_reports = vec![PositionStatusReport::new(
            AccountId::from("IB-DU001"),
            instrument_id,
            PositionSide::Long,
            Quantity::from(1),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
            None,
            avg_px_open,
        )];

        let evidence = FillEvidence {
            reports: vec![fill],
            ..Default::default()
        };

        fill_position_avg_px_from_fills(&mut position_reports, &evidence, &provider);

        // The fill price plus 3.01 / 5000 = 0.000602 reproduces IB's 4.868102, within the rounding
        // of the average cost, so the entry price replaces it
        assert_eq!(
            position_reports[0].avg_px_open,
            Some(Decimal::from_str("4.8675").unwrap())
        );
    }

    #[rstest]
    // The fills reproduce IB's average cost: their entry price replaces it, unrounded
    #[case::replaced(vec![(OrderSide::Buy, "7", "229.67")], "229.81", None)]
    // IB's rounded average cost is kept, and so is its one-tick precision
    #[case::kept_without_fills(vec![], "229.81", Some(2))]
    #[case::kept_when_fills_disagree(vec![(OrderSide::Buy, "7", "229.67")], "230.50", Some(2))]
    fn test_fill_position_avg_px_from_fills_sets_the_average_precision(
        #[case] fills: Vec<(OrderSide, &str, &str)>,
        #[case] venue_avg_px: &str,
        #[case] expected: Option<u8>,
    ) {
        let evidence = FillEvidence {
            reports: fills
                .into_iter()
                .enumerate()
                .map(|(index, (side, qty, px))| {
                    create_test_entry_fill(side, qty, px, &format!("T-{index}"), index as u64 + 10)
                })
                .collect(),
            ..Default::default()
        };
        let mut position_reports = vec![create_test_entry_position_report(
            PositionSide::Long,
            "7",
            venue_avg_px,
        )];

        fill_position_avg_px_from_fills(
            &mut position_reports,
            &evidence,
            &create_test_avg_px_provider(),
        );

        assert_eq!(position_reports[0].avg_px_open_precision, expected);
    }

    #[rstest]
    fn test_fill_position_avg_px_from_fills_keeps_venue_average_for_other_commission_currency() {
        let mut fill = create_test_entry_fill(OrderSide::Buy, "7", "229.67", "T-1", 10);
        fill.commission = Money::from("1.00 EUR");
        let evidence = FillEvidence {
            reports: vec![fill],
            ..Default::default()
        };

        let avg_px_open = rebuild_avg_px_open(
            create_test_entry_position_report(PositionSide::Long, "7", "229.81"),
            &evidence,
        );

        assert_eq!(avg_px_open, Some(Decimal::from_str("229.81").unwrap()));
    }

    #[rstest]
    // A small PAXOS crypto lot: IB's average cost includes the 0.20031 USD commission, while the
    // fill report carries it rounded to 0.20, which moves the expected average cost by 0.039,
    // several ticks, so only a tolerance sized to that rounding accepts the entry price
    #[case::commission_rounded_to_cents(
        vec![(OrderSide::Buy, "0.00795734", "2507.10")],
        "0.00795734",
        "2532.27",
        "2507.10"
    )]
    #[case::average_cost_disagrees(
        vec![(OrderSide::Buy, "0.00795734", "2507.10")],
        "0.00795734",
        "2540.00",
        "2540.00"
    )]
    // Closing 0.0099 of 0.01 ETH retains 1% of the opening commission, so the rounding allowance
    // shrinks with it to 0.51 per ETH instead of staying at 50.01, and an average cost 10 away
    // from the fills still keeps the venue average
    #[case::partial_close_agrees(
        vec![(OrderSide::Buy, "0.01", "2500.00"), (OrderSide::Sell, "0.0099", "2510.00")],
        "0.0001",
        "2520.00",
        "2500.00"
    )]
    #[case::partial_close_disagrees(
        vec![(OrderSide::Buy, "0.01", "2500.00"), (OrderSide::Sell, "0.0099", "2510.00")],
        "0.0001",
        "2530.00",
        "2530.00"
    )]
    fn test_fill_position_avg_px_from_fills_allows_commission_rounding(
        #[case] fills: Vec<(OrderSide, &str, &str)>,
        #[case] position_qty: &str,
        #[case] venue_avg_px: &str,
        #[case] expected: &str,
    ) {
        let instrument = CurrencyPair::builder()
            .instrument_id(InstrumentId::from("ETH/USD.PAXOS"))
            .raw_symbol(Symbol::from("ETH.USD"))
            .base_currency(Currency::from("ETH"))
            .quote_currency(Currency::USD())
            .price_precision(2)
            .size_precision(8)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00000001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let instrument_id = instrument.id;
        let provider = InteractiveBrokersInstrumentProvider::new(
            crate::config::InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(InstrumentAny::CurrencyPair(instrument), 495_759_171, 1);
        let reports = fills
            .into_iter()
            .enumerate()
            .map(|(index, (side, qty, px))| {
                FillReport::new(
                    AccountId::from("IB-DU001"),
                    instrument_id,
                    VenueOrderId::new(format!("PERM-{index}")),
                    TradeId::new(format!("T-{index}")),
                    side,
                    Quantity::from(qty),
                    Price::from(px),
                    Money::from("0.20 USD"),
                    LiquiditySide::Taker,
                    None,
                    None,
                    UnixNanos::from(index as u64 + 10),
                    UnixNanos::default(),
                    None,
                )
            })
            .collect();
        let evidence = FillEvidence {
            reports,
            ..Default::default()
        };
        let mut position_reports = vec![PositionStatusReport::new(
            AccountId::from("IB-DU001"),
            instrument_id,
            PositionSide::Long,
            Quantity::from(position_qty),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
            None,
            Some(Decimal::from_str(venue_avg_px).unwrap()),
        )];

        fill_position_avg_px_from_fills(&mut position_reports, &evidence, &provider);

        assert_eq!(
            position_reports[0].avg_px_open,
            Some(Decimal::from_str(expected).unwrap())
        );
    }

    // Paper PAXOS reported an average cost of -11620.02 for an ETH position bought near 2248
    #[rstest]
    #[case::negative(-11_620.021_886_495_475, None)]
    #[case::zero(0.0, None)]
    #[case::positive(2_248.36, Some("2248.36"))]
    fn test_position_avg_px_open_ignores_an_average_cost_that_is_not_positive(
        #[case] average_cost: f64,
        #[case] expected: Option<&str>,
    ) {
        let instrument = crate::stubs::currency_pair("ETH", "USD", 2, "0.01");

        assert_eq!(
            IbReportContext::position_avg_px_open(&instrument, average_cost),
            expected.map(|px| Decimal::from_str(px).unwrap())
        );
    }

    // IB execution times have one second resolution, so a position that opens in the second its
    // predecessor closed has no known order of fills and keeps IB's commission-inclusive average
    #[rstest]
    fn test_fill_position_avg_px_from_fills_does_not_compare_a_same_second_reopen() {
        let evidence = FillEvidence {
            reports: vec![
                create_test_entry_fill(OrderSide::Buy, "100", "11.80", "T-1", 5),
                create_test_entry_fill(OrderSide::Sell, "100", "11.89", "T-2", 10),
                create_test_entry_fill(OrderSide::Buy, "900", "11.88", "T-3", 10),
            ],
            ..Default::default()
        };
        let mut position_reports = vec![create_test_entry_position_report(
            PositionSide::Long,
            "900",
            "11.89",
        )];

        fill_position_avg_px_from_fills(
            &mut position_reports,
            &evidence,
            &create_test_avg_px_provider(),
        );

        let report = &position_reports[0];
        assert_eq!(
            report.avg_px_open,
            Some(Decimal::from_str("11.89").unwrap())
        );
        assert_eq!(
            report.avg_px_open_reconciliation,
            AvgPxReconciliation::OpeningOnly
        );
    }

    #[rstest]
    // A replaced average is the fill entry and is compared; a kept IB average cost includes
    // commissions and is not. A missing average cost takes the entry of a lot opened in the window
    #[case::replaced(
        vec![(OrderSide::Buy, "7", "229.67")],
        Some("229.81"),
        Some("229.67"),
        AvgPxReconciliation::Match
    )]
    #[case::opened_before_window(vec![], Some("229.81"), Some("229.81"), AvgPxReconciliation::OpeningOnly)]
    #[case::reduced_in_window(
        vec![(OrderSide::Sell, "1", "231.00")],
        Some("229.81"),
        Some("229.81"),
        AvgPxReconciliation::OpeningOnly
    )]
    #[case::missing_average_cost(
        vec![(OrderSide::Buy, "7", "229.67")],
        None,
        Some("229.67"),
        AvgPxReconciliation::Match
    )]
    #[case::missing_average_cost_opened_before_window(
        vec![],
        None,
        None,
        AvgPxReconciliation::OpeningOnly
    )]
    fn test_fill_position_avg_px_from_fills_marks_kept_average_cost_opening_only(
        #[case] fills: Vec<(OrderSide, &str, &str)>,
        #[case] venue_avg_px: Option<&str>,
        #[case] expected_avg_px: Option<&str>,
        #[case] expected_reconciliation: AvgPxReconciliation,
    ) {
        let evidence = FillEvidence {
            reports: fills
                .into_iter()
                .enumerate()
                .map(|(index, (side, qty, px))| {
                    create_test_entry_fill(side, qty, px, &format!("T-{index}"), index as u64 + 10)
                })
                .collect(),
            ..Default::default()
        };
        let mut report = create_test_entry_position_report(PositionSide::Long, "7", "229.81");
        report.avg_px_open = venue_avg_px.map(|px| Decimal::from_str(px).unwrap());
        let mut position_reports = vec![report];

        fill_position_avg_px_from_fills(
            &mut position_reports,
            &evidence,
            &create_test_avg_px_provider(),
        );

        let report = &position_reports[0];
        assert_eq!(
            report.avg_px_open,
            expected_avg_px.map(|px| Decimal::from_str(px).unwrap())
        );
        assert_eq!(report.avg_px_open_reconciliation, expected_reconciliation);
    }

    #[rstest]
    // Long 1 before the window, then BUY 1 at 100 and a SELL 1 that failed to parse. Without
    // the SELL the replay infers a flat start and a lot opened at 100, which matches an average
    // cost of 101.00, so only the parse gap keeps the venue average
    #[case::instrument_missing(false, vec![equity_aapl().id], "101.00")]
    #[case::all_missing(true, vec![], "101.00")]
    #[case::other_instrument_missing(false, vec![InstrumentId::from("MSFT.NASDAQ")], "100.00")]
    fn test_fill_position_avg_px_from_fills_keeps_venue_average_for_missing_executions(
        #[case] missing_all: bool,
        #[case] missing_instruments: Vec<InstrumentId>,
        #[case] expected: &str,
    ) {
        let evidence = FillEvidence {
            reports: vec![create_test_entry_fill(
                OrderSide::Buy,
                "1",
                "100.00",
                "T-1",
                10,
            )],
            combo_leg_reports: Vec::new(),
            missing_all,
            missing_instruments: missing_instruments.into_iter().collect(),
            missing_commission_orders: AHashSet::new(),
            exercise_venue_order_ids: AHashSet::new(),
            execution_ids: AHashSet::new(),
        };

        let avg_px_open = rebuild_avg_px_open(
            create_test_entry_position_report(PositionSide::Long, "1", "101.00"),
            &evidence,
        );

        assert_eq!(avg_px_open, Some(Decimal::from_str(expected).unwrap()));
    }

    #[rstest]
    // Fill reports arrive in commission order, so fills sharing a timestamp have no known
    // execution order. In each case one delivery order would reconstruct an entry price that
    // matches IB's average cost; with the tied group made ambiguous the venue average stands,
    // and a later fill from flat sets the entry again
    #[case::opposite_sides(
        PositionSide::Long,
        "2",
        vec![(OrderSide::Buy, "2", "110.00"), (OrderSide::Sell, "2", "120.00")],
        vec![(OrderSide::Buy, "1", "100.00")],
        "105.50",
        "105.50"
    )]
    #[case::same_side_flip(
        PositionSide::Long,
        "2",
        vec![(OrderSide::Buy, "1", "100.00"), (OrderSide::Buy, "2", "110.00")],
        vec![],
        "110.50",
        "110.50"
    )]
    #[case::same_side_from_flat(
        PositionSide::Long,
        "2",
        vec![(OrderSide::Buy, "1", "100.00"), (OrderSide::Buy, "1", "110.00")],
        vec![],
        "106.00",
        "105.00"
    )]
    #[case::reopened_after_ambiguous_group(
        PositionSide::Long,
        "1",
        vec![(OrderSide::Buy, "1", "100.00"), (OrderSide::Sell, "1", "105.00")],
        vec![(OrderSide::Buy, "1", "110.00")],
        "111.00",
        "110.00"
    )]
    fn test_fill_position_avg_px_from_fills_same_timestamp_fills_ignore_delivery_order(
        #[case] position_side: PositionSide,
        #[case] quantity: &str,
        #[case] tied: Vec<(OrderSide, &str, &str)>,
        #[case] later: Vec<(OrderSide, &str, &str)>,
        #[case] venue_avg_px: &str,
        #[case] expected: &str,
        #[values(false, true)] reversed: bool,
    ) {
        let mut reports: Vec<_> = tied
            .into_iter()
            .enumerate()
            .map(|(index, (side, qty, px))| {
                create_test_entry_fill(side, qty, px, &format!("T-{index}"), 10)
            })
            .collect();

        if reversed {
            reports.reverse();
        }

        reports.extend(
            later
                .into_iter()
                .enumerate()
                .map(|(index, (side, qty, px))| {
                    create_test_entry_fill(side, qty, px, &format!("L-{index}"), 20 + index as u64)
                }),
        );
        let evidence = FillEvidence {
            reports,
            ..Default::default()
        };

        let avg_px_open = rebuild_avg_px_open(
            create_test_entry_position_report(position_side, quantity, venue_avg_px),
            &evidence,
        );

        assert_eq!(avg_px_open, Some(Decimal::from_str(expected).unwrap()));
    }

    #[rstest]
    #[case::with_combo_legs(true, "4.00")]
    #[case::without_combo_legs(false, "3.00")]
    fn test_fill_position_avg_px_from_fills_counts_combo_leg_fills(
        #[case] with_combo_legs: bool,
        #[case] expected: &str,
    ) {
        // Starting flat, SELL 2 at 5 and BUY 1 at 3 leave short 1, then a combo leg BUY 2 at 4
        // flips to long 1 at 4 with no commission in IB's average cost. Without the leg the
        // replay reads a pre-window long 2 and a lot opened at 3, whose 1.00 commission also
        // gives an average cost of 4.00, so only the leg fill gives the right entry
        let combo_leg_reports = if with_combo_legs {
            vec![create_test_entry_fill(
                OrderSide::Buy,
                "2",
                "4.00",
                "T-3",
                30,
            )]
        } else {
            Vec::new()
        };
        let evidence = FillEvidence {
            reports: vec![
                create_test_entry_fill(OrderSide::Sell, "2", "5.00", "T-1", 10),
                create_test_entry_fill(OrderSide::Buy, "1", "3.00", "T-2", 20),
            ],
            combo_leg_reports,
            ..Default::default()
        };

        let avg_px_open = rebuild_avg_px_open(
            create_test_entry_position_report(PositionSide::Long, "1", "4.00"),
            &evidence,
        );

        assert_eq!(avg_px_open, Some(Decimal::from_str(expected).unwrap()));
    }

    #[rstest]
    fn test_fill_missing_avg_px_uses_fill_reports() {
        let instrument_id = InstrumentId::from("ESZ6.XCME");
        let account_id = AccountId::from("IB-DU001");

        let order_report = |venue_order_id: &str, avg_px: Option<Decimal>| {
            let mut report = OrderStatusReport::new(
                account_id,
                instrument_id,
                None,
                VenueOrderId::new(venue_order_id),
                Some(OrderSide::Buy),
                OrderType::Market,
                TimeInForce::Day,
                NautilusOrderStatus::Filled,
                Quantity::from(3),
                Quantity::from(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            );
            report.avg_px = avg_px;
            report
        };

        let fill = |venue_order_id: &str, trade_id: &str, qty: u64, px: &str| {
            FillReport::new(
                account_id,
                instrument_id,
                VenueOrderId::new(venue_order_id),
                TradeId::new(trade_id),
                OrderSide::Buy,
                Quantity::from(qty),
                Price::from(px),
                Money::from("0.00 USD"),
                LiquiditySide::Taker,
                None,
                None,
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
        };

        let mut reports = vec![
            order_report("PERM-1", None),
            order_report("PERM-2", Some(Decimal::from(7))),
            order_report("PERM-3", None),
        ];
        let fills = vec![
            fill("PERM-1", "T-1", 1, "2.55"),
            fill("PERM-1", "T-2", 2, "2.40"),
            fill("PERM-2", "T-3", 3, "9.00"),
        ];

        fill_missing_avg_px(&mut reports, &fills);

        assert_eq!(reports[0].avg_px, Some(Decimal::from_str("2.45").unwrap()));
        assert_eq!(reports[1].avg_px, Some(Decimal::from(7)));
        assert_eq!(reports[2].avg_px, None);
    }

    #[rstest]
    #[case::combo(ibapi::contracts::SecurityType::Spread, true)]
    #[case::leg(ibapi::contracts::SecurityType::FuturesOption, false)]
    fn test_is_combo_execution(
        #[case] security_type: ibapi::contracts::SecurityType,
        #[case] expected: bool,
    ) {
        let exec_data = ibapi::orders::ExecutionData {
            contract: ibapi::contracts::Contract {
                security_type: Some(security_type),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(is_combo_execution(&exec_data), expected);
    }

    #[rstest]
    fn test_ibalgo_with_zero_limit_price_maps_to_market() {
        assert_eq!(map_ib_order_type("IBALGO", Some(0.0)), OrderType::Market);
    }

    #[rstest]
    #[case::utc_rendering("20261111-02:17:28Z")]
    #[case::zone_named_rendering("20261110 20:17:28 US/Central")]
    fn test_parse_execution_ts_reads_both_time_renderings(#[case] time: &str) {
        let execution = Execution {
            time: time.to_string(),
            ..Default::default()
        };

        assert_eq!(
            parse_execution_ts(&execution, UnixNanos::default()).unwrap(),
            UnixNanos::from("2026-11-11T02:17:28Z")
        );
    }

    #[rstest]
    fn test_parse_execution_time_hyphenated_format() {
        let time_str = "20250225-15:15:00";
        let result = parse_execution_time(time_str);
        assert!(result.is_ok());
        let timestamp = result.unwrap();
        assert!(timestamp.as_i64() > 0);
    }

    #[rstest]
    fn test_parse_execution_time_with_met_timezone() {
        // Regression for European paper accounts that IB stamps with `MET`.
        // MET (CET) in February observes standard time (UTC+1).
        let met = parse_execution_time("20230223 00:43:36 MET").unwrap();
        let utc = parse_execution_time("20230223 00:43:36 Universal").unwrap();
        // Local 00:43:36 MET == 2023-02-22 23:43:36 UTC, i.e. 1 hour before UTC.
        assert_eq!(
            met.as_i64(),
            utc.as_i64() - 3_600_000_000_000,
            "MET (CET) should be 1h ahead of UTC in February"
        );
        assert!(met.as_i64() > 0);
    }

    #[rstest]
    fn test_parse_execution_time_applies_dst_for_regional_timezone() {
        // Same zone, two seasons: EST (UTC-5) in winter vs EDT (UTC-4) in summer.
        // Equal offsets would mean DST is NOT being applied - a real regression.
        let winter = parse_execution_time("20230223 00:43:36 America/New_York").unwrap();
        let summer = parse_execution_time("20230715 00:43:36 America/New_York").unwrap();
        let winter_utc = parse_execution_time("20230223 00:43:36 Universal").unwrap();
        let summer_utc = parse_execution_time("20230715 00:43:36 Universal").unwrap();
        assert_eq!(winter.as_i64(), winter_utc.as_i64() + 5 * 3_600_000_000_000); // EST
        assert_eq!(summer.as_i64(), summer_utc.as_i64() + 4 * 3_600_000_000_000); // EDT
    }

    #[rstest]
    fn test_parse_execution_time_dst_fall_back_fold_resolves_to_earliest() {
        // CME US/Central account (bebop23's case): on 2023-11-05 fall-back night
        // 01:30 America/Chicago occurs twice. Resolve to earliest (CDT, 06:30 UTC),
        // don't drop the fill.
        let fold = parse_execution_time("20231105 01:30:00 America/Chicago").unwrap();
        assert_eq!(
            fold.as_i64(),
            parse_execution_time("20231105 06:30:00 Universal")
                .unwrap()
                .as_i64()
        );
        assert_ne!(
            fold.as_i64(),
            parse_execution_time("20231105 07:30:00 Universal")
                .unwrap()
                .as_i64()
        );
    }

    #[rstest]
    fn test_parse_execution_time_dst_spring_forward_gap_errors() {
        // 02:30 America/Chicago never exists on 2023-03-12 spring-forward night.
        let gap = parse_execution_time("20230312 02:30:00 America/Chicago");
        assert!(gap.is_err());
    }

    #[rstest]
    fn test_parse_execution_time_fixed_offset_zone_without_dst() {
        // Asia/Tokyo is JST (UTC+9) year-round - guards the no-DST path.
        let tokyo = parse_execution_time("20230223 00:43:36 Asia/Tokyo").unwrap();
        let utc = parse_execution_time("20230223 00:43:36 Universal").unwrap();
        assert_eq!(tokyo.as_i64(), utc.as_i64() - 9 * 3_600_000_000_000);
    }

    // Gateway zone names ibapi maps beyond the Windows zone IDs
    #[rstest]
    #[case::chinese_standard("\u{4e2d}\u{56fd}\u{6807}\u{51c6}\u{65f6}\u{95f4}", "Asia/Shanghai")]
    #[case::beijing("\u{5317}\u{4eac}\u{65f6}\u{95f4}", "Asia/Shanghai")]
    #[case::greenwich_mean("Greenwich Mean Time", "Europe/London")]
    #[case::british_summer("British Summer Time", "Europe/London")]
    #[case::singapore("SGT", "Asia/Singapore")]
    #[case::brasilia_abbreviation("BRT", "America/Sao_Paulo")]
    #[case::brasilia("Brasilia Standard Time", "America/Sao_Paulo")]
    #[case::eastern_european_standard("Eastern European Standard Time", "Europe/Athens")]
    #[case::eastern_european_summer("Eastern European Summer Time", "Europe/Athens")]
    #[case::finland("FLE Standard Time", "Europe/Helsinki")]
    #[case::central_european_summer("Central European Summer Time", "Europe/Warsaw")]
    fn test_parse_execution_time_with_gateway_zone_name(#[case] name: &str, #[case] iana: &str) {
        let named = parse_execution_time(&format!("20230715 12:00:00 {name}")).unwrap();

        assert_eq!(
            named,
            parse_execution_time(&format!("20230715 12:00:00 {iana}")).unwrap()
        );
    }

    #[rstest]
    fn test_parse_execution_time_with_unrecognized_timezone_errors() {
        let time_str = "20230223 00:43:36 Mars/Olympus";
        let result = parse_execution_time(time_str);
        assert!(result.is_err());
    }

    // An abbreviation names one offset, so it applies on any date; a Windows time zone ID names
    // a region and follows its daylight saving time
    #[rstest]
    #[case::edt("20260706 14:05:00 EDT", "2026-07-06T18:05:00Z")]
    #[case::edt_in_winter("20230106 14:05:00 EDT", "2023-01-06T18:05:00Z")]
    #[case::cdt("20260706 14:05:00 CDT", "2026-07-06T19:05:00Z")]
    #[case::cst("20260106 14:05:00 CST", "2026-01-06T20:05:00Z")]
    #[case::mdt("20260706 14:05:00 MDT", "2026-07-06T20:05:00Z")]
    #[case::pdt("20260706 14:05:00 PDT", "2026-07-06T21:05:00Z")]
    #[case::pst("20260106 14:05:00 PST", "2026-01-06T22:05:00Z")]
    #[case::akdt("20260706 14:05:00 AKDT", "2026-07-06T22:05:00Z")]
    #[case::akst("20260106 14:05:00 AKST", "2026-01-06T23:05:00Z")]
    #[case::west("20260706 14:05:00 WEST", "2026-07-06T13:05:00Z")]
    #[case::cest("20260706 14:05:00 CEST", "2026-07-06T12:05:00Z")]
    #[case::eest("20260706 14:05:00 EEST", "2026-07-06T11:05:00Z")]
    #[case::lowercase("20260706 14:05:00 edt", "2026-07-06T18:05:00Z")]
    #[case::eastern_winter("20260106 14:05:00 Eastern Standard Time", "2026-01-06T19:05:00Z")]
    #[case::eastern_summer("20260706 14:05:00 Eastern Standard Time", "2026-07-06T18:05:00Z")]
    #[case::central("20260706 14:05:00 Central Standard Time", "2026-07-06T19:05:00Z")]
    #[case::pacific("20260106 14:05:00 Pacific Standard Time", "2026-01-06T22:05:00Z")]
    #[case::london("20260706 14:05:00 GMT Standard Time", "2026-07-06T13:05:00Z")]
    #[case::tokyo("20260706 14:05:00 Tokyo Standard Time", "2026-07-06T05:05:00Z")]
    fn test_parse_execution_time_resolves_abbreviations_and_windows_zones(
        #[case] time: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            parse_execution_time(time).unwrap(),
            UnixNanos::from(expected)
        );
    }

    #[rstest]
    #[case::unknown_zone("20260706 14:05:00 Mars/Olympus")]
    #[case::ambiguous_abbreviation("20260706 14:05:00 IST")]
    fn test_parse_execution_to_fill_report_takes_receive_time_for_unknown_zone(#[case] time: &str) {
        let instrument_provider = create_test_avg_px_provider();
        let execution = Execution {
            execution_id: String::from("EXEC-ZONE"),
            time: time.to_string(),
            side: ExecutionSide::Bought,
            shares: 100.0,
            price: 150.25,
            ..Default::default()
        };

        let report = parse_execution_to_fill_report(
            &execution,
            &Contract::default(),
            1.25,
            "USD",
            equity_aapl().id(),
            AccountId::from("IB-001"),
            &instrument_provider,
            UnixNanos::new(42),
            None,
        )
        .unwrap();

        assert_eq!(report.trade_id, TradeId::from("EXEC-ZONE"));
        assert_eq!(report.ts_event, UnixNanos::new(42));
        assert_eq!(report.ts_init, UnixNanos::new(42));
    }

    #[rstest]
    fn test_parse_execution_time_utc() {
        let time_str = "20230223 00:43:36 Universal";
        let result = parse_execution_time(time_str);
        assert!(result.is_ok());
        let timestamp = result.unwrap();
        assert!(timestamp.as_i64() > 0);
    }

    #[rstest]
    fn test_parse_execution_time_no_timezone_assumes_utc() {
        let time_str = "20230223 00:43:36";
        let result = parse_execution_time(time_str);
        assert!(result.is_ok());
        let timestamp = result.unwrap();
        assert!(timestamp.as_i64() > 0);
    }

    #[rstest]
    fn test_parse_execution_time_invalid_format() {
        let time_str = "invalid format";
        let result = parse_execution_time(time_str);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_parse_execution_time_short_format() {
        let time_str = "20230223 00:43";
        let result = parse_execution_time(time_str);
        assert!(result.is_err());
    }

    #[rstest]
    #[case::cash_quantity_filled(OrderStatusKind::Filled, 18_336.0, 1_664.0, true)]
    #[case::filled(OrderStatusKind::Filled, 20_000.0, 0.0, false)]
    #[case::partially_filled(OrderStatusKind::Submitted, 18_336.0, 1_664.0, false)]
    #[case::cancelled_unfilled(OrderStatusKind::Cancelled, 0.0, 20_000.0, false)]
    fn test_is_filled_below_estimate(
        #[case] status: OrderStatusKind,
        #[case] filled: f64,
        #[case] remaining: f64,
        #[case] expected: bool,
    ) {
        let order_status = OrderStatus {
            order_id: 12345,
            status,
            filled,
            remaining,
            average_fill_price: Some(1.09075),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(1.09075),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        assert_eq!(is_filled_below_estimate(&order_status), expected);
    }

    #[rstest]
    fn test_parse_order_status_to_report_cash_quantity_filled_below_estimate() {
        let instrument_provider = create_test_instrument_provider();
        let pair = crate::stubs::currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = pair.id();
        instrument_provider.insert_test_instrument(pair, 12_087_792, 1);
        let order_status = OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Filled,
            filled: 18_336.0,
            remaining: 1_664.0,
            average_fill_price: Some(1.09075),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(1.09075),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };
        let order = ibapi::orders::Order {
            total_quantity: 20_000.0,
            cash_qty: Some(20_000.0),
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            AccountId::from("IB-001"),
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.order_status, NautilusOrderStatus::Filled);
        assert_eq!(report.quantity, Quantity::from(18_336));
        assert_eq!(report.filled_qty, Quantity::from(18_336));
    }

    #[rstest]
    fn test_parse_order_status_to_report_submitted() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let order_status = OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Submitted,
            filled: 0.0,
            remaining: 100.0,
            average_fill_price: Some(0.0),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(0.0),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        let result = parse_order_status_to_report(
            &order_status,
            None,
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
        );

        // May fail if instrument not in provider, but that's expected
        if let Err(e) = result {
            let error_msg = e.to_string();
            assert!(
                error_msg.contains("not found") || error_msg.contains("instrument"),
                "Unexpected error: {error_msg}"
            );
        }
    }

    #[rstest]
    fn test_parse_order_status_to_report_filled() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let order_status = OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Filled,
            filled: 100.0,
            remaining: 0.0,
            average_fill_price: Some(150.25),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(150.25),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        let result = parse_order_status_to_report(
            &order_status,
            None,
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
        );

        // May fail if instrument not in provider, but that's expected
        if let Err(e) = result {
            let error_msg = e.to_string();
            assert!(
                error_msg.contains("not found") || error_msg.contains("instrument"),
                "Unexpected error: {error_msg}"
            );
        }
    }

    #[rstest]
    fn test_parse_order_status_to_report_spread_allows_negative_avg_fill_price() {
        let instrument_provider = create_test_instrument_provider();

        let instrument_id = InstrumentId::new(
            Symbol::from("(1)SPY C400___((1))SPY C410"),
            Venue::from("SMART"),
        );
        let account_id = AccountId::from("IB-001");

        let order_status = OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Filled,
            filled: 1.0,
            remaining: 0.0,
            average_fill_price: Some(-2.25),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(-2.25),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        let report = parse_order_status_to_report(
            &order_status,
            None,
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.avg_px, Some(Decimal::from_str("-2.25").unwrap()));
    }

    #[rstest]
    fn test_parse_order_status_to_report_inactive_maps_to_accepted() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let order_status = OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Inactive,
            filled: 0.0,
            remaining: 100.0,
            average_fill_price: Some(0.0),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(0.0),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        let report = parse_order_status_to_report(
            &order_status,
            None,
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.order_status, NautilusOrderStatus::Accepted);
    }

    #[rstest]
    fn test_parse_order_status_to_report_partial_fill_and_perm_fallback() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let order_status = OrderStatus {
            order_id: 0,
            status: OrderStatusKind::Submitted,
            filled: 3.0,
            remaining: 7.0,
            average_fill_price: Some(150.25),
            perm_id: 123_456,
            parent_id: 0,
            last_fill_price: Some(150.25),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        let order = Order {
            action: Action::Buy,
            total_quantity: 10.0,
            order_type: "LMT".parse().ok(),
            limit_price: Some(150.25),
            order_ref: "O-20260527-001:123".to_string(),
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.order_status, NautilusOrderStatus::PartiallyFilled);
        assert_eq!(report.venue_order_id.to_string(), "PERM-123456");
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("O-20260527-001"))
        );
    }

    #[rstest]
    #[case::remaining_quantity(70.0, false)]
    #[case::original_quantity(0.0, true)]
    #[case::both_quantities(70.0, true)]
    fn test_parse_order_status_to_report_preserves_partial_cancel(
        #[values(OrderStatusKind::Cancelled, OrderStatusKind::ApiCancelled)]
        status: OrderStatusKind,
        #[case] remaining: f64,
        #[case] with_order: bool,
    ) {
        let order_status = OrderStatus {
            status,
            filled: 30.0,
            remaining,
            average_fill_price: Some(150.25),
            ..Default::default()
        };

        let order = Order {
            total_quantity: 100.0,
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            with_order.then_some(&order),
            create_test_instrument_id(),
            AccountId::from("IB-001"),
            &create_test_instrument_provider(),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(report.order_status, NautilusOrderStatus::Canceled);
        assert_eq!(report.quantity, Quantity::from(100));
        assert_eq!(report.filled_qty, Quantity::from(30));
        assert_eq!(report.avg_px, Some(Decimal::from_str("150.25").unwrap()));
    }

    #[rstest]
    #[case::submitted(OrderStatusKind::Submitted, 30.0, NautilusOrderStatus::PartiallyFilled)]
    #[case::pre_submitted(
        OrderStatusKind::PreSubmitted,
        30.0,
        NautilusOrderStatus::PartiallyFilled
    )]
    #[case::pending_cancel(
        OrderStatusKind::PendingCancel,
        30.0,
        NautilusOrderStatus::PartiallyFilled
    )]
    #[case::inactive(OrderStatusKind::Inactive, 30.0, NautilusOrderStatus::PartiallyFilled)]
    #[case::filled(OrderStatusKind::Filled, 100.0, NautilusOrderStatus::Filled)]
    #[case::pending_cancel_fully_filled(
        OrderStatusKind::PendingCancel,
        100.0,
        NautilusOrderStatus::Filled
    )]
    #[case::submitted_fully_filled(OrderStatusKind::Submitted, 100.0, NautilusOrderStatus::Filled)]
    #[case::inactive_fully_filled(OrderStatusKind::Inactive, 100.0, NautilusOrderStatus::Filled)]
    #[case::pending_cancel_unfilled(
        OrderStatusKind::PendingCancel,
        0.0,
        NautilusOrderStatus::PendingCancel
    )]
    #[case::cancelled_unfilled(OrderStatusKind::Cancelled, 0.0, NautilusOrderStatus::Canceled)]
    #[case::api_cancelled_unfilled(
        OrderStatusKind::ApiCancelled,
        0.0,
        NautilusOrderStatus::Canceled
    )]
    fn test_parse_order_status_to_report_fill_status(
        #[case] status: OrderStatusKind,
        #[case] filled: f64,
        #[case] expected_status: NautilusOrderStatus,
    ) {
        let order_status = OrderStatus {
            status,
            filled,
            remaining: 100.0 - filled,
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            None,
            create_test_instrument_id(),
            AccountId::from("IB-001"),
            &create_test_instrument_provider(),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(report.order_status, expected_status);
        assert_eq!(report.quantity, Quantity::from(100));
        assert_eq!(report.filled_qty, Quantity::new(filled, 0));
    }

    #[rstest]
    fn test_parse_order_status_to_report_recovers_completed_order_quantity() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();

        let order_status = OrderStatus {
            status: OrderStatusKind::Filled,
            filled: 3.0,
            remaining: 0.0,
            ..Default::default()
        };

        let order = Order {
            total_quantity: 0.0,
            filled_quantity: 3.0,
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            AccountId::from("IB-001"),
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.quantity, Quantity::from(3));
        assert_eq!(report.filled_qty, Quantity::from(3));
    }

    #[rstest]
    fn test_parse_order_status_to_report_sets_stop_trigger_type() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();

        let order_status = OrderStatus {
            status: OrderStatusKind::Cancelled,
            remaining: 1.0,
            ..Default::default()
        };

        let order = Order {
            total_quantity: 1.0,
            order_type: "STP".parse().ok(),
            aux_price: Some(100.0),
            trigger_method: ibapi::orders::conditions::TriggerMethod::Last,
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            AccountId::from("IB-001"),
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.order_type, OrderType::StopMarket);
        assert_eq!(report.trigger_price, Some(Price::new(100.0, 0)));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
    }

    #[rstest]
    #[case(
        "GTD",
        "20260925 20:00:00 UTC",
        TimeInForce::Gtd,
        Some(1_790_366_400_000_000_000)
    )]
    #[case(
        "GTC",
        "20260925-20:00:00",
        TimeInForce::Gtd,
        Some(1_790_366_400_000_000_000)
    )]
    #[case("GTD", "not a date", TimeInForce::Gtc, None)]
    #[case("DAY", "", TimeInForce::Day, None)]
    fn test_parse_order_status_to_report_sets_gtd_expire_time(
        #[case] tif: &str,
        #[case] good_till_date: &str,
        #[case] expected_time_in_force: TimeInForce,
        #[case] expected_expire_time: Option<u64>,
    ) {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();

        let order_status = OrderStatus {
            status: OrderStatusKind::Filled,
            filled: 1.0,
            ..Default::default()
        };

        let order = Order {
            total_quantity: 1.0,
            order_type: "LMT".parse().ok(),
            limit_price: Some(101.0),
            tif: ibapi::orders::TimeInForce::from(tif),
            good_till_date: good_till_date.to_string(),
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            AccountId::from("IB-001"),
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.time_in_force, expected_time_in_force);
        assert_eq!(
            report.expire_time,
            expected_expire_time.map(UnixNanos::from)
        );
    }

    #[rstest]
    #[case("MKT", Some(0.0), OrderType::Market, None)]
    #[case("STP", Some(0.0), OrderType::StopMarket, None)]
    #[case("LMT", Some(101.0), OrderType::Limit, Some(Price::new(101.0, 0)))]
    fn test_parse_order_status_to_report_sets_price_only_for_limit_types(
        #[case] ib_order_type: &str,
        #[case] limit_price: Option<f64>,
        #[case] expected_order_type: OrderType,
        #[case] expected_price: Option<Price>,
    ) {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();

        let order_status = OrderStatus {
            status: OrderStatusKind::Filled,
            filled: 1.0,
            ..Default::default()
        };

        let order = Order {
            total_quantity: 1.0,
            order_type: ib_order_type.parse().ok(),
            limit_price,
            aux_price: Some(100.0),
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            AccountId::from("IB-001"),
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.order_type, expected_order_type);
        assert_eq!(report.price, expected_price);
    }

    #[rstest]
    fn test_ib_venue_order_id_prefers_perm_id_and_falls_back_to_order_id() {
        assert_eq!(ib_venue_order_id(123, 456).to_string(), "PERM-456");
        assert_eq!(ib_venue_order_id(123, 0).to_string(), "123");
    }

    #[rstest]
    #[case::decimal_suffix("O-001:123", Some("O-001"))]
    #[case::decimal_suffix_after_colon("O-123:hedge:7", Some("O-123:hedge"))]
    #[case::text_suffix("O-123:hedge", Some("O-123:hedge"))]
    #[case::mixed_suffix("O-123:123a", Some("O-123:123a"))]
    #[case::empty_suffix("O-123:", Some("O-123:"))]
    #[case::empty_base(":123", Some(":123"))]
    #[case::no_suffix("O-001", Some("O-001"))]
    #[case::empty("", None)]
    #[case::whitespace("   ", None)]
    #[case::non_ascii_suffix("O-123:café", None)]
    #[case::non_ascii_base("café:123", None)]
    fn test_normalized_order_ref(#[case] reference: &str, #[case] expected: Option<&str>) {
        assert_eq!(
            normalized_order_ref(reference),
            expected.map(ClientOrderId::new)
        );
    }

    #[rstest]
    #[case(Liquidity::AddedLiquidity, LiquiditySide::Maker)]
    #[case(Liquidity::RemovedLiquidity, LiquiditySide::Taker)]
    #[case(Liquidity::None, LiquiditySide::NoLiquiditySide)]
    #[case(Liquidity::LiquidityRoutedOut, LiquiditySide::NoLiquiditySide)]
    #[case(Liquidity::Unknown(4), LiquiditySide::NoLiquiditySide)]
    fn test_execution_liquidity_side(
        #[case] liquidity: Liquidity,
        #[case] expected: LiquiditySide,
    ) {
        assert_eq!(execution_liquidity_side(&liquidity), expected);
    }

    struct PricingExpectation {
        order_type: OrderType,
        price: Option<Price>,
        trigger_price: Option<Price>,
        limit_offset: Option<Decimal>,
        trailing_offset: Option<Decimal>,
        trailing_offset_type: Option<TrailingOffsetType>,
    }

    #[rstest]
    #[case(
        "MKT",
        None,
        None,
        None,
        None,
        PricingExpectation {
            order_type: OrderType::Market,
            price: None,
            trigger_price: None,
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "LMT",
        Some(185.0),
        None,
        None,
        None,
        PricingExpectation {
            order_type: OrderType::Limit,
            price: Some(Price::new(185.0, 0)),
            trigger_price: None,
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "IBALGO",
        Some(185.0),
        None,
        None,
        None,
        PricingExpectation {
            order_type: OrderType::Limit,
            price: Some(Price::new(185.0, 0)),
            trigger_price: None,
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "IBALGO",
        None,
        None,
        None,
        None,
        PricingExpectation {
            order_type: OrderType::Market,
            price: None,
            trigger_price: None,
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "MIT",
        None,
        Some(180.0),
        None,
        None,
        PricingExpectation {
            order_type: OrderType::MarketIfTouched,
            price: None,
            trigger_price: Some(Price::new(180.0, 0)),
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "LIT",
        Some(179.0),
        Some(180.0),
        None,
        None,
        PricingExpectation {
            order_type: OrderType::LimitIfTouched,
            price: Some(Price::new(179.0, 0)),
            trigger_price: Some(Price::new(180.0, 0)),
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "STP",
        None,
        Some(180.0),
        None,
        None,
        PricingExpectation {
            order_type: OrderType::StopMarket,
            price: None,
            trigger_price: Some(Price::new(180.0, 0)),
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "STP LMT",
        Some(179.0),
        Some(180.0),
        None,
        None,
        PricingExpectation {
            order_type: OrderType::StopLimit,
            price: Some(Price::new(179.0, 0)),
            trigger_price: Some(Price::new(180.0, 0)),
            limit_offset: None,
            trailing_offset: None,
            trailing_offset_type: None,
        }
    )]
    #[case(
        "TRAIL LIMIT",
        None,
        Some(2.5),
        Some(185.0),
        Some(0.25),
        PricingExpectation {
            order_type: OrderType::TrailingStopLimit,
            price: None,
            trigger_price: Some(Price::new(185.0, 0)),
            limit_offset: Some(Decimal::from_str("0.25").unwrap()),
            trailing_offset: Some(Decimal::from_str("2.5").unwrap()),
            trailing_offset_type: Some(TrailingOffsetType::Price),
        },
    )]
    #[case::trailing_limit_price(
        "TRAIL LIMIT",
        Some(184.0),
        Some(2.5),
        Some(185.0),
        None,
        PricingExpectation {
            order_type: OrderType::TrailingStopLimit,
            price: Some(Price::new(184.0, 0)),
            trigger_price: Some(Price::new(185.0, 0)),
            limit_offset: None,
            trailing_offset: Some(Decimal::from_str("2.5").unwrap()),
            trailing_offset_type: Some(TrailingOffsetType::Price),
        },
    )]
    fn test_parse_order_status_to_report_maps_pricing_fields_by_order_type(
        #[case] ib_order_type: &str,
        #[case] limit_price: Option<f64>,
        #[case] aux_price: Option<f64>,
        #[case] trail_stop_price: Option<f64>,
        #[case] limit_price_offset: Option<f64>,
        #[case] expected: PricingExpectation,
    ) {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let order_status = OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Submitted,
            filled: 0.0,
            remaining: 5.0,
            average_fill_price: Some(0.0),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(0.0),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        let order = Order {
            action: Action::Buy,
            total_quantity: 5.0,
            order_type: ib_order_type.parse().ok(),
            limit_price,
            aux_price,
            trail_stop_price,
            limit_price_offset,
            tif: ibapi::orders::TimeInForce::GoodTillCanceled,
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.order_type, expected.order_type);
        assert_eq!(report.price, expected.price);
        assert_eq!(report.trigger_price, expected.trigger_price);
        assert_eq!(report.limit_offset, expected.limit_offset);
        assert_eq!(report.trailing_offset, expected.trailing_offset);
        assert_eq!(report.trailing_offset_type, expected.trailing_offset_type);
    }

    #[rstest]
    fn test_parse_order_status_to_report_maps_trailing_percent_to_basis_points() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let order_status = OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Submitted,
            filled: 0.0,
            remaining: 5.0,
            average_fill_price: Some(0.0),
            perm_id: 0,
            parent_id: 0,
            last_fill_price: Some(0.0),
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        };

        let order = Order {
            action: Action::Buy,
            total_quantity: 5.0,
            order_type: "TRAIL".parse().ok(),
            trail_stop_price: Some(185.0),
            trailing_percent: Some(2.5),
            tif: ibapi::orders::TimeInForce::GoodTillCanceled,
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.order_type, OrderType::TrailingStopMarket);
        assert_eq!(report.trigger_price, Some(Price::new(185.0, 0)));
        assert_eq!(
            report.trailing_offset,
            Some(Decimal::from_str("250").unwrap())
        );
        assert_eq!(
            report.trailing_offset_type,
            Some(TrailingOffsetType::BasisPoints),
        );
        assert_eq!(report.limit_offset, None);
    }

    #[rstest]
    fn test_parse_execution_to_fill_report_buy() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let execution = Execution {
            order_id: 12345,
            client_id: 0,
            execution_id: String::from("EXEC-001"),
            time: String::from("20230223 00:43:36 Universal"),
            account: String::new(),
            exchange: String::new(),
            side: ExecutionSide::Bought,
            shares: 100.0,
            price: 150.25,
            perm_id: 0,
            is_liquidation: false,
            cumulative_quantity: 100.0,
            average_price: 150.25,
            order_ref: String::from("ORDER-REF-001"),
            ev_rule: String::new(),
            ev_multiplier: None,
            model_code: String::new(),
            last_liquidity: Liquidity::None,
            is_price_revision_pending: false,
            submitter: String::new(),
            option_exercise_type: OptionExerciseType::None,
        };

        let contract = Contract::default();
        let result = parse_execution_to_fill_report(
            &execution,
            &contract,
            1.0,
            "USD",
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
            None, // avg_px
        );

        // May fail if instrument not in provider, but that's expected
        match result {
            Err(e) => {
                let error_msg = e.to_string();
                assert!(
                    error_msg.contains("not found") || error_msg.contains("instrument"),
                    "Unexpected error: {error_msg}"
                );
            }
            Ok(fill) => {
                assert_eq!(fill.order_side, OrderSide::Buy);
                assert_eq!(fill.trade_id.to_string(), "EXEC-001");
            }
        }
    }

    #[rstest]
    #[case(OptionExerciseType::None, "PERM-2035750757")]
    #[case(OptionExerciseType::Exercise, "EXERCISE-0000e0d5.6745a1c3.01.01")]
    #[case(OptionExerciseType::Assigned, "EXERCISE-0000e0d5.6745a1c3.01.01")]
    #[case(OptionExerciseType::Lapse, "EXERCISE-0000e0d5.6745a1c3.01.01")]
    fn test_parse_execution_to_fill_report_exercise_venue_order_id(
        #[case] option_exercise_type: OptionExerciseType,
        #[case] expected_venue_order_id: &str,
    ) {
        let instrument_provider = create_test_instrument_provider();
        let instrument = equity_aapl();
        let instrument_id = instrument.id();
        instrument_provider.insert_test_instrument(InstrumentAny::from(instrument), 265_598, 1);
        let execution = Execution {
            order_id: 0,
            client_id: 0,
            execution_id: String::from("0000e0d5.6745a1c3.01.01"),
            time: String::from("20261113 16:30:00 US/Eastern"),
            account: String::from("DU123456"),
            exchange: String::new(),
            side: ExecutionSide::Bought,
            shares: 100.0,
            price: 755.0,
            perm_id: 2_035_750_757,
            is_liquidation: false,
            cumulative_quantity: 100.0,
            average_price: 755.0,
            order_ref: String::new(),
            ev_rule: String::new(),
            ev_multiplier: None,
            model_code: String::new(),
            last_liquidity: Liquidity::None,
            is_price_revision_pending: false,
            submitter: String::new(),
            option_exercise_type,
        };

        let report = parse_execution_to_fill_report(
            &execution,
            &Contract::default(),
            0.0,
            "USD",
            instrument_id,
            AccountId::from("IB-DU123456"),
            &instrument_provider,
            UnixNanos::new(0),
            None,
        )
        .unwrap();

        assert_eq!(
            report.venue_order_id,
            VenueOrderId::from(expected_venue_order_id)
        );
        assert_eq!(report.trade_id, TradeId::from("0000e0d5.6745a1c3.01.01"));
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.last_qty, Quantity::from(100));
        assert_eq!(report.last_px, Price::from("755.00"));
        assert_eq!(report.client_order_id, None);
    }

    #[rstest]
    fn test_parse_execution_to_fill_report_sell() {
        let instrument_provider = create_test_instrument_provider();
        let instrument_id = create_test_instrument_id();
        let account_id = AccountId::from("IB-001");

        let execution = Execution {
            order_id: 12345,
            client_id: 0,
            execution_id: String::from("EXEC-002"),
            time: String::from("20230223 00:43:36 Universal"),
            account: String::new(),
            exchange: String::new(),
            side: ExecutionSide::Sold,
            shares: 50.0,
            price: 151.0,
            perm_id: 0,
            is_liquidation: false,
            cumulative_quantity: 50.0,
            average_price: 151.0,
            order_ref: String::new(),
            ev_rule: String::new(),
            ev_multiplier: None,
            model_code: String::new(),
            last_liquidity: Liquidity::None,
            is_price_revision_pending: false,
            submitter: String::new(),
            option_exercise_type: OptionExerciseType::None,
        };

        let contract = Contract::default();
        let result = parse_execution_to_fill_report(
            &execution,
            &contract,
            0.5,
            "USD",
            instrument_id,
            account_id,
            &instrument_provider,
            UnixNanos::new(0),
            None, // avg_px
        );

        // May fail if instrument not in provider, but that's expected
        match result {
            Err(e) => {
                let error_msg = e.to_string();
                assert!(
                    error_msg.contains("not found") || error_msg.contains("instrument"),
                    "Unexpected error: {error_msg}"
                );
            }
            Ok(fill) => {
                assert_eq!(fill.order_side, OrderSide::Sell);
            }
        }
    }

    fn contingency_report(
        client_order_id: Option<&str>,
        venue_order_id: &str,
    ) -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("IB-001"),
            create_test_instrument_id(),
            client_order_id.map(ClientOrderId::from),
            VenueOrderId::from(venue_order_id),
            OrderSide::Sell.into(),
            OrderType::StopMarket,
            TimeInForce::Gtc,
            NautilusOrderStatus::Accepted,
            Quantity::from(1),
            Quantity::from(0),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
    }

    #[rstest]
    fn test_drop_exercise_order_reports_keeps_other_orders() {
        let mut order_reports = vec![
            contingency_report(None, "PERM-1995911677"),
            contingency_report(Some("O-1"), "PERM-1995911676"),
            contingency_report(None, "PERM-1995911685"),
        ];
        let fill_evidence = FillEvidence {
            exercise_venue_order_ids: AHashSet::from([
                VenueOrderId::from("PERM-1995911677"),
                VenueOrderId::from("PERM-1995911685"),
            ]),
            ..Default::default()
        };

        drop_exercise_order_reports(&mut order_reports, &fill_evidence);

        let venue_order_ids: Vec<_> = order_reports
            .iter()
            .map(|report| report.venue_order_id)
            .collect();
        assert_eq!(venue_order_ids, vec![VenueOrderId::from("PERM-1995911676")]);
    }

    fn contingency_order(order_id: i32, perm_id: i64, parent_id: i32, oca: &str) -> Order {
        Order {
            order_id,
            perm_id,
            client_id: 7,
            parent_id,
            account: "DU123".to_string(),
            oca_group: oca.to_string(),
            oca_type: ibapi::orders::OcaType::ReduceWithBlock,
            ..Default::default()
        }
    }

    #[rstest]
    fn test_link_order_contingencies_restores_bracket_and_oca_group() {
        let mut reports = vec![
            contingency_report(Some("O-ENTRY"), "PERM-10"),
            contingency_report(Some("O-STOP"), "PERM-11"),
            contingency_report(None, "PERM-12"),
            contingency_report(Some("O-ALONE"), "PERM-13"),
        ];
        let orders = vec![
            contingency_order(1, 10, 0, ""),
            contingency_order(2, 11, 1, "EXIT-1"),
            contingency_order(3, 12, 1, "EXIT-1"),
            contingency_order(4, 13, 99, ""),
        ];

        link_order_contingencies(&mut reports, &orders);

        let links = reports
            .iter()
            .map(|report| {
                (
                    report.contingency_type,
                    report.linked_order_ids.clone(),
                    report.parent_order_id,
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            links,
            vec![
                (
                    Some(ContingencyType::Oto),
                    Some(vec![
                        ClientOrderId::from("O-STOP"),
                        ClientOrderId::from("PERM-12")
                    ]),
                    None,
                ),
                (
                    Some(ContingencyType::Ouo),
                    Some(vec![ClientOrderId::from("PERM-12")]),
                    Some(ClientOrderId::from("O-ENTRY")),
                ),
                (
                    Some(ContingencyType::Ouo),
                    Some(vec![ClientOrderId::from("O-STOP")]),
                    Some(ClientOrderId::from("O-ENTRY")),
                ),
                (None, None, None),
            ]
        );
    }

    #[rstest]
    #[case::cancel(ibapi::orders::OcaType::CancelWithBlock, Some(ContingencyType::Oco))]
    #[case::reduce_without_block(
        ibapi::orders::OcaType::ReduceWithoutBlock,
        Some(ContingencyType::Ouo)
    )]
    #[case::unset(ibapi::orders::OcaType::None, None)]
    fn test_link_order_contingencies_maps_oca_type(
        #[case] oca_type: ibapi::orders::OcaType,
        #[case] expected: Option<ContingencyType>,
    ) {
        let mut reports = vec![
            contingency_report(Some("O-A"), "PERM-20"),
            contingency_report(Some("O-B"), "PERM-21"),
        ];
        let mut orders = vec![
            contingency_order(1, 20, 0, "GROUP"),
            contingency_order(2, 21, 0, "GROUP"),
        ];

        for order in &mut orders {
            order.oca_type = oca_type;
        }

        link_order_contingencies(&mut reports, &orders);

        assert_eq!(
            reports
                .iter()
                .map(|report| (report.contingency_type, report.linked_order_ids.clone()))
                .collect::<Vec<_>>(),
            vec![
                (expected, expected.map(|_| vec![ClientOrderId::from("O-B")])),
                (expected, expected.map(|_| vec![ClientOrderId::from("O-A")])),
            ]
        );
    }

    #[rstest]
    #[case::iceberg(Some(2), Some(Quantity::from(2)))]
    #[case::full_size(Some(5), None)]
    #[case::unset(Some(0), None)]
    fn test_parse_order_status_to_report_sets_display_qty(
        #[case] display_size: Option<i32>,
        #[case] expected: Option<Quantity>,
    ) {
        let instrument_provider = create_test_instrument_provider();

        let order = Order {
            total_quantity: 5.0,
            order_type: "LMT".parse().ok(),
            limit_price: Some(101.0),
            display_size,
            ..Default::default()
        };

        let order_status = OrderStatus {
            status: OrderStatusKind::Submitted,
            remaining: 5.0,
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &order_status,
            Some(&order),
            create_test_instrument_id(),
            AccountId::from("IB-001"),
            &instrument_provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.display_qty, expected);
    }

    #[rstest]
    #[case::completed("20260924 12:02:04 UTC", 1_790_251_324_000_000_000)]
    #[case::open("", 7)]
    #[case::unparsable("20260924 12:02:04 Unknown/Timezone", 7)]
    fn test_parse_order_data_to_report_uses_completed_time(
        #[case] completed_time: &str,
        #[case] expected_ts_last: u64,
    ) {
        let instrument_provider = create_test_instrument_provider();

        let mut data = OrderData {
            order: Order {
                order_id: 1,
                total_quantity: 1.0,
                order_type: "MKT".parse().ok(),
                ..Default::default()
            },
            ..Default::default()
        };

        data.order_state.completed_time = completed_time.to_string();

        let report = identify_report(
            parse_order_data_to_report(
                &data,
                false,
                create_test_instrument_id(),
                AccountId::from("IB-001"),
                &instrument_provider,
                UnixNanos::new(7),
            )
            .unwrap(),
        );

        assert_eq!(report.ts_last, UnixNanos::from(expected_ts_last));
    }

    // IB reports the unfilled quantity as the total quantity of a completed order
    #[rstest]
    #[case::filled(OrderStatusKind::Filled, 0.0, 1.0, NautilusOrderStatus::Filled, 1)]
    #[case::partial_cancel(
        OrderStatusKind::Cancelled,
        400.0,
        600.0,
        NautilusOrderStatus::Canceled,
        1000
    )]
    #[case::cancelled_unfilled(
        OrderStatusKind::Cancelled,
        1000.0,
        0.0,
        NautilusOrderStatus::Canceled,
        1000
    )]
    #[case::inactive_partial(
        OrderStatusKind::Inactive,
        400.0,
        600.0,
        NautilusOrderStatus::Canceled,
        1000
    )]
    #[case::inactive_unfilled(
        OrderStatusKind::Inactive,
        1000.0,
        0.0,
        NautilusOrderStatus::Rejected,
        1000
    )]
    fn test_parse_order_data_to_report_completed_order(
        #[case] status: OrderStatusKind,
        #[case] total_quantity: f64,
        #[case] filled_quantity: f64,
        #[case] expected_status: NautilusOrderStatus,
        #[case] expected_quantity: u64,
    ) {
        let mut data = OrderData {
            order: Order {
                order_id: 7,
                total_quantity,
                filled_quantity,
                perm_id: 123_456,
                order_type: "LMT".parse().ok(),
                limit_price: Some(150.25),
                ..Default::default()
            },
            ..Default::default()
        };
        data.order_state.status = status;
        data.order_state.average_price = Some(100.25);

        let report = identify_report(
            parse_order_data_to_report(
                &data,
                true,
                create_test_instrument_id(),
                AccountId::from("IB-001"),
                &create_test_instrument_provider(),
                UnixNanos::new(7),
            )
            .unwrap(),
        );

        assert_eq!(report.order_status, expected_status);
        assert_eq!(report.quantity, Quantity::from(expected_quantity));
        assert_eq!(report.filled_qty, Quantity::new(filled_quantity, 0));
        assert_eq!(
            report.avg_px,
            (filled_quantity > 0.0).then_some(Decimal::new(10025, 2))
        );
    }

    // Paper TWS completed status texts for a user cancel and for an order rejected with 201,
    // both listed as Cancelled with nothing filled
    #[rstest]
    #[case::user_cancel(
        OrderStatusKind::Cancelled,
        0.0,
        "Cancelled by Trader",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::rejected(
        OrderStatusKind::Cancelled,
        0.0,
        "Rejected by System:\nYour order is too large",
        NautilusOrderStatus::Rejected,
        Some("Rejected by System:\nYour order is too large")
    )]
    #[case::rejected_api_cancelled(
        OrderStatusKind::ApiCancelled,
        0.0,
        "Rejected by System:\nYour order is too large",
        NautilusOrderStatus::Rejected,
        Some("Rejected by System:\nYour order is too large")
    )]
    #[case::rejected_inactive(
        OrderStatusKind::Inactive,
        0.0,
        "Rejected by System:\nYour order is too large",
        NautilusOrderStatus::Rejected,
        Some("Rejected by System:\nYour order is too large")
    )]
    #[case::rejected_after_fill(
        OrderStatusKind::Cancelled,
        30.0,
        "Rejected by System:\nYour order is too large",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::filled(
        OrderStatusKind::Filled,
        0.0,
        "Rejected by System:\nYour order is too large",
        NautilusOrderStatus::Filled,
        None
    )]
    fn test_parse_order_data_to_report_completed_status_text(
        #[case] status: OrderStatusKind,
        #[case] filled_quantity: f64,
        #[case] completed_status: &str,
        #[case] expected_status: NautilusOrderStatus,
        #[case] expected_reason: Option<&str>,
    ) {
        let mut data = OrderData {
            order: Order {
                order_id: 7,
                total_quantity: 70.0,
                filled_quantity,
                perm_id: 123_456,
                order_type: "LMT".parse().ok(),
                limit_price: Some(150.25),
                ..Default::default()
            },
            ..Default::default()
        };
        data.order_state.status = status;
        data.order_state.completed_status = completed_status.to_string();

        let report = identify_report(
            parse_order_data_to_report(
                &data,
                true,
                create_test_instrument_id(),
                AccountId::from("IB-001"),
                &create_test_instrument_provider(),
                UnixNanos::new(7),
            )
            .unwrap(),
        );

        assert_eq!(report.order_status, expected_status);
        assert_eq!(report.cancel_reason.as_deref(), expected_reason);
        assert_eq!(completed_rejection_reason(&data), expected_reason);
    }

    // The completed row cells L15-L19 for the reports, which recovery and `query_order` share: the
    // library reads the row, and a row it calls `Finished` keeps the status mapping. A report has
    // no rejection notice, so L17 reads as L16
    #[rstest]
    #[case::l15_filled(OrderStatusKind::Filled, 70.0, "", NautilusOrderStatus::Filled, None)]
    #[case::l16_cancelled_by_trader(
        OrderStatusKind::Cancelled,
        0.0,
        "Cancelled by Trader",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::l16_cancelled_by_system(
        OrderStatusKind::Cancelled,
        0.0,
        "Cancelled by System:\nthe day order expired",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::l17_cancelled_by_system_without_a_notice(
        OrderStatusKind::ApiCancelled,
        0.0,
        "Cancelled by System:\nthe day order expired",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::l18_rejected_by_system(
        OrderStatusKind::Cancelled,
        0.0,
        "Rejected by System:\nsize limit",
        NautilusOrderStatus::Rejected,
        Some("Rejected by System:\nsize limit")
    )]
    #[case::l19_filled_with_nothing_filled(
        OrderStatusKind::Filled,
        0.0,
        "",
        NautilusOrderStatus::Filled,
        None
    )]
    #[case::l19_inactive_with_nothing_filled(
        OrderStatusKind::Inactive,
        0.0,
        "",
        NautilusOrderStatus::Rejected,
        None
    )]
    #[case::l19_inactive_after_a_fill(
        OrderStatusKind::Inactive,
        30.0,
        "",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::l19_cancelled_with_other_text(
        OrderStatusKind::Cancelled,
        0.0,
        "Order expired",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::l19_cancelled_after_a_fill_with_rejection_text(
        OrderStatusKind::Cancelled,
        30.0,
        "Rejected by System:\nsize limit",
        NautilusOrderStatus::Canceled,
        None
    )]
    #[case::l19_status_not_modeled(
        OrderStatusKind::Unknown("Unmodeled".to_string()),
        0.0,
        "",
        NautilusOrderStatus::Submitted,
        None
    )]
    fn test_parse_order_data_to_report_completed_row_cells(
        #[case] status: OrderStatusKind,
        #[case] filled_quantity: f64,
        #[case] completed_status: &str,
        #[case] expected_status: NautilusOrderStatus,
        #[case] expected_reason: Option<&str>,
    ) {
        let mut data = OrderData {
            order: Order {
                order_id: 7,
                total_quantity: 70.0,
                filled_quantity,
                perm_id: 123_456,
                order_type: "LMT".parse().ok(),
                limit_price: Some(150.25),
                ..Default::default()
            },
            ..Default::default()
        };
        data.order_state.status = status;
        data.order_state.completed_status = completed_status.to_string();

        let report = identify_report(
            parse_order_data_to_report(
                &data,
                true,
                create_test_instrument_id(),
                AccountId::from("IB-001"),
                &create_test_instrument_provider(),
                UnixNanos::new(7),
            )
            .unwrap(),
        );

        assert_eq!(
            (report.order_status, report.cancel_reason.as_deref()),
            (expected_status, expected_reason)
        );
        assert_eq!(completed_rejection_reason(&data), expected_reason);
    }

    #[cfg(feature = "execution")]
    #[rstest]
    fn test_completed_partial_cancel_closes_reconciled_order(
        #[values(OrderStatusKind::Cancelled, OrderStatusKind::ApiCancelled)]
        status: OrderStatusKind,
        #[values(false, true)] cached_partial_fill: bool,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl());
        let account_id = AccountId::from("IB-DU001");
        let ts_init = UnixNanos::new(1_790_251_325_000_000_000);

        let mut data = OrderData {
            order: Order {
                order_id: 7,
                action: Action::Buy,
                total_quantity: 70.0,
                filled_quantity: 30.0,
                perm_id: 123_456,
                order_type: "MKT".parse().ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        data.order_state.status = status;
        data.order_state.completed_time = "20260924 12:02:04 UTC".to_string();

        let report = identify_report(
            parse_order_data_to_report(
                &data,
                true,
                instrument.id(),
                account_id,
                &create_test_avg_px_provider(),
                ts_init,
            )
            .unwrap(),
        );
        assert_eq!(report.venue_order_id, VenueOrderId::from("PERM-123456"));
        assert_eq!(report.quantity, Quantity::from(100));
        assert_eq!(report.filled_qty, Quantity::from(30));
        assert_eq!(report.ts_last, UnixNanos::new(1_790_251_324_000_000_000));
        assert_eq!(report.avg_px, None);

        // Completed orders get their missing average price from executions at startup
        let fill = create_test_entry_fill(OrderSide::Buy, "30", "150.25", "123456", 1);
        let mut reports = [report];
        fill_missing_avg_px(&mut reports, &[fill]);
        let report = &reports[0];

        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .build();

        let events = if cached_partial_fill {
            let mut working_report = report.clone();
            working_report.order_status = NautilusOrderStatus::PartiallyFilled;

            for event in generate_external_order_status_events(
                &order,
                &working_report,
                &account_id,
                &instrument,
                ts_init,
            ) {
                order.apply(event).unwrap();
            }
            assert_eq!(order.status(), NautilusOrderStatus::PartiallyFilled);

            generate_reconciliation_order_events(&order, report, Some(&instrument), ts_init)
        } else {
            generate_external_order_status_events(&order, report, &account_id, &instrument, ts_init)
        };

        assert!(matches!(events.last(), Some(OrderEventAny::Canceled(_))));
        for event in events {
            order.apply(event).unwrap();
        }

        assert_eq!(order.status(), NautilusOrderStatus::Canceled);
        assert!(order.is_closed());
        assert!(!order.is_open());
        assert_eq!(order.quantity(), Quantity::from(100));
        assert_eq!(order.filled_qty(), Quantity::from(30));
        assert_eq!(order.avg_px(), Some(Decimal::from_str("150.25").unwrap()));
        assert!(
            generate_reconciliation_order_events(&order, report, Some(&instrument), ts_init)
                .is_empty()
        );
    }

    // A 4-decimal instrument whose contract IB prices in a sub-unit 100 times the currency
    fn create_magnified_provider() -> (InteractiveBrokersInstrumentProvider, InstrumentId) {
        let provider = create_test_instrument_provider();
        let instrument = equity_aapl_itch();
        let instrument_id = instrument.id();
        provider.insert_test_instrument(InstrumentAny::from(instrument), 265_598, 100);
        (provider, instrument_id)
    }

    fn create_test_order_status(average_fill_price: Option<f64>) -> OrderStatus {
        OrderStatus {
            order_id: 12345,
            status: OrderStatusKind::Submitted,
            filled: 3.0,
            remaining: 7.0,
            average_fill_price,
            perm_id: 0,
            parent_id: 0,
            last_fill_price: average_fill_price,
            client_id: 0,
            why_held: String::new(),
            market_cap_price: Some(0.0),
        }
    }

    #[rstest]
    fn test_parse_execution_to_fill_report_divides_magnified_price() {
        let (provider, instrument_id) = create_magnified_provider();

        let execution = Execution {
            order_id: 12345,
            client_id: 0,
            execution_id: String::from("EXEC-001"),
            time: String::from("20230223 00:43:36 Universal"),
            account: String::new(),
            exchange: String::new(),
            side: ExecutionSide::Bought,
            shares: 1.0,
            price: 425.25,
            perm_id: 0,
            is_liquidation: false,
            cumulative_quantity: 1.0,
            average_price: 425.25,
            order_ref: String::from("ORDER-REF-001"),
            ev_rule: String::new(),
            ev_multiplier: None,
            model_code: String::new(),
            last_liquidity: Liquidity::None,
            is_price_revision_pending: false,
            submitter: String::new(),
            option_exercise_type: OptionExerciseType::None,
        };

        let fill = parse_execution_to_fill_report(
            &execution,
            &Contract::default(),
            1.0,
            "USD",
            instrument_id,
            AccountId::from("IB-001"),
            &provider,
            UnixNanos::new(0),
            None,
        )
        .unwrap();

        assert_eq!(fill.last_px, Price::from("4.2525"));
    }

    #[rstest]
    fn test_parse_order_status_to_report_divides_magnified_prices() {
        let (provider, instrument_id) = create_magnified_provider();

        let order = Order {
            action: Action::Buy,
            total_quantity: 10.0,
            order_type: "STP LMT".parse().ok(),
            limit_price: Some(425.25),
            aux_price: Some(430.25),
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &create_test_order_status(Some(425.5)),
            Some(&order),
            instrument_id,
            AccountId::from("IB-001"),
            &provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.price, Some(Price::from("4.2525")));
        assert_eq!(report.trigger_price, Some(Price::from("4.3025")));
        assert_eq!(report.avg_px, Some(Decimal::from_str("4.255").unwrap()));
    }

    #[rstest]
    #[case(400.02, "4.0002")]
    #[case(486.75, "4.8675")]
    #[case(117.3, "1.173")]
    #[case(0.07, "0.0007")]
    fn test_parse_order_status_to_report_divides_magnified_avg_px_exactly(
        #[case] ib_avg_fill_price: f64,
        #[case] expected: &str,
    ) {
        let (provider, instrument_id) = create_magnified_provider();

        let report = parse_order_status_to_report(
            &create_test_order_status(Some(ib_avg_fill_price)),
            None,
            instrument_id,
            AccountId::from("IB-001"),
            &provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.avg_px, Some(Decimal::from_str(expected).unwrap()));
    }

    #[rstest]
    fn test_parse_order_status_to_report_divides_magnified_trailing_prices() {
        let (provider, instrument_id) = create_magnified_provider();

        let order = Order {
            action: Action::Sell,
            total_quantity: 10.0,
            order_type: "TRAIL".parse().ok(),
            trail_stop_price: Some(481.25),
            aux_price: Some(5.25),
            ..Default::default()
        };

        let report = parse_order_status_to_report(
            &create_test_order_status(Some(0.0)),
            Some(&order),
            instrument_id,
            AccountId::from("IB-001"),
            &provider,
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(report.trigger_price, Some(Price::from("4.8125")));
        assert_eq!(
            report.trailing_offset,
            Some(Decimal::from_str("0.0525").unwrap())
        );
        assert_eq!(report.trailing_offset_type, Some(TrailingOffsetType::Price));
    }
}
