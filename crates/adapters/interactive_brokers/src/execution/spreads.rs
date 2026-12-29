// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers spread execution handling.

use indexmap::IndexMap;
use nautilus_model::enums::TimeInForce;

use super::core::*;
use crate::{
    common::{
        enums::IbAction,
        spreads::{is_spread_instrument_id, parse_spread_instrument_id_to_legs},
    },
    execution::{parse, parse::FillEvidence, transform::from_ib_price},
};

impl ExecutionSession {
    pub(super) async fn handle_spread_execution(
        &self,
        exec_data: &ExecutionData,
        fill: &SpreadFillContext<'_>,
        context: &TrackedOrder,
    ) -> anyhow::Result<()> {
        let trade_id = TradeId::new(&exec_data.execution.execution_id);
        let fill_id = trade_id.to_string();

        {
            let mut state = self.orders.lock()?;

            let Some(order) = state.order_mut(fill.order_id) else {
                anyhow::bail!(
                    "Tracked state not found for Interactive Brokers order {}",
                    fill.order_id,
                );
            };

            if order.spread_fill_ids.contains(&fill_id) {
                log::debug!(
                    "Fill {} already processed for spread order {}, skipping",
                    fill_id,
                    fill.client_order_id,
                );
                return Ok(());
            }
        }

        let leg_id = self.resolve_spread_leg_id(exec_data, fill.spread_instrument_id)?;

        {
            let mut state = self.orders.lock()?;
            if state.leg_fills_left_to_positions.contains(&fill_id) {
                log::debug!(
                    "Fill {fill_id} of spread order {} was left to position reconciliation, skipping",
                    fill.client_order_id,
                );
                return Ok(());
            }

            if let Some(order) = state.order_mut(fill.order_id)
                && !order.spread_fill_ids.insert(fill_id)
            {
                return Ok(());
            }
        }

        self.generate_leg_fill(exec_data, fill, context, leg_id)
    }

    // Several loaded IDs can share a leg's contract ID, such as a stock on SMART and on an
    // exchange, so the execution's contract ID is matched against the spread's own leg IDs. A leg
    // execution carries the leg contract itself, so a leg without a cached contract resolves as
    // for a plain fill.
    pub(super) fn resolve_spread_leg_id(
        &self,
        exec_data: &ExecutionData,
        spread_instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentId> {
        let spread_legs = parse_spread_instrument_id_to_legs(&spread_instrument_id)?;
        let contract_id = exec_data.contract.contract_id;

        if contract_id != 0
            && let Some((leg_id, _)) = spread_legs.iter().find(|(leg_id, _)| {
                self.instrument_provider
                    .instrument_id_to_ib_contract(leg_id)
                    .is_some_and(|contract| contract.contract_id == contract_id)
            })
        {
            return Ok(*leg_id);
        }

        let leg_id =
            self.resolve_contract_instrument_id(&exec_data.contract, ContractSource::Execution)?;
        anyhow::ensure!(
            spread_legs.iter().any(|(id, _)| *id == leg_id),
            "Execution instrument {leg_id} is not a leg of spread {spread_instrument_id}"
        );

        Ok(leg_id)
    }

    // Leg fills are `OrderFilled` events so the engine applies them to leg positions without an
    // order of their own; a report would be held for an order status no leg can have.
    pub(super) fn generate_leg_fill(
        &self,
        exec_data: &ExecutionData,
        fill: &SpreadFillContext<'_>,
        context: &TrackedOrder,
        leg_instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        let leg_instrument = self
            .instrument_provider
            .find(&leg_instrument_id)
            .context("Leg instrument not found")?;

        let price_magnifier = self
            .instrument_provider
            .get_price_magnifier(&leg_instrument_id);
        let execution_price = from_ib_price(exec_data.execution.price, price_magnifier);
        let leg_price = Price::new(execution_price, leg_instrument.price_precision());

        let leg_quantity =
            Quantity::new(exec_data.execution.shares, leg_instrument.size_precision());

        let order_side = IbAction::from(exec_data.execution.side).order_side();

        let commission_money = parse::commission_money(
            fill.commission,
            Currency::from(fill.commission_currency),
            &exec_data.execution.execution_id,
        );

        let leg_position = InteractiveBrokersExecutionClient::get_leg_position(
            &fill.spread_instrument_id,
            &leg_instrument_id,
        );

        let leg_client_order_id = InteractiveBrokersExecutionClient::leg_client_order_id(
            fill.client_order_id.as_str(),
            &leg_instrument_id,
        );
        let leg_trade_id = InteractiveBrokersExecutionClient::leg_trade_id(
            &exec_data.execution.execution_id,
            leg_position,
        );
        let leg_venue_order_id = InteractiveBrokersExecutionClient::leg_venue_order_id(
            &fill.venue_order_id,
            leg_position,
        );

        let ts_event = parse::parse_execution_ts(&exec_data.execution, fill.ts_init)?;

        let event = OrderFilled::new(
            context.trader_id,
            context.strategy_id,
            leg_instrument_id,
            leg_client_order_id,
            leg_venue_order_id,
            self.account_id,
            leg_trade_id,
            order_side,
            context.order_type,
            leg_quantity,
            leg_price,
            leg_instrument.quote_currency(),
            LiquiditySide::NoLiquiditySide,
            UUID4::new(),
            ts_event,
            fill.ts_init,
            false,
            None,
            Some(commission_money),
            None,
            None,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Filled(event)))?;

        log::debug!(
            "Generated leg fill: instrument_id={leg_instrument_id}, client_order_id={leg_client_order_id}, quantity={leg_quantity}, price={leg_price}"
        );

        Ok(())
    }
}

/// A leg fill of a cached combo order.
pub(super) struct CachedLegFill {
    /// The ID of the leg execution, which `fill` names with the leg's position.
    pub(super) execution_id: TradeId,
    pub(super) spread_order_id: ClientOrderId,
    pub(super) fill: FillReport,
}

impl InteractiveBrokersExecutionClient {
    fn leg_client_order_id(
        spread_client_order_id: &str,
        leg_instrument_id: &InstrumentId,
    ) -> ClientOrderId {
        ClientOrderId::new(format!(
            "{spread_client_order_id}-LEG-{}",
            leg_instrument_id.symbol
        ))
    }

    fn leg_venue_order_id(venue_order_id: &VenueOrderId, leg_position: usize) -> VenueOrderId {
        VenueOrderId::new(format!("{}-LEG-{leg_position}", venue_order_id.as_str()))
    }

    fn leg_trade_id(execution_id: &str, leg_position: usize) -> TradeId {
        TradeId::new(format!("{execution_id}-{leg_position}"))
    }

    /// Returns the order and fill reports that give reconciliation the leg fills of combo
    /// orders the cache does not hold, under the identities the live path gives them.
    ///
    /// The live path applies each leg execution to its leg position as an `OrderFilled` without
    /// an order. Reconciliation holds a fill report for an order report, so each leg of such a
    /// combo order gets a filled order report of its own, and the leg positions then rebuild
    /// from their fills, commissions included, instead of from fills inferred from the position
    /// reports. A combo order the cache holds had its leg fills applied live, so its legs are
    /// left out.
    pub(super) fn spread_leg_reconciliation_reports(
        evidence: &FillEvidence,
        is_cached: impl Fn(&ClientOrderId) -> bool,
        ts_init: UnixNanos,
    ) -> (Vec<OrderStatusReport>, Vec<FillReport>) {
        let mut orders: IndexMap<VenueOrderId, OrderStatusReport> = IndexMap::new();
        let mut fills = Vec::new();

        for leg in &evidence.combo_leg_reports {
            if leg.client_order_id.as_ref().is_some_and(&is_cached) {
                continue;
            }

            let Some(spread) = evidence.reports.iter().find(|report| {
                report.venue_order_id == leg.venue_order_id
                    && report.account_id == leg.account_id
                    && is_spread_instrument_id(&report.instrument_id)
            }) else {
                log::warn!(
                    "No combo fill of IB order {} for leg execution {}; its leg fill is left to position reconciliation",
                    leg.venue_order_id,
                    leg.trade_id
                );
                continue;
            };

            if spread.client_order_id.as_ref().is_some_and(&is_cached) {
                continue;
            }

            let client_order_id = Self::leg_client_order_id(
                leg.client_order_id
                    .as_ref()
                    .map_or(leg.venue_order_id.as_str(), |id| id.as_str()),
                &leg.instrument_id,
            );
            let fill = Self::leg_fill_report(leg, &spread.instrument_id, client_order_id);
            let venue_order_id = fill.venue_order_id;

            match orders.get_mut(&venue_order_id) {
                Some(order) => {
                    let filled = order.filled_qty + fill.last_qty;
                    let avg_px = (order.avg_px.unwrap_or_default() * order.filled_qty.as_decimal()
                        + fill.last_px.as_decimal() * fill.last_qty.as_decimal())
                        / filled.as_decimal();
                    order.quantity = filled;
                    order.filled_qty = filled;
                    order.avg_px = Some(avg_px);
                    order.ts_last = order.ts_last.max(fill.ts_event);
                }
                None => {
                    let order = OrderStatusReport::new(
                        fill.account_id,
                        fill.instrument_id,
                        Some(client_order_id),
                        venue_order_id,
                        Some(fill.order_side),
                        OrderType::Market,
                        TimeInForce::Day,
                        OrderStatus::Filled,
                        fill.last_qty,
                        fill.last_qty,
                        fill.ts_event,
                        fill.ts_event,
                        ts_init,
                        None,
                    )
                    .with_avg_px(fill.last_px.as_decimal());
                    orders.insert(venue_order_id, order);
                }
            }
            fills.push(fill);
        }

        (orders.into_values().collect(), fills)
    }

    // The fill report of a leg execution under the identities the live path gives the leg
    fn leg_fill_report(
        leg: &FillReport,
        spread_instrument_id: &InstrumentId,
        client_order_id: ClientOrderId,
    ) -> FillReport {
        let leg_position = Self::get_leg_position(spread_instrument_id, &leg.instrument_id);
        let mut fill = leg.clone();
        fill.client_order_id = Some(client_order_id);
        fill.venue_order_id = Self::leg_venue_order_id(&leg.venue_order_id, leg_position);
        fill.trade_id = Self::leg_trade_id(leg.trade_id.as_str(), leg_position);
        fill
    }

    /// Returns the leg fills of the combo orders `is_cached` names, whose combo fill is in
    /// `evidence`, under the identities the live path gives them.
    pub(super) fn cached_combo_leg_fills(
        &self,
        evidence: &FillEvidence,
        is_cached: impl Fn(&ClientOrderId) -> bool,
    ) -> Vec<CachedLegFill> {
        evidence
            .combo_leg_reports
            .iter()
            .filter_map(|leg| {
                let spread = evidence.reports.iter().find(|report| {
                    report.venue_order_id == leg.venue_order_id
                        && report.account_id == leg.account_id
                        && is_spread_instrument_id(&report.instrument_id)
                })?;
                let spread_order_id = spread.client_order_id.filter(&is_cached)?;
                let mut leg = leg.clone();
                leg.instrument_id = self.spread_leg_id(&spread.instrument_id, &leg.instrument_id);
                let client_order_id =
                    Self::leg_client_order_id(spread_order_id.as_str(), &leg.instrument_id);
                Some(CachedLegFill {
                    execution_id: leg.trade_id,
                    spread_order_id,
                    fill: Self::leg_fill_report(&leg, &spread.instrument_id, client_order_id),
                })
            })
            .collect()
    }

    // The spread's own ID for the leg whose contract `instrument_id` names, as the live path
    // names a leg
    fn spread_leg_id(
        &self,
        spread_instrument_id: &InstrumentId,
        instrument_id: &InstrumentId,
    ) -> InstrumentId {
        let reported = self.contract_id(instrument_id);

        parse_spread_instrument_id_to_legs(spread_instrument_id)
            .ok()
            .and_then(|legs| {
                legs.into_iter()
                    .map(|(leg_id, _)| leg_id)
                    .find(|leg_id| reported.is_some() && self.contract_id(leg_id) == reported)
            })
            .unwrap_or(*instrument_id)
    }

    pub(super) fn get_leg_position(
        spread_instrument_id: &InstrumentId,
        leg_instrument_id: &InstrumentId,
    ) -> usize {
        let legs = match parse_spread_instrument_id_to_legs(spread_instrument_id) {
            Ok(legs) => legs,
            Err(e) => {
                log::warn!(
                    "Failed to parse spread instrument ID {spread_instrument_id} for leg position: {e}"
                );
                return 0;
            }
        };

        for (idx, (parsed_leg_id, _)) in legs.iter().enumerate() {
            if *parsed_leg_id == *leg_instrument_id {
                return idx;
            }
        }

        log::warn!(
            "Leg instrument ID {leg_instrument_id} not found in spread instrument ID {spread_instrument_id}"
        );
        0
    }
}
