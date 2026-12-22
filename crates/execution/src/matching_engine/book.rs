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

//! Order book updates and liquidity accounting for the matching engine.

use std::{cmp::min, mem};

use ahash::RandomState;
use indexmap::{IndexMap, IndexSet, map::Entry};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{
        OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        order::{BookOrder, OrderId},
    },
    enums::{
        AggressorSide, BookAction, BookType, ContingencyType, OrderSide, OrderType, RecordFlag,
        TimeInForce, TriggerType,
    },
    identifiers::InstrumentId,
    instruments::Instrument,
    orderbook::{BookLevel, OrderBook, book::BookDeltaObservation},
    orders::{Order, OrderAny},
    types::{Price, Quantity, price::PriceRaw, quantity::QuantityRaw},
};

use super::OrderMatchingEngine;

impl OrderMatchingEngine {
    #[must_use]
    /// Returns the best bid price from the order book.
    pub fn best_bid_price(&self) -> Option<Price> {
        self.book.best_bid_price()
    }

    #[must_use]
    /// Returns the best ask price from the order book.
    pub fn best_ask_price(&self) -> Option<Price> {
        self.book.best_ask_price()
    }

    #[must_use]
    /// Returns a reference to the internal order book.
    pub const fn get_book(&self) -> &OrderBook {
        &self.book
    }

    /// Process the venues market for the given order book delta.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Delta order price precision does not match the instrument (for Add/Update actions).
    /// - Delta order size precision does not match the instrument (for Add/Update actions).
    /// - Applying the delta to the book fails.
    pub fn process_order_book_delta(&mut self, delta: &OrderBookDelta) -> anyhow::Result<()> {
        log::debug!("Processing {delta}");

        // Validate precision for Add and Update actions (Delete/Clear may have NULL_ORDER)
        if matches!(delta.action, BookAction::Add | BookAction::Update) {
            self.check_price_precision(delta.order.price.precision, "delta order price")?;
            self.check_size_precision(delta.order.size.precision, "delta order size")?;
        }

        // L1 books are driven by top-of-book data only, ignore deltas
        if self.book_type == BookType::L1_MBP {
            self.iterate(delta.ts_init, AggressorSide::NoAggressor);
            return Ok(());
        }

        self.apply_book_delta(delta)?;
        self.observe_l2_touches(std::slice::from_ref(delta));

        let is_snapshot = RecordFlag::F_SNAPSHOT.matches(delta.flags);
        let is_last = RecordFlag::F_LAST.matches(delta.flags);
        let is_clear = delta.action == BookAction::Clear;
        let snapshot_complete = is_last && (is_snapshot || self.queue_snapshot_in_progress);
        if self.config.queue_position {
            if is_snapshot && !is_last {
                // Snapshot deltas can arrive as a clear followed by multiple
                // adds. Rebase only after the final delta so partial snapshots
                // do not discard the old queue estimate.
                self.queue_snapshot_in_progress = true;
            }

            if snapshot_complete {
                self.queue_snapshot_in_progress = false;
                self.rebase_queue_positions();
            } else if is_clear && !is_snapshot {
                self.rebase_queue_positions();
            } else if !self.queue_snapshot_in_progress {
                self.adjust_queue_for_delta(delta);
            }
        }

        if self.config.queue_position && (snapshot_complete || (is_clear && !is_snapshot)) {
            self.seed_tob_baseline();
        }

        self.iterate(delta.ts_init, AggressorSide::NoAggressor);
        Ok(())
    }

    fn apply_book_delta(&mut self, delta: &OrderBookDelta) -> anyhow::Result<()> {
        let reopen_pending = self.trailing_reopen_prices.has_pending_levels();
        if self.needs_l3_delta_observation(std::slice::from_ref(delta), reopen_pending) {
            let consumption = &mut self.l3_consumption;
            let reopen_prices = &mut self.trailing_reopen_prices;

            self.book
                .apply_delta_with(delta, &mut |book, delta, observation| {
                    consumption.observe_delta(book, delta, observation, None);
                    if reopen_pending && let BookDeltaObservation::After(Some(order)) = observation
                    {
                        reopen_prices.confirm_delta(delta, order.side);
                    }
                })?;
        } else if reopen_pending {
            let side = self.trailing_delta_side(delta);
            let update_count = self.book.update_count;
            self.book.apply_delta(delta)?;
            self.confirm_trailing_delta_price(delta, side, update_count);
        } else {
            self.book.apply_delta(delta)?;
        }

        Ok(())
    }

    /// Process the venues market for the given order book deltas.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Any delta order price precision does not match the instrument (for Add/Update actions).
    /// - Any delta order size precision does not match the instrument (for Add/Update actions).
    /// - Applying the deltas to the book fails.
    pub fn process_order_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        log::debug!("Processing {deltas}");

        // Validate precision for Add and Update actions (Delete/Clear may have NULL_ORDER)
        for delta in &deltas.deltas {
            if matches!(delta.action, BookAction::Add | BookAction::Update) {
                self.check_price_precision(delta.order.price.precision, "delta order price")?;
                self.check_size_precision(delta.order.size.precision, "delta order size")?;
            }
        }

        // L1 books are driven by top-of-book data only, ignore deltas
        if self.book_type == BookType::L1_MBP {
            self.iterate(deltas.ts_init, AggressorSide::NoAggressor);
            return Ok(());
        }

        let update_count = self.book.update_count;
        let result = self.apply_book_deltas(deltas);
        if result.is_err() && self.book.update_count != update_count {
            // A partially applied batch can leave the touch observations stale
            self.bid_touch = TouchObservation::default();
            self.ask_touch = TouchObservation::default();
        }

        result?;
        self.observe_l2_touches(&deltas.deltas);

        let mut has_snapshot_or_clear = false;

        if self.config.queue_position {
            for delta in &deltas.deltas {
                if RecordFlag::F_SNAPSHOT.matches(delta.flags) || delta.action == BookAction::Clear
                {
                    has_snapshot_or_clear = true;
                    break;
                }

                self.adjust_queue_for_delta(delta);
            }
        }

        if self.config.queue_position && has_snapshot_or_clear {
            self.queue_snapshot_in_progress = false;
            self.rebase_queue_positions();
            self.seed_tob_baseline();
        }

        self.iterate(deltas.ts_init, AggressorSide::NoAggressor);
        Ok(())
    }

    fn apply_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        let reopen_pending = self.trailing_reopen_prices.has_pending_levels();
        if self.needs_l3_delta_observation(&deltas.deltas, reopen_pending) {
            let consumption = &mut self.l3_consumption;
            let reopen_prices = &mut self.trailing_reopen_prices;
            let mut deleted_orders = OrderConsumptionMap::default();
            self.book
                .apply_deltas_with(deltas, &mut |book, delta, observation| {
                    consumption.observe_delta(book, delta, observation, Some(&mut deleted_orders));
                    if reopen_pending && let BookDeltaObservation::After(Some(order)) = observation
                    {
                        reopen_prices.confirm_delta(delta, order.side);
                    }
                })?;
        } else if !reopen_pending {
            self.book.apply_deltas(deltas)?;
        } else if deltas.instrument_id == self.book.instrument_id
            && deltas.deltas.iter().any(|delta| delta.order.side.is_none())
        {
            // Resolve each side before later deltas can change its ambiguity
            for delta in &deltas.deltas {
                let side = self.trailing_delta_side(delta);
                let update_count = self.book.update_count;
                self.book.apply_delta_unchecked(delta)?;
                self.confirm_trailing_delta_price(delta, side, update_count);
            }
        } else {
            let update_count = self.book.update_count;
            self.book.apply_deltas(deltas)?;
            for delta in &deltas.deltas {
                self.confirm_trailing_delta_price(delta, delta.order.side, update_count);
            }
        }

        Ok(())
    }

    fn needs_l3_delta_observation(&self, deltas: &[OrderBookDelta], reopen_pending: bool) -> bool {
        self.book_type == BookType::L3_MBO
            && self.config.liquidity_consumption
            && (reopen_pending || self.l3_consumption.needs_delta_observation(deltas))
    }

    /// Updates L2 liquidity consumption state after `deltas` were applied to the book.
    ///
    /// Drops the consumption recorded at deleted levels and records the latest event
    /// time of a delta at each side's best price.
    fn observe_l2_touches(&mut self, deltas: &[OrderBookDelta]) {
        if self.book_type != BookType::L2_MBP || !self.config.liquidity_consumption {
            return;
        }

        let bid = self.book.best_bid_price();
        let ask = self.book.best_ask_price();
        let mut bid_change = None;
        let mut ask_change = None;

        for delta in deltas {
            // A deleted level's liquidity is gone, so a level re-added at the same price
            // is fresh even when its size equals the consumed level's size
            if delta.action == BookAction::Delete {
                let price_raw = delta.order.price.raw();
                match delta.order.side {
                    Some(OrderSide::Buy) => {
                        self.bid_consumption.swap_remove(&price_raw);
                    }
                    Some(OrderSide::Sell) => {
                        self.ask_consumption.swap_remove(&price_raw);
                    }
                    None => {}
                }
            }

            // A clear, or a delta without a side, may have restated either best price
            let either_side = delta.action == BookAction::Clear || delta.order.side.is_none();
            if either_side
                || (delta.order.side == Some(OrderSide::Buy) && bid == Some(delta.order.price))
            {
                bid_change = bid_change.max(Some(delta.ts_event));
            }

            if either_side
                || (delta.order.side == Some(OrderSide::Sell) && ask == Some(delta.order.price))
            {
                ask_change = ask_change.max(Some(delta.ts_event));
            }
        }

        self.bid_touch.observe(bid, bid_change, self.book.ts_last);
        self.ask_touch.observe(ask, ask_change, self.book.ts_last);
    }

    /// Process the venues market for the given order book depth.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Any bid/ask price precision does not match the instrument.
    /// - Any bid/ask size precision does not match the instrument.
    /// - Applying the depth to the book fails.
    /// - Updating the L1 order book with the top-of-book quote fails.
    pub fn process_order_book_depth(&mut self, depth: &OrderBookDepth) -> anyhow::Result<()> {
        log::debug!("Processing OrderBookDepth for {}", depth.instrument_id);

        // Validate precision for non-padding entries
        for order in &depth.bids {
            if order.side.is_none() || !order.size.is_positive() {
                continue;
            }

            self.check_price_precision(order.price.precision, "bid price")?;
            self.check_size_precision(order.size.precision, "bid size")?;
        }

        for order in &depth.asks {
            if order.side.is_none() || !order.size.is_positive() {
                continue;
            }

            self.check_price_precision(order.price.precision, "ask price")?;
            self.check_size_precision(order.size.precision, "ask size")?;
        }

        let (top_bid, top_ask) = if self.book_type == BookType::L1_MBP || self.config.queue_position
        {
            (
                Self::best_depth_order(&depth.bids, OrderSide::Buy),
                Self::best_depth_order(&depth.asks, OrderSide::Sell),
            )
        } else {
            (None, None)
        };

        // For L1 books, only apply top-of-book to avoid mispricing
        // against worst-level entries when full depth is applied
        if self.book_type == BookType::L1_MBP {
            let quote = QuoteTick::new(
                depth.instrument_id,
                Self::depth_quote_price(top_bid, self.instrument.price_precision()),
                Self::depth_quote_price(top_ask, self.instrument.price_precision()),
                Self::depth_quote_size(top_bid, self.instrument.size_precision()),
                Self::depth_quote_size(top_ask, self.instrument.size_precision()),
                depth.ts_event,
                depth.ts_init,
            );

            let update_count = self.book.update_count;
            self.book.update_quote_tick(&quote)?;
            self.confirm_trailing_book_prices(update_count);
            self.reset_trade_liquidity(quote.ts_event);
            self.last_quote_bid = top_bid.map(|order| order.price);
            self.last_quote_ask = top_ask.map(|order| order.price);
        } else {
            self.apply_book_depth(depth)?;
        }

        // Depth always replaces the full book via apply_depth regardless of flags
        if self.config.queue_position {
            self.rebase_queue_positions();
            let bid_price_raw = top_bid.map_or(0, |order| order.price.raw());
            let bid_size_raw = top_bid.map_or(0, |order| order.size.raw());
            let ask_price_raw = top_ask.map_or(0, |order| order.price.raw());
            let ask_size_raw = top_ask.map_or(0, |order| order.size.raw());

            self.decrement_l1_queue_on_quote(
                bid_price_raw,
                bid_size_raw,
                ask_price_raw,
                ask_size_raw,
            );

            self.prev_bid_price_raw = bid_price_raw;
            self.prev_ask_price_raw = ask_price_raw;
            self.tob_initialized = true;
        }

        self.iterate(depth.ts_init, AggressorSide::NoAggressor);
        Ok(())
    }

    fn apply_book_depth(&mut self, depth: &OrderBookDepth) -> anyhow::Result<()> {
        if self.book_type == BookType::L3_MBO
            && self.config.liquidity_consumption
            && depth.instrument_id == self.book.instrument_id
        {
            self.l3_consumption.begin_snapshot(&self.book, None);
        }

        self.book.apply_depth(depth)?;
        self.observe_depth_consumption(depth.ts_event);

        // The depth replaced every level the reopen left in the book
        self.trailing_reopen_prices.bids.clear();
        self.trailing_reopen_prices.asks.clear();
        Ok(())
    }

    fn observe_depth_consumption(&mut self, ts_event: UnixNanos) {
        if !self.config.liquidity_consumption {
            return;
        }

        match self.book_type {
            BookType::L1_MBP => {}
            BookType::L2_MBP => {
                self.bid_touch.observe(
                    self.book.best_bid_price(),
                    Some(ts_event),
                    self.book.ts_last,
                );
                self.ask_touch.observe(
                    self.book.best_ask_price(),
                    Some(ts_event),
                    self.book.ts_last,
                );
            }
            BookType::L3_MBO => self.l3_consumption.rebase(&self.book),
        }
    }

    fn best_depth_order(orders: &[BookOrder], side: OrderSide) -> Option<BookOrder> {
        orders
            .iter()
            .filter(|order| order.side == Some(side) && order.size.is_positive())
            .min_by_key(|order| order.to_book_price())
            .copied()
    }

    fn depth_quote_price(order: Option<BookOrder>, price_precision: u8) -> Price {
        order.map_or_else(|| Price::zero(price_precision), |order| order.price)
    }

    fn depth_quote_size(order: Option<BookOrder>, size_precision: u8) -> Quantity {
        order.map_or_else(|| Quantity::zero(size_precision), |order| order.size)
    }

    /// Processes a quote tick to update the market state.
    pub fn process_quote_tick(&mut self, quote: &QuoteTick) {
        log::debug!("Processing {quote}");

        if let Err(e) = self.check_price_precision(quote.bid_price.precision, "bid_price") {
            self.log_precision_mismatch("quote tick", quote.instrument_id, &e);
            return;
        }

        if let Err(e) = self.check_price_precision(quote.ask_price.precision, "ask_price") {
            self.log_precision_mismatch("quote tick", quote.instrument_id, &e);
            return;
        }

        if let Err(e) = self.check_size_precision(quote.bid_size.precision, "bid_size") {
            self.log_precision_mismatch("quote tick", quote.instrument_id, &e);
            return;
        }

        if let Err(e) = self.check_size_precision(quote.ask_size.precision, "ask_size") {
            self.log_precision_mismatch("quote tick", quote.instrument_id, &e);
            return;
        }

        self.precision_mismatch_streak = 0;

        if self.book_type == BookType::L1_MBP {
            // Stale update: skip book mutation and cache updates
            if quote.ts_event < self.book.ts_last {
                log::warn!(
                    "Skipping stale quote: ts_event {} < book.ts_last {} for {}",
                    quote.ts_event,
                    self.book.ts_last,
                    self.book.instrument_id,
                );
                self.iterate(quote.ts_init, AggressorSide::NoAggressor);
                return;
            }

            if !self.update_quote_tick_or_skip(quote, "quote tick") {
                return;
            }

            if self.config.queue_position {
                self.decrement_l1_queue_on_quote(
                    quote.bid_price.raw(),
                    quote.bid_size.raw(),
                    quote.ask_price.raw(),
                    quote.ask_size.raw(),
                );
                self.prev_bid_price_raw = quote.bid_price.raw();
                self.prev_ask_price_raw = quote.ask_price.raw();
                self.tob_initialized = true;
            }

            self.last_quote_bid = Some(quote.bid_price);
            self.last_quote_ask = Some(quote.ask_price);
        }

        self.iterate(quote.ts_init, AggressorSide::NoAggressor);
    }

    pub(super) fn update_quote_tick_or_skip(&mut self, quote: &QuoteTick, context: &str) -> bool {
        let update_count = self.book.update_count;

        if let Err(e) = self.book.update_quote_tick(quote) {
            log::warn!(
                "Skipping {context} for {}: update_quote_tick failed: {e}",
                quote.instrument_id,
            );
            return false;
        }

        self.confirm_trailing_book_prices(update_count);
        self.reset_trade_liquidity(quote.ts_event);
        true
    }

    pub(super) fn accept_trade_tick(&mut self, trade: &TradeTick) -> bool {
        if let Err(e) = self.check_price_precision(trade.price.precision, "trade price") {
            self.log_precision_mismatch("trade tick", trade.instrument_id, &e);
            return false;
        }

        if let Err(e) = self.check_size_precision(trade.size.precision, "trade size") {
            self.log_precision_mismatch("trade tick", trade.instrument_id, &e);
            return false;
        }

        self.precision_mismatch_streak = 0;

        if self.book_type == BookType::L1_MBP {
            // Stale update: skip book mutation and trade execution
            if trade.ts_event < self.book.ts_last {
                log::warn!(
                    "Skipping stale trade: ts_event {} < book.ts_last {} for {}",
                    trade.ts_event,
                    self.book.ts_last,
                    self.book.instrument_id,
                );
                self.iterate(trade.ts_init, AggressorSide::NoAggressor);
                return false;
            }

            if !self.update_trade_or_skip(
                trade.instrument_id,
                trade.price,
                trade.size,
                trade.ts_event,
                "trade tick",
            ) {
                return false;
            }
        }

        true
    }

    pub(super) fn update_trade_or_skip(
        &mut self,
        instrument_id: InstrumentId,
        price: Price,
        size: Quantity,
        ts_event: UnixNanos,
        context: &str,
    ) -> bool {
        let update_count = self.book.update_count;

        if let Err(e) = self.book.update_trade(price, size, ts_event) {
            log::warn!("Skipping {context} for {instrument_id}: update_trade_tick failed: {e}");
            return false;
        }

        self.confirm_trailing_book_prices(update_count);
        self.reset_trade_liquidity(ts_event);
        true
    }

    pub(super) fn sync_book_prices(&mut self) {
        self.core.bid = self.book.best_bid_price();
        self.core.ask = self.book.best_ask_price();
    }

    /// Returns the last price and whether it is stale after reopen.
    #[must_use]
    pub const fn last_price_state(&self) -> (Option<Price>, bool) {
        (self.core.last, self.trailing_reopen_prices.last_stale)
    }

    /// Seeds the matching core's last price and freshness during recovery.
    ///
    /// Preserves a last price the engine has already observed. Seeding does not update the book
    /// or run matching.
    pub const fn restore_last_price(&mut self, last: Option<Price>, last_stale: bool) {
        if self.core.last.is_none() {
            self.core.last = last;
            self.trailing_reopen_prices.last_stale = last_stale;
        }
    }

    pub(super) fn record_trailing_reopen_prices(&mut self) {
        self.trailing_reopen_prices = ReopenPrices {
            bids: self
                .book
                .bids(None)
                .map(|level| level.price.value)
                .chain(self.core.bid)
                .chain(self.last_quote_bid)
                .collect(),
            asks: self
                .book
                .asks(None)
                .map(|level| level.price.value)
                .chain(self.core.ask)
                .chain(self.last_quote_ask)
                .collect(),
            last_stale: true,
            mark: self.core.mark,
        };
    }

    // An L1 quote or trade tick the book accepts replaces both of its sides
    fn confirm_trailing_book_prices(&mut self, update_count: u64) {
        if self.book.update_count == update_count {
            return;
        }

        if let Some(bid) = self.book.best_bid_price() {
            self.trailing_reopen_prices.bids.swap_remove(&bid);
        }

        if let Some(ask) = self.book.best_ask_price() {
            self.trailing_reopen_prices.asks.swap_remove(&ask);
        }
    }

    pub(super) fn confirm_trailing_trade_price(&mut self, trade: &TradeTick) {
        self.trailing_reopen_prices.last_stale = false;

        if self.book_type != BookType::L1_MBP {
            match trade.aggressor_side {
                AggressorSide::Buy => {
                    self.trailing_reopen_prices.asks.swap_remove(&trade.price);
                }
                AggressorSide::Sell => {
                    self.trailing_reopen_prices.bids.swap_remove(&trade.price);
                }
                AggressorSide::NoAggressor => {
                    self.trailing_reopen_prices.bids.swap_remove(&trade.price);
                    self.trailing_reopen_prices.asks.swap_remove(&trade.price);
                }
            }
        }
    }

    fn trailing_delta_side(&self, delta: &OrderBookDelta) -> Option<OrderSide> {
        if delta.order.side.is_some() {
            return delta.order.side;
        }

        if delta.order.order_id == 0
            || !delta.order.size.is_positive()
            || !matches!(delta.action, BookAction::Add | BookAction::Update)
            || !self.trailing_reopen_prices.has_pending_levels()
        {
            return None;
        }

        let contains_order = |level: &BookLevel| {
            level
                .iter()
                .any(|order| order.order_id == delta.order.order_id)
        };

        match (
            self.book.bids(None).any(contains_order),
            self.book.asks(None).any(contains_order),
        ) {
            (true, false) => Some(OrderSide::Buy),
            (false, true) => Some(OrderSide::Sell),
            _ => None,
        }
    }

    fn confirm_trailing_delta_price(
        &mut self,
        delta: &OrderBookDelta,
        side: Option<OrderSide>,
        update_count: u64,
    ) {
        if self.book.update_count != update_count {
            self.trailing_reopen_prices.confirm_delta(delta, side);
        }
    }

    pub(super) fn apply_liquidity_consumption(
        &mut self,
        mut fills: Vec<(Price, Quantity)>,
        order: &OrderAny,
        leaves_qty: Quantity,
        book_prices: Option<&[Price]>,
        trade_size: Option<QuantityRaw>,
        mut journal: Option<&mut ConsumptionJournal>,
    ) -> Vec<(Price, Quantity)> {
        if !self.config.liquidity_consumption {
            return fills;
        }

        let mut adjusted_len = 0;

        let mut remaining_qty = trade_size.map_or(leaves_qty.raw(), |trade_size| {
            leaves_qty
                .raw()
                .min(trade_size.saturating_sub(self.trade_consumption))
        });

        for fill_idx in 0..fills.len() {
            if remaining_qty == 0 {
                break;
            }

            let (price, qty) = fills[fill_idx];

            // Use book_price for consumption tracking (original price before MAKER adjustment),
            // but use price (potentially adjusted) for the output fill.
            let book_price = book_prices
                .and_then(|bp| bp.get(fill_idx).copied())
                .unwrap_or(price);

            let mark = journal
                .as_deref()
                .map(|journal| (journal.level_debits.len(), journal.order_debits.len()));
            let adjusted_qty_raw = self.consume_book_level(
                order.order_side(),
                book_price,
                qty,
                remaining_qty,
                journal.as_deref_mut(),
            );

            if adjusted_qty_raw == 0 {
                continue;
            }

            if let (Some(journal), Some(mark)) = (journal.as_deref_mut(), mark) {
                journal.fill_marks.push(mark);
            }

            remaining_qty -= adjusted_qty_raw;
            if trade_size.is_some() {
                self.trade_consumption += adjusted_qty_raw;
            }

            let adjusted_qty = Quantity::from_raw(adjusted_qty_raw, qty.precision);
            fills[adjusted_len] = (price, adjusted_qty);
            adjusted_len += 1;

            if order.order_type() == OrderType::MarketToLimit && order.filled_qty().is_zero() {
                break;
            }
        }

        fills.truncate(adjusted_len);
        fills
    }

    fn consume_book_level(
        &mut self,
        order_side: OrderSide,
        book_price: Price,
        qty: Quantity,
        remaining_qty: QuantityRaw,
        mut journal: Option<&mut ConsumptionJournal>,
    ) -> QuantityRaw {
        let book_price_raw = book_price.raw();
        let level_size = self
            .book
            .get_quantity_at_level(book_price, order_side, qty.precision)
            .raw();

        let consumption = match order_side {
            OrderSide::Buy => &mut self.ask_consumption,
            OrderSide::Sell => &mut self.bid_consumption,
        };

        if self.book_type == BookType::L3_MBO {
            let side = order_side.opposite();
            let key = (side, book_price_raw);
            if self.l3_consumption.snapshot_contains(key) {
                return 0;
            }

            let carried = self.l3_consumption.reconcile_level(key, level_size);
            let traded = match consumption.get_mut(&book_price_raw) {
                Some(entry) if entry.0 == level_size => entry.1,
                Some(entry) => {
                    if let Some(journal) = journal.as_deref_mut() {
                        journal.levels.push((book_price_raw, Some(*entry)));
                    }

                    *entry = (level_size, 0);
                    0
                }
                None => 0,
            };

            return self.l3_consumption.consume(
                self.book.get_orders_at_level(book_price, order_side),
                side,
                min(qty.raw(), remaining_qty),
                traded.saturating_add(carried),
                journal,
            );
        }

        if let Some(journal) = journal.as_deref_mut() {
            journal
                .levels
                .push((book_price_raw, consumption.get(&book_price_raw).copied()));
        }

        let (original_size, consumed) =
            consumption.entry(book_price_raw).or_insert((level_size, 0));

        // Reset consumption when book size changes (fresh data)
        if *original_size != level_size {
            *original_size = level_size;
            *consumed = 0;
        }

        let available = original_size.saturating_sub(*consumed);
        let adjusted_qty_raw = min(min(qty.raw(), available), remaining_qty);
        *consumed += adjusted_qty_raw;

        if let Some(journal) = journal {
            journal
                .level_debits
                .push((book_price_raw, level_size, adjusted_qty_raw));
        }

        adjusted_qty_raw
    }

    pub(super) fn consume_market_fill_liquidity(
        &mut self,
        fills: Vec<(Price, Quantity)>,
        order: &OrderAny,
        leaves_qty: Quantity,
        from_synthetic: bool,
    ) -> (Vec<(Price, Quantity)>, Option<ConsumptionJournal>) {
        // Skip consumption for synthetic fill-model books (prices may not exist
        // in the real book) and trigger price fills (gap price may not exist)
        let is_trigger_price_fill = !self.fill_at_market
            && order.trigger_type() != Some(TriggerType::MarkPrice)
            && self.book_type == BookType::L1_MBP
            && matches!(
                order.order_type(),
                OrderType::StopMarket | OrderType::TrailingStopMarket | OrderType::MarketIfTouched
            )
            && order.trigger_price().is_some();

        if from_synthetic || is_trigger_price_fill {
            return (fills, None);
        }

        let mut journal = self.consumption_journal(order);
        let fills = self.apply_liquidity_consumption(
            fills,
            order,
            leaves_qty,
            None,
            None,
            journal.as_mut(),
        );

        if let Some(journal) =
            journal.take_if(|_| self.is_fok_unfillable(order, &fills, leaves_qty))
        {
            self.revert_consumption_journal(journal);
        }

        (fills, journal)
    }

    /// Starts a journal of the liquidity consumption a fill attempt changes.
    ///
    /// Consumption is applied while fills are determined, before the fills are
    /// applied. A canceled FOK must revert the journal, and an OTO parent canceled
    /// by its own fill's contingencies must release its unapplied fills, to leave
    /// the liquidity available for subsequent orders. The journal records only the
    /// price levels and displayed orders the attempt touches.
    pub(super) fn consumption_journal(&self, order: &OrderAny) -> Option<ConsumptionJournal> {
        if !self.config.liquidity_consumption
            || (order.time_in_force() != TimeInForce::Fok
                && order.contingency_type() != Some(ContingencyType::Oto))
        {
            return None;
        }

        Some(ConsumptionJournal {
            order_side: order.order_side(),
            trade_consumption: self.trade_consumption,
            levels: Vec::new(),
            orders: Vec::new(),
            level_debits: Vec::new(),
            order_debits: Vec::new(),
            fill_marks: Vec::new(),
        })
    }

    pub(super) fn revert_consumption_journal(&mut self, journal: ConsumptionJournal) {
        self.trade_consumption = journal.trade_consumption;
        let consumption = match journal.order_side {
            OrderSide::Buy => &mut self.ask_consumption,
            OrderSide::Sell => &mut self.bid_consumption,
        };

        // Undo in reverse so the earliest prior value of each level wins, and levels
        // the attempt inserted are removed from the end, restoring the original order
        for (price_raw, prior) in journal.levels.into_iter().rev() {
            match prior {
                Some(prior) => {
                    consumption.insert(price_raw, prior);
                }
                None => {
                    consumption.shift_remove(&price_raw);
                }
            }
        }

        for (key, prior) in journal.orders.into_iter().rev() {
            match prior {
                Some(prior) => self.l3_consumption.orders.insert(key, prior),
                None => self.l3_consumption.orders.swap_remove(&key),
            };
        }
    }

    /// Releases the consumption of the fills from `applied` on, which were never applied.
    ///
    /// Subtracts only the journaled debits, since other orders may have consumed
    /// the same liquidity after this attempt.
    pub(super) fn release_unapplied_fills(&mut self, journal: &ConsumptionJournal, applied: usize) {
        let Some(&(levels, orders)) = journal.fill_marks.get(applied) else {
            return;
        };

        let consumption = match journal.order_side {
            OrderSide::Buy => &mut self.ask_consumption,
            OrderSide::Sell => &mut self.bid_consumption,
        };

        for &(price_raw, level_size, debit) in &journal.level_debits[levels..] {
            if let Some(entry) = consumption.get_mut(&price_raw)
                && entry.0 == level_size
            {
                entry.1 = entry.1.saturating_sub(debit);
            }
        }

        for &(key, displayed, debit) in &journal.order_debits[orders..] {
            if let Some(entry) = self.l3_consumption.orders.get_mut(&key)
                && entry.displayed == displayed
            {
                entry.consumed = entry.consumed.saturating_sub(debit);

                // An entry left with nothing consumed would still mark its level during a snapshot
                if entry.consumed == 0 {
                    self.l3_consumption.orders.shift_remove(&key);
                }
            }
        }
    }

    pub(super) fn seed_trade_consumption(
        &mut self,
        trade_price_raw: PriceRaw,
        trade_size_raw: QuantityRaw,
        trade_ts_event: UnixNanos,
        aggressor_side: AggressorSide,
    ) {
        if trade_size_raw == 0 {
            return;
        }

        let (touch, consumption) = match aggressor_side {
            AggressorSide::Buy => (&self.ask_touch, &mut self.ask_consumption),
            AggressorSide::Sell => (&self.bid_touch, &mut self.bid_consumption),
            AggressorSide::NoAggressor => return,
        };

        // A newer book normally reflects the trade already. An L2 update at a different price
        // can advance the book timestamp without restating the touch the trade consumed
        if self.book.ts_last > trade_ts_event
            && (self.book_type != BookType::L2_MBP
                || !touch.predates(trade_price_raw, trade_ts_event))
        {
            return;
        }

        let mut l3 = (self.book_type == BookType::L3_MBO).then_some(&mut self.l3_consumption);

        let asks = self.book.asks(None).take_while(|level| {
            aggressor_side == AggressorSide::Buy && level.price.value.raw() <= trade_price_raw
        });

        let bids = self.book.bids(None).take_while(|level| {
            aggressor_side == AggressorSide::Sell && level.price.value.raw() >= trade_price_raw
        });

        let mut remaining = trade_size_raw;
        for level in asks.chain(bids) {
            Self::consume_trade_level(consumption, &mut remaining, level, l3.as_deref_mut());
            if remaining == 0 {
                break;
            }
        }
    }

    fn consume_trade_level(
        consumption: &mut IndexMap<PriceRaw, (QuantityRaw, QuantityRaw)>,
        remaining: &mut QuantityRaw,
        level: &BookLevel,
        l3: Option<&mut L3Consumption>,
    ) {
        let level_size = level.size_raw();
        let simulated = l3.map_or(0, |l3| l3.consumed_level(level, level_size));
        let entry = consumption
            .entry(level.price.value.raw())
            .or_insert((level_size, 0));

        // Reconcile stale level size to prevent reset in apply_liquidity_consumption
        if entry.0 != level_size {
            entry.0 = level_size;
            entry.1 = 0;
        }

        let available = level_size.saturating_sub(entry.1).saturating_sub(simulated);
        let consume = min(*remaining, available);
        entry.1 += consume;
        *remaining -= consume;
    }

    pub(super) fn start_trade_iteration(&mut self, size: Quantity) {
        self.last_trade_size = Some(size);
        self.trade_consumption = 0;
        self.l1_trade_size = (self.book_type == BookType::L1_MBP
            && self.config.liquidity_consumption)
            .then_some(size.raw());
    }

    pub(super) fn finish_trade_iteration(&mut self) {
        self.last_trade_size = None;

        // L1 limit settlement shares this trade's budget until fresh market data replaces it
        if self.l1_trade_size.is_none() {
            self.trade_consumption = 0;
        }
    }

    pub(super) fn reset_trade_liquidity(&mut self, timestamp: UnixNanos) {
        if timestamp >= self.book.ts_last {
            self.l1_trade_size = None;
            self.trade_consumption = 0;
        }
    }
}

// Closure levels wait for accepted updates; last-price freshness is separate because
// simulated fills also change core.last.
#[derive(Debug, Default)]
pub(super) struct ReopenPrices {
    pub(super) bids: IndexSet<Price>,
    pub(super) asks: IndexSet<Price>,
    pub(super) last_stale: bool,
    pub(super) mark: Option<Price>,
}

impl ReopenPrices {
    fn has_pending_levels(&self) -> bool {
        !self.bids.is_empty() || !self.asks.is_empty()
    }

    fn confirm_delta(&mut self, delta: &OrderBookDelta, side: Option<OrderSide>) {
        if !delta.order.size.is_positive()
            || !matches!(delta.action, BookAction::Add | BookAction::Update)
        {
            return;
        }

        let prices = match side {
            Some(OrderSide::Buy) => &mut self.bids,
            Some(OrderSide::Sell) => &mut self.asks,
            None => return,
        };

        prices.swap_remove(&delta.order.price);
    }
}

#[derive(Debug)]
pub(super) struct ConsumptionJournal {
    order_side: OrderSide,
    trade_consumption: QuantityRaw,
    levels: Vec<(PriceRaw, Option<(QuantityRaw, QuantityRaw)>)>,
    orders: Vec<((OrderSide, OrderId), Option<BookOrderConsumption>)>,
    // Debits by level (price, level size, quantity) and by L3 order (key, displayed, quantity)
    level_debits: Vec<(PriceRaw, QuantityRaw, QuantityRaw)>,
    order_debits: Vec<((OrderSide, OrderId), QuantityRaw, QuantityRaw)>,
    // Debit lengths where each output fill's consumption starts
    fill_marks: Vec<(usize, usize)>,
}

type OrderConsumptionMap = IndexMap<(OrderSide, OrderId), BookOrderConsumption, RandomState>;

#[derive(Debug, Default)]
pub(super) struct L3Consumption {
    orders: OrderConsumptionMap,
    carried: IndexMap<(OrderSide, PriceRaw), (QuantityRaw, QuantityRaw)>,
    snapshot: Option<L3ConsumptionSnapshot>,
}

impl L3Consumption {
    fn consumed_level(&mut self, level: &BookLevel, displayed: QuantityRaw) -> QuantityRaw {
        let side = level.price.side;
        let key = (side, level.price.value.raw());
        if let Some(snapshot) = &self.snapshot {
            if snapshot.levels.get(&key) == Some(&Some(displayed)) {
                let prior: QuantityRaw = self
                    .orders
                    .iter()
                    .filter(|&(&(order_side, _), order)| (order_side, order.price) == key)
                    .map(|(_, order)| order.consumed)
                    .sum();
                let carried = self
                    .carried
                    .get(&key)
                    .filter(|&&(original, _)| original == displayed)
                    .map_or(0, |&(_, consumed)| consumed);
                return prior + carried;
            }

            return self.consumed_orders(level);
        }

        self.consumed_orders(level) + self.reconcile_level(key, displayed)
    }

    fn consumed_orders(&self, level: &BookLevel) -> QuantityRaw {
        level
            .iter()
            .filter_map(|order| {
                self.orders
                    .get(&(level.price.side, order.order_id))
                    .filter(|entry| entry.matches(order))
                    .map(|entry| entry.consumed)
            })
            .sum()
    }

    fn snapshot_contains(&self, key: (OrderSide, PriceRaw)) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.levels.contains_key(&key))
    }

    fn reconcile_level(
        &mut self,
        key: (OrderSide, PriceRaw),
        displayed: QuantityRaw,
    ) -> QuantityRaw {
        match self.carried.get(&key) {
            Some(&(original, consumed)) if original == displayed => consumed,
            Some(_) => {
                self.carried.swap_remove(&key);
                0
            }
            None => 0,
        }
    }

    fn consume(
        &mut self,
        orders: Vec<BookOrder>,
        side: OrderSide,
        requested: QuantityRaw,
        traded: QuantityRaw,
        mut journal: Option<&mut ConsumptionJournal>,
    ) -> QuantityRaw {
        let mut remaining = requested;
        let mut reserved = traded;

        for order in orders {
            if remaining == 0 {
                break;
            }

            let key = (side, order.order_id);
            let prior = self.orders.get(&key).copied();
            let matched = prior.filter(|entry| entry.matches(&order));
            let consumed = matched.map_or(0, |entry| entry.consumed);
            let available = order.size.raw() - consumed;
            let reserved_here = available.min(reserved);
            reserved -= reserved_here;
            let fill = remaining.min(available - reserved_here);
            // The old debit is still needed at rebase if a partial snapshot reused this ID
            if fill == 0 || (self.snapshot.is_some() && prior.is_some() && matched.is_none()) {
                continue;
            }

            if let Some(journal) = journal.as_deref_mut() {
                journal.orders.push((key, prior));
                journal.order_debits.push((key, order.size.raw(), fill));
            }

            self.orders.insert(
                key,
                BookOrderConsumption {
                    price: order.price.raw(),
                    displayed: order.size.raw(),
                    consumed: consumed + fill,
                },
            );

            remaining -= fill;
        }

        requested - remaining
    }

    fn needs_delta_observation(&self, deltas: &[OrderBookDelta]) -> bool {
        const OBSERVED_FLAGS: u8 =
            RecordFlag::F_TOB as u8 | RecordFlag::F_MBP as u8 | RecordFlag::F_SNAPSHOT as u8;

        if self.snapshot.is_some() {
            return true;
        }

        // A clear can start a snapshot or discard price-level carry even with no order debits
        if self.orders.is_empty() {
            return deltas.iter().any(|delta| delta.action == BookAction::Clear);
        }

        deltas.iter().any(|delta| {
            let order = delta.order;
            // The book can infer a side or replace the ID on records with special flags
            delta.action == BookAction::Clear
                || delta.flags & OBSERVED_FLAGS != 0
                || order.order_id == 0
                || order
                    .side
                    .is_none_or(|side| self.orders.contains_key(&(side, order.order_id)))
        })
    }

    fn observe_delta(
        &mut self,
        book: &OrderBook,
        delta: &OrderBookDelta,
        observation: BookDeltaObservation,
        mut deleted_orders: Option<&mut OrderConsumptionMap>,
    ) {
        let order = match observation {
            BookDeltaObservation::Before => {
                self.prepare_delta(book, delta, deleted_orders);
                return;
            }
            BookDeltaObservation::After(order) => order,
        };

        if let Some(order) = order {
            self.apply_delta(delta.action, order, deleted_orders.as_deref_mut());
        }

        if RecordFlag::F_LAST.matches(delta.flags) {
            if let Some(deleted_orders) = deleted_orders {
                deleted_orders.clear();
            }

            self.rebase(book);
        }
    }

    fn apply_delta(
        &mut self,
        action: BookAction,
        order: BookOrder,
        deleted_orders: Option<&mut OrderConsumptionMap>,
    ) {
        if action == BookAction::Clear {
            if let Some(deleted_orders) = deleted_orders {
                deleted_orders.clear();
            }

            if self.snapshot.is_none() {
                self.orders.clear();
                self.carried.clear();
            }

            return;
        }

        if action == BookAction::Add && !order.size.is_positive() {
            return;
        }

        let Some(side) = order.side else {
            return;
        };

        let key = (side, order.order_id);

        if action == BookAction::Delete {
            // A snapshot can reuse the ID while its old debit is still needed at rebase
            if let Entry::Occupied(entry) = self.orders.entry(key)
                && entry.get().matches(&order)
            {
                let removed = entry.swap_remove();
                if let Some(deleted_orders) = deleted_orders {
                    deleted_orders.insert(key, removed);
                }
            }

            return;
        }

        if let Some(entry) = deleted_orders.and_then(|orders| orders.swap_remove(&key))
            && action == BookAction::Add
            && entry.matches(&order)
        {
            self.orders.insert(key, entry);
        }

        if self.orders.get(&key).is_some_and(|entry| {
            !entry.matches(&order) && !self.snapshot_contains((side, entry.price))
        }) {
            self.orders.swap_remove(&key);
        }
    }

    fn prepare_delta(
        &mut self,
        book: &OrderBook,
        delta: &OrderBookDelta,
        deleted_orders: Option<&mut OrderConsumptionMap>,
    ) {
        if RecordFlag::F_SNAPSHOT.matches(delta.flags) {
            if delta.action == BookAction::Clear {
                self.begin_snapshot(book, Some(delta));
            }
        } else if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| !snapshot.includes_add(delta))
        {
            // A live record can close the snapshot event when the last snapshot record lacks F_LAST
            if let Some(deleted_orders) = deleted_orders {
                deleted_orders.clear();
            }

            self.rebase(book);
        }
    }

    fn begin_snapshot(&mut self, book: &OrderBook, opening: Option<&OrderBookDelta>) {
        let already_open = self.snapshot.is_some();

        let snapshot = self.snapshot.get_or_insert_with(|| L3ConsumptionSnapshot {
            opening: None,
            levels: IndexMap::new(),
        });

        snapshot.opening = opening.map(|delta| (delta.sequence, delta.ts_init));

        // A replacement snapshot can follow fills at prices the first snapshot did not block
        let order_prices: IndexSet<_> = self
            .orders
            .iter()
            .map(|(&(side, _), order)| (side, order.price))
            .collect();

        if order_prices
            .iter()
            .chain(self.carried.keys())
            .any(|key| !snapshot.levels.contains_key(key))
        {
            for level in book.bids(None).chain(book.asks(None)) {
                let key = (level.price.side, level.price.value.raw());
                let has_order_debit = order_prices.contains(&key);
                let carry = self.carried.get(&key);
                if (!has_order_debit && carry.is_none()) || snapshot.levels.contains_key(&key) {
                    continue;
                }

                let displayed = L3ConsumptionSnapshot::level_size(level);
                if has_order_debit
                    || carry.is_some_and(|&(original, _)| displayed == Some(original))
                {
                    snapshot.levels.insert(key, displayed);
                }
            }
        }

        if !already_open {
            self.carried
                .retain(|key, entry| snapshot.levels.get(key) == Some(&Some(entry.0)));
        }
    }

    fn rebase(&mut self, book: &OrderBook) {
        let Some(snapshot) = self.snapshot.take() else {
            return;
        };

        if self.orders.is_empty() && self.carried.is_empty() {
            return;
        }

        let mut prior = mem::take(&mut self.orders);
        let mut unchanged = IndexMap::new();

        for level in book.bids(None).chain(book.asks(None)) {
            let side = level.price.side;
            let key = (side, level.price.value.raw());
            if let Some(&Some(displayed)) = snapshot.levels.get(&key)
                && L3ConsumptionSnapshot::level_size(level) == Some(displayed)
            {
                unchanged.insert(key, displayed);
            }

            for order in level.iter() {
                let key = (side, order.order_id);
                if let Some(entry) = prior
                    .get(&key)
                    .copied()
                    .filter(|entry| entry.matches(order))
                {
                    prior.swap_remove(&key);
                    self.orders.insert(key, entry);
                }
            }
        }

        self.carried
            .retain(|key, entry| unchanged.get(key) == Some(&entry.0));

        for ((side, _), entry) in prior {
            let key = (side, entry.price);
            if let Some(&displayed) = unchanged.get(&key) {
                let carried = self.carried.entry(key).or_insert((displayed, 0));
                carried.1 += entry.consumed;
            }
        }
    }
}

#[derive(Debug)]
struct L3ConsumptionSnapshot {
    opening: Option<(u64, UnixNanos)>,
    // An overflowing total still blocks the price while order debits are being reconciled
    levels: IndexMap<(OrderSide, PriceRaw), Option<QuantityRaw>>,
}

impl L3ConsumptionSnapshot {
    fn level_size(level: &BookLevel) -> Option<QuantityRaw> {
        level.iter().try_fold(0, |total: QuantityRaw, order| {
            total.checked_add(order.size.raw())
        })
    }

    fn includes_add(&self, delta: &OrderBookDelta) -> bool {
        // Snapshot adds can omit F_SNAPSHOT and share the clear's receipt time
        delta.action == BookAction::Add && self.opening == Some((delta.sequence, delta.ts_init))
    }
}

#[derive(Clone, Copy, Debug)]
struct BookOrderConsumption {
    price: PriceRaw,
    displayed: QuantityRaw,
    consumed: QuantityRaw,
}

impl BookOrderConsumption {
    fn matches(self, order: &BookOrder) -> bool {
        self.price == order.price.raw() && self.displayed == order.size.raw()
    }
}

/// Tracks the best price on one side of an L2 book and the latest event time
/// that may have restated the size displayed at that price.
///
/// A trade at the best price whose event time is later than this time has not
/// been reflected in the displayed size yet, even when another level has since
/// advanced the book's `ts_last`.
#[derive(Debug, Default)]
pub(super) struct TouchObservation {
    price: Option<Price>,
    ts_event: UnixNanos,
}

impl TouchObservation {
    fn observe(&mut self, price: Option<Price>, changed: Option<UnixNanos>, ts_book: UnixNanos) {
        if price != self.price {
            self.price = price;
            self.ts_event = ts_book;
        } else if let Some(ts_changed) = changed {
            self.ts_event = self.ts_event.max(ts_changed);
        }
    }

    fn predates(&self, price_raw: PriceRaw, ts_event: UnixNanos) -> bool {
        self.price.is_some_and(|price| price.raw() == price_raw) && self.ts_event < ts_event
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use nautilus_core::UnixNanos;
    #[cfg(feature = "high-precision")]
    use nautilus_model::types::fixed::FIXED_PRECISION;
    use nautilus_model::{
        data::{
            DEPTH10_LEN, OrderBookDelta, OrderBookDeltas, OrderBookDepth, TradeTick,
            order::BookOrder,
        },
        enums::{
            AggressorSide, BookAction, BookType, LiquiditySide, OmsType, OrderSide, OrderStatus,
            OrderType, RecordFlag, TimeInForce,
        },
        events::{OrderEventAny, OrderEventType},
        identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, TradeId},
        instruments::Instrument,
        orderbook::BookIntegrityError,
        orders::{Order, OrderTestBuilder},
        position::Position,
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    #[cfg(feature = "high-precision")]
    use super::BookLevel;
    use super::OrderMatchingEngine;
    use crate::{
        matching_engine::tests::{
            TestBookFillModel, custom_book_engine, pending_position_fill, process_cached_order,
        },
        models::fill::FillModelHandle,
    };

    #[cfg(feature = "high-precision")]
    #[rstest]
    fn test_consume_trade_level_preserves_native_raw_units() {
        let precision = if Quantity::from_raw_checked(0, 18).is_ok() {
            18
        } else {
            FIXED_PRECISION
        };

        let size = Quantity::from_raw(2_000_000_000_000_000_000, precision);
        let level = BookLevel::from_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1.00"),
            size,
            1,
        ));
        let mut consumption = indexmap::IndexMap::default();
        let mut remaining = size.raw();
        OrderMatchingEngine::consume_trade_level(&mut consumption, &mut remaining, &level, None);
        assert_eq!(remaining, 0);
        assert_eq!(
            consumption[&level.price.value.raw()],
            (size.raw(), size.raw())
        );
    }

    #[rstest]
    fn test_canceled_fok_reverts_only_crossed_consumption_levels(
        #[values(OrderType::Market, OrderType::Limit)] order_type: OrderType,
        #[values(false, true)] reduce_only: bool,
    ) {
        let (mut engine, events) = custom_book_engine(BookType::L2_MBP, true, false);
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from("1502.00"),
                    Quantity::from("5.000"),
                    0,
                ),
                RecordFlag::F_LAST as u8,
                2,
                UnixNanos::from(2),
                UnixNanos::from(2),
            ))
            .unwrap();

        // Prior consumption leaves 6 of 10 at 1501, and 1600 is never crossed
        let size = |qty: &str| Quantity::from(qty).raw();
        engine
            .ask_consumption
            .insert(Price::from("1600.00").raw(), (size("7.000"), size("3.000")));
        engine.ask_consumption.insert(
            Price::from("1501.00").raw(),
            (size("10.000"), size("4.000")),
        );
        let levels_before: Vec<_> = engine.ask_consumption.clone().into_iter().collect();

        // Crossed size is 11, below both the 15 ordered and the 12 reducible
        let position_id = reduce_only.then_some(PositionId::from("FOK-CONSUMPTION-POS"));
        if let Some(position_id) = position_id {
            let (opening, fill) = pending_position_fill(
                &engine.instrument,
                position_id,
                "FOK-CONSUMPTION-OPEN",
                OrderSide::Sell,
                "12.000",
            );
            let position = Position::new(&engine.instrument, fill.clone());
            engine
                .cache
                .borrow_mut()
                .add_order(opening, Some(position_id), None, false)
                .unwrap();
            engine
                .cache
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(fill))
                .unwrap();
            engine
                .cache
                .borrow_mut()
                .add_position(&position, OmsType::Netting)
                .unwrap();
        }

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(engine.instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("15.000"))
            .time_in_force(TimeInForce::Fok)
            .reduce_only(reduce_only)
            .submit(true);

        if order_type == OrderType::Limit {
            builder.price(Price::from("1502.00"));
        }

        let mut order = builder.build();
        engine
            .cache
            .borrow_mut()
            .add_order(order.clone(), position_id, None, false)
            .unwrap();
        engine.process_order(&mut order, AccountId::from("ACCOUNT-001"));

        assert!(
            !events
                .borrow()
                .iter()
                .any(|event| matches!(event, OrderEventAny::Filled(_)))
        );
        assert_eq!(
            engine
                .cache
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Canceled
        );
        let levels_after: Vec<_> = engine.ask_consumption.clone().into_iter().collect();
        assert_eq!(levels_after, levels_before);
        assert!(engine.bid_consumption.is_empty());
        assert_eq!(engine.trade_consumption, 0);
    }

    #[rstest]
    #[case::late_seller(OrderSide::Sell, "1499.00", OrderSide::Buy, "1498.00", "7.000")]
    #[case::late_buyer(OrderSide::Buy, "1501.00", OrderSide::Buy, "1499.00", "7.000")]
    #[case::bid_restatement(OrderSide::Sell, "1499.00", OrderSide::Buy, "1499.00", "10.000")]
    #[case::ask_restatement(OrderSide::Buy, "1501.00", OrderSide::Sell, "1501.00", "10.000")]
    #[case::deeper_print(OrderSide::Sell, "1498.00", OrderSide::Buy, "1498.00", "10.000")]
    fn test_late_print_consumption_at_touch(
        #[case] side: OrderSide,
        #[case] price: &str,
        #[case] update_side: OrderSide,
        #[case] update_price: &str,
        #[case] expected_filled: &str,
    ) {
        // The book is bid 1499.00 x 10 and ask 1501.00 x 10 from ts 1, a level update at
        // ts 4 arrives before a 3.000 print with ts_event 3 that is received at ts 5
        let (mut engine, _) = custom_book_engine(BookType::L2_MBP, true, false);
        let id = engine.instrument.id();

        let (aggressor_side, touch) = match side {
            OrderSide::Buy => (AggressorSide::Buy, dec!(1501)),
            OrderSide::Sell => (AggressorSide::Sell, dec!(1499)),
        };

        let update = OrderBookDelta::new(
            id,
            BookAction::Update,
            BookOrder::new(
                update_side,
                Price::from(update_price),
                Quantity::from("10.000"),
                0,
            ),
            RecordFlag::F_LAST as u8,
            2,
            4.into(),
            4.into(),
        );

        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, vec![update]))
            .unwrap();

        engine.process_trade_tick(&TradeTick::new(
            id,
            Price::from(price),
            Quantity::from("3.000"),
            aggressor_side,
            TradeId::from("LATE-PRINT"),
            3.into(),
            5.into(),
        ));

        let mut ioc = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(id)
            .side(side)
            .price(Price::from(price))
            .quantity(Quantity::from("10.000"))
            .time_in_force(TimeInForce::Ioc)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut ioc, AccountId::from("SIM-001"));

        let cache = engine.cache.borrow();
        let order = cache.order(&ioc.client_order_id()).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from(expected_filled));
        assert_eq!(order.avg_px(), Some(touch));
    }

    #[rstest]
    #[case::partially_applied(true, "7.000")]
    #[case::no_mutation(false, "10.000")]
    fn test_late_print_consumption_after_book_delta_error(
        #[case] restates_touch: bool,
        #[case] expected_book_size: &str,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L2_MBP, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1499.00");
        let deeper_price = Price::from("1498.00");

        // Advance the book timestamp without restating the best bid
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                id,
                BookAction::Update,
                BookOrder::new(OrderSide::Buy, deeper_price, Quantity::from("5.000"), 0),
                RecordFlag::F_LAST as u8,
                2,
                4.into(),
                4.into(),
            ))
            .unwrap();

        let mut deltas = vec![
            OrderBookDelta::new(
                id,
                BookAction::Update,
                BookOrder::new(OrderSide::Buy, price, Quantity::from("7.000"), 0),
                0,
                3,
                4.into(),
                4.into(),
            ),
            OrderBookDelta::new(
                id,
                BookAction::Delete,
                BookOrder::new(None, deeper_price, Quantity::from("0.000"), 0),
                0,
                3,
                4.into(),
                4.into(),
            ),
        ];

        if !restates_touch {
            deltas.swap(0, 1);
        }

        deltas[1].flags = RecordFlag::F_LAST as u8;
        let error = engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, deltas))
            .unwrap_err();

        engine.process_trade_tick(&TradeTick::new(
            id,
            price,
            Quantity::from("3.000"),
            AggressorSide::Sell,
            TradeId::from("LATE-PRINT"),
            3.into(),
            5.into(),
        ));

        let mut ioc = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(id)
            .side(OrderSide::Sell)
            .price(price)
            .quantity(Quantity::from("10.000"))
            .time_in_force(TimeInForce::Ioc)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut ioc, AccountId::from("SIM-001"));

        assert_eq!(
            error.downcast_ref::<BookIntegrityError>(),
            Some(&BookIntegrityError::NoOrderSide)
        );
        assert_eq!(
            engine.book.best_bid_size(),
            Some(Quantity::from(expected_book_size))
        );
        let cache = engine.cache.borrow();
        let order = cache.order(&ioc.client_order_id()).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("7.000"));
        assert_eq!(order.avg_px(), Some(dec!(1499)));
    }

    #[rstest]
    fn test_readded_l2_level_has_fresh_liquidity(#[values(false, true)] batched: bool) {
        let (mut engine, _) = custom_book_engine(BookType::L2_MBP, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1499.00");

        // The print takes the whole bid, which is then deleted and re-added at the same size
        engine.process_trade_tick(&TradeTick::new(
            id,
            price,
            Quantity::from("10.000"),
            AggressorSide::Sell,
            TradeId::from("PRIOR-LEVEL"),
            2.into(),
            2.into(),
        ));

        let deltas = [
            (3_u64, BookAction::Delete, "0.000"),
            (4, BookAction::Add, "10.000"),
        ]
        .map(|(ts, action, size)| {
            OrderBookDelta::new(
                id,
                action,
                BookOrder::new(OrderSide::Buy, price, Quantity::from(size), 0),
                RecordFlag::F_LAST as u8,
                ts,
                ts.into(),
                ts.into(),
            )
        });

        if batched {
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, deltas.to_vec()))
                .unwrap();
        } else {
            for delta in deltas {
                engine.process_order_book_delta(&delta).unwrap();
            }
        }

        let mut ioc = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(id)
            .side(OrderSide::Sell)
            .price(price)
            .quantity(Quantity::from("10.000"))
            .time_in_force(TimeInForce::Ioc)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut ioc, AccountId::from("SIM-001"));

        let cache = engine.cache.borrow();
        assert_eq!(
            cache.order(&ioc.client_order_id()).unwrap().filled_qty(),
            Quantity::from("10.000")
        );
    }

    #[rstest]
    #[case::add(L3BookChange::Add, "2.000", "52.000")]
    #[case::replace(L3BookChange::Replace, "46.000", "8.000")]
    #[case::replace_batched(L3BookChange::ReplaceBatched, "46.000", "8.000")]
    #[case::reuse_id(L3BookChange::ReuseId, "46.000", "8.000")]
    #[case::replace_resized(L3BookChange::ReplaceResized, "45.000", "9.000")]
    #[case::failed_batch(L3BookChange::FailedBatch, "46.000", "8.000")]
    #[case::snapshot(L3BookChange::Snapshot, "2.000", "52.000")]
    #[case::snapshot_batched(L3BookChange::SnapshotBatched, "2.000", "52.000")]
    #[case::snapshot_then_reuse_id(L3BookChange::SnapshotThenReuseId { last: true }, "46.000", "8.000")]
    #[case::snapshot_then_live_event(L3BookChange::SnapshotThenReuseId { last: false }, "46.000", "8.000")]
    #[case::snapshot_then_live_batch(L3BookChange::SnapshotThenLiveBatch, "46.000", "8.000")]
    #[case::depth_reset(L3BookChange::DepthReset, "46.000", "8.000")]
    #[case::aggregate_resize(L3BookChange::AggregateResize, "48.000", "6.000")]
    fn test_l3_consumption_follows_order_identity(
        #[case] change: L3BookChange,
        #[case] new_size: &str,
        #[case] leaves: &str,
    ) {
        let (mut engine, events) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let initial_size = Quantity::from("46.000");
        let new_size = Quantity::from(new_size);

        let delta = |ts: u64, action, order, flags| {
            OrderBookDelta::new(id, action, order, flags, ts, ts.into(), ts.into())
        };

        let ask = |order_id, size| BookOrder::new(OrderSide::Sell, price, size, order_id);
        let last = RecordFlag::F_LAST as u8;
        engine
            .process_order_book_delta(&delta(2, BookAction::Clear, BookOrder::default(), last))
            .unwrap();

        let initial_id = if change == L3BookChange::AggregateResize {
            0
        } else {
            11
        };

        let first_ask = ask(initial_id, initial_size);
        engine
            .process_order_book_delta(&delta(3, BookAction::Add, first_ask, last))
            .unwrap();
        let displayed_id = engine
            .get_book()
            .asks(None)
            .next()
            .unwrap()
            .first()
            .unwrap()
            .order_id;

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(id)
            .side(OrderSide::Buy)
            .price(price)
            .quantity(Quantity::from("100.000"))
            .time_in_force(TimeInForce::Gtc)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

        let next_id = match change {
            L3BookChange::AggregateResize => 0,
            L3BookChange::ReuseId
            | L3BookChange::ReplaceResized
            | L3BookChange::FailedBatch
            | L3BookChange::DepthReset
            | L3BookChange::SnapshotThenReuseId { .. }
            | L3BookChange::SnapshotThenLiveBatch => 11,
            _ => 13,
        };

        let second_ask = ask(next_id, new_size);
        let add = delta(5, BookAction::Add, second_ask, last);

        match change {
            L3BookChange::Replace => {
                let delete = delta(4, BookAction::Delete, first_ask, last);
                engine.process_order_book_delta(&delete).unwrap();
                engine.process_order_book_delta(&add).unwrap();
            }
            L3BookChange::ReplaceBatched | L3BookChange::ReplaceResized => {
                let delete = delta(5, BookAction::Delete, first_ask, 0);
                engine
                    .process_order_book_deltas(&OrderBookDeltas::new(id, vec![delete, add]))
                    .unwrap();
            }
            L3BookChange::ReuseId => {
                let delete = delta(4, BookAction::Delete, first_ask, last);
                engine
                    .process_order_book_deltas(&OrderBookDeltas::new(id, vec![delete, add]))
                    .unwrap();
            }
            L3BookChange::FailedBatch => {
                let mut order_without_side = first_ask;
                order_without_side.side = None;
                let delete = delta(4, BookAction::Delete, order_without_side, 0);
                order_without_side.order_id = 777;
                let invalid = delta(4, BookAction::Add, order_without_side, last);
                let error = engine
                    .process_order_book_deltas(&OrderBookDeltas::new(id, vec![delete, invalid]))
                    .unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<BookIntegrityError>(),
                    Some(BookIntegrityError::NoOrderSide)
                ));
                engine.process_order_book_delta(&add).unwrap();
            }
            L3BookChange::Snapshot | L3BookChange::SnapshotBatched => {
                let clear = OrderBookDelta::clear(id, 5, 5.into(), 5.into());
                let snapshot = RecordFlag::F_SNAPSHOT as u8;
                let restate = delta(5, BookAction::Add, first_ask, snapshot);
                let add = delta(5, BookAction::Add, second_ask, snapshot | last);

                if change == L3BookChange::SnapshotBatched {
                    engine
                        .process_order_book_deltas(&OrderBookDeltas::new(
                            id,
                            vec![clear, restate, add],
                        ))
                        .unwrap();
                } else {
                    for delta in [clear, restate, add] {
                        engine.process_order_book_delta(&delta).unwrap();
                    }
                }
            }
            L3BookChange::SnapshotThenReuseId { last: is_last } => {
                let mut clear = OrderBookDelta::clear(id, 4, 4.into(), 4.into());
                if is_last {
                    clear.flags |= last;
                }

                engine
                    .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
                    .unwrap();
            }
            L3BookChange::SnapshotThenLiveBatch => {
                let clear = OrderBookDelta::clear(id, 4, 4.into(), 4.into());
                engine
                    .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear]))
                    .unwrap();
                engine
                    .process_order_book_deltas(&OrderBookDeltas::new(id, vec![add]))
                    .unwrap();
            }
            L3BookChange::DepthReset => {
                engine
                    .process_order_book_depth(&OrderBookDepth::new(
                        id,
                        [BookOrder::default(); DEPTH10_LEN],
                        [BookOrder::default(); DEPTH10_LEN],
                        [0; DEPTH10_LEN],
                        [0; DEPTH10_LEN],
                        0,
                        4,
                        4.into(),
                        4.into(),
                    ))
                    .unwrap();
                engine.process_order_book_delta(&add).unwrap();
            }
            L3BookChange::Add | L3BookChange::AggregateResize => {
                engine.process_order_book_delta(&add).unwrap();
            }
        }

        let fills = events
            .borrow()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => {
                    Some((fill.last_px, fill.last_qty, fill.liquidity_side))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        let cache = engine.cache.borrow();
        let actual = cache.order(&order.client_order_id()).unwrap();

        let expected_book = match change {
            L3BookChange::Add | L3BookChange::Snapshot | L3BookChange::SnapshotBatched => {
                vec![(11, initial_size), (13, new_size)]
            }
            L3BookChange::AggregateResize => {
                vec![(displayed_id, new_size)]
            }
            _ => vec![(next_id, new_size)],
        };

        let displayed = engine
            .get_book()
            .get_orders_at_level(price, OrderSide::Buy)
            .into_iter()
            .map(|order| (order.order_id, order.size))
            .collect::<Vec<_>>();

        assert_eq!(
            fills,
            [
                (price, initial_size, LiquiditySide::Taker),
                (price, new_size, LiquiditySide::Maker),
            ],
        );
        assert_eq!(actual.leaves_qty(), Quantity::from(leaves));
        assert_eq!(displayed, expected_book);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum L3BookChange {
        Add,
        Replace,
        ReplaceBatched,
        ReuseId,
        ReplaceResized,
        FailedBatch,
        Snapshot,
        SnapshotBatched,
        SnapshotThenReuseId { last: bool },
        SnapshotThenLiveBatch,
        DepthReset,
        AggregateResize,
    }

    #[rstest]
    #[case::live(false, false, "2.000", OrderStatus::Canceled)]
    #[case::snapshot(true, false, "2.000", OrderStatus::Canceled)]
    #[case::after_snapshot(true, true, "10.000", OrderStatus::Filled)]
    fn test_l3_requeue_preserves_consumption(
        #[case] snapshot: bool,
        #[case] closes_snapshot: bool,
        #[case] expected_size: &str,
        #[case] expected_status: OrderStatus,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let consumed = Quantity::from("10.000");
        let fresh_size = Quantity::from("2.000");
        let original = BookOrder::new(OrderSide::Sell, price, consumed, 11);
        let fresh = BookOrder::new(OrderSide::Sell, price, fresh_size, 13);
        let last = RecordFlag::F_LAST as u8;

        let flags = if snapshot {
            RecordFlag::F_SNAPSHOT as u8
        } else {
            0
        };

        let delta = |action, order, flags, seq: u64| {
            OrderBookDelta::new(id, action, order, flags, seq, seq.into(), seq.into())
        };

        engine
            .process_order_book_depth(&l3_ask_depth(id, original, 2))
            .unwrap();
        let first = submit_l3_ioc(&mut engine, "L3-REQUEUE-FIRST", price, consumed);
        if snapshot {
            engine
                .process_order_book_delta(&OrderBookDelta::clear(id, 3, 3.into(), 3.into()))
                .unwrap();
            engine
                .process_order_book_delta(&delta(BookAction::Add, original, flags, 3))
                .unwrap();
        }

        let (seq, final_flags) = if closes_snapshot {
            (4, last)
        } else {
            (3, flags | last)
        };

        let updates = vec![
            delta(
                BookAction::Delete,
                BookOrder {
                    size: Quantity::zero(3),
                    ..original
                },
                flags,
                3,
            ),
            delta(BookAction::Add, fresh, flags, 3),
            delta(BookAction::Add, original, final_flags, seq),
        ];
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, updates))
            .unwrap();
        let after = submit_l3_ioc(&mut engine, "L3-REQUEUE-AFTER", price, consumed);

        assert_eq!(first, (consumed, OrderStatus::Filled));
        assert_eq!(after, (Quantity::from(expected_size), expected_status));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [fresh, original]
        );
    }

    #[rstest]
    fn test_l3_snapshot_requeue_preserves_debit_at_prior_price(
        #[values(false, true)] requeue: bool,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let deeper = Price::from("1502.00");
        let size = Quantity::from("10.000");
        let original = BookOrder::new(OrderSide::Sell, price, size, 11);
        let replacement = BookOrder::new(OrderSide::Sell, price, size, 13);

        let reused = BookOrder {
            price: deeper,
            ..original
        };

        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        let delta = |action, order, flags| {
            OrderBookDelta::new(id, action, order, flags, 3, 3.into(), 3.into())
        };

        engine
            .process_order_book_depth(&l3_ask_depth(id, original, 2))
            .unwrap();
        let first = submit_l3_ioc(&mut engine, "L3-REUSED-ID-BEFORE", price, size);

        let mut updates = vec![
            OrderBookDelta::clear(id, 3, 3.into(), 3.into()),
            delta(BookAction::Add, replacement, snapshot),
        ];

        if requeue {
            updates.push(delta(BookAction::Add, reused, snapshot));
            updates.push(delta(
                BookAction::Delete,
                BookOrder {
                    size: Quantity::zero(3),
                    ..reused
                },
                snapshot,
            ));
        }

        updates.push(delta(BookAction::Add, reused, snapshot | last));
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, updates))
            .unwrap();

        let after = submit_l3_ioc(&mut engine, "L3-REUSED-ID-AFTER", price, size);
        let deeper_fill = submit_l3_ioc(&mut engine, "L3-REUSED-ID-DEEPER", deeper, size);
        assert_eq!(first, (size, OrderStatus::Filled));
        assert_eq!(after, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(deeper_fill, (size, OrderStatus::Filled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [replacement]
        );
        assert_eq!(
            engine
                .get_book()
                .get_orders_at_level(deeper, OrderSide::Buy),
            [reused]
        );
    }

    #[rstest]
    #[case::inferred_side(None, 0)]
    #[case::publisher_metadata(Some(OrderSide::Sell), 1 << 1)]
    fn test_l3_price_update_releases_order_consumption(
        #[case] side: Option<OrderSide>,
        #[case] flags: u8,
        #[values(false, true)] batched: bool,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");
        let order = BookOrder::new(OrderSide::Sell, price, size, 11);
        let flags = flags | RecordFlag::F_LAST as u8;

        let update = |order, seq: u64| {
            OrderBookDelta::new(
                id,
                BookAction::Update,
                order,
                flags,
                seq,
                seq.into(),
                seq.into(),
            )
        };

        engine
            .process_order_book_depth(&l3_ask_depth(id, order, 2))
            .unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-PRICE-BEFORE", price, size);

        let moved = BookOrder {
            side,
            price: Price::from("1502.00"),
            ..order
        };

        let updates = [update(moved, 3), update(order, 4)];

        if batched {
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, updates.to_vec()))
                .unwrap();
        } else {
            for update in &updates {
                engine.process_order_book_delta(update).unwrap();
            }
        }

        let returned = submit_l3_ioc(&mut engine, "L3-PRICE-AFTER", price, size);

        assert_eq!(initial, (size, OrderStatus::Filled));
        assert_eq!(returned, (size, OrderStatus::Filled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [order]
        );
    }

    #[rstest]
    #[case::mbp(RecordFlag::F_MBP)]
    #[case::tob(RecordFlag::F_TOB)]
    fn test_l3_normalized_size_update_releases_order_consumption(#[case] flag: RecordFlag) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");
        let original = BookOrder::new(OrderSide::Sell, price, size, 11);
        let mut depth = l3_ask_depth(id, original, 2);
        depth.flags |= flag as u8;
        engine.process_order_book_depth(&depth).unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-NORMALIZED-BEFORE", price, size);

        let update = |size, sequence: u64| {
            OrderBookDelta::new(
                id,
                BookAction::Update,
                BookOrder { size, ..original },
                flag as u8 | RecordFlag::F_LAST as u8,
                sequence,
                sequence.into(),
                sequence.into(),
            )
        };

        let deltas = vec![update(Quantity::from("5.000"), 3), update(size, 4)];
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, deltas))
            .unwrap();
        let after = submit_l3_ioc(&mut engine, "L3-NORMALIZED-AFTER", price, size);

        assert_eq!(initial, (size, OrderStatus::Filled));
        assert_eq!(after, (size, OrderStatus::Filled));
        assert_eq!(
            engine
                .get_book()
                .get_quantity_at_level(price, OrderSide::Buy, 3),
            size
        );
    }

    #[rstest]
    fn test_l3_replacement_snapshot_reconciles_fills_during_rebuild(
        #[values(false, true)] batched: bool,
        #[values(false, true)] depth: bool,
        #[values(false, true)] resize: bool,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");
        let original = BookOrder::new(OrderSide::Sell, price, size, 11);
        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        let clear = OrderBookDelta::clear(id, 2, 2.into(), 2.into());

        let add = OrderBookDelta::new(
            id,
            BookAction::Add,
            original,
            snapshot,
            2,
            2.into(),
            2.into(),
        );

        if batched {
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
                .unwrap();
        } else {
            engine.process_order_book_delta(&clear).unwrap();
            engine.process_order_book_delta(&add).unwrap();
        }

        let initial = submit_l3_ioc(&mut engine, "L3-REBUILD-FIRST", price, size);

        let replacement_size = if resize {
            let resized = Quantity::from("5.000");

            let update = OrderBookDelta::new(
                id,
                BookAction::Update,
                BookOrder {
                    size: resized,
                    ..original
                },
                snapshot,
                2,
                2.into(),
                2.into(),
            );

            engine.process_order_book_delta(&update).unwrap();
            resized
        } else {
            size
        };

        let replacement = BookOrder::new(OrderSide::Sell, price, replacement_size, 13);

        if depth {
            engine
                .process_order_book_depth(&l3_ask_depth(id, replacement, 3))
                .unwrap();
        } else {
            let clear = OrderBookDelta::clear(id, 3, 3.into(), 3.into());

            let add = OrderBookDelta::new(
                id,
                BookAction::Add,
                replacement,
                snapshot | last,
                3,
                3.into(),
                3.into(),
            );

            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
                .unwrap();
        }

        let after = submit_l3_ioc(&mut engine, "L3-REBUILD-SECOND", price, replacement_size);

        assert_eq!(initial, (size, OrderStatus::Filled));
        assert_eq!(
            after,
            if resize {
                (Quantity::from("5.000"), OrderStatus::Filled)
            } else {
                (Quantity::zero(3), OrderStatus::Canceled)
            }
        );
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [replacement]
        );
        assert_eq!(
            engine
                .get_book()
                .get_quantity_at_level(price, OrderSide::Buy, 3),
            replacement_size
        );
    }

    #[rstest]
    fn test_l3_rejected_live_delta_keeps_snapshot_open(#[values(false, true)] batched: bool) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");
        let original = BookOrder::new(OrderSide::Sell, price, size, 11);
        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        let mut initial_clear = OrderBookDelta::clear(id, 1, 1.into(), 1.into());
        initial_clear.flags |= last;
        engine.process_order_book_delta(&initial_clear).unwrap();
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                id,
                BookAction::Add,
                original,
                last,
                2,
                2.into(),
                2.into(),
            ))
            .unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-REJECTED-FIRST", price, size);
        let clear = OrderBookDelta::clear(id, 3, 3.into(), 3.into());
        let mut invalid = original;
        invalid.side = None;
        invalid.order_id = 777;
        let invalid =
            OrderBookDelta::new(id, BookAction::Add, invalid, last, 4, 4.into(), 4.into());

        let error = if batched {
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, invalid]))
                .unwrap_err()
        } else {
            engine.process_order_book_delta(&clear).unwrap();
            engine.process_order_book_delta(&invalid).unwrap_err()
        };

        let empty_after_error = engine.get_book().get_orders_at_level(price, OrderSide::Buy);
        let clear = OrderBookDelta::clear(id, 5, 5.into(), 5.into());

        let restate = OrderBookDelta::new(
            id,
            BookAction::Add,
            original,
            snapshot | last,
            5,
            5.into(),
            5.into(),
        );

        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, restate]))
            .unwrap();
        let after = submit_l3_ioc(&mut engine, "L3-REJECTED-SECOND", price, size);

        assert_eq!(initial, (size, OrderStatus::Filled));
        assert!(matches!(
            error.downcast_ref::<BookIntegrityError>(),
            Some(BookIntegrityError::NoOrderSide)
        ));
        assert_eq!(empty_after_error, []);
        assert_eq!(after, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [original]
        );
        assert_eq!(
            engine
                .get_book()
                .get_quantity_at_level(price, OrderSide::Buy, 3),
            size
        );
    }

    #[rstest]
    fn test_l3_skipped_delta_can_finish_snapshot(#[values(false, true)] batched: bool) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("2.000");
        let debit = Quantity::from("1.000");
        let order = BookOrder::new(OrderSide::Sell, price, size, 11);
        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        engine
            .process_order_book_depth(&l3_ask_depth(id, order, 2))
            .unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-SKIP-FIRST", price, debit);
        engine
            .process_order_book_delta(&OrderBookDelta::clear(id, 3, 3.into(), 3.into()))
            .unwrap();
        let restate =
            OrderBookDelta::new(id, BookAction::Add, order, snapshot, 3, 3.into(), 3.into());

        let unknown = BookOrder {
            side: None,
            order_id: 777,
            ..order
        };

        let skip = OrderBookDelta::new(
            id,
            BookAction::Delete,
            unknown,
            snapshot | last,
            3,
            3.into(),
            3.into(),
        );

        if batched {
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![restate, skip]))
                .unwrap();
        } else {
            for delta in [restate, skip] {
                engine.process_order_book_delta(&delta).unwrap();
            }
        }

        let after = submit_l3_ioc(&mut engine, "L3-SKIP-AFTER", price, size);

        assert_eq!(initial, (debit, OrderStatus::Filled));
        assert_eq!(after, (Quantity::from("1.000"), OrderStatus::Canceled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [order]
        );
    }

    #[rstest]
    fn test_l3_live_clear_discards_unmatched_snapshot_consumption(
        #[values(false, true)] batched: bool,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");
        let ask = |order_id| BookOrder::new(OrderSide::Sell, price, size, order_id);

        engine
            .process_order_book_depth(&l3_ask_depth(id, ask(11), 2))
            .unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-LIVE-CLEAR-FIRST", price, size);
        engine
            .process_order_book_depth(&l3_ask_depth(id, ask(13), 3))
            .unwrap();
        let carried = submit_l3_ioc(&mut engine, "L3-LIVE-CLEAR-PRESERVED", price, size);

        let clear = OrderBookDelta::new(
            id,
            BookAction::Clear,
            BookOrder::default(),
            0,
            4,
            4.into(),
            4.into(),
        );

        let add = OrderBookDelta::new(
            id,
            BookAction::Add,
            ask(17),
            RecordFlag::F_LAST as u8,
            4,
            4.into(),
            4.into(),
        );

        if batched {
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
                .unwrap();
        } else {
            engine.process_order_book_delta(&clear).unwrap();
            engine.process_order_book_delta(&add).unwrap();
        }

        let after = submit_l3_ioc(&mut engine, "L3-LIVE-CLEAR-AFTER", price, size);

        assert_eq!(initial, (size, OrderStatus::Filled));
        assert_eq!(carried, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(after, (size, OrderStatus::Filled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [ask(17)]
        );
        assert_eq!(
            engine
                .get_book()
                .get_quantity_at_level(price, OrderSide::Buy, 3),
            size
        );
    }

    #[rstest]
    fn test_l3_replacement_snapshot_does_not_revive_deleted_price_carry() {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");
        let ask = |order_id| BookOrder::new(OrderSide::Sell, price, size, order_id);
        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        let book_snapshot = |seq: u64, order, flags| {
            let clear = OrderBookDelta::clear(id, seq, seq.into(), seq.into());

            let add = OrderBookDelta::new(
                id,
                BookAction::Add,
                order,
                flags,
                seq,
                seq.into(),
                seq.into(),
            );

            OrderBookDeltas::new(id, vec![clear, add])
        };

        engine
            .process_order_book_deltas(&book_snapshot(2, ask(11), snapshot | last))
            .unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-DELETED-CARRY-FIRST", price, size);
        engine
            .process_order_book_deltas(&book_snapshot(3, ask(13), snapshot | last))
            .unwrap();
        let carried = submit_l3_ioc(&mut engine, "L3-DELETED-CARRY-PRESERVED", price, size);

        let delete =
            OrderBookDelta::new(id, BookAction::Delete, ask(13), last, 4, 4.into(), 4.into());
        engine.process_order_book_delta(&delete).unwrap();
        let empty = engine.get_book().get_orders_at_level(price, OrderSide::Buy);
        engine
            .process_order_book_deltas(&book_snapshot(5, ask(17), snapshot))
            .unwrap();
        engine
            .process_order_book_depth(&l3_ask_depth(id, ask(19), 6))
            .unwrap();
        let recovered = submit_l3_ioc(&mut engine, "L3-DELETED-CARRY-RECOVERED", price, size);

        assert_eq!(initial, (size, OrderStatus::Filled));
        assert_eq!(carried, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(empty, []);
        assert_eq!(recovered, (size, OrderStatus::Filled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [ask(19)]
        );
        assert_eq!(
            engine
                .get_book()
                .get_quantity_at_level(price, OrderSide::Buy, 3),
            size
        );
    }

    #[rstest]
    fn test_l3_expired_carry_does_not_block_streamed_snapshot_fills() {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");
        let resized = Quantity::from("5.000");
        let ask = |order_id, size| BookOrder::new(OrderSide::Sell, price, size, order_id);
        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        let delta = |seq: u64, action, order, flags| {
            OrderBookDelta::new(id, action, order, flags, seq, seq.into(), seq.into())
        };

        engine
            .process_order_book_depth(&l3_ask_depth(id, ask(11, size), 2))
            .unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-EXPIRED-FIRST", price, size);
        engine
            .process_order_book_depth(&l3_ask_depth(id, ask(13, size), 3))
            .unwrap();
        let carried = submit_l3_ioc(&mut engine, "L3-EXPIRED-CARRY", price, size);
        engine
            .process_order_book_delta(&delta(4, BookAction::Update, ask(13, resized), last))
            .unwrap();
        engine
            .process_order_book_delta(&OrderBookDelta::clear(id, 5, 5.into(), 5.into()))
            .unwrap();
        let restated = ask(17, resized);
        engine
            .process_order_book_delta(&delta(5, BookAction::Add, restated, snapshot))
            .unwrap();
        let fresh = submit_l3_ioc(&mut engine, "L3-EXPIRED-FRESH", price, resized);
        engine
            .process_order_book_delta(&delta(5, BookAction::Update, restated, snapshot | last))
            .unwrap();
        let after_close = submit_l3_ioc(&mut engine, "L3-EXPIRED-AFTER", price, resized);

        assert_eq!(initial, (size, OrderStatus::Filled));
        assert_eq!(carried, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(fresh, (resized, OrderStatus::Filled));
        assert_eq!(after_close, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [restated]
        );
    }

    #[cfg(not(feature = "high-precision"))]
    #[rstest]
    fn test_l3_snapshot_handles_raw_level_size_overflow(
        #[values(false, true)] overflow_before_clear: bool,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let consumed = Quantity::from("1.000");
        let displayed = Quantity::from("2.000");
        let order = BookOrder::new(OrderSide::Sell, price, displayed, 11);
        let large = Quantity::from("10000000000.000");
        let snapshot = RecordFlag::F_SNAPSHOT as u8;
        let last = RecordFlag::F_LAST as u8;

        let add = |seq: u64, order, flags| {
            OrderBookDelta::new(
                id,
                BookAction::Add,
                order,
                flags,
                seq,
                seq.into(),
                seq.into(),
            )
        };

        let large_orders = |seq, flags| {
            let first = BookOrder::new(OrderSide::Sell, price, large, 13);
            let second = BookOrder::new(OrderSide::Sell, price, large, 17);

            OrderBookDeltas::new(
                id,
                vec![add(seq, first, flags), add(seq, second, flags | last)],
            )
        };

        engine
            .process_order_book_depth(&l3_ask_depth(id, order, 2))
            .unwrap();
        let initial = submit_l3_ioc(&mut engine, "L3-LARGE-FIRST", price, consumed);
        if overflow_before_clear {
            engine
                .process_order_book_deltas(&large_orders(3, 0))
                .unwrap();
        }

        engine
            .process_order_book_delta(&OrderBookDelta::clear(id, 4, 4.into(), 4.into()))
            .unwrap();
        engine
            .process_order_book_delta(&add(4, order, snapshot))
            .unwrap();
        let pending = submit_l3_ioc(&mut engine, "L3-LARGE-PENDING", price, displayed);
        if overflow_before_clear {
            engine
                .process_order_book_delta(&add(4, order, snapshot | last))
                .unwrap();
        } else {
            engine
                .process_order_book_deltas(&large_orders(4, snapshot))
                .unwrap();
            engine
                .process_order_book_depth(&l3_ask_depth(id, order, 5))
                .unwrap();
        }

        let after = submit_l3_ioc(&mut engine, "L3-LARGE-AFTER", price, displayed);

        assert_eq!(initial, (consumed, OrderStatus::Filled));
        assert_eq!(pending, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(after, (Quantity::from("1.000"), OrderStatus::Canceled));
        assert_eq!(
            engine.get_book().get_orders_at_level(price, OrderSide::Buy),
            [order]
        );
    }

    fn l3_ask_depth(id: InstrumentId, order: BookOrder, seq: u64) -> OrderBookDepth {
        let mut asks = [BookOrder::default(); DEPTH10_LEN];
        asks[0] = order;
        let mut ask_counts = [0; DEPTH10_LEN];
        ask_counts[0] = 1;

        OrderBookDepth::new(
            id,
            [BookOrder::default(); DEPTH10_LEN],
            asks,
            [0; DEPTH10_LEN],
            ask_counts,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
            seq,
            seq.into(),
            seq.into(),
        )
    }

    fn submit_l3_ioc(
        engine: &mut OrderMatchingEngine,
        order_id: &str,
        price: Price,
        size: Quantity,
    ) -> (Quantity, OrderStatus) {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::from(order_id))
            .instrument_id(engine.instrument.id())
            .side(OrderSide::Buy)
            .price(price)
            .quantity(size)
            .time_in_force(TimeInForce::Ioc)
            .submit(true)
            .build();
        process_cached_order(engine, &mut order, AccountId::from("SIM-001"));
        let cache = engine.cache.borrow();
        let cached = cache.order(&order.client_order_id()).unwrap();
        (cached.filled_qty(), cached.status())
    }

    #[rstest]
    #[case::market(OrderType::Market)]
    #[case::limit(OrderType::Limit)]
    fn test_canceled_l3_fok_restores_consumption(#[case] order_type: OrderType) {
        let (mut engine, events) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");

        let submit = |engine: &mut OrderMatchingEngine, client_order_id, order_type, tif, size| {
            let mut builder = OrderTestBuilder::new(order_type);
            builder
                .client_order_id(ClientOrderId::from(client_order_id))
                .instrument_id(id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from(size))
                .time_in_force(tif)
                .submit(true);

            if order_type == OrderType::Limit {
                builder.price(price);
            }

            let mut order = builder.build();
            process_cached_order(engine, &mut order, AccountId::from("SIM-001"));
            order.client_order_id()
        };

        engine
            .process_order_book_delta(&OrderBookDelta::new(
                id,
                BookAction::Add,
                BookOrder::new(OrderSide::Sell, price, Quantity::from("4.000"), 12),
                RecordFlag::F_LAST as u8,
                2,
                2.into(),
                2.into(),
            ))
            .unwrap();

        let first = submit(
            &mut engine,
            "L3-FIRST",
            OrderType::Limit,
            TimeInForce::Ioc,
            "4.000",
        );
        let fok = submit(
            &mut engine,
            "L3-FOK",
            order_type,
            TimeInForce::Fok,
            "11.000",
        );
        let subsequent = submit(
            &mut engine,
            "L3-IOC",
            OrderType::Limit,
            TimeInForce::Ioc,
            "10.000",
        );

        let cache = engine.cache.borrow();
        let fok = cache.order(&fok).unwrap();

        let fills = events
            .borrow()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => {
                    Some((fill.client_order_id, fill.last_px, fill.last_qty))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(fok.status(), OrderStatus::Canceled);
        assert_eq!(
            fills,
            [
                (first, price, Quantity::from("4.000")),
                (subsequent, price, Quantity::from("10.000")),
            ],
        );
    }

    #[rstest]
    fn test_l3_consumption_keeps_trade_reservations_at_price_levels() {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let deeper = Price::from("1502.00");

        let add = |engine: &mut OrderMatchingEngine, ts: u64, price, order_id, size| {
            engine
                .process_order_book_delta(&OrderBookDelta::new(
                    id,
                    BookAction::Add,
                    BookOrder::new(OrderSide::Sell, price, Quantity::from(size), order_id),
                    RecordFlag::F_LAST as u8,
                    ts,
                    ts.into(),
                    ts.into(),
                ))
                .unwrap();
        };

        let consume = |engine: &mut OrderMatchingEngine, client_order_id, price, size| {
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(ClientOrderId::from(client_order_id))
                .instrument_id(id)
                .side(OrderSide::Buy)
                .price(price)
                .quantity(Quantity::from(size))
                .time_in_force(TimeInForce::Ioc)
                .submit(true)
                .build();
            process_cached_order(engine, &mut order, AccountId::from("SIM-001"));

            let cache = engine.cache.borrow();
            let cached = cache.order(&order.client_order_id()).unwrap();
            (cached.filled_qty(), cached.avg_px())
        };

        add(&mut engine, 2, deeper, 12, "10.000");
        let initial = consume(&mut engine, "L3-SIM", price, "4.000");
        engine.process_trade_tick(&TradeTick::new(
            id,
            deeper,
            Quantity::from("8.000"),
            AggressorSide::Buy,
            TradeId::from("L3-TRADE"),
            3.into(),
            3.into(),
        ));
        let before_delta = consume(&mut engine, "L3-BEFORE-DELTA", deeper, "10.000");
        add(&mut engine, 4, price, 13, "2.000");
        let after_delta = consume(&mut engine, "L3-AFTER-DELTA", price, "10.000");

        assert_eq!(initial, (Quantity::from("4.000"), Some(dec!(1501))));
        assert_eq!(before_delta, (Quantity::from("8.000"), Some(dec!(1502))));
        assert_eq!(after_delta, (Quantity::from("8.000"), Some(dec!(1501))));
    }

    #[rstest]
    fn test_l3_consumption_skips_trade_reserved_orders() {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let size = Quantity::from("10.000");

        let submit = |engine: &mut OrderMatchingEngine, client_order_id| {
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(ClientOrderId::from(client_order_id))
                .instrument_id(id)
                .side(OrderSide::Buy)
                .price(price)
                .quantity(size)
                .time_in_force(TimeInForce::Ioc)
                .submit(true)
                .build();
            process_cached_order(engine, &mut order, AccountId::from("SIM-001"));
            let cache = engine.cache.borrow();
            cache.order(&order.client_order_id()).unwrap().filled_qty()
        };

        let delta = |ts: u64, action, order_id| {
            OrderBookDelta::new(
                id,
                action,
                BookOrder::new(OrderSide::Sell, price, size, order_id),
                RecordFlag::F_LAST as u8,
                ts,
                ts.into(),
                ts.into(),
            )
        };

        engine
            .process_order_book_delta(&delta(2, BookAction::Add, 12))
            .unwrap();
        engine.process_trade_tick(&TradeTick::new(
            id,
            price,
            size,
            AggressorSide::Buy,
            TradeId::from("L3-HEAD-TRADE"),
            3.into(),
            3.into(),
        ));
        let before_delete = submit(&mut engine, "L3-TRADE-FIRST");
        engine
            .process_order_book_delta(&delta(4, BookAction::Delete, 0))
            .unwrap();
        let after_delete = submit(&mut engine, "L3-TRADE-SECOND");

        assert_eq!(before_delete, size);
        assert_eq!(after_delete, Quantity::zero(3));
    }

    #[rstest]
    #[case::ids_shift_up(
        3,
        "10.000",
        L3SnapshotTrade::None,
        "10.000",
        L3SnapshotDelivery::Batch
    )]
    #[case::ids_shift_down(
        0,
        "10.000",
        L3SnapshotTrade::None,
        "10.000",
        L3SnapshotDelivery::Batch
    )]
    #[case::level_size_changes(
        3,
        "15.000",
        L3SnapshotTrade::None,
        "25.000",
        L3SnapshotDelivery::Batch
    )]
    #[case::trade_before_snapshot(
        3,
        "10.000",
        L3SnapshotTrade::Before,
        "7.000",
        L3SnapshotDelivery::Batch
    )]
    #[case::trade_after_snapshot(
        3,
        "10.000",
        L3SnapshotTrade::After,
        "8.000",
        L3SnapshotDelivery::Batch
    )]
    #[case::streamed(
        3,
        "10.000",
        L3SnapshotTrade::None,
        "10.000",
        L3SnapshotDelivery::Streamed
    )]
    #[case::legacy(
        3,
        "10.000",
        L3SnapshotTrade::None,
        "10.000",
        L3SnapshotDelivery::Legacy
    )]
    #[case::untagged_last(
        3,
        "10.000",
        L3SnapshotTrade::None,
        "10.000",
        L3SnapshotDelivery::UntaggedLast
    )]
    #[case::trade_at_resized_level(
        3,
        "10.000",
        L3SnapshotTrade::AtResizedLevel,
        "20.000",
        L3SnapshotDelivery::Batch
    )]
    #[case::trade_during_snapshot(
        3,
        "10.000",
        L3SnapshotTrade::During,
        "8.000",
        L3SnapshotDelivery::Streamed
    )]
    #[case::streamed_reused_id(
        0,
        "10.000",
        L3SnapshotTrade::None,
        "10.000",
        L3SnapshotDelivery::StreamedReusedId
    )]
    fn test_l3_snapshot_consumption_with_positional_ids(
        #[case] next_bid_count: u64,
        #[case] next_ask_size: &str,
        #[case] trade: L3SnapshotTrade,
        #[case] fresh_size: &str,
        #[case] delivery: L3SnapshotDelivery,
    ) {
        let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
        let id = engine.instrument.id();
        let price = Price::from("1501.00");
        let deeper = Price::from("1502.00");
        let ask_size = Quantity::from("10.000");

        let snapshot = |seq, bid_count, first_ask_size| {
            l3_positional_snapshot(
                id,
                seq,
                bid_count,
                [
                    (price, first_ask_size),
                    (price, ask_size),
                    (deeper, ask_size),
                ],
                delivery == L3SnapshotDelivery::Legacy,
            )
        };

        let buy = |engine: &mut OrderMatchingEngine, order_id, limit, size, tif| {
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(ClientOrderId::from(order_id))
                .instrument_id(id)
                .side(OrderSide::Buy)
                .price(limit)
                .quantity(size)
                .time_in_force(tif)
                .submit(true)
                .build();
            process_cached_order(engine, &mut order, AccountId::from("SIM-001"));

            let cache = engine.cache.borrow();
            let cached = cache.order(&order.client_order_id()).unwrap();
            (cached.filled_qty(), cached.status())
        };

        engine
            .process_order_book_deltas(&snapshot(2, 2, ask_size))
            .unwrap();

        if trade == L3SnapshotTrade::Before {
            engine.process_trade_tick(&TradeTick::new(
                id,
                price,
                Quantity::from("3.000"),
                AggressorSide::Buy,
                TradeId::from("L3-BEFORE-SNAPSHOT"),
                3.into(),
                3.into(),
            ));
        }

        let initial = buy(
            &mut engine,
            "L3-SNAPSHOT-FIRST",
            price,
            ask_size,
            TimeInForce::Ioc,
        );
        let next_ask_size = Quantity::from(next_ask_size);
        let mut next = snapshot(4, next_bid_count, next_ask_size);
        if delivery == L3SnapshotDelivery::UntaggedLast {
            let last_index = next.deltas.len() - 1;
            next.deltas.swap(last_index - 1, last_index);
            next.deltas[last_index - 1].flags = RecordFlag::F_SNAPSHOT as u8;
            next.deltas[last_index].flags = RecordFlag::F_LAST as u8;
            next.deltas[last_index].ts_event = 3.into();
            next = OrderBookDeltas::new(id, next.deltas);
        }

        if delivery == L3SnapshotDelivery::StreamedReusedId {
            let (last, prior) = next.deltas.split_last().unwrap();
            for delta in prior {
                engine.process_order_book_delta(delta).unwrap();
            }

            let mut restate = *last;
            restate.flags = RecordFlag::F_SNAPSHOT as u8;
            engine.process_order_book_delta(&restate).unwrap();
            let pending = buy(
                &mut engine,
                "L3-SNAPSHOT-REUSED-ID",
                deeper,
                ask_size,
                TimeInForce::Ioc,
            );
            restate.action = BookAction::Update;
            restate.flags |= RecordFlag::F_LAST as u8;
            engine.process_order_book_delta(&restate).unwrap();
            let prior_price = buy(
                &mut engine,
                "L3-SNAPSHOT-PRIOR-PRICE",
                price,
                ask_size + ask_size,
                TimeInForce::Ioc,
            );
            let reused_id_after_close = buy(
                &mut engine,
                "L3-SNAPSHOT-REUSED-ID-AFTER-CLOSE",
                deeper,
                ask_size,
                TimeInForce::Ioc,
            );

            assert_eq!(prior_price, (ask_size, OrderStatus::Canceled));
            assert_eq!(pending, (Quantity::zero(3), OrderStatus::Canceled));
            assert_eq!(reused_id_after_close, (ask_size, OrderStatus::Filled));
            return;
        } else if delivery == L3SnapshotDelivery::Streamed {
            let (last, prior) = next.deltas.split_last().unwrap();
            for delta in prior {
                engine.process_order_book_delta(delta).unwrap();
            }

            let pending = buy(
                &mut engine,
                "L3-SNAPSHOT-PENDING",
                price,
                ask_size,
                TimeInForce::Ioc,
            );
            assert_eq!(pending, (Quantity::zero(3), OrderStatus::Canceled));

            if trade == L3SnapshotTrade::During {
                let mut restate = *last;
                restate.flags = RecordFlag::F_SNAPSHOT as u8;
                engine.process_order_book_delta(&restate).unwrap();
                engine.process_trade_tick(&TradeTick::new(
                    id,
                    deeper,
                    Quantity::from("12.000"),
                    AggressorSide::Buy,
                    TradeId::from("L3-DURING-SNAPSHOT"),
                    4.into(),
                    4.into(),
                ));
                restate.action = BookAction::Update;
                restate.flags |= RecordFlag::F_LAST as u8;
                engine.process_order_book_delta(&restate).unwrap();
            } else {
                engine.process_order_book_delta(last).unwrap();
            }
        } else {
            engine.process_order_book_deltas(&next).unwrap();
        }

        if trade == L3SnapshotTrade::AtResizedLevel {
            let resize = |ts: u64, size: &str| {
                OrderBookDelta::new(
                    id,
                    BookAction::Update,
                    BookOrder::new(
                        OrderSide::Sell,
                        price,
                        Quantity::from(size),
                        next_bid_count + 2,
                    ),
                    RecordFlag::F_LAST as u8,
                    ts,
                    ts.into(),
                    ts.into(),
                )
            };

            engine
                .process_order_book_delta(&resize(5, "1.000"))
                .unwrap();
            engine.process_trade_tick(&TradeTick::new(
                id,
                price,
                Quantity::from("1.000"),
                AggressorSide::Buy,
                TradeId::from("L3-RESIZED-LEVEL"),
                5.into(),
                5.into(),
            ));
            engine
                .process_order_book_delta(&resize(5, "10.000"))
                .unwrap();
        }

        let limit = match trade {
            L3SnapshotTrade::After => {
                engine.process_trade_tick(&TradeTick::new(
                    id,
                    deeper,
                    Quantity::from("12.000"),
                    AggressorSide::Buy,
                    TradeId::from("L3-AFTER-SNAPSHOT"),
                    5.into(),
                    5.into(),
                ));
                deeper
            }
            L3SnapshotTrade::During => deeper,
            _ => price,
        };

        let order_size = Quantity::from("30.000");
        let fok = buy(
            &mut engine,
            "L3-SNAPSHOT-FOK",
            limit,
            order_size,
            TimeInForce::Fok,
        );
        let subsequent = buy(
            &mut engine,
            "L3-SNAPSHOT-SECOND",
            limit,
            order_size,
            TimeInForce::Ioc,
        );

        engine
            .process_order_book_deltas(&snapshot(6, next_bid_count + 3, next_ask_size))
            .unwrap();
        let after_next = buy(
            &mut engine,
            "L3-SNAPSHOT-THIRD",
            limit,
            order_size,
            TimeInForce::Ioc,
        );

        assert_eq!(initial, (ask_size, OrderStatus::Filled));
        assert_eq!(fok, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(
            subsequent,
            (Quantity::from(fresh_size), OrderStatus::Canceled)
        );
        assert_eq!(after_next, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(
            engine
                .get_book()
                .get_quantity_at_level(price, OrderSide::Buy, 3),
            next_ask_size + ask_size,
        );
    }

    fn l3_positional_snapshot(
        id: InstrumentId,
        seq: u64,
        bid_count: u64,
        asks: [(Price, Quantity); 3],
        legacy: bool,
    ) -> OrderBookDeltas {
        let mut deltas = vec![OrderBookDelta::clear(id, seq, seq.into(), seq.into())];

        let flags = if legacy {
            0
        } else {
            RecordFlag::F_SNAPSHOT as u8
        };

        let bids = (0..bid_count).map(|_| (OrderSide::Buy, Price::from("1499.00"), asks[1].1));
        let asks = asks.map(|(price, size)| (OrderSide::Sell, price, size));
        for (index, (side, price, size)) in bids.chain(asks).enumerate() {
            deltas.push(OrderBookDelta::new(
                id,
                BookAction::Add,
                BookOrder::new(side, price, size, index as u64 + 1),
                flags,
                seq,
                seq.into(),
                seq.into(),
            ));
        }

        deltas.last_mut().unwrap().flags |= RecordFlag::F_LAST as u8;
        OrderBookDeltas::new(id, deltas)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum L3SnapshotTrade {
        None,
        Before,
        After,
        During,
        AtResizedLevel,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum L3SnapshotDelivery {
        Batch,
        Streamed,
        StreamedReusedId,
        Legacy,
        UntaggedLast,
    }

    #[rstest]
    fn test_seller_trade_seeds_every_crossed_bid_level() {
        let (mut engine, _) = custom_book_engine(BookType::L2_MBP, true, false);
        engine.book.clear(1, 1.into());
        for (price, size, id) in [("100.00", "2.000", 1), ("99.00", "3.000", 2)] {
            engine.book.add(
                BookOrder::new(OrderSide::Buy, Price::from(price), Quantity::from(size), id),
                0,
                1,
                1.into(),
            );
        }

        engine.seed_trade_consumption(
            Price::from("99.00").raw(),
            Quantity::from("4.000").raw(),
            2.into(),
            AggressorSide::Sell,
        );
        assert_eq!(engine.bid_consumption.len(), 2);
        assert_eq!(
            engine.bid_consumption[&Price::from("100.00").raw()],
            (Quantity::from("2.000").raw(), Quantity::from("2.000").raw())
        );
        assert_eq!(
            engine.bid_consumption[&Price::from("99.00").raw()],
            (Quantity::from("3.000").raw(), Quantity::from("2.000").raw())
        );
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(engine.instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("3.000"))
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
        let cache = engine.cache.borrow();
        let cached = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(cached.filled_qty(), Quantity::from("1.000"));
        assert_eq!(cached.avg_px(), Some(dec!(99)));
    }

    #[rstest]
    #[case::buy(OrderSide::Buy, ["100.00", "101.00", "102.00"])]
    #[case::sell(OrderSide::Sell, ["102.00", "101.00", "100.00"])]
    fn test_market_consumes_only_executed_levels(
        #[case] side: OrderSide,
        #[case] prices: [&str; 3],
        #[values(OrderType::MarketToLimit, OrderType::Market)] order_type: OrderType,
        #[values(false, true)] consumed_top: bool,
    ) {
        let (mut engine, events) = custom_book_engine(BookType::L2_MBP, true, false);
        engine.book.clear(1, 1.into());
        for (idx, price) in prices.iter().enumerate() {
            engine
                .process_order_book_delta(&OrderBookDelta::new(
                    engine.instrument.id(),
                    BookAction::Add,
                    BookOrder::new(
                        side.opposite(),
                        Price::from(*price),
                        Quantity::from("1.000"),
                        idx as u64,
                    ),
                    RecordFlag::F_LAST as u8,
                    1,
                    1.into(),
                    1.into(),
                ))
                .unwrap();
        }

        if consumed_top {
            let consumption = if side == OrderSide::Buy {
                &mut engine.ask_consumption
            } else {
                &mut engine.bid_consumption
            };

            consumption.insert(
                Price::from(prices[0]).raw(),
                (Quantity::from("1.000").raw(), Quantity::from("1.000").raw()),
            );
        }

        let mut order = OrderTestBuilder::new(order_type)
            .instrument_id(engine.instrument.id())
            .client_order_id(ClientOrderId::from("LEVELS-FIRST"))
            .side(side)
            .quantity(Quantity::from("3.000"))
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
        let start = usize::from(consumed_top);
        let end = if order_type == OrderType::MarketToLimit {
            start + 1
        } else {
            prices.len()
        };

        let expected: Vec<_> = prices[start..end]
            .iter()
            .map(|price| (Price::from(*price), Quantity::from("1.000")))
            .collect();

        let fills: Vec<_> = events
            .borrow()
            .iter()
            .filter_map(|event| {
                if let OrderEventAny::Filled(fill) = event {
                    Some((fill.last_px, fill.last_qty))
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(fills, expected);

        let consumption = if side == OrderSide::Buy {
            &engine.ask_consumption
        } else {
            &engine.bid_consumption
        };

        let expected_consumption: Vec<_> = prices[..end]
            .iter()
            .map(|price| {
                (
                    Price::from(*price).raw(),
                    (Quantity::from("1.000").raw(), Quantity::from("1.000").raw()),
                )
            })
            .collect();

        assert_eq!(
            consumption.clone().into_iter().collect::<Vec<_>>(),
            expected_consumption
        );
        events.borrow_mut().clear();
        let mut next = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(engine.instrument.id())
            .client_order_id(ClientOrderId::from("LEVELS-NEXT"))
            .side(side)
            .price(Price::from(prices[2]))
            .quantity(Quantity::from("2.000"))
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut next, AccountId::from("SIM-001"));

        let fills: Vec<_> = events
            .borrow()
            .iter()
            .filter_map(|event| {
                if let OrderEventAny::Filled(fill) = event {
                    Some((fill.last_px, fill.last_qty))
                } else {
                    None
                }
            })
            .collect();

        let expected: Vec<_> = prices[end..]
            .iter()
            .map(|price| (Price::from(*price), Quantity::from("1.000")))
            .collect();
        assert_eq!(fills, expected);
    }

    #[rstest]
    #[case::buy(OrderSide::Buy, ["100.00", "101.00", "102.00"])]
    #[case::sell(OrderSide::Sell, ["102.00", "101.00", "100.00"])]
    fn test_market_to_limit_fok_reverts_unexecuted_levels(
        #[case] side: OrderSide,
        #[case] prices: [&str; 3],
        #[values(false, true)] liquidity_consumption: bool,
        #[values(false, true)] synthetic: bool,
        #[values(false, true)] deferred: bool,
    ) {
        let (mut engine, events) =
            custom_book_engine(BookType::L2_MBP, liquidity_consumption, false);

        if deferred {
            let captured = events.clone();
            engine.set_event_handler(Rc::new(move |event| captured.borrow_mut().push(event)));
        }

        engine.book.clear(1, 1.into());
        for (idx, price) in prices.iter().enumerate() {
            engine
                .process_order_book_delta(&OrderBookDelta::new(
                    engine.instrument.id(),
                    BookAction::Add,
                    BookOrder::new(
                        side.opposite(),
                        Price::from(*price),
                        Quantity::from("1.000"),
                        idx as u64,
                    ),
                    RecordFlag::F_LAST as u8,
                    1,
                    1.into(),
                    1.into(),
                ))
                .unwrap();
        }

        if synthetic {
            engine.set_fill_model(FillModelHandle::new(TestBookFillModel {
                book: engine.book.clone(),
            }));
        }

        let mut order = OrderTestBuilder::new(OrderType::MarketToLimit)
            .instrument_id(engine.instrument.id())
            .client_order_id(ClientOrderId::from("MTL-FOK"))
            .side(side)
            .quantity(Quantity::from("3.000"))
            .time_in_force(TimeInForce::Fok)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

        assert_eq!(
            events
                .borrow()
                .iter()
                .map(OrderEventAny::event_type)
                .collect::<Vec<_>>(),
            vec![OrderEventType::Canceled]
        );
        assert!(engine.ask_consumption.is_empty());
        assert!(engine.bid_consumption.is_empty());
        assert_eq!(engine.trade_consumption, 0);
        assert!(!engine.core.order_exists(order.client_order_id()));

        if deferred {
            for event in events.borrow().iter() {
                engine.cache.borrow_mut().update_order(event).unwrap();
            }
        }

        assert_eq!(
            engine
                .cache
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Canceled
        );
        events.borrow_mut().clear();
        let mut next = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(engine.instrument.id())
            .client_order_id(ClientOrderId::from("MTL-FOK-NEXT"))
            .side(side)
            .price(Price::from(prices[2]))
            .quantity(Quantity::from("3.000"))
            .time_in_force(TimeInForce::Fok)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut next, AccountId::from("SIM-001"));

        let fills: Vec<_> = events
            .borrow()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some((fill.last_px, fill.last_qty)),
                _ => None,
            })
            .collect();

        let expected: Vec<_> = prices
            .iter()
            .map(|price| (Price::from(*price), Quantity::from("1.000")))
            .collect();
        assert_eq!(fills, expected);
    }

    #[rstest]
    #[case::l2_real(BookType::L2_MBP, false, false, false, OrderSide::Buy)]
    #[case::l2_consumption(BookType::L2_MBP, true, false, true, OrderSide::Sell)]
    #[case::l2_synthetic(BookType::L2_MBP, false, true, true, OrderSide::Sell)]
    #[case::l2_synthetic_consumption(BookType::L2_MBP, true, true, false, OrderSide::Buy)]
    #[case::l3_real(BookType::L3_MBO, false, false, true, OrderSide::Sell)]
    #[case::l3_consumption(BookType::L3_MBO, true, false, false, OrderSide::Buy)]
    #[case::l3_synthetic(BookType::L3_MBO, false, true, false, OrderSide::Buy)]
    #[case::l3_synthetic_consumption(BookType::L3_MBO, true, true, true, OrderSide::Sell)]
    fn test_market_to_limit_first_price_level(
        #[case] book_type: BookType,
        #[case] liquidity_consumption: bool,
        #[case] synthetic: bool,
        #[case] deferred: bool,
        #[case] side: OrderSide,
        #[values(
            (TimeInForce::Fok, "2.000"),
            (TimeInForce::Fok, "3.000"),
            (TimeInForce::Gtc, "3.000"),
            (TimeInForce::Ioc, "2.000")
        )]
        scenario: (TimeInForce, &str),
    ) {
        let (mut engine, events) = custom_book_engine(book_type, liquidity_consumption, false);
        let first = seed_market_to_limit_book(&mut engine, book_type, side);
        if synthetic {
            engine.set_fill_model(FillModelHandle::new(TestBookFillModel {
                book: engine.book.clone(),
            }));
        }

        if deferred {
            let captured = events.clone();
            engine.set_event_handler(Rc::new(move |event| captured.borrow_mut().push(event)));
        }

        let (time_in_force, quantity) = scenario;
        let quantity = Quantity::from(quantity);
        let mut order = OrderTestBuilder::new(OrderType::MarketToLimit)
            .instrument_id(engine.instrument.id())
            .side(side)
            .quantity(quantity)
            .time_in_force(time_in_force)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

        let canceled = time_in_force == TimeInForce::Fok && quantity > Quantity::from("2.000");
        let rests = time_in_force != TimeInForce::Fok && quantity > Quantity::from("2.000");
        assert_eq!(engine.core.order_exists(order.client_order_id()), rests);

        if deferred {
            for event in events.borrow().iter() {
                engine.cache.borrow_mut().update_order(event).unwrap();
            }
        }

        let saved = events.borrow();

        let fills: Vec<_> = saved
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some((fill.last_px, fill.last_qty)),
                _ => None,
            })
            .collect();

        let expected = if canceled {
            vec![]
        } else if book_type == BookType::L3_MBO && (!liquidity_consumption || synthetic) {
            vec![(first, Quantity::from("1.000")); 2]
        } else {
            vec![(first, Quantity::from("2.000"))]
        };

        assert_eq!(fills, expected);
        assert_eq!(
            saved
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Updated(_)))
                .count(),
            usize::from(!canceled)
        );
        let cached = engine
            .cache
            .borrow()
            .try_order_owned(&order.client_order_id())
            .unwrap();
        assert_eq!(
            cached.status(),
            if canceled {
                OrderStatus::Canceled
            } else if rests {
                OrderStatus::Accepted
            } else {
                OrderStatus::Filled
            }
        );
        assert_eq!(
            cached.filled_qty(),
            Quantity::from(if canceled { "0.000" } else { "2.000" })
        );

        if !canceled {
            assert_eq!(cached.price(), Some(first));
        }

        assert_market_to_limit_consumption(
            &engine,
            book_type,
            side,
            first,
            liquidity_consumption && !synthetic && !canceled,
        );
    }

    fn seed_market_to_limit_book(
        engine: &mut OrderMatchingEngine,
        book_type: BookType,
        side: OrderSide,
    ) -> Price {
        engine.book.clear(1, 1.into());

        let (first, deeper) = if side == OrderSide::Buy {
            (Price::from("100.00"), Price::from("101.00"))
        } else {
            (Price::from("101.00"), Price::from("100.00"))
        };

        let levels = if book_type == BookType::L3_MBO {
            vec![(first, "1.000"), (first, "1.000"), (deeper, "1.000")]
        } else {
            vec![(first, "2.000"), (deeper, "1.000")]
        };

        for (idx, (price, size)) in levels.into_iter().enumerate() {
            engine
                .process_order_book_delta(&OrderBookDelta::new(
                    engine.instrument.id(),
                    BookAction::Add,
                    BookOrder::new(side.opposite(), price, Quantity::from(size), idx as u64 + 1),
                    RecordFlag::F_LAST as u8,
                    1,
                    1.into(),
                    1.into(),
                ))
                .unwrap();
        }

        first
    }

    fn assert_market_to_limit_consumption(
        engine: &OrderMatchingEngine,
        book_type: BookType,
        side: OrderSide,
        first: Price,
        has_consumption: bool,
    ) {
        let consumption = if side == OrderSide::Buy {
            &engine.ask_consumption
        } else {
            &engine.bid_consumption
        };

        if book_type == BookType::L3_MBO {
            assert!(consumption.is_empty());

            let consumed_orders = engine
                .l3_consumption
                .orders
                .iter()
                .map(|(&(side, id), entry)| {
                    (side, id, entry.price, entry.displayed, entry.consumed)
                })
                .collect::<Vec<_>>();

            let unit = Quantity::from("1.000").raw();

            let expected = if has_consumption {
                vec![
                    (side.opposite(), 1, first.raw(), unit, unit),
                    (side.opposite(), 2, first.raw(), unit, unit),
                ]
            } else {
                vec![]
            };

            assert_eq!(consumed_orders, expected);
        } else if has_consumption {
            assert_eq!(consumption.len(), 1);
            assert_eq!(
                consumption[&first.raw()],
                (Quantity::from("2.000").raw(), Quantity::from("2.000").raw())
            );
        } else {
            assert!(consumption.is_empty());
        }
    }
}
