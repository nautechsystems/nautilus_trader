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

//! A performant, generic, multi-purpose order book.

use std::fmt::Display;

use ahash::AHashSet;
use indexmap::{IndexMap, map::Entry};
use nautilus_core::{
    UnixNanos,
    correctness::{
        CorrectnessError, CorrectnessResult, CorrectnessResultExt, FAILED, check_predicate_true,
    },
};
use rust_decimal::Decimal;

use super::{
    BookViewError, aggregation::pre_process_order, analysis, display::pprint_book,
    level::BookLevel, own::OwnOrderBook,
};
use crate::{
    data::{BookOrder, OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick},
    enums::{BookAction, BookType, OrderSide, OrderStatus, RecordFlag},
    identifiers::InstrumentId,
    orderbook::{
        BookIntegrityError, InvalidBookOperation,
        ladder::{BookLadder, BookPrice},
    },
    types::{
        Price, Quantity,
        fixed::{FIXED_PRECISION, check_fixed_precision},
        quantity::check_positive_quantity,
    },
};

/// Provides a high-performance, versatile order book.
///
/// Maintains buy (bid) and sell (ask) orders in price-time priority, supporting multiple
/// market data formats:
/// - L3 (MBO): Market By Order - tracks individual orders with unique IDs.
/// - L2 (MBP): Market By Price - aggregates orders at each price level.
/// - L1 (MBP): Top-of-Book - maintains only the best bid and ask prices.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct OrderBook {
    /// The instrument ID for the order book.
    pub instrument_id: InstrumentId,
    /// The order book type (MBP types will aggregate orders).
    pub book_type: BookType,
    /// The last event sequence number for the order book.
    pub sequence: u64,
    /// The timestamp of the last event applied to the order book.
    pub ts_last: UnixNanos,
    /// The current count of updates applied to the order book.
    pub update_count: u64,
    pub(crate) bids: BookLadder,
    pub(crate) asks: BookLadder,
}

/// Marks when a delta observer sees the book.
#[derive(Clone, Copy, Debug)]
pub enum BookDeltaObservation {
    /// The book before applying a delta that passed validation.
    Before,
    /// The book after processing the delta, with the normalized order or the order removed by a delete.
    After(Option<BookOrder>),
}

impl PartialEq for OrderBook {
    fn eq(&self, other: &Self) -> bool {
        self.instrument_id == other.instrument_id && self.book_type == other.book_type
    }
}

impl Eq for OrderBook {}

impl Display for OrderBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}(instrument_id={}, book_type={}, update_count={})",
            stringify!(OrderBook),
            self.instrument_id,
            self.book_type,
            self.update_count,
        )
    }
}

impl OrderBook {
    /// Creates a new [`OrderBook`] instance.
    #[must_use]
    pub fn new(instrument_id: InstrumentId, book_type: BookType) -> Self {
        Self {
            instrument_id,
            book_type,
            sequence: 0,
            ts_last: UnixNanos::default(),
            update_count: 0,
            bids: BookLadder::new(OrderSide::Buy, book_type),
            asks: BookLadder::new(OrderSide::Sell, book_type),
        }
    }

    /// Returns the serialized L1 batch state for one side.
    ///
    /// Codes are 0 for no batch, 1 for an MBP batch, and 2 for a snapshot batch.
    #[must_use]
    pub fn batch_state_code(&self, side: OrderSide) -> u8 {
        match side {
            OrderSide::Buy => self.bids.batch_state_code(),
            OrderSide::Sell => self.asks.batch_state_code(),
        }
    }

    /// Restores one side's serialized L1 batch state after restoring its orders.
    ///
    /// # Errors
    ///
    /// Returns an error if `code` is unknown, or nonzero on a non-L1 book.
    pub fn set_batch_state_code(&mut self, side: OrderSide, code: u8) -> CorrectnessResult<()> {
        match side {
            OrderSide::Buy => self.bids.set_batch_state_code(code),
            OrderSide::Sell => self.asks.set_batch_state_code(code),
        }
    }

    /// Resets the order book to its initial empty state.
    pub fn reset(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.sequence = 0;
        self.ts_last = UnixNanos::default();
        self.update_count = 0;
    }

    /// Adds an order to the book after preprocessing based on book type.
    ///
    /// # Panics
    ///
    /// Panics if `order.side` is `None`.
    pub fn add(&mut self, order: BookOrder, flags: u8, sequence: u64, ts_event: UnixNanos) {
        let order = pre_process_order(self.book_type, order, flags);
        match order.side.expect("BookOrder side must be Buy or Sell") {
            OrderSide::Buy => self.bids.add(order, flags),
            OrderSide::Sell => self.asks.add(order, flags),
        }

        self.increment(sequence, ts_event, flags);
    }

    /// Updates an existing order in the book after preprocessing based on book type.
    ///
    /// # Panics
    ///
    /// Panics if `order.side` is `None`.
    pub fn update(&mut self, order: BookOrder, flags: u8, sequence: u64, ts_event: UnixNanos) {
        let order = pre_process_order(self.book_type, order, flags);
        match order.side.expect("BookOrder side must be Buy or Sell") {
            OrderSide::Buy => self.bids.update(order, flags),
            OrderSide::Sell => self.asks.update(order, flags),
        }

        self.increment(sequence, ts_event, flags);
    }

    /// Deletes an order from the book after preprocessing based on book type.
    ///
    /// # Panics
    ///
    /// Panics if `order.side` is `None`.
    pub fn delete(&mut self, order: BookOrder, flags: u8, sequence: u64, ts_event: UnixNanos) {
        let order = pre_process_order(self.book_type, order, flags);
        match order.side.expect("BookOrder side must be Buy or Sell") {
            OrderSide::Buy => self.bids.delete(order),
            OrderSide::Sell => self.asks.delete(order),
        }

        self.increment(sequence, ts_event, flags);
    }

    /// Clears all orders from both sides of the book.
    ///
    /// A full clear uses its `sequence` as the new sequence high-water.
    /// `clear_bids` and `clear_asks` preserve the current high-water.
    pub fn clear(&mut self, sequence: u64, ts_event: UnixNanos) {
        self.clear_with_flags(sequence, ts_event, 0);
    }

    /// Clears all bid orders from the book.
    pub fn clear_bids(&mut self, sequence: u64, ts_event: UnixNanos) {
        self.bids.clear();
        self.increment(sequence, ts_event, 0);
    }

    /// Clears all ask orders from the book.
    pub fn clear_asks(&mut self, sequence: u64, ts_event: UnixNanos) {
        self.asks.clear();
        self.increment(sequence, ts_event, 0);
    }

    fn clear_with_flags(&mut self, sequence: u64, ts_event: UnixNanos, flags: u8) {
        self.bids.clear();
        self.asks.clear();
        self.increment(sequence, ts_event, flags);

        // Check the clear against the old high-water before using its sequence as the new one
        if !RecordFlag::F_SNAPSHOT.matches(flags) {
            self.sequence = sequence;
        }
    }

    /// Removes overlapped bid/ask levels when the book is strictly crossed (best bid > best ask)
    ///
    /// - Acts only when both sides exist and the book is crossed.
    /// - Deletes by removing whole price levels via the ladder API to preserve invariants.
    /// - `side=None` clears both overlapped ranges (conservative, may widen spread).
    /// - `side=Buy` clears crossed bids only; side=Sell clears crossed asks only.
    /// - Returns removed price levels (crossed bids first, then crossed asks), or None if nothing removed.
    pub fn clear_stale_levels(&mut self, side: Option<OrderSide>) -> Option<Vec<BookLevel>> {
        if self.book_type == BookType::L1_MBP {
            // L1_MBP maintains a single top-of-book price per side; nothing to do
            return None;
        }

        let (Some(best_bid), Some(best_ask)) = (self.best_bid_price(), self.best_ask_price())
        else {
            return None;
        };

        if best_bid <= best_ask {
            return None;
        }

        let mut removed_levels = Vec::new();

        let (clear_bids, clear_asks) = match side {
            Some(OrderSide::Buy) => (true, false),
            Some(OrderSide::Sell) => (false, true),
            None => (true, true),
        };

        // Collect prices to remove for asks (prices <= best_bid)
        let mut ask_prices_to_remove = Vec::new();

        if clear_asks {
            for bp in self.asks.levels.keys() {
                if bp.value <= best_bid {
                    ask_prices_to_remove.push(*bp);
                } else {
                    break;
                }
            }
        }

        // Collect prices to remove for bids (prices >= best_ask)
        let mut bid_prices_to_remove = Vec::new();

        if clear_bids {
            for bp in self.bids.levels.keys() {
                if bp.value >= best_ask {
                    bid_prices_to_remove.push(*bp);
                } else {
                    break;
                }
            }
        }

        if ask_prices_to_remove.is_empty() && bid_prices_to_remove.is_empty() {
            return None;
        }

        let bid_count = bid_prices_to_remove.len();
        let ask_count = ask_prices_to_remove.len();

        // Remove and collect bid levels
        for price in bid_prices_to_remove {
            if let Some(level) = self.bids.remove_level(price) {
                removed_levels.push(level);
            }
        }

        // Remove and collect ask levels
        for price in ask_prices_to_remove {
            if let Some(level) = self.asks.remove_level(price) {
                removed_levels.push(level);
            }
        }

        self.increment(self.sequence, self.ts_last, 0);

        if removed_levels.is_empty() {
            None
        } else {
            let total_orders: usize = removed_levels.iter().map(|level| level.orders.len()).sum();

            log::warn!(
                "Removed {} stale/crossed levels (instrument_id={}, bid_levels={}, ask_levels={}, total_orders={}), book was crossed with best_bid={} > best_ask={}",
                removed_levels.len(),
                self.instrument_id,
                bid_count,
                ask_count,
                total_orders,
                best_bid,
                best_ask
            );

            Some(removed_levels)
        }
    }

    /// Applies a single order book delta operation.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The delta's instrument ID does not match this book's instrument ID.
    /// - An `Add` is given with no side, either explicitly or because the cache lookup failed.
    /// - An `Add` with no side matches an order ID on both sides of the book.
    /// - After resolution the delta still has no side but its action is not `Clear`.
    ///
    /// # Notes
    ///
    /// An ambiguous no-side `Update` or `Delete` is skipped with a warning.
    pub fn apply_delta(&mut self, delta: &OrderBookDelta) -> Result<(), BookIntegrityError> {
        if !self.instrument_id.matches(&delta.instrument_id) {
            return Err(BookIntegrityError::InstrumentMismatch(
                self.instrument_id,
                delta.instrument_id,
            ));
        }

        self.apply_delta_unchecked(delta)
    }

    /// Applies a single order book delta operation without instrument ID validation.
    ///
    /// The caller must ensure the delta belongs to this book. All other validations
    /// still apply. Use [`Self::apply_delta`] to check the instrument ID, including
    /// across FFI boundaries where the same ID can have different interned strings.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - An `Add` is given with no side, either explicitly or because the cache lookup failed.
    /// - An `Add` with no side matches an order ID on both sides of the book.
    /// - After resolution the delta still has no side but its action is not `Clear`.
    ///
    /// # Notes
    ///
    /// An ambiguous no-side `Update` or `Delete` is skipped with a warning.
    pub fn apply_delta_unchecked(
        &mut self,
        delta: &OrderBookDelta,
    ) -> Result<(), BookIntegrityError> {
        // No batch wraps a standalone delta, so it reports its own stale metadata
        self.report_out_of_order_snapshot(delta.flags, delta.sequence, delta.ts_event, 1);
        self.apply_delta_inner(delta)
    }

    fn apply_delta_inner(&mut self, delta: &OrderBookDelta) -> Result<(), BookIntegrityError> {
        let mut order = delta.order;
        if order.side.is_none() && order.order_id != 0 {
            match self.resolve_no_side_order(order) {
                Ok(resolved) => order = resolved,
                Err(BookIntegrityError::OrderNotFoundForSideResolution(order_id)) => {
                    match delta.action {
                        BookAction::Add => return Err(BookIntegrityError::NoOrderSide),
                        BookAction::Update | BookAction::Delete => {
                            // Already consistent
                            log::debug!(
                                "Skipping {:?} for unknown order_id={order_id}",
                                delta.action
                            );
                            return Ok(());
                        }
                        BookAction::Clear => {} // Won't hit this (order_id != 0)
                    }
                }
                Err(BookIntegrityError::AmbiguousOrderSide(order_id)) => {
                    match delta.action {
                        BookAction::Add => {
                            return Err(BookIntegrityError::AmbiguousOrderSide(order_id));
                        }
                        BookAction::Update | BookAction::Delete => {
                            log::warn!(
                                "Skipping {:?} for order_id={order_id} found on both book sides",
                                delta.action
                            );
                            return Ok(());
                        }
                        BookAction::Clear => {} // Won't hit this (order_id != 0)
                    }
                }
                Err(e) => return Err(e),
            }
        }

        if order.side.is_none() && delta.action != BookAction::Clear {
            return Err(BookIntegrityError::NoOrderSide);
        }

        let flags = delta.flags;
        let sequence = delta.sequence;
        let ts_event = delta.ts_event;
        match delta.action {
            BookAction::Add => self.add(order, flags, sequence, ts_event),
            BookAction::Update => self.update(order, flags, sequence, ts_event),
            BookAction::Delete => self.delete(order, flags, sequence, ts_event),
            BookAction::Clear => self.clear_with_flags(sequence, ts_event, flags),
        }

        Ok(())
    }

    /// Applies multiple order book delta operations.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The deltas' instrument ID does not match this book's instrument ID.
    /// - Any individual delta application fails (see [`Self::apply_delta`]).
    pub fn apply_deltas(&mut self, deltas: &OrderBookDeltas) -> Result<(), BookIntegrityError> {
        if !self.instrument_id.matches(&deltas.instrument_id) {
            return Err(BookIntegrityError::InstrumentMismatch(
                self.instrument_id,
                deltas.instrument_id,
            ));
        }

        self.apply_deltas_unchecked(deltas)
    }

    /// Applies multiple order book delta operations without instrument ID validation.
    ///
    /// See [`Self::apply_delta_unchecked`] for details on why this function exists.
    ///
    /// # Errors
    ///
    /// Returns an error if any individual delta application fails.
    ///
    /// # Notes
    ///
    /// A snapshot batch carrying metadata earlier than the last applied update is reported once
    /// here rather than per delta, since every delta in the batch shares the snapshot sequence and
    /// timestamp.
    pub fn apply_deltas_unchecked(
        &mut self,
        deltas: &OrderBookDeltas,
    ) -> Result<(), BookIntegrityError> {
        self.report_out_of_order_snapshot(
            deltas.flags,
            deltas.sequence,
            deltas.ts_event,
            deltas.deltas.len(),
        );

        for delta in &deltas.deltas {
            self.apply_delta_inner(delta)?;
        }

        Ok(())
    }

    /// Observes the book before and after processing a validated delta.
    ///
    /// A rejected delta produces no observations. A delta skipped during side resolution
    /// or a delete of an absent order produces both observations, with no order in the
    /// second observation.
    ///
    /// # Errors
    ///
    /// Returns an error if the delta's instrument differs from the book's or its side fails
    /// validation as described in [`Self::apply_delta`].
    pub fn apply_delta_with(
        &mut self,
        delta: &OrderBookDelta,
        observe: &mut dyn FnMut(&Self, &OrderBookDelta, BookDeltaObservation),
    ) -> Result<(), BookIntegrityError> {
        if !self.instrument_id.matches(&delta.instrument_id) {
            return Err(BookIntegrityError::InstrumentMismatch(
                self.instrument_id,
                delta.instrument_id,
            ));
        }

        self.report_out_of_order_snapshot(delta.flags, delta.sequence, delta.ts_event, 1);
        self.apply_delta_observed(delta, observe)
    }

    /// Applies deltas in order and observes each delta as in [`Self::apply_delta_with`].
    ///
    /// If a delta fails, changes and observations for earlier deltas are retained.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch's instrument differs from the book's or an individual delta
    /// fails side validation as described in [`Self::apply_delta`].
    pub fn apply_deltas_with(
        &mut self,
        deltas: &OrderBookDeltas,
        observe: &mut dyn FnMut(&Self, &OrderBookDelta, BookDeltaObservation),
    ) -> Result<(), BookIntegrityError> {
        if !self.instrument_id.matches(&deltas.instrument_id) {
            return Err(BookIntegrityError::InstrumentMismatch(
                self.instrument_id,
                deltas.instrument_id,
            ));
        }

        self.report_out_of_order_snapshot(
            deltas.flags,
            deltas.sequence,
            deltas.ts_event,
            deltas.deltas.len(),
        );

        for delta in &deltas.deltas {
            self.apply_delta_observed(delta, observe)?;
        }

        Ok(())
    }

    fn apply_delta_observed(
        &mut self,
        delta: &OrderBookDelta,
        observe: &mut dyn FnMut(&Self, &OrderBookDelta, BookDeltaObservation),
    ) -> Result<(), BookIntegrityError> {
        let order = delta.order;
        let resolved;

        let applied = if order.side.is_some() {
            delta
        } else if order.order_id != 0
            && let Ok(order) = self.resolve_no_side_order(order)
        {
            resolved = OrderBookDelta { order, ..*delta };
            &resolved
        } else if delta.action == BookAction::Clear {
            delta
        } else {
            // An unresolved non-clear delta is rejected or skipped without changing the book
            self.apply_delta_inner(delta)?;
            observe(self, delta, BookDeltaObservation::Before);
            observe(self, delta, BookDeltaObservation::After(None));
            return Ok(());
        };

        let order = pre_process_order(self.book_type, applied.order, delta.flags);
        let observed_order = if applied.action == BookAction::Delete {
            let ladder = match order.side.expect("Delete side is resolved") {
                OrderSide::Buy => &self.bids,
                OrderSide::Sell => &self.asks,
            };

            ladder
                .cache
                .get(&order.order_id)
                .and_then(|price| ladder.levels.get(price))
                .and_then(|level| level.orders.get(&order.order_id))
                .copied()
        } else {
            Some(order)
        };

        observe(self, delta, BookDeltaObservation::Before);
        self.apply_delta_inner(applied)?;
        observe(self, delta, BookDeltaObservation::After(observed_order));
        Ok(())
    }

    // Reports the incoming snapshot, so the result does not depend on whether every delta in it
    // reaches the book
    fn report_out_of_order_snapshot(
        &self,
        flags: u8,
        sequence: u64,
        ts_event: UnixNanos,
        count: usize,
    ) {
        if !RecordFlag::F_SNAPSHOT.matches(flags) {
            return;
        }

        if sequence > 0 && sequence < self.sequence {
            log::warn!(
                "Out-of-order snapshot: sequence {} < {} (deltas={}, instrument_id={})",
                sequence,
                self.sequence,
                count,
                self.instrument_id
            );
        }

        if ts_event < self.ts_last {
            log::warn!(
                "Out-of-order snapshot: ts_event {} < {} (deltas={}, instrument_id={})",
                ts_event,
                self.ts_last,
                count,
                self.instrument_id
            );
        }
    }

    /// Creates an `OrderBookDeltas` snapshot from the current order book state.
    ///
    /// This is the reverse operation of `apply_deltas`: it converts the current book state
    /// back into a snapshot format with a `Clear` delta followed by `Add` deltas for all orders.
    ///
    /// # Parameters
    ///
    /// * `ts_event` - UNIX timestamp (nanoseconds) when the book event occurred.
    /// * `ts_init` - UNIX timestamp (nanoseconds) when the instance was created.
    ///
    /// # Returns
    ///
    /// An `OrderBookDeltas` containing a snapshot of the current order book state.
    #[must_use]
    pub fn to_deltas(&self, ts_event: UnixNanos, ts_init: UnixNanos) -> OrderBookDeltas {
        let mut deltas = Vec::with_capacity(self.bids.cache.len() + self.asks.cache.len() + 1);
        let clear = OrderBookDelta::clear(self.instrument_id, self.sequence, ts_event, ts_init);
        deltas.push(clear);

        for level in self.bids(None).chain(self.asks(None)) {
            for order in level.iter() {
                deltas.push(OrderBookDelta::new(
                    self.instrument_id,
                    BookAction::Add,
                    *order,
                    RecordFlag::F_SNAPSHOT as u8,
                    self.sequence,
                    ts_event,
                    ts_init,
                ));
            }
        }

        if let Some(last) = deltas.last_mut() {
            last.flags |= RecordFlag::F_LAST as u8;
        }

        OrderBookDeltas::new(self.instrument_id, deltas)
    }

    /// Replaces current book state with a depth snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the depth's instrument ID does not match this book's instrument ID.
    pub fn apply_depth(&mut self, depth: &OrderBookDepth) -> Result<(), BookIntegrityError> {
        if !self.instrument_id.matches(&depth.instrument_id) {
            return Err(BookIntegrityError::InstrumentMismatch(
                self.instrument_id,
                depth.instrument_id,
            ));
        }

        self.apply_depth_unchecked(depth)
    }

    /// Replaces current book state with a depth snapshot without instrument ID validation.
    ///
    /// See [`Self::apply_delta_unchecked`] for details on why this function exists.
    ///
    /// This function does not return errors, but returns `Result` for API consistency.
    #[allow(
        clippy::missing_errors_doc,
        reason = "unchecked depth application returns no integrity errors"
    )]
    pub fn apply_depth_unchecked(
        &mut self,
        depth: &OrderBookDepth,
    ) -> Result<(), BookIntegrityError> {
        self.bids.clear();
        self.asks.clear();

        for &order in &depth.bids {
            // Skip padding entries
            if order.side.is_none() || !order.size.is_positive() {
                continue;
            }

            if order.side != Some(OrderSide::Buy) {
                debug_assert_eq!(
                    order.side,
                    Some(OrderSide::Buy),
                    "Bid order must have Buy side, was {:?}",
                    order.side
                );
                log::warn!(
                    "Skipping bid order with wrong side {:?} (instrument_id={})",
                    order.side,
                    self.instrument_id
                );
                continue;
            }

            let order = pre_process_order(self.book_type, order, depth.flags);
            self.bids.add_depth_order(order, depth.flags);
        }

        for &order in &depth.asks {
            // Skip padding entries
            if order.side.is_none() || !order.size.is_positive() {
                continue;
            }

            if order.side != Some(OrderSide::Sell) {
                debug_assert_eq!(
                    order.side,
                    Some(OrderSide::Sell),
                    "Ask order must have Sell side, was {:?}",
                    order.side
                );
                log::warn!(
                    "Skipping ask order with wrong side {:?} (instrument_id={})",
                    order.side,
                    self.instrument_id
                );
                continue;
            }

            let order = pre_process_order(self.book_type, order, depth.flags);
            self.asks.add_depth_order(order, depth.flags);
        }

        // Depth increments once per snapshot, so there is no per-level flood to suppress and
        // the existing single warning is already the one-per-rebuild signal
        self.increment(depth.sequence, depth.ts_event, 0);

        Ok(())
    }

    fn resolve_no_side_order(&self, mut order: BookOrder) -> Result<BookOrder, BookIntegrityError> {
        let bid_price = self.bids.cache.get(&order.order_id);
        let ask_price = self.asks.cache.get(&order.order_id);

        // For L2 books the order ID is a pure price hash, so in a locked market the
        // same ID exists on both sides and the side cannot be resolved safely.
        let book_price = match (bid_price, ask_price) {
            (Some(_), Some(_)) => {
                return Err(BookIntegrityError::AmbiguousOrderSide(order.order_id));
            }
            (Some(book_price), None) | (None, Some(book_price)) => book_price,
            (None, None) => {
                return Err(BookIntegrityError::OrderNotFoundForSideResolution(
                    order.order_id,
                ));
            }
        };

        order.side = book_price.side.into();

        Ok(order)
    }

    /// Returns an iterator over bid price levels.
    pub fn bids(&self, depth: Option<usize>) -> impl Iterator<Item = &BookLevel> {
        self.bids.levels.values().take(depth.unwrap_or(usize::MAX))
    }

    /// Returns an iterator over ask price levels.
    pub fn asks(&self, depth: Option<usize>) -> impl Iterator<Item = &BookLevel> {
        self.asks.levels.values().take(depth.unwrap_or(usize::MAX))
    }

    /// Returns bid price levels as a map of price to size.
    #[must_use]
    pub fn bids_as_map(&self, depth: Option<usize>) -> IndexMap<Decimal, Decimal> {
        self.bids(depth)
            .map(|level| (level.price.value.as_decimal(), level.size_decimal()))
            .collect()
    }

    /// Returns ask price levels as a map of price to size.
    #[must_use]
    pub fn asks_as_map(&self, depth: Option<usize>) -> IndexMap<Decimal, Decimal> {
        self.asks(depth)
            .map(|level| (level.price.value.as_decimal(), level.size_decimal()))
            .collect()
    }

    /// Groups bid quantities by price into buckets, limited by depth.
    #[must_use]
    pub fn group_bids(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
    ) -> IndexMap<Decimal, Decimal> {
        group_levels(self.bids(None), group_size, depth, true)
    }

    /// Groups ask quantities by price into buckets, limited by depth.
    #[must_use]
    pub fn group_asks(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
    ) -> IndexMap<Decimal, Decimal> {
        group_levels(self.asks(None), group_size, depth, false)
    }

    /// Maps bid prices to total public size per level, excluding own orders up to a depth limit.
    ///
    /// With `own_book`, subtracts own order sizes, filtered by `status` if provided.
    /// When `now` is provided, only subtracts orders whose acceptance time plus
    /// `accepted_buffer_ns` is at or before `now`. When `now` is `None`, acceptance-time
    /// filtering is disabled.
    ///
    /// # Panics
    ///
    /// Panics if `own_book` is `Some`, `accepted_buffer_ns` is positive, and `now` is `None`.
    #[must_use]
    pub fn bids_filtered_as_map(
        &self,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<&AHashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        now: Option<u64>,
    ) -> IndexMap<Decimal, Decimal> {
        let mut public_map = self
            .bids(depth)
            .map(|level| (level.price.value.as_decimal(), level.size_decimal()))
            .collect::<IndexMap<Decimal, Decimal>>();

        if let Some(own_book) = own_book {
            filter_quantities(
                &mut public_map,
                own_book.bid_quantity(status, None, None, accepted_buffer_ns, now),
            );
        }

        public_map
    }

    /// Maps ask prices to total public size per level, excluding own orders up to a depth limit.
    ///
    /// With `own_book`, subtracts own order sizes, filtered by `status` if provided.
    /// When `now` is provided, only subtracts orders whose acceptance time plus
    /// `accepted_buffer_ns` is at or before `now`. When `now` is `None`, acceptance-time
    /// filtering is disabled.
    ///
    /// # Panics
    ///
    /// Panics if `own_book` is `Some`, `accepted_buffer_ns` is positive, and `now` is `None`.
    #[must_use]
    pub fn asks_filtered_as_map(
        &self,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<&AHashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        now: Option<u64>,
    ) -> IndexMap<Decimal, Decimal> {
        let mut public_map = self
            .asks(depth)
            .map(|level| (level.price.value.as_decimal(), level.size_decimal()))
            .collect::<IndexMap<Decimal, Decimal>>();

        if let Some(own_book) = own_book {
            filter_quantities(
                &mut public_map,
                own_book.ask_quantity(status, None, None, accepted_buffer_ns, now),
            );
        }

        public_map
    }

    /// Returns a filtered [`OrderBook`] view with own sizes subtracted from public levels.
    ///
    /// # Panics
    ///
    /// Panics if `self` and `own_book` have different instrument IDs.
    /// Panics if `own_book` is `Some`, `accepted_buffer_ns` is positive, and `now` is `None`.
    ///
    /// [`Self::filtered_view_checked`] for fallible construction.
    #[must_use]
    pub fn filtered_view(
        &self,
        own_book: Option<&OwnOrderBook>,
        depth: Option<usize>,
        status: Option<&AHashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        now: Option<u64>,
    ) -> Self {
        self.filtered_view_checked(own_book, depth, status, accepted_buffer_ns, now)
            .expect(FAILED)
    }

    /// Fallible version of [`Self::filtered_view`].
    ///
    /// # Errors
    ///
    /// Returns an error if `self` and `own_book` have different instrument IDs.
    ///
    /// # Panics
    ///
    /// Panics if `own_book` is `Some`, `accepted_buffer_ns` is positive, and `now` is `None`.
    /// Panics if `Price::from_decimal` or `Quantity::from_decimal` fails when
    /// reconstructing filtered levels.
    pub fn filtered_view_checked(
        &self,
        own_book: Option<&OwnOrderBook>,
        depth: Option<usize>,
        status: Option<&AHashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        now: Option<u64>,
    ) -> Result<Self, BookViewError> {
        if let Some(own_book) = own_book
            && self.instrument_id != own_book.instrument_id
        {
            return Err(BookViewError::InstrumentMismatch(
                self.instrument_id,
                own_book.instrument_id,
            ));
        }

        let bids_map = self.bids_filtered_as_map(depth, own_book, status, accepted_buffer_ns, now);
        let asks_map = self.asks_filtered_as_map(depth, own_book, status, accepted_buffer_ns, now);

        let mut filtered_book = Self::new(self.instrument_id, self.book_type);
        filtered_book.sequence = self.sequence;
        filtered_book.ts_last = self.ts_last;

        let sequence = self.sequence;
        let ts_event = self.ts_last;

        let mut order_id = 1_u64;

        for (price, quantity) in bids_map {
            if quantity <= Decimal::ZERO {
                continue;
            }

            let order = BookOrder::new(
                OrderSide::Buy,
                Price::from_decimal(price).expect("Invalid bid price for OrderBook::filtered_view"),
                Quantity::from_decimal(quantity)
                    .expect("Invalid bid quantity for OrderBook::filtered_view"),
                order_id,
            );

            order_id += 1;
            filtered_book.add(order, 0, sequence, ts_event);
        }

        for (price, quantity) in asks_map {
            if quantity <= Decimal::ZERO {
                continue;
            }

            let order = BookOrder::new(
                OrderSide::Sell,
                Price::from_decimal(price).expect("Invalid ask price for OrderBook::filtered_view"),
                Quantity::from_decimal(quantity)
                    .expect("Invalid ask quantity for OrderBook::filtered_view"),
                order_id,
            );

            order_id += 1;
            filtered_book.add(order, 0, sequence, ts_event);
        }

        Ok(filtered_book)
    }

    /// Groups bid quantities into price buckets, truncating to a maximum depth, excluding own orders.
    ///
    /// With `own_book`, subtracts own order sizes, filtered by `status` if provided.
    /// When `now` is provided, only subtracts orders whose acceptance time plus
    /// `accepted_buffer_ns` is at or before `now`. When `now` is `None`, acceptance-time
    /// filtering is disabled.
    ///
    /// # Panics
    ///
    /// Panics if `own_book` is `Some`, `accepted_buffer_ns` is positive, and `now` is `None`.
    #[must_use]
    pub fn group_bids_filtered(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<&AHashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        now: Option<u64>,
    ) -> IndexMap<Decimal, Decimal> {
        let mut public_map = group_levels(self.bids(None), group_size, depth, true);

        if let Some(own_book) = own_book {
            // Leave own buckets untruncated so better-priced ones cannot evict those within depth
            filter_quantities(
                &mut public_map,
                own_book.bid_quantity(status, None, Some(group_size), accepted_buffer_ns, now),
            );
        }

        public_map
    }

    /// Groups ask quantities into price buckets, truncating to a maximum depth, excluding own orders.
    ///
    /// With `own_book`, subtracts own order sizes, filtered by `status` if provided.
    /// When `now` is provided, only subtracts orders whose acceptance time plus
    /// `accepted_buffer_ns` is at or before `now`. When `now` is `None`, acceptance-time
    /// filtering is disabled.
    ///
    /// # Panics
    ///
    /// Panics if `own_book` is `Some`, `accepted_buffer_ns` is positive, and `now` is `None`.
    #[must_use]
    pub fn group_asks_filtered(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<&AHashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        now: Option<u64>,
    ) -> IndexMap<Decimal, Decimal> {
        let mut public_map = group_levels(self.asks(None), group_size, depth, false);

        if let Some(own_book) = own_book {
            // Leave own buckets untruncated so better-priced ones cannot evict those within depth
            filter_quantities(
                &mut public_map,
                own_book.ask_quantity(status, None, Some(group_size), accepted_buffer_ns, now),
            );
        }

        public_map
    }

    /// Returns true if the book has any bid orders.
    #[must_use]
    pub fn has_bid(&self) -> bool {
        self.bids.top().is_some_and(|top| !top.orders.is_empty())
    }

    /// Returns true if the book has any ask orders.
    #[must_use]
    pub fn has_ask(&self) -> bool {
        self.asks.top().is_some_and(|top| !top.orders.is_empty())
    }

    /// Returns the best bid price if available.
    #[must_use]
    pub fn best_bid_price(&self) -> Option<Price> {
        self.bids.top().map(|top| top.price.value)
    }

    /// Returns the best ask price if available.
    #[must_use]
    pub fn best_ask_price(&self) -> Option<Price> {
        self.asks.top().map(|top| top.price.value)
    }

    /// Returns the aggregate size at the best bid price.
    ///
    /// Uses the highest precision among the orders, reducing it only when needed
    /// to fit the exact total. Returns `None` if the level is absent or no exact total fits.
    #[must_use]
    pub fn best_bid_size(&self) -> Option<Quantity> {
        Self::best_size(self.bids.top()?)
    }

    /// Returns the aggregate size at the best ask price.
    ///
    /// Uses the highest precision among the orders, reducing it only when needed
    /// to fit the exact total. Returns `None` if the level is absent or no exact total fits.
    #[must_use]
    pub fn best_ask_size(&self) -> Option<Quantity> {
        Self::best_size(self.asks.top()?)
    }

    fn best_size(level: &BookLevel) -> Option<Quantity> {
        if level.len() == 1 {
            return level.first().map(|order| order.size);
        }

        Self::size_precisions(level.size_precision())
            .find_map(|precision| level.size_at_precision(precision).ok())
    }

    /// Returns the aggregate best bid and ask sizes at a common precision for a quote.
    ///
    /// For native-scale aggregates, prefers a lower instrument `size_precision` when
    /// both totals fit exactly. Otherwise uses the highest precision across the levels
    /// that fits both totals. Returns `None` if either side is absent or no exact pair fits.
    #[must_use]
    pub fn best_sizes(&self, size_precision: Option<u8>) -> Option<(Quantity, Quantity)> {
        let bid = self.bids.top()?;
        let ask = self.asks.top()?;
        let preferred =
            |precision| size_precision.filter(|&p| precision > FIXED_PRECISION && p < precision);

        if bid.len() == 1 && ask.len() == 1 {
            let sizes = (bid.first()?.size, ask.first()?.size);
            if sizes.0.precision == sizes.1.precision && preferred(sizes.0.precision).is_none() {
                return Some(sizes);
            }
        }

        let precision = bid.size_precision().max(ask.size_precision());
        preferred(precision)
            .into_iter()
            .chain(Self::size_precisions(precision))
            .find_map(|precision| {
                Some((
                    bid.size_at_precision(precision).ok()?,
                    ask.size_at_precision(precision).ok()?,
                ))
            })
    }

    fn size_precisions(precision: u8) -> impl Iterator<Item = u8> {
        (precision.min(FIXED_PRECISION)..=precision).rev()
    }

    /// Returns the spread between best ask and bid prices if both exist.
    #[must_use]
    pub fn spread(&self) -> Option<f64> {
        match (self.best_ask_price(), self.best_bid_price()) {
            (Some(ask), Some(bid)) => Some(ask.as_f64() - bid.as_f64()),
            _ => None,
        }
    }

    /// Returns the midpoint between best ask and bid prices if both exist.
    #[must_use]
    pub fn midpoint(&self) -> Option<f64> {
        match (self.best_ask_price(), self.best_bid_price()) {
            (Some(ask), Some(bid)) => Some(f64::midpoint(ask.as_f64(), bid.as_f64())),
            _ => None,
        }
    }

    /// Calculates the average price to fill the specified quantity.
    #[must_use]
    pub fn get_avg_px_for_quantity(&self, qty: Quantity, order_side: OrderSide) -> f64 {
        let levels = match order_side {
            OrderSide::Buy => &self.asks.levels,
            OrderSide::Sell => &self.bids.levels,
        };

        analysis::get_avg_px_for_quantity(qty, levels)
    }

    /// Calculates the worst (last-touched) price to fill the specified quantity.
    #[must_use]
    pub fn get_worst_px_for_quantity(&self, qty: Quantity, order_side: OrderSide) -> Option<Price> {
        let levels = match order_side {
            OrderSide::Buy => &self.asks.levels,
            OrderSide::Sell => &self.bids.levels,
        };

        analysis::get_worst_px_for_quantity(qty, levels)
    }

    /// Calculates average price and quantity for target exposure.
    ///
    /// Returns (average price, quantity, last-touched price).
    #[must_use]
    pub fn get_avg_px_qty_for_exposure(
        &self,
        target_exposure: Quantity,
        order_side: OrderSide,
    ) -> (f64, f64, f64) {
        let levels = match order_side {
            OrderSide::Buy => &self.asks.levels,
            OrderSide::Sell => &self.bids.levels,
        };

        analysis::get_avg_px_qty_for_exposure(target_exposure, levels)
    }

    /// Returns the cumulative quantity available at or better than the specified price.
    ///
    /// For a BUY order, sums ask levels at or below the price.
    /// For a SELL order, sums bid levels at or above the price.
    #[must_use]
    pub fn get_quantity_for_price(&self, price: Price, order_side: OrderSide) -> f64 {
        let levels = match order_side {
            OrderSide::Buy => &self.asks.levels,
            OrderSide::Sell => &self.bids.levels,
        };

        analysis::get_quantity_for_price(price, order_side, levels)
    }

    /// Returns the quantity at a specific price level only, or 0 if no level exists.
    ///
    /// Unlike `get_quantity_for_price` which returns cumulative quantity across
    /// multiple levels, this returns only the quantity at the exact price level.
    ///
    /// The Python binding raises `ValueError` for an unsupported `size_precision` or an
    /// aggregated level size that cannot be represented as a [`Quantity`].
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - `size_precision` exceeds the supported fixed precision.
    /// - The aggregated level size cannot be represented as a [`Quantity`].
    #[must_use]
    pub fn get_quantity_at_level(
        &self,
        price: Price,
        order_side: OrderSide,
        size_precision: u8,
    ) -> Quantity {
        self.get_quantity_at_level_checked(price, order_side, size_precision)
            .expect_display("Failed to get order book level quantity")
    }

    /// Returns the quantity at a specific price level only, or zero if no level exists.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `size_precision` exceeds the supported fixed precision.
    /// - The aggregated level size cannot be represented as a [`Quantity`].
    pub(crate) fn get_quantity_at_level_checked(
        &self,
        price: Price,
        order_side: OrderSide,
        size_precision: u8,
    ) -> CorrectnessResult<Quantity> {
        check_fixed_precision(size_precision)?;

        // For a BUY order, we look in asks (sell side); for SELL order, we look in bids (buy side)
        // BookPrice keys use the side of orders IN the book, not the incoming order side
        let (levels, book_side) = match order_side {
            OrderSide::Buy => (&self.asks.levels, OrderSide::Sell),
            OrderSide::Sell => (&self.bids.levels, OrderSide::Buy),
        };

        let book_price = BookPrice::new(price, book_side);
        match levels.get(&book_price) {
            Some(level) => level.size_at_precision(size_precision),
            None => Quantity::from_raw_checked(0, size_precision),
        }
    }

    /// Returns the orders at a specific price level in FIFO order, or an empty vec if no level exists.
    ///
    /// Follows the same side convention as `get_quantity_at_level`: for a BUY
    /// order this reads the asks (sell side), for a SELL order the bids.
    #[must_use]
    pub fn get_orders_at_level(&self, price: Price, order_side: OrderSide) -> Vec<BookOrder> {
        let (levels, book_side) = match order_side {
            OrderSide::Buy => (&self.asks.levels, OrderSide::Sell),
            OrderSide::Sell => (&self.bids.levels, OrderSide::Buy),
        };

        let book_price = BookPrice::new(price, book_side);

        levels
            .get(&book_price)
            .map_or_else(Vec::new, BookLevel::get_orders)
    }

    /// Simulates fills for an order, returning list of (price, quantity) tuples.
    ///
    /// # Panics
    ///
    /// Panics if `order.side` is `None`.
    #[must_use]
    pub fn simulate_fills(&self, order: &BookOrder) -> Vec<(Price, Quantity)> {
        match order.side.expect("BookOrder side must be Buy or Sell") {
            OrderSide::Buy => self.asks.simulate_fills(order),
            OrderSide::Sell => self.bids.simulate_fills(order),
        }
    }

    /// Returns all price levels crossed by an order at the given price and side.
    ///
    /// Unlike `simulate_fills`, this returns ALL crossed levels regardless of
    /// order quantity. Used when liquidity consumption tracking needs visibility
    /// into all available levels.
    ///
    /// The Python binding raises `ValueError` for an unsupported `size_precision` or an
    /// aggregated level size that cannot be represented as a [`Quantity`].
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - `size_precision` exceeds the supported fixed precision.
    /// - An aggregated level size cannot be represented as a [`Quantity`].
    #[must_use]
    pub fn get_all_crossed_levels(
        &self,
        order_side: OrderSide,
        price: Price,
        size_precision: u8,
    ) -> Vec<(Price, Quantity)> {
        self.get_all_crossed_levels_checked(order_side, price, size_precision)
            .expect_display("Failed to collect crossed order book levels")
    }

    /// Returns all price levels crossed by an order at the given price and side.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `size_precision` exceeds the supported fixed precision.
    /// - An aggregated level size cannot be represented as a [`Quantity`].
    pub(crate) fn get_all_crossed_levels_checked(
        &self,
        order_side: OrderSide,
        price: Price,
        size_precision: u8,
    ) -> CorrectnessResult<Vec<(Price, Quantity)>> {
        let levels = match order_side {
            OrderSide::Buy => &self.asks.levels,
            OrderSide::Sell => &self.bids.levels,
        };

        analysis::get_levels_for_price_checked(price, order_side, levels, size_precision)
    }

    /// Return a formatted string representation of the order book.
    #[must_use]
    pub fn pprint(&self, num_levels: usize, group_size: Option<Decimal>) -> String {
        pprint_book(self, num_levels, group_size)
    }

    fn increment(&mut self, sequence: u64, ts_event: UnixNanos, flags: u8) {
        // A snapshot rebuild legitimately carries metadata behind the last applied update
        let is_snapshot = RecordFlag::F_SNAPSHOT.matches(flags);
        if !is_snapshot && sequence > 0 && sequence < self.sequence {
            log::warn!(
                "Out-of-order update: sequence {} < {} (instrument_id={})",
                sequence,
                self.sequence,
                self.instrument_id
            );
        }

        if !is_snapshot && ts_event < self.ts_last {
            log::warn!(
                "Out-of-order update: ts_event {} < {} (instrument_id={})",
                ts_event,
                self.ts_last,
                self.instrument_id
            );
        }

        if self.update_count == u64::MAX {
            debug_assert!(
                self.update_count < u64::MAX,
                "Update count at u64::MAX limit (about to overflow): {}",
                self.update_count
            );
            log::warn!(
                "Update count at u64::MAX: {} (instrument_id={})",
                self.update_count,
                self.instrument_id
            );
        }

        // High-water mark prevents metadata regression from out-of-order updates
        self.sequence = sequence.max(self.sequence);
        self.ts_last = ts_event.max(self.ts_last);
        self.update_count = self.update_count.saturating_add(1);
    }

    /// Updates L1 book state from a quote tick. Only valid for `L1_MBP` book type.
    ///
    /// # Errors
    ///
    /// Returns an error if the book type is not `L1_MBP`.
    pub fn update_quote_tick(&mut self, quote: &QuoteTick) -> Result<(), InvalidBookOperation> {
        if self.book_type != BookType::L1_MBP {
            return Err(InvalidBookOperation::Update(self.book_type));
        }

        if quote.ts_event < self.ts_last {
            log::warn!(
                "Skipping stale quote: ts_event {} < ts_last {} (instrument_id={})",
                quote.ts_event,
                self.ts_last,
                self.instrument_id
            );
            return Ok(());
        }

        // Crossed quotes (bid > ask) can occur temporarily in volatile markets
        if cfg!(debug_assertions) && quote.bid_price > quote.ask_price {
            log::warn!(
                "Quote has crossed prices: bid={}, ask={} for {}",
                quote.bid_price,
                quote.ask_price,
                self.instrument_id
            );
        }

        let bid = BookOrder::new(
            OrderSide::Buy,
            quote.bid_price,
            quote.bid_size,
            OrderSide::Buy as u64,
        );

        let ask = BookOrder::new(
            OrderSide::Sell,
            quote.ask_price,
            quote.ask_size,
            OrderSide::Sell as u64,
        );

        self.update_book_bid(bid);
        self.update_book_ask(ask);

        self.increment(self.sequence.saturating_add(1), quote.ts_event, 0);

        Ok(())
    }

    /// Updates L1 book state from a trade tick. Only valid for `L1_MBP` book type.
    ///
    /// # Errors
    ///
    /// Returns an error if the book type is not `L1_MBP`.
    pub fn update_trade_tick(&mut self, trade: &TradeTick) -> Result<(), InvalidBookOperation> {
        self.apply_trade(trade.price, trade.size, trade.ts_event)
    }

    /// Updates both sides of an L1 book at the trade price and size.
    ///
    /// Ignores trades older than the last book update.
    ///
    /// # Errors
    ///
    /// Returns an error if the book type is not `L1_MBP`, the price is a sentinel,
    /// or the size is zero or undefined.
    pub fn update_trade(
        &mut self,
        price: Price,
        size: Quantity,
        ts_event: UnixNanos,
    ) -> CorrectnessResult<()> {
        check_predicate_true(!price.is_sentinel(), "trade price must be valid")?;
        check_positive_quantity(size, stringify!(size))?;
        self.apply_trade(price, size, ts_event)
            .map_err(|e| CorrectnessError::PredicateViolation {
                message: e.to_string(),
            })
    }

    fn apply_trade(
        &mut self,
        price: Price,
        size: Quantity,
        ts_event: UnixNanos,
    ) -> Result<(), InvalidBookOperation> {
        if self.book_type != BookType::L1_MBP {
            return Err(InvalidBookOperation::Update(self.book_type));
        }

        if ts_event < self.ts_last {
            log::warn!(
                "Skipping stale trade: ts_event {ts_event} < ts_last {} (instrument_id={})",
                self.ts_last,
                self.instrument_id
            );
            return Ok(());
        }

        // Prices can be zero or negative for certain instruments (options, spreads)
        debug_assert!(
            !price.is_undefined() && !price.is_error(),
            "Trade has invalid/uninitialized price: {price}"
        );
        debug_assert!(size.is_positive(), "Trade has non-positive size: {size}");

        let bid = BookOrder::new(OrderSide::Buy, price, size, OrderSide::Buy as u64);
        let ask = BookOrder::new(OrderSide::Sell, price, size, OrderSide::Sell as u64);

        self.update_book_bid(bid);
        self.update_book_ask(ask);

        self.increment(self.sequence.saturating_add(1), ts_event, 0);

        Ok(())
    }

    fn update_book_bid(&mut self, order: BookOrder) {
        self.bids.replace_l1(order);
    }

    fn update_book_ask(&mut self, order: BookOrder) {
        self.asks.replace_l1(order);
    }

    /// Replays `deltas` through a fresh book of the given type and returns
    /// a [`QuoteTick`] for every best-bid/ask price change.
    ///
    /// Both quote sizes use the common precision selected by [`Self::best_sizes`].
    ///
    /// # Panics
    ///
    /// Panics if `deltas` is empty or an aggregate size cannot be represented.
    #[must_use]
    pub fn deltas_to_quotes(book_type: BookType, deltas: &[OrderBookDelta]) -> Vec<QuoteTick> {
        assert!(!deltas.is_empty(), "`deltas` must not be empty");

        let instrument_id = deltas[0].instrument_id;
        let mut book = Self::new(instrument_id, book_type);
        let mut quotes = Vec::new();
        let mut last_bbo: Option<(Price, Price)> = None;

        for delta in deltas {
            book.apply_delta(delta).unwrap();

            let Some((bid_px, ask_px)) = book.best_bid_price().zip(book.best_ask_price()) else {
                last_bbo = None;
                continue;
            };

            let bbo = (bid_px, ask_px);
            if last_bbo == Some(bbo) {
                continue;
            }

            last_bbo = Some(bbo);
            let (bid_sz, ask_sz) = book
                .best_sizes(None)
                .expect("Total book size must fit the quote quantity");

            let quote = QuoteTick::new(
                instrument_id,
                bid_px,
                ask_px,
                bid_sz,
                ask_sz,
                delta.ts_event,
                delta.ts_init,
            );

            quotes.push(quote);
        }

        quotes
    }
}

fn filter_quantities(
    public_map: &mut IndexMap<Decimal, Decimal>,
    own_map: IndexMap<Decimal, Decimal>,
) {
    for (price, own_size) in own_map {
        if let Some(public_size) = public_map.get_mut(&price) {
            *public_size = (*public_size - own_size).max(Decimal::ZERO);

            if *public_size == Decimal::ZERO {
                public_map.shift_remove(&price);
            }
        }
    }
}

fn group_levels<'a>(
    levels_iter: impl Iterator<Item = &'a BookLevel>,
    group_size: Decimal,
    depth: Option<usize>,
    is_bid: bool,
) -> IndexMap<Decimal, Decimal> {
    if group_size <= Decimal::ZERO {
        log::warn!("Invalid group_size: {group_size}, must be positive; returning empty map");
        return IndexMap::new();
    }

    let mut levels = IndexMap::new();
    let depth = depth.unwrap_or(usize::MAX);

    for level in levels_iter {
        let price = level.price.value.as_decimal();
        let grouped_price = if is_bid {
            (price / group_size).floor() * group_size
        } else {
            (price / group_size).ceil() * group_size
        };

        let size = level.size_decimal();
        match levels.entry(grouped_price) {
            Entry::Occupied(mut entry) => *entry.get_mut() += size,
            Entry::Vacant(entry) => {
                if entry.index() == depth {
                    break;
                }

                entry.insert(size);
            }
        }
    }

    levels
}
