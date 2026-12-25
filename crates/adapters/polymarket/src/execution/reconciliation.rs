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

//! Reconciliation report generation for the Polymarket execution client.

use std::sync::Arc;

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use indexmap::IndexMap;
use nautilus_common::cache::Cache;
use nautilus_core::{
    DurationNanos, UnixNanos, collections::AtomicMap, datetime::NANOSECONDS_IN_SECOND,
    time::AtomicTime,
};
use nautilus_execution::reconciliation::process_mass_status_for_reconciliation;
use nautilus_live::ExecutionClientCore;
use nautilus_model::{
    enums::{InstrumentCloseType, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce},
    events::{OrderEventAny, OrderFillVoided},
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, Venue, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{Currency, Price, Quantity},
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use ustr::Ustr;

use super::{
    parse::{
        OrderReportParseContext, composite_trade_id_value, match_time_span, parse_trade_match_time,
        parse_validated_order_status_report, sum_filled_quantity, weighted_average_price,
    },
    settlement::{
        AdmissionContext, AdmissionError, AdmittedLeg, SettlementRegistry, TradeEvidence,
        admit_trade_legs, registry::CollectedFillReports,
    },
};
use crate::{
    common::{
        consts::{
            DUST_POSITION_THRESHOLD, DUST_SNAP_THRESHOLD_DEC, MARKET_VERSION_KEY, USDC_DECIMALS,
        },
        enums::{
            PolymarketLiquiditySide, PolymarketOrderSide, PolymarketOutcome, PolymarketSignerType,
            PolymarketTradeStatus,
        },
        models::is_owned_by_account,
        parse::{validate_data_market_version, validate_execution_market},
    },
    http::{
        clob::PolymarketClobHttpClient,
        data_api::PolymarketDataApiHttpClient,
        error::Error,
        models::{DataApiPosition, PolymarketOpenOrder, PolymarketTradeReport},
        query::{GetOrdersParams, GetTradesParams},
    },
    providers::extract_condition_id,
};

pub(crate) fn venue_leg_filled_before_and_quantity(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    size_precision: u8,
) -> anyhow::Result<(Quantity, Quantity)> {
    let mut filled = Decimal::ZERO;

    for event in order.events() {
        if let OrderEventAny::Filled(event) = event
            && event.venue_order_id == venue_order_id
        {
            filled += event.last_qty.as_decimal();
        }
    }

    for void in latest_leg_voids(order, venue_order_id).values() {
        filled -= void.voided_qty.as_decimal();
    }

    anyhow::ensure!(filled >= Decimal::ZERO, "venue-leg fills are negative");
    let current_leg_filled = Quantity::from_decimal_dp(filled, size_precision)
        .context("venue-leg fills exceed quantity precision")?;
    anyhow::ensure!(
        current_leg_filled.as_decimal() == filled,
        "venue-leg fills cannot be represented exactly"
    );
    let filled_before = order
        .filled_qty()
        .checked_sub(current_leg_filled)
        .context("current venue-leg fills exceed cumulative fills")?;
    let leg_quantity = order
        .quantity()
        .checked_sub(filled_before)
        .and_then(|qty| qty.checked_sub(non_reopened_voided_before_leg(order, venue_order_id)?))
        .context("fills and voids before current venue leg exceed logical quantity")?;
    Ok((filled_before, leg_quantity))
}

/// Returns the non-reopened voided quantity of the venue orders before `venue_order_id` when the
/// logical order quantity includes it although none of it is filled.
///
/// Returns zero when the order quantity is below the filled plus non-reopened voided quantity. A
/// terminal update leaves an order there: it closes the order at its filled quantity, without the
/// voided quantity.
fn non_reopened_voided_before_leg(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
) -> Option<Quantity> {
    let voided = order.non_reopened_voided_qty();
    let includes_voided = order
        .quantity()
        .checked_sub(order.filled_qty())
        .is_some_and(|unfilled| unfilled >= voided);

    if !includes_voided {
        return Some(Quantity::zero(order.quantity().precision));
    }

    let leg_voided = latest_leg_voids(order, venue_order_id)
        .values()
        .filter(|void| !void.is_reopened)
        .fold(Quantity::zero(order.quantity().precision), |total, void| {
            total + void.voided_qty
        });

    voided.checked_sub(leg_voided)
}

// Fill-void corrections are cumulative per trade, so only each trade's latest revision counts
fn latest_leg_voids(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
) -> AHashMap<TradeId, &OrderFillVoided> {
    let mut voids = AHashMap::new();

    for event in order.events() {
        if let OrderEventAny::FillVoided(event) = event
            && event.venue_order_id == venue_order_id
        {
            voids.insert(event.trade_id, event);
        }
    }

    voids
}

/// Shared context for trade-to-fill-report conversion.
pub(crate) struct FillContext<'a> {
    pub account_id: AccountId,
    pub signer_type: PolymarketSignerType,
    pub user_address: &'a str,
    pub api_key: &'a str,
    pub pusd: Currency,
    pub clock: &'static AtomicTime,
    pub settlement: Arc<SettlementRegistry>,
}

impl FillContext<'_> {
    fn admission_context<'a>(
        &'a self,
        instruments: &'a AtomicMap<Ustr, Arc<InstrumentAny>>,
    ) -> AdmissionContext<'a> {
        AdmissionContext {
            signer_type: self.signer_type,
            user_address: self.user_address,
            api_key: self.api_key,
            pusd: self.pusd,
            instruments,
            fee_bases: Some(self.settlement.as_ref()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FillReportScope {
    pub(crate) instrument_id: Option<InstrumentId>,
    venue_order_id: Option<VenueOrderId>,
    expected_order_side: Option<OrderSide>,
}

impl FillReportScope {
    pub(crate) const fn new(
        instrument_id: Option<InstrumentId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> Self {
        Self {
            instrument_id,
            venue_order_id,
            expected_order_side: None,
        }
    }

    pub(crate) const fn with_expected_order_side(
        mut self,
        expected_order_side: Option<OrderSide>,
    ) -> Self {
        self.expected_order_side = if self.venue_order_id.is_some() {
            expected_order_side
        } else {
            None
        };

        self
    }
}

fn validate_expected_order_side(
    expected: Option<OrderSide>,
    actual: OrderSide,
    evidence: &str,
) -> anyhow::Result<()> {
    if let Some(expected) = expected {
        anyhow::ensure!(
            actual == expected,
            "{evidence} side {actual} does not match known order side {expected}",
        );
    }

    Ok(())
}

fn validate_target_trade_role(
    trade: &PolymarketTradeReport,
    venue_order_id: VenueOrderId,
) -> anyhow::Result<bool> {
    let target_is_taker = trade.taker_order_id == venue_order_id.as_str();
    let target_maker_occurrences = trade
        .maker_orders
        .iter()
        .filter(|order| order.order_id == venue_order_id.as_str())
        .count();
    let target_is_maker = target_maker_occurrences > 0;
    if !target_is_taker && !target_is_maker {
        return Ok(false);
    }

    anyhow::ensure!(
        usize::from(target_is_taker) + target_maker_occurrences == 1,
        "target order {venue_order_id} appears more than once in trade {}",
        trade.id,
    );
    let declared_maker = trade.trader_side == PolymarketLiquiditySide::Maker;
    anyhow::ensure!(
        declared_maker == target_is_maker,
        "trade {} trader_side {:?} contradicts target order {venue_order_id} participant role",
        trade.id,
        trade.trader_side,
    );
    Ok(true)
}

pub(crate) fn checked_venue_order_id(value: &str, evidence: &str) -> anyhow::Result<VenueOrderId> {
    VenueOrderId::new_checked(value)
        .with_context(|| format!("{evidence} has invalid venue order ID {value:?}"))
}

// Pre-rc9 cache entries preserve the Gamma response without a top-level protocol field.
// Use that saved evidence, without rewriting instruments or defaulting unknown protocols.
fn validate_cached_execution_market(instrument: &InstrumentAny) -> anyhow::Result<()> {
    let info = instrument.info();
    if let Some(info) = info
        && !info.contains_key(MARKET_VERSION_KEY)
        && let Some(raw) = info.get_str("gamma_market")
    {
        #[derive(serde::Deserialize)]
        struct SavedMarket {
            #[serde(rename = "conditionId")]
            condition_id: String,
            version: Option<String>,
        }
        let market: SavedMarket =
            serde_json::from_str(raw).context("Cannot read protocol from saved Gamma market")?;
        anyhow::ensure!(
            info.get_str("condition_id")
                .is_some_and(|id| id.eq_ignore_ascii_case(&market.condition_id)),
            "Saved Gamma condition does not match cached Polymarket instrument",
        );
        return validate_execution_market(
            market.version.as_deref(),
            instrument.raw_symbol().as_str(),
        );
    }

    validate_execution_market(
        info.and_then(|info| info.get_str(MARKET_VERSION_KEY)),
        instrument.raw_symbol().as_str(),
    )
}

pub(crate) fn validate_instrument_binding(
    instrument: &InstrumentAny,
    condition_id: &str,
    outcome: PolymarketOutcome,
) -> anyhow::Result<()> {
    let InstrumentAny::BinaryOption(binary) = instrument else {
        anyhow::bail!("expected Polymarket BinaryOption instrument, found {instrument:?}");
    };

    validate_cached_execution_market(instrument)?;
    let instrument_condition = binary
        .info
        .as_ref()
        .and_then(|info| info.get_str("condition_id"))
        .context("Polymarket instrument is missing condition_id metadata")?;

    anyhow::ensure!(
        instrument_condition.eq_ignore_ascii_case(condition_id),
        "provider condition {condition_id} does not match instrument condition {instrument_condition}",
    );
    let instrument_outcome = binary
        .outcome
        .context("Polymarket instrument is missing outcome metadata")?;
    anyhow::ensure!(
        instrument_outcome == outcome.as_str(),
        "provider outcome {outcome} does not match instrument outcome {instrument_outcome}",
    );

    Ok(())
}

pub(crate) fn validate_quantity_evidence(
    value: Decimal,
    precision: u8,
    field: &str,
    allow_zero: bool,
) -> anyhow::Result<()> {
    if allow_zero {
        anyhow::ensure!(
            value >= Decimal::ZERO,
            "{field} {value} must be non-negative"
        );
    } else {
        anyhow::ensure!(value > Decimal::ZERO, "{field} {value} must be positive");
    }

    let quantity = Quantity::from_decimal_dp(value, precision).with_context(|| {
        format!("failed to represent {field} {value} with quantity precision {precision}")
    })?;

    anyhow::ensure!(
        quantity.as_decimal() == value,
        "{field} {value} is not exactly representable with quantity precision {precision}",
    );
    Ok(())
}

pub(crate) fn validate_price_evidence(
    value: Decimal,
    precision: u8,
    field: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        value > Decimal::ZERO && value < Decimal::ONE,
        "{field} {value} must be greater than zero and less than one",
    );

    let price = Price::from_decimal_dp(value, precision).with_context(|| {
        format!("failed to represent {field} {value} with price precision {precision}")
    })?;

    anyhow::ensure!(
        price.as_decimal() == value,
        "{field} {value} is not exactly representable with price precision {precision}",
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct ValidatedOrderRow {
    venue_order_id: VenueOrderId,
    ts_accepted: UnixNanos,
    expire_time: Option<UnixNanos>,
}

fn parse_provider_order_expiration(
    order: &PolymarketOpenOrder,
) -> anyhow::Result<Option<UnixNanos>> {
    match order.expiration.as_deref() {
        None => Ok(None),
        Some(value) => {
            let seconds: u64 = value.parse().with_context(|| {
                format!("provider order {} has invalid expiration {value}", order.id)
            })?;

            if seconds == 0 {
                return Ok(None);
            }

            seconds
                .checked_mul(NANOSECONDS_IN_SECOND)
                .map(UnixNanos::from)
                .map(Some)
                .with_context(|| {
                    format!("provider order {} has invalid expiration {value}", order.id)
                })
        }
    }
}

fn validate_order_row_values(
    order: &PolymarketOpenOrder,
    price_precision: u8,
    size_precision: u8,
) -> anyhow::Result<ValidatedOrderRow> {
    validate_quantity_evidence(
        order.original_size,
        size_precision,
        &format!("provider order {} quantity", order.id),
        false,
    )?;
    validate_quantity_evidence(
        order.size_matched,
        size_precision,
        &format!("provider order {} matched quantity", order.id),
        true,
    )?;
    validate_price_evidence(
        order.price,
        price_precision,
        &format!("provider order {} price", order.id),
    )?;

    let ts_accepted = order
        .created_at
        .checked_mul(NANOSECONDS_IN_SECOND)
        .with_context(|| {
            format!(
                "provider order {} created_at seconds {} overflow Unix nanoseconds",
                order.id, order.created_at,
            )
        })?;

    let expire_time = parse_provider_order_expiration(order)?;
    anyhow::ensure!(
        TimeInForce::from(order.order_type) != TimeInForce::Gtd || expire_time.is_some(),
        "provider GTD order {} requires a valid positive expiration",
        order.id,
    );
    Ok(ValidatedOrderRow {
        venue_order_id: checked_venue_order_id(&order.id, "provider order")?,
        ts_accepted: UnixNanos::from(ts_accepted),
        expire_time,
    })
}

fn resolve_target_instrument(
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    token_id: Ustr,
    requested_instrument_id: Option<InstrumentId>,
    evidence: &str,
) -> anyhow::Result<InstrumentAny> {
    let instrument = instruments.get_cloned(&token_id).map(Arc::unwrap_or_clone).with_context(|| {
        requested_instrument_id.map_or_else(
            || format!("{evidence} token {token_id} has no loaded Polymarket instrument"),
            |requested_instrument_id| {
                format!(
                    "{evidence} token {token_id} has no loaded Polymarket instrument for requested instrument {requested_instrument_id}"
                )
            },
        )
    })?;

    if let Some(requested_instrument_id) = requested_instrument_id {
        anyhow::ensure!(
            instrument.id() == requested_instrument_id,
            "{evidence} resolves to instrument {}, not requested instrument {requested_instrument_id}",
            instrument.id(),
        );
    }

    Ok(instrument)
}

pub(super) fn validate_client_bound_order_quantity(
    provider_order: &PolymarketOpenOrder,
    expected_quantity: Quantity,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        venue_qty_matches(
            provider_order.side == PolymarketOrderSide::Buy,
            provider_order.original_size,
            provider_order.size_matched,
            expected_quantity.as_decimal(),
        ),
        "provider order quantity {} does not match cached order quantity {}",
        provider_order.original_size,
        expected_quantity,
    );
    Ok(())
}

// A BUY whose venue fills exceed its signed size had its cached quantity raised to those fills
pub(super) fn venue_qty_matches(
    is_buy: bool,
    signed_qty: Decimal,
    matched_qty: Decimal,
    expected_qty: Decimal,
) -> bool {
    expected_qty == signed_qty
        || (is_buy && matched_qty > signed_qty && expected_qty == matched_qty)
}

fn validate_client_bound_order_row(
    provider_order: &PolymarketOpenOrder,
    cached_order: &OrderAny,
    expected_quantity: Quantity,
    provider_expire_time: Option<UnixNanos>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        cached_order.order_side() == provider_order.side.into(),
        "provider order side {} does not match cached order side {}",
        provider_order.side,
        cached_order.order_side(),
    );
    anyhow::ensure!(
        cached_order.time_in_force() == provider_order.order_type.into(),
        "provider order time in force {} does not match cached order time in force {}",
        provider_order.order_type,
        cached_order.time_in_force(),
    );
    validate_client_bound_order_quantity(provider_order, expected_quantity)?;
    let cached_price = cached_order
        .price()
        .context("cached Limit order is missing price")?;
    anyhow::ensure!(
        cached_price.as_decimal() == provider_order.price,
        "provider order price {} does not match cached order price {cached_price}",
        provider_order.price,
    );

    let provider_expire_seconds = provider_expire_time.map(|value| value.as_seconds());
    let cached_expire_seconds = cached_order
        .expire_time()
        .filter(|value| !value.is_zero())
        .map(|value| value.as_seconds());

    if cached_order.time_in_force() == TimeInForce::Gtd {
        anyhow::ensure!(
            cached_expire_seconds == provider_expire_seconds,
            "provider order expiration seconds {provider_expire_seconds:?} do not match cached order expiration seconds {cached_expire_seconds:?}",
        );
    }

    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct TargetOrderReportScope<'a> {
    instrument_id: InstrumentId,
    venue_order_id: VenueOrderId,
    client_order_id: Option<ClientOrderId>,
    cached_order: Option<&'a OrderAny>,
    expected_quantity: Option<Quantity>,
}

impl<'a> TargetOrderReportScope<'a> {
    pub(crate) fn new(
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
        client_order_id: Option<ClientOrderId>,
        cached_order: Option<&'a OrderAny>,
        expected_quantity: Option<Quantity>,
    ) -> Self {
        Self {
            instrument_id,
            venue_order_id,
            client_order_id,
            cached_order,
            expected_quantity,
        }
    }
}

pub(crate) fn build_target_order_report(
    order: &PolymarketOpenOrder,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    ctx: &FillContext<'_>,
    scope: TargetOrderReportScope<'_>,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let logical_fill_offset = match (scope.cached_order, scope.expected_quantity) {
        (Some(cached_order), None) => {
            let instrument = resolve_target_instrument(
                instruments,
                order.asset_id,
                Some(scope.instrument_id),
                &format!("provider venue order {}", order.id),
            )?;
            let (filled_before, leg_quantity) = venue_leg_filled_before_and_quantity(
                cached_order,
                scope.venue_order_id,
                instrument.size_precision(),
            )?;
            Some((cached_order.quantity(), filled_before, leg_quantity))
        }
        _ => None,
    };

    let expected_quantity = scope
        .expected_quantity
        .or_else(|| logical_fill_offset.map(|(_, _, leg_quantity)| leg_quantity));

    let venue_order_id = scope.venue_order_id;
    anyhow::ensure!(
        order.id == venue_order_id.as_str(),
        "provider venue order {} does not match requested venue order {venue_order_id}",
        order.id,
    );
    anyhow::ensure!(
        order_owned_by_account(order, ctx),
        "provider venue order {} is not owned by the account",
        order.id,
    );
    let instrument = resolve_target_instrument(
        instruments,
        order.asset_id,
        Some(scope.instrument_id),
        &format!("provider venue order {}", order.id),
    )?;
    let mut report = parse_open_order_report(
        order,
        &instrument,
        ctx.account_id,
        scope.client_order_id,
        scope.cached_order,
        expected_quantity,
        ts_init,
    )?;

    if let Some((logical_quantity, filled_before, _)) = logical_fill_offset {
        report.quantity = logical_quantity;
        report.filled_qty = filled_before
            .checked_add(report.filled_qty)
            .context("logical filled quantity overflow")?;
    }

    Ok(report)
}

/// Counts of confirmed trade evidence dropped while building fill reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FillBuildDiscards {
    /// Whether valid unsettled evidence for the requested venue order was found.
    pub has_pending_target: bool,
    /// Fill entries dropped because their instrument is not loaded.
    pub unmapped_instruments: usize,
    /// In-scope historical fills dropped because their instrument is not loaded.
    pub in_scope_historical: usize,
    /// Confirmed maker trades dropped because no maker order in the match is
    /// owned by the account.
    pub unowned_maker_trades: usize,
    /// Confirmed trades dropped from a bounded report because their event time is invalid.
    pub untimestamped_trades: usize,
}

pub(crate) fn admit_selected_trade<'a>(
    selected_trades: &mut AHashMap<&'a str, &'a PolymarketTradeReport>,
    trade: &'a PolymarketTradeReport,
) -> anyhow::Result<bool> {
    if let Some(previous) = selected_trades.get(trade.id.as_str()) {
        anyhow::ensure!(
            *previous == trade,
            "provider trade {} repeats with contradictory evidence",
            trade.id,
        );
        return Ok(false);
    }

    selected_trades.insert(trade.id.as_str(), trade);
    Ok(true)
}

/// Returns whether an order-status recovery must treat these trades as not yet applied.
pub(crate) fn order_status_trades_await_application(
    settlement: &SettlementRegistry,
    trades: &[PolymarketTradeReport],
    venue_order_id: &VenueOrderId,
) -> bool {
    trades.iter().any(|trade| {
        trade_touches_venue_order(trade, venue_order_id)
            && settlement.omits_order_status_quantity(&trade.id)
    })
}

/// Returns whether a fill or void is waiting on this order, including a previous venue leg.
pub(crate) fn order_status_scope_awaits_application(
    settlement: &SettlementRegistry,
    trades: &[PolymarketTradeReport],
    cached: Option<&OrderAny>,
    venue_order_id: &VenueOrderId,
) -> bool {
    let mut ids = cached.map_or_default(|order| {
        order
            .venue_order_ids()
            .into_iter()
            .copied()
            .collect::<Vec<_>>()
    });

    if !ids.contains(venue_order_id) {
        ids.push(*venue_order_id);
    }

    ids.iter().any(|id| {
        settlement.order_awaits_application(id)
            || order_status_trades_await_application(settlement, trades, id)
    })
}

pub(crate) fn order_status_recovery_status(
    cached_status: OrderStatus,
    filled_qty_is_zero: bool,
    keep_cached_status: bool,
) -> OrderStatus {
    if keep_cached_status {
        cached_status
    } else if filled_qty_is_zero {
        OrderStatus::Accepted
    } else {
        OrderStatus::PartiallyFilled
    }
}

pub(super) fn trade_touches_venue_order(
    trade: &PolymarketTradeReport,
    venue_order_id: &VenueOrderId,
) -> bool {
    trade.taker_order_id == venue_order_id.as_str()
        || trade
            .maker_orders
            .iter()
            .any(|maker| maker.order_id == venue_order_id.as_str())
}

/// Drops trades an order-status quantity cap must not count or fail on.
pub(crate) fn without_order_status_pending_trades(
    settlement: &SettlementRegistry,
    mut trades: Vec<PolymarketTradeReport>,
) -> Vec<PolymarketTradeReport> {
    trades.retain(|trade| !settlement.omits_order_status_quantity(&trade.id));
    trades
}

/// Converts trade reports into fill reports: single implementation of maker/taker
/// parsing used by both `generate_fill_reports()` and `generate_mass_status()`.
///
/// Every reported leg passes the settlement admission boundary shared with WebSocket evidence.
pub(crate) fn build_fill_reports_from_trades(
    trades: &[PolymarketTradeReport],
    ctx: &FillContext<'_>,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    scope: FillReportScope,
    ts_init: UnixNanos,
    load_ids: Option<&[InstrumentId]>,
    lookback_start: Option<UnixNanos>,
) -> anyhow::Result<(Vec<FillReport>, FillBuildDiscards)> {
    let (reports, discards) = collect_fill_reports_from_trades(
        trades,
        ctx,
        instruments,
        scope,
        ts_init,
        load_ids,
        lookback_start,
    )?;
    ctx.settlement.accept_fill_reports(&reports)?;
    Ok((reports.reports, discards))
}

pub(crate) fn collect_fill_reports_from_trades(
    trades: &[PolymarketTradeReport],
    ctx: &FillContext<'_>,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    scope: FillReportScope,
    ts_init: UnixNanos,
    load_ids: Option<&[InstrumentId]>,
    lookback_start: Option<UnixNanos>,
) -> anyhow::Result<(CollectedFillReports, FillBuildDiscards)> {
    let admission_ctx = ctx.admission_context(instruments);

    if let Some(target_order_id) = scope.venue_order_id {
        return build_target_fill_reports(
            trades,
            &admission_ctx,
            &ctx.settlement,
            scope,
            target_order_id,
            ts_init,
        );
    }

    let mut reports = CollectedFillReports::default();
    let mut discards = FillBuildDiscards::default();
    let mut selected_trades = AHashMap::new();

    for trade in trades {
        if trade.status != PolymarketTradeStatus::Confirmed {
            continue;
        }

        let selected_order_ids = select_reportable_order_ids(
            trade,
            ctx,
            instruments,
            scope.instrument_id,
            load_ids,
            lookback_start,
            &mut discards,
        );

        if selected_order_ids.is_empty() {
            continue;
        }

        let admitted = match admit_trade_legs(
            TradeEvidence::Rest(trade),
            &admission_ctx,
            &selected_order_ids,
        ) {
            Ok(admitted) => admitted,
            Err(AdmissionError::Untimestamped(_))
                if !trade_in_lookback_window(
                    None,
                    lookback_start,
                    true,
                    &trade.id,
                    &mut discards,
                ) =>
            {
                continue;
            }
            Err(AdmissionError::Untimestamped(e) | AdmissionError::Invalid(e)) => return Err(e),
            Err(e) => {
                anyhow::bail!("selected trade {} was not admitted: {e}", trade.id)
            }
        };

        if !trade_in_lookback_window(
            parse_trade_match_time(trade),
            lookback_start,
            true,
            &trade.id,
            &mut discards,
        ) {
            continue;
        }

        if !admit_selected_trade(&mut selected_trades, trade)? {
            continue;
        }

        for leg in &admitted.legs {
            let report =
                ctx.settlement
                    .build_fill_report(&admitted.venue_trade_id, leg, ts_init)?;
            reports.push(report, &admitted.venue_trade_id);
        }
    }

    Ok((reports, discards))
}

fn build_target_fill_reports(
    trades: &[PolymarketTradeReport],
    ctx: &AdmissionContext<'_>,
    settlement: &SettlementRegistry,
    scope: FillReportScope,
    target_order_id: VenueOrderId,
    ts_init: UnixNanos,
) -> anyhow::Result<(CollectedFillReports, FillBuildDiscards)> {
    let mut reports = CollectedFillReports::default();
    let mut discards = FillBuildDiscards::default();
    let mut selected_trades = AHashMap::new();

    for trade in trades {
        let target = classify_target_trade(
            trade,
            ctx,
            scope.instrument_id,
            target_order_id,
            scope.expected_order_side,
        )?;

        if matches!(target, TargetTrade::Unrelated) {
            continue;
        }

        if !admit_selected_trade(&mut selected_trades, trade)? {
            continue;
        }

        match target {
            TargetTrade::Unrelated | TargetTrade::Failed => {}
            TargetTrade::Untimestamped(e) => return Err(e),
            TargetTrade::Pending => discards.has_pending_target = true,
            TargetTrade::Confirmed(leg) => {
                let report = settlement.build_fill_report(&trade.id, &leg, ts_init)?;
                reports.push(report, &trade.id);
            }
        }
    }

    Ok((reports, discards))
}

#[cfg_attr(feature = "high-precision", expect(clippy::large_enum_variant))]
enum TargetTrade {
    Unrelated,
    Untimestamped(anyhow::Error),
    Pending,
    Confirmed(AdmittedLeg),
    Failed,
}

fn classify_target_trade(
    trade: &PolymarketTradeReport,
    ctx: &AdmissionContext<'_>,
    instrument_id: Option<InstrumentId>,
    venue_order_id: VenueOrderId,
    expected_order_side: Option<OrderSide>,
) -> anyhow::Result<TargetTrade> {
    if !validate_target_trade_role(trade, venue_order_id)? {
        return Ok(TargetTrade::Unrelated);
    }

    let admitted =
        match admit_trade_legs(TradeEvidence::Rest(trade), ctx, &[venue_order_id.as_str()]) {
            Ok(admitted) => admitted,
            Err(AdmissionError::Untimestamped(error)) => {
                return Ok(TargetTrade::Untimestamped(error));
            }
            Err(AdmissionError::Invalid(e)) => return Err(e),
            Err(AdmissionError::Unowned) => {
                anyhow::bail!("target order {venue_order_id} is not owned by the account");
            }
            Err(AdmissionError::UnknownInstrument(token_id)) => {
                anyhow::bail!(
                    "target trade {} token {token_id} has no loaded Polymarket instrument",
                    trade.id,
                );
            }
        };

    let status = admitted.status;
    let leg = admitted
        .legs
        .into_iter()
        .next()
        .context("admitted target trade holds no leg")?;

    if let Some(requested_instrument_id) = instrument_id {
        anyhow::ensure!(
            leg.instrument_id == requested_instrument_id,
            "target trade {} resolves to instrument {}, not requested instrument {requested_instrument_id}",
            trade.id,
            leg.instrument_id,
        );
    }

    validate_expected_order_side(
        expected_order_side,
        leg.order_side,
        &format!("target order {venue_order_id}"),
    )?;

    Ok(match status {
        PolymarketTradeStatus::Matched
        | PolymarketTradeStatus::MatchedNotBroadcasted
        | PolymarketTradeStatus::Mined
        | PolymarketTradeStatus::Retrying => TargetTrade::Pending,
        PolymarketTradeStatus::Confirmed => TargetTrade::Confirmed(leg),
        PolymarketTradeStatus::Failed => TargetTrade::Failed,
    })
}

fn select_reportable_order_ids<'a>(
    trade: &'a PolymarketTradeReport,
    ctx: &FillContext<'_>,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    instrument_filter: Option<InstrumentId>,
    load_ids: Option<&[InstrumentId]>,
    lookback_start: Option<UnixNanos>,
    discards: &mut FillBuildDiscards,
) -> Vec<&'a str> {
    let owned_orders: Vec<(&str, Ustr)> = if trade.trader_side == PolymarketLiquiditySide::Maker {
        trade
            .maker_orders
            .iter()
            .filter(|mo| mo.is_owned_by(ctx.user_address, ctx.api_key, ctx.signer_type))
            .map(|mo| (mo.order_id.as_str(), mo.asset_id))
            .collect()
    } else if is_owned_by_account(
        &trade.maker_address,
        &trade.owner,
        ctx.user_address,
        ctx.api_key,
        ctx.signer_type,
    ) {
        vec![(trade.taker_order_id.as_str(), trade.asset_id)]
    } else {
        log::debug!(
            "Dropping confirmed taker trade {} not owned by the account",
            trade.id
        );
        return Vec::new();
    };

    if owned_orders.is_empty() {
        let instrument_id =
            instrument_id_from_market_token(trade.market.as_str(), trade.asset_id.as_str());

        if trade_in_lookback_window(
            parse_trade_match_time(trade),
            lookback_start,
            instrument_in_load_ids_scope(instrument_id, load_ids),
            &trade.id,
            discards,
        ) {
            discards.unowned_maker_trades += 1;
            log::debug!(
                "Confirmed maker trade {} holds no maker order owned by the account",
                trade.id,
            );
        }

        return Vec::new();
    }

    let mut selected = Vec::new();

    for (order_id, token_id) in owned_orders {
        let Some(instrument) = instruments.get_cloned(&token_id) else {
            classify_unmapped_historical(discards, load_ids, &trade.market, token_id.as_str());
            continue;
        };

        let instrument_id = instrument.id();

        if instrument_filter.is_some_and(|requested| instrument_id != requested) {
            continue;
        }

        if !instrument_in_load_ids_scope(instrument_id, load_ids) {
            log::debug!("Dropping loaded out-of-scope historical instrument {instrument_id}");
            continue;
        }

        selected.push(order_id);
    }

    selected
}

/// Converts open orders into order status reports.
pub(crate) fn build_order_reports_from_orders(
    orders: &[PolymarketOpenOrder],
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    ctx: &FillContext<'_>,
    instrument_filter: Option<InstrumentId>,
    ts_init: UnixNanos,
    load_ids: Option<&[InstrumentId]>,
) -> anyhow::Result<(Vec<OrderStatusReport>, usize)> {
    let load_ids = if instrument_filter.is_none() {
        load_ids
    } else {
        None
    };

    let mut reports = Vec::new();
    let mut filtered = 0_usize;
    let mut selected_orders = AHashMap::new();

    for order in orders {
        if !order_owned_by_account(order, ctx) {
            log::debug!("Dropping open order {} not owned by the account", order.id);
            filtered += 1;
            continue;
        }

        let instrument = instruments
            .get_cloned(&order.asset_id)
            .map(Arc::unwrap_or_clone);
        let instrument_id = instrument.as_ref().map_or_else(
            || instrument_id_from_market_token(order.market.as_str(), order.asset_id.as_str()),
            Instrument::id,
        );

        if instrument_filter.is_some_and(|filter_id| {
            !polymarket_instrument_ids_equivalent(filter_id, instrument_id)
        }) {
            continue;
        }

        let in_scope = instrument_in_load_ids_scope(instrument_id, load_ids);

        let Some(instrument) = instrument else {
            if in_scope {
                anyhow::bail!(unmapped_in_scope_message(
                    "open order",
                    instrument_id,
                    Some(&format!("token {}", order.asset_id)),
                    load_ids,
                ));
            }

            log::debug!("Dropping out-of-scope unmapped open order instrument {instrument_id}");
            filtered += 1;
            continue;
        };

        if !in_scope {
            log::debug!("Dropping loaded out-of-scope open order instrument {instrument_id}");
            filtered += 1;
            continue;
        }

        let report = parse_open_order_report(
            order,
            &instrument,
            ctx.account_id,
            None,
            None,
            None,
            ts_init,
        )?;

        if let Some(previous) = selected_orders.get(&report.venue_order_id) {
            anyhow::ensure!(
                *previous == order,
                "provider venue order {} repeats with contradictory evidence",
                report.venue_order_id,
            );
            continue;
        }

        selected_orders.insert(report.venue_order_id, order);
        reports.push(report);
    }

    Ok((reports, filtered))
}

fn order_owned_by_account(order: &PolymarketOpenOrder, ctx: &FillContext<'_>) -> bool {
    is_owned_by_account(
        &order.maker_address,
        &order.owner,
        ctx.user_address,
        ctx.api_key,
        ctx.signer_type,
    )
}

fn parse_open_order_report(
    order: &PolymarketOpenOrder,
    instrument: &InstrumentAny,
    account_id: AccountId,
    client_order_id: Option<ClientOrderId>,
    cached_order: Option<&OrderAny>,
    expected_quantity: Option<Quantity>,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    validate_instrument_binding(instrument, order.market.as_str(), order.outcome)?;
    let validated = validate_order_row_values(
        order,
        instrument.price_precision(),
        instrument.size_precision(),
    )?;

    if let Some(cached_order) = cached_order {
        let expected_quantity = expected_quantity.unwrap_or_else(|| cached_order.quantity());
        validate_client_bound_order_row(
            order,
            cached_order,
            expected_quantity,
            validated.expire_time,
        )?;
    }

    parse_validated_order_status_report(
        order,
        OrderReportParseContext {
            instrument_id: instrument.id(),
            account_id,
            client_order_id,
            venue_order_id: validated.venue_order_id,
            price_precision: instrument.price_precision(),
            size_precision: instrument.size_precision(),
            ts_accepted: validated.ts_accepted,
            expire_time: validated.expire_time,
            ts_init,
        },
    )
}

/// Applies inclusive time-range filters to fill reports.
///
/// A whole-second event time can carry only second precision, so it also matches a window that
/// starts later in that second.
pub(crate) fn apply_fill_time_filters(
    mut reports: Vec<FillReport>,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> Vec<FillReport> {
    reports.retain(|report| {
        let span = match_time_span(report.ts_event);
        start.is_none_or(|start| *span.end() >= start) && end.is_none_or(|end| *span.start() <= end)
    });

    reports
}

fn build_position_report_from_reportable_position(
    position: &DataApiPosition,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> Option<PositionStatusReport> {
    let instrument_id = instrument_id_from_market_token(&position.condition_id, &position.asset);
    let quantity = match Quantity::from_decimal_dp(position.size, USDC_DECIMALS as u8) {
        Ok(quantity) => quantity,
        Err(e) => {
            log::warn!(
                "Skipping invalid Data API position {}-{} size {}: {e}",
                position.condition_id,
                position.asset,
                position.size,
            );
            return None;
        }
    };

    // The Data API reports average cost to four decimal places
    Some(
        PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Long,
            quantity,
            ts_init,
            ts_init,
            None,
            None,
            position.avg_price,
        )
        .with_avg_px_open_precision(4),
    )
}

/// Cached execution state that decides which resolved Data API balances to omit.
///
/// A balance no longer represents open exposure once core settles its instrument, or once the
/// Data API marks it redeemable and no open position holds it. A redeemable balance that still
/// backs an open position stays reported until settlement, so its absence cannot be taken as a
/// flat venue position.
pub(crate) struct ResolvedBalanceScope {
    settled_instrument_ids: AHashSet<InstrumentId>,
    open_instrument_ids: AHashSet<InstrumentId>,
}

impl ResolvedBalanceScope {
    pub(crate) fn from_cache(cache: &Cache, venue: Venue, account_id: AccountId) -> Self {
        let settled_instrument_ids = cache
            .instrument_close_ids()
            .into_iter()
            .filter(|instrument_id| {
                instrument_id.venue == venue
                    && cache.instrument_close(instrument_id).is_some_and(|close| {
                        close.close_type == InstrumentCloseType::ContractExpired
                    })
            })
            .copied()
            .collect();

        let open_instrument_ids = cache
            .positions_open(Some(&venue), None, None, Some(&account_id), None)
            .iter()
            .map(|position| position.instrument_id)
            .collect();

        Self {
            settled_instrument_ids,
            open_instrument_ids,
        }
    }

    fn excludes(&self, position: &DataApiPosition, instrument_id: InstrumentId) -> bool {
        self.excludes_balance(instrument_id, position.redeemable)
    }

    pub(super) fn excludes_balance(&self, instrument_id: InstrumentId, redeemable: bool) -> bool {
        let contains = |instrument_ids: &AHashSet<InstrumentId>| {
            instrument_ids
                .iter()
                .any(|id| polymarket_instrument_ids_equivalent(*id, instrument_id))
        };

        contains(&self.settled_instrument_ids)
            || (redeemable && !contains(&self.open_instrument_ids))
    }
}

pub(crate) fn build_reconciliation_position_reports(
    positions: &[DataApiPosition],
    account_id: AccountId,
    ts_init: UnixNanos,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    instrument_filter: Option<InstrumentId>,
    load_ids: Option<&[InstrumentId]>,
    resolved_balances: &ResolvedBalanceScope,
) -> anyhow::Result<Vec<PositionStatusReport>> {
    let collection_load_ids = instrument_filter.is_none().then_some(load_ids).flatten();
    let mut reports = Vec::with_capacity(positions.len());
    for position in positions {
        if let Some(report) = build_reconciliation_position_report(
            position,
            account_id,
            ts_init,
            instruments,
            instrument_filter,
            collection_load_ids,
            resolved_balances,
        )? {
            reports.push(report);
        }
    }

    Ok(reports)
}

fn build_reconciliation_position_report(
    position: &DataApiPosition,
    account_id: AccountId,
    ts_init: UnixNanos,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    instrument_filter: Option<InstrumentId>,
    collection_load_ids: Option<&[InstrumentId]>,
    resolved_balances: &ResolvedBalanceScope,
) -> anyhow::Result<Option<PositionStatusReport>> {
    let instrument_id = instrument_id_from_market_token(&position.condition_id, &position.asset);
    if !position_in_report_scope(position, instrument_filter, collection_load_ids)
        || resolved_balances.excludes(position, instrument_id)
    {
        return Ok(None);
    }

    let instrument = instruments
        .get_cloned(&Ustr::from(position.asset.as_str()))
        .filter(|instrument| polymarket_instrument_ids_equivalent(instrument.id(), instrument_id))
        .ok_or_else(|| {
            anyhow::anyhow!(unmapped_in_scope_message(
                "position",
                instrument_id,
                None,
                collection_load_ids,
            ))
        })?;

    validate_cached_execution_market(&instrument)?;

    Ok(build_position_report_from_reportable_position(
        position, account_id, ts_init,
    ))
}

/// Full reconciliation mass status generation.
#[expect(clippy::too_many_arguments)]
pub(crate) async fn generate_mass_status(
    http_client: &PolymarketClobHttpClient,
    data_api_client: &PolymarketDataApiHttpClient,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    ctx: &FillContext<'_>,
    core: &ExecutionClientCore,
    lookback_mins: Option<u64>,
    load_ids: Option<&[InstrumentId]>,
    resolved_balances: &ResolvedBalanceScope,
    retained_trade_ids: &AHashMap<InstrumentId, AHashSet<TradeId>>,
    cached_orders: &AHashMap<VenueOrderId, Vec<CachedOrderScope>>,
) -> anyhow::Result<Option<ExecutionMassStatus>> {
    let client_id = core.client_id;
    let venue = core.venue;
    let ts_init = ctx.clock.get_time_ns();
    let lookback_start = lookback_mins
        .map(DurationNanos::try_from_mins)
        .transpose()?
        .map(|lookback| ts_init.saturating_sub(lookback));

    let mut orders = http_client
        .get_orders(GetOrdersParams::default())
        .await
        .context("failed to fetch orders for mass status")?;

    filter_unsupported_orders(http_client, &mut orders, instruments, ctx, None, load_ids).await?;

    let (mut order_reports, orders_filtered) =
        build_order_reports_from_orders(&orders, instruments, ctx, None, ts_init, load_ids)?;

    let window_end = lookback_start.map(|_| ts_init);
    let params = trades_params_for_scope(ctx.user_address, None, lookback_start, window_end)?;
    let trades = fetch_mass_status_trades(http_client, params).await?;
    let mut trades = include_other_wallet_open_order_trades(
        http_client,
        &orders,
        &order_reports,
        trades,
        ctx,
        lookback_start,
        window_end,
    )
    .await?;

    // CLOB `before` covers the whole final second, whose later trades can postdate the orders read
    if let Some(end) = window_end {
        trades.retain(|trade| trade_matched_by(trade, end));
    }

    let mut positions = if ctx.signer_type == PolymarketSignerType::Session {
        Vec::new()
    } else {
        data_api_client
            .get_positions(ctx.user_address)
            .await
            .context("failed to fetch positions for mass status")?
    };

    filter_unsupported_positions(
        http_client,
        &mut positions,
        instruments,
        None,
        load_ids,
        resolved_balances,
    )
    .await?;

    let (mut fills, mut fill_discards) = collect_fill_reports_from_trades(
        &trades,
        ctx,
        instruments,
        FillReportScope::new(None, None),
        ts_init,
        load_ids,
        lookback_start,
    )?;

    let window_fill_count = fills.reports.len();
    let mut failed_history_markets = 0;

    if let Some(lookback_start) = lookback_start {
        let (recovered, associated_trades) = recover_open_order_fills(
            http_client,
            &orders,
            &order_reports,
            &trades,
            ctx,
            instruments,
            ts_init,
            core,
        )
        .await?;
        let mut included: AHashSet<_> = fills
            .reports
            .iter()
            .map(|fill| (fill.venue_order_id, fill.trade_id))
            .collect();

        append_unique_fills(&mut fills, recovered, &mut included);

        let confirmed_by_order = {
            let cache = core.cache();
            let orders = cache.orders_refs(Some(&venue), None, None, Some(&ctx.account_id), None);
            ctx.settlement
                .report_filled_quantities(&fills.reports, orders.iter().map(|order| &**order))?
        };

        let (recovered, failed_markets) = recover_older_open_order_fills(
            http_client,
            &orders,
            &order_reports,
            &confirmed_by_order,
            &associated_trades,
            &trades,
            ctx,
            instruments,
            lookback_start,
            ts_init,
            &mut fill_discards,
        )
        .await?;
        failed_history_markets = failed_markets;
        append_unique_fills(&mut fills, recovered, &mut included);
    }

    ctx.settlement.accept_fill_reports(&fills)?;
    let fill_reports = fills.reports;

    if fill_discards.unowned_maker_trades > 0 {
        log::error!(
            "Mass status is missing {} confirmed maker trade(s) holding no maker order owned by \
             the account; executed quantity may be understated",
            fill_discards.unowned_maker_trades,
        );
    }

    let mut position_reports = if ctx.signer_type == PolymarketSignerType::Session {
        Vec::new()
    } else {
        build_reconciliation_position_reports(
            &positions,
            ctx.account_id,
            ts_init,
            instruments,
            None,
            load_ids,
            resolved_balances,
        )?
    };

    let missing_open_order_history = {
        let cache = core.cache();
        let orders = cache.orders_refs(Some(&venue), None, None, Some(&ctx.account_id), None);
        cap_order_reports_to_confirmed_fills(
            &mut order_reports,
            &fill_reports,
            &ctx.settlement,
            orders.iter().map(|order| &**order),
            lookback_start.is_some(),
        )?
    };

    let mut aligned_instrument_ids =
        align_position_reports_to_fills(&mut position_reports, &fill_reports, retained_trade_ids)?;
    if fill_reports.len() > window_fill_count {
        for report in &mut position_reports {
            if !aligned_instrument_ids.contains(&report.instrument_id) {
                aligned_instrument_ids.extend(align_position_reports_to_fills(
                    std::slice::from_mut(report),
                    &fill_reports[..window_fill_count],
                    retained_trade_ids,
                )?);
            }
        }
    }

    let closed_order_reports = build_closed_order_reports(
        &fill_reports,
        &order_reports,
        &position_reports,
        &aligned_instrument_ids,
        lookback_start.is_some(),
        cached_orders,
        ts_init,
    )?;
    let closed_order_count = closed_order_reports.len();
    order_reports.extend(closed_order_reports);

    log::debug!(
        "Generated mass status: {} orders ({} closed, {} filtered), {} fills ({} \
         instrument-filtered, {} in-scope historical misses, {} unowned maker trades, {} \
         untimestamped trades), {} positions",
        order_reports.len(),
        closed_order_count,
        orders_filtered,
        fill_reports.len(),
        fill_discards.unmapped_instruments,
        fill_discards.in_scope_historical,
        fill_discards.unowned_maker_trades,
        fill_discards.untimestamped_trades,
        position_reports.len(),
    );

    let mut mass_status = ExecutionMassStatus::new(client_id, ctx.account_id, venue, ts_init, None);

    if let Some(lookback_start) = lookback_start {
        set_bounded_report_window(
            &mut mass_status,
            lookback_start,
            venue,
            &fill_discards,
            &fill_reports,
            &order_reports,
            cached_orders,
            load_ids,
            missing_open_order_history,
            failed_history_markets,
        );
    }

    mass_status.add_order_reports(order_reports);
    mass_status.add_position_reports(position_reports);
    mass_status.add_fill_reports(fill_reports);
    if lookback_start.is_some() {
        validate_open_order_history(&mass_status, core)?;
    }

    Ok(Some(mass_status))
}

async fn fetch_mass_status_trades(
    http_client: &PolymarketClobHttpClient,
    params: GetTradesParams,
) -> anyhow::Result<Vec<PolymarketTradeReport>> {
    http_client.get_trades(params).await.map_err(|e| {
        let context = if matches!(e, Error::Http { status: 500.., .. }) {
            "failed to fetch trades for mass status; set or reduce reconciliation_lookback_mins to \
             request less history"
        } else {
            "failed to fetch trades for mass status"
        };

        anyhow::Error::new(e).context(context)
    })
}

// Open orders cover the whole API key, but an account-wide trades request covers one wallet
async fn include_other_wallet_open_order_trades(
    http_client: &PolymarketClobHttpClient,
    orders: &[PolymarketOpenOrder],
    reports: &[OrderStatusReport],
    mut trades: Vec<PolymarketTradeReport>,
    ctx: &FillContext<'_>,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> anyhow::Result<Vec<PolymarketTradeReport>> {
    let reported: AHashSet<_> = reports
        .iter()
        .map(|report| report.venue_order_id.as_str())
        .collect();
    let mut by_market: AHashMap<_, AHashSet<_>> = AHashMap::new();

    for order in orders {
        let has_fills = !order.size_matched.is_zero()
            || order
                .associate_trades
                .as_ref()
                .is_some_and(|ids| !ids.is_empty());

        if has_fills
            && !order.maker_address.eq_ignore_ascii_case(ctx.user_address)
            && reported.contains(order.id.as_str())
        {
            by_market
                .entry(order.market)
                .or_default()
                .insert(order.id.as_str());
        }
    }

    if by_market.is_empty() {
        return Ok(trades);
    }

    let mut previous: AHashMap<&str, Vec<&PolymarketTradeReport>> = AHashMap::new();
    for trade in &trades {
        previous.entry(&trade.id).or_default().push(trade);
    }

    let mut latest = Vec::new();

    for (market, order_ids) in by_market {
        let mut params = trades_params_for_window(start, end);
        params.market = Some(market.to_string());
        let market_trades = fetch_mass_status_trades(http_client, params).await?;
        validate_older_trade_copies(&market_trades, &previous)?;
        let linked_trades: AHashSet<_> = market_trades
            .iter()
            .filter(|trade| trade_order_ids(trade).any(|id| order_ids.contains(id)))
            .map(|trade| trade.id.as_str())
            .collect();
        let mut selected = AHashMap::new();
        for trade in market_trades
            .iter()
            .filter(|trade| linked_trades.contains(trade.id.as_str()))
        {
            admit_selected_trade(&mut selected, trade)?;
        }

        latest.extend(market_trades.into_iter().filter(|trade| {
            previous.contains_key(trade.id.as_str())
                || trade_order_ids(trade).any(|id| order_ids.contains(id))
        }));
    }

    // A trade can settle between the wallet and market requests
    let latest_ids: AHashSet<_> = latest.iter().map(|trade| trade.id.as_str()).collect();
    trades.retain(|trade| !latest_ids.contains(trade.id.as_str()));
    trades.extend(latest);
    Ok(trades)
}

pub(crate) async fn wallet_instrument_ids(
    http_client: &PolymarketClobHttpClient,
    data_api_client: &PolymarketDataApiHttpClient,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    ctx: &FillContext<'_>,
    load_ids: Option<&[InstrumentId]>,
    resolved_balances: &ResolvedBalanceScope,
) -> anyhow::Result<Vec<InstrumentId>> {
    let mut orders = http_client
        .get_orders(GetOrdersParams::default())
        .await
        .context("failed to fetch wallet orders")?;

    let mut required =
        filter_unsupported_orders(http_client, &mut orders, instruments, ctx, None, load_ids)
            .await?;

    if ctx.signer_type != PolymarketSignerType::Session {
        let mut positions = data_api_client
            .get_positions(ctx.user_address)
            .await
            .context("failed to fetch wallet positions")?;

        let position_ids = filter_unsupported_positions(
            http_client,
            &mut positions,
            instruments,
            None,
            load_ids,
            resolved_balances,
        )
        .await?;
        required.extend(position_ids);
    }

    Ok(required)
}

pub(crate) async fn filter_unsupported_orders(
    http_client: &PolymarketClobHttpClient,
    orders: &mut Vec<PolymarketOpenOrder>,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    ctx: &FillContext<'_>,
    instrument_filter: Option<InstrumentId>,
    load_ids: Option<&[InstrumentId]>,
) -> anyhow::Result<Vec<InstrumentId>> {
    orders.retain(|order| {
        instruments
            .get_cloned(&order.asset_id)
            .is_none_or(|instrument| execution_protocol_supported(&instrument))
    });

    let requires_lookup = |order: &PolymarketOpenOrder| {
        let instrument_id =
            instrument_id_from_market_token(order.market.as_str(), order.asset_id.as_str());
        !instruments.contains_key(&order.asset_id)
            && instrument_filter
                .is_none_or(|filter| polymarket_instrument_ids_equivalent(filter, instrument_id))
            && instrument_in_load_ids_scope(instrument_id, load_ids)
            && is_owned_by_account(
                &order.maker_address,
                &order.owner,
                ctx.user_address,
                ctx.api_key,
                ctx.signer_type,
            )
    };

    let conditions = orders
        .iter()
        .filter(|order| requires_lookup(order))
        .map(|order| order.market.as_str());

    let unsupported = unsupported_market_conditions(http_client, conditions).await?;
    orders.retain(|order| {
        if unsupported.contains(order.market.as_str()) && requires_lookup(order) {
            log::warn!(
                "Skipping unsupported Polymarket open order {} for condition {}",
                order.id,
                order.market
            );
            return false;
        }

        true
    });

    Ok(orders
        .iter()
        .filter(|order| requires_lookup(order))
        .map(|order| {
            instrument_id_from_market_token(order.market.as_str(), order.asset_id.as_str())
        })
        .collect())
}

pub(crate) async fn filter_unsupported_positions(
    http_client: &PolymarketClobHttpClient,
    positions: &mut Vec<DataApiPosition>,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    instrument_filter: Option<InstrumentId>,
    load_ids: Option<&[InstrumentId]>,
    resolved_balances: &ResolvedBalanceScope,
) -> anyhow::Result<Vec<InstrumentId>> {
    let collection_load_ids = instrument_filter.is_none().then_some(load_ids).flatten();

    positions.retain(|position| {
        instruments
            .get_cloned(&Ustr::from(position.asset.as_str()))
            .is_none_or(|instrument| execution_protocol_supported(&instrument))
    });

    let requires_lookup = |position: &DataApiPosition| {
        let instrument_id =
            instrument_id_from_market_token(&position.condition_id, &position.asset);
        !instruments.contains_key(&Ustr::from(position.asset.as_str()))
            && position_in_report_scope(position, instrument_filter, collection_load_ids)
            && !resolved_balances.excludes(position, instrument_id)
    };

    let conditions = positions
        .iter()
        .filter(|position| requires_lookup(position))
        .map(|position| position.condition_id.as_str());

    let unsupported = unsupported_market_conditions(http_client, conditions).await?;
    positions.retain(|position| {
        if unsupported.contains(&position.condition_id) && requires_lookup(position) {
            log::warn!(
                "Skipping unsupported Polymarket position {} for condition {}",
                position.asset,
                position.condition_id
            );
            return false;
        }

        true
    });

    Ok(positions
        .iter()
        .filter(|position| requires_lookup(position))
        .map(|position| instrument_id_from_market_token(&position.condition_id, &position.asset))
        .collect())
}

fn execution_protocol_supported(instrument: &InstrumentAny) -> bool {
    match validate_cached_execution_market(instrument) {
        Ok(()) => true,
        Err(e) => {
            log::warn!(
                "Skipping unsupported cached Polymarket instrument {}: {e}",
                instrument.id()
            );
            false
        }
    }
}

async fn unsupported_market_conditions<'a>(
    http_client: &PolymarketClobHttpClient,
    conditions: impl Iterator<Item = &'a str>,
) -> anyhow::Result<AHashSet<String>> {
    let conditions: AHashSet<_> = conditions.collect();
    let mut unsupported = AHashSet::new();

    for condition_id in conditions {
        let market = http_client
            .get_market(condition_id)
            .await
            .with_context(|| format!("failed to check market protocol for {condition_id}"))?;
        anyhow::ensure!(
            market.condition_id.eq_ignore_ascii_case(condition_id),
            "CLOB market condition {} does not match requested condition {condition_id}",
            market.condition_id
        );

        let validation = validate_data_market_version(market.version.as_deref()).and_then(|_| {
            for token in &market.tokens {
                validate_execution_market(market.version.as_deref(), &token.token_id)?;
            }

            Ok(())
        });

        if let Err(e) = validation {
            log::warn!("Unsupported Polymarket condition {condition_id}: {e}");
            unsupported.insert(condition_id.to_string());
        }
    }

    Ok(unsupported)
}

fn append_unique_fills(
    fills: &mut CollectedFillReports,
    recovered: CollectedFillReports,
    included: &mut AHashSet<(VenueOrderId, TradeId)>,
) {
    fills.reports.extend(
        recovered
            .reports
            .into_iter()
            .filter(|fill| included.insert((fill.venue_order_id, fill.trade_id))),
    );
    fills.venue_trade_ids.extend(recovered.venue_trade_ids);
}

#[expect(clippy::too_many_arguments)]
async fn recover_open_order_fills(
    http_client: &PolymarketClobHttpClient,
    orders: &[PolymarketOpenOrder],
    reports: &[OrderStatusReport],
    trades: &[PolymarketTradeReport],
    ctx: &FillContext<'_>,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    ts_init: UnixNanos,
    core: &ExecutionClientCore,
) -> anyhow::Result<(
    CollectedFillReports,
    AHashMap<String, PolymarketTradeReport>,
)> {
    let reports: AHashMap<_, _> = reports
        .iter()
        .map(|report| (report.venue_order_id.as_str(), report))
        .collect();
    let mut evidence: AHashMap<String, PolymarketTradeReport> = AHashMap::new();
    let mut fills = CollectedFillReports::default();

    for order in orders {
        let Some(report) = reports.get(order.id.as_str()) else {
            continue;
        };

        if !report.order_status.is_open() {
            continue;
        }

        let cached = cached_order_trade_ids(core, report);

        for trade_id in order.associate_trades.iter().flatten() {
            let composite = trade_id
                .is_ascii()
                .then(|| composite_trade_id_value(trade_id, report.venue_order_id.as_str()));
            if cached.contains(trade_id) || composite.as_ref().is_some_and(|id| cached.contains(id))
            {
                continue;
            }

            if !evidence.contains_key(trade_id) {
                let trade = fetch_associated_trade(http_client, trades, trade_id).await?;
                evidence.insert(trade_id.clone(), trade);
            }

            let trade = &evidence[trade_id];
            anyhow::ensure!(
                validate_target_trade_role(trade, report.venue_order_id)?,
                "associated trade {trade_id} contains no leg for order {}",
                report.venue_order_id,
            );
            let (reports, _) = collect_fill_reports_from_trades(
                std::slice::from_ref(trade),
                ctx,
                instruments,
                FillReportScope::new(Some(report.instrument_id), Some(report.venue_order_id))
                    .with_expected_order_side(report.order_side),
                ts_init,
                None,
                None,
            )?;
            fills.reports.extend(reports.reports);
            fills.venue_trade_ids.extend(reports.venue_trade_ids);
        }
    }

    Ok((fills, evidence))
}

async fn fetch_associated_trade(
    http_client: &PolymarketClobHttpClient,
    trades: &[PolymarketTradeReport],
    trade_id: &str,
) -> anyhow::Result<PolymarketTradeReport> {
    let mut rows: Vec<_> = trades
        .iter()
        .filter(|trade| trade.id == trade_id)
        .cloned()
        .collect();

    if rows.is_empty() {
        rows = http_client
            .get_trades(GetTradesParams {
                id: Some(trade_id.to_string()),
                ..Default::default()
            })
            .await
            .with_context(|| format!("failed to recover associated trade {trade_id}"))?;
    }

    anyhow::ensure!(!rows.is_empty(), "associated trade {trade_id} is missing");
    let mut selected = AHashMap::new();

    for trade in &rows {
        anyhow::ensure!(
            trade.id == trade_id,
            "associated trade {trade_id} query returned trade {}",
            trade.id,
        );
        admit_selected_trade(&mut selected, trade)?;
    }

    Ok(rows.remove(0))
}

#[expect(clippy::too_many_arguments)]
async fn recover_older_open_order_fills(
    http_client: &PolymarketClobHttpClient,
    orders: &[PolymarketOpenOrder],
    reports: &[OrderStatusReport],
    confirmed_by_order: &AHashMap<VenueOrderId, Decimal>,
    associated_trades: &AHashMap<String, PolymarketTradeReport>,
    window_trades: &[PolymarketTradeReport],
    ctx: &FillContext<'_>,
    instruments: &AtomicMap<Ustr, Arc<InstrumentAny>>,
    lookback_start: UnixNanos,
    ts_init: UnixNanos,
    discards: &mut FillBuildDiscards,
) -> anyhow::Result<(CollectedFillReports, usize)> {
    let cutoff = unix_secs(lookback_start);
    let reports: AHashMap<_, _> = reports
        .iter()
        .filter(|report| missing_open_order_fill_quantity(report, confirmed_by_order))
        .map(|report| (report.venue_order_id.as_str(), report))
        .collect();
    let mut by_market: AHashMap<_, Vec<_>> = AHashMap::new();

    for order in orders.iter().filter(|order| order.created_at <= cutoff) {
        if let Some(&report) = reports.get(order.id.as_str()) {
            by_market.entry(order.market).or_default().push(report);
        }
    }

    let mut fills = CollectedFillReports::default();
    let mut failed_markets = 0;
    let admission = ctx.admission_context(instruments);
    let mut previous_trades: AHashMap<&str, Vec<&PolymarketTradeReport>> = AHashMap::new();

    if !by_market.is_empty() {
        for trade in window_trades.iter().chain(associated_trades.values()) {
            previous_trades.entry(&trade.id).or_default().push(trade);
        }
    }

    for (market, targets) in by_market {
        let earliest = targets.iter().map(|report| report.ts_accepted).min();
        let mut params = trades_params_for_window(earliest, None);
        params.market = Some(market.to_string());
        // The overlapping second can hold confirmations that arrived since the bulk read
        params.before = Some(cutoff + 1);
        let trades = match http_client.get_trades(params).await {
            Ok(trades) => trades,
            Err(e) => {
                log::warn!("Failed to recover older open order fills for {market}: {e}");
                failed_markets += 1;
                continue;
            }
        };

        validate_older_trade_copies(&trades, &previous_trades)?;

        discards.untimestamped_trades += collect_older_open_order_fills(
            &trades,
            targets,
            &admission,
            &ctx.settlement,
            cutoff,
            ts_init,
            &mut fills,
        )?;
    }

    Ok((fills, failed_markets))
}

fn validate_older_trade_copies(
    trades: &[PolymarketTradeReport],
    previous: &AHashMap<&str, Vec<&PolymarketTradeReport>>,
) -> anyhow::Result<()> {
    for trade in trades {
        anyhow::ensure!(
            previous.get(trade.id.as_str()).is_none_or(|rows| rows
                .iter()
                .all(|earlier| older_trade_agrees(earlier, trade))),
            "historical trade {} conflicts with earlier trade evidence",
            trade.id,
        );
    }

    Ok(())
}

fn older_trade_agrees(earlier: &PolymarketTradeReport, later: &PolymarketTradeReport) -> bool {
    if earlier == later {
        return true;
    }

    if !earlier.status.is_pending_settlement() {
        return false;
    }

    let mut earlier = earlier.clone();
    earlier.status = later.status;
    earlier.last_update.clone_from(&later.last_update);
    earlier.transaction_hash.clone_from(&later.transaction_hash);
    earlier == *later
}

fn collect_older_open_order_fills(
    trades: &[PolymarketTradeReport],
    targets: Vec<&OrderStatusReport>,
    admission: &AdmissionContext<'_>,
    settlement: &SettlementRegistry,
    cutoff: u64,
    ts_init: UnixNanos,
    fills: &mut CollectedFillReports,
) -> anyhow::Result<usize> {
    let targets: AHashMap<_, _> = targets
        .into_iter()
        .map(|report| (report.venue_order_id.as_str(), report))
        .collect();
    let linked_trades: AHashSet<_> = trades
        .iter()
        .filter(|trade| trade_order_ids(trade).any(|id| targets.contains_key(id)))
        .map(|trade| trade.id.as_str())
        .collect();
    let mut selected = AHashMap::new();
    let mut untimestamped = 0;

    for trade in trades
        .iter()
        .filter(|trade| linked_trades.contains(trade.id.as_str()))
    {
        if !admit_selected_trade(&mut selected, trade)? {
            continue;
        }

        let ts_event = parse_trade_match_time(trade);
        if ts_event.is_some_and(|ts| unix_secs(ts) > cutoff) {
            continue;
        }

        let mut untimestamped_confirmation = false;

        for report in trade_order_ids(trade)
            .filter_map(|id| targets.get(id))
            .filter(|report| ts_event.is_none_or(|ts| ts >= report.ts_accepted))
        {
            match classify_target_trade(
                trade,
                admission,
                Some(report.instrument_id),
                report.venue_order_id,
                report.order_side,
            )? {
                TargetTrade::Confirmed(leg) => {
                    let fill = settlement.build_fill_report(&trade.id, &leg, ts_init)?;
                    fills.push(fill, &trade.id);
                }
                TargetTrade::Untimestamped(_) => {
                    untimestamped_confirmation = trade.status == PolymarketTradeStatus::Confirmed;
                }
                TargetTrade::Unrelated | TargetTrade::Pending | TargetTrade::Failed => {}
            }
        }

        untimestamped += usize::from(untimestamped_confirmation);
    }

    Ok(untimestamped)
}

fn trade_order_ids(trade: &PolymarketTradeReport) -> impl Iterator<Item = &str> {
    std::iter::once(trade.taker_order_id.as_str()).chain(
        trade
            .maker_orders
            .iter()
            .map(|maker| maker.order_id.as_str()),
    )
}

fn missing_open_order_fill_quantity(
    report: &OrderStatusReport,
    confirmed_by_order: &AHashMap<VenueOrderId, Decimal>,
) -> bool {
    report.order_status.is_open()
        && report.filled_qty.as_decimal()
            > confirmed_by_order
                .get(&report.venue_order_id)
                .copied()
                .unwrap_or_default()
}

fn validate_open_order_history(
    mass_status: &ExecutionMassStatus,
    core: &ExecutionClientCore,
) -> anyhow::Result<()> {
    let orders = mass_status.order_reports();
    let fills = mass_status.fill_reports();
    let cache = core.cache();
    let mut adjusted = AHashMap::new();

    for order in orders.values().filter(|order| order.order_status.is_open()) {
        let Some(history) = fills.get(&order.venue_order_id) else {
            continue;
        };

        if !cache
            .positions_open(
                None,
                Some(&order.instrument_id),
                None,
                Some(&mass_status.account_id),
                None,
            )
            .is_empty()
        {
            continue;
        }

        if !adjusted.contains_key(&order.instrument_id) {
            let instrument = cache
                .instrument(&order.instrument_id)
                .context("open order history has no cached instrument")?;
            let result = process_mass_status_for_reconciliation(mass_status, instrument, None)?;
            adjusted.insert(order.instrument_id, result);
        }

        let cached = cached_order_trade_ids(core, order);
        let retained = adjusted[&order.instrument_id]
            .fills
            .get(&order.venue_order_id);
        anyhow::ensure!(
            history
                .iter()
                .all(|fill| cached.contains(fill.trade_id.as_str())
                    || retained.is_some_and(|fills| {
                        fills
                            .iter()
                            .any(|retained| retained.trade_id == fill.trade_id)
                    })),
            "open order history would be discarded by position reconciliation for {}",
            order.venue_order_id,
        );
    }

    Ok(())
}

fn cached_order_trade_ids(
    core: &ExecutionClientCore,
    report: &OrderStatusReport,
) -> AHashSet<String> {
    let cache = core.cache();
    cache
        .client_order_id(&report.venue_order_id)
        .and_then(|id| cache.order(id))
        .filter(|order| {
            order.account_id() == Some(report.account_id)
                && order.instrument_id() == report.instrument_id
        })
        .map_or_default(|order| {
            order
                .events()
                .iter()
                .filter_map(|event| match event {
                    OrderEventAny::Filled(fill) if fill.venue_order_id == report.venue_order_id => {
                        Some(fill.trade_id.to_string())
                    }
                    _ => None,
                })
                .collect()
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedOrderScope {
    account_id: Option<AccountId>,
    instrument_id: InstrumentId,
    current: bool,
    applied_trade_ids: AHashSet<TradeId>,
}

pub(crate) fn cached_order_scopes(
    cache: &Cache,
    venue: Venue,
) -> AHashMap<VenueOrderId, Vec<CachedOrderScope>> {
    let mut scopes: AHashMap<VenueOrderId, Vec<CachedOrderScope>> = AHashMap::new();

    for order in cache.orders(Some(&venue), None, None, None, None) {
        let current_venue_order_id = order.venue_order_id();
        let account_id = order.account_id();
        let instrument_id = order.instrument_id();
        let mut seen = AHashSet::new();
        let mut earlier = Vec::new();

        // An earlier venue order ID backs a fill only when that fill is already on the order
        for event in order.events() {
            let Some(venue_order_id) = event.venue_order_id() else {
                continue;
            };

            if !seen.insert(venue_order_id) {
                continue;
            }

            if current_venue_order_id == Some(venue_order_id) {
                scopes
                    .entry(venue_order_id)
                    .or_default()
                    .push(CachedOrderScope {
                        account_id,
                        instrument_id,
                        current: true,
                        applied_trade_ids: AHashSet::new(),
                    });
            } else {
                earlier.push(venue_order_id);
            }
        }

        if earlier.is_empty() {
            continue;
        }

        let applied_trade_ids: AHashSet<TradeId> = order.trade_ids().into_iter().copied().collect();

        for venue_order_id in earlier {
            scopes
                .entry(venue_order_id)
                .or_default()
                .push(CachedOrderScope {
                    account_id,
                    instrument_id,
                    current: false,
                    applied_trade_ids: applied_trade_ids.clone(),
                });
        }
    }

    scopes
}

#[expect(clippy::too_many_arguments)]
fn set_bounded_report_window(
    mass_status: &mut ExecutionMassStatus,
    lookback_start: UnixNanos,
    venue: Venue,
    discards: &FillBuildDiscards,
    fill_reports: &[FillReport],
    order_reports: &[OrderStatusReport],
    cached_orders: &AHashMap<VenueOrderId, Vec<CachedOrderScope>>,
    load_ids: Option<&[InstrumentId]>,
    missing_open_order_history: usize,
    failed_history_markets: usize,
) {
    let mut gaps = bounded_window_gaps(
        discards,
        fill_reports,
        order_reports,
        cached_orders,
        load_ids,
    );
    gaps.missing_open_order_history = missing_open_order_history;
    gaps.failed_history_markets = failed_history_markets;
    let reason = incompleteness_reason(&gaps);
    if let Some(reason) = &reason {
        let warning = bounded_incompleteness_warning(venue, reason);
        log::warn!("{warning}");
    }

    mass_status.set_report_window(Some(lookback_start), reason.is_none());
}

struct BoundedWindowGaps {
    in_scope_historical: usize,
    unowned_maker_trades: usize,
    untimestamped_trades: usize,
    unbacked_order_ids: Vec<VenueOrderId>,
    missing_open_order_history: usize,
    failed_history_markets: usize,
}

const UNBACKED_ORDER_SAMPLE: usize = 3;

fn bounded_window_gaps(
    discards: &FillBuildDiscards,
    fill_reports: &[FillReport],
    order_reports: &[OrderStatusReport],
    cached_orders: &AHashMap<VenueOrderId, Vec<CachedOrderScope>>,
    load_ids: Option<&[InstrumentId]>,
) -> BoundedWindowGaps {
    let reported_orders: AHashSet<VenueOrderId> = order_reports
        .iter()
        .map(|report| report.venue_order_id)
        .collect();
    let mut seen = AHashSet::new();
    let mut unbacked_order_ids = Vec::new();

    for fill in fill_reports {
        if reported_orders.contains(&fill.venue_order_id)
            || eligible_cached_order(cached_orders, fill, load_ids)
        {
            continue;
        }

        if seen.insert(fill.venue_order_id) {
            unbacked_order_ids.push(fill.venue_order_id);
        }
    }

    BoundedWindowGaps {
        in_scope_historical: discards.in_scope_historical,
        unowned_maker_trades: discards.unowned_maker_trades,
        untimestamped_trades: discards.untimestamped_trades,
        unbacked_order_ids,
        missing_open_order_history: 0,
        failed_history_markets: 0,
    }
}

fn eligible_cached_order(
    cached_orders: &AHashMap<VenueOrderId, Vec<CachedOrderScope>>,
    fill: &FillReport,
    load_ids: Option<&[InstrumentId]>,
) -> bool {
    cached_orders
        .get(&fill.venue_order_id)
        .is_some_and(|scopes| {
            scopes.iter().any(|scope| {
                scope.account_id == Some(fill.account_id)
                    && scope.instrument_id == fill.instrument_id
                    && instrument_in_load_ids_scope(scope.instrument_id, load_ids)
                    && (scope.current || scope.applied_trade_ids.contains(&fill.trade_id))
            })
        })
}

fn incompleteness_reason(gaps: &BoundedWindowGaps) -> Option<String> {
    let mut parts = Vec::new();
    if gaps.in_scope_historical > 0 {
        parts.push(format!(
            "{} in-scope historical fill(s) are unmapped",
            gaps.in_scope_historical,
        ));
    }

    if gaps.unowned_maker_trades > 0 {
        parts.push(format!(
            "{} confirmed maker trade(s) hold no owned maker order",
            gaps.unowned_maker_trades,
        ));
    }

    if gaps.untimestamped_trades > 0 {
        parts.push(format!(
            "{} confirmed trade(s) have no event time",
            gaps.untimestamped_trades,
        ));
    }

    if gaps.missing_open_order_history > 0 {
        parts.push(format!(
            "{} open order(s) have matched quantity without confirmed fill history",
            gaps.missing_open_order_history,
        ));
    }

    if gaps.failed_history_markets > 0 {
        parts.push(format!(
            "{} older market history read(s) failed",
            gaps.failed_history_markets
        ));
    }

    if !gaps.unbacked_order_ids.is_empty() {
        let shown = gaps.unbacked_order_ids.len().min(UNBACKED_ORDER_SAMPLE);
        let sample = gaps.unbacked_order_ids[..shown]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let extra = gaps.unbacked_order_ids.len() - shown;
        let more = if extra > 0 {
            format!(" and {extra} more")
        } else {
            String::new()
        };

        parts.push(format!(
            "{} venue order(s) have no eligible order report or in-scope cached order ({sample}{more})",
            gaps.unbacked_order_ids.len(),
        ));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

fn bounded_incompleteness_warning(venue: Venue, reason: &str) -> String {
    format!("Bounded reconciliation incomplete for {venue}: {reason}")
}

// The CLOB lists only open orders, and reconciliation drops fills that have no order evidence
fn build_closed_order_reports(
    fill_reports: &[FillReport],
    order_reports: &[OrderStatusReport],
    position_reports: &[PositionStatusReport],
    aligned_instrument_ids: &AHashSet<InstrumentId>,
    is_bounded: bool,
    cached_orders: &AHashMap<VenueOrderId, Vec<CachedOrderScope>>,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<OrderStatusReport>> {
    let open_order_ids: AHashSet<VenueOrderId> = order_reports
        .iter()
        .map(|report| report.venue_order_id)
        .collect();
    let position_instrument_ids: AHashSet<InstrumentId> = position_reports
        .iter()
        .map(|report| report.instrument_id)
        .collect();
    let mut fills_by_order: IndexMap<VenueOrderId, Vec<FillReport>> = IndexMap::new();

    for fill in fill_reports {
        if open_order_ids.contains(&fill.venue_order_id)
            || cached_orders.contains_key(&fill.venue_order_id)
        {
            continue;
        }

        // Reported positions take fills only when they explain the position, and unbounded
        // reconciliation builds positions from fills, which miss redemptions and merges.
        let is_reportable = if position_instrument_ids.contains(&fill.instrument_id) {
            aligned_instrument_ids.contains(&fill.instrument_id)
        } else {
            is_bounded
        };

        if !is_reportable {
            continue;
        }

        fills_by_order
            .entry(fill.venue_order_id)
            .or_default()
            .push(fill.clone());
    }

    fills_by_order
        .values()
        .map(|fills| build_closed_order_report(fills, ts_init))
        .collect()
}

fn build_closed_order_report(
    fills: &[FillReport],
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let first = fills.first().context("closed order holds no fills")?;
    anyhow::ensure!(
        fills
            .iter()
            .all(|fill| fill.instrument_id == first.instrument_id
                && fill.order_side == first.order_side),
        "confirmed fills of venue order {} disagree on instrument or side",
        first.venue_order_id,
    );

    let filled = sum_filled_quantity(fills);
    let filled_qty = Quantity::from_decimal_dp(filled, first.last_qty.precision)?;
    let ts_accepted = fills
        .iter()
        .map(|fill| fill.ts_event)
        .fold(first.ts_event, Ord::min);
    let ts_last = fills
        .iter()
        .map(|fill| fill.ts_event)
        .fold(first.ts_event, Ord::max);

    // Trades carry no limit price, time in force, or signed size, so the fills define the order
    let mut report = OrderStatusReport::new(
        first.account_id,
        first.instrument_id,
        None,
        first.venue_order_id,
        Some(first.order_side),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        filled_qty,
        filled_qty,
        ts_accepted,
        ts_last,
        ts_init,
        None,
    );

    report.avg_px = weighted_average_price(fills, filled);
    Ok(report)
}

// The Data API reports size and average cost to four decimal places, too coarse to match fills
fn align_position_reports_to_fills(
    position_reports: &mut [PositionStatusReport],
    fill_reports: &[FillReport],
    retained_trade_ids: &AHashMap<InstrumentId, AHashSet<TradeId>>,
) -> anyhow::Result<AHashSet<InstrumentId>> {
    let mut aligned_instrument_ids = AHashSet::new();

    for report in position_reports {
        let fills: Vec<&FillReport> = fill_reports
            .iter()
            .filter(|fill| fill.instrument_id == report.instrument_id)
            .collect();

        // Reconciliation keeps a retained position, so align only when these fills built it
        if retained_trade_ids
            .get(&report.instrument_id)
            .is_some_and(|trade_ids| {
                !trade_ids
                    .iter()
                    .all(|trade_id| fills.iter().any(|fill| fill.trade_id == *trade_id))
            })
        {
            continue;
        }

        let Some((qty, avg_px)) = long_position_from_fills(&fills) else {
            continue;
        };

        if (qty - report.quantity.as_decimal()).abs() >= dec!(0.0001) {
            continue;
        }

        let quantity = Quantity::from_decimal_dp(qty, report.quantity.precision)?;

        log::debug!(
            "Aligning position report {} from Data API size {} to confirmed fills {quantity}",
            report.instrument_id,
            report.quantity,
        );

        *report = PositionStatusReport::new(
            report.account_id,
            report.instrument_id,
            report.position_side,
            quantity,
            report.ts_last,
            report.ts_init,
            Some(report.report_id),
            report.venue_position_id,
            Some(avg_px),
        );

        aligned_instrument_ids.insert(report.instrument_id);
    }

    Ok(aligned_instrument_ids)
}

// Returns the quantity and average entry price when the fills build one long position from zero,
// or `None` when a sell empties or exceeds it, or a buy and a sell have overlapping match times.
fn long_position_from_fills(fills: &[&FillReport]) -> Option<(Decimal, Decimal)> {
    let mut sorted_fills = fills.to_vec();
    sorted_fills.sort_by_key(|fill| fill.ts_event);

    let mut latest_buy = None;
    let mut latest_sell = None;

    for fill in &sorted_fills {
        let span = match_time_span(fill.ts_event);

        let (latest_same, latest_opposite) = match fill.order_side {
            OrderSide::Buy => (&mut latest_buy, latest_sell),
            OrderSide::Sell => (&mut latest_sell, latest_buy),
        };

        if latest_opposite.is_some_and(|latest| latest >= *span.start()) {
            return None;
        }

        *latest_same = (*latest_same).max(Some(*span.end()));
    }

    let mut qty = Decimal::ZERO;
    let mut value = Decimal::ZERO;

    for fill in sorted_fills {
        let last_qty = fill.last_qty.as_decimal();
        match fill.order_side {
            OrderSide::Buy => {
                qty += last_qty;
                value += last_qty * fill.last_px.as_decimal();
            }
            OrderSide::Sell => {
                if last_qty >= qty {
                    return None;
                }

                value -= value * last_qty / qty;
                qty -= last_qty;
            }
        }
    }

    (qty > Decimal::ZERO).then(|| (qty, value / qty))
}

pub(crate) fn trades_params_for_scope(
    user_address: &str,
    instrument_id: Option<InstrumentId>,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> anyhow::Result<GetTradesParams> {
    let mut params = trades_params_for_window(start, end);

    // The venue fails wide reads without a wallet filter, but that filter drops trades from other
    // wallets that share the API key
    if let Some(instrument_id) = instrument_id {
        params.market = Some(extract_condition_id(&instrument_id)?);
    } else {
        params.maker_address = Some(user_address.to_string());
    }

    Ok(params)
}

pub(crate) fn trades_params_for_window(
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> GetTradesParams {
    GetTradesParams {
        // CLOB `after` and `before` exclude the given Unix second
        after: start.map(|ts| unix_secs(ts).saturating_sub(1)),
        before: end.map(|ts| unix_secs(ts).saturating_add(1)),
        ..Default::default()
    }
}

fn unix_secs(timestamp: UnixNanos) -> u64 {
    timestamp.as_u64() / NANOSECONDS_IN_SECOND
}

pub(super) fn instrument_id_from_market_token(market: &str, token_id: &str) -> InstrumentId {
    InstrumentId::from(format!("{market}-{token_id}.POLYMARKET").as_str())
}

fn instrument_in_load_ids_scope(
    instrument_id: InstrumentId,
    load_ids: Option<&[InstrumentId]>,
) -> bool {
    match load_ids {
        Some(ids) if !ids.is_empty() => ids.iter().any(|configured_id| {
            polymarket_instrument_ids_equivalent(*configured_id, instrument_id)
        }),
        _ => true,
    }
}

pub(super) fn polymarket_instrument_ids_equivalent(
    left: InstrumentId,
    right: InstrumentId,
) -> bool {
    if left == right {
        return true;
    }

    if left.venue != right.venue {
        return false;
    }

    let Some((left_condition, left_token)) = left.symbol.as_str().rsplit_once('-') else {
        return false;
    };

    let Some((right_condition, right_token)) = right.symbol.as_str().rsplit_once('-') else {
        return false;
    };

    left_condition.eq_ignore_ascii_case(right_condition) && left_token == right_token
}

fn unmapped_in_scope_message(
    kind: &str,
    instrument_id: InstrumentId,
    detail: Option<&str>,
    load_ids: Option<&[InstrumentId]>,
) -> String {
    let hint = match load_ids {
        Some(ids)
            if ids.iter().any(|configured_id| {
                polymarket_instrument_ids_equivalent(*configured_id, instrument_id)
            }) =>
        {
            "this instrument is in instrument_config.load_ids but was not loaded"
        }
        _ => "set instrument_config.load_ids to the instruments this node should reconcile",
    };

    match detail {
        Some(detail) => {
            format!("unmapped in-scope {kind} instrument {instrument_id} ({detail}); {hint}")
        }
        None => format!("unmapped in-scope {kind} instrument {instrument_id}; {hint}"),
    }
}

pub(super) fn position_in_report_scope(
    position: &DataApiPosition,
    instrument_filter: Option<InstrumentId>,
    load_ids: Option<&[InstrumentId]>,
) -> bool {
    let instrument_id = instrument_id_from_market_token(&position.condition_id, &position.asset);
    let collection_load_ids = instrument_filter.is_none().then_some(load_ids).flatten();
    instrument_filter
        .is_none_or(|filter| polymarket_instrument_ids_equivalent(filter, instrument_id))
        && instrument_in_load_ids_scope(instrument_id, collection_load_ids)
        && !position_is_dust(position)
}

fn position_is_dust(position: &DataApiPosition) -> bool {
    let is_dust = position.size < DUST_POSITION_THRESHOLD;
    if is_dust && position.size > Decimal::ZERO {
        log::debug!(
            "Filtering dust position: {}-{}, size={}",
            position.condition_id,
            position.asset,
            position.size
        );
    }

    is_dust
}

fn trade_in_lookback_window(
    ts_event: Option<UnixNanos>,
    lookback_start: Option<UnixNanos>,
    in_load_ids_scope: bool,
    trade_id: &str,
    discards: &mut FillBuildDiscards,
) -> bool {
    let Some(cutoff) = lookback_start else {
        return true;
    };

    match ts_event {
        Some(ts_event) => *match_time_span(ts_event).end() >= cutoff,
        None => {
            if in_load_ids_scope {
                discards.untimestamped_trades += 1;
            } else {
                log::debug!(
                    "Dropping out-of-scope historical trade {trade_id} with unparsable match_time"
                );
            }

            false
        }
    }
}

// Keeps untimestamped trades for the untimestamped-trade accounting downstream
fn trade_matched_by(trade: &PolymarketTradeReport, end: UnixNanos) -> bool {
    parse_trade_match_time(trade).is_none_or(|ts_event| *match_time_span(ts_event).start() <= end)
}

fn classify_unmapped_historical(
    discards: &mut FillBuildDiscards,
    load_ids: Option<&[InstrumentId]>,
    market: &str,
    token_id: &str,
) {
    let instrument_id = instrument_id_from_market_token(market, token_id);
    discards.unmapped_instruments += 1;
    if instrument_in_load_ids_scope(instrument_id, load_ids) {
        discards.in_scope_historical += 1;
        log::warn!("Unmapped in-scope historical instrument {instrument_id}");
        return;
    }

    log::debug!("Dropping out-of-scope unmapped historical instrument {instrument_id}");
}

fn cap_order_reports_to_confirmed_fills<'a>(
    order_reports: &mut Vec<OrderStatusReport>,
    fill_reports: &[FillReport],
    settlement: &SettlementRegistry,
    orders: impl IntoIterator<Item = &'a OrderAny>,
    is_bounded: bool,
) -> anyhow::Result<usize> {
    let orders: Vec<_> = orders.into_iter().collect();
    let confirmed_by_order =
        settlement.report_filled_quantities(fill_reports, orders.iter().copied())?;
    let mut current_orders: AHashMap<_, _> = orders
        .into_iter()
        .filter_map(|order| order.venue_order_id().map(|id| (id, order)))
        .collect();
    let mut missing_open_order_history = 0;

    for report in order_reports.iter_mut() {
        if is_bounded && report.order_status.is_open() {
            anyhow::ensure!(
                confirmed_by_order
                    .get(&report.venue_order_id)
                    .is_none_or(|qty| *qty <= report.filled_qty.as_decimal()),
                "open order {} has confirmed fills exceeding matched quantity",
                report.venue_order_id,
            );
            missing_open_order_history += usize::from(missing_open_order_fill_quantity(
                report,
                &confirmed_by_order,
            ));
        }

        let zero = Quantity::zero(report.quantity.precision);

        let cached_order = current_orders
            .remove(&report.venue_order_id)
            .filter(|order| {
                order.account_id() == Some(report.account_id) && order.venue_order_ids().len() > 1
            });

        let filled_before = cached_order.map_or(Ok(zero), |order| {
            apply_logical_order_quantity(report, order)
        })?;

        let non_reopened_voided =
            cached_order.map_or(zero, |order| order.non_reopened_voided_qty());
        cap_order_report_filled_qty(
            report,
            filled_before,
            confirmed_by_order
                .get(&report.venue_order_id)
                .map(|filled| filled_before.as_decimal() + filled),
            non_reopened_voided,
        );
    }

    append_cached_buy_overfills(
        order_reports,
        fill_reports,
        current_orders,
        &confirmed_by_order,
    )?;
    Ok(missing_open_order_history)
}

// The CLOB omits closed orders. Pair each overfill with its cached order so the manager
// can raise the quantity and check position coverage on the original fills
fn append_cached_buy_overfills(
    reports: &mut Vec<OrderStatusReport>,
    fills: &[FillReport],
    mut orders: AHashMap<VenueOrderId, &OrderAny>,
    confirmed: &AHashMap<VenueOrderId, Decimal>,
) -> anyhow::Result<()> {
    // The confirmed total covers the whole venue leg. Every fill must match that leg
    for fill in fills {
        let id = fill.venue_order_id;
        let Some(order) = orders.get(&id) else {
            continue;
        };

        if !order.is_open()
            || order.is_quote_quantity()
            || !order.is_buy()
            || fill.order_side != OrderSide::Buy
            || order.account_id() != Some(fill.account_id)
            || order.instrument_id() != fill.instrument_id
            || fill
                .client_order_id
                .is_some_and(|client| client != order.client_order_id())
        {
            orders.remove(&id);
        }
    }

    for fill in fills {
        let id = fill.venue_order_id;
        let (Some(order), Some(quantity)) = (orders.remove(&id), confirmed.get(&id)) else {
            continue;
        };

        let (filled_before, _) =
            venue_leg_filled_before_and_quantity(order, id, fill.last_qty.precision)?;
        let filled = filled_before.as_decimal() + quantity;
        let voided = order.non_reopened_voided_qty();

        if filled <= order.filled_qty().as_decimal()
            || filled + voided.as_decimal() <= order.quantity().as_decimal()
        {
            continue;
        }

        let mut report = order
            .to_order_status_report(None)
            .context("missing cached order identity")?;
        report.order_status = OrderStatus::Filled;
        report.filled_qty = Quantity::from_decimal(filled)?;
        report.avg_px = None;
        report.ts_init = fill.ts_init;
        normalize_terminal_order_report_quantity(&mut report, voided);

        if report.quantity > order.quantity() {
            reports.push(report);
        }
    }

    Ok(())
}

pub(crate) fn apply_logical_order_quantity(
    report: &mut OrderStatusReport,
    order: &OrderAny,
) -> anyhow::Result<Quantity> {
    let (filled_before, leg_quantity) = venue_leg_filled_before_and_quantity(
        order,
        report.venue_order_id,
        report.quantity.precision,
    )?;
    anyhow::ensure!(
        venue_qty_matches(
            report.order_side == Some(OrderSide::Buy),
            report.quantity.as_decimal(),
            report.filled_qty.as_decimal(),
            leg_quantity.as_decimal(),
        ),
        "provider venue-leg quantity {} does not match expected quantity {leg_quantity}",
        report.quantity,
    );
    report.client_order_id = Some(order.client_order_id());
    report.quantity = order.quantity();
    report.filled_qty = filled_before
        .checked_add(report.filled_qty)
        .context("logical filled quantity overflow")?;

    if report.order_status == OrderStatus::Accepted && !filled_before.is_zero() {
        report.order_status = OrderStatus::PartiallyFilled;
    }

    Ok(filled_before)
}

pub(crate) fn confirmed_filled_quantities(
    fill_reports: &[FillReport],
) -> AHashMap<VenueOrderId, Decimal> {
    let mut confirmed_by_order = AHashMap::new();
    for fill in fill_reports {
        *confirmed_by_order.entry(fill.venue_order_id).or_default() += fill.last_qty.as_decimal();
    }

    confirmed_by_order
}

pub(crate) fn cap_order_report_filled_qty(
    report: &mut OrderStatusReport,
    local_filled: Quantity,
    confirmed_filled: Option<Decimal>,
    non_reopened_voided: Quantity,
) {
    // A whole-share order can have fractional confirmed fills.
    let confirmed_filled = confirmed_filled
        .and_then(|qty| Quantity::from_decimal(qty).ok())
        .unwrap_or_else(|| Quantity::zero(report.quantity.precision));

    let capped = report.filled_qty.min(local_filled.max(confirmed_filled));
    report.filled_qty = capped;
    if report.order_status == OrderStatus::PartiallyFilled && capped.is_zero() {
        report.order_status = OrderStatus::Accepted;
    }

    normalize_terminal_order_report_quantity(report, non_reopened_voided);
}

pub(crate) fn normalize_terminal_order_report_quantity(
    report: &mut OrderStatusReport,
    non_reopened_voided: Quantity,
) {
    if report.order_status != OrderStatus::Filled
        || report.filled_qty.is_zero()
        || report.filled_qty == report.quantity
    {
        return;
    }

    // The report quantity includes the order's non-reopened voided quantity, which cannot fill
    let Some(filled_and_voided) = report.filled_qty.checked_add(non_reopened_voided) else {
        return;
    };

    if filled_and_voided > report.quantity {
        // A BUY is bounded by its pUSD spend, so it can fill more shares than it signed
        if report.order_side == Some(OrderSide::Buy) {
            log::debug!(
                "Raising terminal BUY order report {} quantity from {} to {} for venue fills {}",
                report.venue_order_id,
                report.quantity,
                filled_and_voided,
                report.filled_qty,
            );
            set_terminal_quantity(report, filled_and_voided);
        }

        return;
    }

    let leaves = report.quantity.as_decimal() - filled_and_voided.as_decimal();
    if leaves > Decimal::ZERO && leaves < DUST_SNAP_THRESHOLD_DEC {
        log::debug!(
            "Normalizing terminal order report {} quantity from {} to confirmed fills {}",
            report.venue_order_id,
            report.quantity,
            report.filled_qty,
        );
        set_terminal_quantity(report, report.filled_qty);
    }
}

// The correction occurs at recovery. Dating it at the match would let a later signing
// update mask it during reconciliation. The FillReport keeps the venue match time
fn set_terminal_quantity(report: &mut OrderStatusReport, quantity: Quantity) {
    report.quantity = quantity;
    report.ts_last = report.ts_last.max(report.ts_init);
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use nautilus_core::Params;
    use nautilus_model::{
        data::InstrumentClose,
        enums::{LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, TimeInForce},
        events::order::spec::OrderFilledSpec,
        identifiers::{PositionId, TradeId},
        position::Position,
        types::{Money, Price},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    const TEST_CONDITION_ID: &str =
        "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917";
    const TEST_TOKEN_ID: &str =
        "71321045679252212594626385532706912750332728571942532289631379312455583992563";
    const TEST_USER_ADDRESS: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";
    const TEST_API_KEY: &str = "00000000-0000-0000-0000-000000000001";

    fn test_instrument() -> InstrumentAny {
        let def = crate::http::parse::PolymarketInstrumentDef {
            symbol: Ustr::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}").as_str()),
            token_id: Ustr::from(TEST_TOKEN_ID),
            condition_id: Ustr::from(TEST_CONDITION_ID),
            market_id: "test-market".to_string(),
            event_id: None,
            gamma_market: String::new(),
            gamma_event: None,
            question_id: None,
            outcome: crate::common::enums::PolymarketOutcome::yes(),
            question: "Test market?".to_string(),
            description: None,
            price_precision: 3,
            tick_size: Decimal::new(1, 3),
            min_size: None,
            start_date: None,
            event_start_time: None,
            end_date: None,
            active: true,
            closed: false,
            market_slug: None,
            neg_risk: None,
            resolution_source: None,
            crypto_market_config: None,
            fee_schedule: None,
            game_id: None,
            market_version: "v1".into(),
        };

        crate::http::parse::create_instrument_from_def(&def, UnixNanos::from(1))
            .expect("valid test instrument")
    }

    fn test_instruments() -> AtomicMap<Ustr, Arc<InstrumentAny>> {
        let instruments = AtomicMap::new();
        instruments.insert(Ustr::from(TEST_TOKEN_ID), Arc::new(test_instrument()));
        instruments
    }

    fn test_fill_context() -> FillContext<'static> {
        FillContext {
            signer_type: PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: TEST_USER_ADDRESS,
            api_key: TEST_API_KEY,
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: Arc::new(SettlementRegistry::new(AccountId::from("POLY-001"))),
        }
    }

    fn confirmed_taker_trade() -> PolymarketTradeReport {
        serde_json::from_str(include_str!("../../test_data/http_trade_report.json"))
            .expect("valid trade fixture")
    }

    #[rstest]
    #[case(None)]
    #[case(Some("unknown"))]
    fn test_cached_protocol_refuses_execution_evidence(#[case] version: Option<&str>) {
        let InstrumentAny::BinaryOption(mut binary) = test_instrument() else {
            unreachable!()
        };

        let mut info = IndexMap::clone(binary.info.as_ref().unwrap());
        info.insert(MARKET_VERSION_KEY.into(), serde_json::json!(version));
        // Explicit invalid metadata must not be rescued by a valid saved response.
        info.insert(
            "gamma_market".into(),
            serde_json::json!(
                serde_json::json!({
                    "conditionId": TEST_CONDITION_ID,
                    "version": "v1",
                })
                .to_string()
            ),
        );
        binary.info = Some(Params::new(info));
        let instrument = InstrumentAny::BinaryOption(binary);
        let error =
            validate_instrument_binding(&instrument, TEST_CONDITION_ID, PolymarketOutcome::up())
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Unsupported Polymarket data protocol")
        );
        let instruments = AtomicMap::new();
        instruments.insert(Ustr::from(TEST_TOKEN_ID), Arc::new(instrument));
        let ctx = test_fill_context();
        let trade = confirmed_taker_trade();
        let result = build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1),
            None,
            None,
        );
        assert!(result.is_err());
    }

    #[rstest]
    #[case::v1("v1", true, true)]
    #[case::v2("v2", true, true)]
    #[case::unknown("v3", true, false)]
    #[case::different_condition("v1", false, false)]
    fn test_legacy_gamma_protocol_preserves_fill_reconciliation(
        #[case] version: &str,
        #[case] matching_condition: bool,
        #[case] supported: bool,
    ) {
        let InstrumentAny::BinaryOption(mut binary) = test_instrument() else {
            unreachable!()
        };

        let mut info = IndexMap::clone(binary.info.as_ref().unwrap());
        info.shift_remove(MARKET_VERSION_KEY);
        let saved = serde_json::json!({
            "conditionId": if matching_condition { TEST_CONDITION_ID } else { "other" },
            "version": version,
        });
        info.insert("gamma_market".into(), serde_json::json!(saved.to_string()));
        binary.info = Some(Params::new(info));
        let instrument = InstrumentAny::BinaryOption(binary);
        let original = serde_json::to_value(&instrument).unwrap();
        assert_eq!(execution_protocol_supported(&instrument), supported);
        let instruments = AtomicMap::new();
        instruments.insert(Ustr::from(TEST_TOKEN_ID), Arc::new(instrument.clone()));
        let ctx = test_fill_context();
        let trade = confirmed_taker_trade();
        let result = build_fill_reports_from_trades(
            std::slice::from_ref(&trade),
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1),
            None,
            None,
        );

        if supported {
            let (reports, _) = result.unwrap();
            let (mut expected, _) = build_fill_reports_from_trades(
                &[trade],
                &ctx,
                &test_instruments(),
                FillReportScope::new(None, None),
                UnixNanos::from(1),
                None,
                None,
            )
            .unwrap();
            assert!(!reports.is_empty());
            assert_eq!(reports.len(), expected.len());

            // Report IDs are generated independently; all economic and routing fields must match.
            for (actual, baseline) in reports.iter().zip(&mut expected) {
                baseline.report_id = actual.report_id;
            }

            assert_eq!(
                serde_json::to_value(reports).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        } else {
            assert!(result.is_err());
        }

        assert_eq!(serde_json::to_value(&instrument).unwrap(), original);
    }

    #[rstest]
    #[case::malformed(None)]
    #[case::missing_version(Some(serde_json::json!({"conditionId": TEST_CONDITION_ID})))]
    #[case::null_version(Some(serde_json::json!({"conditionId": TEST_CONDITION_ID, "version": null})))]
    fn test_legacy_gamma_protocol_rejects_unusable_evidence(
        #[case] saved: Option<serde_json::Value>,
    ) {
        let raw = saved.map_or_else(|| "{".to_string(), |value| value.to_string());

        let InstrumentAny::BinaryOption(mut binary) = test_instrument() else {
            unreachable!()
        };

        let mut info = IndexMap::clone(binary.info.as_ref().unwrap());
        info.shift_remove(MARKET_VERSION_KEY);
        info.insert("gamma_market".into(), serde_json::json!(raw));
        binary.info = Some(Params::new(info));
        assert!(validate_cached_execution_market(&InstrumentAny::BinaryOption(binary)).is_err());
    }

    #[rstest]
    #[case::collection(false)]
    #[case::target(true)]
    fn test_fill_reports_reject_rest_failed_tombstone(#[case] targeted: bool) {
        let ctx = test_fill_context();
        let instruments = test_instruments();
        let trade = confirmed_taker_trade();
        let venue_order_id = VenueOrderId::from(trade.taker_order_id.as_str());

        let admission_ctx = AdmissionContext {
            signer_type: ctx.signer_type,
            user_address: ctx.user_address,
            api_key: ctx.api_key,
            pusd: ctx.pusd,
            instruments: &instruments,
            fee_bases: Some(ctx.settlement.as_ref()),
        };

        let mut admitted = admit_trade_legs(
            TradeEvidence::Rest(&trade),
            &admission_ctx,
            &[venue_order_id.as_str()],
        )
        .unwrap();
        admitted.status = PolymarketTradeStatus::Failed;
        assert!(ctx.settlement.admit_rest_result(&admitted).is_empty());

        let result = build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, targeted.then_some(venue_order_id)),
            UnixNanos::from(1),
            None,
            None,
        );

        assert!(result.unwrap_err().to_string().contains("settled FAILED"));
        assert_eq!(
            super::super::settlement::registry::tests::settlement_state(
                &ctx.settlement,
                &admitted.venue_trade_id,
            ),
            Some(super::super::settlement::state::SettlementState::RestFailed),
        );
        assert_eq!(
            super::super::settlement::registry::tests::leg_application(
                &ctx.settlement,
                &admitted.legs[0].trade_id,
            ),
            Some(super::super::settlement::state::LegApplication::Absent),
        );
        assert_eq!(ctx.settlement.record_count(), 1);
        ctx.settlement.ensure_resolved(None, "fills").unwrap();
    }

    #[rstest]
    #[case::collection(false)]
    #[case::target(true)]
    fn order_status_quantity_omits_confirmed_fill_awaiting_application(#[case] targeted: bool) {
        let ctx = test_fill_context();
        let instruments = test_instruments();
        let trade = confirmed_taker_trade();
        let venue_order_id = VenueOrderId::from(trade.taker_order_id.as_str());

        let admission_ctx = AdmissionContext {
            signer_type: ctx.signer_type,
            user_address: ctx.user_address,
            api_key: ctx.api_key,
            pusd: ctx.pusd,
            instruments: &instruments,
            fee_bases: Some(ctx.settlement.as_ref()),
        };

        let mut admitted = admit_trade_legs(
            TradeEvidence::Rest(&trade),
            &admission_ctx,
            &[venue_order_id.as_str()],
        )
        .unwrap();

        ctx.settlement.mark_live();
        ctx.settlement.begin_session();
        ctx.settlement.note_order_submitted(venue_order_id);
        admitted.status = PolymarketTradeStatus::Matched;
        ctx.settlement.admit_stream_trade(&admitted);
        ctx.settlement.note_leg_enqueued(&admitted.legs[0].trade_id);
        admitted.status = PolymarketTradeStatus::Confirmed;
        ctx.settlement.admit_rest_result(&admitted);

        let scope = FillReportScope::new(None, targeted.then_some(venue_order_id));
        let unresolved = build_fill_reports_from_trades(
            std::slice::from_ref(&trade),
            &ctx,
            &instruments,
            scope,
            UnixNanos::from(1),
            None,
            None,
        );
        let order_status_trades =
            without_order_status_pending_trades(&ctx.settlement, vec![trade.clone()]);
        let order_status = build_fill_reports_from_trades(
            &order_status_trades,
            &ctx,
            &instruments,
            scope,
            UnixNanos::from(1),
            None,
            None,
        )
        .expect("pending application must not fail the order-status quantity lookup");

        assert_eq!(
            super::super::settlement::registry::tests::leg_application(
                &ctx.settlement,
                &admitted.legs[0].trade_id,
            ),
            Some(super::super::settlement::state::LegApplication::FillPending),
        );
        assert_eq!(
            super::super::settlement::registry::tests::settlement_state(
                &ctx.settlement,
                &admitted.venue_trade_id,
            ),
            Some(super::super::settlement::state::SettlementState::RestConfirmed),
        );
        assert!(
            unresolved
                .unwrap_err()
                .to_string()
                .contains("unresolved settlement evidence")
        );
        assert!(order_status_trades.is_empty());
        assert!(order_status.0.is_empty());
        assert!(order_status_trades_await_application(
            &ctx.settlement,
            std::slice::from_ref(&trade),
            &venue_order_id,
        ));
        let mut other_order = trade.clone();
        other_order.taker_order_id = "0xother".to_string();
        for maker in &mut other_order.maker_orders {
            maker.order_id = "0xother-maker".to_string();
        }

        assert!(!order_status_trades_await_application(
            &ctx.settlement,
            std::slice::from_ref(&other_order),
            &venue_order_id,
        ));
        assert_eq!(
            order_status_recovery_status(OrderStatus::Filled, false, true),
            OrderStatus::Filled
        );
        assert_eq!(
            order_status_recovery_status(OrderStatus::Filled, false, false),
            OrderStatus::PartiallyFilled
        );
        assert!(
            ctx.settlement
                .ensure_order_status_available(None, "order status reports")
                .is_ok()
        );
        assert!(
            ctx.settlement
                .ensure_resolved(None, "fill reports")
                .is_err()
        );

        super::super::settlement::registry::tests::force_trade_fault(
            &ctx.settlement,
            &admitted.venue_trade_id,
            "core declined the fill",
        );
        let faulted = without_order_status_pending_trades(&ctx.settlement, vec![trade]);
        assert_eq!(faulted.len(), 1);
        assert!(
            ctx.settlement
                .ensure_order_status_available(None, "order status reports")
                .is_err()
        );
    }

    fn instrument_with_fee_schedule(rate: Decimal) -> InstrumentAny {
        let InstrumentAny::BinaryOption(mut binary) = test_instrument() else {
            panic!("expected binary option test instrument");
        };

        let mut info = binary.info.as_deref().cloned().unwrap_or_default();
        info.insert(
            "fee_schedule".into(),
            serde_json::json!({
                "exponent": "1",
                "rate": rate.to_string(),
                "takerOnly": true,
                "rebateRate": "0",
            }),
        );
        binary.info = Some(Params::new(info));
        InstrumentAny::BinaryOption(binary)
    }

    #[rstest]
    #[case::collection(false)]
    #[case::target(true)]
    fn test_fill_reports_use_retained_basis_after_schedule_refresh(#[case] targeted: bool) {
        let ctx = test_fill_context();
        let instruments = AtomicMap::new();
        instruments.insert(
            Ustr::from(TEST_TOKEN_ID),
            Arc::new(instrument_with_fee_schedule(dec!(0.01))),
        );
        let trade = confirmed_taker_trade();
        let venue_order_id = VenueOrderId::from(trade.taker_order_id.as_str());

        let admission_ctx = AdmissionContext {
            signer_type: ctx.signer_type,
            user_address: ctx.user_address,
            api_key: ctx.api_key,
            pusd: ctx.pusd,
            instruments: &instruments,
            fee_bases: Some(ctx.settlement.as_ref()),
        };

        let admitted = admit_trade_legs(
            TradeEvidence::Rest(&trade),
            &admission_ctx,
            &[venue_order_id.as_str()],
        )
        .unwrap();
        assert_eq!(admitted.legs[0].commission.as_decimal(), dec!(0.0625));
        let _ = ctx.settlement.admit_rest_result(&admitted);

        instruments.insert(
            Ustr::from(TEST_TOKEN_ID),
            Arc::new(instrument_with_fee_schedule(dec!(0.02))),
        );

        let (reports, _) = build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, targeted.then_some(venue_order_id)),
            UnixNanos::from(1),
            None,
            None,
        )
        .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].commission.as_decimal(), dec!(0.0625));
        assert!(
            super::super::settlement::registry::tests::trade_hard_fault(
                &ctx.settlement,
                &admitted.venue_trade_id
            )
            .is_none()
        );
        ctx.settlement.ensure_resolved(None, "fills").unwrap();
    }

    fn open_order() -> PolymarketOpenOrder {
        serde_json::from_str(include_str!("../../test_data/http_open_order.json"))
            .expect("valid open-order fixture")
    }

    #[rstest]
    #[case::cutoff_second(0, 1)]
    #[case::after_cutoff_second(1, 0)]
    fn test_collect_older_open_order_fills_cutoff_second(
        #[case] seconds_after_cutoff: u64,
        #[case] expected_fills: usize,
    ) {
        let ctx = test_fill_context();
        let instruments = test_instruments();
        let order = open_order();
        let mut trade = confirmed_taker_trade();
        let ts_event = parse_trade_match_time(&trade).unwrap();
        let cutoff = unix_secs(ts_event);
        trade.match_time = (cutoff + seconds_after_cutoff).to_string();
        let (reports, filtered) =
            build_order_reports_from_orders(&[order], &instruments, &ctx, None, ts_event, None)
                .unwrap();
        assert_eq!(filtered, 0);
        let mut fills = CollectedFillReports::default();

        let untimestamped = collect_older_open_order_fills(
            &[trade],
            reports.iter().collect(),
            &ctx.admission_context(&instruments),
            &ctx.settlement,
            cutoff,
            ts_event,
            &mut fills,
        )
        .unwrap();

        assert_eq!(fills.reports.len(), expected_fills);
        assert_eq!(untimestamped, 0);

        if let Some(fill) = fills.reports.first() {
            assert_eq!(fill.venue_order_id, reports[0].venue_order_id);
            assert_eq!(fill.trade_id, TradeId::from("trade-0xabcdef1234"));
            assert_eq!(fill.last_qty, Quantity::from("25.000000"));
            assert_eq!(fill.ts_event, ts_event);
        }
    }

    #[rstest]
    #[case::partial("0.200000", "valid", None)]
    #[case::minimum_fill("0.000001", "valid", None)]
    #[case::unrepresentable_fill("0.0000001", "valid", Some("cannot be represented exactly"))]
    #[case::missing_instrument("0.200000", "missing", Some("has no loaded Polymarket instrument"))]
    #[case::wrong_instrument("0.200000", "mismatched", Some("not requested instrument"))]
    fn test_target_report_preserves_fractional_fills_of_integer_orders(
        #[case] filled_quantity: &str,
        #[case] instrument_state: &str,
        #[case] expected_error: Option<&str>,
    ) {
        use nautilus_model::orders::{builder::OrderTestBuilder, stubs::TestOrderEventStubs};

        let instrument = test_instrument();

        let instruments = if instrument_state == "missing" {
            AtomicMap::default()
        } else {
            test_instruments()
        };

        let ctx = test_fill_context();
        let venue_order_id = VenueOrderId::from("V-PARTIAL");
        let filled_quantity = Quantity::from(filled_quantity);
        let mut cached = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("0.500"))
            .quantity(Quantity::from("5"))
            .build();
        cached
            .apply(TestOrderEventStubs::submitted(&cached, ctx.account_id))
            .unwrap();
        cached
            .apply(TestOrderEventStubs::accepted(
                &cached,
                ctx.account_id,
                venue_order_id,
            ))
            .unwrap();
        let fill = TestOrderEventStubs::filled(
            &cached,
            &instrument,
            None,
            None,
            Some(Price::from("0.500")),
            Some(filled_quantity),
            None,
            None,
            None,
            Some(ctx.account_id),
        );
        cached.apply(fill).unwrap();
        assert_eq!(cached.quantity().precision, 0);
        let before = serde_json::to_value(&cached).unwrap();
        let mut provider = open_order();
        provider.id = venue_order_id.to_string();
        provider.market = Ustr::from(TEST_CONDITION_ID);
        provider.asset_id = Ustr::from(TEST_TOKEN_ID);
        provider.outcome = crate::common::enums::PolymarketOutcome::yes();
        provider.maker_address = TEST_USER_ADDRESS.to_string();
        provider.owner = TEST_API_KEY.to_string();
        provider.side = PolymarketOrderSide::Buy;
        provider.status = crate::common::enums::PolymarketOrderStatus::Live;
        provider.order_type = crate::common::enums::PolymarketOrderType::GTC;
        provider.expiration = Some("0".to_string());
        provider.original_size = dec!(5);
        provider.price = dec!(0.5);
        provider.size_matched = filled_quantity.as_decimal();

        let result = build_target_order_report(
            &provider,
            &instruments,
            &ctx,
            TargetOrderReportScope::new(
                if instrument_state == "mismatched" {
                    InstrumentId::from("OTHER.POLYMARKET")
                } else {
                    instrument.id()
                },
                venue_order_id,
                Some(cached.client_order_id()),
                Some(&cached),
                None,
            ),
            UnixNanos::from(123_000_000_000_u64),
        );

        if let Some(expected_error) = expected_error {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expected_error), "unexpected error: {error}");
        } else {
            let report = result.unwrap();
            assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
            assert_eq!(report.quantity, Quantity::from("5"));
            assert_eq!(report.filled_qty, filled_quantity);
        }

        assert_eq!(serde_json::to_value(&cached).unwrap(), before);
    }

    fn data_api_positions() -> Vec<DataApiPosition> {
        let page: crate::http::models::DataApiPage<DataApiPosition> = serde_json::from_str(
            include_str!("../../test_data/data_api_positions_response.json"),
        )
        .expect("valid Data API position fixture");
        page.data
    }

    #[rstest]
    fn test_position_report_preserves_decimal_ingress() {
        let position: DataApiPosition = serde_json::from_str(include_str!(
            "../../test_data/decimal_precision_position.json"
        ))
        .unwrap();
        let ts = UnixNanos::from(123_456_789_u64);
        let account_id = AccountId::from("POLYMARKET-001");
        let report =
            build_position_report_from_reportable_position(&position, account_id, ts).unwrap();
        assert_eq!(report.account_id, account_id);
        assert_eq!(
            report.instrument_id,
            instrument_id_from_market_token("0xprecision", "precision-asset")
        );
        assert_eq!(report.position_side, PositionSide::Long);
        assert_eq!(
            report.quantity.as_decimal(),
            Decimal::from_str_exact("12345678901.123456").unwrap()
        );
        assert_eq!(report.quantity.precision, USDC_DECIMALS as u8);
        assert_eq!(
            report.avg_px_open,
            Some(Decimal::from_str_exact("0.1234567890123456789012345678").unwrap())
        );
        assert_eq!(report.ts_last, ts);
        assert_eq!(report.ts_init, ts);
    }

    #[rstest]
    #[case(0, Decimal::new(55, 2))]
    #[case(2, Decimal::new(3, 1))]
    fn test_build_position_report_carries_values(
        #[case] position_index: usize,
        #[case] expected_avg_price: Decimal,
    ) {
        let positions = data_api_positions();
        let report = build_position_report_from_reportable_position(
            &positions[position_index],
            AccountId::from("POLYMARKET-001"),
            UnixNanos::from(1_000_000_000_u64),
        )
        .expect("fixture position is reportable");

        assert!(report.is_long());
        assert_eq!(report.avg_px_open, Some(expected_avg_price));
        assert_eq!(report.avg_px_open_precision, Some(4));
        assert_eq!(report.quantity.precision, USDC_DECIMALS as u8);
    }

    #[rstest]
    fn test_build_position_report_handles_missing_avg_price() {
        let mut position = data_api_positions().remove(0);
        position.avg_price = None;

        let report = build_position_report_from_reportable_position(
            &position,
            AccountId::from("POLYMARKET-001"),
            UnixNanos::from(1_000_000_000_u64),
        )
        .expect("fixture position is reportable");

        assert_eq!(report.avg_px_open, None);
    }

    fn data_api_position(token_id: &str, redeemable: bool) -> DataApiPosition {
        DataApiPosition {
            asset: token_id.to_string(),
            condition_id: TEST_CONDITION_ID.to_string(),
            size: dec!(10),
            avg_price: Some(dec!(0.4)),
            redeemable,
        }
    }

    fn resolved_balance_scope(
        settled: Option<InstrumentId>,
        open: Option<InstrumentId>,
    ) -> ResolvedBalanceScope {
        ResolvedBalanceScope {
            settled_instrument_ids: settled.into_iter().collect(),
            open_instrument_ids: open.into_iter().collect(),
        }
    }

    #[rstest]
    #[case::unresolved(false, false, false, true)]
    #[case::settled(false, true, false, false)]
    #[case::redeemable(true, false, false, false)]
    #[case::redeemable_open_position(true, false, true, true)]
    #[case::settled_open_position(true, true, true, false)]
    fn test_position_reports_drop_resolved_balances(
        #[case] redeemable: bool,
        #[case] settled: bool,
        #[case] open: bool,
        #[case] expected_reported: bool,
    ) {
        let instrument_id = test_instrument().id();
        let position = data_api_position(TEST_TOKEN_ID, redeemable);
        let resolved_balances = resolved_balance_scope(
            settled.then_some(instrument_id),
            open.then_some(instrument_id),
        );

        let reports = build_reconciliation_position_reports(
            &[position],
            AccountId::from("POLY-001"),
            UnixNanos::from(1),
            &test_instruments(),
            None,
            None,
            &resolved_balances,
        )
        .unwrap();

        let reported_ids: Vec<_> = reports.iter().map(|report| report.instrument_id).collect();

        let expected_ids = if expected_reported {
            vec![instrument_id]
        } else {
            vec![]
        };

        assert_eq!(reported_ids, expected_ids);
    }

    #[rstest]
    #[case::settled(false, false, true)]
    #[case::open_position(true, true, false)]
    fn test_resolved_balance_scope_matches_condition_ids_ignoring_case(
        #[case] open: bool,
        #[case] redeemable: bool,
        #[case] expected_excluded: bool,
    ) {
        let instrument_id = test_instrument().id();
        let uppercase_id =
            instrument_id_from_market_token(&TEST_CONDITION_ID.to_uppercase(), TEST_TOKEN_ID);

        let resolved_balances = if open {
            resolved_balance_scope(None, Some(uppercase_id))
        } else {
            resolved_balance_scope(Some(uppercase_id), None)
        };

        let excluded = resolved_balances
            .excludes(&data_api_position(TEST_TOKEN_ID, redeemable), instrument_id);

        assert_eq!(excluded, expected_excluded);
    }

    #[rstest]
    #[case::settled(false, true, None)]
    #[case::redeemable(true, false, None)]
    #[case::unresolved(false, false, Some("unmapped in-scope position instrument"))]
    fn test_position_reports_drop_unloaded_resolved_balances(
        #[case] redeemable: bool,
        #[case] settled: bool,
        #[case] expected_error: Option<&str>,
    ) {
        let unloaded_token_id = "1234567890";
        let instrument_id = instrument_id_from_market_token(TEST_CONDITION_ID, unloaded_token_id);
        let position = data_api_position(unloaded_token_id, redeemable);
        let resolved_balances = resolved_balance_scope(settled.then_some(instrument_id), None);

        let result = build_reconciliation_position_reports(
            &[position],
            AccountId::from("POLY-001"),
            UnixNanos::from(1),
            &test_instruments(),
            None,
            None,
            &resolved_balances,
        );

        match expected_error {
            Some(expected) => {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(expected), "unexpected error: {error}");
            }
            None => assert!(result.unwrap().is_empty()),
        }
    }

    #[rstest]
    fn test_resolved_balance_scope_from_cache_collects_settlements_and_open_positions() {
        let instrument = test_instrument();
        let account_id = AccountId::from("POLY-001");
        let venue = instrument.id().venue;
        let settled_id = InstrumentId::from("SETTLED-TOKEN.POLYMARKET");

        let close = |instrument_id, close_type| {
            InstrumentClose::new(
                instrument_id,
                Price::from("1.000"),
                close_type,
                UnixNanos::from(1),
                UnixNanos::from(1),
            )
        };

        let position = |account_id: AccountId, position_id: &str| {
            let fill = OrderFilledSpec::builder()
                .instrument_id(instrument.id())
                .client_order_id(ClientOrderId::from(position_id))
                .account_id(account_id)
                .trade_id(TradeId::from(position_id))
                .last_qty(Quantity::from("10.000000"))
                .last_px(Price::from("0.400"))
                .currency(Currency::pUSD())
                .position_id(PositionId::from(position_id))
                .build();
            Position::new(&instrument, fill)
        };

        let mut cache = Cache::default();
        cache.add_instrument(instrument.clone()).unwrap();
        for instrument_close in [
            close(settled_id, InstrumentCloseType::ContractExpired),
            close(
                InstrumentId::from("SESSION-TOKEN.POLYMARKET"),
                InstrumentCloseType::EndOfSession,
            ),
            close(
                InstrumentId::from("OTHER-TOKEN.OTHER"),
                InstrumentCloseType::ContractExpired,
            ),
        ] {
            cache.add_instrument_close(instrument_close).unwrap();
        }

        for position in [
            position(account_id, "P-OWNED"),
            position(AccountId::from("POLY-002"), "P-FOREIGN"),
        ] {
            cache.add_position(&position, OmsType::Netting).unwrap();
        }

        let scope = ResolvedBalanceScope::from_cache(&cache, venue, account_id);

        assert_eq!(
            scope.settled_instrument_ids,
            AHashSet::from_iter([settled_id])
        );
        assert_eq!(
            scope.open_instrument_ids,
            AHashSet::from_iter([instrument.id()])
        );
    }

    #[rstest]
    fn foreign_confirmed_taker_trade_is_ignored() {
        let mut trade = confirmed_taker_trade();
        trade.maker_address = "0x1111111111111111111111111111111111111111".to_string();
        trade.owner = "foreign-api-key".to_string();

        let (reports, _) = build_fill_reports_from_trades(
            &[trade],
            &test_fill_context(),
            &test_instruments(),
            FillReportScope::new(None, None),
            UnixNanos::from(1),
            None,
            None,
        )
        .expect("foreign taker trade is outside local report scope");

        assert!(reports.is_empty());
    }

    #[rstest]
    #[case(PolymarketSignerType::Owner, 1)]
    #[case(PolymarketSignerType::Session, 0)]
    fn shared_wallet_foreign_session_trade_is_not_owned(
        #[case] signer_type: PolymarketSignerType,
        #[case] expected_reports: usize,
    ) {
        let mut trade = confirmed_taker_trade();
        trade.maker_address = TEST_USER_ADDRESS.to_string();
        trade.owner = "another-session-api-key".to_string();
        let mut ctx = test_fill_context();
        ctx.signer_type = signer_type;
        let (reports, _) = build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &test_instruments(),
            FillReportScope::new(None, None),
            UnixNanos::from(1),
            None,
            None,
        )
        .unwrap();
        assert_eq!(reports.len(), expected_reports);
    }

    #[rstest]
    fn confirmed_taker_trade_with_wrong_condition_fails_binding() {
        let mut trade = confirmed_taker_trade();
        trade.market =
            Ustr::from("0x1111111111111111111111111111111111111111111111111111111111111111");

        let error = build_fill_reports_from_trades(
            &[trade],
            &test_fill_context(),
            &test_instruments(),
            FillReportScope::new(None, None),
            UnixNanos::from(1),
            None,
            None,
        )
        .expect_err("owned trade with contradictory condition must fail");

        assert!(error.to_string().contains("condition"));
    }

    #[rstest]
    fn confirmed_taker_trade_with_wrong_outcome_fails_binding() {
        let mut trade = confirmed_taker_trade();
        trade.outcome = crate::common::enums::PolymarketOutcome::no();

        let error = build_fill_reports_from_trades(
            &[trade],
            &test_fill_context(),
            &test_instruments(),
            FillReportScope::new(None, None),
            UnixNanos::from(1),
            None,
            None,
        )
        .expect_err("owned trade with contradictory outcome must fail");

        assert!(error.to_string().contains("outcome"));
    }

    #[rstest]
    fn owned_maker_leg_with_wrong_outcome_fails_binding() {
        let mut trade = confirmed_taker_trade();
        trade.trader_side = PolymarketLiquiditySide::Maker;
        trade.maker_orders[0].owner = TEST_API_KEY.to_string();
        trade.maker_orders[0].outcome = crate::common::enums::PolymarketOutcome::no();

        let error = build_fill_reports_from_trades(
            &[trade],
            &test_fill_context(),
            &test_instruments(),
            FillReportScope::new(None, None),
            UnixNanos::from(1),
            None,
            None,
        )
        .expect_err("owned maker leg with contradictory outcome must fail");

        assert!(error.to_string().contains("outcome"));
    }

    #[rstest]
    fn owned_open_order_with_wrong_condition_fails_binding() {
        let mut order = open_order();
        order.market =
            Ustr::from("0x1111111111111111111111111111111111111111111111111111111111111111");

        let error = build_order_reports_from_orders(
            &[order],
            &test_instruments(),
            &test_fill_context(),
            None,
            UnixNanos::from(1),
            None,
        )
        .expect_err("owned open order with contradictory condition must fail");

        assert!(error.to_string().contains("condition"));
    }

    #[rstest]
    fn owned_open_order_with_wrong_outcome_fails_binding() {
        let mut order = open_order();
        order.outcome = crate::common::enums::PolymarketOutcome::no();

        let error = build_order_reports_from_orders(
            &[order],
            &test_instruments(),
            &test_fill_context(),
            None,
            UnixNanos::from(1),
            None,
        )
        .expect_err("owned open order with contradictory outcome must fail");

        assert!(error.to_string().contains("outcome"));
    }

    #[rstest]
    #[case("1.130000")]
    #[case("0.250000")]
    #[case("2.750001")]
    fn mass_status_preserves_fractional_fills_after_order_replay(#[case] matched: &str) {
        use nautilus_execution::reconciliation::generate_reconciliation_order_snapshot_events;
        use nautilus_model::{
            events::order::spec::OrderUpdatedSpec,
            orders::{
                builder::OrderTestBuilder,
                stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
            },
        };

        let instrument = test_instrument();
        let ctx = test_fill_context();
        let venue_id = VenueOrderId::from("V-1");
        let price = Price::from("0.50");
        let quantity = Quantity::from("39");
        let filled = Quantity::from(matched);
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(price)
            .quantity(quantity)
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, ctx.account_id))
            .unwrap();
        // The adapter can attach the signed venue ID before the venue acknowledges it.
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(order.client_order_id())
            .account_id(ctx.account_id)
            .venue_order_id(venue_id)
            .quantity(quantity)
            .price(price)
            .build();
        order.apply(OrderEventAny::Updated(updated)).unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                ctx.account_id,
                venue_id,
            ))
            .unwrap();
        let fill = OrderFilledTestBuilder::new(&order, &instrument)
            .last_px(price)
            .last_qty(filled)
            .liquidity_side(LiquiditySide::Maker)
            .build();
        order.apply(fill).unwrap();
        let restored =
            OrderAny::from_events(order.events().into_iter().cloned().collect()).unwrap();

        let row = PolymarketOpenOrder {
            id: venue_id.to_string(),
            market: Ustr::from(TEST_CONDITION_ID),
            asset_id: Ustr::from(TEST_TOKEN_ID),
            original_size: quantity.as_decimal(),
            price: price.as_decimal(),
            size_matched: matched.parse().unwrap(),
            ..unmapped_open_order()
        };

        let now = ctx.clock.get_time_ns();
        let (mut reports, _) =
            build_order_reports_from_orders(&[row], &test_instruments(), &ctx, None, now, None)
                .unwrap();
        assert_eq!(reports[0].filled_qty, filled);
        cap_order_reports_to_confirmed_fills(&mut reports, &[], &ctx.settlement, [&restored], true)
            .unwrap();
        let report = &reports[0];
        let events = generate_reconciliation_order_snapshot_events(
            &restored,
            report,
            Some(&instrument),
            now,
        );
        assert!(
            events.is_empty(),
            "filled_qty={}, events={events:?}",
            report.filled_qty
        );
        assert_eq!(report.filled_qty, filled);
    }

    #[rstest]
    #[case::buy(OrderSide::Buy, false, "V-1", false, true)]
    #[case::sell(OrderSide::Sell, false, "V-1", false, false)]
    #[case::quote_buy(OrderSide::Buy, true, "V-1", false, false)]
    #[case::different_venue_order(OrderSide::Buy, false, "V-2", false, false)]
    #[case::already_filled(OrderSide::Buy, false, "V-1", true, false)]
    fn startup_pairs_only_eligible_cached_buy_overfills(
        #[case] side: OrderSide,
        #[case] quote: bool,
        #[case] venue_id: &str,
        #[case] filled: bool,
        #[case] eligible: bool,
    ) {
        use nautilus_model::orders::{
            builder::OrderTestBuilder,
            stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
        };

        let instrument = test_instrument();
        let ctx = test_fill_context();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(side)
            .price(Price::from("0.50"))
            .quantity(Quantity::from("5.425420"))
            .quote_quantity(quote)
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, ctx.account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                ctx.account_id,
                VenueOrderId::from("V-1"),
            ))
            .unwrap();

        if filled {
            order
                .apply(OrderFilledTestBuilder::new(&order, &instrument).build())
                .unwrap();
            assert_eq!(order.status(), OrderStatus::Filled);
        }

        let mut first = window_fill(venue_id, side, dec!(3), dec!(0.50), 10);
        first.account_id = ctx.account_id;
        first.instrument_id = instrument.id();
        let mut last = first.clone();
        last.trade_id = TradeId::from("T-LAST");
        last.last_qty = Quantity::from("2.425426");

        let mut reports = Vec::new();
        let fills = [first.clone(), first, last];
        cap_order_reports_to_confirmed_fills(&mut reports, &fills, &ctx.settlement, [&order], true)
            .unwrap();

        if eligible {
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].client_order_id, Some(order.client_order_id()));
            assert_eq!(reports[0].order_status, OrderStatus::Filled);
            assert_eq!(reports[0].quantity, Quantity::from("5.425426"));
            assert_eq!(reports[0].filled_qty, reports[0].quantity);
            cap_order_reports_to_confirmed_fills(
                &mut reports,
                &fills,
                &ctx.settlement,
                [&order],
                true,
            )
            .unwrap();
            assert_eq!(reports.len(), 1);
        } else {
            assert!(reports.is_empty());
        }
    }

    #[rstest]
    fn caps_order_report_to_confirmed_companion_fills() {
        let account_id = AccountId::from("POLY-001");
        let instrument_id = InstrumentId::from("TEST.POLYMARKET");
        let venue_order_id = VenueOrderId::from("V-1");
        let mut reports = vec![OrderStatusReport::new(
            account_id,
            instrument_id,
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PartiallyFilled,
            Quantity::from("10.0000"),
            Quantity::from("10.0000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )];
        let fills = vec![FillReport::new(
            account_id,
            instrument_id,
            venue_order_id,
            TradeId::from("T-1"),
            OrderSide::Buy,
            Quantity::from("4.0000"),
            Price::from("0.5000"),
            Money::zero(Currency::pUSD()),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )];

        cap_order_reports_to_confirmed_fills(
            &mut reports,
            &fills,
            &test_fill_context().settlement,
            [],
            false,
        )
        .unwrap();

        assert_eq!(reports[0].filled_qty, Quantity::from("4.0000"));
    }

    #[rstest]
    #[case::below_threshold("99.995", "99.995")]
    #[case::at_threshold("99.990", "100.000")]
    fn normalizes_confirmed_dust_residual_to_order_quantity(
        #[case] confirmed: &str,
        #[case] expected_quantity: &str,
    ) {
        let account_id = AccountId::from("POLY-001");
        let instrument_id = InstrumentId::from("TEST.POLYMARKET");
        let venue_order_id = VenueOrderId::from("V-DUST");
        let mut reports = vec![OrderStatusReport::new(
            account_id,
            instrument_id,
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            Quantity::from("100.000"),
            Quantity::from("100.000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )];
        let fills = vec![FillReport::new(
            account_id,
            instrument_id,
            venue_order_id,
            TradeId::from("T-DUST"),
            OrderSide::Buy,
            Quantity::from(confirmed),
            Price::from("0.5000"),
            Money::zero(Currency::pUSD()),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )];

        cap_order_reports_to_confirmed_fills(
            &mut reports,
            &fills,
            &test_fill_context().settlement,
            [],
            false,
        )
        .unwrap();

        assert_eq!(reports[0].quantity, Quantity::from(expected_quantity));
        assert_eq!(reports[0].filled_qty, Quantity::from(confirmed));
    }

    #[rstest]
    #[case::micro_before_end("1704067200", Some("1704067200250000"), true)]
    #[case::micro_at_end("1704067200", Some("1704067200500000"), true)]
    #[case::micro_after_end("1704067200", Some("1704067200750000"), false)]
    #[case::second_only_in_end_second("1704067200", None, true)]
    #[case::second_only_after_end_second("1704067201", None, false)]
    #[case::untimestamped("invalid", None, true)]
    fn test_trade_matched_by_subsecond_end(
        #[case] match_time: &str,
        #[case] match_time_micro: Option<&str>,
        #[case] expected: bool,
    ) {
        let mut trade = confirmed_taker_trade();
        trade.match_time = match_time.to_string();
        trade.match_time_micro = match_time_micro.map(str::to_string);

        let matched = trade_matched_by(&trade, UnixNanos::from(1_704_067_200_500_000_000));

        assert_eq!(matched, expected);
    }

    #[rstest]
    #[case::whole_seconds(100_000_000_000, 250_000_000_000)]
    #[case::subseconds(100_500_000_000, 250_300_000_000)]
    fn trades_params_for_window_uses_exclusive_unix_second_bounds(
        #[case] start: u64,
        #[case] end: u64,
    ) {
        let params =
            trades_params_for_window(Some(UnixNanos::from(start)), Some(UnixNanos::from(end)));

        assert_eq!(params.after, Some(99));
        assert_eq!(params.before, Some(251));
    }

    #[rstest]
    #[case::micro_after_start(
        "1704067200",
        Some("1704067200750000"),
        Some(1_704_067_200_750_000_000)
    )]
    #[case::micro_at_start(
        "1704067200",
        Some("1704067200500000"),
        Some(1_704_067_200_500_000_000)
    )]
    #[case::micro_before_start("1704067200", Some("1704067200250000"), None)]
    #[case::second_only_in_start_second("1704067200", None, Some(1_704_067_200_000_000_000))]
    #[case::second_only_before_start_second("1704067199", None, None)]
    fn test_bounded_fill_reports_at_subsecond_lookback_start(
        #[case] match_time: &str,
        #[case] match_time_micro: Option<&str>,
        #[case] expected_ts_event: Option<u64>,
    ) {
        let ctx = test_fill_context();
        let instruments = test_instruments();
        let mut trade = confirmed_taker_trade();
        trade.match_time = match_time.to_string();
        trade.match_time_micro = match_time_micro.map(str::to_string);
        let lookback_start = UnixNanos::from(1_704_067_200_500_000_000);

        let (reports, discards) = build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_704_067_260_000_000_000),
            None,
            Some(lookback_start),
        )
        .unwrap();

        assert_eq!(
            reports
                .iter()
                .map(|report| report.ts_event)
                .collect::<Vec<_>>(),
            expected_ts_event
                .map(UnixNanos::from)
                .into_iter()
                .collect::<Vec<_>>(),
        );
        assert_eq!(discards, FillBuildDiscards::default());
    }

    #[rstest]
    #[case::micro_after_start("1704067200750000", 1)]
    #[case::micro_before_start("1704067200250000", 0)]
    fn test_unowned_maker_discards_at_subsecond_lookback_start(
        #[case] match_time_micro: &str,
        #[case] expected_unowned: usize,
    ) {
        let mut trade = confirmed_taker_trade();
        trade.trader_side = PolymarketLiquiditySide::Maker;
        trade.match_time = "1704067200".to_string();
        trade.match_time_micro = Some(match_time_micro.to_string());

        let (reports, discards) = build_fill_reports_from_trades(
            &[trade],
            &test_fill_context(),
            &test_instruments(),
            FillReportScope::new(None, None),
            UnixNanos::from(1_704_067_260_000_000_000),
            None,
            Some(UnixNanos::from(1_704_067_200_500_000_000)),
        )
        .unwrap();

        assert!(reports.is_empty());
        assert_eq!(
            discards,
            FillBuildDiscards {
                unowned_maker_trades: expected_unowned,
                ..FillBuildDiscards::default()
            }
        );
    }

    #[rstest]
    #[case::subsecond_before_start(100_250_000_000, false)]
    #[case::subsecond_at_start(100_500_000_000, true)]
    #[case::whole_second_of_start(100_000_000_000, true)]
    #[case::whole_second_before_start(99_000_000_000, false)]
    #[case::subsecond_at_end(250_300_000_000, true)]
    #[case::subsecond_after_end(250_750_000_000, false)]
    #[case::whole_second_of_end(250_000_000_000, true)]
    #[case::whole_second_after_end(251_000_000_000, false)]
    fn test_apply_fill_time_filters_at_subsecond_bounds(
        #[case] ts_event: u64,
        #[case] expected: bool,
    ) {
        let fill = window_fill("V-1", OrderSide::Buy, dec!(1), dec!(0.5), ts_event);
        let start = UnixNanos::from(100_500_000_000);
        let end = UnixNanos::from(250_300_000_000);

        let reports = apply_fill_time_filters(vec![fill.clone()], Some(start), Some(end));

        assert_eq!(reports, if expected { vec![fill] } else { vec![] });
    }

    fn unmapped_open_order() -> crate::http::models::PolymarketOpenOrder {
        crate::http::models::PolymarketOpenOrder {
            associate_trades: None,
            id: "0xid".to_string(),
            status: crate::common::enums::PolymarketOrderStatus::Live,
            market: Ustr::from("0xmarket"),
            original_size: rust_decimal_macros::dec!(10),
            outcome: crate::common::enums::PolymarketOutcome::yes(),
            maker_address: TEST_USER_ADDRESS.to_string(),
            owner: TEST_API_KEY.to_string(),
            price: rust_decimal_macros::dec!(0.5),
            side: crate::common::enums::PolymarketOrderSide::Buy,
            size_matched: rust_decimal_macros::dec!(0),
            asset_id: Ustr::from("token"),
            expiration: None,
            order_type: crate::common::enums::PolymarketOrderType::GTC,
            created_at: 1_703_875_200,
        }
    }

    #[rstest]
    fn in_scope_unmapped_open_order_errors() {
        let error = build_order_reports_from_orders(
            &[unmapped_open_order()],
            &AtomicMap::new(),
            &test_fill_context(),
            None,
            UnixNanos::from(1),
            None,
        )
        .expect_err("in-scope open-order miss must fail");

        let message = error.to_string();

        assert!(message.contains("unmapped in-scope open order"));
        assert!(message.contains("set instrument_config.load_ids"));
    }

    #[rstest]
    fn named_load_ids_unmapped_open_order_names_failed_load() {
        let instrument_id = InstrumentId::from("0xmarket-token.POLYMARKET");
        let error = build_order_reports_from_orders(
            &[unmapped_open_order()],
            &AtomicMap::new(),
            &test_fill_context(),
            None,
            UnixNanos::from(1),
            Some(std::slice::from_ref(&instrument_id)),
        )
        .expect_err("named in-scope open-order miss must fail");
        let message = error.to_string();

        assert!(message.contains("unmapped in-scope open order"));
        assert!(message.contains("in instrument_config.load_ids but was not loaded"));
    }

    #[rstest]
    fn out_of_scope_unmapped_open_order_is_dropped() {
        let scoped = InstrumentId::from("OTHER.POLYMARKET");

        let (reports, filtered) = build_order_reports_from_orders(
            &[unmapped_open_order()],
            &AtomicMap::new(),
            &test_fill_context(),
            None,
            UnixNanos::from(1),
            Some(std::slice::from_ref(&scoped)),
        )
        .expect("out-of-scope open-order miss is dropped");

        assert!(reports.is_empty());
        assert_eq!(filtered, 1);
    }

    #[rstest]
    #[case::signed_qty(PolymarketOrderSide::Buy, dec!(10.0040), dec!(10.0000), true)]
    #[case::raised_buy(PolymarketOrderSide::Buy, dec!(10.0040), dec!(10.0040), true)]
    #[case::raised_sell(PolymarketOrderSide::Sell, dec!(10.0040), dec!(10.0040), false)]
    #[case::buy_short_of_fills(PolymarketOrderSide::Buy, dec!(10.0040), dec!(10.0020), false)]
    #[case::buy_without_overfill(PolymarketOrderSide::Buy, dec!(10.0000), dec!(10.0040), false)]
    fn test_validate_client_bound_order_quantity(
        #[case] side: PolymarketOrderSide,
        #[case] size_matched: Decimal,
        #[case] expected_qty: Decimal,
        #[case] valid: bool,
    ) {
        let mut order = open_order();
        order.side = side;
        order.original_size = dec!(10.0000);
        order.size_matched = size_matched;

        let result = validate_client_bound_order_quantity(
            &order,
            Quantity::from_decimal_dp(expected_qty, 4).unwrap(),
        );

        assert_eq!(result.is_ok(), valid);
    }

    #[rstest]
    #[case::buy_overfill_raises(OrderSide::Buy, OrderStatus::Filled, dec!(714.285710), dec!(714.285714), dec!(0), dec!(714.285714))]
    #[case::sell_overfill_unchanged(OrderSide::Sell, OrderStatus::Filled, dec!(714.285710), dec!(714.285714), dec!(0), dec!(714.285710))]
    #[case::buy_overfill_not_filled(OrderSide::Buy, OrderStatus::PartiallyFilled, dec!(714.285710), dec!(714.285714), dec!(0), dec!(714.285710))]
    #[case::dust_underfill_lowers(OrderSide::Sell, OrderStatus::Filled, dec!(100.000000), dec!(99.995000), dec!(0), dec!(99.995000))]
    #[case::real_underfill_unchanged(OrderSide::Buy, OrderStatus::Filled, dec!(100.000000), dec!(99.000000), dec!(0), dec!(100.000000))]
    #[case::dust_underfill_after_voided_lowers(OrderSide::Buy, OrderStatus::Filled, dec!(90.000000), dec!(39.995000), dec!(50), dec!(39.995000))]
    #[case::real_underfill_after_voided_unchanged(OrderSide::Buy, OrderStatus::Filled, dec!(90.000000), dec!(39.000000), dec!(50), dec!(90.000000))]
    #[case::buy_overfill_after_voided_raises(OrderSide::Buy, OrderStatus::Filled, dec!(90.000000), dec!(40.500000), dec!(50), dec!(90.500000))]
    #[case::sell_overfill_after_voided_unchanged(OrderSide::Sell, OrderStatus::Filled, dec!(90.000000), dec!(40.500000), dec!(50), dec!(90.000000))]
    #[case::exact_fill_after_voided_unchanged(OrderSide::Buy, OrderStatus::Filled, dec!(90.000000), dec!(40.000000), dec!(50), dec!(90.000000))]
    #[case::one_cent_underfill_after_voided_unchanged(OrderSide::Buy, OrderStatus::Filled, dec!(90.000000), dec!(39.990000), dec!(50), dec!(90.000000))]
    #[case::closed_at_filled_after_voided_unchanged(OrderSide::Buy, OrderStatus::Filled, dec!(39.995000), dec!(39.995000), dec!(50), dec!(39.995000))]
    fn test_normalize_terminal_order_report_quantity(
        #[case] order_side: OrderSide,
        #[case] order_status: OrderStatus,
        #[case] quantity: Decimal,
        #[case] filled_qty: Decimal,
        #[case] non_reopened_voided: Decimal,
        #[case] expected_qty: Decimal,
    ) {
        let mut report = OrderStatusReport::new(
            AccountId::from("POLYMARKET-001"),
            InstrumentId::from("TEST-TOKEN.POLYMARKET"),
            None,
            VenueOrderId::from("0xorder"),
            order_side.into(),
            OrderType::Limit,
            TimeInForce::Fok,
            order_status,
            Quantity::from_decimal_dp(quantity, 6).unwrap(),
            Quantity::from_decimal_dp(filled_qty, 6).unwrap(),
            UnixNanos::default(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            None,
        );

        normalize_terminal_order_report_quantity(
            &mut report,
            Quantity::from_decimal_dp(non_reopened_voided, 6).unwrap(),
        );

        assert_eq!(report.quantity.as_decimal(), expected_qty);
        assert_eq!(report.filled_qty.as_decimal(), filled_qty);
        let expected_time = if quantity == expected_qty { 1 } else { 2 };
        assert_eq!(report.ts_last, UnixNanos::from(expected_time));
    }

    fn cached_order(
        venue_order_id: &str,
        account_id: &str,
        instrument_id: &str,
    ) -> AHashMap<VenueOrderId, Vec<CachedOrderScope>> {
        AHashMap::from_iter([(
            VenueOrderId::from(venue_order_id),
            vec![CachedOrderScope {
                account_id: Some(AccountId::from(account_id)),
                instrument_id: InstrumentId::from(instrument_id),
                current: true,
                applied_trade_ids: AHashSet::new(),
            }],
        )])
    }

    fn window_fill(
        venue_order_id: &str,
        order_side: OrderSide,
        last_qty: Decimal,
        last_px: Decimal,
        ts_event: u64,
    ) -> FillReport {
        FillReport::new(
            AccountId::from("POLYMARKET-001"),
            InstrumentId::from("TEST-TOKEN.POLYMARKET"),
            VenueOrderId::from(venue_order_id),
            TradeId::from(format!("T-{venue_order_id}-{ts_event}").as_str()),
            order_side,
            Quantity::from_decimal_dp(last_qty, 6).unwrap(),
            Price::from_decimal_dp(last_px, 4).unwrap(),
            Money::zero(Currency::pUSD()),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_event),
            None,
        )
    }

    fn data_api_position_report(quantity: Decimal, avg_px: Decimal) -> PositionStatusReport {
        PositionStatusReport::new(
            AccountId::from("POLYMARKET-001"),
            InstrumentId::from("TEST-TOKEN.POLYMARKET"),
            PositionSide::Long,
            Quantity::from_decimal_dp(quantity, 6).unwrap(),
            UnixNanos::from(100),
            UnixNanos::from(100),
            None,
            None,
            Some(avg_px),
        )
        .with_avg_px_open_precision(4)
    }

    #[rstest]
    fn test_build_closed_order_reports_groups_fills_of_unreported_orders() {
        let fills = vec![
            window_fill("V-BUY", OrderSide::Buy, dec!(5), dec!(0.55), 10),
            window_fill("V-SELL", OrderSide::Sell, dec!(8.92), dec!(0.54), 20),
            window_fill("V-BUY", OrderSide::Buy, dec!(3.928572), dec!(0.56), 30),
            window_fill("V-OPEN", OrderSide::Buy, dec!(1), dec!(0.50), 40),
            window_fill("V-CACHED", OrderSide::Buy, dec!(2), dec!(0.50), 50),
        ];

        let open_report = OrderStatusReport::new(
            AccountId::from("POLYMARKET-001"),
            InstrumentId::from("TEST-TOKEN.POLYMARKET"),
            None,
            VenueOrderId::from("V-OPEN"),
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PartiallyFilled,
            Quantity::from("10.000000"),
            Quantity::from("1.000000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        let reports = build_closed_order_reports(
            &fills,
            &[open_report],
            &[],
            &AHashSet::new(),
            true,
            &cached_order("V-CACHED", "POLYMARKET-001", "TEST-TOKEN.POLYMARKET"),
            UnixNanos::from(100),
        )
        .unwrap();

        assert_eq!(reports.len(), 2);
        let buy = &reports[0];
        assert_eq!(buy.account_id, AccountId::from("POLYMARKET-001"));
        assert_eq!(
            buy.instrument_id,
            InstrumentId::from("TEST-TOKEN.POLYMARKET")
        );
        assert_eq!(buy.client_order_id, None);
        assert_eq!(buy.venue_order_id, VenueOrderId::from("V-BUY"));
        assert_eq!(buy.order_side, Some(OrderSide::Buy));
        assert_eq!(buy.order_type, OrderType::Market);
        assert_eq!(buy.time_in_force, TimeInForce::Gtc);
        assert_eq!(buy.order_status, OrderStatus::Filled);
        assert_eq!(buy.quantity, Quantity::from("8.928572"));
        assert_eq!(buy.filled_qty, Quantity::from("8.928572"));
        assert_eq!(
            buy.avg_px,
            Some((dec!(2.75) + dec!(3.928572) * dec!(0.56)) / dec!(8.928572))
        );
        assert_eq!(buy.price, None);
        assert_eq!(buy.ts_accepted, UnixNanos::from(10));
        assert_eq!(buy.ts_last, UnixNanos::from(30));
        assert_eq!(buy.ts_init, UnixNanos::from(100));
        let sell = &reports[1];
        assert_eq!(sell.venue_order_id, VenueOrderId::from("V-SELL"));
        assert_eq!(sell.order_side, Some(OrderSide::Sell));
        assert_eq!(sell.order_status, OrderStatus::Filled);
        assert_eq!(sell.quantity, Quantity::from("8.920000"));
        assert_eq!(sell.filled_qty, Quantity::from("8.920000"));
        assert_eq!(sell.avg_px, Some(dec!(0.54)));
        assert_eq!(sell.ts_accepted, UnixNanos::from(20));
        assert_eq!(sell.ts_last, UnixNanos::from(20));
    }

    #[rstest]
    #[case::bounded_without_position(true, false, false, 1)]
    #[case::bounded_aligned_position(true, true, true, 1)]
    #[case::bounded_unaligned_position(true, true, false, 0)]
    #[case::unbounded_aligned_position(false, true, true, 1)]
    #[case::unbounded_unaligned_position(false, true, false, 0)]
    #[case::unbounded_without_position(false, false, false, 0)]
    fn test_build_closed_order_reports_scope(
        #[case] is_bounded: bool,
        #[case] has_position: bool,
        #[case] is_aligned: bool,
        #[case] expected_count: usize,
    ) {
        let fills = vec![window_fill(
            "V-BUY",
            OrderSide::Buy,
            dec!(5),
            dec!(0.55),
            10,
        )];

        let position_reports = if has_position {
            vec![data_api_position_report(dec!(5), dec!(0.55))]
        } else {
            Vec::new()
        };

        let aligned_instrument_ids = if is_aligned {
            AHashSet::from([InstrumentId::from("TEST-TOKEN.POLYMARKET")])
        } else {
            AHashSet::new()
        };

        let reports = build_closed_order_reports(
            &fills,
            &[],
            &position_reports,
            &aligned_instrument_ids,
            is_bounded,
            &AHashMap::new(),
            UnixNanos::from(100),
        )
        .unwrap();

        assert_eq!(reports.len(), expected_count);
    }

    #[rstest]
    fn test_build_closed_order_reports_rejects_contradictory_sides() {
        let fills = vec![
            window_fill("V-1", OrderSide::Buy, dec!(5), dec!(0.55), 10),
            window_fill("V-1", OrderSide::Sell, dec!(5), dec!(0.55), 20),
        ];

        let error = build_closed_order_reports(
            &fills,
            &[],
            &[],
            &AHashSet::new(),
            true,
            &AHashMap::new(),
            UnixNanos::from(100),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "confirmed fills of venue order V-1 disagree on instrument or side"
        );
    }

    #[rstest]
    #[case::truncated_size(dec!(8.928572), None, dec!(8.937144), dec!(0.56), true)]
    #[case::gap_at_increment(dec!(8.928628), None, dec!(8.9371), dec!(0.5599), false)]
    #[case::retained_from_fills(dec!(8.928572), Some("T-V-1-10"), dec!(8.937144), dec!(0.56), true)]
    #[case::retained_from_report(dec!(8.928572), Some("S-RETAINED"), dec!(8.9371), dec!(0.5599), false)]
    fn test_align_position_reports_to_fills(
        #[case] last_buy_qty: Decimal,
        #[case] retained_trade_id: Option<&str>,
        #[case] expected_qty: Decimal,
        #[case] expected_avg_px: Decimal,
        #[case] is_aligned: bool,
    ) {
        let mut other_instrument_fill =
            window_fill("V-OTHER", OrderSide::Buy, dec!(1), dec!(0.30), 15);
        other_instrument_fill.instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
        let fills = vec![
            window_fill("V-1", OrderSide::Buy, dec!(8.928572), dec!(0.56), 10),
            other_instrument_fill,
            window_fill("V-2", OrderSide::Sell, dec!(8.92), dec!(0.55), 20),
            window_fill("V-3", OrderSide::Buy, last_buy_qty, dec!(0.56), 30),
        ];
        let mut reports = vec![data_api_position_report(dec!(8.9371), dec!(0.5599))];
        let report_id = reports[0].report_id;

        let retained_trade_ids: AHashMap<InstrumentId, AHashSet<TradeId>> = retained_trade_id
            .map(|trade_id| {
                (
                    InstrumentId::from("TEST-TOKEN.POLYMARKET"),
                    AHashSet::from([TradeId::from(trade_id)]),
                )
            })
            .into_iter()
            .collect();

        let aligned_instrument_ids =
            align_position_reports_to_fills(&mut reports, &fills, &retained_trade_ids).unwrap();

        let report = &reports[0];
        assert_eq!(
            aligned_instrument_ids.contains(&InstrumentId::from("TEST-TOKEN.POLYMARKET")),
            is_aligned
        );
        assert_eq!(aligned_instrument_ids.len(), usize::from(is_aligned));
        assert_eq!(report.account_id, AccountId::from("POLYMARKET-001"));
        assert_eq!(
            report.instrument_id,
            InstrumentId::from("TEST-TOKEN.POLYMARKET")
        );
        assert_eq!(report.position_side, PositionSide::Long);
        assert_eq!(report.quantity.as_decimal(), expected_qty);
        assert_eq!(report.quantity.precision, 6);
        assert_eq!(report.signed_decimal_qty, expected_qty);
        assert_eq!(report.avg_px_open, Some(expected_avg_px));
        assert_eq!(
            report.avg_px_open_precision,
            if is_aligned { None } else { Some(4) }
        );
        assert_eq!(report.report_id, report_id);
        assert_eq!(report.ts_last, UnixNanos::from(100));
        assert_eq!(report.ts_init, UnixNanos::from(100));
    }

    #[rstest]
    #[case::partial_close_keeps_average(
        vec![(OrderSide::Buy, dec!(10), dec!(0.50), 1), (OrderSide::Sell, dec!(4), dec!(0.60), 2), (OrderSide::Buy, dec!(2), dec!(0.80), 3)],
        Some((dec!(8), dec!(0.575))),
    )]
    #[case::replays_in_event_order(
        vec![(OrderSide::Buy, dec!(2), dec!(0.80), 3), (OrderSide::Sell, dec!(4), dec!(0.60), 2), (OrderSide::Buy, dec!(10), dec!(0.50), 1)],
        Some((dec!(8), dec!(0.575))),
    )]
    #[case::same_side_share_time(
        vec![(OrderSide::Buy, dec!(4), dec!(0.50), 1), (OrderSide::Buy, dec!(4), dec!(0.60), 1)],
        Some((dec!(8), dec!(0.55))),
    )]
    #[case::opposite_sides_share_time(
        vec![(OrderSide::Buy, dec!(10), dec!(0.50), 1), (OrderSide::Sell, dec!(4), dec!(0.60), 2), (OrderSide::Buy, dec!(2), dec!(0.80), 2)],
        None,
    )]
    #[case::whole_second_overlaps_later_opposite_side(
        vec![(OrderSide::Buy, dec!(10), dec!(0.50), 1), (OrderSide::Buy, dec!(2), dec!(0.80), 2_000_000_000), (OrderSide::Buy, dec!(1), dec!(0.70), 2_100_000_000), (OrderSide::Sell, dec!(4), dec!(0.60), 2_500_000_000)],
        None,
    )]
    #[case::sells_to_flat(
        vec![(OrderSide::Buy, dec!(10), dec!(0.50), 1), (OrderSide::Sell, dec!(10), dec!(0.60), 2), (OrderSide::Buy, dec!(5), dec!(0.40), 3)],
        None,
    )]
    #[case::sells_earlier_shares(
        vec![(OrderSide::Sell, dec!(1), dec!(0.60), 1), (OrderSide::Buy, dec!(5), dec!(0.40), 2)],
        None,
    )]
    #[case::ends_flat(
        vec![(OrderSide::Buy, dec!(5), dec!(0.40), 1), (OrderSide::Sell, dec!(5), dec!(0.60), 2)],
        None,
    )]
    fn test_long_position_from_fills(
        #[case] trades: Vec<(OrderSide, Decimal, Decimal, u64)>,
        #[case] expected: Option<(Decimal, Decimal)>,
    ) {
        let fills: Vec<FillReport> = trades
            .into_iter()
            .map(|(side, qty, px, ts_event)| {
                window_fill(&format!("V-{ts_event}"), side, qty, px, ts_event)
            })
            .collect();

        let fill_refs: Vec<&FillReport> = fills.iter().collect();

        assert_eq!(long_position_from_fills(&fill_refs), expected);
    }

    fn gaps_for(
        fills: &[FillReport],
        cached: &AHashMap<VenueOrderId, Vec<CachedOrderScope>>,
        discards: FillBuildDiscards,
        load_ids: Option<&[InstrumentId]>,
    ) -> BoundedWindowGaps {
        bounded_window_gaps(&discards, fills, &[], cached, load_ids)
    }

    #[rstest]
    fn cached_closed_order_backs_in_window_fill_without_rewriting_it() {
        let mut fill = window_fill("V-CACHED", OrderSide::Buy, dec!(6), dec!(0.5), 10);
        fill.commission = Money::from("0.047490 pUSD");
        let original = fill.clone();
        let cached = cached_order("V-CACHED", "POLYMARKET-001", "TEST-TOKEN.POLYMARKET");

        let gaps = gaps_for(
            std::slice::from_ref(&fill),
            &cached,
            FillBuildDiscards::default(),
            None,
        );

        assert!(incompleteness_reason(&gaps).is_none());
        assert_eq!(fill.last_qty, original.last_qty);
        assert_eq!(fill.commission, original.commission);
    }

    #[rstest]
    fn order_report_backs_fill_without_a_cached_order() {
        let fill = window_fill("V-OPEN", OrderSide::Buy, dec!(1), dec!(0.5), 10);

        let order = OrderStatusReport::new(
            fill.account_id,
            fill.instrument_id,
            None,
            fill.venue_order_id,
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PartiallyFilled,
            Quantity::from("10.000000"),
            fill.last_qty,
            UnixNanos::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        let gaps = bounded_window_gaps(
            &FillBuildDiscards::default(),
            std::slice::from_ref(&fill),
            std::slice::from_ref(&order),
            &AHashMap::new(),
            None,
        );

        assert!(incompleteness_reason(&gaps).is_none());
    }

    #[rstest]
    fn earlier_venue_order_backs_only_an_applied_fill() {
        let mut applied = window_fill("V-OLD", OrderSide::Buy, dec!(6), dec!(0.5), 10);
        applied.trade_id = TradeId::from("trade-applied");
        let pending = window_fill("V-OLD", OrderSide::Buy, dec!(1), dec!(0.4), 20);
        let cached = AHashMap::from_iter([(
            VenueOrderId::from("V-OLD"),
            vec![CachedOrderScope {
                account_id: Some(applied.account_id),
                instrument_id: applied.instrument_id,
                current: false,
                applied_trade_ids: AHashSet::from_iter([applied.trade_id]),
            }],
        )]);

        let applied_gaps = gaps_for(
            std::slice::from_ref(&applied),
            &cached,
            FillBuildDiscards::default(),
            None,
        );
        let pending_gaps = gaps_for(
            std::slice::from_ref(&pending),
            &cached,
            FillBuildDiscards::default(),
            None,
        );

        assert!(incompleteness_reason(&applied_gaps).is_none());
        assert_eq!(
            incompleteness_reason(&pending_gaps).as_deref(),
            Some("1 venue order(s) have no eligible order report or in-scope cached order (V-OLD)"),
        );
    }

    #[rstest]
    fn cached_order_for_another_venue_order_does_not_back_fill() {
        let fill = window_fill("V-FILL", OrderSide::Buy, dec!(6), dec!(0.5), 10);
        let cached = cached_order("V-OTHER", "POLYMARKET-001", "TEST-TOKEN.POLYMARKET");

        let gaps = gaps_for(
            std::slice::from_ref(&fill),
            &cached,
            FillBuildDiscards::default(),
            None,
        );

        assert_eq!(
            incompleteness_reason(&gaps).as_deref(),
            Some(
                "1 venue order(s) have no eligible order report or in-scope cached order (V-FILL)"
            ),
        );
    }

    #[rstest]
    fn cached_order_without_account_does_not_back_fill() {
        let fill = window_fill("V-CACHED", OrderSide::Buy, dec!(6), dec!(0.5), 10);
        let cached = AHashMap::from_iter([(
            fill.venue_order_id,
            vec![CachedOrderScope {
                account_id: None,
                instrument_id: fill.instrument_id,
                current: true,
                applied_trade_ids: AHashSet::new(),
            }],
        )]);

        let gaps = gaps_for(
            std::slice::from_ref(&fill),
            &cached,
            FillBuildDiscards::default(),
            None,
        );

        assert_eq!(
            incompleteness_reason(&gaps).as_deref(),
            Some(
                "1 venue order(s) have no eligible order report or in-scope cached order (V-CACHED)"
            ),
        );
    }

    #[rstest]
    fn repeated_unbacked_fill_is_named_once() {
        let fills = vec![
            window_fill("V-MISSING", OrderSide::Buy, dec!(1), dec!(0.4), 10),
            window_fill("V-MISSING", OrderSide::Buy, dec!(2), dec!(0.6), 20),
        ];

        let gaps = gaps_for(&fills, &AHashMap::new(), FillBuildDiscards::default(), None);

        assert_eq!(
            incompleteness_reason(&gaps).as_deref(),
            Some(
                "1 venue order(s) have no eligible order report or in-scope cached order (V-MISSING)"
            ),
        );
    }

    #[rstest]
    fn uncached_fill_without_order_report_names_missing_backing() {
        let fill = window_fill("V-MISSING", OrderSide::Buy, dec!(6), dec!(0.5), 10);
        let original = fill.clone();

        let gaps = gaps_for(
            std::slice::from_ref(&fill),
            &AHashMap::new(),
            FillBuildDiscards::default(),
            None,
        );
        let reason = incompleteness_reason(&gaps).expect("missing backing");

        assert_eq!(
            bounded_incompleteness_warning(Venue::from("POLYMARKET"), &reason),
            "Bounded reconciliation incomplete for POLYMARKET: 1 venue order(s) have no eligible order report or in-scope cached order (V-MISSING)",
        );
        assert_eq!(fill.last_qty, original.last_qty);
        assert_eq!(fill.commission, original.commission);
    }

    #[rstest]
    #[case::wrong_account("POLYMARKET-002", "TEST-TOKEN.POLYMARKET", None)]
    #[case::wrong_instrument("POLYMARKET-001", "OTHER-TOKEN.POLYMARKET", None)]
    #[case::outside_load_ids(
        "POLYMARKET-001",
        "TEST-TOKEN.POLYMARKET",
        Some(InstrumentId::from("OTHER-TOKEN.POLYMARKET"))
    )]
    fn scope_mismatch_does_not_back_fill(
        #[case] account_id: &str,
        #[case] instrument_id: &str,
        #[case] load_id: Option<InstrumentId>,
    ) {
        let fill = window_fill("V-CACHED", OrderSide::Buy, dec!(6), dec!(0.5), 10);
        let cached = cached_order("V-CACHED", account_id, instrument_id);
        let load_ids = load_id.map(|instrument_id| vec![instrument_id]);

        let gaps = gaps_for(
            std::slice::from_ref(&fill),
            &cached,
            FillBuildDiscards::default(),
            load_ids.as_deref(),
        );

        assert_eq!(
            incompleteness_reason(&gaps).as_deref(),
            Some(
                "1 venue order(s) have no eligible order report or in-scope cached order (V-CACHED)"
            ),
        );
    }

    #[rstest]
    #[case::unmapped(FillBuildDiscards { in_scope_historical: 1, ..FillBuildDiscards::default() }, "1 in-scope historical fill(s) are unmapped")]
    #[case::unowned_maker(FillBuildDiscards { unowned_maker_trades: 2, ..FillBuildDiscards::default() }, "2 confirmed maker trade(s) hold no owned maker order")]
    #[case::untimestamped(FillBuildDiscards { untimestamped_trades: 1, ..FillBuildDiscards::default() }, "1 confirmed trade(s) have no event time")]
    fn missing_history_stays_incomplete_when_a_cached_order_is_present(
        #[case] discards: FillBuildDiscards,
        #[case] expected: &str,
    ) {
        let fill = window_fill("V-CACHED", OrderSide::Buy, dec!(6), dec!(0.5), 10);
        let cached = cached_order("V-CACHED", "POLYMARKET-001", "TEST-TOKEN.POLYMARKET");

        let gaps = gaps_for(std::slice::from_ref(&fill), &cached, discards, None);

        assert_eq!(incompleteness_reason(&gaps).as_deref(), Some(expected));
    }

    #[rstest]
    fn incompleteness_warning_names_every_failing_condition() {
        let fills = vec![
            window_fill("V-1", OrderSide::Buy, dec!(1), dec!(0.5), 10),
            window_fill("V-2", OrderSide::Buy, dec!(1), dec!(0.5), 20),
            window_fill("V-3", OrderSide::Buy, dec!(1), dec!(0.5), 30),
            window_fill("V-4", OrderSide::Buy, dec!(1), dec!(0.5), 40),
        ];

        let discards = FillBuildDiscards {
            in_scope_historical: 1,
            unowned_maker_trades: 1,
            untimestamped_trades: 1,
            ..FillBuildDiscards::default()
        };

        let gaps = gaps_for(&fills, &AHashMap::new(), discards, None);

        assert_eq!(
            incompleteness_reason(&gaps).as_deref(),
            Some(
                "1 in-scope historical fill(s) are unmapped; 1 confirmed maker trade(s) hold no owned maker order; 1 confirmed trade(s) have no event time; 4 venue order(s) have no eligible order report or in-scope cached order (V-1, V-2, V-3 and 1 more)"
            ),
        );
    }
}
