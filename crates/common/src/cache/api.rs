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

//! User-facing read API over the platform cache.

use std::{
    cell::{Ref, RefCell},
    fmt::{Debug, Display},
};

use ahash::AHashSet;
use bytes::Bytes;
#[cfg(feature = "defi")]
use nautilus_model::defi::{Pool, PoolProfiler};
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, BarType, CustomData, DataType, FundingRateUpdate, GreeksData, IndexPriceUpdate,
        InstrumentClose, InstrumentStatus, MarkPriceUpdate, QuoteTick, TradeTick,
        option_chain::OptionGreeks,
    },
    enums::{AggregationSource, InstrumentClass, OmsType, OrderSide, PositionSide, PriceType},
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, Venue, VenueOrderId,
    },
    instruments::{InstrumentAny, SyntheticInstrument},
    orderbook::{OrderBook, own::OwnOrderBook},
    orders::{OrderAny, OrderList},
    position::Position,
    types::{Currency, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::{
    Cache,
    error::{
        AccountLookupError, CurrencyLookupError, InstrumentLookupError, OrderBookLookupError,
        OrderListLookupError, OrderLookupError, OwnOrderBookLookupError, PositionLookupError,
        SyntheticInstrumentLookupError,
    },
};
use crate::component::ComponentAccessError;

/// User-facing cache API.
///
/// Calls read from a borrowed [`Cache`] or delegate to a backend implementation. Method-level
/// borrow-conflict panics and errors apply to native [`Cache`] backing; backend-backed instances
/// delegate directly and propagate any errors or panics from the backend.
///
/// Point reads return owned snapshots where possible, so actor code does not retain a `Ref` into
/// the live [`Cache`]. Plural collection reads return owned snapshots of all matching values and
/// are intentionally named as bulk reads. Prefer the count, ID, or `has_*` methods in hot paths
/// when a full snapshot is not needed.
#[derive(Debug)]
pub struct CacheApi<'a> {
    cache: CacheApiBacking<'a>,
}

impl<'a> CacheApi<'a> {
    pub(crate) const fn new(cache: &'a RefCell<Cache>) -> Self {
        Self {
            cache: CacheApiBacking::Native(cache),
        }
    }

    /// Creates a cache API that delegates each query to `backend` instead of a native [`Cache`].
    #[doc(hidden)]
    #[must_use]
    pub const fn from_backend(backend: &'a (dyn CacheApiBackend + 'a)) -> Self {
        Self {
            cache: CacheApiBacking::Backend(backend),
        }
    }

    /// Returns the unrealized PnL for the `position` using cached market data.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn calculate_unrealized_pnl(&self, position: &Position) -> Option<Money> {
        self.read(
            |cache| cache.calculate_unrealized_pnl(position),
            |backend| backend.calculate_unrealized_pnl(position),
        )
    }

    /// Returns the OMS type for the `position_id` (if known).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn oms_type(&self, position_id: &PositionId) -> Option<OmsType> {
        self.read(
            |cache| cache.oms_type(position_id),
            |backend| backend.oms_type(position_id),
        )
    }

    /// Returns serialized position snapshot frames for the `position_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_snapshot_bytes(&self, position_id: &PositionId) -> Option<Vec<Vec<u8>>> {
        self.read(
            |cache| cache.position_snapshot_bytes(position_id),
            |backend| backend.position_snapshot_bytes(position_id),
        )
    }

    /// Returns the number of stored position snapshots for the `position_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_snapshot_count(&self, position_id: &PositionId) -> usize {
        self.read(
            |cache| cache.position_snapshot_count(position_id),
            |backend| backend.position_snapshot_count(position_id),
        )
    }

    /// Returns position snapshots matching the optional filters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_snapshots(
        &self,
        position_id: Option<&PositionId>,
        account_id: Option<&AccountId>,
    ) -> Vec<Position> {
        self.read(
            |cache| cache.position_snapshots(position_id, account_id),
            |backend| backend.position_snapshots(position_id, account_id),
        )
    }

    /// Returns position snapshots for `position_id` starting from `skip`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_snapshots_from(&self, position_id: &PositionId, skip: usize) -> Vec<Position> {
        self.read(
            |cache| cache.position_snapshots_from(position_id, skip),
            |backend| backend.position_snapshots_from(position_id, skip),
        )
    }

    /// Returns position snapshot IDs for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_snapshot_ids(&self, instrument_id: &InstrumentId) -> AHashSet<PositionId> {
        self.read(
            |cache| cache.position_snapshot_ids(instrument_id),
            |backend| backend.position_snapshot_ids(instrument_id),
        )
    }

    /// Returns the client order IDs of all orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_order_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.read(
            |cache| cache.client_order_ids(venue, instrument_id, strategy_id, account_id),
            |backend| backend.client_order_ids(venue, instrument_id, strategy_id, account_id),
        )
    }

    /// Returns the client order IDs of all open orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_order_ids_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.read(
            |cache| cache.client_order_ids_open(venue, instrument_id, strategy_id, account_id),
            |backend| backend.client_order_ids_open(venue, instrument_id, strategy_id, account_id),
        )
    }

    /// Returns the client order IDs of all closed orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_order_ids_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.read(
            |cache| cache.client_order_ids_closed(venue, instrument_id, strategy_id, account_id),
            |backend| {
                backend.client_order_ids_closed(venue, instrument_id, strategy_id, account_id)
            },
        )
    }

    /// Returns the client order IDs of all locally active orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_order_ids_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.read(
            |cache| {
                cache.client_order_ids_active_local(venue, instrument_id, strategy_id, account_id)
            },
            |backend| {
                backend.client_order_ids_active_local(venue, instrument_id, strategy_id, account_id)
            },
        )
    }

    /// Returns the client order IDs of all emulated orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_order_ids_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.read(
            |cache| cache.client_order_ids_emulated(venue, instrument_id, strategy_id, account_id),
            |backend| {
                backend.client_order_ids_emulated(venue, instrument_id, strategy_id, account_id)
            },
        )
    }

    /// Returns the client order IDs of all in-flight orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_order_ids_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.read(
            |cache| cache.client_order_ids_inflight(venue, instrument_id, strategy_id, account_id),
            |backend| {
                backend.client_order_ids_inflight(venue, instrument_id, strategy_id, account_id)
            },
        )
    }

    /// Returns the position IDs of all positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId> {
        self.read(
            |cache| cache.position_ids(venue, instrument_id, strategy_id, account_id),
            |backend| backend.position_ids(venue, instrument_id, strategy_id, account_id),
        )
    }

    /// Returns the position IDs of all open positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_open_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId> {
        self.read(
            |cache| cache.position_open_ids(venue, instrument_id, strategy_id, account_id),
            |backend| backend.position_open_ids(venue, instrument_id, strategy_id, account_id),
        )
    }

    /// Returns the position IDs of all closed positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_closed_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId> {
        self.read(
            |cache| cache.position_closed_ids(venue, instrument_id, strategy_id, account_id),
            |backend| backend.position_closed_ids(venue, instrument_id, strategy_id, account_id),
        )
    }

    /// Returns the strategy IDs in the cache.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn strategy_ids(&self) -> AHashSet<StrategyId> {
        self.read(Cache::strategy_ids, CacheApiBackend::strategy_ids)
    }

    /// Returns the execution algorithm IDs in the cache.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn exec_algorithm_ids(&self) -> AHashSet<ExecAlgorithmId> {
        self.read(
            Cache::exec_algorithm_ids,
            CacheApiBackend::exec_algorithm_ids,
        )
    }

    /// Returns an owned copy of the order for the `client_order_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn order(&self, client_order_id: &ClientOrderId) -> Option<OrderAny> {
        self.read(
            |cache| cache.order_owned(client_order_id),
            |backend| backend.order(client_order_id),
        )
    }

    /// Returns an owned copy of the order for the `client_order_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The order is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_order(&self, client_order_id: &ClientOrderId) -> Result<OrderAny, OrderLookupError> {
        self.try_read(
            "try_order",
            |cache| cache.try_order_owned(client_order_id),
            |backend| backend.try_order(client_order_id),
        )
    }

    /// Returns owned copies of the orders for `client_order_ids`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_for_ids(
        &self,
        client_order_ids: &[ClientOrderId],
        context: &dyn Display,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| cache.orders_for_ids(client_order_ids, context),
            |backend| backend.orders_for_ids(client_order_ids, context),
        )
    }

    /// Returns the client order ID for the `venue_order_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_order_id(&self, venue_order_id: &VenueOrderId) -> Option<ClientOrderId> {
        self.read(
            |cache| cache.client_order_id(venue_order_id).copied(),
            |backend| backend.client_order_id(venue_order_id),
        )
    }

    /// Returns the venue order ID for the `client_order_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn venue_order_id(&self, client_order_id: &ClientOrderId) -> Option<VenueOrderId> {
        self.read(
            |cache| cache.venue_order_id(client_order_id).copied(),
            |backend| backend.venue_order_id(client_order_id),
        )
    }

    /// Returns the client ID indexed for the `client_order_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn client_id(&self, client_order_id: &ClientOrderId) -> Option<ClientId> {
        self.read(
            |cache| cache.client_id(client_order_id).copied(),
            |backend| backend.client_id(client_order_id),
        )
    }

    /// Returns owned copies of all orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| backend.orders(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns owned copies of all open orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_open_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| backend.orders_open(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns owned copies of all closed orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_closed_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| backend.orders_closed(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns owned copies of all locally active orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_active_local_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| {
                backend.orders_active_local(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns owned copies of all emulated orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_emulated_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| backend.orders_emulated(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns owned copies of all in-flight orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_inflight_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| backend.orders_inflight(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns owned copies of all orders for the `position_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_for_position(&self, position_id: &PositionId) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_for_position(position_id)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| backend.orders_for_position(position_id),
        )
    }

    /// Returns whether an order with the `client_order_id` exists.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn order_exists(&self, client_order_id: &ClientOrderId) -> bool {
        self.read(
            |cache| cache.order_exists(client_order_id),
            |backend| backend.order_exists(client_order_id),
        )
    }

    /// Returns whether an order with the `client_order_id` is open.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_order_open(&self, client_order_id: &ClientOrderId) -> bool {
        self.read(
            |cache| cache.is_order_open(client_order_id),
            |backend| backend.is_order_open(client_order_id),
        )
    }

    /// Returns whether an order with the `client_order_id` is closed.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_order_closed(&self, client_order_id: &ClientOrderId) -> bool {
        self.read(
            |cache| cache.is_order_closed(client_order_id),
            |backend| backend.is_order_closed(client_order_id),
        )
    }

    /// Returns whether an order with the `client_order_id` is locally active.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_order_active_local(&self, client_order_id: &ClientOrderId) -> bool {
        self.read(
            |cache| cache.is_order_active_local(client_order_id),
            |backend| backend.is_order_active_local(client_order_id),
        )
    }

    /// Returns whether an order with the `client_order_id` is emulated.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_order_emulated(&self, client_order_id: &ClientOrderId) -> bool {
        self.read(
            |cache| cache.is_order_emulated(client_order_id),
            |backend| backend.is_order_emulated(client_order_id),
        )
    }

    /// Returns whether an order with the `client_order_id` is in-flight.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_order_inflight(&self, client_order_id: &ClientOrderId) -> bool {
        self.read(
            |cache| cache.is_order_inflight(client_order_id),
            |backend| backend.is_order_inflight(client_order_id),
        )
    }

    /// Returns whether an order with the `client_order_id` is `PENDING_CANCEL` locally.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_order_pending_cancel_local(&self, client_order_id: &ClientOrderId) -> bool {
        self.read(
            |cache| cache.is_order_pending_cancel_local(client_order_id),
            |backend| backend.is_order_pending_cancel_local(client_order_id),
        )
    }

    /// Returns the count of all open orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_open_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.read(
            |cache| cache.orders_open_count(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.orders_open_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns the count of all closed orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_closed_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.read(
            |cache| cache.orders_closed_count(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.orders_closed_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns the count of all locally active orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_active_local_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.read(
            |cache| {
                cache.orders_active_local_count(venue, instrument_id, strategy_id, account_id, side)
            },
            |backend| {
                backend.orders_active_local_count(
                    venue,
                    instrument_id,
                    strategy_id,
                    account_id,
                    side,
                )
            },
        )
    }

    /// Returns the count of all emulated orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_emulated_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.read(
            |cache| {
                cache.orders_emulated_count(venue, instrument_id, strategy_id, account_id, side)
            },
            |backend| {
                backend.orders_emulated_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns the count of all in-flight orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_inflight_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.read(
            |cache| {
                cache.orders_inflight_count(venue, instrument_id, strategy_id, account_id, side)
            },
            |backend| {
                backend.orders_inflight_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns the count of all orders matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_total_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.read(
            |cache| cache.orders_total_count(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.orders_total_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any open order matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_orders_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_orders_open(venue, instrument_id, strategy_id, account_id, side),
            |backend| backend.has_orders_open(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns whether any closed order matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_orders_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_orders_closed(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.has_orders_closed(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any locally active order matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_orders_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.read(
            |cache| {
                cache.has_orders_active_local(venue, instrument_id, strategy_id, account_id, side)
            },
            |backend| {
                backend.has_orders_active_local(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any emulated order matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_orders_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_orders_emulated(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.has_orders_emulated(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any in-flight order matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_orders_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_orders_inflight(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.has_orders_inflight(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any order matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_orders(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_orders(venue, instrument_id, strategy_id, account_id, side),
            |backend| backend.has_orders(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns an owned copy of the order list for the `order_list_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn order_list(&self, order_list_id: &OrderListId) -> Option<OrderList> {
        self.read(
            |cache| cache.order_list(order_list_id).cloned(),
            |backend| backend.order_list(order_list_id),
        )
    }

    /// Returns an owned copy of the order list for the `order_list_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The order list is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_order_list(
        &self,
        order_list_id: &OrderListId,
    ) -> Result<OrderList, OrderListLookupError> {
        self.try_read(
            "try_order_list",
            |cache| cache.try_order_list(order_list_id).cloned(),
            |backend| backend.try_order_list(order_list_id),
        )
    }

    /// Returns owned copies of all order lists matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn order_lists(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Vec<OrderList> {
        self.read(
            |cache| {
                cache
                    .order_lists(venue, instrument_id, strategy_id, account_id)
                    .into_iter()
                    .cloned()
                    .collect()
            },
            |backend| backend.order_lists(venue, instrument_id, strategy_id, account_id),
        )
    }

    /// Returns whether an order list with the `order_list_id` exists.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn order_list_exists(&self, order_list_id: &OrderListId) -> bool {
        self.read(
            |cache| cache.order_list_exists(order_list_id),
            |backend| backend.order_list_exists(order_list_id),
        )
    }

    /// Returns owned copies of all orders associated with the `exec_algorithm_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_for_exec_algorithm(
        &self,
        exec_algorithm_id: &ExecAlgorithmId,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_for_exec_algorithm(
                        exec_algorithm_id,
                        venue,
                        instrument_id,
                        strategy_id,
                        account_id,
                        side,
                    )
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| {
                backend.orders_for_exec_algorithm(
                    exec_algorithm_id,
                    venue,
                    instrument_id,
                    strategy_id,
                    account_id,
                    side,
                )
            },
        )
    }

    /// Returns owned copies of all orders with the `exec_spawn_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn orders_for_exec_spawn(&self, exec_spawn_id: &ClientOrderId) -> Vec<OrderAny> {
        self.read(
            |cache| {
                cache
                    .orders_for_exec_spawn(exec_spawn_id)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect()
            },
            |backend| backend.orders_for_exec_spawn(exec_spawn_id),
        )
    }

    /// Returns the total order quantity for the `exec_spawn_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn exec_spawn_total_quantity(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity> {
        self.read(
            |cache| cache.exec_spawn_total_quantity(exec_spawn_id, active_only),
            |backend| backend.exec_spawn_total_quantity(exec_spawn_id, active_only),
        )
    }

    /// Returns the total filled quantity for all orders with the `exec_spawn_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn exec_spawn_total_filled_qty(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity> {
        self.read(
            |cache| cache.exec_spawn_total_filled_qty(exec_spawn_id, active_only),
            |backend| backend.exec_spawn_total_filled_qty(exec_spawn_id, active_only),
        )
    }

    /// Returns the total leaves quantity for all orders with the `exec_spawn_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn exec_spawn_total_leaves_qty(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity> {
        self.read(
            |cache| cache.exec_spawn_total_leaves_qty(exec_spawn_id, active_only),
            |backend| backend.exec_spawn_total_leaves_qty(exec_spawn_id, active_only),
        )
    }

    /// Returns an owned copy of the position for the `position_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position(&self, position_id: &PositionId) -> Option<Position> {
        self.read(
            |cache| {
                cache
                    .position_ref(position_id)
                    .map(|position| position.cloned())
            },
            |backend| backend.position(position_id),
        )
    }

    /// Returns an owned copy of the position for the `position_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The position is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_position(&self, position_id: &PositionId) -> Result<Position, PositionLookupError> {
        self.try_read(
            "try_position",
            |cache| {
                cache
                    .try_position_ref(position_id)
                    .map(|position| position.cloned())
            },
            |backend| backend.try_position(position_id),
        )
    }

    /// Returns an owned copy of the position for the `client_order_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_for_order(&self, client_order_id: &ClientOrderId) -> Option<Position> {
        self.read(
            |cache| {
                cache
                    .position_for_order_ref(client_order_id)
                    .map(|position| position.cloned())
            },
            |backend| backend.position_for_order(client_order_id),
        )
    }

    /// Returns the position ID for the `client_order_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_id(&self, client_order_id: &ClientOrderId) -> Option<PositionId> {
        self.read(
            |cache| cache.position_id(client_order_id).copied(),
            |backend| backend.position_id(client_order_id),
        )
    }

    /// Returns owned copies of all positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn positions(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<Position> {
        self.read(
            |cache| {
                cache
                    .positions_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|position| position.cloned())
                    .collect()
            },
            |backend| backend.positions(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns owned copies of all open positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn positions_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<Position> {
        self.read(
            |cache| {
                cache
                    .positions_open_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|position| position.cloned())
                    .collect()
            },
            |backend| backend.positions_open(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns owned copies of all closed positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn positions_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<Position> {
        self.read(
            |cache| {
                cache
                    .positions_closed_refs(venue, instrument_id, strategy_id, account_id, side)
                    .into_iter()
                    .map(|position| position.cloned())
                    .collect()
            },
            |backend| backend.positions_closed(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns whether a position with the `position_id` exists.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn position_exists(&self, position_id: &PositionId) -> bool {
        self.read(
            |cache| cache.position_exists(position_id),
            |backend| backend.position_exists(position_id),
        )
    }

    /// Returns whether a position with the `position_id` is open.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_position_open(&self, position_id: &PositionId) -> bool {
        self.read(
            |cache| cache.is_position_open(position_id),
            |backend| backend.is_position_open(position_id),
        )
    }

    /// Returns whether a position with the `position_id` is closed.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn is_position_closed(&self, position_id: &PositionId) -> bool {
        self.read(
            |cache| cache.is_position_closed(position_id),
            |backend| backend.is_position_closed(position_id),
        )
    }

    /// Returns the count of all open positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn positions_open_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize {
        self.read(
            |cache| cache.positions_open_count(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.positions_open_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns the count of all closed positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn positions_closed_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize {
        self.read(
            |cache| {
                cache.positions_closed_count(venue, instrument_id, strategy_id, account_id, side)
            },
            |backend| {
                backend.positions_closed_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns the count of all positions matching the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn positions_total_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize {
        self.read(
            |cache| {
                cache.positions_total_count(venue, instrument_id, strategy_id, account_id, side)
            },
            |backend| {
                backend.positions_total_count(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any open position matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_positions_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_positions_open(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.has_positions_open(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any closed position matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_positions_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_positions_closed(venue, instrument_id, strategy_id, account_id, side),
            |backend| {
                backend.has_positions_closed(venue, instrument_id, strategy_id, account_id, side)
            },
        )
    }

    /// Returns whether any position matches the optional filter parameters.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_positions(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool {
        self.read(
            |cache| cache.has_positions(venue, instrument_id, strategy_id, account_id, side),
            |backend| backend.has_positions(venue, instrument_id, strategy_id, account_id, side),
        )
    }

    /// Returns the strategy ID for the `client_order_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn strategy_id_for_order(&self, client_order_id: &ClientOrderId) -> Option<StrategyId> {
        self.read(
            |cache| cache.strategy_id_for_order(client_order_id).copied(),
            |backend| backend.strategy_id_for_order(client_order_id),
        )
    }

    /// Returns the strategy ID for the `position_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn strategy_id_for_position(&self, position_id: &PositionId) -> Option<StrategyId> {
        self.read(
            |cache| cache.strategy_id_for_position(position_id).copied(),
            |backend| backend.strategy_id_for_position(position_id),
        )
    }

    /// Returns the general cache value for the `key` (if found).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The `key` is invalid.
    /// - The cache is already mutably borrowed.
    pub fn get(&self, key: &str) -> anyhow::Result<Option<Bytes>> {
        self.try_read(
            "get",
            |cache| {
                let value = cache.get(key)?;
                Ok(value.cloned())
            },
            |backend| backend.get(key),
        )
    }

    /// Returns the price for the `instrument_id` and `price_type` (if found).
    ///
    /// For `Mid`, returns `None` if no quote is cached or either price is a sentinel.
    /// For quote precision `p`, the midpoint has precision `p + 1` when exactly representable,
    /// otherwise `p`, rounded half-even if necessary. The fallback applies when the precision
    /// limit or raw range rules out `p + 1`, and when `p` is the maximum float precision (16),
    /// so a midpoint of a float-convertible quote stays float-convertible.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn price(&self, instrument_id: &InstrumentId, price_type: PriceType) -> Option<Price> {
        self.read(
            |cache| cache.price(instrument_id, price_type),
            |backend| backend.price(instrument_id, price_type),
        )
    }

    /// Returns cached quotes for the `instrument_id`, most recently added first.
    ///
    /// See [`Cache::quotes`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn quotes(&self, instrument_id: &InstrumentId) -> Option<Vec<QuoteTick>> {
        self.read(
            |cache| cache.quotes(instrument_id),
            |backend| backend.quotes(instrument_id),
        )
    }

    /// Returns cached trades for the `instrument_id`, most recently added first.
    ///
    /// See [`Cache::trades`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn trades(&self, instrument_id: &InstrumentId) -> Option<Vec<TradeTick>> {
        self.read(
            |cache| cache.trades(instrument_id),
            |backend| backend.trades(instrument_id),
        )
    }

    /// Returns cached mark price updates for the `instrument_id`, most recently added first.
    ///
    /// See [`Cache::mark_prices`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn mark_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<MarkPriceUpdate>> {
        self.read(
            |cache| cache.mark_prices(instrument_id),
            |backend| backend.mark_prices(instrument_id),
        )
    }

    /// Returns cached index price updates for the `instrument_id`, most recently added first.
    ///
    /// See [`Cache::index_prices`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn index_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<IndexPriceUpdate>> {
        self.read(
            |cache| cache.index_prices(instrument_id),
            |backend| backend.index_prices(instrument_id),
        )
    }

    /// Returns cached funding rate updates for the `instrument_id`, most recently added first.
    ///
    /// See [`Cache::funding_rates`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn funding_rates(&self, instrument_id: &InstrumentId) -> Option<Vec<FundingRateUpdate>> {
        self.read(
            |cache| cache.funding_rates(instrument_id),
            |backend| backend.funding_rates(instrument_id),
        )
    }

    /// Returns cached instrument status updates for the `instrument_id`, most recently added first.
    ///
    /// See [`Cache::instrument_statuses`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instrument_statuses(
        &self,
        instrument_id: &InstrumentId,
    ) -> Option<Vec<InstrumentStatus>> {
        self.read(
            |cache| cache.instrument_statuses(instrument_id),
            |backend| backend.instrument_statuses(instrument_id),
        )
    }

    /// Returns cached bars for the `bar_type`, newest `ts_event` first.
    ///
    /// See [`Cache::bars`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn bars(&self, bar_type: &BarType) -> Option<Vec<Bar>> {
        self.read(
            |cache| cache.bars(bar_type),
            |backend| backend.bars(bar_type),
        )
    }

    /// Returns custom data for the `data_type` in reverse insertion order.
    ///
    /// See [`Cache::custom_data_history`] for ordering and missing-data behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn custom_data_history(&self, data_type: &DataType) -> Vec<CustomData> {
        self.read(
            |cache| cache.custom_data_history(data_type),
            |backend| backend.custom_data_history(data_type),
        )
    }

    /// Returns the most recently added custom data for the `data_type`, or `None` if absent.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn custom_data(&self, data_type: &DataType) -> Option<CustomData> {
        self.custom_data_at_index(data_type, 0)
    }

    /// Returns custom data at `index` for the `data_type`, or `None` if absent.
    ///
    /// See [`Cache::custom_data_at_index`] for ordering and out-of-range behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn custom_data_at_index(&self, data_type: &DataType, index: usize) -> Option<CustomData> {
        self.read(
            |cache| cache.custom_data_at_index(data_type, index).cloned(),
            |backend| backend.custom_data_at_index(data_type, index),
        )
    }

    /// Returns an owned copy of the order book for the `instrument_id` (if found).
    ///
    /// See [`Cache::order_book`] for the current-state contract.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn order_book(&self, instrument_id: &InstrumentId) -> Option<OrderBook> {
        self.read(
            |cache| cache.order_book(instrument_id).cloned(),
            |backend| backend.order_book(instrument_id),
        )
    }

    /// Returns an owned copy of the order book for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The order book is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_order_book(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<OrderBook, OrderBookLookupError> {
        self.try_read(
            "try_order_book",
            |cache| cache.try_order_book(instrument_id).cloned(),
            |backend| backend.try_order_book(instrument_id),
        )
    }

    /// Returns an owned copy of the own order book for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn own_order_book(&self, instrument_id: &InstrumentId) -> Option<OwnOrderBook> {
        self.read(
            |cache| cache.own_order_book(instrument_id).cloned(),
            |backend| backend.own_order_book(instrument_id),
        )
    }

    /// Returns an owned copy of the own order book for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The own order book is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_own_order_book(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<OwnOrderBook, OwnOrderBookLookupError> {
        self.try_read(
            "try_own_order_book",
            |cache| cache.try_own_order_book(instrument_id).cloned(),
            |backend| backend.try_own_order_book(instrument_id),
        )
    }

    /// Returns the most recently added quote for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn quote(&self, instrument_id: &InstrumentId) -> Option<QuoteTick> {
        self.read(
            |cache| cache.quote(instrument_id).copied(),
            |backend| backend.quote(instrument_id),
        )
    }

    /// Returns the quote at `index` for the `instrument_id` (if found).
    ///
    /// Index 0 is the most recently added quote. See [`Cache::quote_at_index`] for ordering
    /// and out-of-range behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn quote_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<QuoteTick> {
        self.read(
            |cache| cache.quote_at_index(instrument_id, index).copied(),
            |backend| backend.quote_at_index(instrument_id, index),
        )
    }

    /// Returns the most recently added trade for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn trade(&self, instrument_id: &InstrumentId) -> Option<TradeTick> {
        self.read(
            |cache| cache.trade(instrument_id).copied(),
            |backend| backend.trade(instrument_id),
        )
    }

    /// Returns the trade at `index` for the `instrument_id` (if found).
    ///
    /// Index 0 is the most recently added trade. See [`Cache::trade_at_index`] for ordering
    /// and out-of-range behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn trade_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<TradeTick> {
        self.read(
            |cache| cache.trade_at_index(instrument_id, index).copied(),
            |backend| backend.trade_at_index(instrument_id, index),
        )
    }

    /// Returns the most recently added mark price update for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn mark_price(&self, instrument_id: &InstrumentId) -> Option<MarkPriceUpdate> {
        self.read(
            |cache| cache.mark_price(instrument_id).copied(),
            |backend| backend.mark_price(instrument_id),
        )
    }

    /// Returns the mark price update at `index` for the `instrument_id` (if found).
    ///
    /// Index 0 is the most recently added update. See [`Cache::mark_price_at_index`] for
    /// ordering and out-of-range behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn mark_price_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<MarkPriceUpdate> {
        self.read(
            |cache| cache.mark_price_at_index(instrument_id, index).copied(),
            |backend| backend.mark_price_at_index(instrument_id, index),
        )
    }

    /// Returns the most recently added index price update for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn index_price(&self, instrument_id: &InstrumentId) -> Option<IndexPriceUpdate> {
        self.read(
            |cache| cache.index_price(instrument_id).copied(),
            |backend| backend.index_price(instrument_id),
        )
    }

    /// Returns the index price update at `index` for the `instrument_id` (if found).
    ///
    /// Index 0 is the most recently added update. See [`Cache::index_price_at_index`] for
    /// ordering and out-of-range behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn index_price_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<IndexPriceUpdate> {
        self.read(
            |cache| cache.index_price_at_index(instrument_id, index).copied(),
            |backend| backend.index_price_at_index(instrument_id, index),
        )
    }

    /// Returns the most recently added funding rate update for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn funding_rate(&self, instrument_id: &InstrumentId) -> Option<FundingRateUpdate> {
        self.read(
            |cache| cache.funding_rate(instrument_id).copied(),
            |backend| backend.funding_rate(instrument_id),
        )
    }

    /// Returns the funding rate update at `index` for the `instrument_id` (if found).
    ///
    /// Index 0 is the most recently added update. See [`Cache::funding_rate_at_index`] for
    /// ordering and out-of-range behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn funding_rate_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<FundingRateUpdate> {
        self.read(
            |cache| cache.funding_rate_at_index(instrument_id, index).copied(),
            |backend| backend.funding_rate_at_index(instrument_id, index),
        )
    }

    /// Returns the most recently added instrument status update for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instrument_status(&self, instrument_id: &InstrumentId) -> Option<InstrumentStatus> {
        self.read(
            |cache| cache.instrument_status(instrument_id).copied(),
            |backend| backend.instrument_status(instrument_id),
        )
    }

    /// Returns the cached close for the `instrument_id` (if found).
    ///
    /// See [`Cache::instrument_close`] for replacement behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instrument_close(&self, instrument_id: &InstrumentId) -> Option<InstrumentClose> {
        self.read(
            |cache| cache.instrument_close(instrument_id).copied(),
            |backend| backend.instrument_close(instrument_id),
        )
    }

    /// Returns the most recent bar by `ts_event` for the `bar_type` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn bar(&self, bar_type: &BarType) -> Option<Bar> {
        self.read(
            |cache| cache.bar(bar_type).copied(),
            |backend| backend.bar(bar_type),
        )
    }

    /// Returns the bar at `index` for the `bar_type` (if found).
    ///
    /// Index 0 is the most recent bar by `ts_event`. See [`Cache::bar_at_index`] for ordering
    /// and out-of-range behavior.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn bar_at_index(&self, bar_type: &BarType, index: usize) -> Option<Bar> {
        self.read(
            |cache| cache.bar_at_index(bar_type, index).copied(),
            |backend| backend.bar_at_index(bar_type, index),
        )
    }

    /// Returns the order book update count for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn book_update_count(&self, instrument_id: &InstrumentId) -> usize {
        self.read(
            |cache| cache.book_update_count(instrument_id),
            |backend| backend.book_update_count(instrument_id),
        )
    }

    /// Returns the quote tick count for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn quote_count(&self, instrument_id: &InstrumentId) -> usize {
        self.read(
            |cache| cache.quote_count(instrument_id),
            |backend| backend.quote_count(instrument_id),
        )
    }

    /// Returns the trade tick count for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn trade_count(&self, instrument_id: &InstrumentId) -> usize {
        self.read(
            |cache| cache.trade_count(instrument_id),
            |backend| backend.trade_count(instrument_id),
        )
    }

    /// Returns the mark price update count for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn mark_price_count(&self, instrument_id: &InstrumentId) -> usize {
        self.read(
            |cache| cache.mark_price_count(instrument_id),
            |backend| backend.mark_price_count(instrument_id),
        )
    }

    /// Returns the index price update count for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn index_price_count(&self, instrument_id: &InstrumentId) -> usize {
        self.read(
            |cache| cache.index_price_count(instrument_id),
            |backend| backend.index_price_count(instrument_id),
        )
    }

    /// Returns the funding rate update count for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn funding_rate_count(&self, instrument_id: &InstrumentId) -> usize {
        self.read(
            |cache| cache.funding_rate_count(instrument_id),
            |backend| backend.funding_rate_count(instrument_id),
        )
    }

    /// Returns the instrument status update count for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instrument_status_count(&self, instrument_id: &InstrumentId) -> usize {
        self.read(
            |cache| cache.instrument_status_count(instrument_id),
            |backend| backend.instrument_status_count(instrument_id),
        )
    }

    /// Returns the bar count for the `bar_type`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn bar_count(&self, bar_type: &BarType) -> usize {
        self.read(
            |cache| cache.bar_count(bar_type),
            |backend| backend.bar_count(bar_type),
        )
    }

    /// Returns whether the cache contains an order book for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_order_book(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_order_book(instrument_id),
            |backend| backend.has_order_book(instrument_id),
        )
    }

    /// Returns whether the cache contains quotes for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_quotes(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_quotes(instrument_id),
            |backend| backend.has_quotes(instrument_id),
        )
    }

    /// Returns whether the cache contains trades for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_trades(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_trades(instrument_id),
            |backend| backend.has_trades(instrument_id),
        )
    }

    /// Returns whether the cache contains mark price updates for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_mark_prices(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_mark_prices(instrument_id),
            |backend| backend.has_mark_prices(instrument_id),
        )
    }

    /// Returns whether the cache contains index price updates for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_index_prices(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_index_prices(instrument_id),
            |backend| backend.has_index_prices(instrument_id),
        )
    }

    /// Returns whether the cache contains funding rate updates for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_funding_rates(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_funding_rates(instrument_id),
            |backend| backend.has_funding_rates(instrument_id),
        )
    }

    /// Returns whether the cache contains instrument status updates for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_instrument_statuses(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_instrument_statuses(instrument_id),
            |backend| backend.has_instrument_statuses(instrument_id),
        )
    }

    /// Returns whether the cache contains a close for the `instrument_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_instrument_close(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |cache| cache.has_instrument_close(instrument_id),
            |backend| backend.has_instrument_close(instrument_id),
        )
    }

    /// Returns whether the cache contains bars for the `bar_type`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn has_bars(&self, bar_type: &BarType) -> bool {
        self.read(
            |cache| cache.has_bars(bar_type),
            |backend| backend.has_bars(bar_type),
        )
    }

    /// Returns the exchange rate for the given currencies and price type (if available).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn get_xrate(
        &self,
        venue: Venue,
        from_currency: Currency,
        to_currency: Currency,
        price_type: PriceType,
    ) -> Option<Decimal> {
        self.read(
            |cache| cache.get_xrate(venue, from_currency, to_currency, price_type),
            |backend| backend.get_xrate(venue, from_currency, to_currency, price_type),
        )
    }

    /// Returns the mark exchange rate for the currency pair (if set).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn get_mark_xrate(&self, from_currency: Currency, to_currency: Currency) -> Option<f64> {
        self.read(
            |cache| cache.get_mark_xrate(from_currency, to_currency),
            |backend| backend.get_mark_xrate(from_currency, to_currency),
        )
    }

    /// Returns the yield curve for the `key` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn yield_curve(&self, key: &str) -> Option<Box<dyn Fn(f64) -> f64>> {
        self.read(
            |cache| cache.yield_curve(key),
            |backend| backend.yield_curve(key),
        )
    }

    /// Returns an owned copy of the greeks data for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn greeks(&self, instrument_id: &InstrumentId) -> Option<GreeksData> {
        self.read(
            |cache| cache.greeks(instrument_id),
            |backend| backend.greeks(instrument_id),
        )
    }

    /// Returns exchange-provided option greeks for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn option_greeks(&self, instrument_id: &InstrumentId) -> Option<OptionGreeks> {
        self.read(
            |cache| cache.option_greeks(instrument_id).copied(),
            |backend| backend.option_greeks(instrument_id),
        )
    }

    /// Returns the currency for the `code` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn currency(&self, code: &Ustr) -> Option<Currency> {
        self.read(
            |cache| cache.currency(code).copied(),
            |backend| backend.currency(code),
        )
    }

    /// Returns the currency for the `code`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The currency is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_currency(&self, code: &Ustr) -> Result<Currency, CurrencyLookupError> {
        self.try_read(
            "try_currency",
            |cache| cache.try_currency(code).copied(),
            |backend| backend.try_currency(code),
        )
    }

    /// Returns an owned copy of the instrument for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instrument(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny> {
        self.read(
            |cache| cache.instrument(instrument_id).cloned(),
            |backend| backend.instrument(instrument_id),
        )
    }

    /// Returns an owned copy of the instrument for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_instrument(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<InstrumentAny, InstrumentLookupError> {
        self.try_read(
            "try_instrument",
            |cache| cache.try_instrument(instrument_id).cloned(),
            |backend| backend.try_instrument(instrument_id),
        )
    }

    /// Returns the instrument IDs in the cache, optionally filtered by `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instrument_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId> {
        self.read(
            |cache| cache.instrument_ids(venue).into_iter().copied().collect(),
            |backend| backend.instrument_ids(venue),
        )
    }

    /// Returns owned copies of all instruments for the `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instruments(&self, venue: &Venue, underlying: Option<&Ustr>) -> Vec<InstrumentAny> {
        self.read(
            |cache| {
                cache
                    .instruments(venue, underlying)
                    .into_iter()
                    .cloned()
                    .collect()
            },
            |backend| backend.instruments(venue, underlying),
        )
    }

    /// Returns owned copies of all instruments for the `venue`, parent `root`, and instrument
    /// `class`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn instruments_by_parent(
        &self,
        venue: &Venue,
        root: &Ustr,
        class: InstrumentClass,
    ) -> Vec<InstrumentAny> {
        self.read(
            |cache| {
                cache
                    .instruments_by_parent(venue, root, class)
                    .into_iter()
                    .cloned()
                    .collect()
            },
            |backend| backend.instruments_by_parent(venue, root, class),
        )
    }

    /// Returns the bar types in the cache, optionally filtered by instrument and price type.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn bar_types(
        &self,
        instrument_id: Option<&InstrumentId>,
        price_type: Option<&PriceType>,
        aggregation_source: AggregationSource,
    ) -> Vec<BarType> {
        self.read(
            |cache| {
                cache
                    .bar_types(instrument_id, price_type, aggregation_source)
                    .into_iter()
                    .copied()
                    .collect()
            },
            |backend| backend.bar_types(instrument_id, price_type, aggregation_source),
        )
    }

    /// Returns an owned copy of the synthetic instrument for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn synthetic(&self, instrument_id: &InstrumentId) -> Option<SyntheticInstrument> {
        self.read(
            |cache| cache.synthetic(instrument_id).cloned(),
            |backend| backend.synthetic(instrument_id),
        )
    }

    /// Returns an owned copy of the synthetic instrument for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The synthetic instrument is not present
    ///   in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_synthetic(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<SyntheticInstrument, SyntheticInstrumentLookupError> {
        self.try_read(
            "try_synthetic",
            |cache| cache.try_synthetic(instrument_id).cloned(),
            |backend| backend.try_synthetic(instrument_id),
        )
    }

    /// Returns the synthetic instrument IDs in the cache.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn synthetic_ids(&self) -> Vec<InstrumentId> {
        self.read(
            |cache| cache.synthetic_ids().into_iter().copied().collect(),
            CacheApiBackend::synthetic_ids,
        )
    }

    /// Returns owned copies of all synthetic instruments in the cache.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn synthetics(&self) -> Vec<SyntheticInstrument> {
        self.read(
            |cache| cache.synthetics().into_iter().cloned().collect(),
            CacheApiBackend::synthetics,
        )
    }

    /// Returns an owned copy of the pool for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[cfg(feature = "defi")]
    #[must_use]
    pub fn pool(&self, instrument_id: &InstrumentId) -> Option<Pool> {
        self.read(
            |cache| cache.pool(instrument_id).cloned(),
            |backend| backend.pool(instrument_id),
        )
    }

    /// Returns the pool instrument IDs in the cache, optionally filtered by `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[cfg(feature = "defi")]
    #[must_use]
    pub fn pool_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId> {
        self.read(
            |cache| cache.pool_ids(venue),
            |backend| backend.pool_ids(venue),
        )
    }

    /// Returns owned copies of all pools in the cache, optionally filtered by `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[cfg(feature = "defi")]
    #[must_use]
    pub fn pools(&self, venue: Option<&Venue>) -> Vec<Pool> {
        self.read(
            |cache| cache.pools(venue).into_iter().cloned().collect(),
            |backend| backend.pools(venue),
        )
    }

    /// Returns an owned copy of the pool profiler for the `instrument_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[cfg(feature = "defi")]
    #[must_use]
    pub fn pool_profiler(&self, instrument_id: &InstrumentId) -> Option<PoolProfiler> {
        self.read(
            |cache| cache.pool_profiler(instrument_id).cloned(),
            |backend| backend.pool_profiler(instrument_id),
        )
    }

    /// Returns the pool profiler instrument IDs in the cache, optionally filtered by `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[cfg(feature = "defi")]
    #[must_use]
    pub fn pool_profiler_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId> {
        self.read(
            |cache| cache.pool_profiler_ids(venue),
            |backend| backend.pool_profiler_ids(venue),
        )
    }

    /// Returns owned copies of all pool profilers in the cache, optionally filtered by `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[cfg(feature = "defi")]
    #[must_use]
    pub fn pool_profilers(&self, venue: Option<&Venue>) -> Vec<PoolProfiler> {
        self.read(
            |cache| cache.pool_profilers(venue).into_iter().cloned().collect(),
            |backend| backend.pool_profilers(venue),
        )
    }

    /// Returns an owned copy of the account for the `account_id` (if found).
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn account(&self, account_id: &AccountId) -> Option<AccountAny> {
        self.read(
            |cache| cache.account_owned(account_id),
            |backend| backend.account(account_id),
        )
    }

    /// Returns an owned copy of the account for the `account_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The account is not present in the cache.
    /// - The cache is already mutably borrowed.
    pub fn try_account(&self, account_id: &AccountId) -> Result<AccountAny, AccountLookupError> {
        self.try_read(
            "try_account",
            |cache| {
                cache
                    .try_account(account_id)
                    .map(|account| account.cloned())
            },
            |backend| backend.try_account(account_id),
        )
    }

    /// Returns an owned copy of the account for the `venue` (if found).
    ///
    /// Returns `None` when more than one account is issued under the `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn account_for_venue(&self, venue: &Venue) -> Option<AccountAny> {
        self.read(
            |cache| cache.account_for_venue_owned(venue),
            |backend| backend.account_for_venue(venue),
        )
    }

    /// Returns the account ID for the `venue` (if found).
    ///
    /// Returns `None` when more than one account is issued under the `venue`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn account_id(&self, venue: &Venue) -> Option<AccountId> {
        self.read(
            |cache| cache.account_id(venue).copied(),
            |backend| backend.account_id(venue),
        )
    }

    /// Returns owned copies of all accounts matching the `account_id`.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn accounts(&self, account_id: &AccountId) -> Vec<AccountAny> {
        self.read(
            |cache| {
                cache
                    .accounts(account_id)
                    .into_iter()
                    .map(|account| account.cloned())
                    .collect()
            },
            |backend| backend.accounts(account_id),
        )
    }

    /// Returns owned copies of every account in the cache.
    ///
    /// # Panics
    ///
    /// Panics if the cache is already mutably borrowed.
    #[must_use]
    pub fn accounts_all(&self) -> Vec<AccountAny> {
        self.read(
            |cache| cache.accounts_all_owned(),
            CacheApiBackend::accounts_all,
        )
    }

    fn read<R>(
        &self,
        with_cache: impl FnOnce(&Cache) -> R,
        with_backend: impl FnOnce(&'a (dyn CacheApiBackend + 'a)) -> R,
    ) -> R {
        match self.cache {
            CacheApiBacking::Native(cache) => with_cache(&cache_ref(cache)),
            CacheApiBacking::Backend(backend) => with_backend(backend),
        }
    }

    fn try_read<R, E>(
        &self,
        operation: &'static str,
        with_cache: impl FnOnce(&Cache) -> Result<R, E>,
        with_backend: impl FnOnce(&'a (dyn CacheApiBackend + 'a)) -> Result<R, E>,
    ) -> Result<R, E>
    where
        E: From<ComponentAccessError>,
    {
        match self.cache {
            CacheApiBacking::Native(cache) => {
                let cache = try_cache_ref(cache, operation)?;
                with_cache(&cache)
            }
            CacheApiBacking::Backend(backend) => with_backend(backend),
        }
    }
}

/// Query backend for [`CacheApi`] instances constructed with [`CacheApi::from_backend`].
#[doc(hidden)]
#[allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "mirrors the CacheApi read surface"
)]
pub trait CacheApiBackend {
    fn calculate_unrealized_pnl(&self, position: &Position) -> Option<Money>;

    fn oms_type(&self, position_id: &PositionId) -> Option<OmsType>;

    fn position_snapshot_bytes(&self, position_id: &PositionId) -> Option<Vec<Vec<u8>>>;

    fn position_snapshot_count(&self, position_id: &PositionId) -> usize;

    fn position_snapshots(
        &self,
        position_id: Option<&PositionId>,
        account_id: Option<&AccountId>,
    ) -> Vec<Position>;

    fn position_snapshots_from(&self, position_id: &PositionId, skip: usize) -> Vec<Position>;

    fn position_snapshot_ids(&self, instrument_id: &InstrumentId) -> AHashSet<PositionId>;

    fn client_order_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId>;

    fn client_order_ids_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId>;

    fn client_order_ids_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId>;

    fn client_order_ids_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId>;

    fn client_order_ids_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId>;

    fn client_order_ids_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId>;

    fn position_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId>;

    fn position_open_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId>;

    fn position_closed_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId>;

    fn strategy_ids(&self) -> AHashSet<StrategyId>;

    fn exec_algorithm_ids(&self) -> AHashSet<ExecAlgorithmId>;

    fn order(&self, client_order_id: &ClientOrderId) -> Option<OrderAny>;

    fn try_order(&self, client_order_id: &ClientOrderId) -> Result<OrderAny, OrderLookupError>;

    fn orders_for_ids(
        &self,
        client_order_ids: &[ClientOrderId],
        context: &dyn Display,
    ) -> Vec<OrderAny>;

    fn client_order_id(&self, venue_order_id: &VenueOrderId) -> Option<ClientOrderId>;

    fn venue_order_id(&self, client_order_id: &ClientOrderId) -> Option<VenueOrderId>;

    fn client_id(&self, client_order_id: &ClientOrderId) -> Option<ClientId>;

    fn orders(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny>;

    fn orders_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny>;

    fn orders_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny>;

    fn orders_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny>;

    fn orders_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny>;

    fn orders_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny>;

    fn orders_for_position(&self, position_id: &PositionId) -> Vec<OrderAny>;

    fn order_exists(&self, client_order_id: &ClientOrderId) -> bool;

    fn is_order_open(&self, client_order_id: &ClientOrderId) -> bool;

    fn is_order_closed(&self, client_order_id: &ClientOrderId) -> bool;

    fn is_order_active_local(&self, client_order_id: &ClientOrderId) -> bool;

    fn is_order_emulated(&self, client_order_id: &ClientOrderId) -> bool;

    fn is_order_inflight(&self, client_order_id: &ClientOrderId) -> bool;

    fn is_order_pending_cancel_local(&self, client_order_id: &ClientOrderId) -> bool;

    fn orders_open_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize;

    fn orders_closed_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize;

    fn orders_active_local_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize;

    fn orders_emulated_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize;

    fn orders_inflight_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize;

    fn orders_total_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize;

    fn has_orders_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool;

    fn has_orders_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool;

    fn has_orders_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool;

    fn has_orders_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool;

    fn has_orders_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool;

    fn has_orders(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool;

    fn order_list(&self, order_list_id: &OrderListId) -> Option<OrderList>;

    fn try_order_list(
        &self,
        order_list_id: &OrderListId,
    ) -> Result<OrderList, OrderListLookupError>;

    fn order_lists(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Vec<OrderList>;

    fn order_list_exists(&self, order_list_id: &OrderListId) -> bool;

    fn orders_for_exec_algorithm(
        &self,
        exec_algorithm_id: &ExecAlgorithmId,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderAny>;

    fn orders_for_exec_spawn(&self, exec_spawn_id: &ClientOrderId) -> Vec<OrderAny>;

    fn exec_spawn_total_quantity(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity>;

    fn exec_spawn_total_filled_qty(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity>;

    fn exec_spawn_total_leaves_qty(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity>;

    fn position(&self, position_id: &PositionId) -> Option<Position>;

    fn try_position(&self, position_id: &PositionId) -> Result<Position, PositionLookupError>;

    fn position_for_order(&self, client_order_id: &ClientOrderId) -> Option<Position>;

    fn position_id(&self, client_order_id: &ClientOrderId) -> Option<PositionId>;

    fn positions(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<Position>;

    fn positions_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<Position>;

    fn positions_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<Position>;

    fn position_exists(&self, position_id: &PositionId) -> bool;

    fn is_position_open(&self, position_id: &PositionId) -> bool;

    fn is_position_closed(&self, position_id: &PositionId) -> bool;

    fn positions_open_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize;

    fn positions_closed_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize;

    fn positions_total_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize;

    fn has_positions_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool;

    fn has_positions_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool;

    fn has_positions(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool;

    fn strategy_id_for_order(&self, client_order_id: &ClientOrderId) -> Option<StrategyId>;

    fn strategy_id_for_position(&self, position_id: &PositionId) -> Option<StrategyId>;

    fn get(&self, key: &str) -> anyhow::Result<Option<Bytes>>;

    fn price(&self, instrument_id: &InstrumentId, price_type: PriceType) -> Option<Price>;

    fn quotes(&self, instrument_id: &InstrumentId) -> Option<Vec<QuoteTick>>;

    fn trades(&self, instrument_id: &InstrumentId) -> Option<Vec<TradeTick>>;

    fn mark_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<MarkPriceUpdate>>;

    fn index_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<IndexPriceUpdate>>;

    fn funding_rates(&self, instrument_id: &InstrumentId) -> Option<Vec<FundingRateUpdate>>;

    fn instrument_statuses(&self, instrument_id: &InstrumentId) -> Option<Vec<InstrumentStatus>>;

    fn bars(&self, bar_type: &BarType) -> Option<Vec<Bar>>;

    fn custom_data_history(&self, data_type: &DataType) -> Vec<CustomData>;

    fn custom_data_at_index(&self, data_type: &DataType, index: usize) -> Option<CustomData>;

    fn order_book(&self, instrument_id: &InstrumentId) -> Option<OrderBook>;

    fn try_order_book(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<OrderBook, OrderBookLookupError>;

    fn own_order_book(&self, instrument_id: &InstrumentId) -> Option<OwnOrderBook>;

    fn try_own_order_book(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<OwnOrderBook, OwnOrderBookLookupError>;

    fn quote(&self, instrument_id: &InstrumentId) -> Option<QuoteTick>;

    fn quote_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<QuoteTick>;

    fn trade(&self, instrument_id: &InstrumentId) -> Option<TradeTick>;

    fn trade_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<TradeTick>;

    fn mark_price(&self, instrument_id: &InstrumentId) -> Option<MarkPriceUpdate>;

    fn mark_price_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<MarkPriceUpdate>;

    fn index_price(&self, instrument_id: &InstrumentId) -> Option<IndexPriceUpdate>;

    fn index_price_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<IndexPriceUpdate>;

    fn funding_rate(&self, instrument_id: &InstrumentId) -> Option<FundingRateUpdate>;

    fn funding_rate_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<FundingRateUpdate>;

    fn instrument_status(&self, instrument_id: &InstrumentId) -> Option<InstrumentStatus>;

    fn instrument_close(&self, instrument_id: &InstrumentId) -> Option<InstrumentClose>;

    fn bar(&self, bar_type: &BarType) -> Option<Bar>;

    fn bar_at_index(&self, bar_type: &BarType, index: usize) -> Option<Bar>;

    fn book_update_count(&self, instrument_id: &InstrumentId) -> usize;

    fn quote_count(&self, instrument_id: &InstrumentId) -> usize;

    fn trade_count(&self, instrument_id: &InstrumentId) -> usize;

    fn mark_price_count(&self, instrument_id: &InstrumentId) -> usize;

    fn index_price_count(&self, instrument_id: &InstrumentId) -> usize;

    fn funding_rate_count(&self, instrument_id: &InstrumentId) -> usize;

    fn instrument_status_count(&self, instrument_id: &InstrumentId) -> usize;

    fn bar_count(&self, bar_type: &BarType) -> usize;

    fn has_order_book(&self, instrument_id: &InstrumentId) -> bool;

    fn has_quotes(&self, instrument_id: &InstrumentId) -> bool;

    fn has_trades(&self, instrument_id: &InstrumentId) -> bool;

    fn has_mark_prices(&self, instrument_id: &InstrumentId) -> bool;

    fn has_index_prices(&self, instrument_id: &InstrumentId) -> bool;

    fn has_funding_rates(&self, instrument_id: &InstrumentId) -> bool;

    fn has_instrument_statuses(&self, instrument_id: &InstrumentId) -> bool;

    fn has_instrument_close(&self, instrument_id: &InstrumentId) -> bool;

    fn has_bars(&self, bar_type: &BarType) -> bool;

    fn get_xrate(
        &self,
        venue: Venue,
        from_currency: Currency,
        to_currency: Currency,
        price_type: PriceType,
    ) -> Option<Decimal>;

    fn get_mark_xrate(&self, from_currency: Currency, to_currency: Currency) -> Option<f64>;

    fn yield_curve(&self, key: &str) -> Option<Box<dyn Fn(f64) -> f64>>;

    fn greeks(&self, instrument_id: &InstrumentId) -> Option<GreeksData>;

    fn option_greeks(&self, instrument_id: &InstrumentId) -> Option<OptionGreeks>;

    fn currency(&self, code: &Ustr) -> Option<Currency>;

    fn try_currency(&self, code: &Ustr) -> Result<Currency, CurrencyLookupError>;

    fn instrument(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny>;

    fn try_instrument(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<InstrumentAny, InstrumentLookupError>;

    fn instrument_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId>;

    fn instruments(&self, venue: &Venue, underlying: Option<&Ustr>) -> Vec<InstrumentAny>;

    fn instruments_by_parent(
        &self,
        venue: &Venue,
        root: &Ustr,
        class: InstrumentClass,
    ) -> Vec<InstrumentAny>;

    fn bar_types(
        &self,
        instrument_id: Option<&InstrumentId>,
        price_type: Option<&PriceType>,
        aggregation_source: AggregationSource,
    ) -> Vec<BarType>;

    fn synthetic(&self, instrument_id: &InstrumentId) -> Option<SyntheticInstrument>;

    fn try_synthetic(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<SyntheticInstrument, SyntheticInstrumentLookupError>;

    fn synthetic_ids(&self) -> Vec<InstrumentId>;

    fn synthetics(&self) -> Vec<SyntheticInstrument>;

    #[cfg(feature = "defi")]
    fn pool(&self, instrument_id: &InstrumentId) -> Option<Pool>;

    #[cfg(feature = "defi")]
    fn pool_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId>;

    #[cfg(feature = "defi")]
    fn pools(&self, venue: Option<&Venue>) -> Vec<Pool>;

    #[cfg(feature = "defi")]
    fn pool_profiler(&self, instrument_id: &InstrumentId) -> Option<PoolProfiler>;

    #[cfg(feature = "defi")]
    fn pool_profiler_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId>;

    #[cfg(feature = "defi")]
    fn pool_profilers(&self, venue: Option<&Venue>) -> Vec<PoolProfiler>;

    fn account(&self, account_id: &AccountId) -> Option<AccountAny>;

    fn try_account(&self, account_id: &AccountId) -> Result<AccountAny, AccountLookupError>;

    fn account_for_venue(&self, venue: &Venue) -> Option<AccountAny>;

    fn account_id(&self, venue: &Venue) -> Option<AccountId>;

    fn accounts(&self, account_id: &AccountId) -> Vec<AccountAny>;

    fn accounts_all(&self) -> Vec<AccountAny>;
}

enum CacheApiBacking<'a> {
    Native(&'a RefCell<Cache>),
    Backend(&'a (dyn CacheApiBackend + 'a)),
}

impl Debug for CacheApiBacking<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(cache) => cache.fmt(f),
            Self::Backend(_) => f.write_str("Backend"),
        }
    }
}

fn cache_ref(cache: &RefCell<Cache>) -> Ref<'_, Cache> {
    try_cache_ref(cache, "cache read").unwrap_or_else(|e| panic!("{e}"))
}

fn try_cache_ref<'a>(
    cache: &'a RefCell<Cache>,
    operation: &'static str,
) -> Result<Ref<'a, Cache>, ComponentAccessError> {
    cache
        .try_borrow()
        .map_err(|_| ComponentAccessError::ReadConflict {
            resource: "cache",
            operation,
        })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    #[cfg(feature = "defi")]
    use std::sync::Arc;

    use indexmap::IndexMap;
    use nautilus_core::{Params, UUID4, UnixNanos};
    #[cfg(feature = "defi")]
    use nautilus_model::defi::{
        AmmType, Dex, DexType, Pool, PoolIdentifier, PoolProfiler, Token, chain::chains,
    };
    use nautilus_model::{
        accounts::AccountAny,
        data::{
            Bar, BarType, DataType, FundingRateUpdate, GreeksData, IndexPriceUpdate,
            InstrumentClose, InstrumentStatus, MarkPriceUpdate, QuoteTick, TradeTick,
            greeks::{OptionGreekValues, YieldCurve},
            option_chain::OptionGreeks,
            stubs::stub_custom_data,
        },
        enums::{
            AccountType, AggregationSource, AggressorSide, BookType, GreeksConvention,
            InstrumentClass, InstrumentCloseType, LiquiditySide, MarketStatusAction, OmsType,
            OrderSide, OrderType, PositionSide, PriceType,
        },
        events::{AccountState, OrderEventAny, order::spec::OrderFilledSpec},
        identifiers::{
            AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId,
            PositionId, StrategyId, TradeId, TraderId, Venue, VenueOrderId,
        },
        instruments::{InstrumentAny, SyntheticInstrument, stubs::audusd_sim},
        orderbook::{OrderBook, own::OwnOrderBook},
        orders::{Order, OrderList, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        types::{AccountBalance, Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use serde_json::json;
    use ustr::Ustr;

    use super::*;
    use crate::{
        actor::{
            DataActor,
            binding::{CacheApiBackend as BindingCacheApiBackend, DataActorCacheBinding},
        },
        cache::CacheApiBackend as CacheModuleApiBackend,
    };

    #[derive(Debug, PartialEq, Eq)]
    struct BackendGetError(&'static str);

    impl Display for BackendGetError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for BackendGetError {}

    enum GetOverride<'a> {
        Bytes(&'a [u8]),
        Error(&'static str),
    }

    struct RecordingCacheBackend<'a> {
        cache: &'a RefCell<Cache>,
        calls: RefCell<Vec<String>>,
        override_get: Option<GetOverride<'a>>,
    }

    impl<'a> RecordingCacheBackend<'a> {
        fn new(cache: &'a RefCell<Cache>) -> Self {
            Self {
                cache,
                calls: RefCell::new(Vec::new()),
                override_get: None,
            }
        }

        fn with_override_get(cache: &'a RefCell<Cache>, override_get: &'a [u8]) -> Self {
            Self {
                cache,
                calls: RefCell::new(Vec::new()),
                override_get: Some(GetOverride::Bytes(override_get)),
            }
        }

        fn with_override_get_error(cache: &'a RefCell<Cache>, message: &'static str) -> Self {
            Self {
                cache,
                calls: RefCell::new(Vec::new()),
                override_get: Some(GetOverride::Error(message)),
            }
        }

        fn record(&self, call: String) {
            self.calls.borrow_mut().push(call);
        }
    }

    impl BindingCacheApiBackend for RecordingCacheBackend<'_> {
        fn calculate_unrealized_pnl(&self, position: &Position) -> Option<Money> {
            self.record(format!("calculate_unrealized_pnl:{}", position.id));
            CacheApi::new(self.cache).calculate_unrealized_pnl(position)
        }

        fn oms_type(&self, position_id: &PositionId) -> Option<OmsType> {
            self.record(format!("oms_type:{position_id:?}"));
            CacheApi::new(self.cache).oms_type(position_id)
        }

        fn position_snapshot_bytes(&self, position_id: &PositionId) -> Option<Vec<Vec<u8>>> {
            self.record(format!("position_snapshot_bytes:{position_id:?}"));
            CacheApi::new(self.cache).position_snapshot_bytes(position_id)
        }

        fn position_snapshot_count(&self, position_id: &PositionId) -> usize {
            self.record(format!("position_snapshot_count:{position_id:?}"));
            CacheApi::new(self.cache).position_snapshot_count(position_id)
        }

        fn position_snapshots(
            &self,
            position_id: Option<&PositionId>,
            account_id: Option<&AccountId>,
        ) -> Vec<Position> {
            self.record(format!("position_snapshots:{position_id:?}:{account_id:?}"));
            CacheApi::new(self.cache).position_snapshots(position_id, account_id)
        }

        fn position_snapshots_from(&self, position_id: &PositionId, skip: usize) -> Vec<Position> {
            self.record(format!("position_snapshots_from:{position_id:?}:{skip:?}"));
            CacheApi::new(self.cache).position_snapshots_from(position_id, skip)
        }

        fn position_snapshot_ids(&self, instrument_id: &InstrumentId) -> AHashSet<PositionId> {
            self.record(format!("position_snapshot_ids:{instrument_id:?}"));
            CacheApi::new(self.cache).position_snapshot_ids(instrument_id)
        }

        fn client_order_ids(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<ClientOrderId> {
            self.record(format!(
                "client_order_ids:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"
            ));
            CacheApi::new(self.cache).client_order_ids(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn client_order_ids_open(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<ClientOrderId> {
            self.record(format!(
                "client_order_ids_open:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"
            ));
            CacheApi::new(self.cache).client_order_ids_open(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn client_order_ids_closed(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<ClientOrderId> {
            self.record(format!(
                "client_order_ids_closed:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"
            ));
            CacheApi::new(self.cache).client_order_ids_closed(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn client_order_ids_active_local(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<ClientOrderId> {
            self.record(format!("client_order_ids_active_local:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"));
            CacheApi::new(self.cache).client_order_ids_active_local(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn client_order_ids_emulated(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<ClientOrderId> {
            self.record(format!("client_order_ids_emulated:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"));
            CacheApi::new(self.cache).client_order_ids_emulated(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn client_order_ids_inflight(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<ClientOrderId> {
            self.record(format!("client_order_ids_inflight:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"));
            CacheApi::new(self.cache).client_order_ids_inflight(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn position_ids(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<PositionId> {
            self.record(format!(
                "position_ids:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"
            ));
            CacheApi::new(self.cache).position_ids(venue, instrument_id, strategy_id, account_id)
        }

        fn position_open_ids(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<PositionId> {
            self.record(format!(
                "position_open_ids:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"
            ));
            CacheApi::new(self.cache).position_open_ids(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn position_closed_ids(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> AHashSet<PositionId> {
            self.record(format!(
                "position_closed_ids:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"
            ));
            CacheApi::new(self.cache).position_closed_ids(
                venue,
                instrument_id,
                strategy_id,
                account_id,
            )
        }

        fn strategy_ids(&self) -> AHashSet<StrategyId> {
            self.record("strategy_ids".to_string());
            CacheApi::new(self.cache).strategy_ids()
        }

        fn exec_algorithm_ids(&self) -> AHashSet<ExecAlgorithmId> {
            self.record("exec_algorithm_ids".to_string());
            CacheApi::new(self.cache).exec_algorithm_ids()
        }

        fn order(&self, client_order_id: &ClientOrderId) -> Option<OrderAny> {
            self.record(format!("order:{client_order_id:?}"));
            CacheApi::new(self.cache).order(client_order_id)
        }

        fn try_order(&self, client_order_id: &ClientOrderId) -> Result<OrderAny, OrderLookupError> {
            self.record(format!("try_order:{client_order_id:?}"));
            CacheApi::new(self.cache).try_order(client_order_id)
        }

        fn orders_for_ids(
            &self,
            client_order_ids: &[ClientOrderId],
            context: &dyn Display,
        ) -> Vec<OrderAny> {
            self.record(format!("orders_for_ids:{client_order_ids:?}:{context}"));
            CacheApi::new(self.cache).orders_for_ids(client_order_ids, context)
        }

        fn client_order_id(&self, venue_order_id: &VenueOrderId) -> Option<ClientOrderId> {
            self.record(format!("client_order_id:{venue_order_id:?}"));
            CacheApi::new(self.cache).client_order_id(venue_order_id)
        }

        fn venue_order_id(&self, client_order_id: &ClientOrderId) -> Option<VenueOrderId> {
            self.record(format!("venue_order_id:{client_order_id:?}"));
            CacheApi::new(self.cache).venue_order_id(client_order_id)
        }

        fn client_id(&self, client_order_id: &ClientOrderId) -> Option<ClientId> {
            self.record(format!("client_id:{client_order_id:?}"));
            CacheApi::new(self.cache).client_id(client_order_id)
        }

        fn orders(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> Vec<OrderAny> {
            self.record(format!(
                "orders:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"
            ));
            CacheApi::new(self.cache).orders(venue, instrument_id, strategy_id, account_id, side)
        }

        fn orders_open(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> Vec<OrderAny> {
            self.record(format!(
                "orders_open:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"
            ));
            CacheApi::new(self.cache).orders_open(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_closed(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> Vec<OrderAny> {
            self.record(format!(
                "orders_closed:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"
            ));
            CacheApi::new(self.cache).orders_closed(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_active_local(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> Vec<OrderAny> {
            self.record(format!("orders_active_local:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_active_local(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_emulated(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> Vec<OrderAny> {
            self.record(format!("orders_emulated:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_emulated(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_inflight(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> Vec<OrderAny> {
            self.record(format!("orders_inflight:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_inflight(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_for_position(&self, position_id: &PositionId) -> Vec<OrderAny> {
            self.record(format!("orders_for_position:{position_id:?}"));
            CacheApi::new(self.cache).orders_for_position(position_id)
        }

        fn order_exists(&self, client_order_id: &ClientOrderId) -> bool {
            self.record(format!("order_exists:{client_order_id:?}"));
            CacheApi::new(self.cache).order_exists(client_order_id)
        }

        fn is_order_open(&self, client_order_id: &ClientOrderId) -> bool {
            self.record(format!("is_order_open:{client_order_id:?}"));
            CacheApi::new(self.cache).is_order_open(client_order_id)
        }

        fn is_order_closed(&self, client_order_id: &ClientOrderId) -> bool {
            self.record(format!("is_order_closed:{client_order_id:?}"));
            CacheApi::new(self.cache).is_order_closed(client_order_id)
        }

        fn is_order_active_local(&self, client_order_id: &ClientOrderId) -> bool {
            self.record(format!("is_order_active_local:{client_order_id:?}"));
            CacheApi::new(self.cache).is_order_active_local(client_order_id)
        }

        fn is_order_emulated(&self, client_order_id: &ClientOrderId) -> bool {
            self.record(format!("is_order_emulated:{client_order_id:?}"));
            CacheApi::new(self.cache).is_order_emulated(client_order_id)
        }

        fn is_order_inflight(&self, client_order_id: &ClientOrderId) -> bool {
            self.record(format!("is_order_inflight:{client_order_id:?}"));
            CacheApi::new(self.cache).is_order_inflight(client_order_id)
        }

        fn is_order_pending_cancel_local(&self, client_order_id: &ClientOrderId) -> bool {
            self.record(format!("is_order_pending_cancel_local:{client_order_id:?}"));
            CacheApi::new(self.cache).is_order_pending_cancel_local(client_order_id)
        }

        fn orders_open_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> usize {
            self.record(format!("orders_open_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_open_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_closed_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> usize {
            self.record(format!("orders_closed_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_closed_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_active_local_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> usize {
            self.record(format!("orders_active_local_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_active_local_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_emulated_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> usize {
            self.record(format!("orders_emulated_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_emulated_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_inflight_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> usize {
            self.record(format!("orders_inflight_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_inflight_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_total_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> usize {
            self.record(format!("orders_total_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_total_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_orders_open(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> bool {
            self.record(format!("has_orders_open:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).has_orders_open(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_orders_closed(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> bool {
            self.record(format!("has_orders_closed:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).has_orders_closed(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_orders_active_local(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> bool {
            self.record(format!("has_orders_active_local:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).has_orders_active_local(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_orders_emulated(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> bool {
            self.record(format!("has_orders_emulated:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).has_orders_emulated(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_orders_inflight(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> bool {
            self.record(format!("has_orders_inflight:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).has_orders_inflight(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_orders(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> bool {
            self.record(format!(
                "has_orders:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"
            ));
            CacheApi::new(self.cache).has_orders(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn order_list(&self, order_list_id: &OrderListId) -> Option<OrderList> {
            self.record(format!("order_list:{order_list_id:?}"));
            CacheApi::new(self.cache).order_list(order_list_id)
        }

        fn try_order_list(
            &self,
            order_list_id: &OrderListId,
        ) -> Result<OrderList, OrderListLookupError> {
            self.record(format!("try_order_list:{order_list_id:?}"));
            CacheApi::new(self.cache).try_order_list(order_list_id)
        }

        fn order_lists(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
        ) -> Vec<OrderList> {
            self.record(format!(
                "order_lists:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}"
            ));
            CacheApi::new(self.cache).order_lists(venue, instrument_id, strategy_id, account_id)
        }

        fn order_list_exists(&self, order_list_id: &OrderListId) -> bool {
            self.record(format!("order_list_exists:{order_list_id:?}"));
            CacheApi::new(self.cache).order_list_exists(order_list_id)
        }

        fn orders_for_exec_algorithm(
            &self,
            exec_algorithm_id: &ExecAlgorithmId,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<OrderSide>,
        ) -> Vec<OrderAny> {
            self.record(format!("orders_for_exec_algorithm:{exec_algorithm_id:?}:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).orders_for_exec_algorithm(
                exec_algorithm_id,
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn orders_for_exec_spawn(&self, exec_spawn_id: &ClientOrderId) -> Vec<OrderAny> {
            self.record(format!("orders_for_exec_spawn:{exec_spawn_id:?}"));
            CacheApi::new(self.cache).orders_for_exec_spawn(exec_spawn_id)
        }

        fn exec_spawn_total_quantity(
            &self,
            exec_spawn_id: &ClientOrderId,
            active_only: bool,
        ) -> Option<Quantity> {
            self.record(format!(
                "exec_spawn_total_quantity:{exec_spawn_id:?}:{active_only:?}"
            ));
            CacheApi::new(self.cache).exec_spawn_total_quantity(exec_spawn_id, active_only)
        }

        fn exec_spawn_total_filled_qty(
            &self,
            exec_spawn_id: &ClientOrderId,
            active_only: bool,
        ) -> Option<Quantity> {
            self.record(format!(
                "exec_spawn_total_filled_qty:{exec_spawn_id:?}:{active_only:?}"
            ));
            CacheApi::new(self.cache).exec_spawn_total_filled_qty(exec_spawn_id, active_only)
        }

        fn exec_spawn_total_leaves_qty(
            &self,
            exec_spawn_id: &ClientOrderId,
            active_only: bool,
        ) -> Option<Quantity> {
            self.record(format!(
                "exec_spawn_total_leaves_qty:{exec_spawn_id:?}:{active_only:?}"
            ));
            CacheApi::new(self.cache).exec_spawn_total_leaves_qty(exec_spawn_id, active_only)
        }

        fn position(&self, position_id: &PositionId) -> Option<Position> {
            self.record(format!("position:{position_id:?}"));
            CacheApi::new(self.cache).position(position_id)
        }

        fn try_position(&self, position_id: &PositionId) -> Result<Position, PositionLookupError> {
            self.record(format!("try_position:{position_id:?}"));
            CacheApi::new(self.cache).try_position(position_id)
        }

        fn position_for_order(&self, client_order_id: &ClientOrderId) -> Option<Position> {
            self.record(format!("position_for_order:{client_order_id:?}"));
            CacheApi::new(self.cache).position_for_order(client_order_id)
        }

        fn position_id(&self, client_order_id: &ClientOrderId) -> Option<PositionId> {
            self.record(format!("position_id:{client_order_id:?}"));
            CacheApi::new(self.cache).position_id(client_order_id)
        }

        fn positions(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> Vec<Position> {
            self.record(format!(
                "positions:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"
            ));
            CacheApi::new(self.cache).positions(venue, instrument_id, strategy_id, account_id, side)
        }

        fn positions_open(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> Vec<Position> {
            self.record(format!(
                "positions_open:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"
            ));
            CacheApi::new(self.cache).positions_open(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn positions_closed(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> Vec<Position> {
            self.record(format!("positions_closed:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).positions_closed(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn position_exists(&self, position_id: &PositionId) -> bool {
            self.record(format!("position_exists:{position_id:?}"));
            CacheApi::new(self.cache).position_exists(position_id)
        }

        fn is_position_open(&self, position_id: &PositionId) -> bool {
            self.record(format!("is_position_open:{position_id:?}"));
            CacheApi::new(self.cache).is_position_open(position_id)
        }

        fn is_position_closed(&self, position_id: &PositionId) -> bool {
            self.record(format!("is_position_closed:{position_id:?}"));
            CacheApi::new(self.cache).is_position_closed(position_id)
        }

        fn positions_open_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> usize {
            self.record(format!("positions_open_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).positions_open_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn positions_closed_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> usize {
            self.record(format!("positions_closed_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).positions_closed_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn positions_total_count(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> usize {
            self.record(format!("positions_total_count:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).positions_total_count(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_positions_open(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> bool {
            self.record(format!("has_positions_open:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).has_positions_open(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_positions_closed(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> bool {
            self.record(format!("has_positions_closed:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"));
            CacheApi::new(self.cache).has_positions_closed(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn has_positions(
            &self,
            venue: Option<&Venue>,
            instrument_id: Option<&InstrumentId>,
            strategy_id: Option<&StrategyId>,
            account_id: Option<&AccountId>,
            side: Option<PositionSide>,
        ) -> bool {
            self.record(format!(
                "has_positions:{venue:?}:{instrument_id:?}:{strategy_id:?}:{account_id:?}:{side:?}"
            ));
            CacheApi::new(self.cache).has_positions(
                venue,
                instrument_id,
                strategy_id,
                account_id,
                side,
            )
        }

        fn strategy_id_for_order(&self, client_order_id: &ClientOrderId) -> Option<StrategyId> {
            self.record(format!("strategy_id_for_order:{client_order_id:?}"));
            CacheApi::new(self.cache).strategy_id_for_order(client_order_id)
        }

        fn strategy_id_for_position(&self, position_id: &PositionId) -> Option<StrategyId> {
            self.record(format!("strategy_id_for_position:{position_id:?}"));
            CacheApi::new(self.cache).strategy_id_for_position(position_id)
        }

        fn get(&self, key: &str) -> anyhow::Result<Option<Bytes>> {
            self.record(format!("get:{key:?}"));

            match self.override_get {
                Some(GetOverride::Bytes(bytes)) => Ok(Some(Bytes::copy_from_slice(bytes))),
                Some(GetOverride::Error(message)) => {
                    Err(anyhow::Error::new(BackendGetError(message)))
                }
                None => CacheApi::new(self.cache).get(key),
            }
        }

        fn price(&self, instrument_id: &InstrumentId, price_type: PriceType) -> Option<Price> {
            self.record(format!("price:{instrument_id:?}:{price_type:?}"));
            CacheApi::new(self.cache).price(instrument_id, price_type)
        }

        fn quotes(&self, instrument_id: &InstrumentId) -> Option<Vec<QuoteTick>> {
            self.record(format!("quotes:{instrument_id:?}"));
            CacheApi::new(self.cache).quotes(instrument_id)
        }

        fn trades(&self, instrument_id: &InstrumentId) -> Option<Vec<TradeTick>> {
            self.record(format!("trades:{instrument_id:?}"));
            CacheApi::new(self.cache).trades(instrument_id)
        }

        fn mark_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<MarkPriceUpdate>> {
            self.record(format!("mark_prices:{instrument_id:?}"));
            CacheApi::new(self.cache).mark_prices(instrument_id)
        }

        fn index_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<IndexPriceUpdate>> {
            self.record(format!("index_prices:{instrument_id:?}"));
            CacheApi::new(self.cache).index_prices(instrument_id)
        }

        fn funding_rates(&self, instrument_id: &InstrumentId) -> Option<Vec<FundingRateUpdate>> {
            self.record(format!("funding_rates:{instrument_id:?}"));
            CacheApi::new(self.cache).funding_rates(instrument_id)
        }

        fn instrument_statuses(
            &self,
            instrument_id: &InstrumentId,
        ) -> Option<Vec<InstrumentStatus>> {
            self.record(format!("instrument_statuses:{instrument_id:?}"));
            CacheApi::new(self.cache).instrument_statuses(instrument_id)
        }

        fn bars(&self, bar_type: &BarType) -> Option<Vec<Bar>> {
            self.record(format!("bars:{bar_type:?}"));
            CacheApi::new(self.cache).bars(bar_type)
        }

        fn custom_data_history(&self, data_type: &DataType) -> Vec<CustomData> {
            self.record(format!("custom_data_history:{}", data_type.topic()));
            CacheApi::new(self.cache).custom_data_history(data_type)
        }

        fn custom_data_at_index(&self, data_type: &DataType, index: usize) -> Option<CustomData> {
            self.record(format!(
                "custom_data_at_index:{}:{index:?}",
                data_type.topic(),
            ));
            CacheApi::new(self.cache).custom_data_at_index(data_type, index)
        }

        fn order_book(&self, instrument_id: &InstrumentId) -> Option<OrderBook> {
            self.record(format!("order_book:{instrument_id:?}"));
            CacheApi::new(self.cache).order_book(instrument_id)
        }

        fn try_order_book(
            &self,
            instrument_id: &InstrumentId,
        ) -> Result<OrderBook, OrderBookLookupError> {
            self.record(format!("try_order_book:{instrument_id:?}"));
            CacheApi::new(self.cache).try_order_book(instrument_id)
        }

        fn own_order_book(&self, instrument_id: &InstrumentId) -> Option<OwnOrderBook> {
            self.record(format!("own_order_book:{instrument_id:?}"));
            CacheApi::new(self.cache).own_order_book(instrument_id)
        }

        fn try_own_order_book(
            &self,
            instrument_id: &InstrumentId,
        ) -> Result<OwnOrderBook, OwnOrderBookLookupError> {
            self.record(format!("try_own_order_book:{instrument_id:?}"));
            CacheApi::new(self.cache).try_own_order_book(instrument_id)
        }

        fn quote(&self, instrument_id: &InstrumentId) -> Option<QuoteTick> {
            self.record(format!("quote:{instrument_id:?}"));
            CacheApi::new(self.cache).quote(instrument_id)
        }

        fn quote_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<QuoteTick> {
            self.record(format!("quote_at_index:{instrument_id:?}:{index:?}"));
            CacheApi::new(self.cache).quote_at_index(instrument_id, index)
        }

        fn trade(&self, instrument_id: &InstrumentId) -> Option<TradeTick> {
            self.record(format!("trade:{instrument_id:?}"));
            CacheApi::new(self.cache).trade(instrument_id)
        }

        fn trade_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<TradeTick> {
            self.record(format!("trade_at_index:{instrument_id:?}:{index:?}"));
            CacheApi::new(self.cache).trade_at_index(instrument_id, index)
        }

        fn mark_price(&self, instrument_id: &InstrumentId) -> Option<MarkPriceUpdate> {
            self.record(format!("mark_price:{instrument_id:?}"));
            CacheApi::new(self.cache).mark_price(instrument_id)
        }

        fn mark_price_at_index(
            &self,
            instrument_id: &InstrumentId,
            index: usize,
        ) -> Option<MarkPriceUpdate> {
            self.record(format!("mark_price_at_index:{instrument_id:?}:{index:?}"));
            CacheApi::new(self.cache).mark_price_at_index(instrument_id, index)
        }

        fn index_price(&self, instrument_id: &InstrumentId) -> Option<IndexPriceUpdate> {
            self.record(format!("index_price:{instrument_id:?}"));
            CacheApi::new(self.cache).index_price(instrument_id)
        }

        fn index_price_at_index(
            &self,
            instrument_id: &InstrumentId,
            index: usize,
        ) -> Option<IndexPriceUpdate> {
            self.record(format!("index_price_at_index:{instrument_id:?}:{index:?}"));
            CacheApi::new(self.cache).index_price_at_index(instrument_id, index)
        }

        fn funding_rate(&self, instrument_id: &InstrumentId) -> Option<FundingRateUpdate> {
            self.record(format!("funding_rate:{instrument_id:?}"));
            CacheApi::new(self.cache).funding_rate(instrument_id)
        }

        fn funding_rate_at_index(
            &self,
            instrument_id: &InstrumentId,
            index: usize,
        ) -> Option<FundingRateUpdate> {
            self.record(format!("funding_rate_at_index:{instrument_id:?}:{index:?}"));
            CacheApi::new(self.cache).funding_rate_at_index(instrument_id, index)
        }

        fn instrument_status(&self, instrument_id: &InstrumentId) -> Option<InstrumentStatus> {
            self.record(format!("instrument_status:{instrument_id:?}"));
            CacheApi::new(self.cache).instrument_status(instrument_id)
        }

        fn instrument_close(&self, instrument_id: &InstrumentId) -> Option<InstrumentClose> {
            self.record(format!("instrument_close:{instrument_id:?}"));
            CacheApi::new(self.cache).instrument_close(instrument_id)
        }

        fn bar(&self, bar_type: &BarType) -> Option<Bar> {
            self.record(format!("bar:{bar_type:?}"));
            CacheApi::new(self.cache).bar(bar_type)
        }

        fn bar_at_index(&self, bar_type: &BarType, index: usize) -> Option<Bar> {
            self.record(format!("bar_at_index:{bar_type:?}:{index:?}"));
            CacheApi::new(self.cache).bar_at_index(bar_type, index)
        }

        fn book_update_count(&self, instrument_id: &InstrumentId) -> usize {
            self.record(format!("book_update_count:{instrument_id:?}"));
            CacheApi::new(self.cache).book_update_count(instrument_id)
        }

        fn quote_count(&self, instrument_id: &InstrumentId) -> usize {
            self.record(format!("quote_count:{instrument_id:?}"));
            CacheApi::new(self.cache).quote_count(instrument_id)
        }

        fn trade_count(&self, instrument_id: &InstrumentId) -> usize {
            self.record(format!("trade_count:{instrument_id:?}"));
            CacheApi::new(self.cache).trade_count(instrument_id)
        }

        fn mark_price_count(&self, instrument_id: &InstrumentId) -> usize {
            self.record(format!("mark_price_count:{instrument_id:?}"));
            CacheApi::new(self.cache).mark_price_count(instrument_id)
        }

        fn index_price_count(&self, instrument_id: &InstrumentId) -> usize {
            self.record(format!("index_price_count:{instrument_id:?}"));
            CacheApi::new(self.cache).index_price_count(instrument_id)
        }

        fn funding_rate_count(&self, instrument_id: &InstrumentId) -> usize {
            self.record(format!("funding_rate_count:{instrument_id:?}"));
            CacheApi::new(self.cache).funding_rate_count(instrument_id)
        }

        fn instrument_status_count(&self, instrument_id: &InstrumentId) -> usize {
            self.record(format!("instrument_status_count:{instrument_id:?}"));
            CacheApi::new(self.cache).instrument_status_count(instrument_id)
        }

        fn bar_count(&self, bar_type: &BarType) -> usize {
            self.record(format!("bar_count:{bar_type:?}"));
            CacheApi::new(self.cache).bar_count(bar_type)
        }

        fn has_order_book(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_order_book:{instrument_id:?}"));
            CacheApi::new(self.cache).has_order_book(instrument_id)
        }

        fn has_quotes(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_quotes:{instrument_id:?}"));
            CacheApi::new(self.cache).has_quotes(instrument_id)
        }

        fn has_trades(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_trades:{instrument_id:?}"));
            CacheApi::new(self.cache).has_trades(instrument_id)
        }

        fn has_mark_prices(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_mark_prices:{instrument_id:?}"));
            CacheApi::new(self.cache).has_mark_prices(instrument_id)
        }

        fn has_index_prices(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_index_prices:{instrument_id:?}"));
            CacheApi::new(self.cache).has_index_prices(instrument_id)
        }

        fn has_funding_rates(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_funding_rates:{instrument_id:?}"));
            CacheApi::new(self.cache).has_funding_rates(instrument_id)
        }

        fn has_instrument_statuses(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_instrument_statuses:{instrument_id:?}"));
            CacheApi::new(self.cache).has_instrument_statuses(instrument_id)
        }

        fn has_instrument_close(&self, instrument_id: &InstrumentId) -> bool {
            self.record(format!("has_instrument_close:{instrument_id:?}"));
            CacheApi::new(self.cache).has_instrument_close(instrument_id)
        }

        fn has_bars(&self, bar_type: &BarType) -> bool {
            self.record(format!("has_bars:{bar_type:?}"));
            CacheApi::new(self.cache).has_bars(bar_type)
        }

        fn get_xrate(
            &self,
            venue: Venue,
            from_currency: Currency,
            to_currency: Currency,
            price_type: PriceType,
        ) -> Option<Decimal> {
            self.record(format!(
                "get_xrate:{venue:?}:{from_currency:?}:{to_currency:?}:{price_type:?}"
            ));
            CacheApi::new(self.cache).get_xrate(venue, from_currency, to_currency, price_type)
        }

        fn get_mark_xrate(&self, from_currency: Currency, to_currency: Currency) -> Option<f64> {
            self.record(format!("get_mark_xrate:{from_currency:?}:{to_currency:?}"));
            CacheApi::new(self.cache).get_mark_xrate(from_currency, to_currency)
        }

        fn yield_curve(&self, key: &str) -> Option<Box<dyn Fn(f64) -> f64>> {
            self.record(format!("yield_curve:{key:?}"));
            CacheApi::new(self.cache).yield_curve(key)
        }

        fn greeks(&self, instrument_id: &InstrumentId) -> Option<GreeksData> {
            self.record(format!("greeks:{instrument_id:?}"));
            CacheApi::new(self.cache).greeks(instrument_id)
        }

        fn option_greeks(&self, instrument_id: &InstrumentId) -> Option<OptionGreeks> {
            self.record(format!("option_greeks:{instrument_id:?}"));
            CacheApi::new(self.cache).option_greeks(instrument_id)
        }

        fn currency(&self, code: &Ustr) -> Option<Currency> {
            self.record(format!("currency:{code:?}"));
            CacheApi::new(self.cache).currency(code)
        }

        fn try_currency(&self, code: &Ustr) -> Result<Currency, CurrencyLookupError> {
            self.record(format!("try_currency:{code:?}"));
            CacheApi::new(self.cache).try_currency(code)
        }

        fn instrument(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny> {
            self.record(format!("instrument:{instrument_id:?}"));
            CacheApi::new(self.cache).instrument(instrument_id)
        }

        fn try_instrument(
            &self,
            instrument_id: &InstrumentId,
        ) -> Result<InstrumentAny, InstrumentLookupError> {
            self.record(format!("try_instrument:{instrument_id:?}"));
            CacheApi::new(self.cache).try_instrument(instrument_id)
        }

        fn instrument_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId> {
            self.record(format!("instrument_ids:{venue:?}"));
            CacheApi::new(self.cache).instrument_ids(venue)
        }

        fn instruments(&self, venue: &Venue, underlying: Option<&Ustr>) -> Vec<InstrumentAny> {
            self.record(format!("instruments:{venue:?}:{underlying:?}"));
            CacheApi::new(self.cache).instruments(venue, underlying)
        }

        fn instruments_by_parent(
            &self,
            venue: &Venue,
            root: &Ustr,
            class: InstrumentClass,
        ) -> Vec<InstrumentAny> {
            self.record(format!(
                "instruments_by_parent:{venue:?}:{root:?}:{class:?}"
            ));
            CacheApi::new(self.cache).instruments_by_parent(venue, root, class)
        }

        fn bar_types(
            &self,
            instrument_id: Option<&InstrumentId>,
            price_type: Option<&PriceType>,
            aggregation_source: AggregationSource,
        ) -> Vec<BarType> {
            self.record(format!(
                "bar_types:{instrument_id:?}:{price_type:?}:{aggregation_source:?}"
            ));
            CacheApi::new(self.cache).bar_types(instrument_id, price_type, aggregation_source)
        }

        fn synthetic(&self, instrument_id: &InstrumentId) -> Option<SyntheticInstrument> {
            self.record(format!("synthetic:{instrument_id:?}"));
            CacheApi::new(self.cache).synthetic(instrument_id)
        }

        fn try_synthetic(
            &self,
            instrument_id: &InstrumentId,
        ) -> Result<SyntheticInstrument, SyntheticInstrumentLookupError> {
            self.record(format!("try_synthetic:{instrument_id:?}"));
            CacheApi::new(self.cache).try_synthetic(instrument_id)
        }

        fn synthetic_ids(&self) -> Vec<InstrumentId> {
            self.record("synthetic_ids".to_string());
            CacheApi::new(self.cache).synthetic_ids()
        }

        fn synthetics(&self) -> Vec<SyntheticInstrument> {
            self.record("synthetics".to_string());
            CacheApi::new(self.cache).synthetics()
        }

        #[cfg(feature = "defi")]
        fn pool(&self, instrument_id: &InstrumentId) -> Option<Pool> {
            self.record(format!("pool:{instrument_id:?}"));
            CacheApi::new(self.cache).pool(instrument_id)
        }

        #[cfg(feature = "defi")]
        fn pool_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId> {
            self.record(format!("pool_ids:{venue:?}"));
            CacheApi::new(self.cache).pool_ids(venue)
        }

        #[cfg(feature = "defi")]
        fn pools(&self, venue: Option<&Venue>) -> Vec<Pool> {
            self.record(format!("pools:{venue:?}"));
            CacheApi::new(self.cache).pools(venue)
        }

        #[cfg(feature = "defi")]
        fn pool_profiler(&self, instrument_id: &InstrumentId) -> Option<PoolProfiler> {
            self.record(format!("pool_profiler:{instrument_id:?}"));
            CacheApi::new(self.cache).pool_profiler(instrument_id)
        }

        #[cfg(feature = "defi")]
        fn pool_profiler_ids(&self, venue: Option<&Venue>) -> Vec<InstrumentId> {
            self.record(format!("pool_profiler_ids:{venue:?}"));
            CacheApi::new(self.cache).pool_profiler_ids(venue)
        }

        #[cfg(feature = "defi")]
        fn pool_profilers(&self, venue: Option<&Venue>) -> Vec<PoolProfiler> {
            self.record(format!("pool_profilers:{venue:?}"));
            CacheApi::new(self.cache).pool_profilers(venue)
        }

        fn account(&self, account_id: &AccountId) -> Option<AccountAny> {
            self.record(format!("account:{account_id:?}"));
            CacheApi::new(self.cache).account(account_id)
        }

        fn try_account(&self, account_id: &AccountId) -> Result<AccountAny, AccountLookupError> {
            self.record(format!("try_account:{account_id:?}"));
            CacheApi::new(self.cache).try_account(account_id)
        }

        fn account_for_venue(&self, venue: &Venue) -> Option<AccountAny> {
            self.record(format!("account_for_venue:{venue:?}"));
            CacheApi::new(self.cache).account_for_venue(venue)
        }

        fn account_id(&self, venue: &Venue) -> Option<AccountId> {
            self.record(format!("account_id:{venue:?}"));
            CacheApi::new(self.cache).account_id(venue)
        }

        fn accounts(&self, account_id: &AccountId) -> Vec<AccountAny> {
            self.record(format!("accounts:{account_id:?}"));
            CacheApi::new(self.cache).accounts(account_id)
        }

        fn accounts_all(&self) -> Vec<AccountAny> {
            self.record("accounts_all".to_string());
            CacheApi::new(self.cache).accounts_all()
        }
    }

    struct PopulatedCache {
        cache: Cache,
        venue: Venue,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
        account_id: AccountId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        order_list_id: OrderListId,
        position_id: PositionId,
        exec_algorithm_id: ExecAlgorithmId,
        exec_spawn_id: ClientOrderId,
        bar_type: BarType,
        data_type: DataType,
        position: Position,
        older_quote: QuoteTick,
        latest_quote: QuoteTick,
        older_trade: TradeTick,
        latest_trade: TradeTick,
        older_mark_price: MarkPriceUpdate,
        latest_mark_price: MarkPriceUpdate,
        older_index_price: IndexPriceUpdate,
        latest_index_price: IndexPriceUpdate,
        older_funding_rate: FundingRateUpdate,
        latest_funding_rate: FundingRateUpdate,
        older_bar: Bar,
        latest_bar: Bar,
        older_custom: CustomData,
        latest_custom: CustomData,
    }

    fn build_populated_cache() -> PopulatedCache {
        let mut cache = Cache::default();
        let venue = Venue::from("SIM");
        let audusd = audusd_sim();
        let instrument_id = audusd.id;
        let strategy_id = StrategyId::from("S-API");
        let trader_id = TraderId::from("TRADER-001");
        let account_id = AccountId::from("SIM-001");
        let client_id = ClientId::from("SIM");
        let client_order_id = ClientOrderId::from("O-API-1");
        let venue_order_id = VenueOrderId::from("V-API-1");
        let order_list_id = OrderListId::new("OL-API-1");
        let position_id = PositionId::new("P-API-1");
        let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
        let exec_spawn_id = ClientOrderId::from("O-SPAWN-1");
        let bar_type = BarType::from("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL");

        cache.add("greeting", Bytes::from_static(b"hello")).unwrap();
        cache.add_currency(Currency::USD()).unwrap();
        cache.add_currency(Currency::AUD()).unwrap();
        let instrument = InstrumentAny::CurrencyPair(audusd);
        cache.add_instrument(instrument.clone()).unwrap();

        let synthetic = SyntheticInstrument::default();
        cache.add_synthetic(synthetic).unwrap();

        let account = AccountAny::from_events(&[AccountState::new(
            account_id,
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("100000.00 USD"),
                Money::from("0.00 USD"),
                Money::from("100000.00 USD"),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            Some(Currency::USD()),
        )])
        .unwrap();
        cache.add_account(account).unwrap();

        let book = OrderBook::new(instrument_id, BookType::L2_MBP);
        cache.add_order_book(book).unwrap();
        let own_book = OwnOrderBook::new(instrument_id);
        cache.add_own_order_book(own_book).unwrap();

        let older_quote = QuoteTick::new(
            instrument_id,
            Price::from("1.00000"),
            Price::from("1.00020"),
            Quantity::from("50000"),
            Quantity::from("50000"),
            UnixNanos::from(9),
            UnixNanos::from(9),
        );

        let latest_quote = QuoteTick::new(
            instrument_id,
            Price::from("1.00010"),
            Price::from("1.00030"),
            Quantity::from("100000"),
            Quantity::from("100000"),
            UnixNanos::from(10),
            UnixNanos::from(10),
        );

        cache.add_quote(older_quote).unwrap();
        cache.add_quote(latest_quote).unwrap();

        let older_trade = TradeTick::new(
            instrument_id,
            Price::from("1.00010"),
            Quantity::from("5000"),
            AggressorSide::Sell,
            TradeId::new("T-0"),
            UnixNanos::from(10),
            UnixNanos::from(10),
        );

        let latest_trade = TradeTick::new(
            instrument_id,
            Price::from("1.00020"),
            Quantity::from("10000"),
            AggressorSide::Buy,
            TradeId::new("T-1"),
            UnixNanos::from(11),
            UnixNanos::from(11),
        );

        cache.add_trade(older_trade).unwrap();
        cache.add_trade(latest_trade).unwrap();

        let older_mark_price = MarkPriceUpdate::new(
            instrument_id,
            Price::from("1.00015"),
            UnixNanos::from(11),
            UnixNanos::from(11),
        );

        let latest_mark_price = MarkPriceUpdate::new(
            instrument_id,
            Price::from("1.00025"),
            UnixNanos::from(12),
            UnixNanos::from(12),
        );

        cache.add_mark_price(older_mark_price).unwrap();
        cache.add_mark_price(latest_mark_price).unwrap();

        let older_index_price = IndexPriceUpdate::new(
            instrument_id,
            Price::from("1.00012"),
            UnixNanos::from(12),
            UnixNanos::from(12),
        );

        let latest_index_price = IndexPriceUpdate::new(
            instrument_id,
            Price::from("1.00022"),
            UnixNanos::from(13),
            UnixNanos::from(13),
        );

        cache.add_index_price(older_index_price).unwrap();
        cache.add_index_price(latest_index_price).unwrap();

        let older_funding_rate = FundingRateUpdate::new(
            instrument_id,
            dec!(0.00005),
            None,
            None,
            UnixNanos::from(13),
            UnixNanos::from(13),
        );

        let latest_funding_rate = FundingRateUpdate::new(
            instrument_id,
            dec!(0.0001),
            None,
            None,
            UnixNanos::from(14),
            UnixNanos::from(14),
        );

        cache.add_funding_rate(older_funding_rate).unwrap();
        cache.add_funding_rate(latest_funding_rate).unwrap();

        let status = InstrumentStatus::new(
            instrument_id,
            MarketStatusAction::Trading,
            UnixNanos::from(15),
            UnixNanos::from(15),
            None,
            None,
            None,
            None,
            None,
        );

        cache.add_instrument_status(status).unwrap();

        let close = InstrumentClose::new(
            instrument_id,
            Price::from("1.00040"),
            InstrumentCloseType::EndOfSession,
            UnixNanos::from(16),
            UnixNanos::from(16),
        );

        cache.add_instrument_close(close).unwrap();

        let older_bar = Bar::new(
            bar_type,
            Price::from("0.99990"),
            Price::from("1.00030"),
            Price::from("0.99980"),
            Price::from("1.00010"),
            Quantity::from("25000"),
            UnixNanos::from(16),
            UnixNanos::from(16),
        );

        let latest_bar = Bar::new(
            bar_type,
            Price::from("1.00000"),
            Price::from("1.00050"),
            Price::from("0.99990"),
            Price::from("1.00020"),
            Quantity::from("50000"),
            UnixNanos::from(17),
            UnixNanos::from(17),
        );

        cache.add_bar(older_bar).unwrap();
        cache.add_bar(latest_bar).unwrap();

        let custom_metadata = Params::new(IndexMap::from([("source".to_string(), json!("alpha"))]));
        let older_custom = stub_custom_data(
            1,
            17,
            Some(custom_metadata.clone()),
            Some("stream-1".to_string()),
        );
        let latest_custom =
            stub_custom_data(2, 18, Some(custom_metadata), Some("stream-1".to_string()));
        let data_type = latest_custom.data_type.clone();
        cache.add_custom_data(older_custom.clone());
        cache.add_custom_data(latest_custom.clone());

        cache.set_mark_xrate(Currency::AUD(), Currency::USD(), 1.0002);

        let curve = YieldCurve::new(
            "USD".to_string(),
            vec![0.25, 0.5, 1.0],
            vec![0.03, 0.04, 0.05],
            UnixNanos::from(19),
            UnixNanos::from(19),
        );

        cache.add_yield_curve(curve).unwrap();

        let greeks = GreeksData::new(
            instrument_id,
            true,
            1.0,
            20270315,
            30,
            0.1,
            1.0,
            0.0,
            1.0,
            0.05,
            0.01,
            0.2,
            0.05,
            0.01,
            OptionGreekValues {
                delta: 0.5,
                gamma: 0.02,
                vega: 0.1,
                theta: -0.03,
                rho: 0.01,
            },
            0.0,
            UnixNanos::from(20),
            UnixNanos::from(20),
        );

        cache.add_greeks(greeks).unwrap();

        let option_greeks = OptionGreeks {
            instrument_id,
            convention: GreeksConvention::BlackScholes,
            greeks: OptionGreekValues {
                delta: 0.55,
                gamma: 0.03,
                vega: 0.12,
                theta: -0.05,
                rho: 0.01,
            },
            mark_iv: Some(0.25),
            bid_iv: Some(0.24),
            ask_iv: Some(0.26),
            underlying_price: Some(1.0002),
            open_interest: Some(1000.0),
            ts_event: UnixNanos::from(21),
            ts_init: UnixNanos::from(21),
        };

        cache.add_option_greeks(option_greeks);

        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .order_list_id(order_list_id)
            .side(OrderSide::Buy)
            .price(Price::from("1.00000"))
            .quantity(Quantity::from("100000"))
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(exec_spawn_id);
        let mut order = builder.build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        order.apply(submitted).unwrap();

        let order_list = OrderList::new(
            order_list_id,
            instrument_id,
            strategy_id,
            vec![client_order_id],
            UnixNanos::from(22),
        );

        cache
            .add_order(order, Some(position_id), Some(client_id), false)
            .unwrap();
        let closed_child_id = ClientOrderId::from("O-API-CLOSED-CHILD");
        let mut closed_child_builder = OrderTestBuilder::new(OrderType::Limit);
        closed_child_builder
            .trader_id(trader_id)
            .strategy_id(StrategyId::from("S-CLOSED-CHILD"))
            .instrument_id(instrument_id)
            .client_order_id(closed_child_id)
            .side(OrderSide::Sell)
            .price(Price::from("1.00000"))
            .quantity(Quantity::from("50000"))
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(exec_spawn_id);
        let mut closed_child = closed_child_builder.build();
        let child_submitted = TestOrderEventStubs::submitted(&closed_child, account_id);
        closed_child.apply(child_submitted).unwrap();
        let child_fill = OrderFilledSpec::builder()
            .trader_id(trader_id)
            .strategy_id(StrategyId::from("S-CLOSED-CHILD"))
            .instrument_id(instrument_id)
            .client_order_id(closed_child_id)
            .venue_order_id(VenueOrderId::from("V-API-CLOSED-CHILD"))
            .account_id(account_id)
            .trade_id(TradeId::new("T-CHILD-FILL"))
            .order_side(OrderSide::Sell)
            .order_type(OrderType::Limit)
            .last_qty(Quantity::from("50000"))
            .last_px(Price::from("1.00000"))
            .currency(Currency::USD())
            .liquidity_side(LiquiditySide::Maker)
            .event_id(UUID4::new())
            .ts_event(UnixNanos::from(22))
            .ts_init(UnixNanos::from(22))
            .build();
        closed_child
            .apply(OrderEventAny::Filled(child_fill))
            .unwrap();
        cache
            .add_order(closed_child, None, Some(client_id), false)
            .unwrap();
        cache.add_order_list(order_list).unwrap();
        cache
            .add_venue_order_id(&client_order_id, &venue_order_id, false)
            .unwrap();

        let fill = OrderFilledSpec::builder()
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .trade_id(TradeId::new("T-FILL-1"))
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Limit)
            .last_qty(Quantity::from("100000"))
            .last_px(Price::from("1.00000"))
            .currency(Currency::USD())
            .liquidity_side(LiquiditySide::Maker)
            .event_id(UUID4::new())
            .ts_event(UnixNanos::from(23))
            .ts_init(UnixNanos::from(23))
            .position_id(position_id)
            .build();
        let position = Position::new(&instrument, fill);
        let second_fill = OrderFilledSpec::builder()
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .trade_id(TradeId::new("T-FILL-2"))
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Limit)
            .last_qty(Quantity::from("50000"))
            .last_px(Price::from("1.00020"))
            .currency(Currency::USD())
            .liquidity_side(LiquiditySide::Maker)
            .event_id(UUID4::new())
            .ts_event(UnixNanos::from(24))
            .ts_init(UnixNanos::from(24))
            .position_id(position_id)
            .build();
        let second_snapshot = Position::new(&instrument, second_fill);
        cache.add_position(&position, OmsType::Hedging).unwrap();
        cache.snapshot_position(&position).unwrap();
        cache.snapshot_position(&second_snapshot).unwrap();

        PopulatedCache {
            cache,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            client_order_id,
            venue_order_id,
            order_list_id,
            position_id,
            exec_algorithm_id,
            exec_spawn_id,
            bar_type,
            data_type,
            position,
            older_quote,
            latest_quote,
            older_trade,
            latest_trade,
            older_mark_price,
            latest_mark_price,
            older_index_price,
            latest_index_price,
            older_funding_rate,
            latest_funding_rate,
            older_bar,
            latest_bar,
            older_custom,
            latest_custom,
        }
    }

    #[rstest]
    fn test_cache_api_debug_preserves_native_and_marks_backend() {
        let cell = RefCell::new(Cache::default());
        let native_api = CacheApi::new(&cell);
        assert_eq!(
            format!("{native_api:?}"),
            format!("CacheApi {{ cache: {cell:?} }}")
        );

        let backend = RecordingCacheBackend::new(&cell);
        let backend_api = CacheApi::from_backend(&backend);
        assert_eq!(format!("{backend_api:?}"), "CacheApi { cache: Backend }");
    }

    #[rstest]
    fn test_cache_api_from_backend_supports_non_static_borrowed_backend_and_skips_native_borrow() {
        let cell = RefCell::new(Cache::default());
        let local_payload = String::from("ephemeral-payload");

        let fetched = {
            let backend = RecordingCacheBackend::with_override_get(&cell, local_payload.as_bytes());
            let _native_mut_guard = cell.borrow_mut();
            let api = CacheApi::from_backend(&backend);
            let value = api.get("ephemeral").unwrap();
            assert_eq!(backend.calls.borrow().as_slice(), &[r#"get:"ephemeral""#]);
            value
        };

        assert_eq!(fetched, Some(Bytes::from_static(b"ephemeral-payload")));

        let err_backend =
            RecordingCacheBackend::with_override_get_error(&cell, "backend unavailable");
        let err_api = CacheApi::from_backend(&err_backend);
        let err = err_api.get("valid-key").unwrap_err();
        assert_eq!(
            err.downcast_ref::<BackendGetError>(),
            Some(&BackendGetError("backend unavailable"))
        );
        assert_eq!(
            err_backend.calls.borrow().as_slice(),
            &[r#"get:"valid-key""#]
        );
    }

    #[rstest]
    fn test_cache_api_from_backend_dispatches_all_core_methods() {
        let PopulatedCache {
            cache,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            client_order_id,
            venue_order_id,
            order_list_id,
            position_id,
            exec_algorithm_id,
            exec_spawn_id,
            bar_type,
            data_type,
            position,
            older_quote,
            latest_quote,
            older_trade,
            latest_trade,
            older_mark_price,
            latest_mark_price,
            older_index_price,
            latest_index_price,
            older_funding_rate,
            latest_funding_rate,
            older_bar,
            latest_bar,
            older_custom,
            latest_custom,
        } = build_populated_cache();
        let synthetic_id = SyntheticInstrument::default().id;
        let usd = Ustr::from("USD");
        let root = Ustr::from("AUD");
        let cell = RefCell::new(cache);
        let backend = RecordingCacheBackend::new(&cell);
        let api = CacheApi::from_backend(&backend);

        assert_eq!(
            api.calculate_unrealized_pnl(&position),
            Some(Money::from("10.00 USD"))
        );
        assert_eq!(api.oms_type(&position_id), Some(OmsType::Hedging));
        assert_eq!(
            api.position_snapshot_bytes(&position_id).map(|v| v.len()),
            Some(2)
        );
        assert_eq!(api.position_snapshot_count(&position_id), 2);
        let snapshots = api.position_snapshots(Some(&position_id), Some(&account_id));
        assert_eq!(snapshots.len(), 2);
        let skipped_snapshots = api.position_snapshots_from(&position_id, 1);
        assert_eq!(skipped_snapshots, vec![snapshots[1].clone()]);
        assert_eq!(skipped_snapshots[0].quantity, Quantity::from("50000"));
        assert_eq!(skipped_snapshots[0].ts_opened, UnixNanos::from(24));
        assert!(
            api.position_snapshot_ids(&instrument_id)
                .contains(&position_id)
        );

        assert!(
            api.client_order_ids(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .contains(&client_order_id)
        );
        assert!(
            api.client_order_ids_open(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .is_empty()
        );
        assert!(
            api.client_order_ids_closed(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .is_empty()
        );
        assert!(
            api.client_order_ids_active_local(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .is_empty()
        );
        assert!(
            api.client_order_ids_emulated(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .is_empty()
        );
        assert!(
            api.client_order_ids_inflight(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .contains(&client_order_id)
        );

        assert!(
            api.position_ids(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .contains(&position_id)
        );
        assert!(
            api.position_open_ids(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .contains(&position_id)
        );
        assert!(
            api.position_closed_ids(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .is_empty()
        );

        assert!(api.strategy_ids().contains(&strategy_id));
        assert!(api.exec_algorithm_ids().contains(&exec_algorithm_id));

        assert!(api.order(&client_order_id).is_some());
        assert!(api.try_order(&client_order_id).is_ok());
        assert_eq!(api.orders_for_ids(&[client_order_id], &"ctx").len(), 1);
        assert_eq!(api.client_order_id(&venue_order_id), Some(client_order_id));
        assert_eq!(api.venue_order_id(&client_order_id), Some(venue_order_id));
        assert_eq!(api.client_id(&client_order_id), Some(ClientId::from("SIM")));

        assert_eq!(
            api.orders(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            )
            .len(),
            1
        );
        assert!(
            api.orders_open(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            )
            .is_empty()
        );
        assert!(
            api.orders_closed(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            )
            .is_empty()
        );
        assert!(
            api.orders_active_local(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            )
            .is_empty()
        );
        assert!(
            api.orders_emulated(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            )
            .is_empty()
        );
        assert_eq!(
            api.orders_inflight(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            )
            .len(),
            1
        );
        assert_eq!(api.orders_for_position(&position_id).len(), 1);

        assert!(api.order_exists(&client_order_id));
        assert!(!api.is_order_open(&client_order_id));
        assert!(!api.is_order_closed(&client_order_id));
        assert!(!api.is_order_active_local(&client_order_id));
        assert!(!api.is_order_emulated(&client_order_id));
        assert!(api.is_order_inflight(&client_order_id));
        assert!(!api.is_order_pending_cancel_local(&client_order_id));

        assert_eq!(
            api.orders_open_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            ),
            0
        );
        assert_eq!(
            api.orders_closed_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            ),
            0
        );
        assert_eq!(
            api.orders_active_local_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            ),
            0
        );
        assert_eq!(
            api.orders_emulated_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            ),
            0
        );
        assert_eq!(
            api.orders_inflight_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            ),
            1
        );
        assert_eq!(
            api.orders_total_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            ),
            1
        );

        assert!(!api.has_orders_open(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(OrderSide::Buy)
        ));
        assert!(!api.has_orders_closed(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(OrderSide::Buy)
        ));
        assert!(!api.has_orders_active_local(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(OrderSide::Buy)
        ));
        assert!(!api.has_orders_emulated(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(OrderSide::Buy)
        ));
        assert!(api.has_orders_inflight(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(OrderSide::Buy)
        ));
        assert!(api.has_orders(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(OrderSide::Buy)
        ));

        assert!(api.order_list(&order_list_id).is_some());
        assert!(api.try_order_list(&order_list_id).is_ok());
        assert_eq!(
            api.order_lists(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id)
            )
            .len(),
            1
        );
        assert!(api.order_list_exists(&order_list_id));

        assert_eq!(
            api.orders_for_exec_algorithm(
                &exec_algorithm_id,
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(OrderSide::Buy)
            )
            .len(),
            1
        );
        assert_eq!(api.orders_for_exec_spawn(&exec_spawn_id).len(), 2);
        assert_eq!(
            api.exec_spawn_total_quantity(&exec_spawn_id, false),
            Some(Quantity::from("150000"))
        );
        assert_eq!(
            api.exec_spawn_total_quantity(&exec_spawn_id, true),
            Some(Quantity::from("100000"))
        );
        assert_eq!(
            api.exec_spawn_total_filled_qty(&exec_spawn_id, false),
            Some(Quantity::from("50000"))
        );
        assert_eq!(
            api.exec_spawn_total_filled_qty(&exec_spawn_id, true),
            Some(Quantity::from("0"))
        );
        assert_eq!(
            api.exec_spawn_total_leaves_qty(&exec_spawn_id, false),
            Some(Quantity::from("100000"))
        );
        assert_eq!(
            api.exec_spawn_total_leaves_qty(&exec_spawn_id, true),
            Some(Quantity::from("100000"))
        );

        assert!(api.position(&position_id).is_some());
        assert!(api.try_position(&position_id).is_ok());
        assert!(api.position_for_order(&client_order_id).is_some());
        assert_eq!(api.position_id(&client_order_id), Some(position_id));
        assert_eq!(
            api.positions(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(PositionSide::Long)
            )
            .len(),
            1
        );
        assert_eq!(
            api.positions_open(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(PositionSide::Long)
            )
            .len(),
            1
        );
        assert!(
            api.positions_closed(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(PositionSide::Long)
            )
            .is_empty()
        );
        assert!(api.position_exists(&position_id));
        assert!(api.is_position_open(&position_id));
        assert!(!api.is_position_closed(&position_id));
        assert_eq!(
            api.positions_open_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(PositionSide::Long)
            ),
            1
        );
        assert_eq!(
            api.positions_closed_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(PositionSide::Long)
            ),
            0
        );
        assert_eq!(
            api.positions_total_count(
                Some(&venue),
                Some(&instrument_id),
                Some(&strategy_id),
                Some(&account_id),
                Some(PositionSide::Long)
            ),
            1
        );
        assert!(api.has_positions_open(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(PositionSide::Long)
        ));
        assert!(!api.has_positions_closed(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(PositionSide::Long)
        ));
        assert!(api.has_positions(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            Some(PositionSide::Long)
        ));
        assert_eq!(
            api.strategy_id_for_order(&client_order_id),
            Some(strategy_id)
        );
        assert_eq!(
            api.strategy_id_for_position(&position_id),
            Some(strategy_id)
        );

        assert_eq!(
            api.get("greeting").unwrap(),
            Some(Bytes::from_static(b"hello"))
        );
        assert_eq!(
            api.price(&instrument_id, PriceType::Bid),
            Some(Price::from("1.00010"))
        );
        assert_eq!(api.quotes(&instrument_id).unwrap().len(), 2);
        assert_eq!(api.trades(&instrument_id).unwrap().len(), 2);
        assert_eq!(api.mark_prices(&instrument_id).unwrap().len(), 2);
        assert_eq!(api.index_prices(&instrument_id).unwrap().len(), 2);
        assert_eq!(api.funding_rates(&instrument_id).unwrap().len(), 2);
        assert_eq!(api.instrument_statuses(&instrument_id).unwrap().len(), 1);
        assert_eq!(api.bars(&bar_type).unwrap().len(), 2);
        assert_eq!(api.custom_data_history(&data_type).len(), 2);
        assert_eq!(api.custom_data(&data_type), Some(latest_custom));
        assert_eq!(api.custom_data_at_index(&data_type, 1), Some(older_custom));

        assert!(api.order_book(&instrument_id).is_some());
        assert!(api.try_order_book(&instrument_id).is_ok());
        assert!(api.own_order_book(&instrument_id).is_some());
        assert!(api.try_own_order_book(&instrument_id).is_ok());

        assert_eq!(api.quote(&instrument_id), Some(latest_quote));
        assert_eq!(api.quote_at_index(&instrument_id, 1), Some(older_quote));
        assert_eq!(api.trade(&instrument_id), Some(latest_trade));
        assert_eq!(api.trade_at_index(&instrument_id, 1), Some(older_trade));
        assert_eq!(api.mark_price(&instrument_id), Some(latest_mark_price));
        assert_eq!(
            api.mark_price_at_index(&instrument_id, 1),
            Some(older_mark_price)
        );
        assert_eq!(api.index_price(&instrument_id), Some(latest_index_price));
        assert_eq!(
            api.index_price_at_index(&instrument_id, 1),
            Some(older_index_price)
        );
        assert_eq!(api.funding_rate(&instrument_id), Some(latest_funding_rate));
        assert_eq!(
            api.funding_rate_at_index(&instrument_id, 1),
            Some(older_funding_rate)
        );
        assert!(api.instrument_status(&instrument_id).is_some());
        assert!(api.instrument_close(&instrument_id).is_some());
        assert_eq!(api.bar(&bar_type), Some(latest_bar));
        assert_eq!(api.bar_at_index(&bar_type, 1), Some(older_bar));

        assert_eq!(api.book_update_count(&instrument_id), 0);
        assert_eq!(api.quote_count(&instrument_id), 2);
        assert_eq!(api.trade_count(&instrument_id), 2);
        assert_eq!(api.mark_price_count(&instrument_id), 2);
        assert_eq!(api.index_price_count(&instrument_id), 2);
        assert_eq!(api.funding_rate_count(&instrument_id), 2);
        assert_eq!(api.instrument_status_count(&instrument_id), 1);
        assert_eq!(api.bar_count(&bar_type), 2);

        assert!(api.has_order_book(&instrument_id));
        assert!(api.has_quotes(&instrument_id));
        assert!(api.has_trades(&instrument_id));
        assert!(api.has_mark_prices(&instrument_id));
        assert!(api.has_index_prices(&instrument_id));
        assert!(api.has_funding_rates(&instrument_id));
        assert!(api.has_instrument_statuses(&instrument_id));
        assert!(api.has_instrument_close(&instrument_id));
        assert!(api.has_bars(&bar_type));

        assert_eq!(
            api.get_xrate(venue, Currency::AUD(), Currency::USD(), PriceType::Bid),
            Some(Decimal::new(100_010, 5))
        );
        assert_eq!(
            api.get_mark_xrate(Currency::AUD(), Currency::USD()),
            Some(1.0002)
        );
        let curve = api.yield_curve("USD").expect("yield curve should exist");
        assert!((curve(1.0) - 0.05).abs() < 1e-12);
        assert!(api.greeks(&instrument_id).is_some());
        assert!(api.option_greeks(&instrument_id).is_some());

        assert_eq!(api.currency(&usd), Some(Currency::USD()));
        assert_eq!(api.try_currency(&usd).unwrap(), Currency::USD());
        assert!(api.instrument(&instrument_id).is_some());
        assert!(api.try_instrument(&instrument_id).is_ok());
        assert_eq!(api.instrument_ids(Some(&venue)), vec![instrument_id]);
        assert_eq!(api.instruments(&venue, None).len(), 1);
        assert!(api.instruments(&venue, Some(&root)).is_empty());
        assert!(
            api.instruments_by_parent(&venue, &root, InstrumentClass::Spot)
                .is_empty()
        );
        assert_eq!(
            api.bar_types(
                Some(&instrument_id),
                Some(&PriceType::Bid),
                AggregationSource::External
            ),
            vec![bar_type]
        );

        assert!(api.synthetic(&synthetic_id).is_some());
        assert!(api.try_synthetic(&synthetic_id).is_ok());
        assert_eq!(api.synthetic_ids(), vec![synthetic_id]);
        assert_eq!(api.synthetics().len(), 1);

        assert!(api.account(&account_id).is_some());
        assert!(api.try_account(&account_id).is_ok());
        assert!(api.account_for_venue(&venue).is_some());
        assert_eq!(api.account_id(&venue), Some(account_id));
        assert_eq!(api.accounts(&account_id).len(), 1);
        assert_eq!(api.accounts_all().len(), 1);

        // Verify all 10 Result-returning methods propagate backend errors intact
        let missing_order = ClientOrderId::from("O-MISSING");
        let missing_list = OrderListId::new("OL-MISSING");
        let missing_pos = PositionId::new("P-MISSING");
        let missing_inst = InstrumentId::from("MISSING.SIM");
        let missing_ccy = Ustr::from("ZZZ");
        let missing_acct = AccountId::from("SIM-MISSING");
        assert_eq!(
            api.try_order(&missing_order),
            Err(OrderLookupError::not_found(missing_order))
        );
        assert_eq!(
            api.try_order_list(&missing_list),
            Err(OrderListLookupError::not_found(missing_list))
        );
        assert_eq!(
            api.try_position(&missing_pos),
            Err(PositionLookupError::not_found(missing_pos))
        );
        let empty_key_err = api.get("").unwrap_err();
        let empty_key_msg = empty_key_err.to_string();
        assert!(empty_key_msg.contains("key"));
        assert!(empty_key_msg.contains("empty"));
        assert_eq!(
            api.try_order_book(&missing_inst),
            Err(OrderBookLookupError::not_found(missing_inst))
        );
        assert_eq!(
            api.try_own_order_book(&missing_inst),
            Err(OwnOrderBookLookupError::not_found(missing_inst))
        );
        assert_eq!(
            api.try_currency(&missing_ccy),
            Err(CurrencyLookupError::not_found(missing_ccy))
        );
        assert_eq!(
            api.try_instrument(&missing_inst),
            Err(InstrumentLookupError::not_found(missing_inst))
        );
        assert_eq!(
            api.try_synthetic(&missing_inst),
            Err(SyntheticInstrumentLookupError::not_found(missing_inst))
        );
        assert_eq!(
            api.try_account(&missing_acct),
            Err(AccountLookupError::not_found(missing_acct))
        );

        // Verify all 9 lookup methods preserve backend Access errors without converting to NotFound
        let access_err = |operation| ComponentAccessError::ReadConflict {
            resource: "cache",
            operation,
        };

        {
            let _borrow_guard = cell.borrow_mut();
            assert_eq!(
                api.try_order(&client_order_id),
                Err(OrderLookupError::Access(access_err("try_order")))
            );
            assert_eq!(
                api.try_order_list(&order_list_id),
                Err(OrderListLookupError::Access(access_err("try_order_list")))
            );
            assert_eq!(
                api.try_position(&position_id),
                Err(PositionLookupError::Access(access_err("try_position")))
            );
            assert_eq!(
                api.try_order_book(&instrument_id),
                Err(OrderBookLookupError::Access(access_err("try_order_book")))
            );
            assert_eq!(
                api.try_own_order_book(&instrument_id),
                Err(OwnOrderBookLookupError::Access(access_err(
                    "try_own_order_book"
                )))
            );
            assert_eq!(
                api.try_currency(&usd),
                Err(CurrencyLookupError::Access(access_err("try_currency")))
            );
            assert_eq!(
                api.try_instrument(&instrument_id),
                Err(InstrumentLookupError::Access(access_err("try_instrument")))
            );
            assert_eq!(
                api.try_synthetic(&synthetic_id),
                Err(SyntheticInstrumentLookupError::Access(access_err(
                    "try_synthetic"
                )))
            );
            assert_eq!(
                api.try_account(&account_id),
                Err(AccountLookupError::Access(access_err("try_account")))
            );
        }

        let f4 = format!(
            "{:?}:{:?}:{:?}:{:?}",
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
        );
        let f_ord = format!("{f4}:{:?}", Some(OrderSide::Buy));
        let f_pos = format!("{f4}:{:?}", Some(PositionSide::Long));
        let dt_topic = data_type.topic();
        let expected_calls = vec![
            format!("calculate_unrealized_pnl:{position_id}"),
            format!("oms_type:{position_id:?}"),
            format!("position_snapshot_bytes:{position_id:?}"),
            format!("position_snapshot_count:{position_id:?}"),
            format!(
                "position_snapshots:{:?}:{:?}",
                Some(&position_id),
                Some(&account_id)
            ),
            format!("position_snapshots_from:{position_id:?}:1"),
            format!("position_snapshot_ids:{instrument_id:?}"),
            format!("client_order_ids:{f4}"),
            format!("client_order_ids_open:{f4}"),
            format!("client_order_ids_closed:{f4}"),
            format!("client_order_ids_active_local:{f4}"),
            format!("client_order_ids_emulated:{f4}"),
            format!("client_order_ids_inflight:{f4}"),
            format!("position_ids:{f4}"),
            format!("position_open_ids:{f4}"),
            format!("position_closed_ids:{f4}"),
            "strategy_ids".to_string(),
            "exec_algorithm_ids".to_string(),
            format!("order:{client_order_id:?}"),
            format!("try_order:{client_order_id:?}"),
            format!("orders_for_ids:{:?}:ctx", &[client_order_id][..]),
            format!("client_order_id:{venue_order_id:?}"),
            format!("venue_order_id:{client_order_id:?}"),
            format!("client_id:{client_order_id:?}"),
            format!("orders:{f_ord}"),
            format!("orders_open:{f_ord}"),
            format!("orders_closed:{f_ord}"),
            format!("orders_active_local:{f_ord}"),
            format!("orders_emulated:{f_ord}"),
            format!("orders_inflight:{f_ord}"),
            format!("orders_for_position:{position_id:?}"),
            format!("order_exists:{client_order_id:?}"),
            format!("is_order_open:{client_order_id:?}"),
            format!("is_order_closed:{client_order_id:?}"),
            format!("is_order_active_local:{client_order_id:?}"),
            format!("is_order_emulated:{client_order_id:?}"),
            format!("is_order_inflight:{client_order_id:?}"),
            format!("is_order_pending_cancel_local:{client_order_id:?}"),
            format!("orders_open_count:{f_ord}"),
            format!("orders_closed_count:{f_ord}"),
            format!("orders_active_local_count:{f_ord}"),
            format!("orders_emulated_count:{f_ord}"),
            format!("orders_inflight_count:{f_ord}"),
            format!("orders_total_count:{f_ord}"),
            format!("has_orders_open:{f_ord}"),
            format!("has_orders_closed:{f_ord}"),
            format!("has_orders_active_local:{f_ord}"),
            format!("has_orders_emulated:{f_ord}"),
            format!("has_orders_inflight:{f_ord}"),
            format!("has_orders:{f_ord}"),
            format!("order_list:{order_list_id:?}"),
            format!("try_order_list:{order_list_id:?}"),
            format!("order_lists:{f4}"),
            format!("order_list_exists:{order_list_id:?}"),
            format!("orders_for_exec_algorithm:{exec_algorithm_id:?}:{f_ord}"),
            format!("orders_for_exec_spawn:{exec_spawn_id:?}"),
            format!("exec_spawn_total_quantity:{exec_spawn_id:?}:false"),
            format!("exec_spawn_total_quantity:{exec_spawn_id:?}:true"),
            format!("exec_spawn_total_filled_qty:{exec_spawn_id:?}:false"),
            format!("exec_spawn_total_filled_qty:{exec_spawn_id:?}:true"),
            format!("exec_spawn_total_leaves_qty:{exec_spawn_id:?}:false"),
            format!("exec_spawn_total_leaves_qty:{exec_spawn_id:?}:true"),
            format!("position:{position_id:?}"),
            format!("try_position:{position_id:?}"),
            format!("position_for_order:{client_order_id:?}"),
            format!("position_id:{client_order_id:?}"),
            format!("positions:{f_pos}"),
            format!("positions_open:{f_pos}"),
            format!("positions_closed:{f_pos}"),
            format!("position_exists:{position_id:?}"),
            format!("is_position_open:{position_id:?}"),
            format!("is_position_closed:{position_id:?}"),
            format!("positions_open_count:{f_pos}"),
            format!("positions_closed_count:{f_pos}"),
            format!("positions_total_count:{f_pos}"),
            format!("has_positions_open:{f_pos}"),
            format!("has_positions_closed:{f_pos}"),
            format!("has_positions:{f_pos}"),
            format!("strategy_id_for_order:{client_order_id:?}"),
            format!("strategy_id_for_position:{position_id:?}"),
            r#"get:"greeting""#.to_string(),
            format!("price:{instrument_id:?}:{:?}", PriceType::Bid),
            format!("quotes:{instrument_id:?}"),
            format!("trades:{instrument_id:?}"),
            format!("mark_prices:{instrument_id:?}"),
            format!("index_prices:{instrument_id:?}"),
            format!("funding_rates:{instrument_id:?}"),
            format!("instrument_statuses:{instrument_id:?}"),
            format!("bars:{bar_type:?}"),
            format!("custom_data_history:{dt_topic}"),
            format!("custom_data_at_index:{dt_topic}:0"),
            format!("custom_data_at_index:{dt_topic}:1"),
            format!("order_book:{instrument_id:?}"),
            format!("try_order_book:{instrument_id:?}"),
            format!("own_order_book:{instrument_id:?}"),
            format!("try_own_order_book:{instrument_id:?}"),
            format!("quote:{instrument_id:?}"),
            format!("quote_at_index:{instrument_id:?}:1"),
            format!("trade:{instrument_id:?}"),
            format!("trade_at_index:{instrument_id:?}:1"),
            format!("mark_price:{instrument_id:?}"),
            format!("mark_price_at_index:{instrument_id:?}:1"),
            format!("index_price:{instrument_id:?}"),
            format!("index_price_at_index:{instrument_id:?}:1"),
            format!("funding_rate:{instrument_id:?}"),
            format!("funding_rate_at_index:{instrument_id:?}:1"),
            format!("instrument_status:{instrument_id:?}"),
            format!("instrument_close:{instrument_id:?}"),
            format!("bar:{bar_type:?}"),
            format!("bar_at_index:{bar_type:?}:1"),
            format!("book_update_count:{instrument_id:?}"),
            format!("quote_count:{instrument_id:?}"),
            format!("trade_count:{instrument_id:?}"),
            format!("mark_price_count:{instrument_id:?}"),
            format!("index_price_count:{instrument_id:?}"),
            format!("funding_rate_count:{instrument_id:?}"),
            format!("instrument_status_count:{instrument_id:?}"),
            format!("bar_count:{bar_type:?}"),
            format!("has_order_book:{instrument_id:?}"),
            format!("has_quotes:{instrument_id:?}"),
            format!("has_trades:{instrument_id:?}"),
            format!("has_mark_prices:{instrument_id:?}"),
            format!("has_index_prices:{instrument_id:?}"),
            format!("has_funding_rates:{instrument_id:?}"),
            format!("has_instrument_statuses:{instrument_id:?}"),
            format!("has_instrument_close:{instrument_id:?}"),
            format!("has_bars:{bar_type:?}"),
            format!(
                "get_xrate:{venue:?}:{:?}:{:?}:{:?}",
                Currency::AUD(),
                Currency::USD(),
                PriceType::Bid
            ),
            format!("get_mark_xrate:{:?}:{:?}", Currency::AUD(), Currency::USD()),
            r#"yield_curve:"USD""#.to_string(),
            format!("greeks:{instrument_id:?}"),
            format!("option_greeks:{instrument_id:?}"),
            format!("currency:{usd:?}"),
            format!("try_currency:{usd:?}"),
            format!("instrument:{instrument_id:?}"),
            format!("try_instrument:{instrument_id:?}"),
            format!("instrument_ids:{:?}", Some(&venue)),
            format!("instruments:{venue:?}:{:?}", Option::<&Ustr>::None),
            format!("instruments:{venue:?}:{:?}", Some(&root)),
            format!(
                "instruments_by_parent:{venue:?}:{root:?}:{:?}",
                InstrumentClass::Spot
            ),
            format!(
                "bar_types:{:?}:{:?}:{:?}",
                Some(&instrument_id),
                Some(&PriceType::Bid),
                AggregationSource::External
            ),
            format!("synthetic:{synthetic_id:?}"),
            format!("try_synthetic:{synthetic_id:?}"),
            "synthetic_ids".to_string(),
            "synthetics".to_string(),
            format!("account:{account_id:?}"),
            format!("try_account:{account_id:?}"),
            format!("account_for_venue:{venue:?}"),
            format!("account_id:{venue:?}"),
            format!("accounts:{account_id:?}"),
            "accounts_all".to_string(),
            format!("try_order:{missing_order:?}"),
            format!("try_order_list:{missing_list:?}"),
            format!("try_position:{missing_pos:?}"),
            r#"get:"""#.to_string(),
            format!("try_order_book:{missing_inst:?}"),
            format!("try_own_order_book:{missing_inst:?}"),
            format!("try_currency:{missing_ccy:?}"),
            format!("try_instrument:{missing_inst:?}"),
            format!("try_synthetic:{missing_inst:?}"),
            format!("try_account:{missing_acct:?}"),
            format!("try_order:{client_order_id:?}"),
            format!("try_order_list:{order_list_id:?}"),
            format!("try_position:{position_id:?}"),
            format!("try_order_book:{instrument_id:?}"),
            format!("try_own_order_book:{instrument_id:?}"),
            format!("try_currency:{usd:?}"),
            format!("try_instrument:{instrument_id:?}"),
            format!("try_synthetic:{synthetic_id:?}"),
            format!("try_account:{account_id:?}"),
        ];
        assert_eq!(backend.calls.borrow().as_slice(), expected_calls.as_slice());
    }

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_cache_api_from_backend_dispatches_defi_methods() {
        let chain = Arc::new(chains::ETHEREUM.clone());

        let dex = Dex::new(
            chains::ETHEREUM.clone(),
            DexType::UniswapV3,
            "0x1F98431c8aD98523631AE4a59f267346ea31F984",
            0,
            AmmType::CLAMM,
            "PoolCreated(address,address,uint24,int24,address)",
            "Swap(address,address,int256,int256,uint160,uint128,int24)",
            "Mint(address,address,int24,int24,uint128,uint256,uint256)",
            "Burn(address,int24,int24,uint128,uint256,uint256)",
            "Collect(address,address,int24,int24,uint128,uint128)",
        );

        let token0 = Token::new(
            chain.clone(),
            "0xA0b86a33E6441b936662bb6B5d1F8Fb0E2b57A5D"
                .parse()
                .unwrap(),
            "Wrapped Ether".to_string(),
            "WETH".to_string(),
            18,
        );

        let token1 = Token::new(
            chain.clone(),
            "0xdAC17F958D2ee523a2206206994597C13D831ec7"
                .parse()
                .unwrap(),
            "Tether USD".to_string(),
            "USDT".to_string(),
            6,
        );

        let pool_address = "0x11b815efB8f581194ae79006d24E0d814B7697F6"
            .parse()
            .unwrap();
        let pool_identifier: PoolIdentifier = "0x11b815efB8f581194ae79006d24E0d814B7697F6"
            .parse()
            .unwrap();

        let pool = Pool::new(
            chain,
            Arc::new(dex),
            pool_address,
            pool_identifier,
            12_345_678,
            token0,
            token1,
            Some(3000),
            Some(60),
            UnixNanos::from(1_234_567_890_000_000_000_u64),
        );

        let instrument_id = pool.instrument_id;
        let venue = instrument_id.venue;
        let profiler = PoolProfiler::new(Arc::new(pool.clone()));

        let mut cache = Cache::default();
        cache.add_pool(pool).unwrap();
        cache.add_pool_profiler(profiler).unwrap();

        let cell = RefCell::new(cache);
        let backend = RecordingCacheBackend::new(&cell);
        let api = CacheApi::from_backend(&backend);

        assert!(api.pool(&instrument_id).is_some());
        assert_eq!(api.pool_ids(Some(&venue)), vec![instrument_id]);
        assert_eq!(api.pools(Some(&venue)).len(), 1);
        assert!(api.pool_profiler(&instrument_id).is_some());
        assert_eq!(api.pool_profiler_ids(Some(&venue)), vec![instrument_id]);
        assert_eq!(api.pool_profilers(Some(&venue)).len(), 1);

        let expected = vec![
            format!("pool:{instrument_id:?}"),
            format!("pool_ids:{:?}", Some(&venue)),
            format!("pools:{:?}", Some(&venue)),
            format!("pool_profiler:{instrument_id:?}"),
            format!("pool_profiler_ids:{:?}", Some(&venue)),
            format!("pool_profilers:{:?}", Some(&venue)),
        ];
        assert_eq!(backend.calls.borrow().as_slice(), expected.as_slice());
    }

    #[rstest]
    fn test_core_free_actor_cache_binding_uses_standalone_backend() {
        struct StandaloneCacheActor<'a> {
            backend: RecordingCacheBackend<'a>,
        }

        impl DataActor for StandaloneCacheActor<'_> {}

        impl DataActorCacheBinding for StandaloneCacheActor<'_> {
            fn binding_cache(&self) -> CacheApi<'_> {
                CacheApi::from_backend(&self.backend)
            }
        }

        let mut cache = Cache::default();
        cache
            .add("greeting", Bytes::from_static(b"standalone"))
            .unwrap();
        cache.add_currency(Currency::USD()).unwrap();
        let custom = stub_custom_data(1, 42, None, None);
        let data_type = custom.data_type.clone();
        cache.add_custom_data(custom);

        let cell = RefCell::new(cache);

        let actor = StandaloneCacheActor {
            backend: RecordingCacheBackend::new(&cell),
        };

        let _: &dyn CacheModuleApiBackend = &actor.backend;

        assert_eq!(
            actor.cache().get("greeting").unwrap(),
            Some(Bytes::from_static(b"standalone"))
        );
        assert_eq!(
            actor.cache().currency(&Ustr::from("USD")),
            Some(Currency::USD())
        );
        assert!(actor.cache().custom_data(&data_type).is_some());
        assert_eq!(
            actor.backend.calls.borrow().as_slice(),
            &[
                r#"get:"greeting""#.to_string(),
                format!("currency:{:?}", Ustr::from("USD")),
                format!("custom_data_at_index:{}:0", data_type.topic()),
            ]
        );
    }
}
