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

//! Grid market making strategy implementation.

use std::fmt::Debug;

use ahash::AHashSet;
use anyhow::Context;
use nautilus_common::actor::DataActor;
use nautilus_core::DurationNanos;
use nautilus_model::{
    data::QuoteTick,
    enums::{OrderSide, TimeInForce},
    events::{OrderCanceled, OrderExpired, OrderFilled, OrderRejected},
    identifiers::ClientOrderId,
    instruments::{Instrument, InstrumentAny},
    orders::Order,
    types::{Price, Quantity},
};
use rust_decimal::Decimal;

use super::{
    super::{is_filled_without_later_cancel, price_change_reaches_threshold, quote_midpoint},
    config::GridMarketMakerConfig,
};
use crate::{
    nautilus_strategy,
    strategy::{Strategy, StrategyCore},
};

/// Grid market making strategy with inventory-based skewing.
///
/// Places a symmetric grid of limit buy and sell orders around the mid-price.
/// Orders persist across ticks and are only replaced when the mid-price moves
/// by at least `requote_threshold_bps`. The grid is shifted by a skew proportional
/// to the current net position to discourage inventory buildup.
pub struct GridMarketMaker {
    pub(super) core: StrategyCore,
    pub(super) config: GridMarketMakerConfig,
    pub(super) instrument: Option<InstrumentAny>,
    pub(super) trade_size: Option<Quantity>,
    pub(super) last_quoted_mid: Option<Decimal>,
    pub(super) pending_self_cancels: AHashSet<ClientOrderId>,
}

impl GridMarketMaker {
    /// Creates a new [`GridMarketMaker`] instance from config.
    #[must_use]
    pub fn new(config: GridMarketMakerConfig) -> Self {
        Self {
            core: StrategyCore::new(config.base.clone()),
            instrument: None,
            trade_size: config.trade_size,
            config,
            last_quoted_mid: None,
            pending_self_cancels: AHashSet::new(),
        }
    }

    pub(super) fn should_requote(&self, mid: Decimal) -> bool {
        match self.last_quoted_mid {
            Some(last) => {
                if last.is_zero() {
                    return true;
                }

                price_change_reaches_threshold(
                    (mid - last).abs(),
                    last,
                    self.config.requote_threshold_bps,
                )
            }
            None => true,
        }
    }

    pub(super) fn grid_orders(
        &self,
        mid: Decimal,
        net_position: Decimal,
        worst_long: Decimal,
        worst_short: Decimal,
    ) -> anyhow::Result<Vec<(OrderSide, Price)>> {
        let Some(instrument) = self.instrument.as_ref() else {
            anyhow::bail!("Cannot compute grid orders: instrument is not resolved");
        };

        let skew = Decimal::try_from(self.config.skew_factor)?
            .checked_mul(net_position)
            .context("Grid inventory skew exceeds the decimal range")?;
        let step = Decimal::new(i64::from(self.config.grid_step_bps), 4);

        let Some(trade_size) = self.trade_size else {
            anyhow::bail!("Cannot compute grid orders: trade_size is not resolved");
        };
        let trade_size = trade_size.as_decimal();
        let max_pos = self.config.max_position.as_decimal();
        let mut projected_long = worst_long;
        let mut projected_short = worst_short;
        let mut orders = Vec::new();

        let mut buy = mid;
        let mut sell = buy;
        for _ in 0..self.config.num_levels {
            buy = buy
                .checked_mul(Decimal::ONE - step)
                .context("Grid buy level exceeds the decimal range")?;
            sell = sell
                .checked_mul(Decimal::ONE + step)
                .context("Grid sell level exceeds the decimal range")?;
            let buy_target = buy
                .checked_sub(skew)
                .context("Skewed grid buy price exceeds the decimal range")?;
            let sell_target = sell
                .checked_sub(skew)
                .context("Skewed grid sell price exceeds the decimal range")?;
            let buy_price = instrument.next_price_from_decimal(OrderSide::Buy, buy_target, 0);
            let sell_price = instrument.next_price_from_decimal(OrderSide::Sell, sell_target, 0);

            if let Some(buy_price) = buy_price
                && projected_long + trade_size <= max_pos
            {
                orders.push((OrderSide::Buy, buy_price));
                projected_long += trade_size;
            }

            if let Some(sell_price) = sell_price
                && projected_short - trade_size >= -max_pos
            {
                orders.push((OrderSide::Sell, sell_price));
                projected_short -= trade_size;
            }
        }

        Ok(orders)
    }
}

nautilus_strategy!(GridMarketMaker, {
    fn on_order_rejected(&mut self, event: OrderRejected) {
        self.pending_self_cancels.remove(&event.client_order_id);
        // Reset so the next quote tick can retry placing the full grid
        self.last_quoted_mid = None;
    }

    fn on_order_expired(&mut self, event: OrderExpired) {
        self.pending_self_cancels.remove(&event.client_order_id);
        // GTD expiry means the grid is gone; reset so re-quoting is not suppressed
        self.last_quoted_mid = None;
    }

    fn on_order_filled(&mut self, event: &OrderFilled) {
        // Only discard once fully filled; partial fills must keep the ID so a
        // subsequent self-cancel is not misclassified as external.
        let filled = {
            let cache = self.cache();
            cache
                .order(&event.client_order_id)
                .is_some_and(|order| is_filled_without_later_cancel(&order, event))
        };

        if filled {
            self.pending_self_cancels.remove(&event.client_order_id);
        }
    }

    fn on_order_canceled(&mut self, event: &OrderCanceled) {
        if self.pending_self_cancels.remove(&event.client_order_id) {
            return;
        }

        if self.config.on_cancel_resubmit {
            // Reset so the next incoming quote triggers a full grid resubmission
            self.last_quoted_mid = None;
        }
    }
});

impl Debug for GridMarketMaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(GridMarketMaker))
            .field("config", &self.config)
            .field("trade_size", &self.trade_size)
            .finish()
    }
}

impl DataActor for GridMarketMaker {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let instrument_id = self.config.instrument_id;
        let (instrument, size_precision, min_quantity) = {
            let cache = self.cache();
            let instrument = cache.try_instrument(&instrument_id)?;
            let size_precision = instrument.size_precision();
            let min_quantity = instrument.min_quantity();
            (instrument, size_precision, min_quantity)
        };

        self.instrument = Some(instrument);

        // Resolve trade_size from instrument when not explicitly provided
        if self.trade_size.is_none() {
            self.trade_size = Some(min_quantity.map_or_else(
                || Quantity::from_decimal_dp(Decimal::ONE, size_precision),
                Ok,
            )?);
        }

        self.subscribe_quotes(instrument_id, None, None);
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        let instrument_id = self.config.instrument_id;
        self.cancel_all_orders(instrument_id, None, None, true, None)?;
        self.close_all_positions(instrument_id, None, None, None, None, None, None, None)?;
        self.unsubscribe_quotes(instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        let mid = quote_midpoint(quote)?;
        anyhow::ensure!(
            self.instrument.is_some(),
            "Cannot handle quote: instrument is not resolved"
        );

        let instrument_id = self.config.instrument_id;
        let strategy_id = self.strategy_id().expect("Strategy must be registered");

        // Always requote when the grid is empty, even if mid is within threshold
        let has_resting = {
            let cache = self.cache();
            let inst = Some(&instrument_id);
            let sid = Some(&strategy_id);
            cache.orders_open_count(None, inst, sid, None, None) > 0
                || cache.orders_inflight_count(None, inst, sid, None, None) > 0
        };

        if !self.should_requote(mid) && has_resting {
            return Ok(());
        }

        log::info!(
            "Requoting grid: mid={mid}, last_mid={:?}, instrument={instrument_id}",
            self.last_quoted_mid,
        );

        // Compute worst-case per-side exposure for max_position checks,
        // since cancels are async and pending orders may still fill
        let (net_position, worst_long, worst_short) = {
            let instrument_id = Some(&instrument_id);
            let strategy = Some(&strategy_id);
            let cache = self.cache();

            let mut position_dec = Decimal::ZERO;
            for p in cache.positions_open(None, instrument_id, strategy, None, None) {
                position_dec += p.signed_qty;
            }

            let mut pending_buy_dec = Decimal::ZERO;
            let mut pending_sell_dec = Decimal::ZERO;
            let mut seen = AHashSet::new();

            // Deduplicate open/inflight (can overlap during state transitions)
            let open = cache.orders_open(None, instrument_id, strategy, None, None);
            let inflight = cache.orders_inflight(None, instrument_id, strategy, None, None);
            for order in open.iter().chain(inflight.iter()) {
                if !seen.insert(order.client_order_id()) {
                    continue;
                }
                let qty = order.leaves_qty().as_decimal();
                match order.order_side() {
                    OrderSide::Buy => pending_buy_dec += qty,
                    _ => pending_sell_dec += qty,
                }
            }

            (
                position_dec,
                position_dec + pending_buy_dec,
                position_dec - pending_sell_dec,
            )
        };

        let grid = self.grid_orders(mid, net_position, worst_long, worst_short)?;

        if self.config.on_cancel_resubmit {
            let inst = Some(&instrument_id);
            let strategy = Some(&strategy_id);

            let ids: Vec<ClientOrderId> = {
                let cache = self.cache();
                let open = cache.orders_open(None, inst, strategy, None, None);
                let inflight = cache.orders_inflight(None, inst, strategy, None, None);
                open.iter()
                    .chain(inflight.iter())
                    .map(Order::client_order_id)
                    .collect()
            };

            self.pending_self_cancels.extend(ids);
        }

        self.cancel_all_orders(instrument_id, None, None, true, None)?;

        // Don't advance the requote anchor when no orders are placed,
        // otherwise the strategy can stall with zero resting orders
        if grid.is_empty() {
            return Ok(());
        }

        let trade_size = self
            .trade_size
            .ok_or_else(|| anyhow::anyhow!("Cannot handle quote: trade_size is not resolved"))?;

        let (tif, expire_time) = match self.config.expire_time_secs {
            Some(secs) => {
                let expire_ns = self.clock().timestamp_ns() + DurationNanos::try_from_secs(secs)?;
                (Some(TimeInForce::Gtd), Some(expire_ns))
            }
            None => (None, None),
        };

        for (side, price) in grid {
            let order = self.order().limit(
                instrument_id,
                side,
                trade_size,
                price,
                tif,
                expire_time,
                Some(true), // post_only
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            self.submit_order(order, None, None, None)?;
        }

        self.last_quoted_mid = Some(mid);
        Ok(())
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        self.instrument = None;
        self.trade_size = self.config.trade_size;
        self.last_quoted_mid = None;
        self.pending_self_cancels.clear();
        Ok(())
    }
}
