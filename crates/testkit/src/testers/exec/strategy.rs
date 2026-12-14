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

use std::num::NonZeroUsize;

use ahash::AHashSet;
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    config::ConfigError,
    enums::LogColor,
    log_info, log_warn,
};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_model::{
    data::{Bar, IndexPriceUpdate, MarkPriceUpdate, OrderBookDeltas, QuoteTick, TradeTick},
    enums::{ContingencyType, OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{
        OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
        OrderEvent, OrderEventAny, OrderExpired, OrderFilled, OrderModifyDenied,
        OrderModifyRejected, OrderRejected, OrderUpdated,
    },
    identifiers::{ClientId, ClientOrderId, InstrumentId, StrategyId},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    orders::{Order, OrderAny, OrderCore},
    types::{Price, Quantity},
};
use nautilus_trading::{
    nautilus_strategy,
    strategy::{Strategy, StrategyCore, StrategyNative},
};
use rust_decimal::Decimal;

use super::config::ExecTesterConfig;
use crate::testers::timestamps::warn_if_implausible_unix_nanos;

/// An execution tester strategy for live testing order execution functionality.
///
/// This strategy is designed for testing execution adapters by submitting
/// limit orders, stop orders, and managing positions. It can maintain orders
/// at a configurable offset from the top of book.
///
/// **WARNING**: This strategy has no alpha advantage whatsoever.
/// It is not intended to be used for live trading with real money.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "tester state tracks independent execution scenarios"
)]
pub struct ExecTester {
    pub(super) core: StrategyCore,
    pub(super) config: ExecTesterConfig,
    pub(super) instrument: Option<InstrumentAny>,
    pub(super) price_offset: Option<u64>,
    pub(super) preinitialized_market_data: bool,

    // Order tracking
    pub(super) buy_order: Option<OrderAny>,
    pub(super) sell_order: Option<OrderAny>,
    pub(super) buy_stop_order: Option<OrderAny>,
    pub(super) sell_stop_order: Option<OrderAny>,
    pub(super) open_position_submitted: bool,

    // One-shot guard for `test_modify_rejected`: ensures the programmatic
    // modify is attempted at most once across the strategy's lifetime.
    pub(super) modify_rejected_attempted: bool,
    pub(super) pending_open_position_qty: Option<Decimal>,
    pub(super) buy_stop_cancel_replace_attempted: bool,
    pub(super) sell_stop_cancel_replace_attempted: bool,
    buy_stop_replacement: Option<StopOrderReplacement>,
    sell_stop_replacement: Option<StopOrderReplacement>,
    pub(super) buy_limit_maintenance_state: LimitOrderMaintenanceState,
    pub(super) sell_limit_maintenance_state: LimitOrderMaintenanceState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LimitOrderMaintenanceState {
    Disabled,
    Ready,
    AwaitingAcceptance {
        client_order_id: ClientOrderId,
    },
    Active {
        client_order_id: ClientOrderId,
    },
    AwaitingUpdate {
        client_order_id: ClientOrderId,
        price: Price,
    },
    AwaitingCancel {
        client_order_id: ClientOrderId,
        replacement_price: Price,
    },
    AwaitingReplacementAcceptance {
        client_order_id: ClientOrderId,
        price: Price,
    },
    Completed,
    Failed,
}

nautilus_strategy!(ExecTester, {
    fn external_order_instrument_ids(&self) -> Option<Vec<InstrumentId>> {
        self.core.config.external_order_instrument_ids.clone()
    }

    fn on_order_accepted(&mut self, event: OrderAccepted) {
        self.handle_limit_order_accepted(event.client_order_id);
    }

    fn on_order_updated(&mut self, event: OrderUpdated) {
        self.handle_limit_order_updated(event.client_order_id, event.price);
    }

    fn on_order_canceled(&mut self, event: &OrderCanceled) {
        self.handle_limit_order_canceled(event.client_order_id);
        self.handle_stop_order_canceled(event);
    }

    fn on_order_modify_denied(&mut self, event: OrderModifyDenied) {
        self.finish_limit_order_maintenance(event.client_order_id);
    }

    fn on_order_modify_rejected(&mut self, event: OrderModifyRejected) {
        self.finish_limit_order_maintenance(event.client_order_id);
    }

    fn on_order_cancel_denied(&mut self, event: OrderCancelDenied) {
        self.finish_limit_order_maintenance(event.client_order_id);
        self.clear_stop_order_replacement(event.client_order_id);
    }

    fn on_order_cancel_rejected(&mut self, event: OrderCancelRejected) {
        self.finish_limit_order_maintenance(event.client_order_id);
        self.clear_stop_order_replacement(event.client_order_id);
    }

    fn on_order_denied(&mut self, event: OrderDenied) {
        self.handle_limit_order_closed(event.client_order_id);
        self.clear_stop_order_replacement(event.client_order_id);
    }

    fn on_order_rejected(&mut self, event: OrderRejected) {
        self.handle_limit_order_closed(event.client_order_id);
        self.clear_stop_order_replacement(event.client_order_id);
    }

    fn on_order_expired(&mut self, event: OrderExpired) {
        self.handle_limit_order_closed(event.client_order_id);
        self.clear_stop_order_replacement(event.client_order_id);
    }

    fn on_order_filled(&mut self, event: &OrderFilled) {
        let (is_closed, is_filled) = self
            .cache()
            .order(&event.client_order_id)
            .map_or((true, false), |order| {
                (order.is_closed(), order.status() == OrderStatus::Filled)
            });

        if is_closed {
            self.handle_limit_order_closed(event.client_order_id);
        }

        if is_filled {
            self.clear_stop_order_replacement(event.client_order_id);
        }
    }

    fn on_order_event(&mut self, event: OrderEventAny) {
        let event = event.into_boxed();
        warn_if_implausible_unix_nanos(
            "order event",
            OrderEvent::ts_event(&*event),
            OrderEvent::ts_init(&*event),
        );
    }
});

impl DataActor for ExecTester {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let instrument_id = self.config.instrument_id;
        let client_id = self.config.client_id;

        let instrument = self.cache().instrument(&instrument_id);

        if let Some(inst) = instrument {
            self.initialize_with_instrument(inst, true)?;
        } else {
            log::info!("Instrument {instrument_id} not in cache, subscribing...");
            self.subscribe_instrument(instrument_id, client_id, None);

            // Also subscribe to market data to trigger instrument definitions from data providers
            // (e.g., Databento sends instrument definitions as part of market data subscriptions)
            if self.config.subscribe_quotes {
                self.subscribe_quotes(instrument_id, client_id, None);
            }

            if self.config.subscribe_trades {
                self.subscribe_trades(instrument_id, client_id, None);
            }
            self.preinitialized_market_data =
                self.config.subscribe_quotes || self.config.subscribe_trades;
        }

        Ok(())
    }

    fn on_instrument(&mut self, instrument: &InstrumentAny) -> anyhow::Result<()> {
        warn_if_implausible_unix_nanos("instrument", instrument.ts_event(), instrument.ts_init());

        if instrument.id() == self.config.instrument_id && self.instrument.is_none() {
            let id = instrument.id();
            log::info!("Received instrument {id}, initializing...");
            self.initialize_with_instrument(instrument.clone(), !self.preinitialized_market_data)?;
        }
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        self.buy_stop_replacement = None;
        self.sell_stop_replacement = None;

        let instrument_id = self.config.instrument_id;
        let client_id = self.config.client_id;

        if self.config.dry_run {
            log_warn!("Dry run mode, skipping cancel all orders and close all positions");
        } else {
            let strategy_id = StrategyId::from(
                DataActorNative::core(&self.core)
                    .actor_id()
                    .inner()
                    .as_str(),
            );

            if self.config.cancel_orders_on_stop {
                self.cancel_active_orders(instrument_id, strategy_id, client_id);
            }

            if self.config.close_positions_on_stop {
                let time_in_force = self
                    .config
                    .close_positions_time_in_force
                    .or(Some(TimeInForce::Gtc));

                if let Err(e) = self.close_positions_on_stop(strategy_id, time_in_force) {
                    log::error!("Failed to close all positions: {e}");
                }
            }
        }

        if !self.config.can_unsubscribe {
            return Ok(());
        }

        self.unsubscribe_instrument(instrument_id, client_id, None);
        if self.config.subscribe_quotes {
            self.unsubscribe_quotes(instrument_id, client_id, None);
        }

        if self.config.subscribe_trades {
            self.unsubscribe_trades(instrument_id, client_id, None);
        }

        if self.config.subscribe_book {
            self.unsubscribe_book_at_interval(
                instrument_id,
                NonZeroUsize::new(self.config.book_interval_ms).ok_or_else(|| {
                    ConfigError::range("book_interval_ms", "must be positive, was 0")
                })?,
                client_id,
                None,
            );
        }

        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        warn_if_implausible_unix_nanos("quote", quote.ts_event, quote.ts_init);

        if self.config.log_data {
            log_info!("{quote:?}", color = LogColor::Cyan);
        }

        if quote.instrument_id == self.config.instrument_id
            && self.config.open_position_on_first_quote
        {
            self.submit_pending_open_position();
        }

        let best_bid = (!quote.bid_size.is_zero()).then_some(quote.bid_price);
        let best_ask = (!quote.ask_size.is_zero()).then_some(quote.ask_price);
        self.maintain_orders(best_bid, best_ask);
        Ok(())
    }

    fn on_trade(&mut self, trade: &TradeTick) -> anyhow::Result<()> {
        warn_if_implausible_unix_nanos("trade", trade.ts_event, trade.ts_init);

        if self.config.log_data {
            log_info!("{trade:?}", color = LogColor::Cyan);
        }
        Ok(())
    }

    fn on_book(&mut self, book: &OrderBook) -> anyhow::Result<()> {
        if self.config.log_data {
            let num_levels = self.config.book_levels_to_print;
            let instrument_id = book.instrument_id;
            let book_str = book.pprint(num_levels, None);
            log_info!("\n{instrument_id}\n{book_str}", color = LogColor::Cyan);

            // Log own order book if available
            if DataActorNative::core(&self.core).is_registered() {
                let cache = self.cache();
                if let Some(own_book) = cache.own_order_book(&instrument_id) {
                    let own_book_str = own_book.pprint(num_levels, None);
                    log_info!(
                        "\n{instrument_id} (own)\n{own_book_str}",
                        color = LogColor::Magenta
                    );
                }
            }
        }

        let Some(best_bid) = book.best_bid_price() else {
            return Ok(()); // Wait for market
        };
        let Some(best_ask) = book.best_ask_price() else {
            return Ok(()); // Wait for market
        };

        self.maintain_orders(best_bid, best_ask);
        Ok(())
    }

    fn on_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        warn_if_implausible_unix_nanos("book deltas", deltas.ts_event, deltas.ts_init);

        if self.config.log_data {
            log_info!("{deltas:?}", color = LogColor::Cyan);
        }
        Ok(())
    }

    fn on_bar(&mut self, bar: &Bar) -> anyhow::Result<()> {
        warn_if_implausible_unix_nanos("bar", bar.ts_event, bar.ts_init);

        if self.config.log_data {
            log_info!("{bar:?}", color = LogColor::Cyan);
        }
        Ok(())
    }

    fn on_mark_price(&mut self, mark_price: &MarkPriceUpdate) -> anyhow::Result<()> {
        warn_if_implausible_unix_nanos("mark price", mark_price.ts_event, mark_price.ts_init);

        if self.config.log_data {
            log_info!("{mark_price:?}", color = LogColor::Cyan);
        }
        Ok(())
    }

    fn on_index_price(&mut self, index_price: &IndexPriceUpdate) -> anyhow::Result<()> {
        warn_if_implausible_unix_nanos("index price", index_price.ts_event, index_price.ts_init);

        if self.config.log_data {
            log_info!("{index_price:?}", color = LogColor::Cyan);
        }
        Ok(())
    }
}

impl ExecTester {
    /// Creates a new [`ExecTester`] instance.
    #[must_use]
    pub fn new(config: ExecTesterConfig) -> Self {
        let pending_open_position_qty = config.open_position_on_start_qty;
        let buy_limit_maintenance_state = LimitOrderMaintenanceState::new(
            config.enable_limit_buys
                && (config.trigger_limit_order_maintenance_once
                    || config.cancel_replace_orders_to_maintain_tob_offset),
        );
        let sell_limit_maintenance_state = LimitOrderMaintenanceState::new(
            config.enable_limit_sells
                && (config.trigger_limit_order_maintenance_once
                    || config.cancel_replace_orders_to_maintain_tob_offset),
        );

        Self {
            core: StrategyCore::new(config.base.clone()),
            config,
            instrument: None,
            price_offset: None,
            preinitialized_market_data: false,
            buy_order: None,
            sell_order: None,
            buy_stop_order: None,
            sell_stop_order: None,
            open_position_submitted: false,
            modify_rejected_attempted: false,
            pending_open_position_qty,
            buy_stop_cancel_replace_attempted: false,
            sell_stop_cancel_replace_attempted: false,
            buy_stop_replacement: None,
            sell_stop_replacement: None,
            buy_limit_maintenance_state,
            sell_limit_maintenance_state,
        }
    }

    fn initialize_with_instrument(
        &mut self,
        instrument: InstrumentAny,
        subscribe_market_data: bool,
    ) -> anyhow::Result<()> {
        let instrument_id = self.config.instrument_id;
        let client_id = self.config.client_id;

        self.price_offset = Some(self.get_price_offset(&instrument));
        self.instrument = Some(instrument);

        if subscribe_market_data && self.config.subscribe_quotes {
            self.subscribe_quotes(instrument_id, client_id, None);
        }

        if subscribe_market_data && self.config.subscribe_trades {
            self.subscribe_trades(instrument_id, client_id, None);
        }

        if self.config.subscribe_book {
            self.subscribe_book_at_interval(
                instrument_id,
                self.config.book_type,
                self.config
                    .book_depth
                    .map(|depth| {
                        NonZeroUsize::new(depth).ok_or_else(|| {
                            ConfigError::range("book_depth", "must be positive, was 0")
                        })
                    })
                    .transpose()?,
                NonZeroUsize::new(self.config.book_interval_ms).ok_or_else(|| {
                    ConfigError::range("book_interval_ms", "must be positive, was 0")
                })?,
                client_id,
                None,
            );
        }

        if let Some(qty) = self.pending_open_position_qty {
            let quote_ready = {
                let cache = self.cache();
                cache.quote(&instrument_id).is_some()
            };

            if self.config.open_position_on_first_quote
                && self.config.subscribe_quotes
                && !quote_ready
            {
                log::info!("Waiting for first quote before opening {instrument_id} position");
            } else {
                self.pending_open_position_qty = None;
                self.open_position(qty)?;
                self.open_position_submitted = true;
            }
        }

        Ok(())
    }

    pub(super) fn get_price_offset(&self, _instrument: &InstrumentAny) -> u64 {
        self.config.tob_offset_ticks
    }

    fn expire_time_from_delta(&self, mins: u64) -> UnixNanos {
        let current_ns = DataActorNative::core(&self.core).timestamp_ns();
        let delta = DurationNanos::try_from_mins(mins).unwrap_or(DurationNanos::MAX);
        current_ns.saturating_add(delta)
    }

    fn resolve_time_in_force(
        &self,
        tif_override: Option<TimeInForce>,
    ) -> (TimeInForce, Option<UnixNanos>) {
        match (tif_override, self.config.order_expire_time_delta_mins) {
            (Some(TimeInForce::Gtd), Some(mins)) => {
                (TimeInForce::Gtd, Some(self.expire_time_from_delta(mins)))
            }
            (Some(TimeInForce::Gtd), None) => {
                log_warn!(
                    "GTD time in force requires order_expire_time_delta_mins, falling back to GTC"
                );
                (TimeInForce::Gtc, None)
            }
            (Some(tif), _) => (tif, None),
            (None, Some(mins)) => (TimeInForce::Gtd, Some(self.expire_time_from_delta(mins))),
            (None, None) => (TimeInForce::Gtc, None),
        }
    }

    fn submit_pending_open_position(&mut self) {
        if self.instrument.is_none() {
            return;
        }

        let Some(qty) = self.pending_open_position_qty.take() else {
            return;
        };

        if let Err(e) = self.open_position(qty) {
            log::error!("Failed to submit pending open position: {e}");
        } else {
            self.open_position_submitted = true;
        }
    }

    pub(super) fn is_order_active(order: &OrderAny) -> bool {
        order.is_active_local() || order.is_inflight() || order.is_open()
    }

    pub(super) fn limit_order_is_one_shot(&self) -> bool {
        self.config.test_reject_post_only
            || self.config.limit_aggressive
            || self.config.order_expire_time_delta_mins.is_some()
            || matches!(
                self.config.limit_time_in_force,
                Some(TimeInForce::Ioc | TimeInForce::Fok)
            )
    }

    pub(super) fn stop_order_is_one_shot(&self) -> bool {
        self.config.order_expire_time_delta_mins.is_some()
            || matches!(
                self.config.stop_time_in_force,
                Some(TimeInForce::Ioc | TimeInForce::Fok)
            )
            || matches!(self.config.stop_order_type, OrderType::TrailingStopMarket)
    }

    pub(super) fn get_order_trigger_price(order: &OrderAny) -> Option<Price> {
        order.trigger_price()
    }

    fn modify_stop_order(
        &mut self,
        order: &OrderAny,
        trigger_price: Price,
        limit_price: Option<Price>,
    ) -> anyhow::Result<()> {
        let client_id = self.config.client_id;

        match order {
            OrderAny::StopMarket(_)
            | OrderAny::MarketIfTouched(_)
            | OrderAny::TrailingStopMarket(_) => self.modify_order(
                order.client_order_id(),
                None,
                None,
                Some(trigger_price),
                client_id,
                None,
            ),
            OrderAny::StopLimit(_) | OrderAny::LimitIfTouched(_) => self.modify_order(
                order.client_order_id(),
                None,
                limit_price,
                Some(trigger_price),
                client_id,
                None,
            ),
            _ => {
                log_warn!("Cannot modify order of type {:?}", order.order_type());
                Ok(())
            }
        }
    }

    /// Submit an order, applying `order_params` if configured.
    fn submit_order_apply_params(&mut self, order: OrderAny) -> anyhow::Result<()> {
        let client_id = self.config.client_id;
        if let Some(params) = &self.config.order_params {
            self.submit_order(order, None, client_id, Some(params.clone()))
        } else {
            self.submit_order(order, None, client_id, None)
        }
    }

    /// Maintain orders based on current market prices.
    pub(super) fn maintain_orders(
        &mut self,
        best_bid: impl Into<Option<Price>>,
        best_ask: impl Into<Option<Price>>,
    ) {
        if self.instrument.is_none() || self.config.dry_run {
            return;
        }

        let best_bid = best_bid.into();
        let best_ask = best_ask.into();
        if self.config.batch_submit_limit_pair
            && self.config.enable_limit_buys
            && self.config.enable_limit_sells
        {
            self.maintain_batch_limit_pair(best_bid, best_ask);
            return;
        }

        if self.config.enable_limit_buys {
            self.maintain_buy_orders(best_bid, best_ask);
        }

        if self.config.enable_limit_sells {
            self.maintain_sell_orders(best_bid, best_ask);
        }

        if self.config.enable_stop_buys {
            self.maintain_stop_buy_orders(best_bid, best_ask);
        }

        if self.config.enable_stop_sells {
            self.maintain_stop_sell_orders(best_bid, best_ask);
        }
    }

    /// Refreshes the locally-tracked order for `side` from the cache so that
    /// downstream checks (`venue_order_id()`, `is_pending_*`, status) see the
    /// latest event-driven state instead of the stale clone captured at submit.
    fn refresh_tracked_order(&mut self, side: OrderSide) {
        let cid = match side {
            OrderSide::Buy => self.buy_order.as_ref().map(OrderAny::client_order_id),
            OrderSide::Sell => self.sell_order.as_ref().map(OrderAny::client_order_id),
        };
        let Some(cid) = cid else {
            return;
        };
        let latest = self.cache().order(&cid);
        if let Some(latest) = latest {
            match side {
                OrderSide::Buy => self.buy_order = Some(latest),
                OrderSide::Sell => self.sell_order = Some(latest),
            }
        }
    }

    fn refresh_tracked_stop_order(&mut self, side: OrderSide) {
        let cid = match side {
            OrderSide::Buy => self.buy_stop_order.as_ref().map(OrderAny::client_order_id),
            OrderSide::Sell => self.sell_stop_order.as_ref().map(OrderAny::client_order_id),
        };
        let Some(cid) = cid else {
            return;
        };
        let latest = self.cache().order(&cid);
        if let Some(latest) = latest {
            match side {
                OrderSide::Buy => self.buy_stop_order = Some(latest),
                OrderSide::Sell => self.sell_stop_order = Some(latest),
            }
        }
    }

    /// Maintain buy limit orders.
    fn maintain_buy_orders(&mut self, best_bid: Option<Price>, best_ask: Option<Price>) {
        // Refresh from cache first so post-submit event state (venue_order_id,
        // status) is visible. Done before binding `&self.instrument` to avoid
        // holding an immutable borrow across the mutable refresh call.
        self.refresh_tracked_order(OrderSide::Buy);

        let Some(instrument) = &self.instrument else {
            return;
        };

        let Some(price) = self.limit_price(OrderSide::Buy, best_bid, best_ask) else {
            return;
        };

        let increment = instrument.price_increment();
        let precision = instrument.price_precision();

        if self.limit_order_maintenance_suppressed(OrderSide::Buy) {
            return;
        }

        let needs_new_order = match &self.buy_order {
            None => true,
            Some(order) => !Self::is_order_active(order) && !self.limit_order_is_one_shot(),
        };

        if needs_new_order {
            let result = if self.config.enable_brackets {
                self.submit_bracket_order(OrderSide::Buy, price)
            } else {
                self.submit_limit_order(OrderSide::Buy, price)
            };

            if let Err(e) = result {
                log::error!("Failed to submit buy order: {e}");
            }
        } else if let Some(order) = &self.buy_order
            && order.venue_order_id().is_some()
            && !order.is_pending_update()
            && !order.is_pending_cancel()
        {
            let client_id = self.config.client_id;

            // One-shot programmatic modify to exercise the adapter's modify-rejection
            // path (TC-E36). Uses a small price bump rather than waiting for drift.
            if self.config.test_modify_rejected && !self.modify_rejected_attempted {
                self.modify_rejected_attempted = true;
                let order_clone = order.clone();
                let bumped = clamp_price_to_range(
                    add_price_ticks(price, increment, 1, precision),
                    instrument,
                    self.config.clamp_to_instrument_price_range,
                );

                if let Err(e) = self.modify_order(
                    order_clone.client_order_id(),
                    None,
                    Some(bumped),
                    None,
                    client_id,
                    None,
                ) {
                    log::error!("Failed to submit test modify on buy order: {e}");
                }
                return;
            }

            if let Some(order_price) = order.price()
                && order_price < price
            {
                if self.config.modify_orders_to_maintain_tob_offset {
                    let order_clone = order.clone();

                    if let Err(e) = self.modify_order(
                        order_clone.client_order_id(),
                        None,
                        Some(price),
                        None,
                        client_id,
                        None,
                    ) {
                        log::error!("Failed to modify buy order: {e}");
                    }
                } else if self.config.cancel_replace_orders_to_maintain_tob_offset {
                    let client_order_id = order.client_order_id();
                    self.start_limit_order_cancel_replace(OrderSide::Buy, client_order_id, price);
                }
            }
        }
    }

    /// Maintain sell limit orders.
    fn maintain_sell_orders(&mut self, best_bid: Option<Price>, best_ask: Option<Price>) {
        // Refresh from cache before borrowing `&self.instrument`; see the
        // matching comment in `maintain_buy_orders`.
        self.refresh_tracked_order(OrderSide::Sell);

        let Some(instrument) = &self.instrument else {
            return;
        };

        let Some(price) = self.limit_price(OrderSide::Sell, best_bid, best_ask) else {
            return;
        };

        let increment = instrument.price_increment();
        let precision = instrument.price_precision();

        if self.limit_order_maintenance_suppressed(OrderSide::Sell) {
            return;
        }

        let needs_new_order = match &self.sell_order {
            None => true,
            Some(order) => !Self::is_order_active(order) && !self.limit_order_is_one_shot(),
        };

        if needs_new_order {
            let result = if self.config.enable_brackets {
                self.submit_bracket_order(OrderSide::Sell, price)
            } else {
                self.submit_limit_order(OrderSide::Sell, price)
            };

            if let Err(e) = result {
                log::error!("Failed to submit sell order: {e}");
            }
        } else if let Some(order) = &self.sell_order
            && order.venue_order_id().is_some()
            && !order.is_pending_update()
            && !order.is_pending_cancel()
        {
            let client_id = self.config.client_id;

            // One-shot programmatic modify (TC-E36); see maintain_buy_orders.
            if self.config.test_modify_rejected && !self.modify_rejected_attempted {
                self.modify_rejected_attempted = true;
                let order_clone = order.clone();
                let bumped = clamp_price_to_range(
                    sub_price_ticks(price, increment, 1, precision),
                    instrument,
                    self.config.clamp_to_instrument_price_range,
                );

                if let Err(e) = self.modify_order(
                    order_clone.client_order_id(),
                    None,
                    Some(bumped),
                    None,
                    client_id,
                    None,
                ) {
                    log::error!("Failed to submit test modify on sell order: {e}");
                }
                return;
            }

            if let Some(order_price) = order.price()
                && order_price > price
            {
                if self.config.modify_orders_to_maintain_tob_offset {
                    let order_clone = order.clone();

                    if let Err(e) = self.modify_order(
                        order_clone.client_order_id(),
                        None,
                        Some(price),
                        None,
                        client_id,
                        None,
                    ) {
                        log::error!("Failed to modify sell order: {e}");
                    }
                } else if self.config.cancel_replace_orders_to_maintain_tob_offset {
                    let client_order_id = order.client_order_id();
                    self.start_limit_order_cancel_replace(OrderSide::Sell, client_order_id, price);
                }
            }
        }
    }

    fn handle_limit_order_accepted(&mut self, client_order_id: ClientOrderId) {
        let Some(side) = self.limit_order_side_for_state(client_order_id) else {
            return;
        };

        match self.limit_order_maintenance_state(side) {
            LimitOrderMaintenanceState::AwaitingAcceptance { .. } => {
                self.refresh_tracked_order(side);
                if self.config.trigger_limit_order_maintenance_once {
                    self.trigger_limit_order_maintenance(side, client_order_id);
                } else {
                    self.set_limit_order_maintenance_state(
                        side,
                        LimitOrderMaintenanceState::Active { client_order_id },
                    );
                }
            }
            LimitOrderMaintenanceState::AwaitingReplacementAcceptance { price, .. } => {
                self.refresh_tracked_order(side);
                let accepted_at_expected_price = self
                    .tracked_limit_order(side)
                    .is_some_and(|order| order.price() == Some(price) && order.is_open());

                if !accepted_at_expected_price {
                    log::error!(
                        "Replacement {side} order {client_order_id} was accepted with unexpected state"
                    );
                    self.set_limit_order_maintenance_state(
                        side,
                        LimitOrderMaintenanceState::Failed,
                    );
                    return;
                }
                self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Completed);
            }
            _ => {}
        }
    }

    fn trigger_limit_order_maintenance(&mut self, side: OrderSide, client_order_id: ClientOrderId) {
        let Some(order_price) = self.tracked_limit_order(side).and_then(Order::price) else {
            log::error!("Accepted {side} limit order {client_order_id} has no price");
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            return;
        };
        let Some(price) = self.limit_order_trigger_price(side, order_price) else {
            log::error!(
                "Cannot find a different valid price for accepted {side} limit order {client_order_id}"
            );
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            return;
        };

        if self.config.modify_orders_to_maintain_tob_offset {
            self.set_limit_order_maintenance_state(
                side,
                LimitOrderMaintenanceState::AwaitingUpdate {
                    client_order_id,
                    price,
                },
            );

            if let Err(e) = self.modify_order(
                client_order_id,
                None,
                Some(price),
                None,
                self.config.client_id,
                None,
            ) {
                self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
                log::error!("Failed to submit one-shot {side} limit order modify: {e}");
            }
        } else if self.config.cancel_replace_orders_to_maintain_tob_offset {
            self.start_limit_order_cancel_replace(side, client_order_id, price);
        } else {
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            log::error!("No limit order maintenance mode configured for one-shot trigger");
        }
    }

    fn start_limit_order_cancel_replace(
        &mut self,
        side: OrderSide,
        client_order_id: ClientOrderId,
        replacement_price: Price,
    ) {
        let state = self.limit_order_maintenance_state(side);

        if !matches!(
            state,
            LimitOrderMaintenanceState::AwaitingAcceptance {
                client_order_id: expected,
            } | LimitOrderMaintenanceState::Active {
                client_order_id: expected,
            } if expected == client_order_id
        ) {
            return;
        }

        self.set_limit_order_maintenance_state(
            side,
            LimitOrderMaintenanceState::AwaitingCancel {
                client_order_id,
                replacement_price,
            },
        );

        if let Err(e) = self.cancel_order(client_order_id, self.config.client_id, None) {
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            log::error!("Failed to cancel {side} limit order for replacement: {e}");
        }
    }

    fn handle_limit_order_updated(
        &mut self,
        client_order_id: ClientOrderId,
        updated_price: Option<Price>,
    ) {
        let Some(side) = self.limit_order_side_for_state(client_order_id) else {
            return;
        };
        let LimitOrderMaintenanceState::AwaitingUpdate { price, .. } =
            self.limit_order_maintenance_state(side)
        else {
            return;
        };

        self.refresh_tracked_order(side);
        let updated_at_expected_price = updated_price == Some(price)
            && self
                .tracked_limit_order(side)
                .is_some_and(|order| order.price() == Some(price) && order.is_open());

        if !updated_at_expected_price {
            log::error!(
                "Updated {side} limit order {client_order_id} has unexpected price or state"
            );
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            return;
        }
        self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Completed);
    }

    fn handle_limit_order_canceled(&mut self, client_order_id: ClientOrderId) {
        let Some(side) = self.limit_order_side_for_state(client_order_id) else {
            return;
        };
        let LimitOrderMaintenanceState::AwaitingCancel {
            replacement_price, ..
        } = self.limit_order_maintenance_state(side)
        else {
            self.handle_limit_order_closed(client_order_id);
            return;
        };

        self.refresh_tracked_order(side);
        let Some(leaves_qty) = self
            .tracked_limit_order(side)
            .filter(|order| order.client_order_id() == client_order_id)
            .map(Order::leaves_qty)
        else {
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            log::error!("Canceled {side} limit order {client_order_id} is not tracked");
            return;
        };

        if leaves_qty.is_zero() {
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            log::warn!(
                "Canceled {side} limit order {client_order_id} has no remaining quantity to replace"
            );
            return;
        }

        if let Err(e) = self.submit_limit_order_replacement(side, replacement_price, leaves_qty) {
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
            log::error!("Failed to submit replacement {side} limit order: {e}");
        }
    }

    fn finish_limit_order_maintenance(&mut self, client_order_id: ClientOrderId) {
        let Some(side) = self.limit_order_side_for_state(client_order_id) else {
            return;
        };

        if matches!(
            self.limit_order_maintenance_state(side),
            LimitOrderMaintenanceState::AwaitingUpdate { .. }
                | LimitOrderMaintenanceState::AwaitingCancel { .. }
                | LimitOrderMaintenanceState::AwaitingReplacementAcceptance { .. }
        ) {
            self.set_limit_order_maintenance_state(side, LimitOrderMaintenanceState::Failed);
        }
    }

    fn handle_limit_order_closed(&mut self, client_order_id: ClientOrderId) {
        let Some(side) = self.limit_order_side_for_state(client_order_id) else {
            return;
        };
        self.refresh_tracked_order(side);
        let state = match self.limit_order_maintenance_state(side) {
            LimitOrderMaintenanceState::AwaitingAcceptance { .. }
            | LimitOrderMaintenanceState::Active { .. } => LimitOrderMaintenanceState::Ready,
            LimitOrderMaintenanceState::AwaitingUpdate { .. }
            | LimitOrderMaintenanceState::AwaitingCancel { .. }
            | LimitOrderMaintenanceState::AwaitingReplacementAcceptance { .. } => {
                LimitOrderMaintenanceState::Failed
            }
            state => state,
        };
        self.set_limit_order_maintenance_state(side, state);
    }

    fn limit_order_trigger_price(&self, side: OrderSide, order_price: Price) -> Option<Price> {
        let instrument = self.instrument.as_ref()?;
        if instrument.tick_scheme().is_some() {
            return instrument
                .next_price_from_decimal(side, order_price.as_decimal(), 1)
                .filter(Price::is_positive);
        }

        let increment = instrument.price_increment();
        let precision = instrument.price_precision();
        let passive = match side {
            OrderSide::Buy => sub_price_ticks(order_price, increment, 1, precision),
            OrderSide::Sell => add_price_ticks(order_price, increment, 1, precision),
        };
        let passive = clamp_price_to_range(passive, instrument, true);
        if passive != order_price {
            return Some(passive);
        }

        let aggressive = match side {
            OrderSide::Buy => add_price_ticks(order_price, increment, 1, precision),
            OrderSide::Sell => sub_price_ticks(order_price, increment, 1, precision),
        };
        let aggressive = clamp_price_to_range(aggressive, instrument, true);
        (aggressive != order_price).then_some(aggressive)
    }

    fn limit_order_maintenance_suppressed(&self, side: OrderSide) -> bool {
        let state = self.limit_order_maintenance_state(side);
        matches!(
            state,
            LimitOrderMaintenanceState::AwaitingUpdate { .. }
                | LimitOrderMaintenanceState::AwaitingCancel { .. }
                | LimitOrderMaintenanceState::AwaitingReplacementAcceptance { .. }
        ) || (self.config.trigger_limit_order_maintenance_once
            && matches!(
                state,
                LimitOrderMaintenanceState::Completed | LimitOrderMaintenanceState::Failed
            ))
    }

    fn limit_order_side_for_state(&self, client_order_id: ClientOrderId) -> Option<OrderSide> {
        [OrderSide::Buy, OrderSide::Sell].into_iter().find(|side| {
            self.limit_order_maintenance_state(*side).client_order_id() == Some(client_order_id)
        })
    }

    const fn limit_order_maintenance_state(&self, side: OrderSide) -> LimitOrderMaintenanceState {
        match side {
            OrderSide::Buy => self.buy_limit_maintenance_state,
            OrderSide::Sell => self.sell_limit_maintenance_state,
        }
    }

    fn set_limit_order_maintenance_state(
        &mut self,
        side: OrderSide,
        state: LimitOrderMaintenanceState,
    ) {
        match side {
            OrderSide::Buy => self.buy_limit_maintenance_state = state,
            OrderSide::Sell => self.sell_limit_maintenance_state = state,
        }
    }

    fn tracked_limit_order(&self, side: OrderSide) -> Option<&OrderAny> {
        match side {
            OrderSide::Buy => self.buy_order.as_ref(),
            OrderSide::Sell => self.sell_order.as_ref(),
        }
    }

    /// Submits a buy and sell limit order as an order list (batch).
    fn maintain_batch_limit_pair(&mut self, best_bid: Option<Price>, best_ask: Option<Price>) {
        // Same rationale as the non-batch path: refresh from cache so the
        // active-order check sees the latest status. Done before binding
        // `&self.instrument` to avoid an immutable-vs-mutable borrow conflict.
        self.refresh_tracked_order(OrderSide::Buy);
        self.refresh_tracked_order(OrderSide::Sell);

        let Some(instrument) = &self.instrument else {
            return;
        };

        let buy_needs = match &self.buy_order {
            None => true,
            Some(order) => !Self::is_order_active(order) && !self.limit_order_is_one_shot(),
        };
        let sell_needs = match &self.sell_order {
            None => true,
            Some(order) => !Self::is_order_active(order) && !self.limit_order_is_one_shot(),
        };

        if !buy_needs || !sell_needs {
            return;
        }

        let Some(buy_price) = self.limit_price(OrderSide::Buy, best_bid, best_ask) else {
            return;
        };

        let Some(sell_price) = self.limit_price(OrderSide::Sell, best_bid, best_ask) else {
            return;
        };

        let quantity = instrument.make_qty_from_decimal(self.config.order_qty.as_decimal(), None);
        let (time_in_force, expire_time) =
            self.resolve_time_in_force(self.config.limit_time_in_force);
        let instrument_id = self.config.instrument_id;
        let post_only = self.config.use_post_only || self.config.test_reject_post_only;
        let quote_quantity = self.config.use_quote_quantity;
        let display_qty = self.config.order_display_qty;
        let emulation_trigger = self.config.emulation_trigger;

        let buy_order = self.order_factory().limit(
            instrument_id,
            OrderSide::Buy,
            quantity,
            buy_price,
            Some(time_in_force),
            expire_time,
            Some(post_only),
            None,
            Some(quote_quantity),
            display_qty,
            emulation_trigger,
            None,
            None,
            None,
            None,
            None,
        );

        let sell_order = self.order_factory().limit(
            instrument_id,
            OrderSide::Sell,
            quantity,
            sell_price,
            Some(time_in_force),
            expire_time,
            Some(post_only),
            None,
            Some(quote_quantity),
            display_qty,
            emulation_trigger,
            None,
            None,
            None,
            None,
            None,
        );

        self.buy_order = Some(buy_order.clone());
        self.sell_order = Some(sell_order.clone());

        let client_id = self.config.client_id;
        let params = self.config.order_params.clone();
        if let Err(e) = self.submit_order_list(vec![buy_order, sell_order], None, client_id, params)
        {
            log::error!("Failed to submit batch limit pair: {e}");
        }
    }

    fn limit_price(
        &self,
        side: OrderSide,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> Option<Price> {
        let instrument = self.instrument.as_ref()?;
        let offset_ticks = self.price_offset?;
        let increment = instrument.price_increment();
        let precision = instrument.price_precision();
        let cross_spread = self.config.test_reject_post_only || self.config.limit_aggressive;

        let round_down = matches!(
            (side, cross_spread),
            (OrderSide::Buy, false) | (OrderSide::Sell, true)
        );

        let reference_price = if round_down { best_bid? } else { best_ask? };
        let price = if round_down {
            sub_price_ticks(reference_price, increment, offset_ticks, precision)
        } else {
            add_price_ticks(reference_price, increment, offset_ticks, precision)
        };

        let clamp = self.config.clamp_to_instrument_price_range;
        let price = clamp_price_to_range(price, instrument, clamp);
        let use_tick_scheme =
            self.config.trigger_limit_order_maintenance_once && instrument.tick_scheme().is_some();
        let clamped_zero = clamp && price.is_zero() && instrument.min_price() == Some(price);
        if !(price.is_positive() || use_tick_scheme && clamped_zero) {
            log_warn!("Skipping {side} limit order with non-positive price {price}");
            return None;
        }

        if use_tick_scheme {
            let grid_side = if round_down {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            };

            return initial_one_shot_limit_price(
                instrument,
                side,
                grid_side,
                price,
                reference_price,
                clamp,
            );
        }

        Some(price)
    }

    /// Maintain stop buy orders.
    fn maintain_stop_buy_orders(&mut self, best_bid: Option<Price>, best_ask: Option<Price>) {
        self.refresh_tracked_stop_order(OrderSide::Buy);

        // Avoid churn: leave a rejected/denied stop alone (no resubmit or modify)
        if let Some(order) = self.buy_stop_order.as_ref()
            && matches!(order.status(), OrderStatus::Rejected | OrderStatus::Denied)
        {
            return;
        }

        let Some(instrument) = &self.instrument else {
            return;
        };

        let increment = instrument.price_increment();
        let precision = instrument.price_precision();
        let stop_offset_ticks = self.config.stop_offset_ticks;

        // Determine trigger price based on order type
        let unclamped_trigger_price = if matches!(
            self.config.stop_order_type,
            OrderType::LimitIfTouched | OrderType::MarketIfTouched | OrderType::TrailingStopMarket
        ) {
            // IF_TOUCHED and trailing-stop buy: place BELOW market
            best_bid.map(|bid| sub_price_ticks(bid, increment, stop_offset_ticks, precision))
        } else {
            // STOP buy orders are placed ABOVE the market (stop loss on short)
            best_ask.map(|ask| add_price_ticks(ask, increment, stop_offset_ticks, precision))
        };

        let Some(unclamped_trigger_price) = unclamped_trigger_price else {
            return;
        };
        let clamp = self.config.clamp_to_instrument_price_range;
        let trigger_price = clamp_price_to_range(unclamped_trigger_price, instrument, clamp);

        // Calculate limit price if needed
        let limit_price = if matches!(
            self.config.stop_order_type,
            OrderType::StopLimit | OrderType::LimitIfTouched
        ) {
            let unclamped_limit_price = self
                .config
                .stop_limit_offset_ticks
                .map_or(trigger_price, |ticks| {
                    add_price_ticks(trigger_price, increment, ticks, precision)
                });

            Some(clamp_price_to_range(
                unclamped_limit_price,
                instrument,
                clamp,
            ))
        } else {
            None
        };

        if let Some(replacement) = &mut self.buy_stop_replacement {
            replacement.trigger_price = trigger_price;
            replacement.limit_price = limit_price;
            return;
        }

        let needs_new_order = match &self.buy_stop_order {
            None => true,
            Some(order) => !Self::is_order_active(order) && !self.stop_order_is_one_shot(),
        };

        if needs_new_order {
            if let Err(e) = self.submit_stop_order(OrderSide::Buy, trigger_price, limit_price) {
                log::error!("Failed to submit buy stop order: {e}");
            }
        } else if let Some(order) = &self.buy_stop_order
            && order.venue_order_id().is_some()
            && !order.is_pending_update()
            && !order.is_pending_cancel()
        {
            let current_trigger = Self::get_order_trigger_price(order);
            if current_trigger.is_some() && current_trigger != Some(trigger_price) {
                if self.config.modify_stop_orders_to_maintain_offset {
                    let order_clone = order.clone();
                    if let Err(e) = self.modify_stop_order(&order_clone, trigger_price, limit_price)
                    {
                        log::error!("Failed to modify buy stop order: {e}");
                    }
                } else if self.config.cancel_replace_stop_orders_to_maintain_offset
                    && !self.buy_stop_cancel_replace_attempted
                {
                    let client_order_id = order.client_order_id();
                    self.start_stop_order_cancel_replace(
                        OrderSide::Buy,
                        client_order_id,
                        trigger_price,
                        limit_price,
                    );
                }
            }
        }
    }

    /// Maintain stop sell orders.
    fn maintain_stop_sell_orders(&mut self, best_bid: Option<Price>, best_ask: Option<Price>) {
        self.refresh_tracked_stop_order(OrderSide::Sell);

        // Avoid churn: leave a rejected/denied stop alone (no resubmit or modify)
        if let Some(order) = self.sell_stop_order.as_ref()
            && matches!(order.status(), OrderStatus::Rejected | OrderStatus::Denied)
        {
            return;
        }

        let Some(instrument) = &self.instrument else {
            return;
        };

        let increment = instrument.price_increment();
        let precision = instrument.price_precision();
        let stop_offset_ticks = self.config.stop_offset_ticks;

        // Determine trigger price based on order type
        let unclamped_trigger_price = if matches!(
            self.config.stop_order_type,
            OrderType::LimitIfTouched | OrderType::MarketIfTouched | OrderType::TrailingStopMarket
        ) {
            // IF_TOUCHED and trailing-stop sell: place ABOVE market
            best_ask.map(|ask| add_price_ticks(ask, increment, stop_offset_ticks, precision))
        } else {
            // STOP sell orders are placed BELOW the market (stop loss on long)
            best_bid.map(|bid| sub_price_ticks(bid, increment, stop_offset_ticks, precision))
        };

        let Some(unclamped_trigger_price) = unclamped_trigger_price else {
            return;
        };
        let clamp = self.config.clamp_to_instrument_price_range;
        let trigger_price = clamp_price_to_range(unclamped_trigger_price, instrument, clamp);

        // Calculate limit price if needed
        let limit_price = if matches!(
            self.config.stop_order_type,
            OrderType::StopLimit | OrderType::LimitIfTouched
        ) {
            let unclamped_limit_price = self
                .config
                .stop_limit_offset_ticks
                .map_or(trigger_price, |ticks| {
                    sub_price_ticks(trigger_price, increment, ticks, precision)
                });

            Some(clamp_price_to_range(
                unclamped_limit_price,
                instrument,
                clamp,
            ))
        } else {
            None
        };

        if let Some(replacement) = &mut self.sell_stop_replacement {
            replacement.trigger_price = trigger_price;
            replacement.limit_price = limit_price;
            return;
        }

        let needs_new_order = match &self.sell_stop_order {
            None => true,
            Some(order) => !Self::is_order_active(order) && !self.stop_order_is_one_shot(),
        };

        if needs_new_order {
            if let Err(e) = self.submit_stop_order(OrderSide::Sell, trigger_price, limit_price) {
                log::error!("Failed to submit sell stop order: {e}");
            }
        } else if let Some(order) = &self.sell_stop_order
            && order.venue_order_id().is_some()
            && !order.is_pending_update()
            && !order.is_pending_cancel()
        {
            let current_trigger = Self::get_order_trigger_price(order);
            if current_trigger.is_some() && current_trigger != Some(trigger_price) {
                if self.config.modify_stop_orders_to_maintain_offset {
                    let order_clone = order.clone();
                    if let Err(e) = self.modify_stop_order(&order_clone, trigger_price, limit_price)
                    {
                        log::error!("Failed to modify sell stop order: {e}");
                    }
                } else if self.config.cancel_replace_stop_orders_to_maintain_offset
                    && !self.sell_stop_cancel_replace_attempted
                {
                    let client_order_id = order.client_order_id();
                    self.start_stop_order_cancel_replace(
                        OrderSide::Sell,
                        client_order_id,
                        trigger_price,
                        limit_price,
                    );
                }
            }
        }
    }

    fn start_stop_order_cancel_replace(
        &mut self,
        side: OrderSide,
        client_order_id: ClientOrderId,
        trigger_price: Price,
        limit_price: Option<Price>,
    ) {
        let replacement = Some(StopOrderReplacement {
            client_order_id,
            trigger_price,
            limit_price,
        });

        match side {
            OrderSide::Buy => {
                self.buy_stop_cancel_replace_attempted = true;
                self.buy_stop_replacement = replacement;
            }
            OrderSide::Sell => {
                self.sell_stop_cancel_replace_attempted = true;
                self.sell_stop_replacement = replacement;
            }
        }

        if let Err(e) = self.cancel_order(client_order_id, self.config.client_id, None) {
            self.clear_stop_order_replacement(client_order_id);
            log::error!("Failed to cancel {side} stop order for replacement: {e}");
        }
    }

    fn handle_stop_order_canceled(&mut self, event: &OrderCanceled) {
        let client_order_id = event.client_order_id;

        let replacement = [
            (OrderSide::Buy, &mut self.buy_stop_replacement),
            (OrderSide::Sell, &mut self.sell_stop_replacement),
        ]
        .into_iter()
        .find_map(|(side, pending)| {
            if pending
                .as_ref()
                .is_some_and(|replacement| replacement.client_order_id == client_order_id)
            {
                if event.reconciliation {
                    log::error!(
                        "Cannot complete {side} stop cancel-replace from a reconciliation event for {client_order_id}, replacement remains pending"
                    );
                    return None;
                }

                pending.take().map(|replacement| (side, replacement))
            } else {
                None
            }
        });

        let Some((side, replacement)) = replacement else {
            return;
        };

        let Some((quantity, quote_quantity)) = self
            .cache()
            .order(&client_order_id)
            .map(|order| (order.leaves_qty(), order.is_quote_quantity()))
        else {
            log::error!("Canceled {side} stop order {client_order_id} is not cached");
            return;
        };

        if quantity.is_zero() {
            return;
        }

        if let Err(e) = self.submit_stop_order_with_qty(
            side,
            quantity,
            replacement.trigger_price,
            replacement.limit_price,
            quote_quantity,
        ) {
            log::error!("Failed to submit replacement {side} stop order: {e}");
        }
    }

    fn clear_stop_order_replacement(&mut self, client_order_id: ClientOrderId) {
        for pending in [
            &mut self.buy_stop_replacement,
            &mut self.sell_stop_replacement,
        ] {
            if pending
                .as_ref()
                .is_some_and(|replacement| replacement.client_order_id == client_order_id)
            {
                *pending = None;
            }
        }
    }

    /// Submit a limit order.
    ///
    /// # Errors
    ///
    /// Returns an error if order creation or submission fails.
    pub(super) fn submit_limit_order(
        &mut self,
        order_side: OrderSide,
        price: Price,
    ) -> anyhow::Result<()> {
        let Some(instrument) = self.instrument.as_ref() else {
            anyhow::bail!("No instrument loaded");
        };

        let quantity = instrument.make_qty_from_decimal(self.config.order_qty.as_decimal(), None);

        let Some(order) = self.create_tracked_limit_order(order_side, price, quantity)? else {
            return Ok(());
        };
        let client_order_id = order.client_order_id();
        self.arm_limit_order_maintenance(order_side, client_order_id);

        if let Err(e) = self.submit_order_apply_params(order) {
            self.handle_limit_order_closed(client_order_id);
            return Err(e);
        }
        Ok(())
    }

    fn submit_limit_order_replacement(
        &mut self,
        order_side: OrderSide,
        price: Price,
        quantity: Quantity,
    ) -> anyhow::Result<()> {
        let Some(order) = self.create_tracked_limit_order(order_side, price, quantity)? else {
            anyhow::bail!("Replacement {order_side} limit order was not created");
        };
        let client_order_id = order.client_order_id();
        self.set_limit_order_maintenance_state(
            order_side,
            LimitOrderMaintenanceState::AwaitingReplacementAcceptance {
                client_order_id,
                price,
            },
        );
        self.submit_order_apply_params(order)
    }

    fn create_tracked_limit_order(
        &mut self,
        order_side: OrderSide,
        price: Price,
        quantity: Quantity,
    ) -> anyhow::Result<Option<OrderAny>> {
        if self.instrument.is_none() {
            anyhow::bail!("No instrument loaded");
        }

        if self.config.dry_run {
            log_warn!("Dry run, skipping create {order_side:?} order");
            return Ok(None);
        }

        if order_side == OrderSide::Buy && !self.config.enable_limit_buys {
            log_warn!("BUY orders not enabled, skipping");
            return Ok(None);
        } else if order_side == OrderSide::Sell && !self.config.enable_limit_sells {
            log_warn!("SELL orders not enabled, skipping");
            return Ok(None);
        }

        let (time_in_force, expire_time) =
            self.resolve_time_in_force(self.config.limit_time_in_force);

        let instrument_id = self.config.instrument_id;
        let post_only = self.config.use_post_only || self.config.test_reject_post_only;
        let quote_quantity = self.config.use_quote_quantity;
        let display_qty = self
            .config
            .order_display_qty
            .map(|display_qty| display_qty.min(quantity));
        let emulation_trigger = self.config.emulation_trigger;

        let order = self.order_factory().limit(
            instrument_id,
            order_side,
            quantity,
            price,
            Some(time_in_force),
            expire_time,
            Some(post_only),
            None, // reduce_only
            Some(quote_quantity),
            display_qty,
            emulation_trigger,
            None, // trigger_instrument_id
            None, // exec_algorithm_id
            None, // exec_algorithm_params
            None, // tags
            None, // client_order_id
        );

        if order_side == OrderSide::Buy {
            self.buy_order = Some(order.clone());
        } else {
            self.sell_order = Some(order.clone());
        }

        Ok(Some(order))
    }

    fn arm_limit_order_maintenance(&mut self, side: OrderSide, client_order_id: ClientOrderId) {
        if matches!(
            self.limit_order_maintenance_state(side),
            LimitOrderMaintenanceState::Ready
                | LimitOrderMaintenanceState::AwaitingAcceptance { .. }
                | LimitOrderMaintenanceState::Active { .. }
        ) {
            self.set_limit_order_maintenance_state(
                side,
                LimitOrderMaintenanceState::AwaitingAcceptance { client_order_id },
            );
        }
    }

    /// Submit a stop order.
    ///
    /// # Errors
    ///
    /// Returns an error if order creation or submission fails.
    pub(super) fn submit_stop_order(
        &mut self,
        order_side: OrderSide,
        trigger_price: Price,
        limit_price: Option<Price>,
    ) -> anyhow::Result<()> {
        let Some(instrument) = &self.instrument else {
            anyhow::bail!("No instrument loaded");
        };

        if self.config.dry_run {
            log_warn!("Dry run, skipping create {order_side:?} stop order");
            return Ok(());
        }

        if order_side == OrderSide::Buy && !self.config.enable_stop_buys {
            log_warn!("BUY stop orders not enabled, skipping");
            return Ok(());
        } else if order_side == OrderSide::Sell && !self.config.enable_stop_sells {
            log_warn!("SELL stop orders not enabled, skipping");
            return Ok(());
        }

        let quantity = instrument.make_qty_from_decimal(self.config.order_qty.as_decimal(), None);

        self.submit_stop_order_with_qty(
            order_side,
            quantity,
            trigger_price,
            limit_price,
            self.config.use_quote_quantity,
        )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "stop order submission covers all supported stop order scenarios"
    )]
    fn submit_stop_order_with_qty(
        &mut self,
        order_side: OrderSide,
        quantity: Quantity,
        trigger_price: Price,
        limit_price: Option<Price>,
        quote_quantity: bool,
    ) -> anyhow::Result<()> {
        let (time_in_force, expire_time) =
            self.resolve_time_in_force(self.config.stop_time_in_force);

        let instrument_id = self.config.instrument_id;
        let trigger_type = self.config.stop_trigger_type;
        let display_qty = self
            .config
            .order_display_qty
            .map(|display_qty| display_qty.min(quantity));
        let emulation_trigger = self.config.emulation_trigger;
        let stop_order_type = self.config.stop_order_type;
        let trailing_offset = self.config.trailing_offset;
        let trailing_offset_type = self.config.trailing_offset_type;

        let mut factory = self.order_factory();

        let mut order: OrderAny = match stop_order_type {
            OrderType::StopMarket => factory.stop_market(
                instrument_id,
                order_side,
                quantity,
                trigger_price,
                Some(trigger_type),
                Some(time_in_force),
                expire_time,
                None, // reduce_only
                Some(quote_quantity),
                None, // display_qty
                emulation_trigger,
                None, // trigger_instrument_id
                None, // exec_algorithm_id
                None, // exec_algorithm_params
                None, // tags
                None, // client_order_id
            ),
            OrderType::StopLimit => {
                let Some(limit_price) = limit_price else {
                    anyhow::bail!("STOP_LIMIT order requires limit_price");
                };
                factory.stop_limit(
                    instrument_id,
                    order_side,
                    quantity,
                    limit_price,
                    trigger_price,
                    Some(trigger_type),
                    Some(time_in_force),
                    expire_time,
                    None, // post_only
                    None, // reduce_only
                    Some(quote_quantity),
                    display_qty,
                    emulation_trigger,
                    None, // trigger_instrument_id
                    None, // exec_algorithm_id
                    None, // exec_algorithm_params
                    None, // tags
                    None, // client_order_id
                )
            }
            OrderType::MarketIfTouched => factory.market_if_touched(
                instrument_id,
                order_side,
                quantity,
                trigger_price,
                Some(trigger_type),
                Some(time_in_force),
                expire_time,
                None, // reduce_only
                Some(quote_quantity),
                emulation_trigger,
                None, // trigger_instrument_id
                None, // exec_algorithm_id
                None, // exec_algorithm_params
                None, // tags
                None, // client_order_id
            ),
            OrderType::LimitIfTouched => {
                let Some(limit_price) = limit_price else {
                    anyhow::bail!("LIMIT_IF_TOUCHED order requires limit_price");
                };
                factory.limit_if_touched(
                    instrument_id,
                    order_side,
                    quantity,
                    limit_price,
                    trigger_price,
                    Some(trigger_type),
                    Some(time_in_force),
                    expire_time,
                    None, // post_only
                    None, // reduce_only
                    Some(quote_quantity),
                    display_qty,
                    emulation_trigger,
                    None, // trigger_instrument_id
                    None, // exec_algorithm_id
                    None, // exec_algorithm_params
                    None, // tags
                    None, // client_order_id
                )
            }
            OrderType::TrailingStopMarket => {
                let Some(trailing_offset) = trailing_offset else {
                    anyhow::bail!("TRAILING_STOP_MARKET order requires trailing_offset config");
                };
                factory.trailing_stop_market(
                    instrument_id,
                    order_side,
                    quantity,
                    trailing_offset,
                    Some(trailing_offset_type),
                    None,
                    Some(trigger_price),
                    Some(trigger_type),
                    Some(time_in_force),
                    expire_time,
                    None, // reduce_only
                    Some(quote_quantity),
                    None, // display_qty
                    emulation_trigger,
                    None, // trigger_instrument_id
                    None, // exec_algorithm_id
                    None, // exec_algorithm_params
                    None, // tags
                    None, // client_order_id
                )
            }
            _ => {
                anyhow::bail!("Unknown stop order type: {stop_order_type:?}");
            }
        };
        drop(factory);

        if let OrderAny::TrailingStopMarket(order) = &mut order {
            order.activation_price = Some(trigger_price);
        }

        if order_side == OrderSide::Buy {
            self.buy_stop_order = Some(order.clone());
        } else {
            self.sell_stop_order = Some(order.clone());
        }

        self.submit_order_apply_params(order)
    }

    /// Submit a bracket order (entry with stop-loss and take-profit).
    ///
    /// # Errors
    ///
    /// Returns an error if order creation or submission fails.
    #[expect(
        clippy::too_many_lines,
        reason = "bracket validation and linked entry, stop-loss, and take-profit construction stay together"
    )]
    pub(super) fn submit_bracket_order(
        &mut self,
        order_side: OrderSide,
        entry_price: Price,
    ) -> anyhow::Result<()> {
        let Some(instrument) = &self.instrument else {
            anyhow::bail!("No instrument loaded");
        };

        if self.config.dry_run {
            log_warn!("Dry run, skipping create {order_side:?} bracket order");
            return Ok(());
        }

        if self.config.bracket_entry_order_type != OrderType::Limit {
            anyhow::bail!(
                "Only Limit entry orders are supported for brackets, was {:?}",
                self.config.bracket_entry_order_type
            );
        }

        anyhow::ensure!(
            matches!(
                self.config.bracket_contingency_type,
                ContingencyType::Oco | ContingencyType::Ouo
            ),
            "Bracket exits require OCO or OUO contingency, was {:?}",
            self.config.bracket_contingency_type
        );
        anyhow::ensure!(
            matches!(
                self.config.bracket_tp_order_type,
                OrderType::Limit | OrderType::MarketIfTouched | OrderType::LimitIfTouched
            ),
            "Bracket take-profit requires LIMIT, MARKET_IF_TOUCHED, or LIMIT_IF_TOUCHED, was {:?}",
            self.config.bracket_tp_order_type
        );

        if order_side == OrderSide::Buy && !self.config.enable_limit_buys {
            log_warn!("BUY orders not enabled, skipping bracket");
            return Ok(());
        } else if order_side == OrderSide::Sell && !self.config.enable_limit_sells {
            log_warn!("SELL orders not enabled, skipping bracket");
            return Ok(());
        }

        if matches!(
            (
                self.config.limit_time_in_force,
                self.config.order_expire_time_delta_mins
            ),
            (Some(TimeInForce::Gtd), _) | (None, Some(_))
        ) {
            anyhow::bail!("GTD time in force not supported for bracket take-profit legs");
        }

        let (time_in_force, expire_time) =
            self.resolve_time_in_force(self.config.limit_time_in_force);
        let sl_time_in_force = self.config.stop_time_in_force.unwrap_or(TimeInForce::Gtc);
        if sl_time_in_force == TimeInForce::Gtd {
            anyhow::bail!("GTD time in force not supported for bracket stop-loss legs");
        }

        let quantity = instrument.make_qty_from_decimal(self.config.order_qty.as_decimal(), None);
        let increment = instrument.price_increment();
        let precision = instrument.price_precision();
        let bracket_offset_ticks = self.config.bracket_offset_ticks;

        let (unclamped_tp_price, unclamped_sl_trigger_price) = match order_side {
            OrderSide::Buy => {
                let tp = add_price_ticks(entry_price, increment, bracket_offset_ticks, precision);
                let sl = sub_price_ticks(entry_price, increment, bracket_offset_ticks, precision);
                (tp, sl)
            }
            OrderSide::Sell => {
                let tp = sub_price_ticks(entry_price, increment, bracket_offset_ticks, precision);
                let sl = add_price_ticks(entry_price, increment, bracket_offset_ticks, precision);
                (tp, sl)
            }
        };
        let clamp = self.config.clamp_to_instrument_price_range;
        let tp_price = clamp_price_to_range(unclamped_tp_price, instrument, clamp);
        let sl_trigger_price = clamp_price_to_range(unclamped_sl_trigger_price, instrument, clamp);

        let entry_post_only = self.config.use_post_only || self.config.test_reject_post_only;
        let instrument_id = self.config.instrument_id;
        let quote_quantity = self.config.use_quote_quantity;
        let emulation_trigger = self.config.emulation_trigger;
        let stop_trigger_type = self.config.stop_trigger_type;
        let contingency_type = self.config.bracket_contingency_type;
        let tp_order_type = self.config.bracket_tp_order_type;
        let orders = self
            .order_factory()
            .bracket()
            .instrument_id(instrument_id)
            .order_side(order_side)
            .quantity(quantity)
            .quote_quantity(quote_quantity)
            .contingency_type(contingency_type)
            .entry_order_type(OrderType::Limit)
            .entry_price(entry_price)
            .time_in_force(time_in_force)
            .entry_post_only(entry_post_only)
            .maybe_emulation_trigger(emulation_trigger)
            .maybe_expire_time(expire_time)
            .tp_order_type(tp_order_type)
            .tp_price(tp_price)
            .tp_trigger_price(tp_price)
            .tp_post_only(entry_post_only)
            .tp_time_in_force(time_in_force)
            .sl_trigger_price(sl_trigger_price)
            .sl_trigger_type(stop_trigger_type)
            .sl_time_in_force(sl_time_in_force)
            .call();

        let entry_order = &orders[0];
        if order_side == OrderSide::Buy {
            self.buy_order = Some(entry_order.clone());
        } else {
            self.sell_order = Some(entry_order.clone());
        }

        self.arm_limit_order_maintenance(order_side, entry_order.client_order_id());

        let client_id = self.config.client_id;
        if let Some(params) = &self.config.order_params {
            self.submit_order_list(orders, None, client_id, Some(params.clone()))
        } else {
            self.submit_order_list(orders, None, client_id, None)
        }
    }

    fn close_positions_on_stop(
        &mut self,
        strategy_id: StrategyId,
        time_in_force: Option<TimeInForce>,
    ) -> anyhow::Result<()> {
        let instrument_id = self.config.instrument_id;
        let client_id = self.config.client_id;
        let reduce_only = Some(self.config.reduce_only_on_stop);
        let Some(precision) = self.config.close_positions_qty_precision else {
            return self.close_all_positions(
                instrument_id,
                None,
                client_id,
                None,
                time_in_force,
                reduce_only,
                None,
                None,
            );
        };

        let positions =
            self.cache()
                .positions_open(None, Some(&instrument_id), Some(&strategy_id), None, None);

        if positions.is_empty() {
            log::info!("No {instrument_id} open positions to close");
            return Ok(());
        }

        log::info!(
            "Closing {} open position{}",
            positions.len(),
            if positions.len() == 1 { "" } else { "s" },
        );

        for position in positions {
            let position_id = position.id;
            let (close_quantity, residual) = split_position_quantity(position.quantity, precision)?;

            if close_quantity.is_zero() {
                log_warn!(
                    "Position {position_id} has no venue-fillable close quantity at {precision}-decimal precision; exact residual remains {residual}"
                );
                continue;
            }

            if residual > Decimal::ZERO {
                log_warn!(
                    "Position {position_id} close quantity {close_quantity} leaves exact residual {residual} after a full fill"
                );
            }

            let Some(closing_side) = OrderCore::closing_side(position.side) else {
                continue;
            };
            let order = self.order_factory().market(
                position.instrument_id,
                closing_side,
                close_quantity,
                time_in_force,
                reduce_only,
                None,
                None,
                None,
                None,
                None,
            );

            self.submit_order(order, Some(position_id), client_id, None)?;
        }

        Ok(())
    }

    /// Open a position with a market order.
    ///
    /// # Errors
    ///
    /// Returns an error if order creation or submission fails.
    pub(super) fn open_position(&mut self, net_qty: Decimal) -> anyhow::Result<()> {
        let Some(instrument) = &self.instrument else {
            anyhow::bail!("No instrument loaded");
        };

        if self.config.dry_run {
            log_warn!("Dry run, skipping open position");
            return Ok(());
        }

        if net_qty == Decimal::ZERO {
            log_warn!("Open position with zero quantity, skipping");
            return Ok(());
        }

        let order_side = if net_qty > Decimal::ZERO {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };

        let quantity = instrument.make_qty_from_decimal(net_qty.abs(), None);

        // Test reduce_only rejection by setting reduce_only on open position order
        let reduce_only = if self.config.test_reject_reduce_only {
            Some(true)
        } else {
            None
        };
        let instrument_id = self.config.instrument_id;
        let time_in_force = self.config.open_position_time_in_force;
        let quote_quantity = self.config.use_quote_quantity;

        let order = self.order_factory().market(
            instrument_id,
            order_side,
            quantity,
            Some(time_in_force),
            reduce_only,
            Some(quote_quantity),
            None, // exec_algorithm_id
            None, // exec_algorithm_params
            None, // tags
            None, // client_order_id
        );

        self.submit_order_apply_params(order)
    }

    pub(super) fn cancel_active_orders(
        &mut self,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
        client_id: Option<ClientId>,
    ) {
        let venue_wide =
            !self.config.use_individual_cancels_on_stop && !self.config.use_batch_cancel_on_stop;

        // The venue-wide cancel covers open plain orders. Staged children and
        // algorithmic orders still need their individual cancel route.
        let bracket_targets: Vec<ClientOrderId> = {
            let cache = self.cache();
            let mut targets = Vec::new();

            for order_list in
                cache.order_lists(None, Some(&instrument_id), Some(&strategy_id), None)
            {
                let is_bracket = order_list.client_order_ids.iter().any(|cid| {
                    cache
                        .order(cid)
                        .is_some_and(|o| is_in_contingency_group(&o))
                });

                if !is_bracket {
                    continue;
                }

                for cid in &order_list.client_order_ids {
                    if let Some(order) = cache.order(cid)
                        && !order.is_closed()
                        && !order.is_pending_cancel()
                        && (!venue_wide || !order.is_open() || order.exec_algorithm_id().is_some())
                    {
                        targets.push(*cid);
                    }
                }
            }
            targets
        };

        for cid in bracket_targets {
            if let Err(e) = self.cancel_order(cid, client_id, None) {
                log::error!("Failed to cancel bracket leg {cid}: {e}");
            }
        }

        if self.config.use_individual_cancels_on_stop {
            for cid in self.collect_cancellable_order_ids(instrument_id, strategy_id) {
                if let Err(e) = self.cancel_order(cid, client_id, None) {
                    log::error!("Failed to cancel order {cid}: {e}");
                }
            }
        } else if self.config.use_batch_cancel_on_stop {
            let candidates = self.collect_cancellable_orders(instrument_id, strategy_id);
            let mut batchable: Vec<ClientOrderId> = Vec::new();

            for order in candidates {
                let cid = order.client_order_id();
                if order.is_emulated() || order.is_active_local() {
                    if let Err(e) = self.cancel_order(cid, client_id, None) {
                        log::error!("Failed to cancel local order {cid}: {e}");
                    }
                } else {
                    batchable.push(cid);
                }
            }

            if !batchable.is_empty()
                && let Err(e) = self.cancel_orders(batchable, client_id, None)
            {
                log::error!("Failed to batch cancel orders: {e}");
            }
        } else {
            // `cancel_all_orders` does not reach active-local orders; cancel those
            // individually first. Brackets are handled by the sweep above.
            let local_ids: Vec<ClientOrderId> = {
                let cache = self.cache();
                cache
                    .orders_active_local(None, Some(&instrument_id), Some(&strategy_id), None, None)
                    .into_iter()
                    .filter(|o| {
                        !o.is_closed() && !o.is_pending_cancel() && !is_in_contingency_group(o)
                    })
                    .map(|o| o.client_order_id())
                    .collect()
            };

            for cid in local_ids {
                if let Err(e) = self.cancel_order(cid, client_id, None) {
                    log::error!("Failed to cancel active-local order {cid}: {e}");
                }
            }

            if let Err(e) = self.cancel_all_orders(instrument_id, None, client_id, false, None) {
                log::error!("Failed to cancel all orders: {e}");
            }
        }
    }

    pub(super) fn collect_cancellable_orders(
        &self,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
    ) -> Vec<OrderAny> {
        let cache = self.cache();
        let mut seen: AHashSet<ClientOrderId> = AHashSet::new();
        let mut candidates: Vec<OrderAny> = Vec::new();
        // `orders_active_local` catches just-submitted orders not yet in the other
        // indexes. Bracket legs are excluded; the sweep in `cancel_active_orders` owns them.
        let sources = [
            cache.orders_active_local(None, Some(&instrument_id), Some(&strategy_id), None, None),
            cache.orders_emulated(None, Some(&instrument_id), Some(&strategy_id), None, None),
            cache.orders_inflight(None, Some(&instrument_id), Some(&strategy_id), None, None),
            cache.orders_open(None, Some(&instrument_id), Some(&strategy_id), None, None),
        ];

        for orders in sources {
            for order in orders {
                if order.is_closed() || order.is_pending_cancel() || is_in_contingency_group(&order)
                {
                    continue;
                }
                let cid = order.client_order_id();
                if seen.insert(cid) {
                    candidates.push(order);
                }
            }
        }
        candidates
    }

    pub(super) fn collect_cancellable_order_ids(
        &self,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
    ) -> Vec<ClientOrderId> {
        self.collect_cancellable_orders(instrument_id, strategy_id)
            .into_iter()
            .map(|o| o.client_order_id())
            .collect()
    }
}

impl LimitOrderMaintenanceState {
    const fn new(enabled: bool) -> Self {
        if enabled { Self::Ready } else { Self::Disabled }
    }

    const fn client_order_id(self) -> Option<ClientOrderId> {
        match self {
            Self::AwaitingAcceptance { client_order_id }
            | Self::Active { client_order_id }
            | Self::AwaitingUpdate {
                client_order_id, ..
            }
            | Self::AwaitingCancel {
                client_order_id, ..
            }
            | Self::AwaitingReplacementAcceptance {
                client_order_id, ..
            } => Some(client_order_id),
            Self::Disabled | Self::Ready | Self::Completed | Self::Failed => None,
        }
    }
}

fn split_position_quantity(
    quantity: Quantity,
    precision: u8,
) -> anyhow::Result<(Quantity, Decimal)> {
    let quantity_decimal = quantity.as_decimal();
    let close_decimal = quantity_decimal.trunc_with_scale(u32::from(precision));
    let close_quantity = Quantity::from_decimal_dp(close_decimal, quantity.precision)
        .map_err(|e| anyhow::anyhow!("Invalid position close quantity {close_decimal}: {e}"))?;
    let residual = quantity_decimal - close_quantity.as_decimal();
    Ok((close_quantity, residual))
}

fn add_price_ticks(base: Price, increment: Price, ticks: u64, precision: u8) -> Price {
    let offset = price_tick_offset(increment, ticks, precision);
    base + offset
}

fn sub_price_ticks(base: Price, increment: Price, ticks: u64, precision: u8) -> Price {
    let offset = price_tick_offset(increment, ticks, precision);
    base - offset
}

fn price_tick_offset(increment: Price, ticks: u64, precision: u8) -> Price {
    let offset = increment * Decimal::from(ticks);
    Price::from_decimal_dp(offset, precision)
        .unwrap_or_else(|e| panic!("Failed to calculate price tick offset: {e}"))
}

fn is_in_contingency_group(order: &OrderAny) -> bool {
    matches!(
        order.contingency_type(),
        Some(ContingencyType::Oto | ContingencyType::Oco | ContingencyType::Ouo)
    )
}

fn clamp_price_to_range(price: Price, instrument: &InstrumentAny, enabled: bool) -> Price {
    if !enabled {
        return price;
    }
    let mut clamped = price;
    if let Some(min) = instrument.min_price()
        && clamped < min
    {
        clamped = min;
    }

    if let Some(max) = instrument.max_price()
        && clamped > max
    {
        clamped = max;
    }

    clamped
}

fn initial_one_shot_limit_price(
    instrument: &InstrumentAny,
    side: OrderSide,
    grid_side: OrderSide,
    price: Price,
    reference_price: Price,
    clamp: bool,
) -> Option<Price> {
    let next = |side, value: Price, ticks| {
        instrument
            .next_price_from_decimal(side, value.as_decimal(), ticks)
            .filter(Price::is_positive)
    };

    let fits_reference = |price: &Price| match grid_side {
        OrderSide::Buy => *price <= reference_price,
        OrderSide::Sell => *price >= reference_price,
    };

    let aligned = next(grid_side, price, 0).or_else(|| {
        if !clamp {
            return None;
        }

        let alternate_side = grid_side.opposite();
        next(alternate_side, price, 0)
            .or_else(|| {
                if price.is_zero() {
                    next(alternate_side, price, 1)
                } else {
                    None
                }
            })
            .filter(fits_reference)
    })?;

    if next(side, aligned, 1).is_some() {
        return Some(aligned);
    }

    next(side.opposite(), aligned, 1).filter(fits_reference)
}

#[derive(Debug)]
struct StopOrderReplacement {
    client_order_id: ClientOrderId,
    trigger_price: Price,
    limit_price: Option<Price>,
}
