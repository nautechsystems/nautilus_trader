// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Open-order echoes and the order updates they emit.

use super::*;

impl ExecutionSession {
    // Replay under the same tracker guard so a live echo cannot publish ahead of the deferred one
    pub(in crate::execution) fn emit_order_accepted_and_replay(
        &self,
        order: &mut TrackedOrder,
        venue_order_id: VenueOrderId,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> anyhow::Result<bool> {
        let emitted = self.emit_order_accepted(order, venue_order_id, ts_event)?;
        if let Some(data) = order.deferred_open_order.take()
            && let Err(e) = self.emit_order_updated_from_open_order(&data, order, ts_init)
        {
            let order_id = data.order.order_id;
            log::error!("Cannot update IB order {order_id} from its open-order frame: {e}");
        }
        Ok(emitted)
    }

    // Returns the order an open-order frame names, and errors when the frame's contract is not
    // that order's instrument
    pub(super) fn open_order_correlation(
        &self,
        order_data: &ibapi::orders::OrderData,
    ) -> anyhow::Result<OrderCorrelation> {
        let correlation = self.orders.lock()?.correlate(
            order_data.order.client_id,
            order_data.order.order_id,
            order_data.order.perm_id,
            &order_data.order.order_ref,
        )?;

        if let OrderCorrelation::Tracked { context, .. }
        | OrderCorrelation::Duplicate { context, .. } = &correlation
        {
            anyhow::ensure!(
                self.instrument_provider.contract_identifies_instrument(
                    &order_data.contract,
                    context.instrument_id,
                    ContractSource::OrderEcho,
                )?,
                "IB order reference has conflicting instrument identity"
            );
        }

        Ok(correlation)
    }

    pub(super) fn confirm_shared_route_modify(
        &self,
        state: &mut OrderTrackerState,
        data: &ibapi::orders::OrderData,
        correlation: &OrderCorrelation,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let OrderCorrelation::Tracked { order_id, context } = correlation else {
            return Ok(());
        };

        if data.order.perm_id != 0
            || data.order.order_id != *order_id
            || !IbOrderStatus::try_from(&data.order_state.status)
                .is_ok_and(IbOrderStatus::is_accepted)
        {
            return Ok(());
        }
        // Only the active order at a raw route can have a pending modify.
        if let Some(order) = state.active_orders.get(order_id)
            && order.client_order_id == context.client_order_id
            && order.acknowledged
            && let Some(pending) = order.pending_modify
            && [
                pending.total_quantity,
                pending.limit_price,
                pending.aux_price,
                pending.trail_stop_price,
            ]
            .into_iter()
            .any(|value| value.is_some())
            && let Some(instrument) = self.instrument_provider.find(&order.instrument_id)
            && pending.matches(&data.order, instrument.size_increment())
            && !state.sibling_shows_modify(*order_id, &pending, instrument.size_increment())
            && let Some(order) = state.active_orders.get_mut(order_id)
        {
            self.emit_order_updated_from_open_order(data, order, ts_init)?;
        }
        Ok(())
    }

    pub(super) fn emit_order_updated_from_open_order(
        &self,
        order_data: &ibapi::orders::OrderData,
        order: &mut TrackedOrder,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        if order_data.order.total_quantity <= 0.0 {
            return Ok(());
        }

        let client_order_id = order.client_order_id;
        let instrument_id = order.instrument_id;
        let Some(instrument) = self.instrument_provider.find(&instrument_id) else {
            anyhow::bail!(
                "Cannot update IB order {client_order_id}: instrument {instrument_id} is unavailable"
            );
        };

        // Only an echo of the requested terms clears the pending modify
        let mut matched_modify_command_id = None;

        if order
            .pending_modify
            .as_ref()
            .is_some_and(|pending| pending.matches(&order_data.order, instrument.size_increment()))
        {
            matched_modify_command_id = order
                .pending_modify
                .take()
                .and_then(|pending| pending.command_id);
            order.modify_echoed_at = Some(tokio::time::Instant::now());
            order.modify_echoed_command_id = matched_modify_command_id;
        }

        let price_magnifier = self.instrument_provider.get_price_magnifier(&instrument_id);
        let (price, trigger_price) = Self::open_order_price_fields(
            order_data,
            price_magnifier,
            instrument.price_precision(),
        );
        let quantity = Quantity::new(order_data.order.total_quantity, instrument.size_precision());

        // IB repeats openOrder for every open-orders query, including periodic reconciliation
        let update = Some((quantity, price, trigger_price));
        if order.last_update == update {
            return Ok(());
        }
        order.last_update = update;

        let perm_id = if order_data.order.perm_id == 0 && order.perm_id > 0 {
            order.perm_id
        } else {
            order_data.order.perm_id
        };
        let venue_order_id = ib_venue_order_id(order_data.order.order_id, perm_id);

        let event = OrderUpdated::new(
            order.trader_id,
            order.strategy_id,
            instrument_id,
            client_order_id,
            quantity,
            UUID4::new(),
            ts_init,
            ts_init,
            false,
            Some(venue_order_id),
            Some(self.account_id),
            price,
            trigger_price,
            None,
            false,
            matched_modify_command_id,
        );

        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Updated(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order updated event: {e}"))
    }

    fn open_order_price_fields(
        order_data: &ibapi::orders::OrderData,
        price_magnifier: i32,
        price_precision: u8,
    ) -> (Option<Price>, Option<Price>) {
        let order_type = IbOrderType::from_str(parse::ib_order_type_code(&order_data.order))
            .map_or(OrderType::Market, IbOrderType::nautilus_order_type);
        let price = order_data
            .order
            .limit_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));
        let trigger_price = order_data
            .order
            .aux_price
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));
        let trail_stop_price = order_data
            .order
            .trailing()
            .and_then(|trailing| trailing.stop_price)
            .map(|price| Price::new(from_ib_price(price, price_magnifier), price_precision));

        match order_type {
            OrderType::Market | OrderType::MarketToLimit => (None, None),
            OrderType::Limit => (price, None),
            OrderType::TrailingStopMarket => (None, trail_stop_price),
            OrderType::TrailingStopLimit => (price, trail_stop_price),
            OrderType::StopMarket | OrderType::MarketIfTouched => (None, trigger_price),
            OrderType::StopLimit | OrderType::LimitIfTouched => (price, trigger_price),
        }
    }
}

#[cfg(test)]
mod tests {
    use ibapi::{
        contracts::Contract,
        orders::{Order, OrderData, OrderState},
    };
    use nautilus_model::types::Price;
    use rstest::rstest;

    use super::*;

    fn open_order_data(order: Order) -> OrderData {
        OrderData {
            contract: Contract::default(),
            order,
            order_state: OrderState::default(),
        }
    }

    #[rstest]
    #[case::limit("LMT", Some(425.25), None, Some("4.2525"), None)]
    #[case::stop_limit("STP LMT", Some(425.25), Some(430.25), Some("4.2525"), Some("4.3025"))]
    #[case::stop("STP", None, Some(430.25), None, Some("4.3025"))]
    fn test_open_order_price_fields_divide_magnified_prices(
        #[case] order_type: &str,
        #[case] limit_price: Option<f64>,
        #[case] aux_price: Option<f64>,
        #[case] expected_price: Option<&str>,
        #[case] expected_trigger: Option<&str>,
    ) {
        let order_data = open_order_data(Order {
            order_type: order_type.parse().ok(),
            limit_price,
            aux_price,
            ..Default::default()
        });

        let (price, trigger_price) = ExecutionSession::open_order_price_fields(&order_data, 100, 4);

        assert_eq!(price, expected_price.map(Price::from));
        assert_eq!(trigger_price, expected_trigger.map(Price::from));
    }

    #[rstest]
    fn test_open_order_price_fields_divide_magnified_trailing_trigger() {
        let order_data = open_order_data(Order {
            order_type: "TRAIL".parse().ok(),
            aux_price: Some(5.25),
            trail_stop_price: Some(481.25),
            ..Default::default()
        });

        let (price, trigger_price) = ExecutionSession::open_order_price_fields(&order_data, 100, 4);

        assert_eq!(price, None);
        assert_eq!(trigger_price, Some(Price::from("4.8125")));
    }
}
