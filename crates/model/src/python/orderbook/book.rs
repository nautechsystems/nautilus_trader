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

use std::str::FromStr;

use ahash::AHashSet;
use indexmap::IndexMap;
use nautilus_core::python::{to_pyruntime_err, to_pyvalue_err};
use pyo3::{IntoPyObjectExt, prelude::*};
use rust_decimal::Decimal;

use crate::{
    data::{BookOrder, OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick},
    enums::{BookType, OrderSide, OrderStatus},
    identifiers::InstrumentId,
    orderbook::{
        BookIntegrityError, BookLevel, OrderBook,
        analysis::book_check_integrity,
        own::{OwnOrderBook, validate_accepted_buffer},
    },
    python::{orderbook::level::check_sizes_float_precision, types::fixed::FloatArithmetic},
    types::{Price, Quantity},
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl OrderBook {
    /// Provides a high-performance, versatile order book.
    ///
    /// Maintains buy (bid) and sell (ask) orders in price-time priority, supporting multiple
    /// market data formats:
    /// - L3 (MBO): Market By Order - tracks individual orders with unique IDs.
    /// - L2 (MBP): Market By Price - aggregates orders at each price level.
    /// - L1 (MBP): Top-of-Book - maintains only the best bid and ask prices.
    #[new]
    fn py_new(instrument_id: InstrumentId, book_type: BookType) -> Self {
        Self::new(instrument_id, book_type)
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }

    fn __str__(&self) -> String {
        self.to_string()
    }

    fn __getstate__(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let orders = self
            .bids(None)
            .chain(self.asks(None))
            .flat_map(|level| level.iter().copied())
            .collect::<Vec<_>>();
        (
            self.instrument_id,
            self.book_type.to_string(),
            self.sequence,
            self.ts_last.as_u64(),
            self.update_count,
            orders,
            self.bids.batch_state_code(),
            self.asks.batch_state_code(),
        )
            .into_py_any(py)
    }

    fn __setstate__(&mut self, state: &Bound<'_, PyAny>) -> PyResult<()> {
        let (
            instrument_id,
            book_type,
            sequence,
            ts_last,
            update_count,
            orders,
            bid_batch_state,
            ask_batch_state,
        ): (InstrumentId, String, u64, u64, u64, Vec<BookOrder>, u8, u8) = state.extract()?;
        let book_type = BookType::from_str(&book_type).map_err(to_pyvalue_err)?;

        if instrument_id != self.instrument_id {
            return Err(to_pyvalue_err(format!(
                "OrderBook state instrument ID {instrument_id} does not match instance instrument ID {}",
                self.instrument_id
            )));
        }

        if book_type != self.book_type {
            return Err(to_pyvalue_err(format!(
                "OrderBook state book type {book_type:?} does not match instance book type {:?}",
                self.book_type
            )));
        }

        if orders.iter().any(|order| order.side.is_none()) {
            return Err(to_pyvalue_err(
                "OrderBook state contains an order with no side",
            ));
        }

        let mut restored = Self::new(instrument_id, book_type);
        for order in orders {
            restored.add(order, 0, 0, 0.into());
        }

        restored
            .bids
            .set_batch_state_code(bid_batch_state)
            .map_err(to_pyvalue_err)?;
        restored
            .asks
            .set_batch_state_code(ask_batch_state)
            .map_err(to_pyvalue_err)?;
        restored.sequence = sequence;
        restored.ts_last = ts_last.into();
        restored.update_count = update_count;
        *self = restored;
        Ok(())
    }

    fn __reduce__(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let constructor = py.get_type::<Self>().getattr("_safe_constructor")?;
        let args = (self.instrument_id, self.book_type.to_string());
        let state = self.__getstate__(py)?;
        (constructor, args, state).into_py_any(py)
    }

    #[staticmethod]
    #[pyo3(name = "_safe_constructor")]
    fn py_safe_constructor(instrument_id: InstrumentId, book_type: &str) -> PyResult<Self> {
        let book_type = BookType::from_str(book_type).map_err(to_pyvalue_err)?;
        Ok(Self::new(instrument_id, book_type))
    }

    fn __deepcopy__(&self, _memo: &Bound<'_, PyAny>) -> Self {
        self.clone()
    }

    #[getter]
    #[pyo3(name = "instrument_id")]
    fn py_instrument_id(&self) -> InstrumentId {
        self.instrument_id
    }

    #[getter]
    #[pyo3(name = "book_type")]
    fn py_book_type(&self) -> BookType {
        self.book_type
    }

    #[getter]
    #[pyo3(name = "sequence")]
    fn py_sequence(&self) -> u64 {
        self.sequence
    }

    #[getter]
    #[pyo3(name = "ts_event")]
    fn py_ts_event(&self) -> u64 {
        self.ts_last.as_u64()
    }

    #[getter]
    #[pyo3(name = "ts_init")]
    fn py_ts_init(&self) -> u64 {
        self.ts_last.as_u64()
    }

    #[getter]
    #[pyo3(name = "ts_last")]
    fn py_ts_last(&self) -> u64 {
        self.ts_last.as_u64()
    }

    #[getter]
    #[pyo3(name = "update_count")]
    fn py_update_count(&self) -> u64 {
        self.update_count
    }

    /// Resets the order book to its initial empty state.
    #[pyo3(name = "reset")]
    fn py_reset(&mut self) {
        self.reset();
    }

    /// Adds an order to the book after preprocessing based on book type.
    #[pyo3(name = "add")]
    #[pyo3(signature = (order, flags, sequence, ts_event))]
    fn py_add(
        &mut self,
        order: BookOrder,
        flags: u8,
        sequence: u64,
        ts_event: u64,
    ) -> PyResult<()> {
        ensure_order_side(&order)?;
        self.add(order, flags, sequence, ts_event.into());
        Ok(())
    }

    /// Updates an existing order in the book after preprocessing based on book type.
    #[pyo3(name = "update")]
    #[pyo3(signature = (order, flags, sequence, ts_event))]
    fn py_update(
        &mut self,
        order: BookOrder,
        flags: u8,
        sequence: u64,
        ts_event: u64,
    ) -> PyResult<()> {
        ensure_order_side(&order)?;
        self.update(order, flags, sequence, ts_event.into());
        Ok(())
    }

    /// Deletes an order from the book after preprocessing based on book type.
    #[pyo3(name = "delete")]
    #[pyo3(signature = (order, flags, sequence, ts_event))]
    fn py_delete(
        &mut self,
        order: BookOrder,
        flags: u8,
        sequence: u64,
        ts_event: u64,
    ) -> PyResult<()> {
        ensure_order_side(&order)?;
        self.delete(order, flags, sequence, ts_event.into());
        Ok(())
    }

    /// Clears all orders from both sides of the book.
    ///
    /// A full clear uses its `sequence` as the new sequence high-water.
    /// `clear_bids` and `clear_asks` preserve the current high-water.
    #[pyo3(name = "clear")]
    #[pyo3(signature = (sequence, ts_event))]
    fn py_clear(&mut self, sequence: u64, ts_event: u64) {
        self.clear(sequence, ts_event.into());
    }

    /// Clears all bid orders from the book.
    #[pyo3(name = "clear_bids")]
    #[pyo3(signature = (sequence, ts_event))]
    fn py_clear_bids(&mut self, sequence: u64, ts_event: u64) {
        self.clear_bids(sequence, ts_event.into());
    }

    /// Clears all ask orders from the book.
    #[pyo3(name = "clear_asks")]
    #[pyo3(signature = (sequence, ts_event))]
    fn py_clear_asks(&mut self, sequence: u64, ts_event: u64) {
        self.clear_asks(sequence, ts_event.into());
    }

    /// Removes overlapped bid/ask levels when the book is strictly crossed (best bid > best ask)
    ///
    /// - Acts only when both sides exist and the book is crossed.
    /// - Deletes by removing whole price levels via the ladder API to preserve invariants.
    /// - `side=None` clears both overlapped ranges (conservative, may widen spread).
    /// - `side=Buy` clears crossed bids only; side=Sell clears crossed asks only.
    /// - Returns removed price levels (crossed bids first, then crossed asks), or None if nothing removed.
    #[pyo3(name = "clear_stale_levels")]
    #[pyo3(signature = (side=None))]
    fn py_clear_stale_levels(&mut self, side: Option<OrderSide>) -> Option<Vec<BookLevel>> {
        self.clear_stale_levels(side)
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
    #[pyo3(name = "apply_delta")]
    fn py_apply_delta(&mut self, delta: &OrderBookDelta) -> PyResult<()> {
        self.apply_delta(delta).map_err(to_pyruntime_err)
    }

    /// Applies multiple order book delta operations.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The deltas' instrument ID does not match this book's instrument ID.
    /// - Any individual delta application fails (see `Self.apply_delta`).
    #[pyo3(name = "apply_deltas")]
    fn py_apply_deltas(&mut self, deltas: &OrderBookDeltas) -> PyResult<()> {
        self.apply_deltas(deltas).map_err(to_pyruntime_err)
    }

    /// Replaces current book state with a depth snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the depth's instrument ID does not match this book's instrument ID.
    #[pyo3(name = "apply_depth")]
    fn py_apply_depth(&mut self, depth: &OrderBookDepth) -> PyResult<()> {
        self.apply_depth(depth).map_err(to_pyruntime_err)
    }

    #[pyo3(name = "check_integrity")]
    fn py_check_integrity(&mut self) -> PyResult<()> {
        book_check_integrity(self).map_err(to_pyruntime_err)
    }

    /// Returns an iterator over bid price levels.
    #[pyo3(name = "bids")]
    #[pyo3(signature = (depth=None))]
    fn py_bids(&self, depth: Option<usize>) -> Vec<BookLevel> {
        self.bids(depth)
            .map(|level_ref| (*level_ref).clone())
            .collect()
    }

    /// Returns an iterator over ask price levels.
    #[pyo3(name = "asks")]
    #[pyo3(signature = (depth=None))]
    fn py_asks(&self, depth: Option<usize>) -> Vec<BookLevel> {
        self.asks(depth)
            .map(|level_ref| (*level_ref).clone())
            .collect()
    }

    #[pyo3(name = "bids_to_dict")]
    #[pyo3(signature = (depth=None))]
    fn py_bids_to_dict(&self, depth: Option<usize>) -> IndexMap<Decimal, Decimal> {
        self.bids_as_map(depth)
    }

    #[pyo3(name = "asks_to_dict")]
    #[pyo3(signature = (depth=None))]
    fn py_asks_to_dict(&self, depth: Option<usize>) -> IndexMap<Decimal, Decimal> {
        self.asks_as_map(depth)
    }

    /// Groups bid quantities by price into buckets, limited by depth.
    #[pyo3(name = "group_bids")]
    #[pyo3(signature = (group_size, depth=None))]
    #[must_use]
    pub fn py_group_bids(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
    ) -> IndexMap<Decimal, Decimal> {
        self.group_bids(group_size, depth)
    }

    /// Groups ask quantities by price into buckets, limited by depth.
    #[pyo3(name = "group_asks")]
    #[pyo3(signature = (group_size, depth=None))]
    #[must_use]
    pub fn py_group_asks(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
    ) -> IndexMap<Decimal, Decimal> {
        self.group_asks(group_size, depth)
    }

    #[pyo3(name = "bids_filtered_to_dict")]
    #[pyo3(signature = (depth=None, own_book=None, status=None, accepted_buffer_ns=None, ts_now=None))]
    fn py_bids_filtered_to_dict(
        &self,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<std::collections::HashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        ts_now: Option<u64>,
    ) -> PyResult<IndexMap<Decimal, Decimal>> {
        validate_accepted_buffer(accepted_buffer_ns, ts_now).map_err(to_pyvalue_err)?;
        let status_set: Option<AHashSet<OrderStatus>> = status.map(|s| s.into_iter().collect());
        Ok(self.bids_filtered_as_map(
            depth,
            own_book,
            status_set.as_ref(),
            accepted_buffer_ns,
            ts_now,
        ))
    }

    #[pyo3(name = "asks_filtered_to_dict")]
    #[pyo3(signature = (depth=None, own_book=None, status=None, accepted_buffer_ns=None, ts_now=None))]
    fn py_asks_filtered_to_dict(
        &self,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<std::collections::HashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        ts_now: Option<u64>,
    ) -> PyResult<IndexMap<Decimal, Decimal>> {
        validate_accepted_buffer(accepted_buffer_ns, ts_now).map_err(to_pyvalue_err)?;
        let status_set: Option<AHashSet<OrderStatus>> = status.map(|s| s.into_iter().collect());
        Ok(self.asks_filtered_as_map(
            depth,
            own_book,
            status_set.as_ref(),
            accepted_buffer_ns,
            ts_now,
        ))
    }

    /// Groups bid quantities into price buckets, truncating to a maximum depth, excluding own orders.
    ///
    /// With `own_book`, subtracts own order sizes, filtered by `status` if provided.
    /// When `now` is provided, only subtracts orders whose acceptance time plus
    /// `accepted_buffer_ns` is at or before `now`. When `now` is `None`, acceptance-time
    /// filtering is disabled.
    #[pyo3(name = "group_bids_filtered")]
    #[pyo3(signature = (group_size, depth=None, own_book=None, status=None, accepted_buffer_ns=None, ts_now=None))]
    fn py_group_bids_filtered(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<std::collections::HashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        ts_now: Option<u64>,
    ) -> PyResult<IndexMap<Decimal, Decimal>> {
        validate_accepted_buffer(accepted_buffer_ns, ts_now).map_err(to_pyvalue_err)?;
        let status_set: Option<AHashSet<OrderStatus>> = status.map(|s| s.into_iter().collect());
        Ok(self.group_bids_filtered(
            group_size,
            depth,
            own_book,
            status_set.as_ref(),
            accepted_buffer_ns,
            ts_now,
        ))
    }

    /// Groups ask quantities into price buckets, truncating to a maximum depth, excluding own orders.
    ///
    /// With `own_book`, subtracts own order sizes, filtered by `status` if provided.
    /// When `now` is provided, only subtracts orders whose acceptance time plus
    /// `accepted_buffer_ns` is at or before `now`. When `now` is `None`, acceptance-time
    /// filtering is disabled.
    #[pyo3(name = "group_asks_filtered")]
    #[pyo3(signature = (group_size, depth=None, own_book=None, status=None, accepted_buffer_ns=None, ts_now=None))]
    fn py_group_asks_filtered(
        &self,
        group_size: Decimal,
        depth: Option<usize>,
        own_book: Option<&OwnOrderBook>,
        status: Option<std::collections::HashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        ts_now: Option<u64>,
    ) -> PyResult<IndexMap<Decimal, Decimal>> {
        validate_accepted_buffer(accepted_buffer_ns, ts_now).map_err(to_pyvalue_err)?;
        let status_set: Option<AHashSet<OrderStatus>> = status.map(|s| s.into_iter().collect());
        Ok(self.group_asks_filtered(
            group_size,
            depth,
            own_book,
            status_set.as_ref(),
            accepted_buffer_ns,
            ts_now,
        ))
    }

    /// Returns a filtered `OrderBook` view with own sizes subtracted from public levels.
    #[pyo3(name = "filtered_view")]
    #[pyo3(signature = (own_book=None, depth=None, status=None, accepted_buffer_ns=None, ts_now=None))]
    fn py_filtered_view(
        &self,
        own_book: Option<&OwnOrderBook>,
        depth: Option<usize>,
        status: Option<std::collections::HashSet<OrderStatus>>,
        accepted_buffer_ns: Option<u64>,
        ts_now: Option<u64>,
    ) -> PyResult<Self> {
        validate_accepted_buffer(accepted_buffer_ns, ts_now).map_err(to_pyvalue_err)?;
        let status_set: Option<AHashSet<OrderStatus>> = status.map(|s| s.into_iter().collect());
        self.filtered_view_checked(
            own_book,
            depth,
            status_set.as_ref(),
            accepted_buffer_ns,
            ts_now,
        )
        .map_err(to_pyvalue_err)
    }

    /// Returns the best bid price if available.
    #[pyo3(name = "best_bid_price")]
    fn py_best_bid_price(&self) -> Option<Price> {
        self.best_bid_price()
    }

    /// Returns the best ask price if available.
    #[pyo3(name = "best_ask_price")]
    fn py_best_ask_price(&self) -> Option<Price> {
        self.best_ask_price()
    }

    /// Returns the aggregate size at the best bid price.
    ///
    /// Uses the highest precision among the orders, reducing it only when needed
    /// to fit the exact total. Returns `None` if the level is absent or no exact total fits.
    #[pyo3(name = "best_bid_size")]
    fn py_best_bid_size(&self) -> Option<Quantity> {
        self.best_bid_size()
    }

    /// Returns the aggregate size at the best ask price.
    ///
    /// Uses the highest precision among the orders, reducing it only when needed
    /// to fit the exact total. Returns `None` if the level is absent or no exact total fits.
    #[pyo3(name = "best_ask_size")]
    fn py_best_ask_size(&self) -> Option<Quantity> {
        self.best_ask_size()
    }

    /// Returns the spread between best ask and bid prices if both exist.
    #[pyo3(name = "spread")]
    fn py_spread(&self) -> PyResult<Option<f64>> {
        check_top_float_precision(self)?;
        Ok(self.spread())
    }

    /// Returns the midpoint between best ask and bid prices if both exist.
    #[pyo3(name = "midpoint")]
    fn py_midpoint(&self) -> PyResult<Option<f64>> {
        check_top_float_precision(self)?;
        Ok(self.midpoint())
    }

    /// Calculates the average price to fill the specified quantity.
    #[pyo3(name = "get_avg_px_for_quantity")]
    fn py_get_avg_px_for_quantity(&self, qty: Quantity, order_side: OrderSide) -> f64 {
        self.get_avg_px_for_quantity(qty, order_side)
    }

    /// Calculates the worst (last-touched) price to fill the specified quantity.
    #[pyo3(name = "get_worst_px_for_quantity")]
    fn py_get_worst_px_for_quantity(&self, qty: Quantity, order_side: OrderSide) -> Option<Price> {
        self.get_worst_px_for_quantity(qty, order_side)
    }

    /// Calculates average price and quantity for target exposure.
    ///
    /// Returns (average price, quantity, last-touched price).
    #[pyo3(name = "get_avg_px_qty_for_exposure")]
    fn py_get_avg_px_qty_for_exposure(
        &self,
        qty: Quantity,
        order_side: OrderSide,
    ) -> PyResult<(f64, f64, f64)> {
        qty.check_float_precision()?;

        for level in side_levels(self, order_side) {
            level.price.value.check_float_precision()?;
            check_sizes_float_precision(level)?;
        }

        Ok(self.get_avg_px_qty_for_exposure(qty, order_side))
    }

    /// Returns the cumulative quantity available at or better than the specified price.
    ///
    /// For a BUY order, sums ask levels at or below the price.
    /// For a SELL order, sums bid levels at or above the price.
    #[pyo3(name = "get_quantity_for_price")]
    fn py_get_quantity_for_price(&self, price: Price, order_side: OrderSide) -> PyResult<f64> {
        for level in side_levels(self, order_side) {
            check_sizes_float_precision(level)?;
        }

        Ok(self.get_quantity_for_price(price, order_side))
    }

    /// Returns the quantity at a specific price level only, or 0 if no level exists.
    ///
    /// Unlike `get_quantity_for_price` which returns cumulative quantity across
    /// multiple levels, this returns only the quantity at the exact price level.
    ///
    /// The Python binding raises `ValueError` for an unsupported `size_precision` or an
    /// aggregated level size that cannot be represented as a `Quantity`.
    #[pyo3(name = "get_quantity_at_level")]
    fn py_get_quantity_at_level(
        &self,
        price: Price,
        order_side: OrderSide,
        size_precision: u8,
    ) -> PyResult<Quantity> {
        self.get_quantity_at_level_checked(price, order_side, size_precision)
            .map_err(to_pyvalue_err)
    }

    /// Returns all price levels crossed by an order at the given price and side.
    ///
    /// Unlike `simulate_fills`, this returns ALL crossed levels regardless of
    /// order quantity. Used when liquidity consumption tracking needs visibility
    /// into all available levels.
    ///
    /// The Python binding raises `ValueError` for an unsupported `size_precision` or an
    /// aggregated level size that cannot be represented as a `Quantity`.
    #[pyo3(name = "get_all_crossed_levels")]
    fn py_get_all_crossed_levels(
        &self,
        order_side: OrderSide,
        price: Price,
        size_precision: u8,
    ) -> PyResult<Vec<(Price, Quantity)>> {
        self.get_all_crossed_levels_checked(order_side, price, size_precision)
            .map_err(to_pyvalue_err)
    }

    /// Simulates fills for an order, returning list of (price, quantity) tuples.
    #[pyo3(name = "simulate_fills")]
    fn py_simulate_fills(&self, order: &BookOrder) -> PyResult<Vec<(Price, Quantity)>> {
        ensure_order_side(order)?;
        Ok(self.simulate_fills(order))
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
    #[pyo3(name = "to_deltas")]
    fn py_to_deltas(&self, ts_event: u64, ts_init: u64) -> OrderBookDeltas {
        self.to_deltas(ts_event.into(), ts_init.into())
    }

    /// Return a formatted string representation of the order book.
    #[pyo3(name = "pprint")]
    #[pyo3(signature = (num_levels=3, group_size=None))]
    fn py_pprint(&self, num_levels: usize, group_size: Option<Decimal>) -> String {
        self.pprint(num_levels, group_size)
    }
}

/// Updates the `OrderBook` with a [`QuoteTick`].
///
/// # Errors
///
/// Returns an error if the update operation fails.
#[pyfunction()]
#[pyo3(name = "update_book_with_quote_tick")]
pub fn py_update_book_with_quote_tick(book: &mut OrderBook, quote: &QuoteTick) -> PyResult<()> {
    book.update_quote_tick(quote).map_err(to_pyvalue_err)
}

/// Updates the `OrderBook` with a [`TradeTick`].
///
/// # Errors
///
/// Returns an error if the update operation fails.
#[pyfunction()]
#[pyo3(name = "update_book_with_trade_tick")]
pub fn py_update_book_with_trade_tick(book: &mut OrderBook, trade: &TradeTick) -> PyResult<()> {
    book.update_trade_tick(trade).map_err(to_pyvalue_err)
}

fn ensure_order_side(order: &BookOrder) -> PyResult<()> {
    if order.side.is_none() {
        return Err(to_pyvalue_err(BookIntegrityError::NoOrderSide));
    }

    Ok(())
}

fn check_top_float_precision(book: &OrderBook) -> PyResult<()> {
    if let (Some(bid), Some(ask)) = (book.best_bid_price(), book.best_ask_price()) {
        bid.check_float_precision()?;
        ask.check_float_precision()?;
    }

    Ok(())
}

fn side_levels(book: &OrderBook, order_side: OrderSide) -> impl Iterator<Item = &BookLevel> {
    match order_side {
        OrderSide::Buy => book.asks.levels.values(),
        OrderSide::Sell => book.bids.levels.values(),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("MSFT.XNAS")]
    #[case("AAPL.XNYS")]
    fn test_python_book_rejects_mismatched_instrument(#[case] id: &str) {
        let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L2_MBP);
        let bid = BookOrder::new(OrderSide::Buy, Price::from("100"), Quantity::from(3), 1);
        book.add(bid, 0, 1, 1.into());
        let other = InstrumentId::from(id);
        let clear = OrderBookDelta::clear(other, 2, 2.into(), 2.into());
        let deltas = OrderBookDeltas::new(other, vec![clear]);
        let depth = OrderBookDepth::new(other, [], [], [], [], 0, 3, 3.into(), 3.into());

        assert!(book.py_apply_delta(&clear).is_err());
        assert!(book.py_apply_deltas(&deltas).is_err());
        assert!(book.py_apply_depth(&depth).is_err());
        assert_eq!(book.best_bid_price(), Some(bid.price));
        assert_eq!(book.best_bid_size(), Some(bid.size));
        assert_eq!(book.update_count, 1);
        assert_eq!(book.sequence, 1);
    }

    #[rstest]
    fn test_python_book_rejects_unspecified_order_side() {
        let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L2_MBP);
        let order = BookOrder::new(None, Price::from("100.00"), Quantity::from(1), 1);

        assert!(book.py_add(order, 0, 1, 1).is_err());
        assert!(book.py_update(order, 0, 2, 2).is_err());
        assert!(book.py_delete(order, 0, 3, 3).is_err());
        assert!(book.py_simulate_fills(&order).is_err());
        assert_eq!(book.update_count, 0);
    }
}
