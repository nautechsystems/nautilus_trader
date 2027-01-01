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

//! Order matching core shared by the `OrderMatchingEngine` and other components.
//!
//! Evaluates resting orders against a market-price snapshot and returns fill or
//! trigger actions without removing orders from the books.
//!
//! # Book Layout
//!
//! Each side has separate limit and stop books, keyed by price in a `BTreeMap`:
//!
//! - **Limit book**: keyed by limit price. Holds orders with a limit price and no
//!   trigger price, including converted `MARKET_TO_LIMIT` orders and triggered
//!   stop-limit orders whose trigger price has been cleared.
//! - **Stop book**: keyed by trigger price. Holds `STOP_*`, `*_IF_TOUCHED`, and
//!   `TRAILING_STOP_*` orders that require trigger checks.
//!
//! A per-side pending `SmallVec` holds orders with neither price, such as
//! `MARKET_TO_LIMIT` orders before conversion. These orders remain visible in
//! lookups and snapshots but are excluded from matching.
//!
//! # Ordering Invariant
//!
//! [`OrderMatchingCore::iterate`] processes bids before asks. On each side,
//! limits precede stops, with the following price order:
//!
//! - **Bid limits**: highest price first.
//! - **Ask limits**: lowest price first.
//! - **Bid stops**: lowest trigger first, following the crossing order as the
//!   ask rises through buy-stop levels.
//! - **Ask stops**: highest trigger first, following the crossing order as the
//!   bid falls through sell-stop levels.
//!
//! Each price level stores orders in a `SmallVec` in insertion order, preserving
//! time priority (FIFO at the same price). Traversing the `BTreeMap` forward or
//! backward supplies price order without a separate sort. Order snapshots use
//! the same book order and append pending orders after the stops on each side.
//!
//! # Modify Semantics
//!
//! The core has no in-place modify API. To change a resting order, call
//! [`OrderMatchingCore::delete_order`] followed by [`OrderMatchingCore::add_order`].
//! The order joins the back of its price level, even if the price is unchanged.
//! This models loss of queue position on price changes, but also loses position
//! for quantity-only changes. Preserving position for quantity-only changes
//! would require an in-place update API.
//!
//! # Snapshot Ordering Limitation
//!
//! [`OrderMatchingCore::iterate_bids`] and [`OrderMatchingCore::iterate_asks`]
//! emit all matchable limits before triggered stops on their side. This emission
//! order is deterministic, but it does not reconstruct the order in which prices
//! cross levels. A stop can trigger during a price move and then aggress against
//! the limit book; a snapshot alone cannot recover that sequence when both
//! limits and stops are matchable.
//!
//! Callers must not interpret the limits-then-stops sequence as price-path order,
//! particularly when a gap crosses several limit and stop levels on the same
//! side. The engine supplies the snapshot. Replaying crossings would require
//! additional price-path information, such as previous bid/ask values, and an
//! engine/core change to emit fills and triggers in crossing order.
//!
//! # Duplicate Inserts
//!
//! Each `client_order_id` must appear at most once across both sides.
//! [`OrderMatchingCore::add_order`] panics on duplicate IDs when debug assertions
//! are enabled. Without debug assertions, adding the same ID twice without an
//! intervening [`OrderMatchingCore::delete_order`] leaves duplicate entries that
//! can both match.
//!
//! # Performance
//!
//! Each price-level `SmallVec` stores up to four orders inline, covering the
//! common case of 1-3 orders without a per-bucket heap allocation. The bucket
//! spills to the heap when it exceeds that capacity.
//!
//! For L distinct price levels and B orders at a level, insertion requires an
//! O(log L) tree lookup and an amortized O(1) append. A bucket allocation can
//! move O(B) orders. Deletion requires an O(log L) tree lookup and an O(B) scan
//! and shift. Both L and B are expected to be small in typical use.
//!
//! An `AHashMap` maps each `ClientOrderId` to its side and optional book location.
//! [`OrderMatchingCore::order_exists`] uses only this index.
//! [`OrderMatchingCore::get_order`] and [`OrderMatchingCore::delete_order`] use
//! the index to locate the book, then perform a tree lookup and bucket scan.
//! Pending orders require only the per-side pending-bucket scan after the index
//! lookup. The index serves only point queries and is never iterated, so its
//! randomized hash seed does not affect ordering.

use std::collections::BTreeMap;

use ahash::AHashMap;
use nautilus_model::{
    enums::{OrderSide, OrderType, TriggerType},
    identifiers::{ClientOrderId, InstrumentId},
    orders::{Order, OrderError, PassiveOrderAny, StopOrderAny},
    types::Price,
};
use smallvec::SmallVec;

/// Inline capacity for orders at a single price level. Sized to cover the
/// typical 1-3 orders per level; above this the per-bucket `SmallVec` spills
/// to the heap.
const INLINE_ORDERS_PER_LEVEL: usize = 4;

type OrderBucket = SmallVec<[RestingOrder; INLINE_ORDERS_PER_LEVEL]>;

/// An action returned by [`OrderMatchingCore::iterate`] when an order matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchAction {
    FillLimit(ClientOrderId),
    TriggerStop(ClientOrderId),
}

/// A generic order matching core. See module docs for ordering, modify,
/// duplicate, and performance contracts.
#[derive(Clone, Debug)]
pub struct OrderMatchingCore {
    /// The instrument ID for the matching core.
    pub instrument_id: InstrumentId,
    /// The price increment for the matching core.
    pub price_increment: Price,
    /// The current bid price for the matching core.
    pub bid: Option<Price>,
    /// The current ask price for the matching core.
    pub ask: Option<Price>,
    /// The last price for the matching core.
    pub last: Option<Price>,
    /// The mark price for the matching core.
    pub mark: Option<Price>,
    fill_limit_inside_spread: bool,
    bid_limits: BTreeMap<Price, OrderBucket>,
    ask_limits: BTreeMap<Price, OrderBucket>,
    bid_stops: BTreeMap<Price, OrderBucket>,
    ask_stops: BTreeMap<Price, OrderBucket>,
    pending_bid: SmallVec<[RestingOrder; 2]>,
    pending_ask: SmallVec<[RestingOrder; 2]>,
    order_index: AHashMap<ClientOrderId, (OrderSide, Option<(BookKind, Price)>)>,
}

impl OrderMatchingCore {
    /// Creates a new [`OrderMatchingCore`] for the given instrument.
    #[must_use]
    pub fn new(instrument_id: InstrumentId, price_increment: Price) -> Self {
        Self {
            instrument_id,
            price_increment,
            bid: None,
            ask: None,
            last: None,
            mark: None,
            fill_limit_inside_spread: false,
            bid_limits: BTreeMap::new(),
            ask_limits: BTreeMap::new(),
            bid_stops: BTreeMap::new(),
            ask_stops: BTreeMap::new(),
            pending_bid: SmallVec::new(),
            pending_ask: SmallVec::new(),
            order_index: AHashMap::new(),
        }
    }

    /// Returns the price precision of the instrument's tick size.
    #[must_use]
    pub const fn price_precision(&self) -> u8 {
        self.price_increment.precision
    }

    /// Returns the order with the given `client_order_id`, searching both sides.
    #[must_use]
    pub fn get_order(&self, client_order_id: ClientOrderId) -> Option<&RestingOrder> {
        let (side, location) = self.order_index.get(&client_order_id).copied()?;
        let orders: &[RestingOrder] = if let Some((kind, price)) = location {
            self.book_for(side, kind).get(&price)?
        } else {
            self.pending_for(side)
        };

        orders.iter().find(|o| o.client_order_id == client_order_id)
    }

    /// Iterates the bid-side orders in price-time priority without
    /// allocating: limits best (highest) first, then stops nearest-trigger
    /// (lowest) first, then pending unkeyed orders. Borrowed view; for an
    /// owned snapshot use [`Self::get_orders_bid`].
    pub fn iter_bid_orders(&self) -> impl Iterator<Item = &RestingOrder> {
        self.bid_limits
            .values()
            .rev()
            .flatten()
            .chain(self.bid_stops.values().flatten())
            .chain(self.pending_bid.iter())
    }

    /// Iterates the ask-side orders in price-time priority without
    /// allocating: limits best (lowest) first, then stops nearest-trigger
    /// (highest) first, then pending unkeyed orders. Borrowed view; for an
    /// owned snapshot use [`Self::get_orders_ask`].
    pub fn iter_ask_orders(&self) -> impl Iterator<Item = &RestingOrder> {
        self.ask_limits
            .values()
            .flatten()
            .chain(self.ask_stops.values().rev().flatten())
            .chain(self.pending_ask.iter())
    }

    /// Iterates all orders without allocating, bids (best first) then asks
    /// (best first). Borrowed view; for an owned snapshot use
    /// [`Self::get_orders`].
    pub fn iter_orders(&self) -> impl Iterator<Item = &RestingOrder> {
        self.iter_bid_orders().chain(self.iter_ask_orders())
    }

    /// Returns the bid-side orders in price-time priority: limits best
    /// (highest) first, then stops nearest-trigger (lowest) first, then
    /// pending unkeyed orders. Allocates an owned snapshot; for borrowed
    /// iteration use [`Self::iter_bid_orders`].
    #[must_use]
    pub fn get_orders_bid(&self) -> Vec<RestingOrder> {
        self.iter_bid_orders().copied().collect()
    }

    /// Returns the ask-side orders in price-time priority: limits best
    /// (lowest) first, then stops nearest-trigger (highest) first, then
    /// pending unkeyed orders. Allocates an owned snapshot; for borrowed
    /// iteration use [`Self::iter_ask_orders`].
    #[must_use]
    pub fn get_orders_ask(&self) -> Vec<RestingOrder> {
        self.iter_ask_orders().copied().collect()
    }

    /// Returns all orders, bids (best first) then asks (best first).
    /// Allocates an owned snapshot; for borrowed iteration use
    /// [`Self::iter_orders`].
    #[must_use]
    pub fn get_orders(&self) -> Vec<RestingOrder> {
        self.iter_orders().copied().collect()
    }

    /// Returns whether an order with `client_order_id` is present on either side.
    #[must_use]
    pub fn order_exists(&self, client_order_id: ClientOrderId) -> bool {
        self.order_index.contains_key(&client_order_id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        // Duplicate inserts can leave matchable orders outside the ID index
        self.bid_limits.is_empty()
            && self.ask_limits.is_empty()
            && self.bid_stops.is_empty()
            && self.ask_stops.is_empty()
            && self.pending_bid.is_empty()
            && self.pending_ask.is_empty()
    }

    /// Sets the last traded price.
    pub const fn set_last_raw(&mut self, last: Price) {
        self.last = Some(last);
    }

    /// Sets the best bid price.
    pub const fn set_bid_raw(&mut self, bid: Price) {
        self.bid = Some(bid);
    }

    /// Sets the best ask price.
    pub const fn set_ask_raw(&mut self, ask: Price) {
        self.ask = Some(ask);
    }

    /// Updates the price increment (tick size) for the matching core.
    pub const fn update_price_increment(&mut self, price_increment: Price) {
        self.price_increment = price_increment;
    }

    /// Clears all orders and resets bid, ask, last, and mark prices to uninitialized.
    pub fn reset(&mut self) {
        self.bid = None;
        self.ask = None;
        self.last = None;
        self.mark = None;
        self.bid_limits.clear();
        self.ask_limits.clear();
        self.bid_stops.clear();
        self.ask_stops.clear();
        self.pending_bid.clear();
        self.pending_ask.clear();
        self.order_index.clear();
    }

    /// Adds an order to the matching core.
    ///
    /// # Invariant
    ///
    /// Each `client_order_id` must appear at most once across all books.
    /// To re-add an order under the same ID (e.g. a price-changing modify),
    /// call [`Self::delete_order`] first. Inserting duplicates puts two entries
    /// in the bucket and the order will match twice.
    ///
    /// Routing:
    /// - `is_stop()` orders go to the side's stop book, keyed by trigger price.
    /// - Orders with only a limit price go to the side's limit book, keyed by limit price.
    /// - Orders with neither price (e.g. `MARKET_TO_LIMIT` before conversion)
    ///   go to the per-side pending bucket. They remain visible to `get_order`
    ///   / `order_exists` but `iterate_*` skips them.
    ///
    /// # Panics
    ///
    /// Panics if the invariant is violated and debug assertions are enabled.
    pub fn add_order(&mut self, order: RestingOrder) {
        debug_assert!(
            !self.order_exists(order.client_order_id),
            "duplicate add_order for {}; caller must delete before re-adding",
            order.client_order_id,
        );

        let side = order.order_side;
        let client_order_id = order.client_order_id;
        let location = Self::locate(&order);

        if let Some((kind, price)) = location {
            let book = self.book_for_mut(side, kind);
            book.entry(price).or_default().push(order);
        } else {
            self.pending_for_mut(side).push(order);
        }
        self.order_index.insert(client_order_id, (side, location));
    }

    /// Deletes an order from the matching core by client order ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not present.
    ///
    /// # Panics
    ///
    /// Panics if the index points at a bucket that is missing or no longer
    /// contains the expected order, indicating internal index corruption.
    pub fn delete_order(&mut self, client_order_id: ClientOrderId) -> Result<(), OrderError> {
        let Some((side, location)) = self.order_index.remove(&client_order_id) else {
            return Err(OrderError::NotFound(client_order_id));
        };

        if let Some((kind, price)) = location {
            let book = self.book_for_mut(side, kind);
            let bucket = book
                .get_mut(&price)
                .expect("order_index points to existing bucket");
            let pos = bucket
                .iter()
                .position(|o| o.client_order_id == client_order_id)
                .expect("order_index points to existing slot");

            bucket.remove(pos);
            if bucket.is_empty() {
                book.remove(&price);
            }
        } else {
            let pending = self.pending_for_mut(side);
            let pos = pending
                .iter()
                .position(|o| o.client_order_id == client_order_id)
                .expect("order_index points to existing pending slot");
            pending.remove(pos);
        }
        Ok(())
    }

    /// Matches all bid then ask orders against the current market and returns
    /// the resulting actions in price-time priority.
    pub fn iterate(&self) -> Vec<MatchAction> {
        let mut actions = self.iterate_bids();
        actions.extend(self.iterate_asks());
        actions
    }

    /// Matches bid-side orders: limits best (highest) first, then stops
    /// nearest-trigger (lowest) first. FIFO within each price level.
    pub fn iterate_bids(&self) -> Vec<MatchAction> {
        let limits = self
            .bid_limits
            .iter()
            .rev()
            .take_while(|(price, _)| self.is_limit_fillable(OrderSide::Buy, **price))
            .flat_map(|(_, bucket)| bucket)
            .map(|order| MatchAction::FillLimit(order.client_order_id));

        let stops = self
            .bid_stops
            .values()
            .flatten()
            .filter_map(|order| self.match_stop_order(order));

        limits.chain(stops).collect()
    }

    /// Matches ask-side orders: limits best (lowest) first, then stops
    /// nearest-trigger (highest) first. FIFO within each price level.
    pub fn iterate_asks(&self) -> Vec<MatchAction> {
        let limits = self
            .ask_limits
            .iter()
            .take_while(|(price, _)| self.is_limit_fillable(OrderSide::Sell, **price))
            .flat_map(|(_, bucket)| bucket)
            .map(|order| MatchAction::FillLimit(order.client_order_id));

        let stops = self
            .ask_stops
            .values()
            .rev()
            .flatten()
            .filter_map(|order| self.match_stop_order(order));

        limits.chain(stops).collect()
    }

    /// Returns a [`MatchAction`] if the order matches the current market,
    /// or `None` if it does not (or has neither trigger nor limit price).
    pub fn match_order(&self, order: &RestingOrder) -> Option<MatchAction> {
        if order.is_stop() {
            self.match_stop_order(order)
        } else if order.is_limit() {
            self.match_limit_order(order)
        } else {
            None
        }
    }

    /// Returns whether a limit order at `price` would cross the opposite side
    /// (BUY: `ask <= price`, SELL: `bid >= price`).
    #[must_use]
    pub fn is_limit_matched(&self, side: OrderSide, price: Price) -> bool {
        match side {
            OrderSide::Buy => self.ask.is_some_and(|a| a <= price),
            OrderSide::Sell => self.bid.is_some_and(|b| b >= price),
        }
    }

    /// Returns whether a stop trigger at `price` has been reached
    /// (BUY: `ask >= price`, SELL: `bid <= price`).
    #[must_use]
    pub fn is_stop_matched(&self, side: OrderSide, price: Price) -> bool {
        self.is_stop_matched_with_trigger_type(side, price, TriggerType::BidAsk)
    }

    #[must_use]
    pub(crate) fn is_stop_matched_with_trigger_type(
        &self,
        side: OrderSide,
        price: Price,
        trigger_type: TriggerType,
    ) -> bool {
        self.market_price_for_trigger(side, trigger_type)
            .is_some_and(|market_price| match side {
                OrderSide::Buy => market_price >= price,
                OrderSide::Sell => market_price <= price,
            })
    }

    /// Returns whether a touch trigger at `trigger_price` has been reached
    /// (BUY: `ask <= trigger_price`, SELL: `bid >= trigger_price`).
    #[must_use]
    pub fn is_touch_triggered(&self, side: OrderSide, trigger_price: Price) -> bool {
        self.is_touch_triggered_with_trigger_type(side, trigger_price, TriggerType::BidAsk)
    }

    #[must_use]
    pub(crate) fn is_touch_triggered_with_trigger_type(
        &self,
        side: OrderSide,
        trigger_price: Price,
        trigger_type: TriggerType,
    ) -> bool {
        self.market_price_for_trigger(side, trigger_type)
            .is_some_and(|market_price| match side {
                OrderSide::Buy => market_price <= trigger_price,
                OrderSide::Sell => market_price >= trigger_price,
            })
    }

    /// Toggles whether limit orders fill at-or-inside the spread (vs only on cross).
    pub fn set_fill_limit_inside_spread(&mut self, value: bool) {
        self.fill_limit_inside_spread = value;
    }

    /// Returns whether a limit order is fillable at the given price.
    ///
    /// Checks `is_limit_matched` first (crosses the spread). When
    /// `fill_limit_inside_spread` is set, also checks at-or-inside spread
    /// (BUY >= bid, SELL <= ask), requiring both sides initialized.
    #[must_use]
    pub fn is_limit_fillable(&self, side: OrderSide, price: Price) -> bool {
        // Limit traversal relies on fillability being monotonic in price
        if self.is_limit_matched(side, price) {
            return true;
        }

        if !self.fill_limit_inside_spread {
            return false;
        }

        let (Some(bid), Some(ask)) = (self.bid, self.ask) else {
            return false;
        };

        match side {
            OrderSide::Buy => price >= bid,
            OrderSide::Sell => price <= ask,
        }
    }

    fn book_for(&self, side: OrderSide, kind: BookKind) -> &BTreeMap<Price, OrderBucket> {
        match (side, kind) {
            (OrderSide::Buy, BookKind::Limit) => &self.bid_limits,
            (OrderSide::Buy, BookKind::Stop) => &self.bid_stops,
            (OrderSide::Sell, BookKind::Limit) => &self.ask_limits,
            (OrderSide::Sell, BookKind::Stop) => &self.ask_stops,
        }
    }

    fn book_for_mut(
        &mut self,
        side: OrderSide,
        kind: BookKind,
    ) -> &mut BTreeMap<Price, OrderBucket> {
        match (side, kind) {
            (OrderSide::Buy, BookKind::Limit) => &mut self.bid_limits,
            (OrderSide::Buy, BookKind::Stop) => &mut self.bid_stops,
            (OrderSide::Sell, BookKind::Limit) => &mut self.ask_limits,
            (OrderSide::Sell, BookKind::Stop) => &mut self.ask_stops,
        }
    }

    fn pending_for(&self, side: OrderSide) -> &[RestingOrder] {
        match side {
            OrderSide::Buy => &self.pending_bid,
            OrderSide::Sell => &self.pending_ask,
        }
    }

    fn pending_for_mut(&mut self, side: OrderSide) -> &mut SmallVec<[RestingOrder; 2]> {
        match side {
            OrderSide::Buy => &mut self.pending_bid,
            OrderSide::Sell => &mut self.pending_ask,
        }
    }

    fn locate(order: &RestingOrder) -> Option<(BookKind, Price)> {
        if let Some(price) = order.trigger_price {
            Some((BookKind::Stop, price))
        } else {
            order.limit_price.map(|price| (BookKind::Limit, price))
        }
    }

    fn match_limit_order(&self, order: &RestingOrder) -> Option<MatchAction> {
        self.is_limit_fillable(order.order_side, order.limit_price?)
            .then_some(MatchAction::FillLimit(order.client_order_id))
    }

    fn match_stop_order(&self, order: &RestingOrder) -> Option<MatchAction> {
        if !order.is_activated {
            return None;
        }

        let trigger_price = order.trigger_price?;
        let trigger_type = order.trigger_type.unwrap_or(TriggerType::Default);

        let is_triggered = match order.order_type {
            OrderType::MarketIfTouched | OrderType::LimitIfTouched => self
                .is_touch_triggered_with_trigger_type(
                    order.order_side,
                    trigger_price,
                    trigger_type,
                ),
            _ => self.is_stop_matched_with_trigger_type(
                order.order_side,
                trigger_price,
                trigger_type,
            ),
        };

        is_triggered.then_some(MatchAction::TriggerStop(order.client_order_id))
    }

    fn market_price_for_trigger(
        &self,
        side: OrderSide,
        trigger_type: TriggerType,
    ) -> Option<Price> {
        let quote_price = match side {
            OrderSide::Buy => self.ask,
            OrderSide::Sell => self.bid,
        };

        match trigger_type {
            TriggerType::LastPrice => self.last,
            TriggerType::MarkPrice => self.mark,
            TriggerType::LastOrBidAsk => self.last.or(quote_price),
            _ => quote_price,
        }
    }
}

/// Lightweight order information for matching/trigger checking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestingOrder {
    pub client_order_id: ClientOrderId,
    pub order_side: OrderSide,
    pub order_type: OrderType,
    pub trigger_type: Option<TriggerType>,
    pub trigger_price: Option<Price>,
    pub limit_price: Option<Price>,
    pub is_activated: bool,
}

impl RestingOrder {
    /// Creates a new [`RestingOrder`] instance.
    ///
    /// `MARKET_TO_LIMIT` orders may legitimately be constructed with both
    /// `trigger_price` and `limit_price` set to `None` until they convert to
    /// a limit at execution time; [`OrderMatchingCore::match_order`] returns
    /// `None` for such orders.
    #[must_use]
    pub const fn new(
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        trigger_price: Option<Price>,
        limit_price: Option<Price>,
        is_activated: bool,
    ) -> Self {
        Self::new_with_trigger_type(
            client_order_id,
            order_side,
            order_type,
            match trigger_price {
                Some(_) => Some(TriggerType::Default),
                None => None,
            },
            trigger_price,
            limit_price,
            is_activated,
        )
    }

    #[must_use]
    pub(crate) const fn new_with_trigger_type(
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        trigger_type: Option<TriggerType>,
        trigger_price: Option<Price>,
        limit_price: Option<Price>,
        is_activated: bool,
    ) -> Self {
        Self {
            client_order_id,
            order_side,
            order_type,
            trigger_type,
            trigger_price,
            limit_price,
            is_activated,
        }
    }

    /// Returns whether a trigger price is set.
    #[must_use]
    pub const fn is_stop(&self) -> bool {
        self.trigger_price.is_some()
    }

    /// Returns whether a limit price is set without a trigger price.
    #[must_use]
    pub const fn is_limit(&self) -> bool {
        self.limit_price.is_some() && self.trigger_price.is_none()
    }
}

impl From<&PassiveOrderAny> for RestingOrder {
    fn from(order: &PassiveOrderAny) -> Self {
        match order {
            PassiveOrderAny::Limit(limit) => Self {
                client_order_id: limit.client_order_id(),
                order_side: limit.order_side(),
                order_type: limit.order_type(),
                trigger_type: None,
                trigger_price: None,
                limit_price: Some(limit.limit_px()),
                is_activated: true,
            },
            PassiveOrderAny::Stop(stop) => {
                let trigger_price = stop.stop_px();

                let limit_price = match stop {
                    StopOrderAny::LimitIfTouched(o) => Some(o.price),
                    StopOrderAny::StopLimit(o) => Some(o.price),
                    // A trailing stop limit awaiting its first trigger price must not rest as a plain limit
                    StopOrderAny::TrailingStopLimit(o)
                        if !o.is_triggered && trigger_price.is_none() =>
                    {
                        None
                    }
                    StopOrderAny::TrailingStopLimit(o) => o.price,
                    StopOrderAny::MarketIfTouched(_)
                    | StopOrderAny::StopMarket(_)
                    | StopOrderAny::TrailingStopMarket(_) => None,
                };
                let is_activated = match stop {
                    StopOrderAny::TrailingStopMarket(o) => o.is_activated,
                    StopOrderAny::TrailingStopLimit(o) => o.is_activated,
                    _ => true,
                };
                Self {
                    client_order_id: stop.client_order_id(),
                    order_side: stop.order_side(),
                    order_type: stop.order_type(),
                    trigger_type: Some(stop.trigger_type().unwrap_or(TriggerType::Default)),
                    trigger_price,
                    limit_price,
                    is_activated,
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BookKind {
    Limit,
    Stop,
}

#[cfg(test)]
#[path = "../tests/common/matching.rs"]
mod fixtures;

#[cfg(test)]
mod tests {
    use nautilus_model::{
        enums::{OrderSide, OrderType, TrailingOffsetType, TriggerType},
        orders::{OrderAny, OrderTestBuilder},
        types::Quantity,
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::{fixtures::*, *};

    #[rstest]
    #[case::bid_limit(limit_order(OrderSide::Buy, "100.00", "BID"))]
    #[case::ask_limit(limit_order(OrderSide::Sell, "102.00", "ASK"))]
    #[case::bid_stop(stop_order(OrderSide::Buy, "104.00", "BID-STOP"))]
    #[case::ask_stop(stop_order(OrderSide::Sell, "98.00", "ASK-STOP"))]
    #[case::pending_bid(pending_order(OrderSide::Buy, "PENDING-BID"))]
    #[case::pending_ask(pending_order(OrderSide::Sell, "PENDING-ASK"))]
    fn test_is_empty_tracks_each_order_bucket(#[case] order: RestingOrder) {
        let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
        core.add_order(order);
        assert!(!core.is_empty());

        core.delete_order(order.client_order_id).unwrap();
        assert!(core.is_empty());
    }

    #[rstest]
    #[case::last_price_below_trigger(Some(Price::from("99.00")), TriggerType::LastPrice, false)]
    #[case::last_price_at_trigger(Some(Price::from("100.00")), TriggerType::LastPrice, true)]
    #[case::last_price_unavailable(None, TriggerType::LastPrice, false)]
    #[case::last_or_bid_ask_prefers_last(
        Some(Price::from("99.00")),
        TriggerType::LastOrBidAsk,
        false
    )]
    #[case::last_or_bid_ask_falls_back_to_quote(None, TriggerType::LastOrBidAsk, true)]
    #[case::bid_ask_uses_quote(Some(Price::from("99.00")), TriggerType::BidAsk, true)]
    fn test_is_stop_matched_uses_trigger_type(
        #[case] last: Option<Price>,
        #[case] trigger_type: TriggerType,
        #[case] expected: bool,
    ) {
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
        matching_core.ask = Some(Price::from("101.00"));
        matching_core.last = last;

        let result = matching_core.is_stop_matched_with_trigger_type(
            OrderSide::Buy,
            Price::from("100.00"),
            trigger_type,
        );

        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::missing(None, false)]
    #[case::safe(Some(Price::from("100.00")), false)]
    #[case::crossed(Some(Price::from("110.00")), true)]
    fn test_mark_price_trigger_ignores_quote_and_last(
        #[case] mark: Option<Price>,
        #[case] expected: bool,
    ) {
        let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
        core.bid = Some(Price::from("120.00"));
        core.ask = Some(Price::from("121.00"));
        core.last = Some(Price::from("122.00"));
        core.mark = mark;
        assert_eq!(
            core.is_stop_matched_with_trigger_type(
                OrderSide::Buy,
                Price::from("105.00"),
                TriggerType::MarkPrice
            ),
            expected
        );
        core.reset();
        assert_eq!(core.mark, None);
    }

    #[rstest]
    fn test_resting_order_from_activated_trailing_stop_limit_without_trigger_stays_inert() {
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let mut order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(instrument_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from(10))
            .activation_price(Price::from("105.00"))
            .price(Price::from("101.00"))
            .trigger_type(TriggerType::Default)
            .limit_offset(dec!(1))
            .trailing_offset(dec!(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        if let OrderAny::TrailingStopLimit(inner) = &mut order {
            inner.set_activated();
            inner.trigger_price = None;
        }

        let passive = PassiveOrderAny::try_from(order.clone()).unwrap();
        let resting = RestingOrder::from(&passive);
        assert_eq!(resting.trigger_price, None);
        assert_eq!(resting.limit_price, None);
        assert!(!resting.is_limit());

        let mut core = create_matching_core(instrument_id, Price::from("0.01"));
        core.bid = Some(Price::from("106.00"));
        core.add_order(resting);
        assert_eq!(core.match_order(&resting), None);

        if let OrderAny::TrailingStopLimit(inner) = &mut order {
            inner.trigger_price = Some(Price::from("102.00"));
        }

        let passive_with_trigger = PassiveOrderAny::try_from(order).unwrap();
        let resting_with_trigger = RestingOrder::from(&passive_with_trigger);
        assert_eq!(
            resting_with_trigger.trigger_price,
            Some(Price::from("102.00"))
        );
        assert_eq!(
            resting_with_trigger.limit_price,
            Some(Price::from("101.00"))
        );
        assert!(!resting_with_trigger.is_limit());
        assert_eq!(core.match_order(&resting_with_trigger), None);

        core.bid = Some(Price::from("102.00"));
        assert_eq!(
            core.match_order(&resting_with_trigger),
            Some(MatchAction::TriggerStop(
                resting_with_trigger.client_order_id
            ))
        );
    }
}
