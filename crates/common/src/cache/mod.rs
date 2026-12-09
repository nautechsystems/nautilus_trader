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

//! In-memory cache for market and execution data, with optional persistent backing.
//!
//! Provides methods to load, query, and update cached data such as instruments, orders, and prices.
//!
//! # Persistence policy
//!
//! Cache operations complete valid in-memory changes independently of optional persistence. All cache
//! writes, including indexes, snapshots, component state, heartbeats, and purge deletions, log
//! persistence failures at `ERROR` without propagating them or interrupting event and command
//! processing. Validation and in-memory errors still propagate, including DeFi currency integrity
//! errors reported by a backing database. The cache also propagates read, restoration, and explicit
//! database flush errors returned by its backing.
//!
//! A successful cache call confirms the cache operation, not queue admission or durable storage.
//! For queued backings, database writes can fail after the cache call returns. Both enqueue and
//! downstream write failures are logged as persistence failures.
//!
//! The node or backtest `shutdown_on_error` setting requests a normal shutdown on Rust error logs
//! emitted after the runtime starts, including persistence failures. It does not abort the process
//! or roll back the current operation. Error-triggered shutdown handling is disabled before final
//! component-state saves, which still follow this best-effort policy.

pub mod config;
pub mod database;
pub mod fifo;
pub mod quote;
pub mod refs;

mod api;
mod bounded;
mod error;
mod filter;
mod index;
mod position;
mod view;

#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::{Ordering, Reverse},
    fmt::{Debug, Display},
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

use ahash::{AHashMap, AHashSet};
pub use api::CacheApi; // Re-export
use bounded::BoundedVecDeque;
use bytes::Bytes;
pub use config::CacheConfig; // Re-export
use database::{
    CacheDatabaseAdapter, CacheMap, POSITION_OMS_KEY_PREFIX, register_loaded_currencies,
};
pub use error::{
    ACCOUNT_NOT_FOUND, AccountLookupError, CURRENCY_NOT_FOUND, CurrencyLookupError,
    INSTRUMENT_NOT_FOUND, InstrumentLookupError, ORDER_BOOK_NOT_FOUND, ORDER_LIST_NOT_FOUND,
    ORDER_NOT_FOUND, OWN_ORDER_BOOK_NOT_FOUND, OrderBookLookupError, OrderListLookupError,
    OrderLookupError, OwnOrderBookLookupError, POSITION_NOT_FOUND, PositionLookupError,
    SYNTHETIC_INSTRUMENT_NOT_FOUND, SyntheticInstrumentLookupError, VenueOrderIdOwnershipError,
};
use filter::{FilterSources, intersect_pair_or_many};
use index::CacheIndex;
use indexmap::IndexMap;
use nautilus_core::{
    DurationNanos, SharedCell, UnixNanos,
    correctness::{
        check_key_not_in_map, check_predicate_false, check_slice_not_empty, check_valid_string_utf8,
    },
};
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{
        Bar, BarType, CustomData, DataType, FundingRateUpdate, GreeksData, IndexPriceUpdate,
        InstrumentClose, InstrumentStatus, MarkPriceUpdate, QuoteTick, TradeTick, YieldCurve,
        option_chain::OptionGreeks,
    },
    enums::{
        AggregationSource, ContingencyType, InstrumentClass, InstrumentCloseType, OmsType,
        OrderSide, PositionSide, PriceType,
    },
    events::{AccountState, OrderEventAny, OrderFilled, PositionAdjusted},
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId,
        PositionId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, SyntheticInstrument},
    orderbook::{
        OrderBook,
        own::{OwnOrderBook, should_handle_own_book_order},
    },
    orders::{Order, OrderAny, OrderError, OrderList},
    position::{Position, PositionFillOutcome, PositionReplayEvent},
    types::{
        Currency, ERROR_PRICE, Money, Price, Quantity,
        fixed::{FIXED_PRECISION, MAX_FLOAT_PRECISION, check_fixed_precision},
        price::PriceRaw,
    },
};
pub use position::CacheSnapshotRef;
use position::PositionSnapshotFrame;
pub use refs::{AccountRef, AccountRefMut, OrderRef, OrderRefMut, PositionRef, PositionRefMut};
use rust_decimal::Decimal;
use ustr::Ustr;
pub use view::CacheView; // Re-export

#[cfg(feature = "defi")]
use crate::defi::cache::IntegrityError;
use crate::xrate::{get_exchange_rate, get_exchange_rate_with_alternates};

/// A common in-memory `Cache` for market and execution related data.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.common", unsendable)
)]
pub struct Cache {
    config: CacheConfig,
    index: CacheIndex,
    database: Option<Box<dyn CacheDatabaseAdapter>>,
    general: AHashMap<String, Bytes>,
    currencies: AHashMap<Ustr, Currency>,
    instruments: AHashMap<InstrumentId, InstrumentAny>,
    instrument_closes: AHashMap<InstrumentId, InstrumentClose>,
    synthetics: AHashMap<InstrumentId, SyntheticInstrument>,
    books: AHashMap<InstrumentId, OrderBook>,
    own_books: AHashMap<InstrumentId, OwnOrderBook>,
    quotes: AHashMap<InstrumentId, BoundedVecDeque<QuoteTick>>,
    trades: AHashMap<InstrumentId, BoundedVecDeque<TradeTick>>,
    mark_xrates: AHashMap<(Currency, Currency), f64>,
    mark_prices: AHashMap<InstrumentId, BoundedVecDeque<MarkPriceUpdate>>,
    index_prices: AHashMap<InstrumentId, BoundedVecDeque<IndexPriceUpdate>>,
    funding_rates: AHashMap<InstrumentId, BoundedVecDeque<FundingRateUpdate>>,
    instrument_statuses: AHashMap<InstrumentId, BoundedVecDeque<InstrumentStatus>>,
    bars: AHashMap<BarType, BoundedVecDeque<Bar>>,
    custom_data: AHashMap<DataType, BoundedVecDeque<CustomData>>,
    greeks: AHashMap<InstrumentId, GreeksData>,
    option_greeks: AHashMap<InstrumentId, OptionGreeks>,
    yield_curves: AHashMap<String, YieldCurve>,
    external_order_claims: AHashMap<InstrumentId, StrategyId>,
    client_accounts: AHashMap<ClientId, AccountId>,
    client_execution_settings: AHashMap<ClientId, (Venue, OmsType)>,
    client_routes: AHashMap<Venue, ClientId>,
    default_client_id: Option<ClientId>,
    strategy_oms_types: AHashMap<StrategyId, OmsType>,
    external_data_clients: AHashSet<ClientId>,
    external_exec_clients: AHashSet<ClientId>,
    accounts: AHashMap<AccountId, SharedCell<AccountAny>>,
    orders: AHashMap<ClientOrderId, SharedCell<OrderAny>>,
    orders_dispatched: AHashSet<ClientOrderId>,
    order_lists: AHashMap<OrderListId, OrderList>,
    positions: AHashMap<PositionId, SharedCell<Position>>,
    position_snapshots: AHashMap<PositionId, Vec<PositionSnapshotFrame>>,
    position_snapshot_revisions: AHashMap<PositionId, u64>,
    #[cfg(feature = "defi")]
    pub(crate) defi: crate::defi::cache::DefiCache,
}

impl Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Cache))
            .field("config", &self.config)
            .field("index", &self.index)
            .field("general", &self.general)
            .field("currencies", &self.currencies)
            .field("instruments", &self.instruments)
            .field("synthetics", &self.synthetics)
            .field("books", &self.books)
            .field("own_books", &self.own_books)
            .field("quotes", &self.quotes)
            .field("trades", &self.trades)
            .field("mark_xrates", &self.mark_xrates)
            .field("mark_prices", &self.mark_prices)
            .field("index_prices", &self.index_prices)
            .field("funding_rates", &self.funding_rates)
            .field("instrument_statuses", &self.instrument_statuses)
            .field("instrument_closes", &self.instrument_closes)
            .field("bars", &self.bars)
            .field("custom_data", &self.custom_data)
            .field("greeks", &self.greeks)
            .field("option_greeks", &self.option_greeks)
            .field("yield_curves", &self.yield_curves)
            .field("external_order_claims", &self.external_order_claims)
            .field("client_accounts", &self.client_accounts)
            .field("client_execution_settings", &self.client_execution_settings)
            .field("client_routes", &self.client_routes)
            .field("strategy_oms_types", &self.strategy_oms_types)
            .field("default_client_id", &self.default_client_id)
            .field("external_data_clients", &self.external_data_clients)
            .field("external_exec_clients", &self.external_exec_clients)
            .field("accounts", &self.accounts)
            .field("orders", &self.orders)
            .field("orders_dispatched", &self.orders_dispatched)
            .field("order_lists", &self.order_lists)
            .field("positions", &self.positions)
            .field("position_snapshots", &self.position_snapshots)
            .finish()
    }
}

impl Default for Cache {
    /// Creates a new default [`Cache`] instance.
    fn default() -> Self {
        Self::new(Some(CacheConfig::default()), None)
    }
}

impl Cache {
    /// Creates a new [`Cache`] instance with optional configuration and database adapter.
    #[must_use]
    /// # Note
    ///
    /// Uses provided `CacheConfig` or defaults, and optional `CacheDatabaseAdapter` for persistence.
    ///
    /// # Panics
    ///
    /// Panics if the cache config has a tick or bar capacity outside `[1, 1_000_000]`.
    pub fn new(
        config: Option<CacheConfig>,
        database: Option<Box<dyn CacheDatabaseAdapter>>,
    ) -> Self {
        Self::try_new(config, database).expect("invalid `CacheConfig`")
    }

    /// Creates a new [`Cache`] instance with optional configuration and database adapter.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache configuration is invalid.
    pub fn try_new(
        config: Option<CacheConfig>,
        database: Option<Box<dyn CacheDatabaseAdapter>>,
    ) -> crate::config::ConfigResult<Self> {
        let config = config.unwrap_or_default();
        config.validate()?;

        Ok(Self {
            config,
            index: CacheIndex::default(),
            database,
            general: AHashMap::new(),
            currencies: AHashMap::new(),
            instruments: AHashMap::new(),
            instrument_closes: AHashMap::new(),
            synthetics: AHashMap::new(),
            books: AHashMap::new(),
            own_books: AHashMap::new(),
            quotes: AHashMap::new(),
            trades: AHashMap::new(),
            mark_xrates: AHashMap::new(),
            mark_prices: AHashMap::new(),
            index_prices: AHashMap::new(),
            funding_rates: AHashMap::new(),
            instrument_statuses: AHashMap::new(),
            bars: AHashMap::new(),
            custom_data: AHashMap::new(),
            greeks: AHashMap::new(),
            option_greeks: AHashMap::new(),
            yield_curves: AHashMap::new(),
            external_order_claims: AHashMap::new(),
            client_accounts: AHashMap::new(),
            client_execution_settings: AHashMap::new(),
            client_routes: AHashMap::new(),
            default_client_id: None,
            strategy_oms_types: AHashMap::new(),
            external_data_clients: AHashSet::new(),
            external_exec_clients: AHashSet::new(),
            accounts: AHashMap::new(),
            orders: AHashMap::new(),
            orders_dispatched: AHashSet::new(),
            order_lists: AHashMap::new(),
            positions: AHashMap::new(),
            position_snapshots: AHashMap::new(),
            position_snapshot_revisions: AHashMap::new(),
            #[cfg(feature = "defi")]
            defi: crate::defi::cache::DefiCache::default(),
        })
    }

    /// Returns the cache instances memory address.
    #[must_use]
    pub fn memory_address(&self) -> String {
        format!("{:?}", std::ptr::from_ref(self))
    }

    /// Returns the strategy claiming external orders for `instrument_id`.
    #[must_use]
    pub fn external_order_claim(&self, instrument_id: &InstrumentId) -> Option<StrategyId> {
        self.external_order_claims.get(instrument_id).copied()
    }

    /// Returns instrument IDs with an external order claim.
    ///
    /// Passing `Some(strategy_id)` filters the result to claims owned by that strategy. Passing
    /// `None` returns every claimed instrument ID.
    #[must_use]
    pub fn external_order_claim_instrument_ids(
        &self,
        strategy_id: Option<StrategyId>,
    ) -> AHashSet<InstrumentId> {
        self.external_order_claims
            .iter()
            .filter_map(|(instrument_id, owner)| {
                strategy_id
                    .is_none_or(|strategy_id| *owner == strategy_id)
                    .then_some(*instrument_id)
            })
            .collect()
    }

    /// Replaces the external order claims owned by `strategy_id`.
    ///
    /// External orders, fills, and materialized reconciliation activity for matching instrument
    /// IDs are assigned to the strategy. Existing claims owned by other strategies are preserved.
    ///
    /// The operation is atomic: either every requested instrument is claimed or the cache is
    /// unchanged. Passing an empty slice clears all claims owned by the strategy.
    ///
    /// # Errors
    ///
    /// Returns an error if an instrument is repeated or claimed by another strategy.
    pub fn set_external_order_claims(
        &mut self,
        strategy_id: StrategyId,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<()> {
        let mut requested = AHashSet::with_capacity(instrument_ids.len());
        for instrument_id in instrument_ids {
            if !requested.insert(*instrument_id) {
                anyhow::bail!(
                    "External order claim for {instrument_id} appears more than once for {strategy_id}"
                );
            }

            if let Some(existing) = self.external_order_claims.get(instrument_id)
                && *existing != strategy_id
            {
                anyhow::bail!(
                    "External order claim for {instrument_id} already exists for {existing}"
                );
            }
        }

        self.external_order_claims
            .retain(|_, owner| *owner != strategy_id);
        self.external_order_claims.extend(
            requested
                .into_iter()
                .map(|instrument_id| (instrument_id, strategy_id)),
        );

        Ok(())
    }

    /// Adds external order claims for `strategy_id` without replacing its existing claims.
    ///
    /// # Errors
    ///
    /// Returns an error if an instrument is repeated or already has a claim.
    pub fn register_external_order_claims(
        &mut self,
        strategy_id: StrategyId,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<()> {
        let mut requested = AHashSet::with_capacity(instrument_ids.len());
        for instrument_id in instrument_ids {
            if !requested.insert(*instrument_id) {
                anyhow::bail!(
                    "External order claim for {instrument_id} appears more than once for {strategy_id}"
                );
            }

            if let Some(existing) = self.external_order_claims.get(instrument_id) {
                anyhow::bail!(
                    "External order claim for {instrument_id} already exists for {existing}"
                );
            }
        }

        self.external_order_claims.extend(
            requested
                .into_iter()
                .map(|instrument_id| (instrument_id, strategy_id)),
        );

        Ok(())
    }

    /// Returns the account ID registered for the execution client `client_id`.
    ///
    /// The registration does not depend on account issuers or client names. The account itself
    /// may not be cached yet, for example before the client reports its first account state.
    #[must_use]
    pub fn account_id_for_client(&self, client_id: &ClientId) -> Option<&AccountId> {
        self.client_accounts.get(client_id)
    }

    /// Iterates over registered execution clients and their account IDs in arbitrary order.
    pub fn client_accounts(&self) -> impl ExactSizeIterator<Item = (&ClientId, &AccountId)> {
        self.client_accounts.iter()
    }

    /// Iterates over registered execution clients, their venues, and OMS types in arbitrary order.
    pub fn client_execution_settings(
        &self,
    ) -> impl ExactSizeIterator<Item = (ClientId, Venue, OmsType)> + '_ {
        self.client_execution_settings
            .iter()
            .map(|(&client_id, &(venue, oms_type))| (client_id, venue, oms_type))
    }

    /// Iterates over strategy OMS overrides in arbitrary order.
    pub fn strategy_oms_types(&self) -> impl ExactSizeIterator<Item = (&StrategyId, &OmsType)> {
        self.strategy_oms_types.iter()
    }

    /// Returns the sole registered execution client for the account and optional venue.
    #[must_use]
    pub fn unique_client_id_for_account(
        &self,
        account_id: AccountId,
        venue: Option<Venue>,
    ) -> Option<ClientId> {
        let mut clients = self.client_accounts.iter().filter(|(client_id, account)| {
            **account == account_id
                && venue.is_none_or(|venue| {
                    self.client_execution_settings
                        .get(client_id)
                        .is_some_and(|(registered, _)| *registered == venue)
                })
        });

        let (&client_id, _) = clients.next()?;
        clients.next().is_none().then_some(client_id)
    }

    /// Registers `account_id` as the account of the execution client `client_id`, replacing any
    /// previous registration for the client.
    ///
    /// Registrations survive [`Self::clear_index`] and [`Self::reset`].
    pub fn add_client_account(&mut self, client_id: ClientId, account_id: AccountId) {
        self.client_accounts.insert(client_id, account_id);
    }

    /// Removes the account registration of the execution client `client_id`.
    pub fn remove_client_account(&mut self, client_id: &ClientId) {
        self.client_accounts.remove(client_id);
        self.client_execution_settings.remove(client_id);
    }

    /// Registers an execution client's venue and OMS type.
    pub fn add_client_execution_settings(
        &mut self,
        client_id: ClientId,
        venue: Venue,
        oms_type: OmsType,
    ) {
        self.client_execution_settings
            .insert(client_id, (venue, oms_type));
    }

    /// Sets the OMS override for a strategy. `Unspecified` clears the override.
    pub fn set_strategy_oms_type(&mut self, strategy_id: StrategyId, oms_type: OmsType) {
        if oms_type == OmsType::Unspecified {
            self.strategy_oms_types.remove(&strategy_id);
        } else {
            self.strategy_oms_types.insert(strategy_id, oms_type);
        }
    }

    /// Resolves the strategy's current OMS type for the supplied execution client.
    ///
    /// A strategy override takes precedence. Without an override or a registered client,
    /// execution defaults to netting. EXTERNAL uses netting for clients with unspecified OMS.
    #[must_use]
    pub fn resolve_oms_type(
        &self,
        strategy_id: StrategyId,
        client_id: Option<ClientId>,
    ) -> OmsType {
        self.resolve_oms_type_with_fallback(strategy_id, || {
            client_id
                .as_ref()
                .and_then(|id| self.client_execution_settings.get(id))
                .map_or(OmsType::Netting, |(_, oms_type)| *oms_type)
        })
    }

    /// Resolves an OMS override before consulting the caller's fallback.
    /// EXTERNAL uses netting when the fallback reports unspecified OMS.
    #[must_use]
    pub fn resolve_oms_type_with_fallback(
        &self,
        strategy_id: StrategyId,
        fallback: impl FnOnce() -> OmsType,
    ) -> OmsType {
        let oms_type = self
            .strategy_oms_types
            .get(&strategy_id)
            .copied()
            .unwrap_or_else(fallback);

        if oms_type == OmsType::Unspecified && strategy_id.is_external() {
            OmsType::Netting
        } else {
            oms_type
        }
    }

    /// Returns the execution client registered as the route for `venue`, else the default client.
    #[must_use]
    pub fn client_id_for_venue(&self, venue: &Venue) -> Option<&ClientId> {
        self.client_route_for_venue(venue)
            .or(self.default_client_id.as_ref())
    }

    /// Returns the execution client registered as the route for `venue`, if one exists.
    #[must_use]
    pub fn client_route_for_venue(&self, venue: &Venue) -> Option<&ClientId> {
        self.client_routes.get(venue)
    }

    /// Iterates over explicit venue routes in arbitrary order.
    pub fn client_routes(&self) -> impl ExactSizeIterator<Item = (&Venue, &ClientId)> {
        self.client_routes.iter()
    }

    /// Returns the fallback execution client for venues without an explicit route.
    #[must_use]
    pub const fn default_client_id(&self) -> Option<ClientId> {
        self.default_client_id
    }

    /// Registers the execution client `client_id` as the route for commands on `venue`, replacing
    /// any previous route for the venue.
    ///
    /// Routes and the default client survive [`Self::clear_index`] and [`Self::reset`].
    pub fn add_client_route(&mut self, client_id: ClientId, venue: Venue) {
        self.client_routes.insert(venue, client_id);
    }

    /// Registers the execution client `client_id` as the default route for venues without a
    /// route, replacing any previous default.
    pub fn set_default_client(&mut self, client_id: ClientId) {
        self.default_client_id = Some(client_id);
    }

    /// Removes the venue routes and default route of the execution client `client_id`.
    pub fn remove_client_routes(&mut self, client_id: &ClientId) {
        self.client_routes.retain(|_, routed| routed != client_id);
        if self.default_client_id.as_ref() == Some(client_id) {
            self.default_client_id = None;
        }
    }

    /// Returns whether `client_id` is registered as an external data client, whose commands
    /// are published for another process to execute.
    #[must_use]
    pub fn is_external_data_client(&self, client_id: &ClientId) -> bool {
        self.external_data_clients.contains(client_id)
    }

    /// Returns whether any external data clients are registered.
    #[must_use]
    pub fn has_external_data_clients(&self) -> bool {
        !self.external_data_clients.is_empty()
    }

    /// Iterates over external data client IDs in arbitrary order.
    pub fn external_data_client_ids(&self) -> impl ExactSizeIterator<Item = &ClientId> {
        self.external_data_clients.iter()
    }

    /// Registers `client_id` as an external data client.
    ///
    /// Registrations survive [`Self::clear_index`] and [`Self::reset`].
    pub fn add_external_data_client(&mut self, client_id: ClientId) {
        self.external_data_clients.insert(client_id);
    }

    /// Returns whether `client_id` is registered as an external execution client, whose commands
    /// are published for another process to execute.
    #[must_use]
    pub fn is_external_exec_client(&self, client_id: &ClientId) -> bool {
        self.external_exec_clients.contains(client_id)
    }

    /// Iterates over external execution client IDs in arbitrary order.
    pub fn external_exec_client_ids(&self) -> impl ExactSizeIterator<Item = &ClientId> {
        self.external_exec_clients.iter()
    }

    /// Registers `client_id` as an external execution client.
    ///
    /// Registrations survive [`Self::clear_index`] and [`Self::reset`].
    pub fn add_external_exec_client(&mut self, client_id: ClientId) {
        self.external_exec_clients.insert(client_id);
    }

    /// Sets the cache database adapter for persistence.
    ///
    /// This allows setting or replacing the database adapter after cache construction.
    pub fn set_database(&mut self, database: Box<dyn CacheDatabaseAdapter>) {
        let type_name = std::any::type_name_of_val(&*database);
        log::info!("Cache database adapter set: {type_name}");
        self.database = Some(database);
    }

    // -- COMMANDS --------------------------------------------------------------------------------

    /// Clears and reloads general entries from the database into the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading general cache data fails.
    pub fn cache_general(&mut self) -> anyhow::Result<()> {
        self.general = match &mut self.database {
            Some(db) => db.load()?,
            None => AHashMap::new(),
        };

        log::info!(
            "Cached {} general object(s) from database",
            self.general.len()
        );
        Ok(())
    }

    /// Loads all core caches from the database.
    ///
    /// The loaded instrument closes, Greeks, and yield curves replace their corresponding maps in
    /// memory, including values added directly before the persistent cache is loaded.
    ///
    /// # Errors
    ///
    /// Returns an error if loading cache data fails or a loaded yield curve fails
    /// [`YieldCurve::validate`].
    pub async fn cache_all(&mut self) -> anyhow::Result<()> {
        self.cache_all_inner(false).await
    }

    /// Reloads general and core cache data, clearing existing indexes after the reads succeed.
    ///
    /// Call [`Self::build_index`] to rebuild the entity indexes after a successful reload.
    ///
    /// # Errors
    ///
    /// Returns an error if any read or cache data validation fails.
    pub async fn reload(&mut self) -> anyhow::Result<()> {
        self.cache_all_inner(true).await
    }

    async fn cache_all_inner(&mut self, reload_general: bool) -> anyhow::Result<()> {
        let (general, mut cache_map, order_indexes) = match &self.database {
            Some(db) => {
                let (general, cache_map) = db.load_for_recovery(false).await?;
                let order_indexes = db.load_order_indexes().await?;

                (general, cache_map, Some(order_indexes))
            }
            None => (AHashMap::new(), CacheMap::default(), None),
        };

        for curve in cache_map.yield_curves.values() {
            curve.validate()?;
        }

        // An adapter registers the loaded currencies before decoding their dependents; repeating
        // it here keeps the cached map consistent with the registry whatever the adapter did.
        register_loaded_currencies(&mut cache_map.currencies)?;

        if reload_general {
            self.clear_index();
            self.general = general;
        } else if self.database.is_some() {
            self.replace_position_oms(general);
        }

        #[cfg(feature = "defi")]
        self.defi.restore_currencies(&cache_map.currencies);

        self.currencies = cache_map.currencies;
        self.instruments = cache_map.instruments;
        self.instrument_closes = cache_map.instrument_closes;
        self.synthetics = cache_map.synthetics;
        self.greeks = cache_map.greeks;
        self.yield_curves = cache_map.yield_curves;
        self.accounts = cache_map
            .accounts
            .into_iter()
            .map(|(id, account)| (id, SharedCell::new(account)))
            .collect();
        self.orders = cache_map
            .orders
            .into_iter()
            .map(|(id, order)| (id, SharedCell::new(order)))
            .collect();

        self.restore_positions(cache_map.positions);

        if let Some(order_indexes) = order_indexes {
            self.index.order_position =
                self.sanitize_order_position_index(order_indexes.order_position);
            self.index.order_client = order_indexes.order_client;
        }

        self.assign_position_ids_to_contingencies();
        Ok(())
    }

    /// Clears and reloads the currency cache from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading currencies cache fails.
    pub async fn cache_currencies(&mut self) -> anyhow::Result<()> {
        let mut currencies = match &mut self.database {
            Some(db) => db.load_currencies().await?,
            None => AHashMap::new(),
        };

        register_loaded_currencies(&mut currencies)?;
        #[cfg(feature = "defi")]
        self.defi.restore_currencies(&currencies);

        self.currencies = currencies;

        log::info!("Cached {} currencies from database", self.currencies.len());
        Ok(())
    }

    /// Clears and reloads the instrument cache from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading instruments cache fails.
    pub async fn cache_instruments(&mut self) -> anyhow::Result<()> {
        self.instruments = match &mut self.database {
            Some(db) => db.load_instruments().await?,
            None => AHashMap::new(),
        };

        log::info!("Cached {} instruments from database", self.general.len());
        Ok(())
    }

    /// Clears and reloads the synthetic instrument cache from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading synthetic instruments cache fails.
    pub async fn cache_synthetics(&mut self) -> anyhow::Result<()> {
        self.synthetics = match &mut self.database {
            Some(db) => db.load_synthetics().await?,
            None => AHashMap::new(),
        };

        log::info!(
            "Cached {} synthetic instruments from database",
            self.general.len()
        );
        Ok(())
    }

    /// Clears and reloads the account cache from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading accounts cache fails.
    pub async fn cache_accounts(&mut self) -> anyhow::Result<()> {
        self.accounts = match &mut self.database {
            Some(db) => db
                .load_accounts()
                .await?
                .into_iter()
                .map(|(id, account)| (id, SharedCell::new(account)))
                .collect(),
            None => AHashMap::new(),
        };

        log::info!(
            "Cached {} synthetic instruments from database",
            self.general.len()
        );
        Ok(())
    }

    /// Clears and reloads the order cache from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading orders cache fails.
    pub async fn cache_orders(&mut self) -> anyhow::Result<()> {
        self.orders = match &mut self.database {
            Some(db) => db
                .load_orders()
                .await?
                .into_iter()
                .map(|(id, order)| (id, SharedCell::new(order)))
                .collect(),
            None => AHashMap::new(),
        };

        if let Some(db) = &self.database {
            let order_position = db.load_index_order_position()?;
            self.index.order_position = self.sanitize_order_position_index(order_position);
            self.index.order_client = db.load_index_order_client()?;
        }

        log::info!("Cached {} orders from database", self.general.len());

        self.assign_position_ids_to_contingencies();
        Ok(())
    }

    fn sanitize_order_position_index(
        &self,
        mut order_position: AHashMap<ClientOrderId, PositionId>,
    ) -> AHashMap<ClientOrderId, PositionId> {
        let original_len = order_position.len();
        order_position.retain(|client_order_id, _| self.orders.contains_key(client_order_id));
        let removed = original_len - order_position.len();
        if removed > 0 {
            log::warn!(
                "Filtered {removed} stale order-position index entries without backing orders during cache load"
            );
        }

        order_position
    }

    /// Clears and reloads positions and their OMS metadata from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading positions or their OMS metadata fails.
    pub async fn cache_positions(&mut self) -> anyhow::Result<()> {
        let positions = match &self.database {
            Some(db) => {
                let (general, cache_map) = db.load_for_recovery(true).await?;
                self.replace_position_oms(general);
                cache_map.positions
            }
            None => AHashMap::new(),
        };

        self.restore_positions(positions);
        self.assign_position_ids_to_contingencies();
        log::info!("Cached {} positions from database", self.general.len());
        Ok(())
    }

    fn restore_positions(&mut self, positions: AHashMap<PositionId, Position>) {
        self.index.position_pnl_bounds.clear();
        self.positions = positions
            .into_iter()
            .map(|(id, position)| (id, SharedCell::new(position)))
            .collect();
        self.index_position_oms();
    }

    fn replace_position_oms(&mut self, persisted: AHashMap<String, Bytes>) {
        self.general
            .retain(|key, _| !key.starts_with(POSITION_OMS_KEY_PREFIX));

        self.general.extend(
            persisted
                .into_iter()
                .filter(|(key, _)| key.starts_with(POSITION_OMS_KEY_PREFIX)),
        );
    }

    /// Rebuilds entity-derived indexes from cached accounts, orders, and positions.
    ///
    /// - Retains venue order ID aliases, order-position and order-client mappings, and local
    ///   pending-cancel state only for cached orders.
    /// - Updates order-position mappings from order state when the referenced position is cached.
    /// - Drops filled-order mappings to missing positions when no cached target can be recovered.
    /// - Rebuilds position OMS entries from the general cache.
    ///
    /// Reverse venue order ID lookups include historical IDs. Forward lookups use the current ID.
    /// To discard independently maintained index state, call [`Self::clear_index`] before
    /// reloading entities.
    pub fn build_index(&mut self) {
        log::debug!("Building index");

        self.index.clear_entities();
        self.index
            .venue_order_ids
            .retain(|_, client_order_id| self.orders.contains_key(client_order_id));
        self.index
            .client_order_ids
            .retain(|client_order_id, _| self.orders.contains_key(client_order_id));
        self.index
            .order_position
            .retain(|client_order_id, _| self.orders.contains_key(client_order_id));
        self.index
            .order_client
            .retain(|client_order_id, _| self.orders.contains_key(client_order_id));
        self.index
            .orders_pending_cancel
            .retain(|client_order_id| self.orders.contains_key(client_order_id));

        for account_id in self.accounts.keys() {
            self.index.add_venue_account(*account_id);
        }

        for (client_order_id, order_cell) in &self.orders {
            let order = order_cell.borrow();
            let instrument_id = order.instrument_id();
            let venue = instrument_id.venue;
            let strategy_id = order.strategy_id();

            self.index
                .venue_orders
                .entry(venue)
                .or_default()
                .insert(*client_order_id);

            for venue_order_id in order.venue_order_ids() {
                self.index
                    .venue_order_ids
                    .insert(*venue_order_id, *client_order_id);
            }

            if let Some(venue_order_id) = order.venue_order_id() {
                self.index
                    .client_order_ids
                    .insert(*client_order_id, venue_order_id);
            }

            self.index
                .order_strategy
                .insert(*client_order_id, strategy_id);

            self.index
                .instrument_orders
                .entry(instrument_id)
                .or_default()
                .insert(*client_order_id);

            self.index
                .strategy_orders
                .entry(strategy_id)
                .or_default()
                .insert(*client_order_id);

            if let Some(account_id) = order.account_id() {
                self.index
                    .account_orders
                    .entry(account_id)
                    .or_default()
                    .insert(*client_order_id);
            }

            if let Some(exec_algorithm_id) = order.exec_algorithm_id() {
                self.index
                    .exec_algorithm_orders
                    .entry(exec_algorithm_id)
                    .or_default()
                    .insert(*client_order_id);
                self.index.exec_algorithms.insert(exec_algorithm_id);
            }

            if let Some(exec_spawn_id) = order.exec_spawn_id() {
                self.index
                    .exec_spawn_orders
                    .entry(exec_spawn_id)
                    .or_default()
                    .insert(*client_order_id);
            }

            self.index.orders.insert(*client_order_id);

            Self::index_order_status(&mut self.index, &order);

            self.index.strategies.insert(strategy_id);
        }

        for (position_id, position_cell) in &self.positions {
            let position = position_cell.borrow();
            let instrument_id = position.instrument_id;
            let venue = instrument_id.venue;
            let strategy_id = position.strategy_id;

            self.index
                .venue_positions
                .entry(venue)
                .or_default()
                .insert(*position_id);

            self.index
                .position_strategy
                .insert(*position_id, strategy_id);

            let position_orders = self.index.position_orders.entry(*position_id).or_default();
            position_orders.extend(
                position
                    .client_order_ids()
                    .into_iter()
                    .filter(|client_order_id| self.orders.contains_key(client_order_id)),
            );

            self.index
                .instrument_positions
                .entry(instrument_id)
                .or_default()
                .insert(*position_id);
            self.index
                .instrument_orders
                .entry(instrument_id)
                .or_default();

            self.index
                .strategy_positions
                .entry(strategy_id)
                .or_default()
                .insert(*position_id);
            self.index.strategy_orders.entry(strategy_id).or_default();

            self.index
                .account_positions
                .entry(position.account_id)
                .or_default()
                .insert(*position_id);

            self.index.positions.insert(*position_id);
            if position.is_open() {
                self.index.positions_open.insert(*position_id);
            }

            if position.is_closed() {
                self.index.positions_closed.insert(*position_id);
            }

            self.index.strategies.insert(strategy_id);
        }

        self.index_position_oms();
        self.index_position_order_links();
    }

    fn index_position_order_links(&mut self) {
        let client_order_ids: Vec<_> = self.orders.keys().copied().collect();
        for client_order_id in client_order_ids {
            self.rebuild_order_position_link(client_order_id);
        }

        // Include linked orders independently of the position's fill history
        for (client_order_id, position_id) in &self.index.order_position {
            self.index
                .position_orders
                .entry(*position_id)
                .or_default()
                .insert(*client_order_id);
        }
    }

    fn rebuild_order_position_link(&mut self, client_order_id: ClientOrderId) {
        let (snapshot_position_id, has_filled) =
            self.order_ref(&client_order_id)
                .map_or((None, false), |order| {
                    (
                        self.snapshot_order_position_id(&order),
                        Self::order_has_filled(&order),
                    )
                });

        match self.recover_hedging_position_link(client_order_id) {
            Ok(HedgingPositionLink::ProvenRoute { current, .. }) => {
                self.index_hedging_destination(client_order_id, current);
            }
            Ok(HedgingPositionLink::RetainIndexedLink) => {}
            Ok(HedgingPositionLink::NoFlip) => {
                if let Some(position_id) = snapshot_position_id {
                    self.index
                        .order_position
                        .insert(client_order_id, position_id);
                } else if has_filled
                    && self
                        .index
                        .order_position
                        .get(&client_order_id)
                        .is_some_and(|id| !self.positions.contains_key(id))
                {
                    self.index.order_position.remove(&client_order_id);
                }
            }
            Err(e) => self.clear_invalid_hedging_position_link(client_order_id, &e),
        }
    }

    fn snapshot_order_position_id(&self, order: &OrderAny) -> Option<PositionId> {
        let position_id = order.position_id()?;
        (self.positions.contains_key(&position_id)
            && !self.snapshot_position_conflicts(order, position_id))
        .then_some(position_id)
    }

    fn snapshot_position_conflicts(&self, order: &OrderAny, position_id: PositionId) -> bool {
        let client_order_id = order.client_order_id();

        let Some(account_id) = order.account_id() else {
            return false;
        };

        if !order.strategy_id().is_external()
            || self.index.order_position.get(&client_order_id) == Some(&position_id)
        {
            return false;
        }

        let instrument_id = order.instrument_id();
        if position_id != legacy_external_netting_position_id(instrument_id)
            && position_id != external_netting_position_id(instrument_id, account_id)
        {
            return false;
        }

        self.position_ref(&position_id).is_none_or(|position| {
            position.account_id != account_id
                || position.instrument_id != instrument_id
                || (!self.matches_external_netting_position(&position, instrument_id, account_id)
                    && !position
                        .events
                        .iter()
                        .any(|fill| fill.client_order_id == client_order_id))
        })
    }

    fn index_position_oms(&mut self) {
        self.index.position_oms.clear();

        for (key, value) in &self.general {
            let Some(position_id) = key.strip_prefix(POSITION_OMS_KEY_PREFIX) else {
                continue;
            };

            let Ok(position_id) = PositionId::new_checked(position_id) else {
                continue;
            };

            if !self.positions.contains_key(&position_id) {
                continue;
            }

            match serde_json::from_slice::<OmsType>(value) {
                Ok(oms_type) => {
                    self.index.position_oms.insert(position_id, oms_type);
                }
                Err(e) => {
                    log::error!("Failed to decode position OMS for {position_id}: {e}");
                }
            }
        }

        for position in self.positions.values().map(|cell| cell.borrow()) {
            let infer_oms = self.index.position_oms.get(&position.id).is_none_or(|oms| {
                *oms == OmsType::Unspecified && position.strategy_id.is_external()
            });

            if infer_oms
                && resolve_position_oms(&position, OmsType::Unspecified) == OmsType::Netting
            {
                self.index
                    .position_oms
                    .insert(position.id, OmsType::Netting);
            }
        }
    }

    /// Returns whether the cache has a backing database.
    #[must_use]
    pub const fn has_backing(&self) -> bool {
        self.database.is_some()
    }

    /// Returns the effective cache configuration.
    #[must_use]
    pub const fn config(&self) -> &CacheConfig {
        &self.config
    }

    /// Loads an instrument from memory, falling back to the database and caching the result.
    ///
    /// # Errors
    ///
    /// Returns an error if loading the instrument fails.
    pub fn load_instrument(
        &mut self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        if let Some(instrument) = self.instruments.get(instrument_id) {
            return Ok(Some(instrument.clone()));
        }

        let Some(database) = &self.database else {
            return Ok(None);
        };

        let instrument = database.load_instrument_sync(instrument_id)?;
        if let Some(instrument) = &instrument {
            self.instruments.insert(instrument.id(), instrument.clone());
        }

        Ok(instrument)
    }

    /// Loads a synthetic from memory, falling back to the database and caching the result.
    ///
    /// # Errors
    ///
    /// Returns an error if the ID is not synthetic or loading the instrument fails.
    pub fn load_synthetic(
        &mut self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        anyhow::ensure!(
            instrument_id.is_synthetic(),
            "Instrument ID is not synthetic: {instrument_id}"
        );

        if let Some(synthetic) = self.synthetics.get(instrument_id) {
            return Ok(Some(synthetic.clone()));
        }

        let Some(database) = &self.database else {
            return Ok(None);
        };

        let synthetic = database.load_synthetic_sync(instrument_id)?;
        if let Some(synthetic) = &synthetic {
            self.synthetics.insert(synthetic.id, synthetic.clone());
        }

        Ok(synthetic)
    }

    /// Deletes persisted actor state. Does nothing without a database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn delete_actor(&self, actor_id: &ActorId) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("delete actor state {actor_id}"),
                database.delete_actor(actor_id),
            )?;
        }

        Ok(())
    }

    /// Deletes persisted strategy state. Does nothing without a database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn delete_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("delete strategy state {strategy_id}"),
                database.delete_strategy(strategy_id),
            )?;
        }

        Ok(())
    }

    /// Persists the heartbeat timestamp. Does nothing without a database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn heartbeat(&self, timestamp: UnixNanos) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("persist heartbeat {timestamp}"),
                database.heartbeat(timestamp),
            )?;
        }

        Ok(())
    }

    /// Loads persisted actor state.
    ///
    /// Returns `None` when the cache has no backing database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading actor state fails.
    pub fn load_actor_state(
        &self,
        actor_id: &ActorId,
    ) -> anyhow::Result<Option<IndexMap<String, Vec<u8>>>> {
        self.database
            .as_ref()
            .map(|database| database.load_actor(actor_id))
            .transpose()
            .map(|state| state.map(Self::decode_component_state))
    }

    /// Loads persisted strategy state.
    ///
    /// Returns `None` when the cache has no backing database.
    ///
    /// # Errors
    ///
    /// Returns an error if loading strategy state fails.
    pub fn load_strategy_state(
        &self,
        strategy_id: &StrategyId,
    ) -> anyhow::Result<Option<IndexMap<String, Vec<u8>>>> {
        self.database
            .as_ref()
            .map(|database| database.load_strategy(strategy_id))
            .transpose()
            .map(|state| state.map(Self::decode_component_state))
    }

    /// Persists actor state when the cache has a backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn update_actor_state(
        &self,
        actor_id: &ActorId,
        state: &IndexMap<String, Vec<u8>>,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("persist actor state {actor_id}"),
                database.update_actor(actor_id, &Self::encode_component_state(state)),
            )?;
        }

        Ok(())
    }

    /// Persists strategy state when the cache has a backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn update_strategy_state(
        &self,
        strategy_id: &StrategyId,
        state: &IndexMap<String, Vec<u8>>,
    ) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("persist strategy state {strategy_id}"),
                database.update_strategy(strategy_id, &Self::encode_component_state(state)),
            )?;
        }

        Ok(())
    }

    fn decode_component_state(state: AHashMap<String, Bytes>) -> IndexMap<String, Vec<u8>> {
        state
            .into_iter()
            .map(|(key, value)| (key, value.to_vec()))
            .collect()
    }

    fn encode_component_state(state: &IndexMap<String, Vec<u8>>) -> AHashMap<String, Bytes> {
        state
            .iter()
            .map(|(key, value)| (key.clone(), Bytes::copy_from_slice(value)))
            .collect()
    }

    // Calculate the unrealized profit and loss (PnL) for `position`.
    #[must_use]
    pub fn calculate_unrealized_pnl(&self, position: &Position) -> Option<Money> {
        let instrument_id = &position.instrument_id;
        let price_type = match position.side {
            PositionSide::Long => PriceType::Bid,
            PositionSide::Short => PriceType::Ask,
            PositionSide::Flat => return Some(Money::zero(position.settlement_currency)),
        };

        let allows_negative_price = self
            .instrument(instrument_id)
            .map(Instrument::allows_negative_price)
            .or(position.allows_negative_price);

        let allows_non_positive = |default| {
            !position
                .instrument_class
                .divides_notional_by_price(position.is_inverse)
                && allows_negative_price.unwrap_or(default)
        };

        let is_valid = |price: &Price, non_positive_allowed| {
            !price.is_undefined()
                && !price.is_error()
                && price.precision != ERROR_PRICE.precision
                && (price.as_decimal() > Decimal::ZERO || non_positive_allowed)
        };

        let fallback_is_valid = |price: &Price| {
            is_valid(
                price,
                allows_non_positive(position.instrument_class.allows_negative_price()),
            )
        };

        let quote_price = || {
            self.quote(instrument_id).and_then(|quote| {
                let (price, size) = match price_type {
                    PriceType::Bid => (quote.bid_price, quote.bid_size),
                    _ => (quote.ask_price, quote.ask_size),
                };

                // Older positions lack the instrument policy, so retain their quote valuation
                (is_valid(&price, allows_non_positive(true))
                    && (price.as_decimal() > Decimal::ZERO || size.is_positive()))
                .then_some(price)
            })
        };

        // Bars closing together rank in the fallback order above, then mid, then the opposite quote
        // side, then by bar type, so the choice never depends on cache iteration order.
        let bar_rank = |bar: &Bar| {
            let bar_price_type = bar.bar_type.spec().price_type;
            if bar_price_type == price_type {
                0
            } else {
                match bar_price_type {
                    PriceType::Mark => 1,
                    PriceType::Last => 2,
                    PriceType::Mid => 3,
                    PriceType::Bid | PriceType::Ask => 4,
                }
            }
        };

        // In a backtest `ts_init` is the bar close for open- and close-stamped bars alike
        let bar_close = || {
            self.bars
                .iter()
                .filter(|(bar_type, _)| bar_type.instrument_id() == *instrument_id)
                .filter_map(|(_, bars)| bars.front())
                .filter(|bar| fallback_is_valid(&bar.close))
                .min_by_key(|bar| (Reverse(bar.ts_init), bar_rank(bar), bar.bar_type))
                .map(|bar| bar.close)
        };

        // Use exit price for mark-to-market: longs exit at bid, shorts exit at ask.
        // When quotes are unavailable, fall back across mark prices, trade ticks, and bars.
        let Some(last) = quote_price()
            .or_else(|| {
                self.price(instrument_id, PriceType::Mark)
                    .filter(fallback_is_valid)
            })
            .or_else(|| {
                self.price(instrument_id, PriceType::Last)
                    .filter(fallback_is_valid)
            })
            .or_else(bar_close)
        else {
            log::warn!(
                "Cannot calculate unrealized PnL for {}, no quotes, mark prices, trades, or bars for {instrument_id}",
                position.id,
            );
            return None;
        };

        position
            .try_unrealized_pnl(last)
            .inspect_err(|e| {
                log::error!("Cannot calculate unrealized PnL for {}: {e}", position.id);
            })
            .ok()
    }

    /// Checks integrity of data within the cache.
    ///
    /// All data should be loaded from the database prior to this call.
    /// If an error is found then a log error message will also be produced.
    ///
    /// # Panics
    ///
    /// Panics if failure calling system clock.
    #[must_use]
    pub fn check_integrity(&mut self) -> bool {
        let mut error_count = 0;

        // Get current timestamp in microseconds
        let timestamp_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_micros();

        log::info!("Checking data integrity");

        // Check object caches
        for account_id in self.accounts.keys() {
            if !self
                .index
                .venue_accounts
                .get(&account_id.get_issuer())
                .is_some_and(|account_ids| account_ids.contains(account_id))
            {
                log::error!(
                    "{INTEGRITY_FAILURE} in accounts: {account_id} not found in `self.index.venue_accounts`",
                );
                error_count += 1;
            }
        }

        for (client_order_id, order_cell) in &self.orders {
            let order = order_cell.borrow();

            if !self.index.order_strategy.contains_key(client_order_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.order_strategy`"
                );
                error_count += 1;
            }

            if !self.index.orders.contains(client_order_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.orders`",
                );
                error_count += 1;
            }

            if order.is_inflight() && !self.index.orders_inflight.contains(client_order_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.orders_inflight`",
                );
                error_count += 1;
            }

            if order.is_active_local() && !self.index.orders_active_local.contains(client_order_id)
            {
                log::error!(
                    "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.orders_active_local`",
                );
                error_count += 1;
            }

            if order.is_open() && !self.index.orders_open.contains(client_order_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.orders_open`",
                );
                error_count += 1;
            }

            if order.is_closed() && !self.index.orders_closed.contains(client_order_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.orders_closed`",
                );
                error_count += 1;
            }

            if let Some(exec_algorithm_id) = order.exec_algorithm_id() {
                if !self
                    .index
                    .exec_algorithm_orders
                    .contains_key(&exec_algorithm_id)
                {
                    log::error!(
                        "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.exec_algorithm_orders`",
                    );
                    error_count += 1;
                }

                if order.exec_spawn_id().is_none()
                    && !self.index.exec_spawn_orders.contains_key(client_order_id)
                {
                    log::error!(
                        "{INTEGRITY_FAILURE} in orders: {client_order_id} not found in `self.index.exec_spawn_orders`",
                    );
                    error_count += 1;
                }
            }
        }

        for (position_id, position_cell) in &self.positions {
            let position = position_cell.borrow();

            if !self.index.position_strategy.contains_key(position_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in positions: {position_id} not found in `self.index.position_strategy`",
                );
                error_count += 1;
            }

            if !self.index.position_orders.contains_key(position_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in positions: {position_id} not found in `self.index.position_orders`",
                );
                error_count += 1;
            }

            if !self.index.positions.contains(position_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in positions: {position_id} not found in `self.index.positions`",
                );
                error_count += 1;
            }

            if position.is_open() && !self.index.positions_open.contains(position_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in positions: {position_id} not found in `self.index.positions_open`",
                );
                error_count += 1;
            }

            if position.is_closed() && !self.index.positions_closed.contains(position_id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in positions: {position_id} not found in `self.index.positions_closed`",
                );
                error_count += 1;
            }
        }

        // Check indexes
        let order_cached =
            |client_order_id: &ClientOrderId| self.orders.contains_key(client_order_id);
        let position_cached = |position_id: &PositionId| self.positions.contains_key(position_id);

        let position_cached_or_assigned = |position_id: &PositionId| {
            position_cached(position_id)
                || self
                    .index
                    .position_orders
                    .get(position_id)
                    .is_some_and(|orders| {
                        orders.iter().any(|order_id| {
                            self.index.order_position.get(order_id) == Some(position_id)
                                && self
                                    .order_ref(order_id)
                                    .is_some_and(|order| !Self::order_has_filled(&order))
                        })
                    })
        };

        error_count += Self::count_index_ids_missing(
            "venue_accounts",
            self.index.venue_accounts.values().flatten(),
            "self.accounts",
            |account_id| self.accounts.contains_key(account_id),
        );
        error_count += Self::count_index_ids_missing(
            "venue_order_ids",
            self.index.venue_order_ids.values(),
            "self.orders",
            order_cached,
        );
        error_count += Self::count_index_ids_missing(
            "client_order_ids",
            self.index.client_order_ids.keys(),
            "self.orders",
            order_cached,
        );
        error_count += Self::count_index_ids_missing(
            "order_position",
            self.index.order_position.keys(),
            "self.orders",
            order_cached,
        );
        error_count += Self::count_index_ids_missing(
            "order_strategy",
            self.index.order_strategy.keys(),
            "self.orders",
            order_cached,
        );
        error_count += Self::count_index_ids_missing(
            "position_strategy",
            self.index.position_strategy.keys(),
            "self.positions",
            position_cached_or_assigned,
        );
        error_count += Self::count_index_ids_missing(
            "position_orders",
            self.index.position_orders.keys(),
            "self.positions",
            position_cached_or_assigned,
        );

        for (instrument_id, client_order_ids) in &self.index.instrument_orders {
            for client_order_id in client_order_ids {
                if !self.orders.contains_key(client_order_id) {
                    log::error!(
                        "{INTEGRITY_FAILURE} in `index.instrument_orders`: {instrument_id} not found in `self.orders`",
                    );
                    error_count += 1;
                }
            }
        }

        error_count += Self::count_index_ids_missing(
            "instrument_positions",
            self.index.instrument_positions.keys(),
            "index.instrument_orders",
            |instrument_id| self.index.instrument_orders.contains_key(instrument_id),
        );
        error_count += Self::count_index_ids_missing(
            "strategy_orders",
            self.index.strategy_orders.values().flatten(),
            "self.orders",
            order_cached,
        );
        error_count += Self::count_index_ids_missing(
            "strategy_positions",
            self.index.strategy_positions.values().flatten(),
            "self.positions",
            position_cached_or_assigned,
        );

        for (index_name, client_order_ids) in [
            ("orders", &self.index.orders),
            ("orders_emulated", &self.index.orders_emulated),
            ("orders_active_local", &self.index.orders_active_local),
            ("orders_inflight", &self.index.orders_inflight),
            ("orders_open", &self.index.orders_open),
            ("orders_closed", &self.index.orders_closed),
        ] {
            error_count += Self::count_index_ids_missing(
                index_name,
                client_order_ids,
                "self.orders",
                order_cached,
            );
        }

        for (index_name, position_ids) in [
            ("positions", &self.index.positions),
            ("positions_open", &self.index.positions_open),
            ("positions_closed", &self.index.positions_closed),
        ] {
            error_count += Self::count_index_ids_missing(
                index_name,
                position_ids,
                "self.positions",
                position_cached,
            );
        }

        error_count += Self::count_index_ids_missing(
            "strategies",
            &self.index.strategies,
            "index.strategy_orders",
            |strategy_id| self.index.strategy_orders.contains_key(strategy_id),
        );
        error_count += Self::count_index_ids_missing(
            "exec_algorithms",
            &self.index.exec_algorithms,
            "index.exec_algorithm_orders",
            |exec_algorithm_id| {
                self.index
                    .exec_algorithm_orders
                    .contains_key(exec_algorithm_id)
            },
        );

        let total_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_micros()
            - timestamp_us;

        if error_count == 0 {
            log::info!("Integrity check passed in {total_us}μs");
            true
        } else {
            log::error!(
                "Integrity check failed with {error_count} error{} in {total_us}μs",
                if error_count == 1 { "" } else { "s" },
            );
            false
        }
    }

    fn count_index_ids_missing<'a, T: Display + 'a>(
        index_name: &str,
        ids: impl IntoIterator<Item = &'a T>,
        source_name: &str,
        contains: impl Fn(&T) -> bool,
    ) -> usize {
        let mut count = 0;

        for id in ids {
            if !contains(id) {
                log::error!(
                    "{INTEGRITY_FAILURE} in `index.{index_name}`: {id} not found in `{source_name}`"
                );
                count += 1;
            }
        }

        count
    }

    /// Checks for any residual open state and log warnings if any are found.
    ///
    ///'Open state' is considered to be open orders and open positions.
    #[must_use]
    pub fn check_residuals(&self) -> bool {
        log::debug!("Checking residuals");

        let mut residuals = false;

        // Check for any open orders
        for order in self.orders_open(None, None, None, None, None) {
            residuals = true;
            log::warn!("Residual {order}");
        }

        // Check for any open positions
        for position in self.positions_open(None, None, None, None, None) {
            residuals = true;
            log::warn!("Residual {position}");
        }

        residuals
    }

    /// Purges all closed orders from the cache that are older than `buffer_secs`.
    ///
    /// Only orders that have been closed for at least this amount of time will be purged.
    /// A value of 0 means purge all closed orders regardless of when they were closed.
    /// Applies the spawn order retention rule in [`Self::purge_order`].
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_closed_orders(
        &mut self,
        ts_now: UnixNanos,
        buffer_secs: u64,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        log::debug!(
            "Purging closed orders{}",
            if buffer_secs > 0 {
                format!(" with buffer_secs={buffer_secs}")
            } else {
                String::new()
            }
        );

        let Ok(buffer_ns) = DurationNanos::try_from_secs(buffer_secs) else {
            log::warn!(
                "Cannot purge closed orders: buffer_secs {buffer_secs} is not representable in `u64` nanoseconds"
            );
            return Ok(());
        };

        let purge_cutoff = ts_now.checked_sub(buffer_ns);

        let mut purged_client_order_ids: AHashSet<ClientOrderId> = AHashSet::new();
        let mut spawns_without_oto = AHashSet::new();
        let mut result = Ok(());

        'outer: for client_order_id in self.index.orders_closed.clone() {
            let purge_target = self.orders.get(&client_order_id).and_then(|order_cell| {
                let order = order_cell.borrow();
                if order.is_closed()
                    && let Some(ts_closed) = order.ts_closed()
                    && purge_cutoff.is_some_and(|cutoff| ts_closed <= cutoff)
                {
                    Some(order.linked_order_ids().map(<[_]>::to_vec))
                } else {
                    None
                }
            });

            let Some(linked) = purge_target else {
                continue;
            };

            // Check any linked orders (contingency orders)
            if let Some(linked_order_ids) = linked {
                for linked_order_id in &linked_order_ids {
                    if let Some(linked_order_cell) = self.orders.get(linked_order_id)
                        && linked_order_cell.borrow().is_open()
                    {
                        // Do not purge if linked order still open
                        continue 'outer;
                    }
                }
            }

            match self.purge_order_entry(
                client_order_id,
                purge_from_database,
                Some(&mut spawns_without_oto),
            ) {
                Ok(OrderPurgeCleanup::SweepIndexes { .. }) => {
                    purged_client_order_ids.insert(client_order_id);
                }
                Ok(OrderPurgeCleanup::None) => {}
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }

        self.purge_order_indexes_batch(&purged_client_order_ids);
        if !purged_client_order_ids.is_empty() {
            self.purge_empty_order_lists(|id| purged_client_order_ids.contains(id));
        }

        result
    }

    /// Purges the order with the `client_order_id` from the cache (if found).
    ///
    /// Skips open orders with a warning. Purging an order retains its fills in cached positions.
    ///
    /// Retains a spawn order with fills while another order in the spawn has a nonterminal OTO
    /// child that uses the spawn's filled quantity.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_order(
        &mut self,
        client_order_id: ClientOrderId,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        if let OrderPurgeCleanup::SweepIndexes { removed_order } =
            self.purge_order_entry(client_order_id, purge_from_database, None)?
        {
            self.index
                .venue_order_ids
                .retain(|_, owner| owner != &client_order_id);
            for orders in self.index.position_orders.values_mut() {
                orders.remove(&client_order_id);
            }

            if removed_order {
                self.purge_empty_order_lists(|id| *id == client_order_id);
            }
        }

        Ok(())
    }

    fn purge_order_entry(
        &mut self,
        client_order_id: ClientOrderId,
        purge_from_database: bool,
        spawns_without_oto: Option<&mut AHashSet<ClientOrderId>>,
    ) -> anyhow::Result<OrderPurgeCleanup> {
        if let Some(order) = self.order_ref(&client_order_id) {
            if order.is_open() {
                log::warn!("Order {client_order_id} found open when purging, skipping purge");
                return Ok(OrderPurgeCleanup::None);
            }

            if self.spawn_order_needed_for_oto(&order, spawns_without_oto) {
                log::debug!("Retaining order {client_order_id} for OTO sizing");
                return Ok(OrderPurgeCleanup::None);
            }
        }

        if purge_from_database && let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("delete order {client_order_id}"),
                database.delete_order(&client_order_id),
            )?;
        }

        let removed_order = self.purge_order_in_memory(client_order_id);
        Ok(OrderPurgeCleanup::SweepIndexes { removed_order })
    }

    fn purge_empty_order_lists(&mut self, was_purged: impl Fn(&ClientOrderId) -> bool) {
        let orders = &self.orders;
        self.order_lists.retain(|order_list_id, list| {
            let remove = list.client_order_ids.iter().any(&was_purged)
                && list
                    .client_order_ids
                    .iter()
                    .all(|id| !orders.contains_key(id));

            if remove {
                log::info!("Purged {order_list_id}");
            }

            !remove
        });
    }

    fn spawn_order_needed_for_oto(
        &self,
        order: &OrderAny,
        spawns_without_oto: Option<&mut AHashSet<ClientOrderId>>,
    ) -> bool {
        if order.filled_qty().is_zero() {
            return false;
        }

        let Some(spawn_id) = order.exec_spawn_id() else {
            return false;
        };

        if spawns_without_oto
            .as_ref()
            .is_some_and(|spawns| spawns.contains(&spawn_id))
        {
            return false;
        }

        let Some(members) = self.index.exec_spawn_orders.get(&spawn_id) else {
            return false;
        };

        let client_order_id = order.client_order_id();
        let needed = members
            .iter()
            .filter(|id| **id != client_order_id)
            .filter_map(|id| self.order_ref(id))
            .any(|member| {
                member.contingency_type() == Some(ContingencyType::Oto)
                    && member.linked_order_ids().is_some_and(|linked_ids| {
                        linked_ids.iter().any(|id| {
                            member.parent_order_id().as_ref() != Some(id)
                                && self.order_ref(id).is_some_and(|child| !child.is_closed())
                        })
                    })
            });

        // Removing this member leaves no OTO dependency to check again in this batch
        if !needed && let Some(spawns) = spawns_without_oto {
            spawns.insert(spawn_id);
        }

        needed
    }

    // The caller sweeps venue aliases and historical position memberships once per purge batch
    fn purge_order_in_memory(&mut self, client_order_id: ClientOrderId) -> bool {
        struct OrderDetails {
            instrument: InstrumentId,
            strategy: StrategyId,
            account: Option<AccountId>,
            exec_algorithm: Option<ExecAlgorithmId>,
            exec_spawn: Option<ClientOrderId>,
            position: Option<PositionId>,
        }

        let order_cell = self.orders.get(&client_order_id).cloned();

        let order_details = order_cell.as_ref().map(|cell| {
            let order = cell.borrow();

            OrderDetails {
                instrument: order.instrument_id(),
                strategy: order.strategy_id(),
                account: order.account_id(),
                exec_algorithm: order.exec_algorithm_id(),
                exec_spawn: order.exec_spawn_id(),
                position: order.position_id(),
            }
        });

        if order_details.is_some() {
            self.orders.remove(&client_order_id);
        } else {
            log::warn!("Order {client_order_id} not found when purging");
        }

        let indexed_position_id = self.index.order_position.remove(&client_order_id);
        let indexed_strategy_id = self.index.order_strategy.remove(&client_order_id);
        self.index.order_client.remove(&client_order_id);
        self.index.client_order_ids.remove(&client_order_id);

        if let Some(details) = &order_details {
            if Self::remove_from_bucket(
                &mut self.index.venue_orders,
                &details.instrument.venue,
                &client_order_id,
            ) {
                self.index.venue_orders.remove(&details.instrument.venue);
            }

            // As with the strategy buckets below, an absent bucket is left absent: recreating
            // it would suppress the `index.instrument_positions` integrity check.
            let instrument_orders_became_empty = Self::remove_from_bucket(
                &mut self.index.instrument_orders,
                &details.instrument,
                &client_order_id,
            );

            let has_instrument_positions = self
                .index
                .instrument_positions
                .get(&details.instrument)
                .is_some_and(|positions| !positions.is_empty());

            if instrument_orders_became_empty && !has_instrument_positions {
                self.index.instrument_orders.remove(&details.instrument);
            }

            if let Some(exec_algorithm_id) = details.exec_algorithm
                && Self::remove_from_bucket(
                    &mut self.index.exec_algorithm_orders,
                    &exec_algorithm_id,
                    &client_order_id,
                )
            {
                self.index.exec_algorithm_orders.remove(&exec_algorithm_id);
                self.index.exec_algorithms.remove(&exec_algorithm_id);
            }

            if let Some(account_id) = details.account
                && Self::remove_from_bucket(
                    &mut self.index.account_orders,
                    &account_id,
                    &client_order_id,
                )
            {
                self.index.account_orders.remove(&account_id);
            }
        }

        let exec_spawn_id = order_details
            .as_ref()
            .map_or(Some(client_order_id), |details| details.exec_spawn);
        if let Some(exec_spawn_id) = exec_spawn_id {
            self.remove_spawn_member(exec_spawn_id, client_order_id);
        }

        let mut position_ids = AHashSet::new();
        if let Some(position_id) = indexed_position_id {
            position_ids.insert(position_id);
        }

        if let Some(position_id) = order_details.as_ref().and_then(|details| details.position) {
            position_ids.insert(position_id);
        }

        let mut strategy_ids = AHashSet::new();
        if let Some(strategy_id) = indexed_strategy_id {
            strategy_ids.insert(strategy_id);
        }

        if let Some(details) = &order_details {
            strategy_ids.insert(details.strategy);
        }

        for position_id in position_ids {
            if self.positions.contains_key(&position_id) {
                continue;
            }

            let has_other_orders =
                if let Some(position_orders) = self.index.position_orders.get_mut(&position_id) {
                    position_orders.remove(&client_order_id);
                    !position_orders.is_empty()
                } else {
                    self.index
                        .order_position
                        .values()
                        .any(|candidate| *candidate == position_id)
                };

            if has_other_orders {
                continue;
            }

            self.index.position_orders.remove(&position_id);
            if let Some(strategy_id) = self.index.position_strategy.remove(&position_id) {
                strategy_ids.insert(strategy_id);
                if Self::remove_from_bucket(
                    &mut self.index.strategy_positions,
                    &strategy_id,
                    &position_id,
                ) {
                    self.index.strategy_positions.remove(&strategy_id);
                }
            }

            if let Some(details) = &order_details
                && Self::remove_from_bucket(
                    &mut self.index.venue_positions,
                    &details.instrument.venue,
                    &position_id,
                )
            {
                self.index.venue_positions.remove(&details.instrument.venue);
            }
        }

        for strategy_id in strategy_ids {
            // An absent reverse bucket is not an empty one: it means the index is already
            // inconsistent, possibly while another cached order still uses this strategy.
            // Retiring the registry entry here would both drop a live strategy from
            // `strategy_ids` and stop `check_integrity` reporting the missing bucket, so the
            // absent case is left exactly as found.
            let strategy_orders_became_empty = Self::remove_from_bucket(
                &mut self.index.strategy_orders,
                &strategy_id,
                &client_order_id,
            );

            let has_positions = self
                .index
                .strategy_positions
                .get(&strategy_id)
                .is_some_and(|strategy_positions| !strategy_positions.is_empty());

            if strategy_orders_became_empty && !has_positions {
                self.index.strategy_orders.remove(&strategy_id);
                self.index.strategies.remove(&strategy_id);
            }
        }

        self.index.orders.remove(&client_order_id);
        self.index.orders_active_local.remove(&client_order_id);
        self.index.orders_open.remove(&client_order_id);
        self.index.orders_closed.remove(&client_order_id);
        self.index.orders_emulated.remove(&client_order_id);
        self.index.orders_inflight.remove(&client_order_id);
        self.index.orders_pending_cancel.remove(&client_order_id);

        if order_details.is_some() {
            log::info!("Purged order {client_order_id}");
        }

        order_details.is_some()
    }

    fn remove_spawn_member(
        &mut self,
        exec_spawn_id: ClientOrderId,
        client_order_id: ClientOrderId,
    ) {
        let Some(members) = self.index.exec_spawn_orders.get_mut(&exec_spawn_id) else {
            return;
        };

        members.remove(&client_order_id);
        if exec_spawn_id == client_order_id {
            // Order-only reload can leave multiple stale members in the primary's bucket
            members.retain(|id| self.orders.contains_key(id));
        }

        if members.is_empty() {
            self.index.exec_spawn_orders.remove(&exec_spawn_id);
        }
    }

    fn purge_order_indexes_batch(&mut self, client_order_ids: &AHashSet<ClientOrderId>) {
        if client_order_ids.is_empty() {
            return;
        }

        self.index
            .venue_order_ids
            .retain(|_, owner| !client_order_ids.contains(owner));
        for orders in self.index.position_orders.values_mut() {
            orders.retain(|order_id| !client_order_ids.contains(order_id));
        }
    }

    /// Purges all closed positions from the cache that are older than `buffer_secs`.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_closed_positions(
        &mut self,
        ts_now: UnixNanos,
        buffer_secs: u64,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        log::debug!(
            "Purging closed positions{}",
            if buffer_secs > 0 {
                format!(" with buffer_secs={buffer_secs}")
            } else {
                String::new()
            }
        );

        let Ok(buffer_ns) = DurationNanos::try_from_secs(buffer_secs) else {
            log::warn!(
                "Cannot purge closed positions: buffer_secs {buffer_secs} is not representable in `u64` nanoseconds"
            );
            return Ok(());
        };

        let purge_cutoff = ts_now.checked_sub(buffer_ns);
        let mut purged_position_ids = AHashSet::new();
        let mut result = Ok(());

        for position_id in self.index.positions_closed.clone() {
            let should_purge = self.positions.get(&position_id).is_some_and(|cell| {
                let position = cell.borrow();
                position.is_closed()
                    && position.ts_closed.is_some_and(|ts_closed| {
                        purge_cutoff.is_some_and(|cutoff| ts_closed <= cutoff)
                    })
            });

            if should_purge {
                match self.purge_position_entry(position_id, purge_from_database) {
                    Ok(PositionPurgeCleanup::RemoveOrderLinks) => {
                        purged_position_ids.insert(position_id);
                    }
                    Ok(PositionPurgeCleanup::None) => {}
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
        }

        if !purged_position_ids.is_empty() {
            self.index
                .order_position
                .retain(|_, position_id| !purged_position_ids.contains(position_id));
        }

        result
    }

    /// Purges the position with the `position_id` from the cache (if found).
    ///
    /// Skips open positions with a warning. Clears [`Self::position_id`] lookups that point to the
    /// purged position. Preserves pre-fill assignments when the position has yet to be created.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_position(
        &mut self,
        position_id: PositionId,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        if matches!(
            self.purge_position_entry(position_id, purge_from_database)?,
            PositionPurgeCleanup::RemoveOrderLinks
        ) {
            self.index.order_position.retain(|_, id| *id != position_id);
        }

        Ok(())
    }

    // The caller removes forward order links once per purge batch
    fn purge_position_entry(
        &mut self,
        position_id: PositionId,
        purge_from_database: bool,
    ) -> anyhow::Result<PositionPurgeCleanup> {
        // Keep the cell alive during index cleanup without cloning position history
        let position_cell = self.positions.get(&position_id).cloned();
        let position = position_cell.as_ref().map(|cell| cell.borrow());

        // Prevent purging open positions
        if let Some(ref pos) = position
            && pos.is_open()
        {
            log::warn!("Position {position_id} found open when purging, skipping purge");
            return Ok(PositionPurgeCleanup::None);
        }

        if position.is_none()
            && self.index.order_position.iter().any(|(order_id, id)| {
                *id == position_id
                    && self
                        .order_ref(order_id)
                        .is_some_and(|order| !Self::order_has_filled(&order))
            })
        {
            return Ok(PositionPurgeCleanup::None);
        }

        self.delete_position_from_database(position_id, purge_from_database)?;

        // If position exists in cache, remove it and clean up position-specific indices
        if let Some(ref pos) = position {
            self.positions.remove(&position_id);

            self.remove_position_filter_indexes(position_id, pos);

            log::info!("Purged position {position_id}");
        } else {
            log::warn!("Position {position_id} not found when purging");
        }

        // Always clean up position indices (even if position not in cache)
        self.index.position_strategy.remove(&position_id);
        self.index.position_oms.remove(&position_id);
        self.general.remove(&position_oms_key(position_id));
        self.index.position_orders.remove(&position_id);
        self.index.positions.remove(&position_id);
        self.index.positions_open.remove(&position_id);
        self.index.positions_closed.remove(&position_id);

        // Always clean up position snapshots (even if position not in cache)
        self.position_snapshots.remove(&position_id);
        self.bump_position_snapshot_revision(position_id);
        Ok(if position.is_some() {
            PositionPurgeCleanup::RemoveOrderLinks
        } else {
            PositionPurgeCleanup::None
        })
    }

    fn order_has_filled(order: &OrderAny) -> bool {
        order.last_trade_id().is_some() || order.voided_qty().non_zero()
    }

    fn remove_position_filter_indexes(&mut self, position_id: PositionId, position: &Position) {
        if Self::remove_from_bucket(
            &mut self.index.venue_positions,
            &position.instrument_id.venue,
            &position_id,
        ) {
            self.index
                .venue_positions
                .remove(&position.instrument_id.venue);
        }

        if Self::remove_from_bucket(
            &mut self.index.instrument_positions,
            &position.instrument_id,
            &position_id,
        ) {
            self.index
                .instrument_positions
                .remove(&position.instrument_id);

            let instrument_orders_empty = self
                .index
                .instrument_orders
                .get(&position.instrument_id)
                .is_some_and(|orders| orders.is_empty());

            if instrument_orders_empty {
                self.index.instrument_orders.remove(&position.instrument_id);
            }
        }

        self.index
            .position_pnl_bounds
            .remove(&position.instrument_id);
        if Self::remove_from_bucket(
            &mut self.index.strategy_positions,
            &position.strategy_id,
            &position_id,
        ) {
            self.index.strategy_positions.remove(&position.strategy_id);
            let strategy_orders_empty = self
                .index
                .strategy_orders
                .get(&position.strategy_id)
                .is_some_and(|orders| orders.is_empty());

            if strategy_orders_empty {
                self.index.strategy_orders.remove(&position.strategy_id);
                self.index.strategies.remove(&position.strategy_id);
            }
        }

        if Self::remove_from_bucket(
            &mut self.index.account_positions,
            &position.account_id,
            &position_id,
        ) {
            self.index.account_positions.remove(&position.account_id);
        }
    }

    fn delete_position_from_database(
        &self,
        position_id: PositionId,
        requested: bool,
    ) -> anyhow::Result<()> {
        if requested && let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("delete position {position_id}"),
                database.delete_position(&position_id),
            )?;
        }

        Ok(())
    }

    /// Purges the instrument with the `instrument_id` from the cache (if found).
    ///
    /// The instrument record and its market data are removed:
    /// any synthetic with the same id, order book and own-order-book state, quote/trade
    /// histories, mark/index/funding price histories, instrument status and close, bars
    /// for any `BarType` referencing the instrument. Order and position indexes remain
    /// while their records are retained, preserving historical queries and realized PnL.
    ///
    /// For safety, an instrument is prevented from being purged while any associated
    /// order is non-terminal (anything not in `orders_closed`, including
    /// initialized, submitted, accepted, emulated, released, or inflight states) or
    /// any associated position is non-closed.
    ///
    /// Active subscriptions and other live data-engine state are not touched here;
    /// those belong to the data and execution engines.
    ///
    /// # Warning
    ///
    /// Intended for actors and strategies that have their own lifecycle logic for
    /// deciding when an instrument is no longer needed. Purging an instrument that any
    /// other actor, strategy, or engine still relies on may cause incorrect behavior
    /// (missing instrument lookups, lost market-data history). The caller is
    /// responsible for ensuring the instrument is no longer in use before purging.
    fn purge_instrument_inner(&mut self, instrument_id: InstrumentId, skip_order_guard: bool) {
        #[cfg(feature = "defi")]
        let defi_found =
            self.pool(&instrument_id).is_some() || self.pool_profiler(&instrument_id).is_some();
        #[cfg(not(feature = "defi"))]
        let defi_found = false;

        let found = self.instruments.contains_key(&instrument_id)
            || self.synthetics.contains_key(&instrument_id)
            || defi_found;

        if !found {
            log::warn!("Instrument {instrument_id} not found when purging");
            return;
        }

        if !skip_order_guard && let Some(orders) = self.index.instrument_orders.get(&instrument_id)
        {
            let has_non_terminal = orders
                .iter()
                .any(|client_order_id| !self.index.orders_closed.contains(client_order_id));

            if has_non_terminal {
                log::warn!(
                    "Instrument {instrument_id} has non-terminal orders when purging, skipping purge"
                );
                return;
            }
        }

        if let Some(positions) = self.index.instrument_positions.get(&instrument_id) {
            let has_non_closed = positions
                .iter()
                .any(|position_id| !self.index.positions_closed.contains(position_id));

            if has_non_closed {
                log::warn!(
                    "Instrument {instrument_id} has non-closed positions when purging, skipping purge"
                );
                return;
            }
        }

        self.instruments.remove(&instrument_id);
        self.synthetics.remove(&instrument_id);
        self.books.remove(&instrument_id);
        self.own_books.remove(&instrument_id);
        self.quotes.remove(&instrument_id);
        self.trades.remove(&instrument_id);
        self.mark_prices.remove(&instrument_id);
        self.index_prices.remove(&instrument_id);
        self.funding_rates.remove(&instrument_id);
        self.instrument_statuses.remove(&instrument_id);
        self.instrument_closes.remove(&instrument_id);
        self.greeks.remove(&instrument_id);
        self.option_greeks.remove(&instrument_id);
        let identifier = instrument_id.to_string();
        self.custom_data
            .retain(|data_type, _| data_type.identifier() != Some(identifier.as_str()));

        self.bars
            .retain(|bar_type, _| bar_type.instrument_id() != instrument_id);

        #[cfg(feature = "defi")]
        self.defi.remove_instrument(&instrument_id);

        log::info!("Purged instrument {instrument_id}");
    }

    /// Purges the instrument with the `instrument_id` from the cache.
    ///
    /// This refuses to purge when associated orders or positions remain in
    /// non-terminal state.
    pub fn purge_instrument(&mut self, instrument_id: InstrumentId) {
        self.purge_instrument_inner(instrument_id, false);
    }

    /// Purges the instrument with the `instrument_id` from the cache while skipping the
    /// non-terminal order guard.
    ///
    /// This still refuses to purge when any associated position is non-closed. Intended
    /// for actors which own an instrument-expiration lifecycle and have already invalidated
    /// any remaining order state externally, but may still observe order-terminal events
    /// arriving later than the cleanup decision. Order objects and their indexes remain
    /// available even after the instrument record is removed.
    pub fn purge_instrument_skip_order_guard(&mut self, instrument_id: InstrumentId) {
        self.purge_instrument_inner(instrument_id, true);
    }

    /// Purges all account state events which are outside the lookback window.
    ///
    /// Only events which are outside the lookback window will be purged.
    /// A value of 0 purges all but the latest account state event.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    /// Redis purges expired events and stores a replay checkpoint when it removes distinct events.
    /// PostgreSQL retains the full history.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_account_events(
        &mut self,
        ts_now: UnixNanos,
        lookback_secs: u64,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        log::debug!(
            "Purging account events{}",
            if lookback_secs > 0 {
                format!(" with lookback_secs={lookback_secs}")
            } else {
                String::new()
            }
        );

        for account_cell in self.accounts.values() {
            let mut account = account_cell.borrow_mut();
            let event_count = account.event_count();
            let events_before =
                (purge_from_database && self.database.is_some()).then(|| account.events());
            account.purge_account_events(ts_now, lookback_secs);
            let count_diff = event_count - account.event_count();
            if count_diff > 0 {
                log::info!(
                    "Purged {} event(s) from account {}",
                    count_diff,
                    account.id()
                );
            }

            if let Some(database) = &self.database
                && let Some(events_before) = events_before
            {
                Self::purge_persisted_account_events(
                    database.as_ref(),
                    &account,
                    &events_before,
                    ts_now,
                    lookback_secs,
                )?;
            }
        }

        Ok(())
    }

    fn purge_persisted_account_events(
        database: &dyn CacheDatabaseAdapter,
        account: &AccountAny,
        events_before: &[AccountState],
        ts_now: UnixNanos,
        lookback_secs: u64,
    ) -> anyhow::Result<()> {
        let retained: AHashSet<_> = account
            .events()
            .iter()
            .map(|event| event.event_id)
            .collect();

        let removed: Vec<_> = events_before
            .iter()
            .map(|event| event.event_id)
            .filter(|id| !retained.contains(id))
            .collect();
        let account_id = account.id();
        handle_persistence_result(
            format_args!("purge persisted events for account {account_id}"),
            database.purge_account_events(&account_id, &removed, ts_now, lookback_secs),
        )
    }

    /// Clears the caches index.
    pub fn clear_index(&mut self) {
        self.index.clear();
        log::debug!("Cleared index");
    }

    /// Removes all own order books from the cache.
    pub fn clear_own_order_books(&mut self) {
        self.own_books.clear();
    }

    /// Resets the cache.
    ///
    /// All stateful fields are reset to their initial value. Instruments,
    /// currencies, and synthetics are retained when `drop_instruments_on_reset`
    /// is `false` so that repeated backtest runs can reuse the same dataset. External order claims
    /// and execution client account, route, external client, and OMS registrations are retained
    /// along with strategy OMS overrides.
    pub fn reset(&mut self) {
        log::debug!("Resetting cache");

        self.general.clear();
        self.books.clear();
        self.own_books.clear();
        self.quotes.clear();
        self.trades.clear();
        self.mark_xrates.clear();
        self.mark_prices.clear();
        self.index_prices.clear();
        self.funding_rates.clear();
        self.instrument_statuses.clear();
        self.instrument_closes.clear();
        self.bars.clear();
        self.accounts.clear();
        self.orders.clear();
        self.orders_dispatched.clear();
        self.order_lists.clear();
        self.positions.clear();
        self.position_snapshots.clear();
        self.position_snapshot_revisions.clear();
        self.greeks.clear();
        self.option_greeks.clear();
        self.yield_curves.clear();
        self.custom_data.clear();

        if self.config.drop_instruments_on_reset {
            #[cfg(feature = "defi")]
            self.defi.clear_currencies();
            self.currencies.clear();
            self.instruments.clear();
            self.synthetics.clear();
        }

        #[cfg(feature = "defi")]
        self.defi.clear_pools();

        self.clear_index();

        log::info!("Reset cache");
    }

    /// Dispose of the cache which will close any underlying database adapter.
    ///
    /// If closing the database connection fails, an error is logged.
    pub fn dispose(&mut self) {
        self.reset();

        if let Some(database) = &mut self.database
            && let Err(e) = database.close()
        {
            log::error!("Failed to close database during dispose: {e}");
        }
    }

    /// Flushes the cache database, permanently removing the data the backing owns.
    ///
    /// Does nothing when no database is configured.
    ///
    /// # Errors
    ///
    /// Returns an error if flushing the database fails.
    pub fn flush_db(&mut self) -> anyhow::Result<()> {
        match &mut self.database {
            Some(database) => database.flush(),
            None => Ok(()),
        }
    }

    /// Adds a raw bytes `value` to the cache under the `key`.
    ///
    /// The cache stores only raw bytes; interpretation is the caller's responsibility.
    /// The `position_oms:` key prefix is reserved for position OMS metadata.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the key is invalid or reserved, the value is empty, or the backing
    /// reports a DeFi currency integrity conflict.
    pub fn add(&mut self, key: &str, value: Bytes) -> anyhow::Result<()> {
        // Keys are opaque and may embed exchange symbols, which need not be ASCII
        check_valid_string_utf8(key, stringify!(key))?;
        check_predicate_false(value.is_empty(), stringify!(value))?;
        anyhow::ensure!(
            !key.starts_with(POSITION_OMS_KEY_PREFIX),
            "Cache key prefix {POSITION_OMS_KEY_PREFIX} is reserved for position OMS metadata"
        );

        log::debug!("Adding general {key}");
        self.general.insert(key.to_string(), value.clone());

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist entry {key}"),
                database.add(key.to_string(), value),
            )?;
        }

        Ok(())
    }

    /// Adds an `OrderBook` to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_order_book(&mut self, book: OrderBook) -> anyhow::Result<()> {
        log::debug!("Adding `OrderBook` {}", book.instrument_id);

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            handle_persistence_result(
                format_args!("persist order book {}", book.instrument_id),
                database.add_order_book(&book),
            )?;
        }

        self.books.insert(book.instrument_id, book);
        Ok(())
    }

    /// Adds an `OwnOrderBook` to the cache.
    ///
    /// This operation updates memory only.
    #[expect(
        clippy::missing_errors_doc,
        reason = "infallible operation retains its existing public signature"
    )]
    pub fn add_own_order_book(&mut self, own_book: OwnOrderBook) -> anyhow::Result<()> {
        log::debug!("Adding `OwnOrderBook` {}", own_book.instrument_id);

        self.own_books.insert(own_book.instrument_id, own_book);
        Ok(())
    }

    /// Adds the `mark_price` update to the cache.
    ///
    /// This operation updates memory only.
    #[expect(
        clippy::missing_errors_doc,
        reason = "infallible operation retains its existing public signature"
    )]
    pub fn add_mark_price(&mut self, mark_price: MarkPriceUpdate) -> anyhow::Result<()> {
        log::debug!("Adding `MarkPriceUpdate` for {}", mark_price.instrument_id);

        if self.config.save_market_data {
            // TODO: Placeholder and return Result for consistency
        }

        let mark_prices_deque = self
            .mark_prices
            .entry(mark_price.instrument_id)
            .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
        mark_prices_deque.push_front(mark_price);
        Ok(())
    }

    /// Adds the `index_price` update to the cache.
    ///
    /// This operation updates memory only.
    #[expect(
        clippy::missing_errors_doc,
        reason = "infallible operation retains its existing public signature"
    )]
    pub fn add_index_price(&mut self, index_price: IndexPriceUpdate) -> anyhow::Result<()> {
        log::debug!(
            "Adding `IndexPriceUpdate` for {}",
            index_price.instrument_id
        );

        if self.config.save_market_data {
            // TODO: Placeholder and return Result for consistency
        }

        let index_prices_deque = self
            .index_prices
            .entry(index_price.instrument_id)
            .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
        index_prices_deque.push_front(index_price);
        Ok(())
    }

    /// Adds the `funding_rate` update to the cache.
    ///
    /// This operation updates memory only.
    #[expect(
        clippy::missing_errors_doc,
        reason = "infallible operation retains its existing public signature"
    )]
    pub fn add_funding_rate(&mut self, funding_rate: FundingRateUpdate) -> anyhow::Result<()> {
        log::debug!(
            "Adding `FundingRateUpdate` for {}",
            funding_rate.instrument_id
        );

        if self.config.save_market_data {
            // TODO: Placeholder and return Result for consistency
        }

        let funding_rates_deque = self
            .funding_rates
            .entry(funding_rate.instrument_id)
            .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
        funding_rates_deque.push_front(funding_rate);
        Ok(())
    }

    /// Adds the given `funding rates` to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the slice is empty or the backing reports a DeFi currency integrity error.
    pub fn add_funding_rates(&mut self, funding_rates: &[FundingRateUpdate]) -> anyhow::Result<()> {
        check_slice_not_empty(funding_rates, stringify!(funding_rates))?;

        log::debug!("Adding `FundingRateUpdate`[{}]", funding_rates.len());

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            for funding_rate in funding_rates {
                handle_persistence_result(
                    format_args!("persist funding rate {}", funding_rate.instrument_id),
                    database.add_funding_rate(funding_rate),
                )?;
            }
        }

        for funding_rate in funding_rates {
            let funding_rate_deque = self
                .funding_rates
                .entry(funding_rate.instrument_id)
                .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
            funding_rate_deque.push_front(*funding_rate);
        }

        Ok(())
    }

    /// Adds the `instrument_status` update to the cache.
    ///
    /// This operation updates memory only.
    #[expect(
        clippy::missing_errors_doc,
        reason = "infallible operation retains its existing public signature"
    )]
    pub fn add_instrument_status(&mut self, status: InstrumentStatus) -> anyhow::Result<()> {
        log::debug!("Adding `InstrumentStatus` for {}", status.instrument_id);

        if self.config.save_market_data {
            // TODO: Placeholder and return Result for consistency
        }

        let statuses_deque = self
            .instrument_statuses
            .entry(status.instrument_id)
            .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
        statuses_deque.push_front(status);
        Ok(())
    }

    /// Adds an instrument close to the cache.
    ///
    /// A close already cached for the same instrument is overwritten.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_instrument_close(&mut self, close: InstrumentClose) -> anyhow::Result<()> {
        log::debug!("Adding `InstrumentClose` for {}", close.instrument_id);

        if let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("persist instrument close {}", close.instrument_id),
                database.add_instrument_close(&close),
            )?;
        }

        self.cache_instrument_close(close);
        Ok(())
    }

    /// Stores the latest close in memory without writing it to the backing database.
    pub fn cache_instrument_close(&mut self, close: InstrumentClose) {
        self.instrument_closes.insert(close.instrument_id, close);
    }

    /// Adds the `quote` tick to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_quote(&mut self, quote: QuoteTick) -> anyhow::Result<()> {
        log::debug!("Adding `QuoteTick` {}", quote.instrument_id);

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            handle_persistence_result(
                format_args!("persist quote {}", quote.instrument_id),
                database.add_quote(&quote),
            )?;
        }

        let quotes_deque = self
            .quotes
            .entry(quote.instrument_id)
            .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
        quotes_deque.push_front(quote);
        Ok(())
    }

    /// Adds the `quotes` to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the slice is empty or the backing reports a DeFi currency integrity error.
    pub fn add_quotes(&mut self, quotes: &[QuoteTick]) -> anyhow::Result<()> {
        check_slice_not_empty(quotes, stringify!(quotes))?;

        log::debug!("Adding `QuoteTick`[{}]", quotes.len());

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            for quote in quotes {
                handle_persistence_result(
                    format_args!("persist quote {}", quote.instrument_id),
                    database.add_quote(quote),
                )?;
            }
        }

        for quote in quotes {
            let quotes_deque = self
                .quotes
                .entry(quote.instrument_id)
                .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
            quotes_deque.push_front(*quote);
        }

        Ok(())
    }

    /// Adds the `trade` tick to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_trade(&mut self, trade: TradeTick) -> anyhow::Result<()> {
        log::debug!("Adding `TradeTick` {}", trade.instrument_id);

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            handle_persistence_result(
                format_args!("persist trade {}", trade.instrument_id),
                database.add_trade(&trade),
            )?;
        }

        let trades_deque = self
            .trades
            .entry(trade.instrument_id)
            .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
        trades_deque.push_front(trade);
        Ok(())
    }

    /// Adds the give `trades` to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the slice is empty or the backing reports a DeFi currency integrity error.
    pub fn add_trades(&mut self, trades: &[TradeTick]) -> anyhow::Result<()> {
        check_slice_not_empty(trades, stringify!(trades))?;

        log::debug!("Adding `TradeTick`[{}]", trades.len());

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            for trade in trades {
                handle_persistence_result(
                    format_args!("persist trade {}", trade.instrument_id),
                    database.add_trade(trade),
                )?;
            }
        }

        for trade in trades {
            let trades_deque = self
                .trades
                .entry(trade.instrument_id)
                .or_insert_with(|| BoundedVecDeque::new(self.config.data_capacity));
            trades_deque.push_front(*trade);
        }

        Ok(())
    }

    /// Adds the `bar` to the cache, keeping the per-`bar_type` series newest-first.
    ///
    /// A newer bar is pushed, an older `ts_event` is skipped, and an equal
    /// `ts_event` replaces the front bar for time bars.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_bar(&mut self, bar: Bar) -> anyhow::Result<()> {
        log::debug!("Adding `Bar` {}", bar.bar_type);

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            handle_persistence_result(
                format_args!("persist bar {}", bar.bar_type),
                database.add_bar(&bar),
            )?;
        }

        let bars = self
            .bars
            .entry(bar.bar_type)
            .or_insert_with(|| BoundedVecDeque::new(self.config.bar_capacity));
        insert_bar(bars, bar);
        Ok(())
    }

    /// Adds the `bars` to the cache, each following [`Cache::add_bar`].
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the slice is empty or the backing reports a DeFi currency integrity error.
    pub fn add_bars(&mut self, bars: &[Bar]) -> anyhow::Result<()> {
        check_slice_not_empty(bars, stringify!(bars))?;

        log::debug!("Adding `Bar`[{}]", bars.len());

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            for bar in bars {
                handle_persistence_result(
                    format_args!("persist bar {}", bar.bar_type),
                    database.add_bar(bar),
                )?;
            }
        }

        for bar in bars {
            let bars_deque = self
                .bars
                .entry(bar.bar_type)
                .or_insert_with(|| BoundedVecDeque::new(self.config.bar_capacity));
            insert_bar(bars_deque, *bar);
        }

        Ok(())
    }

    /// Adds the historical `bar` at its ordered position in the series.
    ///
    /// Request-generated bars are added this way, since the cache is their only
    /// delivery path: bars older than the front are kept rather than skipped.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_bar_historical(&mut self, bar: Bar) -> anyhow::Result<()> {
        log::debug!("Adding historical `Bar` {}", bar.bar_type);

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            handle_persistence_result(
                format_args!("persist bar {}", bar.bar_type),
                database.add_bar(&bar),
            )?;
        }

        let bars = self
            .bars
            .entry(bar.bar_type)
            .or_insert_with(|| BoundedVecDeque::new(self.config.bar_capacity));
        insert_bar_historical(bars, bar);
        Ok(())
    }

    /// Adds custom data as the newest entry in its bounded history.
    ///
    /// Each data type topic has its own history, limited by `CacheConfig::data_capacity`.
    /// This operation updates memory only.
    pub fn add_custom_data(&mut self, data: CustomData) {
        if let Some(history) = self.custom_data.get_mut(&data.data_type) {
            history.push_front(data);
        } else {
            let data_type = data.data_type.clone();
            let mut history = BoundedVecDeque::new(self.config.data_capacity);
            history.push_front(data);
            self.custom_data.insert(data_type, history);
        }
    }

    /// Adds the `greeks` data to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_greeks(&mut self, greeks: GreeksData) -> anyhow::Result<()> {
        log::debug!("Adding `GreeksData` {}", greeks.instrument_id);

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            handle_persistence_result(
                format_args!("persist Greeks {}", greeks.instrument_id),
                database.add_greeks(&greeks),
            )?;
        }

        self.greeks.insert(greeks.instrument_id, greeks);
        Ok(())
    }

    /// Gets the greeks data for the `instrument_id`.
    pub fn greeks(&self, instrument_id: &InstrumentId) -> Option<GreeksData> {
        self.greeks.get(instrument_id).cloned()
    }

    /// Adds exchange-provided option greeks to the cache.
    pub fn add_option_greeks(&mut self, greeks: OptionGreeks) {
        log::debug!("Adding `OptionGreeks` {}", greeks.instrument_id);
        self.option_greeks.insert(greeks.instrument_id, greeks);
    }

    /// Gets a reference to the exchange-provided option greeks for the `instrument_id`.
    #[must_use]
    pub fn option_greeks(&self, instrument_id: &InstrumentId) -> Option<&OptionGreeks> {
        self.option_greeks.get(instrument_id)
    }

    /// Adds the `yield_curve` data to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The yield curve fails [`YieldCurve::validate`].
    /// - The backing reports a DeFi currency integrity error.
    pub fn add_yield_curve(&mut self, yield_curve: YieldCurve) -> anyhow::Result<()> {
        yield_curve.validate()?;

        log::debug!("Adding `YieldCurve` {}", yield_curve.curve_name);

        if self.config.save_market_data
            && let Some(database) = &mut self.database
        {
            handle_persistence_result(
                format_args!("persist yield curve {}", yield_curve.curve_name),
                database.add_yield_curve(&yield_curve),
            )?;
        }

        self.yield_curves
            .insert(yield_curve.curve_name.clone(), yield_curve);
        Ok(())
    }

    /// Gets the yield curve for the `key`.
    pub fn yield_curve(&self, key: &str) -> Option<Box<dyn Fn(f64) -> f64>> {
        self.yield_curve_ref(key).map(|curve| {
            let curve_clone = curve.clone();
            Box::new(move |expiry_in_years: f64| curve_clone.get_rate(expiry_in_years))
                as Box<dyn Fn(f64) -> f64>
        })
    }

    pub(crate) fn yield_curve_for_instrument(
        &self,
        instrument_id: &InstrumentId,
    ) -> Option<&YieldCurve> {
        if self.yield_curves.is_empty() {
            return None;
        }

        self.yield_curve_ref(&instrument_id.to_string())
    }

    /// Returns the stored yield curve for `key`, or `None` if absent.
    #[must_use]
    pub fn yield_curve_ref(&self, key: &str) -> Option<&YieldCurve> {
        self.yield_curves.get(key)
    }

    /// Iterates over stored yield curves in arbitrary order.
    pub fn yield_curves(&self) -> impl ExactSizeIterator<Item = &YieldCurve> {
        self.yield_curves.values()
    }

    /// Adds the `currency` to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the currency definition conflicts with existing state or the backing
    /// reports a DeFi currency integrity error.
    pub fn add_currency(&mut self, currency: Currency) -> anyhow::Result<()> {
        #[cfg(feature = "defi")]
        let token = nautilus_model::defi::currency::check(currency)?.is_some();
        #[cfg(feature = "defi")]
        if token {
            self.check_cached_token_currency(currency.code)?;
            Currency::register(currency, false)?;
        }

        if self.currencies.contains_key(&currency.code) {
            return Ok(());
        }

        log::debug!("Adding `Currency` {}", currency.code);

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist currency {}", currency.code),
                database.add_currency(&currency),
            )?;
        }

        self.currencies.insert(currency.code, currency);

        #[cfg(feature = "defi")]
        if token {
            self.defi.add_currency(currency.code);
        }

        Ok(())
    }

    /// Adds the `instrument` to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument or its currency identities conflict with existing state,
    /// or the backing reports a DeFi currency integrity error.
    pub fn add_instrument(&mut self, instrument: InstrumentAny) -> anyhow::Result<()> {
        log::debug!("Adding `Instrument` {}", instrument.id());

        #[cfg(feature = "defi")]
        let migration = self.check_instrument_migration(&instrument)?;

        // Ensure currencies exist in cache - safe to call repeatedly as add_currency is idempotent
        if let Some(base_currency) = instrument.base_currency() {
            self.add_currency(base_currency)?;
        }

        self.add_currency(instrument.quote_currency())?;
        self.add_currency(instrument.settlement_currency())?;
        if let Some(currency) = instrument.strike_currency() {
            self.add_currency(currency)?;
        }

        if let Some(database) = &mut self.database {
            #[cfg(feature = "defi")]
            if let Some(migration) = migration {
                handle_persistence_result(
                    format_args!("persist instrument {}", instrument.id()),
                    database.add_defi_instrument(&instrument, migration),
                )?;
            } else {
                handle_persistence_result(
                    format_args!("persist instrument {}", instrument.id()),
                    database.add_instrument(&instrument),
                )?;
            }

            #[cfg(not(feature = "defi"))]
            handle_persistence_result(
                format_args!("persist instrument {}", instrument.id()),
                database.add_instrument(&instrument),
            )?;
        }

        self.instruments.insert(instrument.id(), instrument);
        Ok(())
    }

    /// Adds the `synthetic` instrument to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_synthetic(&mut self, synthetic: SyntheticInstrument) -> anyhow::Result<()> {
        log::debug!("Adding `SyntheticInstrument` {}", synthetic.id);

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist synthetic {}", synthetic.id),
                database.add_synthetic(&synthetic),
            )?;
        }

        self.synthetics.insert(synthetic.id, synthetic);
        Ok(())
    }

    /// The currencies an account state references: its balances, its margins and its base currency.
    fn state_currencies(state: &AccountState) -> impl Iterator<Item = Currency> + '_ {
        state
            .balances
            .iter()
            .map(|balance| balance.currency)
            .chain(state.margins.iter().map(|margin| margin.currency))
            .chain(state.base_currency)
    }

    /// Persists the currencies an account references, so a restart can restore them.
    ///
    /// An account can hold collateral in a currency no instrument carries, and a `Currency`
    /// persists as its bare code, so without this the account cannot be decoded in a process
    /// where that code was never registered. Mirrors what [`Self::add_instrument`] does for an
    /// instrument's base, quote and settlement currencies.
    fn add_account_currencies(&mut self, account: &AccountAny) -> anyhow::Result<()> {
        let Some(state) = account.last_event() else {
            return Ok(());
        };

        for currency in Self::state_currencies(&state) {
            self.add_currency(currency)?;
        }

        Ok(())
    }

    /// Adds the `account` to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if a referenced currency conflicts with existing state or the backing
    /// reports a DeFi currency integrity error.
    pub fn add_account(&mut self, account: AccountAny) -> anyhow::Result<()> {
        log::debug!("Adding `Account` {}", account.id());

        self.add_account_currencies(&account)?;

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist account {}", account.id()),
                database.add_account(&account),
            )?;
        }

        let account_id = account.id();
        self.accounts.insert(account_id, SharedCell::new(account));
        self.index.add_venue_account(account_id);
        Ok(())
    }

    /// Indexes the `client_order_id` with the `venue_order_id`.
    ///
    /// The `overwrite` parameter determines whether to overwrite any existing cached identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the client already has a different venue order ID and `overwrite` is
    /// false, or if the venue order ID is owned by a different client order.
    pub fn add_venue_order_id(
        &mut self,
        client_order_id: &ClientOrderId,
        venue_order_id: &VenueOrderId,
        overwrite: bool,
    ) -> anyhow::Result<()> {
        self.validate_venue_order_id_claim(client_order_id, venue_order_id, overwrite)?;

        self.index
            .client_order_ids
            .insert(*client_order_id, *venue_order_id);
        self.index
            .venue_order_ids
            .insert(*venue_order_id, *client_order_id);

        Ok(())
    }

    /// Indexes the reverse alias `venue_order_id` to `client_order_id` for routing.
    ///
    /// Unlike [`Cache::add_venue_order_id`], an existing forward mapping for the client
    /// order is never moved, so superseded venue order ID generations from mass status
    /// reports register idempotently. The forward mapping's authority stays with order
    /// event application via [`Cache::update_order`].
    ///
    /// # Errors
    ///
    /// Returns an error if the venue order ID is owned by a different client order.
    pub fn index_venue_order_id(
        &mut self,
        client_order_id: &ClientOrderId,
        venue_order_id: &VenueOrderId,
    ) -> anyhow::Result<()> {
        self.validate_venue_order_id_ownership(client_order_id, venue_order_id)?;

        self.index
            .venue_order_ids
            .insert(*venue_order_id, *client_order_id);
        self.index
            .client_order_ids
            .entry(*client_order_id)
            .or_insert(*venue_order_id);

        Ok(())
    }

    fn validate_venue_order_id_claim(
        &self,
        client_order_id: &ClientOrderId,
        venue_order_id: &VenueOrderId,
        overwrite: bool,
    ) -> anyhow::Result<()> {
        self.validate_venue_order_id_ownership(client_order_id, venue_order_id)?;
        if let Some(existing_venue_order_id) = self.index.client_order_ids.get(client_order_id)
            && !overwrite
            && existing_venue_order_id != venue_order_id
        {
            anyhow::bail!(
                "Existing {existing_venue_order_id} for {client_order_id}
                    did not match the given {venue_order_id}.
                    If you are writing a test then try a different `venue_order_id`,
                    otherwise this is probably a bug."
            );
        }

        Ok(())
    }

    fn validate_venue_order_id_ownership(
        &self,
        client_order_id: &ClientOrderId,
        venue_order_id: &VenueOrderId,
    ) -> anyhow::Result<()> {
        if let Some(existing_client_order_id) = self.index.venue_order_ids.get(venue_order_id)
            && existing_client_order_id != client_order_id
        {
            return Err(VenueOrderIdOwnershipError {
                venue_order_id: *venue_order_id,
                existing_client_order_id: *existing_client_order_id,
                claimant_client_order_id: *client_order_id,
            }
            .into());
        }

        Ok(())
    }

    /// Adds the `order` to the cache indexed with any given identifiers.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Parameters
    ///
    /// `replace_existing`: Replaces an existing order with the same client order ID. Emulated
    /// orders use this when release transforms them into another order type.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The client order ID exists and `replace_existing` is false.
    /// - The order claims a venue order ID that belongs to another order.
    /// - The backing reports a DeFi currency integrity error.
    pub fn add_order(
        &mut self,
        order: OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        replace_existing: bool,
    ) -> anyhow::Result<()> {
        let instrument_id = order.instrument_id();
        let venue = instrument_id.venue;
        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let exec_algorithm_id = order.exec_algorithm_id();
        let exec_spawn_id = order.exec_spawn_id();

        if !replace_existing {
            check_key_not_in_map(
                &client_order_id,
                &self.orders,
                stringify!(client_order_id),
                stringify!(orders),
            )?;
        }

        log::debug!("Adding {order:?}");

        let old_order_cell = self.orders.get(&client_order_id).cloned();
        self.index_order_venue_ids(&order, old_order_cell.is_some())?;
        if let Some(old_order_cell) = &old_order_cell {
            self.clear_replaced_order_indexes(old_order_cell, &order, position_id);
        }

        self.index.orders.insert(client_order_id);
        Self::index_order_status(&mut self.index, &order);

        self.index
            .order_strategy
            .insert(client_order_id, strategy_id);
        self.index.strategies.insert(strategy_id);

        // Update venue -> orders index
        self.index
            .venue_orders
            .entry(venue)
            .or_default()
            .insert(client_order_id);

        // Update instrument -> orders index
        self.index
            .instrument_orders
            .entry(instrument_id)
            .or_default()
            .insert(client_order_id);

        // Update strategy -> orders index
        self.index
            .strategy_orders
            .entry(strategy_id)
            .or_default()
            .insert(client_order_id);

        // Update account -> orders index (if account_id known at creation)
        if let Some(account_id) = order.account_id() {
            self.index
                .account_orders
                .entry(account_id)
                .or_default()
                .insert(client_order_id);
        }

        // Update exec_algorithm -> orders index
        if let Some(exec_algorithm_id) = exec_algorithm_id {
            self.index.exec_algorithms.insert(exec_algorithm_id);

            self.index
                .exec_algorithm_orders
                .entry(exec_algorithm_id)
                .or_default()
                .insert(client_order_id);
        }

        // Update exec_spawn -> orders index
        if let Some(exec_spawn_id) = exec_spawn_id {
            self.index
                .exec_spawn_orders
                .entry(exec_spawn_id)
                .or_default()
                .insert(client_order_id);
        }

        // Index position ID if provided
        if let Some(position_id) = position_id {
            self.index_position_id_in_memory(&position_id, &venue, &client_order_id, &strategy_id);
        }

        // Index client ID if provided
        if let Some(client_id) = client_id {
            self.index.order_client.insert(client_order_id, client_id);
            log::debug!("Indexed {client_id:?}");
        }

        // Reuse the existing cell on replace so the canonical entry stays in place
        // rather than orphaning a stale cell.
        let order_cell = if let Some(order_cell) = old_order_cell {
            *order_cell.borrow_mut() = order;
            order_cell
        } else {
            let order_cell = SharedCell::new(order);
            self.orders.insert(client_order_id, order_cell.clone());
            order_cell
        };

        if let Some(position_id) = position_id {
            self.persist_position_id(&position_id, &client_order_id)?;
        }

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist order {client_order_id}"),
                database.add_order(&order_cell.borrow(), client_id),
            )?;
            // TODO: Implement
            // if self.config.snapshot_orders {
            //     database.snapshot_order_state(order)?;
            // }
        }

        Ok(())
    }

    fn index_order_venue_ids(&mut self, order: &OrderAny, replacing: bool) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id();
        let current_venue_order_id = order.venue_order_id();
        let venue_order_ids = order.venue_order_ids();
        for venue_order_id in &venue_order_ids {
            self.validate_venue_order_id_ownership(&client_order_id, venue_order_id)?;
        }

        if let Some(venue_order_id) = current_venue_order_id {
            self.add_venue_order_id(&client_order_id, &venue_order_id, true)?;
        } else if replacing {
            self.index.client_order_ids.remove(&client_order_id);
        }

        for venue_order_id in venue_order_ids {
            self.index
                .venue_order_ids
                .insert(*venue_order_id, client_order_id);
        }

        Ok(())
    }

    fn clear_replaced_order_indexes(
        &mut self,
        old_order_cell: &SharedCell<OrderAny>,
        order: &OrderAny,
        position_id: Option<PositionId>,
    ) {
        let client_order_id = order.client_order_id();
        let old_order = old_order_cell.borrow();

        if let Some(position_id) = position_id {
            Self::remove_replaced_order_position_memberships(
                &mut self.index,
                &self.positions,
                &old_order,
                position_id,
            );
        }

        Self::remove_replaced_order_filter_memberships(&mut self.index, &old_order, order);

        self.index.orders_active_local.remove(&client_order_id);
        self.index.orders_open.remove(&client_order_id);
        self.index.orders_closed.remove(&client_order_id);
        self.index.orders_emulated.remove(&client_order_id);
        self.index.orders_inflight.remove(&client_order_id);
        if order.is_closed() {
            self.index.orders_pending_cancel.remove(&client_order_id);
        }
    }

    fn index_order_status(index: &mut CacheIndex, order: &OrderAny) {
        let client_order_id = order.client_order_id();
        if order.is_active_local() {
            index.orders_active_local.insert(client_order_id);
        }

        if order.is_open() {
            index.orders_open.insert(client_order_id);
        }

        if order.is_closed() {
            index.orders_closed.insert(client_order_id);
        }

        if order.emulation_trigger().is_some() && !order.is_closed() {
            index.orders_emulated.insert(client_order_id);
        }

        if order.is_inflight() {
            index.orders_inflight.insert(client_order_id);
        }
    }

    fn remove_replaced_order_filter_memberships(
        index: &mut CacheIndex,
        old_order: &OrderAny,
        replacement: &OrderAny,
    ) {
        let client_order_id = old_order.client_order_id();
        let old_instrument_id = old_order.instrument_id();
        let new_instrument_id = replacement.instrument_id();
        let old_venue = old_instrument_id.venue;
        let old_strategy_id = old_order.strategy_id();

        if old_venue != new_instrument_id.venue
            && Self::remove_from_bucket(&mut index.venue_orders, &old_venue, &client_order_id)
        {
            index.venue_orders.remove(&old_venue);
        }

        if old_instrument_id != new_instrument_id {
            let became_empty = Self::remove_from_bucket(
                &mut index.instrument_orders,
                &old_instrument_id,
                &client_order_id,
            );
            let has_positions = index
                .instrument_positions
                .get(&old_instrument_id)
                .is_some_and(|positions| !positions.is_empty());

            if became_empty && !has_positions {
                index.instrument_orders.remove(&old_instrument_id);
            }
        }

        if old_strategy_id != replacement.strategy_id() {
            let became_empty = Self::remove_from_bucket(
                &mut index.strategy_orders,
                &old_strategy_id,
                &client_order_id,
            );
            let has_positions = index
                .strategy_positions
                .get(&old_strategy_id)
                .is_some_and(|positions| !positions.is_empty());

            if became_empty && !has_positions {
                index.strategy_orders.remove(&old_strategy_id);
                index.strategies.remove(&old_strategy_id);
            }
        }

        if let Some(account_id) = old_order.account_id()
            && Some(account_id) != replacement.account_id()
            && Self::remove_from_bucket(&mut index.account_orders, &account_id, &client_order_id)
        {
            index.account_orders.remove(&account_id);
        }

        if let Some(exec_algorithm_id) = old_order.exec_algorithm_id()
            && Some(exec_algorithm_id) != replacement.exec_algorithm_id()
            && Self::remove_from_bucket(
                &mut index.exec_algorithm_orders,
                &exec_algorithm_id,
                &client_order_id,
            )
        {
            index.exec_algorithm_orders.remove(&exec_algorithm_id);
            index.exec_algorithms.remove(&exec_algorithm_id);
        }

        if let Some(exec_spawn_id) = old_order.exec_spawn_id()
            && Some(exec_spawn_id) != replacement.exec_spawn_id()
            && Self::remove_from_bucket(
                &mut index.exec_spawn_orders,
                &exec_spawn_id,
                &client_order_id,
            )
        {
            index.exec_spawn_orders.remove(&exec_spawn_id);
        }
    }

    fn remove_replaced_order_position_memberships(
        index: &mut CacheIndex,
        positions: &AHashMap<PositionId, SharedCell<Position>>,
        old_order: &OrderAny,
        new_position_id: PositionId,
    ) {
        let client_order_id = old_order.client_order_id();
        let indexed_position_id = index.order_position.get(&client_order_id).copied();
        let mut removed_position_id = None;
        for old_position_id in [indexed_position_id, old_order.position_id()]
            .into_iter()
            .flatten()
        {
            if old_position_id == new_position_id || removed_position_id == Some(old_position_id) {
                continue;
            }

            removed_position_id = Some(old_position_id);
            Self::remove_replaced_order_position_membership(
                index,
                positions,
                client_order_id,
                old_position_id,
                old_order.instrument_id().venue,
            );
        }
    }

    fn remove_replaced_order_position_membership(
        index: &mut CacheIndex,
        positions: &AHashMap<PositionId, SharedCell<Position>>,
        client_order_id: ClientOrderId,
        old_position_id: PositionId,
        old_venue: Venue,
    ) {
        let has_other_orders = if let Some(orders) = index.position_orders.get_mut(&old_position_id)
        {
            orders.remove(&client_order_id);
            !orders.is_empty()
        } else {
            index
                .order_position
                .iter()
                .any(|(candidate_id, candidate)| {
                    *candidate_id != client_order_id && *candidate == old_position_id
                })
        };

        if positions.contains_key(&old_position_id) || has_other_orders {
            return;
        }

        index.position_orders.remove(&old_position_id);
        if let Some(strategy_id) = index.position_strategy.remove(&old_position_id)
            && Self::remove_from_bucket(
                &mut index.strategy_positions,
                &strategy_id,
                &old_position_id,
            )
        {
            index.strategy_positions.remove(&strategy_id);
        }

        if Self::remove_from_bucket(&mut index.venue_positions, &old_venue, &old_position_id) {
            index.venue_positions.remove(&old_venue);
        }
    }

    fn remove_from_bucket<K: Eq + std::hash::Hash, V: Eq + std::hash::Hash>(
        buckets: &mut AHashMap<K, AHashSet<V>>,
        key: &K,
        member: &V,
    ) -> bool {
        buckets.get_mut(key).is_some_and(|members| {
            members.remove(member);
            members.is_empty()
        })
    }

    /// Claims the execution-client origin for one or more cached orders.
    ///
    /// Claims are write-once: an unclaimed order is assigned to `client_id`, a matching existing
    /// claim is idempotent, and a conflicting claim is rejected. The complete batch is validated
    /// before any in-memory index is changed.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - An order is missing from the cache.
    /// - The batch requests conflicting clients for the same order.
    /// - An existing claim names another client.
    /// - The backing reports a DeFi currency integrity error.
    pub fn claim_order_clients(
        &mut self,
        claims: &[(ClientOrderId, ClientId)],
    ) -> anyhow::Result<()> {
        let mut requested = AHashMap::with_capacity(claims.len());
        let mut ordered_claims = Vec::with_capacity(claims.len());
        for (client_order_id, client_id) in claims {
            if let Some(existing_client_id) = requested.get(client_order_id) {
                if existing_client_id != client_id {
                    anyhow::bail!(
                        "Conflicting execution client claims for {client_order_id}: \
                         {existing_client_id} and {client_id}"
                    );
                }

                continue;
            }

            requested.insert(*client_order_id, *client_id);
            ordered_claims.push((*client_order_id, *client_id));
        }

        let mut pending_claims = Vec::with_capacity(ordered_claims.len());
        for (client_order_id, client_id) in ordered_claims {
            if !self.orders.contains_key(&client_order_id) {
                return Err(OrderLookupError::not_found(client_order_id).into());
            }

            match self.index.order_client.get(&client_order_id) {
                Some(existing_client_id) if *existing_client_id == client_id => {}
                Some(existing_client_id) => {
                    anyhow::bail!(
                        "Order {client_order_id} is already claimed by execution client \
                         {existing_client_id} and cannot be claimed by {client_id}"
                    );
                }
                None => pending_claims.push((client_order_id, client_id)),
            }
        }

        if pending_claims.is_empty() {
            return Ok(());
        }

        if let Some(database) = &self.database {
            handle_persistence_result(
                "persist execution client claims",
                database.index_order_clients(&pending_claims),
            )?;
        }

        for (client_order_id, client_id) in pending_claims {
            self.index.order_client.insert(client_order_id, client_id);
            log::debug!("Claimed {client_order_id} for execution client {client_id}");
        }

        Ok(())
    }

    /// Adds the `order_list` to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the order list ID is already contained in the cache.
    pub fn add_order_list(&mut self, order_list: OrderList) -> anyhow::Result<()> {
        let order_list_id = order_list.id;
        check_key_not_in_map(
            &order_list_id,
            &self.order_lists,
            stringify!(order_list_id),
            stringify!(order_lists),
        )?;

        log::debug!("Adding {order_list}");
        self.order_lists.insert(order_list_id, order_list);
        Ok(())
    }

    /// Indexes the `position_id` with the other given IDs.
    ///
    /// A cached `EXTERNAL` position retains its ownership when an order from another strategy
    /// is linked to it. Otherwise, the supplied `strategy_id` applies.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn add_position_id(
        &mut self,
        position_id: &PositionId,
        venue: &Venue,
        client_order_id: &ClientOrderId,
        strategy_id: &StrategyId,
    ) -> anyhow::Result<()> {
        self.index_position_id_in_memory(position_id, venue, client_order_id, strategy_id);
        self.persist_position_id(position_id, client_order_id)
    }

    fn index_position_id_in_memory(
        &mut self,
        position_id: &PositionId,
        venue: &Venue,
        client_order_id: &ClientOrderId,
        strategy_id: &StrategyId,
    ) {
        self.index_position(position_id, venue, strategy_id);
        self.index_order_position(client_order_id, Some(*position_id));
    }

    fn index_order_position(
        &mut self,
        client_order_id: &ClientOrderId,
        position_id: Option<PositionId>,
    ) {
        let old_position_id = match position_id {
            Some(position_id) => self
                .index
                .order_position
                .insert(*client_order_id, position_id),
            None => self.index.order_position.remove(client_order_id),
        };

        if let Some(old_position_id) = old_position_id
            && Some(old_position_id) != position_id
            && let Some(orders) = self.index.position_orders.get_mut(&old_position_id)
            && self.positions.get(&old_position_id).is_none_or(|position| {
                position
                    .borrow()
                    .events
                    .iter()
                    .all(|fill| fill.client_order_id != *client_order_id)
            })
        {
            orders.remove(client_order_id);
        }

        if let Some(position_id) = position_id {
            self.index
                .position_orders
                .entry(position_id)
                .or_default()
                .insert(*client_order_id);
        }
    }

    fn persist_position_id(
        &mut self,
        position_id: &PositionId,
        client_order_id: &ClientOrderId,
    ) -> anyhow::Result<()> {
        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist order position {client_order_id}"),
                database.index_order_position(*client_order_id, *position_id),
            )?;
        }

        Ok(())
    }

    fn index_position(
        &mut self,
        position_id: &PositionId,
        venue: &Venue,
        strategy_id: &StrategyId,
    ) {
        let strategy_id = self
            .positions
            .get(position_id)
            .map(|position| position.borrow().strategy_id)
            .filter(StrategyId::is_external)
            .unwrap_or(*strategy_id);

        // Index: PositionId -> StrategyId
        self.index
            .position_strategy
            .insert(*position_id, strategy_id);

        // Every position has a reverse-order bucket, including orderless positions.
        self.index.position_orders.entry(*position_id).or_default();

        // Index: StrategyId -> set[PositionId]
        self.index
            .strategy_positions
            .entry(strategy_id)
            .or_default()
            .insert(*position_id);

        // Index: Venue -> set[PositionId]
        self.index
            .venue_positions
            .entry(*venue)
            .or_default()
            .insert(*position_id);
    }

    // Propagates parent OTO `position_id` to contingent children that are missing one.
    //
    // Recovers from a partial-write window during fill handling: the fill-time path in the
    // execution engine assigns `position_id` to each contingent child in a non-atomic loop
    // (`set_position_id` then `add_position_id`), so a crash mid-loop can leave the database
    // with the parent updated and some children un-updated. This pass re-applies any missing
    // assignments after load.
    fn assign_position_ids_to_contingencies(&mut self) {
        let mut assignments: Vec<(PositionId, ClientOrderId)> = Vec::new();

        for parent_order_cell in self.orders.values() {
            let parent = parent_order_cell.borrow();
            if parent.contingency_type() != Some(ContingencyType::Oto) {
                continue;
            }

            let Some(parent_position_id) = parent.position_id() else {
                continue;
            };

            if self.snapshot_position_conflicts(&parent, parent_position_id) {
                continue;
            }

            let Some(linked_order_ids) = parent.linked_order_ids() else {
                continue;
            };

            for client_order_id in linked_order_ids {
                let Some(contingent_order_cell) = self.orders.get(client_order_id) else {
                    log::error!("Contingency order {client_order_id} not found");
                    continue;
                };

                if !self.index.order_position.contains_key(client_order_id)
                    && contingent_order_cell.borrow().position_id().is_none()
                {
                    assignments.push((parent_position_id, *client_order_id));
                }
            }
        }

        for (position_id, client_order_id) in assignments {
            let Some((venue, strategy_id)) = self.orders.get(&client_order_id).map(|order_cell| {
                let mut contingent = order_cell.borrow_mut();
                contingent.set_position_id(Some(position_id));
                (contingent.instrument_id().venue, contingent.strategy_id())
            }) else {
                continue;
            };

            // Re-indexing through `add_position_id` also retries the best-effort backing write
            if let Err(e) =
                self.add_position_id(&position_id, &venue, &client_order_id, &strategy_id)
            {
                log::error!("Failed to re-index {client_order_id} -> {position_id}: {e}");
            }
        }
    }

    /// Adds the `position` to the cache.
    ///
    /// With [`OmsType::Unspecified`], the cache infers [`OmsType::Netting`] for IDs matching
    /// `{instrument_id}-{strategy_id}` or the account-scoped EXTERNAL NETTING ID.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if validating or serializing the position metadata fails, or the backing
    /// reports a DeFi currency integrity error.
    pub fn add_position(&mut self, position: &Position, oms_type: OmsType) -> anyhow::Result<()> {
        self.add_position_inner(position.clone(), oms_type, true, false)
    }

    /// Adds a position whose opening fill intentionally has no backing order.
    ///
    /// Resolves unspecified OMS types as [`Self::add_position`] does.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if validating or serializing the position metadata fails, or the backing
    /// reports a DeFi currency integrity error.
    pub fn add_position_without_order(
        &mut self,
        position: &Position,
        oms_type: OmsType,
    ) -> anyhow::Result<()> {
        self.add_position_inner(position.clone(), oms_type, false, false)
    }

    /// Replaces the cached position holding `position.id`, optionally moving the prior cycle's
    /// durable replay state into it.
    ///
    /// Pass `index_order` false when the opening fill intentionally has no backing order, matching
    /// [`Self::add_position_without_order`]. The carry runs under the same borrow as the swap, so a
    /// validation failure cannot leave the prior position stripped of its replay history.
    ///
    /// Resolves unspecified OMS types as [`Self::add_position`] does.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if validating or serializing the position metadata fails, or the backing
    /// reports a DeFi currency integrity error.
    pub fn replace_position(
        &mut self,
        position: &Position,
        oms_type: OmsType,
        index_order: bool,
        carry_replay_state: bool,
    ) -> anyhow::Result<()> {
        self.add_position_inner(position.clone(), oms_type, index_order, carry_replay_state)
    }

    fn add_position_inner(
        &mut self,
        mut position: Position,
        oms_type: OmsType,
        index_order: bool,
        carry_replay_state: bool,
    ) -> anyhow::Result<()> {
        let oms_type = resolve_position_oms(&position, oms_type);

        // Validate and serialize the OMS entry up front: both are construction failures, and
        // committing the position before they run would leave the cache mutated by one.
        // The key embeds the position ID, which embeds the instrument ID and venue
        // symbol, and exchange symbols may contain non-ASCII characters.
        let key = position_oms_key(position.id);
        check_valid_string_utf8(&key, stringify!(key))?;
        let value = Bytes::from(serde_json::to_vec(&oms_type)?);
        check_predicate_false(value.is_empty(), stringify!(value))?;

        let position_id = position.id;
        let strategy_id = position.strategy_id;
        let instrument_id = position.instrument_id;
        let account_id = position.account_id;
        let opening_order_id = position.opening_order_id;

        log::debug!("Adding {position}");

        // Reuse the existing cell on a NETTING reopen so the prior value is replaced in place,
        // which also lets the carried replay state move out of it instead of being copied. The
        // transfer and the swap share one borrow, so a failure above cannot strip the prior.
        let position_cell = if let Some(position_cell) = self.positions.get(&position_id).cloned() {
            let mut prior = position_cell.borrow_mut();
            if prior.instrument_id != instrument_id {
                self.index.position_pnl_bounds.clear();
            }

            if prior.account_id != account_id
                && Self::remove_from_bucket(
                    &mut self.index.account_positions,
                    &prior.account_id,
                    &position_id,
                )
            {
                self.index.account_positions.remove(&prior.account_id);
            }

            if carry_replay_state {
                position.transfer_replay_state_from(&mut prior);
            }

            *prior = position;
            drop(prior);
            position_cell
        } else {
            let position_cell = SharedCell::new(position);
            self.positions.insert(position_id, position_cell.clone());
            position_cell
        };

        self.index.position_oms.insert(position_id, oms_type);
        self.index.positions.insert(position_id);
        self.index.strategies.insert(strategy_id);
        self.index.strategy_orders.entry(strategy_id).or_default();

        if index_order {
            self.index_position_id_in_memory(
                &position_id,
                &instrument_id.venue,
                &opening_order_id,
                &strategy_id,
            );
        } else {
            self.index_position(&position_id, &instrument_id.venue, &strategy_id);
        }

        // Index: InstrumentId -> AHashSet
        let instrument_positions = self
            .index
            .instrument_positions
            .entry(instrument_id)
            .or_default();
        instrument_positions.insert(position_id);
        self.index
            .instrument_orders
            .entry(instrument_id)
            .or_default();

        // Index: AccountId -> AHashSet<PositionId>
        self.index
            .account_positions
            .entry(account_id)
            .or_default()
            .insert(position_id);
        self.refresh_position_indexes(&position_cell.borrow());

        log::debug!("Adding general {key}");
        self.general.insert(key, value);

        if index_order {
            self.persist_position_id(&position_id, &opening_order_id)?;
        }

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist position {position_id}"),
                database.add_position_with_oms(&position_cell.borrow(), oms_type),
            )?;
            // TODO: Implement position snapshots
            // if self.snapshot_positions {
            //     database.snapshot_position_state(
            //         position,
            //         position.ts_last,
            //         self.calculate_unrealized_pnl(&position),
            //     )?;
            // }
        }

        Ok(())
    }

    /// Updates the `account` in the cache.
    ///
    /// Reuses the existing cell when present so any held [`AccountRef`] handles continue to point
    /// at the canonical entry; only inserts a new cell when the account is unknown.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if a referenced currency conflicts with existing state or the backing
    /// reports a DeFi currency integrity error.
    pub fn update_account(&mut self, account: &AccountAny) -> anyhow::Result<()> {
        let account_id = account.id();
        match self.accounts.get(&account_id) {
            Some(account_cell) => *account_cell.borrow_mut() = account.clone(),
            None => {
                self.accounts
                    .insert(account_id, SharedCell::new(account.clone()));
            }
        }

        self.add_account_currencies(account)?;

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist account {account_id}"),
                database.update_account(account),
            )?;
        }

        Ok(())
    }

    /// Returns an owned `account`, removing its cache entry when ownership is exclusive.
    ///
    /// This supports hot paths which need owned account mutation without
    /// cloning the account event history. The cache is the sole owner of the
    /// account cell (the field is private and accessors only hand out
    /// lifetime-scoped [`AccountRef`] borrows). When the cache is the sole owner, the value is
    /// moved out of its cell rather than cloned.
    ///
    /// If another strong handle exists, the canonical entry remains cached and this returns
    /// `None`.
    #[must_use]
    pub fn take_account(&mut self, account_id: &AccountId) -> Option<AccountAny> {
        let cell = self.accounts.remove(account_id)?;
        let rc: Rc<RefCell<AccountAny>> = cell.into();
        match Rc::try_unwrap(rc) {
            Ok(cell) => Some(cell.into_inner()),
            Err(rc) => {
                log::error!(
                    "Cannot move account {account_id} out of cache: account cell has an outstanding owner"
                );
                self.accounts.insert(*account_id, rc.into());
                None
            }
        }
    }

    /// Caches the `account` in memory without updating the database.
    pub fn cache_account_owned(&mut self, account: AccountAny) {
        let account_id = account.id();
        self.index.add_venue_account(account_id);
        match self.accounts.get(&account_id) {
            Some(account_cell) => *account_cell.borrow_mut() = account,
            None => {
                self.accounts.insert(account_id, SharedCell::new(account));
            }
        }
    }

    /// Updates the `account` in the cache, taking ownership of the updated account.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the account is missing after insertion, a currency conflicts with
    /// existing state, or the backing reports a DeFi currency integrity error.
    pub fn update_account_owned(&mut self, account: AccountAny) -> anyhow::Result<()> {
        let account_id = account.id();
        // Retain an account taken out by the caller even if a referenced currency fails validation
        let currencies: Vec<Currency> = account
            .last_event()
            .map_or_default(|state| Self::state_currencies(&state).collect());
        self.cache_account_owned(account);

        for currency in currencies {
            self.add_currency(currency)?;
        }

        if let Some(database) = &mut self.database {
            let Some(account_cell) = self.accounts.get(&account_id) else {
                anyhow::bail!("Account {account_id} not found after cache update");
            };

            handle_persistence_result(
                format_args!("persist account {account_id}"),
                database.update_account(&account_cell.borrow()),
            )?;
        }

        Ok(())
    }

    /// Applies an account state event to the cached account.
    ///
    /// Mutates the cached account in place to avoid cloning the account event
    /// history on the hot path; long-running sessions accumulate many events
    /// per account, so a snapshot-clone here would be O(history) per update.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the account rejects the event, a currency conflicts with existing state,
    /// or the backing reports a DeFi currency integrity error.
    pub fn update_account_state(&mut self, event: &AccountState) -> anyhow::Result<()> {
        let Some(cell) = self.accounts.get(&event.account_id) else {
            return self.add_account(AccountAny::from_events(std::slice::from_ref(event))?);
        };

        // Keep the account current even if a referenced currency subsequently fails validation
        cell.borrow_mut().apply(event.clone())?;

        // The event carries every currency the account references after it, so the account
        // itself is not cloned on this path.
        for currency in Self::state_currencies(event) {
            self.add_currency(currency)?;
        }

        let Some(cell) = self.accounts.get(&event.account_id) else {
            anyhow::bail!("Account {} not found after apply", event.account_id);
        };

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist account {}", event.account_id),
                database.update_account(&cell.borrow()),
            )?;
        }

        Ok(())
    }

    /// Replaces the cached `order` from a non-event snapshot.
    ///
    /// Prefer [`Self::update_order`] for lifecycle state changes. Use this only for order state
    /// that is not represented by [`OrderEventAny`].
    ///
    /// A snapshot position ID change updates the link to a cached position.
    /// The prior position retains any link backed by the order's fills.
    ///
    /// Virtual HEDGING flips use the route established by fill history. Incomplete or ambiguous
    /// flip history clears the forward link.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if validating the replacement or its index ownership fails, or the backing
    /// reports a DeFi currency integrity error.
    pub fn replace_order(&mut self, order: &OrderAny) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id();
        if let Some(venue_order_id) = order.venue_order_id() {
            self.validate_venue_order_id_ownership(&client_order_id, &venue_order_id)?;
        }

        let (prior_position_id, prior_venue) = match self.orders.get(&client_order_id) {
            // Reuse the existing cell so the canonical entry stays in place rather than
            // orphaning a stale cell.
            Some(order_cell) => {
                let mut cached = order_cell.borrow_mut();
                let prior_position_id = cached.position_id();
                let prior_venue = cached.instrument_id().venue;
                *cached = order.clone();
                (prior_position_id, prior_venue)
            }
            None => {
                self.orders
                    .insert(client_order_id, SharedCell::new(order.clone()));
                (None, order.instrument_id().venue)
            }
        };

        if let Some(position_id) = order.position_id()
            && prior_position_id != Some(position_id)
            && let Some(position_id) =
                self.replacement_order_position_id(client_order_id, position_id)
            && self.positions.contains_key(&position_id)
        {
            if let Some(prior_position_id) =
                self.index.order_position.get(&client_order_id).copied()
                && prior_position_id != position_id
                && !self.positions.contains_key(&prior_position_id)
            {
                Self::remove_replaced_order_position_membership(
                    &mut self.index,
                    &self.positions,
                    client_order_id,
                    prior_position_id,
                    prior_venue,
                );
            }

            self.index_order_position(&client_order_id, Some(position_id));
        }

        self.refresh_order(order)
    }

    fn replacement_order_position_id(
        &mut self,
        client_order_id: ClientOrderId,
        snapshot_position_id: PositionId,
    ) -> Option<PositionId> {
        match self.hedging_flip_position_ids(client_order_id) {
            Ok(Some([_, position_id])) => Some(position_id),
            Ok(None) => Some(snapshot_position_id),
            Err(e) => {
                self.clear_invalid_hedging_position_link(client_order_id, &e);
                None
            }
        }
    }

    /// Updates the cached order by applying an event and refreshing derived cache state.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The order is missing.
    /// - The order rejects the event.
    /// - The order claims another order's venue order ID.
    /// - The backing reports a DeFi currency integrity error.
    pub fn update_order(&mut self, event: &OrderEventAny) -> anyhow::Result<OrderAny> {
        let event_client_order_id = event.client_order_id();
        let client_order_id = if self.order_exists(&event_client_order_id) {
            event_client_order_id
        } else if let Some(venue_order_id) = event.venue_order_id() {
            self.index
                .venue_order_ids
                .get(&venue_order_id)
                .copied()
                .ok_or(OrderError::NotFound(event_client_order_id))?
        } else {
            return Err(OrderError::NotFound(event_client_order_id).into());
        };

        let order_cell = self
            .orders
            .get(&client_order_id)
            .cloned()
            .ok_or(OrderError::NotFound(client_order_id))?;

        // Apply on a snapshot first so a fallible `apply` (e.g. invalid state
        // transition) leaves the canonical cell untouched. On success we swap the
        // post-event value back into the cell so subsequent reads see the new state.
        let mut snapshot = order_cell.borrow().clone();
        snapshot.apply(event.clone())?;

        // Preflight only reverse ownership. A same-client forward mismatch remains a logged
        // refresh inconsistency, while other refresh failures, such as a backing database error,
        // remain logged after the canonical state is committed.
        if let Some(venue_order_id) = snapshot.venue_order_id() {
            self.validate_venue_order_id_ownership(&client_order_id, &venue_order_id)?;
        }

        *order_cell.borrow_mut() = snapshot.clone();

        if matches!(event, OrderEventAny::FillVoided(_)) {
            self.reindex_order_position_after_fill_void(client_order_id);
        }

        if let Err(e) = self.refresh_order(&snapshot) {
            log::error!("Error updating order in cache: {e}");
        }

        Ok(snapshot)
    }

    /// Records runtime activation on the cached trailing stop and in backends that support it.
    ///
    /// Activation preserves lifecycle events. Ignores other order types and logs an error if the
    /// order is missing.
    pub fn store_trailing_stop_activation(
        &mut self,
        client_order_id: ClientOrderId,
        activation_price: Price,
    ) {
        let Some(mut order) = self.order_mut(&client_order_id) else {
            log::error!("Cannot store trailing stop activation: order {client_order_id} not found");
            return;
        };

        let init_id = order.init_id();
        let (price, is_activated) = match &mut *order {
            OrderAny::TrailingStopMarket(order) => {
                (&mut order.activation_price, &mut order.is_activated)
            }
            OrderAny::TrailingStopLimit(order) => {
                (&mut order.activation_price, &mut order.is_activated)
            }
            _ => return,
        };

        *price = Some(activation_price);
        *is_activated = true;
        drop(order);

        if let Some(database) = &self.database
            && let Err(e) =
                database.store_trailing_stop_activation(client_order_id, init_id, activation_price)
        {
            log::error!("Failed to persist trailing stop activation for {client_order_id}: {e:#}");
        }
    }

    fn reindex_order_position_after_fill_void(&mut self, client_order_id: ClientOrderId) {
        match self.recover_hedging_position_link(client_order_id) {
            Ok(HedgingPositionLink::ProvenRoute { current, .. }) => {
                self.index_hedging_destination(client_order_id, current);
            }
            Ok(HedgingPositionLink::NoFlip | HedgingPositionLink::RetainIndexedLink) => {}
            Err(e) => self.clear_invalid_hedging_position_link(client_order_id, &e),
        }
    }

    fn index_hedging_destination(
        &mut self,
        client_order_id: ClientOrderId,
        position_id: PositionId,
    ) {
        let position = self
            .position_ref(&position_id)
            .expect("proven position is cached");
        let venue = position.instrument_id.venue;
        let strategy_id = position.strategy_id;
        drop(position);

        if let Err(e) = self.add_position_id(&position_id, &venue, &client_order_id, &strategy_id) {
            log::error!("Failed to index virtual flip for order {client_order_id}: {e}");
        }
    }

    fn clear_invalid_hedging_position_link(
        &mut self,
        client_order_id: ClientOrderId,
        error: &anyhow::Error,
    ) {
        self.index_order_position(&client_order_id, None);
        log::error!("Cannot index virtual flip for order {client_order_id}: {error}");
    }

    fn refresh_order(&mut self, order: &OrderAny) -> anyhow::Result<()> {
        let client_order_id = order.client_order_id();

        // Claim the venue order ID before mutating any other derived state. An updated event may
        // change the current ID for the same client order, while historical reverse aliases remain.
        if let Some(venue_order_id) = order.venue_order_id() {
            let overwrite = matches!(order.last_event(), OrderEventAny::Updated(_));
            if let Err(e) = self.add_venue_order_id(&client_order_id, &venue_order_id, overwrite) {
                if e.is::<VenueOrderIdOwnershipError>() {
                    return Err(e);
                }

                log::error!("Error indexing venue order ID in cache: {e}");
            }
        }

        if order.is_active_local() {
            self.index.orders_active_local.insert(client_order_id);
        } else {
            self.index.orders_active_local.remove(&client_order_id);
        }

        // Update in-flight state
        if order.is_inflight() {
            self.index.orders_inflight.insert(client_order_id);
        } else {
            self.index.orders_inflight.remove(&client_order_id);
        }

        // Update open/closed state
        if order.is_open() {
            self.index.orders_closed.remove(&client_order_id);
            self.index.orders_open.insert(client_order_id);
        } else {
            self.index.orders_open.remove(&client_order_id);
        }

        if order.is_closed() {
            self.index.orders_pending_cancel.remove(&client_order_id);
            self.index.orders_closed.insert(client_order_id);
        }

        self.refresh_order_pending_cancel(order);

        // Update emulation index
        if order.emulation_trigger().is_some() && !order.is_closed() {
            self.index.orders_emulated.insert(client_order_id);
        } else {
            self.index.orders_emulated.remove(&client_order_id);
        }

        // Update account orders index when account_id becomes available
        if let Some(account_id) = order.account_id() {
            self.index
                .account_orders
                .entry(account_id)
                .or_default()
                .insert(client_order_id);
        }

        // Update own book
        if !self.own_books.is_empty() {
            let own_book = self.own_order_book(&order.instrument_id());
            if (own_book.is_some() && order.is_closed()) || should_handle_own_book_order(order) {
                self.update_own_order_book(order);
            }
        }

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist order {}", order.client_order_id()),
                database.update_order_from_state(order),
            )?;
            // TODO: Implement order snapshots
            // if self.snapshot_orders {
            //     database.snapshot_order_state(order)?;
            // }
        }

        Ok(())
    }

    fn refresh_order_pending_cancel(&mut self, order: &OrderAny) {
        if matches!(
            order.last_event(),
            OrderEventAny::CancelDenied(_) | OrderEventAny::CancelRejected(_)
        ) && !order.has_pending_cancel_command()
        {
            self.index
                .orders_pending_cancel
                .remove(&order.client_order_id());
        }
    }

    /// Updates the `order` as pending cancel locally.
    pub fn update_order_pending_cancel_local(&mut self, order: &OrderAny) {
        self.index
            .orders_pending_cancel
            .insert(order.client_order_id());
    }

    /// Updates a `position` already held in the cache.
    ///
    /// Reuses the existing cell so any held [`PositionRef`] handles continue to point at the
    /// canonical entry.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is not already held in the cache or the backing reports a
    /// DeFi currency integrity error.
    pub fn update_position(&mut self, position: &Position) -> anyhow::Result<()> {
        let Some(position_cell) = self.positions.get(&position.id).cloned() else {
            anyhow::bail!("Cannot update position {}: not found in cache", position.id);
        };

        if position_cell.borrow().instrument_id != position.instrument_id {
            self.index.position_pnl_bounds.clear();
        }

        *position_cell.borrow_mut() = position.clone();
        self.refresh_position_indexes(position);

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist position {}", position.id),
                database.update_position(position),
            )?;
            // TODO: Implement order snapshots
            // if self.snapshot_orders {
            //     database.snapshot_order_state(order)?;
            // }
        }

        Ok(())
    }

    /// Updates a cached position by applying an order fill in place.
    ///
    /// Returns a history-free copy of the current state. An ignored fill leaves the canonical
    /// position and its history unchanged, without updating indexes or persistence. A fill without
    /// a position ID uses `position_id`.
    ///
    /// Ordinary persistence failures are logged; backing DeFi currency integrity errors propagate.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is missing, the fill fails accounting validation, or the
    /// backing reports a DeFi currency integrity error.
    pub fn update_position_from_fill(
        &mut self,
        position_id: PositionId,
        fill: &OrderFilled,
    ) -> anyhow::Result<Position> {
        match self.update_position_from_fill_if_applied(position_id, fill)? {
            Some(position) => Ok(position),
            None => self
                .position(&position_id)
                .map(|position| position.clone_without_events())
                .ok_or_else(|| {
                    anyhow::anyhow!("Position {position_id} missing after ignored fill")
                }),
        }
    }

    /// Applies a fill, updating persistence and indexes only if the position changed.
    ///
    /// Returns a history-free copy on application or `None` for an ignored fill.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is missing, the fill fails validation, or the backing
    /// reports a DeFi currency integrity error.
    pub fn update_position_from_fill_if_applied(
        &mut self,
        position_id: PositionId,
        fill: &OrderFilled,
    ) -> anyhow::Result<Option<Position>> {
        let Some(position_cell) = self.positions.get(&position_id).cloned() else {
            anyhow::bail!("Cannot update position {position_id}: not found in cache");
        };

        let mut resolved_fill;
        let fill = if fill.position_id.is_none() {
            resolved_fill = fill.clone();
            resolved_fill.position_id = Some(position_id);
            &resolved_fill
        } else {
            fill
        };

        let position = {
            let mut position = position_cell.borrow_mut();
            if position.try_apply_with_outcome(fill)? == PositionFillOutcome::Ignored {
                return Ok(None);
            }

            position.clone_without_events()
        };

        self.refresh_position_indexes(&position);

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist position {position_id}"),
                database.update_position(&position_cell.borrow()),
            )?;
        }

        Ok(Some(position))
    }

    /// Updates a cached position by applying an adjustment in place.
    ///
    /// The canonical cached position retains its complete history. A backing integrity rejection
    /// leaves the adjustment applied. Use [`Self::revert_position_adjustment`] to undo the adjustment
    /// after that rejection or a later settlement failure.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is missing, the adjustment fails validation, or the backing
    /// reports a DeFi currency integrity error.
    pub fn update_position_from_adjustment(
        &mut self,
        position_id: PositionId,
        adjustment: PositionAdjusted,
    ) -> anyhow::Result<()> {
        let Some(position_cell) = self.positions.get(&position_id).cloned() else {
            anyhow::bail!("Cannot update position {position_id}: not found in cache");
        };

        position_cell.borrow_mut().apply_adjustment(adjustment)?;
        self.refresh_position_indexes(&position_cell.borrow());

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist position {position_id}"),
                database.update_position(&position_cell.borrow()),
            )?;
        }

        Ok(())
    }

    /// Reverts the last adjustment applied to a cached position in place.
    ///
    /// Restores the position state from `prior`, the snapshot taken before the adjustment was
    /// applied, then refreshes the position indexes and persists the restored position.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is missing, the adjustment cannot be reverted, or the backing
    /// reports a DeFi currency integrity error.
    pub fn revert_position_adjustment(&mut self, prior: &Position) -> anyhow::Result<()> {
        let Some(position_cell) = self.positions.get(&prior.id).cloned() else {
            anyhow::bail!("Cannot revert position {}: not found in cache", prior.id);
        };

        position_cell.borrow_mut().revert_last_adjustment(prior)?;
        self.refresh_position_indexes(&position_cell.borrow());

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist position {}", prior.id),
                database.update_position(&position_cell.borrow()),
            )?;
        }

        Ok(())
    }

    /// Updates a cached position by applying an authoritative instrument close in place.
    ///
    /// Returns a transient copy of the settled state without stored history. The canonical cached
    /// position retains its complete history, including the close. Ordinary persistence failures
    /// are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is missing, the close cannot be applied, or the backing
    /// reports a DeFi currency integrity error.
    /// A missing position or invalid close leaves the cache unchanged.
    pub fn update_position_from_instrument_close(
        &mut self,
        position_id: PositionId,
        close: InstrumentClose,
    ) -> anyhow::Result<Position> {
        let Some(position_cell) = self.positions.get(&position_id).cloned() else {
            anyhow::bail!("Cannot update position {position_id}: not found in cache");
        };

        let position = {
            let mut position = position_cell.borrow_mut();
            position.apply_instrument_close(close)?;
            position.clone_without_events()
        };

        self.refresh_position_indexes(&position);

        if let Some(database) = &mut self.database {
            handle_persistence_result(
                format_args!("persist instrument close for position {position_id}"),
                database.update_position(&position_cell.borrow()),
            )?;
        }

        Ok(position)
    }

    fn refresh_position_indexes(&mut self, position: &Position) {
        self.refresh_position_pnl_bound(position);
        if position.is_open() {
            self.index.positions_open.insert(position.id);
            self.index.positions_closed.remove(&position.id);
        } else {
            self.index.positions_closed.insert(position.id);
            self.index.positions_open.remove(&position.id);
        }
    }

    /// Gets the OMS type for the `position_id`.
    #[must_use]
    pub fn oms_type(&self, position_id: &PositionId) -> Option<OmsType> {
        self.index.position_oms.get(position_id).copied()
    }

    /// Resolves the automatic EXTERNAL NETTING position for an instrument and account.
    ///
    /// Reuses the account's legacy position when possible. Returns `None` when the destination
    /// is ambiguous or a conflicting position prevents use of the account-scoped ID.
    #[must_use]
    pub fn external_netting_position_id(
        &self,
        instrument_id: InstrumentId,
        account_id: AccountId,
    ) -> Option<PositionId> {
        let matches = |position: &Position| {
            self.matches_external_netting_position(position, instrument_id, account_id)
        };

        let legacy_id = legacy_external_netting_position_id(instrument_id);
        let legacy = self
            .position_ref(&legacy_id)
            .filter(|position| matches(position));
        let scoped_id = external_netting_position_id(instrument_id, account_id);
        if let Some(scoped) = self.position_ref(&scoped_id) {
            if !matches(&scoped) {
                return legacy.map(|position| position.id);
            }

            if scoped.is_open() {
                return legacy
                    .is_none_or(|position| position.is_closed())
                    .then_some(scoped_id);
            }
        }

        Some(legacy.map_or(scoped_id, |position| position.id))
    }

    fn matches_external_netting_position(
        &self,
        position: &Position,
        instrument_id: InstrumentId,
        account_id: AccountId,
    ) -> bool {
        position.account_id == account_id
            && position.instrument_id == instrument_id
            && position.strategy_id.is_external()
            && self.oms_type(&position.id) == Some(OmsType::Netting)
    }

    /// Snapshots the `order` state in the database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn snapshot_order_state(&self, order: &OrderAny) -> anyhow::Result<()> {
        let Some(database) = &self.database else {
            log::warn!(
                "Cannot snapshot order state for {} (no database configured)",
                order.client_order_id()
            );
            return Ok(());
        };

        handle_persistence_result(
            format_args!("snapshot order {}", order.client_order_id()),
            database.snapshot_order_state(order),
        )
    }

    // -- IDENTIFIER QUERIES ----------------------------------------------------------------------

    // Collects references to the index sets that constrain an order query.
    //
    // Returns:
    // - `FilterSources::Unfiltered` when no filter is provided (the caller should iterate
    //   the full bucket).
    // - `FilterSources::Empty` when a filter is provided but the index has no entry for it
    //   (the resolved set is unconditionally empty, no further work needed).
    // - `FilterSources::Sets` with borrowed references to each filter source set.
    fn collect_order_filter_sources<'a>(
        &'a self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> FilterSources<'a, ClientOrderId> {
        let mut sources: Vec<&AHashSet<ClientOrderId>> = Vec::with_capacity(4);

        if let Some(venue) = venue {
            match self.index.venue_orders.get(venue) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if let Some(instrument_id) = instrument_id {
            match self.index.instrument_orders.get(instrument_id) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if let Some(strategy_id) = strategy_id {
            match self.index.strategy_orders.get(strategy_id) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if let Some(account_id) = account_id {
            match self.index.account_orders.get(account_id) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if sources.is_empty() {
            FilterSources::Unfiltered
        } else {
            FilterSources::Sets(sources)
        }
    }

    fn collect_position_filter_sources<'a>(
        &'a self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> FilterSources<'a, PositionId> {
        let mut sources: Vec<&AHashSet<PositionId>> = Vec::with_capacity(4);

        if let Some(venue) = venue {
            match self.index.venue_positions.get(venue) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if let Some(instrument_id) = instrument_id {
            match self.index.instrument_positions.get(instrument_id) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if let Some(strategy_id) = strategy_id {
            match self.index.strategy_positions.get(strategy_id) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if let Some(account_id) = account_id {
            match self.index.account_positions.get(account_id) {
                Some(set) => sources.push(set),
                None => return FilterSources::Empty,
            }
        }

        if sources.is_empty() {
            FilterSources::Unfiltered
        } else {
            FilterSources::Sets(sources)
        }
    }

    // Materializes the `ClientOrderId`s in `bucket` matching the optional filter parameters.
    //
    // Folds the bucket into the filter sources and runs a single size-ordered intersection,
    // avoiding the legacy two-step build-filter-set + bucket-intersection that allocated and
    // rehashed twice.
    fn query_orders_in_bucket(
        &self,
        bucket: &AHashSet<ClientOrderId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        match self.collect_order_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => AHashSet::new(),
            FilterSources::Unfiltered => bucket.clone(),
            FilterSources::Sets(sources) => intersect_pair_or_many(bucket, sources),
        }
    }

    fn query_positions_in_bucket(
        &self,
        bucket: &AHashSet<PositionId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId> {
        match self.collect_position_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => AHashSet::new(),
            FilterSources::Unfiltered => bucket.clone(),
            FilterSources::Sets(sources) => intersect_pair_or_many(bucket, sources),
        }
    }

    // Returns a borrowed or owned view of the orders in `bucket` matching the optional filter
    // parameters. Avoids cloning the bucket when no filter narrows it.
    fn view_orders_in_bucket<'a>(
        &'a self,
        bucket: &'a AHashSet<ClientOrderId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'a, AHashSet<ClientOrderId>> {
        match self.collect_order_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => Cow::Owned(AHashSet::new()),
            FilterSources::Unfiltered => Cow::Borrowed(bucket),
            FilterSources::Sets(sources) => Cow::Owned(intersect_pair_or_many(bucket, sources)),
        }
    }

    fn view_positions_in_bucket<'a>(
        &'a self,
        bucket: &'a AHashSet<PositionId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'a, AHashSet<PositionId>> {
        match self.collect_position_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => Cow::Owned(AHashSet::new()),
            FilterSources::Unfiltered => Cow::Borrowed(bucket),
            FilterSources::Sets(sources) => Cow::Owned(intersect_pair_or_many(bucket, sources)),
        }
    }

    // Returns a lazy iterator yielding the [`ClientOrderId`]s in `bucket` matching the optional
    // filter parameters. Avoids any [`Vec`] or [`AHashSet`] materialization in the result path,
    // and (for multi-filter calls) drives intersection from the smallest source while looking
    // up membership in the rest.
    fn iter_orders_in_bucket<'a>(
        &'a self,
        bucket: &'a AHashSet<ClientOrderId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = ClientOrderId> + 'a> {
        match self.collect_order_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => Box::new(std::iter::empty()),
            FilterSources::Unfiltered => Box::new(bucket.iter().copied()),
            FilterSources::Sets(mut sources) => {
                sources.push(bucket);
                sources.sort_unstable_by_key(|s| s.len());
                let driver = sources[0];
                let rest: Vec<&'a AHashSet<ClientOrderId>> = sources[1..].to_vec();
                Box::new(
                    driver
                        .iter()
                        .copied()
                        .filter(move |id| rest.iter().all(|s| s.contains(id))),
                )
            }
        }
    }

    fn iter_positions_in_bucket<'a>(
        &'a self,
        bucket: &'a AHashSet<PositionId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = PositionId> + 'a> {
        match self.collect_position_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => Box::new(std::iter::empty()),
            FilterSources::Unfiltered => Box::new(bucket.iter().copied()),
            FilterSources::Sets(mut sources) => {
                sources.push(bucket);
                sources.sort_unstable_by_key(|s| s.len());
                let driver = sources[0];
                let rest: Vec<&'a AHashSet<PositionId>> = sources[1..].to_vec();
                Box::new(
                    driver
                        .iter()
                        .copied()
                        .filter(move |id| rest.iter().all(|s| s.contains(id))),
                )
            }
        }
    }

    // Counts orders in `bucket` matching the optional filter parameters.
    //
    // Drives intersection from the smallest filter source (or the bucket itself when no filter
    // is provided) and short-circuits by counting rather than collecting. With a side filter,
    // each candidate order is borrowed via its cell only long enough to inspect the side.
    fn count_orders_in_bucket(
        &self,
        bucket: &AHashSet<ClientOrderId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        match self.collect_order_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => 0,
            FilterSources::Unfiltered => side.map_or_else(
                || bucket.len(),
                |side| {
                    bucket
                        .iter()
                        .filter(|id| self.order_side_matches(id, side))
                        .count()
                },
            ),
            FilterSources::Sets(mut sources) => {
                sources.push(bucket);
                sources.sort_unstable_by_key(|s| s.len());
                let driver = sources[0];
                let rest = &sources[1..];
                driver
                    .iter()
                    .filter(|id| rest.iter().all(|s| s.contains(id)))
                    .filter(|id| side.is_none_or(|side| self.order_side_matches(id, side)))
                    .count()
            }
        }
    }

    fn count_positions_in_bucket(
        &self,
        bucket: &AHashSet<PositionId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize {
        match self.collect_position_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => 0,
            FilterSources::Unfiltered => side.map_or_else(
                || bucket.len(),
                |side| {
                    bucket
                        .iter()
                        .filter(|id| self.position_side_matches(id, side))
                        .count()
                },
            ),
            FilterSources::Sets(mut sources) => {
                sources.push(bucket);
                sources.sort_unstable_by_key(|s| s.len());
                let driver = sources[0];
                let rest = &sources[1..];
                driver
                    .iter()
                    .filter(|id| rest.iter().all(|s| s.contains(id)))
                    .filter(|id| side.is_none_or(|side| self.position_side_matches(id, side)))
                    .count()
            }
        }
    }

    // Returns whether any order in `bucket` matches the optional filter parameters.
    //
    // Mirrors `count_orders_in_bucket` but short-circuits on the first match. Useful for
    // `is_empty`-style gating in hot paths where the caller only needs to know whether at
    // least one matching order exists.
    fn any_orders_in_bucket(
        &self,
        bucket: &AHashSet<ClientOrderId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        match self.collect_order_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => false,
            FilterSources::Unfiltered => side.map_or_else(
                || !bucket.is_empty(),
                |side| bucket.iter().any(|id| self.order_side_matches(id, side)),
            ),
            FilterSources::Sets(mut sources) => {
                sources.push(bucket);
                sources.sort_unstable_by_key(|s| s.len());
                let driver = sources[0];
                let rest = &sources[1..];
                driver
                    .iter()
                    .filter(|id| rest.iter().all(|s| s.contains(id)))
                    .any(|id| side.is_none_or(|side| self.order_side_matches(id, side)))
            }
        }
    }

    fn any_positions_in_bucket(
        &self,
        bucket: &AHashSet<PositionId>,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool {
        match self.collect_position_filter_sources(venue, instrument_id, strategy_id, account_id) {
            FilterSources::Empty => false,
            FilterSources::Unfiltered => side.map_or_else(
                || !bucket.is_empty(),
                |side| bucket.iter().any(|id| self.position_side_matches(id, side)),
            ),
            FilterSources::Sets(mut sources) => {
                sources.push(bucket);
                sources.sort_unstable_by_key(|s| s.len());
                let driver = sources[0];
                let rest = &sources[1..];
                driver
                    .iter()
                    .filter(|id| rest.iter().all(|s| s.contains(id)))
                    .any(|id| side.is_none_or(|side| self.position_side_matches(id, side)))
            }
        }
    }

    fn order_side_matches(&self, client_order_id: &ClientOrderId, side: OrderSide) -> bool {
        self.orders
            .get(client_order_id)
            .is_some_and(|cell| cell.borrow().order_side() == side)
    }

    fn position_side_matches(&self, position_id: &PositionId, side: PositionSide) -> bool {
        self.positions
            .get(position_id)
            .is_some_and(|cell| cell.borrow().side == side)
    }

    /// Retrieves orders corresponding to the `client_order_ids`, optionally filtering by `side`.
    ///
    /// # Panics
    ///
    /// Panics if any `client_order_id` in the input is not found in the cache.
    fn get_orders_for_ids(
        &self,
        client_order_ids: impl IntoIterator<Item = ClientOrderId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        const UNCACHED_SORT_MAX_LEN: usize = 32;

        let mut orders = Vec::new();

        for client_order_id in client_order_ids {
            let order_cell = self
                .orders
                .get(&client_order_id)
                .unwrap_or_else(|| panic!("Order {client_order_id} not found"));
            let order = OrderRef::new(order_cell.borrow());
            if side.is_none_or(|side| side == order.order_side()) {
                orders.push(order);
            }
        }

        // Sort so callers receive a deterministic Vec across runs; the
        // underlying ID sources are AHash-backed.
        let key = |order: &OrderRef<'_>| order.client_order_id();
        if orders.len() <= UNCACHED_SORT_MAX_LEN {
            orders.sort_by_key(key);
        } else {
            orders.sort_by_cached_key(key);
        }

        orders
    }

    /// Retrieves positions corresponding to the `position_ids`, optionally filtering by `side`.
    ///
    /// Each [`PositionRef`] in the returned vector borrows its underlying cell; mutating any of
    /// those positions while the vector is alive will panic at runtime. Drop the vector before
    /// issuing writes.
    ///
    /// # Panics
    ///
    /// Panics if any `position_id` in the set is not found in the cache.
    fn get_positions_for_ids(
        &self,
        position_ids: &AHashSet<PositionId>,
        side: Option<PositionSide>,
    ) -> Vec<PositionRef<'_>> {
        const UNCACHED_SORT_MAX_LEN: usize = 32;

        let mut positions = Vec::new();

        for position_id in position_ids {
            let position_cell = self
                .positions
                .get(position_id)
                .unwrap_or_else(|| panic!("Position {position_id} not found"));
            let position = PositionRef::new(position_cell.borrow());
            if side.is_none_or(|side| side == position.side) {
                positions.push(position);
            }
        }

        // Sort so callers receive a deterministic Vec across runs; the
        // underlying position_ids set is AHash-backed.
        let key = |position: &PositionRef<'_>| position.id;
        if positions.len() <= UNCACHED_SORT_MAX_LEN {
            positions.sort_by_key(key);
        } else {
            positions.sort_by_cached_key(key);
        }

        positions
    }

    /// Returns the `ClientOrderId`s of all orders.
    #[must_use]
    pub fn client_order_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.query_orders_in_bucket(
            &self.index.orders,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `ClientOrderId`s of all open orders.
    #[must_use]
    pub fn client_order_ids_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.query_orders_in_bucket(
            &self.index.orders_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `ClientOrderId`s of all closed orders.
    #[must_use]
    pub fn client_order_ids_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.query_orders_in_bucket(
            &self.index.orders_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `ClientOrderId`s of all locally active orders.
    ///
    /// Locally active orders are in the `INITIALIZED`, `EMULATED`, or `RELEASED` state
    /// (a superset of emulated orders).
    #[must_use]
    pub fn client_order_ids_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.query_orders_in_bucket(
            &self.index.orders_active_local,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `ClientOrderId`s of all emulated orders.
    #[must_use]
    pub fn client_order_ids_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.query_orders_in_bucket(
            &self.index.orders_emulated,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `ClientOrderId`s of all in-flight orders.
    #[must_use]
    pub fn client_order_ids_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<ClientOrderId> {
        self.query_orders_in_bucket(
            &self.index.orders_inflight,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns `PositionId`s of all positions.
    #[must_use]
    pub fn position_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId> {
        self.query_positions_in_bucket(
            &self.index.positions,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `PositionId`s of all open positions.
    #[must_use]
    pub fn position_open_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId> {
        self.query_positions_in_bucket(
            &self.index.positions_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `PositionId`s of all closed positions.
    #[must_use]
    pub fn position_closed_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> AHashSet<PositionId> {
        self.query_positions_in_bucket(
            &self.index.positions_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`ClientOrderId`]s of all orders matching the optional
    /// filter parameters.
    ///
    /// The returned [`Cow`] borrows the underlying index when no filter is provided and only
    /// allocates an owned [`AHashSet`] when an intersection is required. Prefer this over
    /// [`Self::client_order_ids`] when the caller only needs to iterate or read membership.
    #[must_use]
    pub fn client_order_ids_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<ClientOrderId>> {
        self.view_orders_in_bucket(
            &self.index.orders,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`ClientOrderId`]s of all open orders.
    #[must_use]
    pub fn client_order_ids_open_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<ClientOrderId>> {
        self.view_orders_in_bucket(
            &self.index.orders_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`ClientOrderId`]s of all closed orders.
    #[must_use]
    pub fn client_order_ids_closed_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<ClientOrderId>> {
        self.view_orders_in_bucket(
            &self.index.orders_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`ClientOrderId`]s of all locally active orders.
    #[must_use]
    pub fn client_order_ids_active_local_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<ClientOrderId>> {
        self.view_orders_in_bucket(
            &self.index.orders_active_local,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`ClientOrderId`]s of all emulated orders.
    #[must_use]
    pub fn client_order_ids_emulated_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<ClientOrderId>> {
        self.view_orders_in_bucket(
            &self.index.orders_emulated,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`ClientOrderId`]s of all in-flight orders.
    #[must_use]
    pub fn client_order_ids_inflight_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<ClientOrderId>> {
        self.view_orders_in_bucket(
            &self.index.orders_inflight,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`PositionId`]s of all positions.
    #[must_use]
    pub fn position_ids_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<PositionId>> {
        self.view_positions_in_bucket(
            &self.index.positions,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`PositionId`]s of all open positions.
    #[must_use]
    pub fn position_open_ids_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<PositionId>> {
        self.view_positions_in_bucket(
            &self.index.positions_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a borrowed view over the [`PositionId`]s of all closed positions.
    #[must_use]
    pub fn position_closed_ids_view(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Cow<'_, AHashSet<PositionId>> {
        self.view_positions_in_bucket(
            &self.index.positions_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`ClientOrderId`]s of all orders matching the optional
    /// filter parameters.
    ///
    /// Avoids the [`AHashSet`] allocation performed by [`Self::client_order_ids`]. Useful when
    /// the caller iterates the result once and discards it.
    pub fn iter_client_order_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = ClientOrderId> + '_> {
        self.iter_orders_in_bucket(
            &self.index.orders,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`ClientOrderId`]s of all open orders.
    pub fn iter_client_order_ids_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = ClientOrderId> + '_> {
        self.iter_orders_in_bucket(
            &self.index.orders_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`ClientOrderId`]s of all closed orders.
    pub fn iter_client_order_ids_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = ClientOrderId> + '_> {
        self.iter_orders_in_bucket(
            &self.index.orders_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`ClientOrderId`]s of all locally active orders.
    pub fn iter_client_order_ids_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = ClientOrderId> + '_> {
        self.iter_orders_in_bucket(
            &self.index.orders_active_local,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`ClientOrderId`]s of all emulated orders.
    pub fn iter_client_order_ids_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = ClientOrderId> + '_> {
        self.iter_orders_in_bucket(
            &self.index.orders_emulated,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`ClientOrderId`]s of all in-flight orders.
    pub fn iter_client_order_ids_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = ClientOrderId> + '_> {
        self.iter_orders_in_bucket(
            &self.index.orders_inflight,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`PositionId`]s of all positions matching the filters.
    pub fn iter_position_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = PositionId> + '_> {
        self.iter_positions_in_bucket(
            &self.index.positions,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`PositionId`]s of all open positions.
    pub fn iter_position_open_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = PositionId> + '_> {
        self.iter_positions_in_bucket(
            &self.index.positions_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns a lazy iterator yielding [`PositionId`]s of all closed positions.
    pub fn iter_position_closed_ids(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Box<dyn Iterator<Item = PositionId> + '_> {
        self.iter_positions_in_bucket(
            &self.index.positions_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        )
    }

    /// Returns the `StrategyId`s of all strategies.
    #[must_use]
    pub fn strategy_ids(&self) -> AHashSet<StrategyId> {
        self.index.strategies.clone()
    }

    /// Returns the `ExecAlgorithmId`s of all execution algorithms.
    #[must_use]
    pub fn exec_algorithm_ids(&self) -> AHashSet<ExecAlgorithmId> {
        self.index.exec_algorithms.clone()
    }

    // -- ORDER QUERIES ---------------------------------------------------------------------------

    /// Gets a borrow of the order with the `client_order_id` (if found).
    ///
    /// The returned [`OrderRef`] is tied to the cache borrow's scope and panics at runtime if
    /// held across a mutation of the same order. Drop the borrow before dispatching events; if
    /// post-event state is required, perform a fresh lookup. Use [`Self::order_owned`] when an
    /// owned snapshot is needed for a boundary handover.
    #[must_use]
    pub fn order_ref(&self, client_order_id: &ClientOrderId) -> Option<OrderRef<'_>> {
        self.orders
            .get(client_order_id)
            .map(|order_cell| OrderRef::new(order_cell.borrow()))
    }

    /// Gets a borrow of the order with the `client_order_id` (if found).
    ///
    /// Prefer [`Self::order_ref`] in new native code.
    #[must_use]
    pub fn order(&self, client_order_id: &ClientOrderId) -> Option<OrderRef<'_>> {
        self.order_ref(client_order_id)
    }

    /// Gets a borrow of the order with the `client_order_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not present in the cache.
    pub fn try_order_ref(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Result<OrderRef<'_>, OrderLookupError> {
        self.orders
            .get(client_order_id)
            .map(|order_cell| OrderRef::new(order_cell.borrow()))
            .ok_or_else(|| OrderLookupError::not_found(*client_order_id))
    }

    /// Gets a borrow of the order with the `client_order_id`.
    ///
    /// Prefer [`Self::try_order_ref`] in new native code.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not present in the cache.
    pub fn try_order(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Result<OrderRef<'_>, OrderLookupError> {
        self.try_order_ref(client_order_id)
    }

    /// Gets an exclusive write borrow of the order with the `client_order_id` (if found).
    ///
    /// Requires `&mut Cache` so cache writes are reachable only by privileged crates that hold
    /// `Rc<RefCell<Cache>>` directly. Adapter-facing code receives [`CacheView`], which only
    /// exposes immutable cache borrows and therefore cannot reach this method.
    ///
    /// While the returned [`OrderRefMut`] is alive, no other read or write of the same order is
    /// permitted. Drop the borrow before dispatching events or taking any other cache borrow that
    /// may re-enter the same order.
    #[must_use]
    pub fn order_mut(&mut self, client_order_id: &ClientOrderId) -> Option<OrderRefMut<'_>> {
        self.orders
            .get(client_order_id)
            .map(|order_cell| OrderRefMut::new(order_cell.borrow_mut()))
    }

    /// Gets an owned copy of the order with the `client_order_id` (if found).
    ///
    /// Use when downstream needs an owned [`OrderAny`] that crosses a boundary (for example, an
    /// adapter `get_order` API). The copy will not reflect later cache mutations.
    #[must_use]
    pub fn order_owned(&self, client_order_id: &ClientOrderId) -> Option<OrderAny> {
        self.orders
            .get(client_order_id)
            .map(|order_cell| order_cell.borrow().clone())
    }

    /// Gets an owned snapshot of the order with the `client_order_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is not present in the cache.
    pub fn try_order_owned(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Result<OrderAny, OrderLookupError> {
        self.try_order_ref(client_order_id)
            .map(|order| order.cloned())
    }

    /// Gets cloned orders for the given `client_order_ids`, logging an error for any missing.
    #[must_use]
    pub fn orders_for_ids(
        &self,
        client_order_ids: &[ClientOrderId],
        context: &dyn Display,
    ) -> Vec<OrderAny> {
        let mut orders = Vec::with_capacity(client_order_ids.len());
        for id in client_order_ids {
            match self.orders.get(id) {
                Some(order_cell) => orders.push(order_cell.borrow().clone()),
                None => log::error!("Order {id} not found in cache for {context}"),
            }
        }

        orders
    }

    /// Gets a reference to the client order ID for the `venue_order_id` (if found).
    #[must_use]
    pub fn client_order_id(&self, venue_order_id: &VenueOrderId) -> Option<&ClientOrderId> {
        self.index.venue_order_ids.get(venue_order_id)
    }

    /// Gets a reference to the venue order ID for the `client_order_id` (if found).
    #[must_use]
    pub fn venue_order_id(&self, client_order_id: &ClientOrderId) -> Option<&VenueOrderId> {
        self.index.client_order_ids.get(client_order_id)
    }

    /// Gets a reference to the client ID indexed for then `client_order_id` (if found).
    #[must_use]
    pub fn client_id(&self, client_order_id: &ClientOrderId) -> Option<&ClientId> {
        self.index.order_client.get(client_order_id)
    }

    /// Returns borrows of all orders matching the optional filter parameters.
    ///
    /// Each [`OrderRef`] in the returned vector borrows its underlying cell; mutating any of
    /// those orders while the vector is alive will panic at runtime. Drop the vector
    /// before issuing writes.
    #[must_use]
    pub fn orders_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        if venue.is_none()
            && instrument_id.is_none()
            && strategy_id.is_none()
            && account_id.is_none()
        {
            return self.get_orders_for_ids(self.index.orders.iter().copied(), side);
        }

        let client_order_ids =
            self.iter_client_order_ids(venue, instrument_id, strategy_id, account_id);
        self.get_orders_for_ids(client_order_ids, side)
    }

    /// Returns borrows of all orders matching the optional filter parameters.
    ///
    /// Prefer [`Self::orders_refs`] in new native code.
    #[must_use]
    pub fn orders(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        self.orders_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all open orders matching the optional filter parameters.
    #[must_use]
    pub fn orders_open_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        let client_order_ids =
            self.client_order_ids_open(venue, instrument_id, strategy_id, account_id);
        self.get_orders_for_ids(client_order_ids.iter().copied(), side)
    }

    /// Returns borrows of all open orders matching the optional filter parameters.
    ///
    /// Prefer [`Self::orders_open_refs`] in new native code.
    #[must_use]
    pub fn orders_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        self.orders_open_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all closed orders matching the optional filter parameters.
    #[must_use]
    pub fn orders_closed_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        let client_order_ids =
            self.client_order_ids_closed(venue, instrument_id, strategy_id, account_id);
        self.get_orders_for_ids(client_order_ids.iter().copied(), side)
    }

    /// Returns borrows of all closed orders matching the optional filter parameters.
    ///
    /// Prefer [`Self::orders_closed_refs`] in new native code.
    #[must_use]
    pub fn orders_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        self.orders_closed_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all locally active orders matching the optional filter parameters.
    ///
    /// Locally active orders are in the `INITIALIZED`, `EMULATED`, or `RELEASED` state
    /// (a superset of emulated orders).
    #[must_use]
    pub fn orders_active_local_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        let client_order_ids =
            self.client_order_ids_active_local(venue, instrument_id, strategy_id, account_id);
        self.get_orders_for_ids(client_order_ids.iter().copied(), side)
    }

    /// Returns borrows of all locally active orders matching the optional filter parameters.
    ///
    /// Prefer [`Self::orders_active_local_refs`] in new native code.
    #[must_use]
    pub fn orders_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        self.orders_active_local_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all emulated orders matching the optional filter parameters.
    #[must_use]
    pub fn orders_emulated_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        let client_order_ids =
            self.client_order_ids_emulated(venue, instrument_id, strategy_id, account_id);
        self.get_orders_for_ids(client_order_ids.iter().copied(), side)
    }

    /// Returns borrows of all emulated orders matching the optional filter parameters.
    ///
    /// Prefer [`Self::orders_emulated_refs`] in new native code.
    #[must_use]
    pub fn orders_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        self.orders_emulated_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all in-flight orders matching the optional filter parameters.
    #[must_use]
    pub fn orders_inflight_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        let client_order_ids =
            self.client_order_ids_inflight(venue, instrument_id, strategy_id, account_id);
        self.get_orders_for_ids(client_order_ids.iter().copied(), side)
    }

    /// Returns borrows of all in-flight orders matching the optional filter parameters.
    ///
    /// Prefer [`Self::orders_inflight_refs`] in new native code.
    #[must_use]
    pub fn orders_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        self.orders_inflight_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all orders for the `position_id`.
    #[must_use]
    pub fn orders_for_position(&self, position_id: &PositionId) -> Vec<OrderRef<'_>> {
        match self.index.position_orders.get(position_id) {
            Some(client_order_ids) => {
                self.get_orders_for_ids(client_order_ids.iter().copied(), None)
            }
            None => Vec::new(),
        }
    }

    /// Records execution client handoffs until their first status transitions.
    ///
    /// Records are process-local and may refer to uncached external orders.
    pub fn mark_orders_dispatched(
        &mut self,
        client_order_ids: impl IntoIterator<Item = ClientOrderId>,
    ) {
        self.orders_dispatched.extend(client_order_ids);
    }

    /// Removes the execution dispatch record for an order.
    pub fn clear_order_dispatch(&mut self, client_order_id: &ClientOrderId) {
        self.orders_dispatched.remove(client_order_id);
    }

    /// Returns whether an order was dispatched and awaits its first status transition.
    #[must_use]
    pub fn is_order_dispatched(&self, client_order_id: &ClientOrderId) -> bool {
        self.orders_dispatched.contains(client_order_id)
    }

    /// Returns whether an order with the `client_order_id` exists.
    #[must_use]
    pub fn order_exists(&self, client_order_id: &ClientOrderId) -> bool {
        self.index.orders.contains(client_order_id)
    }

    /// Returns whether an order with the `client_order_id` is open.
    #[must_use]
    pub fn is_order_open(&self, client_order_id: &ClientOrderId) -> bool {
        self.index.orders_open.contains(client_order_id)
    }

    /// Returns whether an order with the `client_order_id` is closed.
    #[must_use]
    pub fn is_order_closed(&self, client_order_id: &ClientOrderId) -> bool {
        self.index.orders_closed.contains(client_order_id)
    }

    /// Returns whether an order with the `client_order_id` is locally active.
    ///
    /// Locally active orders are in the `INITIALIZED`, `EMULATED`, or `RELEASED` state
    /// (a superset of emulated orders).
    #[must_use]
    pub fn is_order_active_local(&self, client_order_id: &ClientOrderId) -> bool {
        self.index.orders_active_local.contains(client_order_id)
    }

    /// Returns whether an order with the `client_order_id` is emulated.
    #[must_use]
    pub fn is_order_emulated(&self, client_order_id: &ClientOrderId) -> bool {
        self.index.orders_emulated.contains(client_order_id)
    }

    /// Returns whether an order with the `client_order_id` is in-flight.
    #[must_use]
    pub fn is_order_inflight(&self, client_order_id: &ClientOrderId) -> bool {
        self.index.orders_inflight.contains(client_order_id)
    }

    /// Returns whether an order with the `client_order_id` is `PENDING_CANCEL` locally.
    #[must_use]
    pub fn is_order_pending_cancel_local(&self, client_order_id: &ClientOrderId) -> bool {
        self.index.orders_pending_cancel.contains(client_order_id)
    }

    /// Returns the count of all open orders.
    #[must_use]
    pub fn orders_open_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.count_orders_in_bucket(
            &self.index.orders_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the count of all closed orders.
    #[must_use]
    pub fn orders_closed_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.count_orders_in_bucket(
            &self.index.orders_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the count of all locally active orders.
    ///
    /// Locally active orders are in the `INITIALIZED`, `EMULATED`, or `RELEASED` state
    /// (a superset of emulated orders).
    #[must_use]
    pub fn orders_active_local_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.count_orders_in_bucket(
            &self.index.orders_active_local,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the count of all emulated orders.
    #[must_use]
    pub fn orders_emulated_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.count_orders_in_bucket(
            &self.index.orders_emulated,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the count of all in-flight orders.
    #[must_use]
    pub fn orders_inflight_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.count_orders_in_bucket(
            &self.index.orders_inflight,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the count of all orders.
    #[must_use]
    pub fn orders_total_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> usize {
        self.count_orders_in_bucket(
            &self.index.orders,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any open order matches the optional filter parameters.
    ///
    /// Short-circuits on the first match, avoiding the full intersection walk performed by
    /// [`Self::orders_open_count`]. Prefer this over `orders_open_count(...) > 0` when only
    /// existence matters.
    #[must_use]
    pub fn has_orders_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.any_orders_in_bucket(
            &self.index.orders_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any closed order matches the optional filter parameters.
    #[must_use]
    pub fn has_orders_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.any_orders_in_bucket(
            &self.index.orders_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any locally active order matches the optional filter parameters.
    ///
    /// Locally active orders are in the `INITIALIZED`, `EMULATED`, or `RELEASED` state.
    #[must_use]
    pub fn has_orders_active_local(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.any_orders_in_bucket(
            &self.index.orders_active_local,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any emulated order matches the optional filter parameters.
    #[must_use]
    pub fn has_orders_emulated(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.any_orders_in_bucket(
            &self.index.orders_emulated,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any in-flight order matches the optional filter parameters.
    #[must_use]
    pub fn has_orders_inflight(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.any_orders_in_bucket(
            &self.index.orders_inflight,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any order (in any state) matches the optional filter parameters.
    #[must_use]
    pub fn has_orders(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> bool {
        self.any_orders_in_bucket(
            &self.index.orders,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the order list for the `order_list_id`.
    #[must_use]
    pub fn order_list(&self, order_list_id: &OrderListId) -> Option<&OrderList> {
        self.order_lists.get(order_list_id)
    }

    /// Returns the order list for the `order_list_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the order list is not present in the cache.
    pub fn try_order_list(
        &self,
        order_list_id: &OrderListId,
    ) -> Result<&OrderList, OrderListLookupError> {
        self.order_lists
            .get(order_list_id)
            .ok_or_else(|| OrderListLookupError::not_found(*order_list_id))
    }

    /// Returns all order lists matching the optional filter parameters.
    #[must_use]
    pub fn order_lists(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
    ) -> Vec<&OrderList> {
        let mut order_lists = self.order_lists.values().collect::<Vec<&OrderList>>();
        if let Some(venue) = venue {
            order_lists.retain(|ol| &ol.instrument_id.venue == venue);
        }

        if let Some(instrument_id) = instrument_id {
            order_lists.retain(|ol| &ol.instrument_id == instrument_id);
        }

        if let Some(strategy_id) = strategy_id {
            order_lists.retain(|ol| &ol.strategy_id == strategy_id);
        }

        if let Some(account_id) = account_id {
            order_lists.retain(|ol| {
                ol.client_order_ids.iter().any(|client_order_id| {
                    self.orders.get(client_order_id).is_some_and(|order_cell| {
                        order_cell.borrow().account_id().as_ref() == Some(account_id)
                    })
                })
            });
        }

        order_lists
    }

    /// Returns whether an order list with the `order_list_id` exists.
    #[must_use]
    pub fn order_list_exists(&self, order_list_id: &OrderListId) -> bool {
        self.order_lists.contains_key(order_list_id)
    }

    // -- EXEC ALGORITHM QUERIES ------------------------------------------------------------------

    /// Returns references to all orders associated with the `exec_algorithm_id` matching the
    /// optional filter parameters.
    #[must_use]
    pub fn orders_for_exec_algorithm(
        &self,
        exec_algorithm_id: &ExecAlgorithmId,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<OrderSide>,
    ) -> Vec<OrderRef<'_>> {
        let Some(exec_algorithm_order_ids) =
            self.index.exec_algorithm_orders.get(exec_algorithm_id)
        else {
            return Vec::new();
        };

        let filtered = self.query_orders_in_bucket(
            exec_algorithm_order_ids,
            venue,
            instrument_id,
            strategy_id,
            account_id,
        );
        self.get_orders_for_ids(filtered.iter().copied(), side)
    }

    /// Returns references to all orders with the `exec_spawn_id`.
    #[must_use]
    pub fn orders_for_exec_spawn(&self, exec_spawn_id: &ClientOrderId) -> Vec<OrderRef<'_>> {
        match self.index.exec_spawn_orders.get(exec_spawn_id) {
            Some(ids) => self.get_orders_for_ids(ids.iter().copied(), None),
            None => Vec::new(),
        }
    }

    /// Returns the total order quantity for the `exec_spawn_id`.
    #[must_use]
    pub fn exec_spawn_total_quantity(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity> {
        self.exec_spawn_total(exec_spawn_id, active_only, Order::quantity)
    }

    /// Returns the total filled quantity for all orders with the `exec_spawn_id`.
    #[must_use]
    pub fn exec_spawn_total_filled_qty(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity> {
        self.exec_spawn_total(exec_spawn_id, active_only, Order::filled_qty)
    }

    /// Returns the total leaves quantity for all orders with the `exec_spawn_id`.
    #[must_use]
    pub fn exec_spawn_total_leaves_qty(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
    ) -> Option<Quantity> {
        self.exec_spawn_total(exec_spawn_id, active_only, Order::leaves_qty)
    }

    fn exec_spawn_total(
        &self,
        exec_spawn_id: &ClientOrderId,
        active_only: bool,
        quantity: impl Fn(&OrderAny) -> Quantity,
    ) -> Option<Quantity> {
        self.orders_for_exec_spawn(exec_spawn_id)
            .into_iter()
            .filter(|order| !active_only || !order.is_closed())
            .map(|order| quantity(&order))
            .reduce(|total, quantity| total + quantity)
    }

    // -- POSITION QUERIES ------------------------------------------------------------------------

    /// Returns a borrow of the position with the `position_id` (if found).
    #[must_use]
    pub fn position_ref(&self, position_id: &PositionId) -> Option<PositionRef<'_>> {
        self.positions
            .get(position_id)
            .map(|position_cell| PositionRef::new(position_cell.borrow()))
    }

    /// Returns a borrow of the position with the `position_id` (if found).
    ///
    /// Prefer [`Self::position_ref`] in new native code.
    #[must_use]
    pub fn position(&self, position_id: &PositionId) -> Option<PositionRef<'_>> {
        self.position_ref(position_id)
    }

    /// Returns a borrow of the position with the `position_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is not present in the cache.
    pub fn try_position_ref(
        &self,
        position_id: &PositionId,
    ) -> Result<PositionRef<'_>, PositionLookupError> {
        self.positions
            .get(position_id)
            .map(|position_cell| PositionRef::new(position_cell.borrow()))
            .ok_or_else(|| PositionLookupError::not_found(*position_id))
    }

    /// Returns a borrow of the position with the `position_id`.
    ///
    /// Prefer [`Self::try_position_ref`] in new native code.
    ///
    /// # Errors
    ///
    /// Returns an error if the position is not present in the cache.
    pub fn try_position(
        &self,
        position_id: &PositionId,
    ) -> Result<PositionRef<'_>, PositionLookupError> {
        self.try_position_ref(position_id)
    }

    /// Gets an exclusive write borrow of the position with the `position_id` (if found).
    ///
    /// Requires `&mut Cache` so cache writes are reachable only by privileged crates that hold
    /// `Rc<RefCell<Cache>>` directly. Adapter-facing code receives [`CacheView`], which only
    /// exposes immutable cache borrows and therefore cannot reach this method.
    ///
    /// While the returned [`PositionRefMut`] is alive, no other read or write of the same position
    /// is permitted. Drop the borrow before dispatching events or taking any other cache borrow
    /// that may re-enter the same position.
    #[must_use]
    pub fn position_mut(&mut self, position_id: &PositionId) -> Option<PositionRefMut<'_>> {
        let position_cell = self.positions.get(position_id)?;
        self.index.position_pnl_bounds.clear();
        Some(PositionRefMut::new(position_cell.borrow_mut()))
    }

    /// Gets an owned copy of the position with the `position_id` (if found).
    ///
    /// Use when downstream needs an owned [`Position`] that crosses a boundary. The copy will not
    /// reflect later cache mutations.
    #[must_use]
    pub fn position_owned(&self, position_id: &PositionId) -> Option<Position> {
        self.positions
            .get(position_id)
            .map(|position_cell| position_cell.borrow().clone())
    }

    /// Returns a borrow of the position for the `client_order_id` (if found).
    #[must_use]
    pub fn position_for_order_ref(
        &self,
        client_order_id: &ClientOrderId,
    ) -> Option<PositionRef<'_>> {
        self.index
            .order_position
            .get(client_order_id)
            .and_then(|position_id| self.positions.get(position_id))
            .map(|position_cell| PositionRef::new(position_cell.borrow()))
    }

    /// Returns a borrow of the position for the `client_order_id` (if found).
    ///
    /// Prefer [`Self::position_for_order_ref`] in new native code.
    #[must_use]
    pub fn position_for_order(&self, client_order_id: &ClientOrderId) -> Option<PositionRef<'_>> {
        self.position_for_order_ref(client_order_id)
    }

    /// Returns a reference to the position ID for the `client_order_id` (if found).
    #[must_use]
    pub fn position_id(&self, client_order_id: &ClientOrderId) -> Option<&PositionId> {
        self.index.order_position.get(client_order_id)
    }

    /// Returns the proven virtual HEDGING flip IDs, with the current destination second.
    ///
    /// The route comes from the original fill and its causal split fragments, independently of
    /// the order's mutable position ID. Returns `None` when no virtual split is recorded.
    ///
    /// # Errors
    ///
    /// Returns an error if split history is incomplete, conflicts, or a correction leaves both
    /// sides of a split open.
    pub fn hedging_flip_position_ids(
        &self,
        client_order_id: ClientOrderId,
    ) -> anyhow::Result<Option<[PositionId; 2]>> {
        Ok(
            match self.replay_hedging_position_link(client_order_id, None)? {
                HedgingPositionLink::ProvenRoute { previous, current } => Some([previous, current]),
                HedgingPositionLink::NoFlip | HedgingPositionLink::RetainIndexedLink => None,
            },
        )
    }

    fn recover_hedging_position_link(
        &self,
        client_order_id: ClientOrderId,
    ) -> anyhow::Result<HedgingPositionLink> {
        let indexed_position_id = self.index.order_position.get(&client_order_id).copied();
        self.replay_hedging_position_link(client_order_id, indexed_position_id)
    }

    fn replay_hedging_position_link(
        &self,
        client_order_id: ClientOrderId,
        indexed_position_id: Option<PositionId>,
    ) -> anyhow::Result<HedgingPositionLink> {
        let Some(order) = self.order_ref(&client_order_id) else {
            return Ok(HedgingPositionLink::NoFlip);
        };

        let mut flip = None;
        let mut corrected_source = None;
        let mut corrected_source_without_opening = None;
        let mut link_with_missing_source = HedgingPositionLink::NoFlip;
        let mut indexed_position_replay_valid = None;

        // Keep ordered fill checks linear in each position's replay history
        let mut replay_offsets = AHashMap::new();

        for event in order.events() {
            let OrderEventAny::Filled(fill) = event else {
                continue;
            };

            let Some(source_id) = fill.position_id.filter(PositionId::is_virtual) else {
                continue;
            };

            let source = self.position_ref(&source_id);
            if source.as_ref().is_some_and(|source| {
                self.oms_type(&source_id) != Some(OmsType::Hedging) || {
                    let offset = replay_offsets.entry(source_id).or_default();
                    Self::replay_contains_fill(&source.replay_events, fill, offset)
                }
            }) {
                continue;
            }

            let closing = source.as_ref().and_then(|source| {
                Self::hedging_closing_fragment(source, fill).map(|closing| (source, closing))
            });

            let Some((source, closing)) = closing else {
                // Recover only if the surviving replay accounts for the order's fill voids
                if source.is_none()
                    && *indexed_position_replay_valid.get_or_insert_with(|| {
                        indexed_position_id.is_some_and(|position_id| {
                            self.position_replay_supports_hedging_link(&position_id, &order)
                        })
                    })
                {
                    link_with_missing_source = HedgingPositionLink::RetainIndexedLink;
                    continue;
                }

                anyhow::ensure!(
                    !self.has_hedging_flip_opening(fill, source_id),
                    "missing virtual flip source fragment for order {client_order_id}"
                );
                continue;
            };

            let (positions, corrected_closing) = match self
                .hedging_flip_destination(fill, source, closing)?
            {
                Some((positions, corrected_closing)) => (Some(positions), corrected_closing),
                None if indexed_position_id.is_some()
                    && self.position_has_corrected_closing(source, &order, fill, closing) =>
                {
                    (None, true)
                }
                None => anyhow::bail!("missing virtual flip fragment for order {client_order_id}"),
            };

            anyhow::ensure!(
                (flip.is_none() && corrected_source_without_opening.is_none())
                    || corrected_source == Some(source_id),
                "ambiguous virtual flip history for order {client_order_id}"
            );
            flip = positions;
            corrected_source = corrected_closing.then_some(source_id);
            corrected_source_without_opening = positions.is_none().then_some(source_id);
        }

        // A recovered closing can lead into a proven later flip, or keep its own existing link
        anyhow::ensure!(
            corrected_source_without_opening.is_none()
                || corrected_source_without_opening == indexed_position_id,
            "missing virtual flip fragment for order {client_order_id}"
        );
        Ok(match flip {
            Some([previous, current]) => HedgingPositionLink::ProvenRoute { previous, current },
            None if corrected_source_without_opening.is_some() => {
                HedgingPositionLink::RetainIndexedLink
            }
            None => link_with_missing_source,
        })
    }

    fn position_replay_supports_hedging_link(
        &self,
        position_id: &PositionId,
        order: &OrderAny,
    ) -> bool {
        position_id.is_virtual()
            && self.oms_type(position_id) == Some(OmsType::Hedging)
            && self.position_ref(position_id).is_some_and(|position| {
                position
                    .replay_events
                    .iter()
                    .find_map(|event| match event {
                        PositionReplayEvent::Filled(fill)
                            if fill.client_order_id == order.client_order_id() =>
                        {
                            Some(fill)
                        }
                        _ => None,
                    })
                    .is_some_and(|first_fill| {
                        self.position_has_order_void_quantities(&position, order, first_fill)
                    })
            })
    }

    fn position_has_order_void_quantities(
        &self,
        position: &Position,
        order: &OrderAny,
        first_fill: &OrderFilled,
    ) -> bool {
        if order.voided_qty().is_zero() {
            return true;
        }

        let events = order.events();

        let void_quantities = Self::order_void_quantities(&events);

        // Only fills before the causal opening can be attributed solely to the purged source
        let fills_before_flip = first_fill.causation_id.and_then(|cause_id| {
            events
                .iter()
                .enumerate()
                .find_map(|(index, event)| match event {
                    OrderEventAny::Filled(fill)
                        if fill.event_id == cause_id && fill.trade_id == first_fill.trade_id =>
                    {
                        let source_id = fill
                            .position_id
                            .filter(|id| id.is_virtual() && !self.positions.contains_key(id))?;
                        let closing_qty = fill.last_qty.checked_sub(first_fill.last_qty)?;
                        let (_, opening) = fill
                            .split_for_position_flip(
                                closing_qty,
                                Some(position.id),
                                first_fill.event_id,
                            )
                            .ok()?;
                        (opening == *first_fill).then_some((source_id, &events[..index]))
                    }
                    _ => None,
                })
        });

        void_quantities.iter().all(|(trade_id, quantity)| {
            let expected = if fills_before_flip.is_some() && *trade_id == first_fill.trade_id {
                (*quantity).min(first_fill.last_qty)
            } else {
                *quantity
            };

            Self::position_voided_quantity(position, order.client_order_id(), *trade_id)
                == Some(expected)
                || fills_before_flip.is_some_and(|(source_id, events)| {
                    events.iter().any(|event| {
                        matches!(event, OrderEventAny::Filled(fill)
                            if fill.trade_id == *trade_id && fill.position_id == Some(source_id))
                    }) && position
                        .fill_fragments(order.client_order_id(), *trade_id)
                        .is_empty()
                })
        })
    }

    fn position_has_corrected_closing(
        &self,
        source: &Position,
        order: &OrderAny,
        fill: &OrderFilled,
        closing: &OrderFilled,
    ) -> bool {
        let events = order.events();
        let void_quantities = Self::order_void_quantities(&events);

        let Some([closing_void, _]) = void_quantities
            .get(&fill.trade_id)
            .and_then(|quantity| Self::hedging_split_void_quantities(fill, closing, *quantity))
        else {
            return false;
        };

        if closing_void.is_zero()
            || Self::position_voided_quantity(source, fill.client_order_id, fill.trade_id)
                != Some(closing_void)
        {
            return false;
        }

        void_quantities
            .into_iter()
            .filter(|(trade_id, _)| *trade_id != fill.trade_id)
            .all(|(trade_id, quantity)| {
                events
                    .iter()
                    .find_map(|event| match event {
                        OrderEventAny::Filled(fill) if fill.trade_id == trade_id => Some(fill),
                        _ => None,
                    })
                    .is_some_and(|fill| self.positions_account_for_void(source, fill, quantity))
            })
    }

    fn positions_account_for_void(
        &self,
        source: &Position,
        fill: &OrderFilled,
        quantity: Quantity,
    ) -> bool {
        let source_void =
            Self::position_voided_quantity(source, fill.client_order_id, fill.trade_id);
        if let Some(position_id) = fill.position_id.filter(|id| *id != source.id) {
            return source
                .fill_fragments(fill.client_order_id, fill.trade_id)
                .is_empty()
                && self.position_ref(&position_id).map_or_else(
                    || position_id.is_virtual(),
                    |position| {
                        Self::position_voided_quantity(
                            &position,
                            fill.client_order_id,
                            fill.trade_id,
                        ) == Some(quantity)
                            && position
                                .fill_fragments(fill.client_order_id, fill.trade_id)
                                .contains(&fill)
                    },
                );
        }

        let Some(closing) = Self::hedging_closing_fragment(source, fill) else {
            return source_void == Some(quantity);
        };

        let Some([closing_void, opening_void]) =
            Self::hedging_split_void_quantities(fill, closing, quantity)
        else {
            return false;
        };

        if source_void.map_or(!closing_void.is_zero(), |actual| actual != closing_void) {
            return false;
        }

        let positions = match self.hedging_flip_destination(fill, source, closing) {
            Ok(Some((positions, _))) => positions,
            Ok(None) => return closing_void.non_zero(),
            Err(_) => return false,
        };

        let destination_id = if positions[0] == source.id {
            positions[1]
        } else {
            positions[0]
        };

        self.position_ref(&destination_id)
            .is_some_and(|destination| {
                Self::position_voided_quantity(&destination, fill.client_order_id, fill.trade_id)
                    == Some(opening_void)
            })
    }

    fn hedging_closing_fragment<'a>(
        source: &'a Position,
        fill: &OrderFilled,
    ) -> Option<&'a OrderFilled> {
        source
            .fill_fragments(fill.client_order_id, fill.trade_id)
            .into_iter()
            .find(|fragment| {
                fragment.event_id == fill.event_id && fragment.last_qty < fill.last_qty
            })
    }

    fn hedging_split_void_quantities(
        fill: &OrderFilled,
        closing: &OrderFilled,
        quantity: Quantity,
    ) -> Option<[Quantity; 2]> {
        let (expected_closing, opening) = fill
            .split_for_position_flip(closing.last_qty, None, fill.event_id)
            .ok()?;

        if *closing != expected_closing {
            return None;
        }

        // A correction consumes the opening fragment before reaching the closing fragment
        let opening_void = quantity.min(opening.last_qty);
        let closing_void = quantity.checked_sub(opening_void)?;
        Some([closing_void, opening_void])
    }

    fn order_void_quantities(events: &[&OrderEventAny]) -> AHashMap<TradeId, Quantity> {
        events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::FillVoided(voided) => Some((voided.trade_id, voided.voided_qty)),
                _ => None,
            })
            .collect()
    }

    fn position_voided_quantity(
        position: &Position,
        client_order_id: ClientOrderId,
        trade_id: TradeId,
    ) -> Option<Quantity> {
        position
            .fill_voids
            .iter()
            .rev()
            .find(|record| {
                record.event.client_order_id == client_order_id && record.event.trade_id == trade_id
            })
            .map(|record| record.voided_qty)
    }

    fn has_hedging_flip_opening(&self, fill: &OrderFilled, source_id: PositionId) -> bool {
        self.positions_refs(
            None,
            Some(&fill.instrument_id),
            Some(&fill.strategy_id),
            Some(&fill.account_id),
            None,
        )
        .iter()
        .any(|position| {
            position.id != source_id
                && position.id.is_virtual()
                && self.oms_type(&position.id) == Some(OmsType::Hedging)
                && position.replay_events.iter().any(|event| {
                    matches!(event, PositionReplayEvent::Filled(opening)
                    if opening.causation_id == Some(fill.event_id)
                        && opening.client_order_id == fill.client_order_id
                        && opening.trade_id == fill.trade_id)
                })
        })
    }

    fn replay_contains_fill(
        events: &[PositionReplayEvent],
        fill: &OrderFilled,
        offset: &mut usize,
    ) -> bool {
        let matches_fill = |event: &PositionReplayEvent| matches!(event, PositionReplayEvent::Filled(fragment) if fragment == fill);
        if let Some(index) = events[*offset..].iter().position(matches_fill) {
            *offset += index + 1;
            return true;
        }

        // Repeated or reordered fills can still match before the cursor
        events[..*offset].iter().any(matches_fill)
    }

    fn hedging_flip_destination(
        &self,
        fill: &OrderFilled,
        source: &Position,
        closing: &OrderFilled,
    ) -> anyhow::Result<Option<([PositionId; 2], bool)>> {
        let positions = self.positions_refs(
            None,
            Some(&fill.instrument_id),
            Some(&fill.strategy_id),
            Some(&fill.account_id),
            None,
        );

        let mut openings = positions.iter().flat_map(|position| {
            position
                .replay_events
                .iter()
                .filter_map(move |event| match event {
                    PositionReplayEvent::Filled(opening)
                        if opening.causation_id == Some(fill.event_id)
                            && position.id != source.id =>
                    {
                        Some((position, opening))
                    }
                    _ => None,
                })
        });

        let Some((destination, opening)) = openings.next() else {
            return Ok(None);
        };

        anyhow::ensure!(
            openings.next().is_none(),
            "ambiguous virtual flip fragments for order {}",
            fill.client_order_id
        );
        anyhow::ensure!(
            source.instrument_id == fill.instrument_id
                && source.account_id == fill.account_id
                && source.strategy_id == fill.strategy_id
                && destination.id.is_virtual()
                && self.oms_type(&destination.id) == Some(OmsType::Hedging),
            "conflicting virtual flip positions for order {}",
            fill.client_order_id
        );
        let (expected_closing, expected_opening) =
            fill.split_for_position_flip(closing.last_qty, Some(destination.id), opening.event_id)?;
        anyhow::ensure!(
            *closing == expected_closing && *opening == expected_opening,
            "conflicting virtual flip provenance for order {}",
            fill.client_order_id
        );

        let corrected_closing = source.fill_voids.iter().any(|correction| {
            correction.event.client_order_id == fill.client_order_id
                && correction.event.trade_id == fill.trade_id
                && correction.voided_qty.non_zero()
        });

        if corrected_closing && source.is_open() {
            anyhow::ensure!(
                !destination.is_open(),
                "ambiguous corrected virtual flip for order {}",
                fill.client_order_id
            );
            return Ok(Some(([destination.id, source.id], corrected_closing)));
        }

        Ok(Some(([source.id, destination.id], corrected_closing)))
    }

    /// Returns borrows of all positions matching the optional filter parameters.
    ///
    /// Each [`PositionRef`] in the returned vector borrows its underlying cell; mutating any of
    /// those positions while the vector is alive will panic at runtime. Drop the vector before
    /// issuing writes.
    #[must_use]
    pub fn positions_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<PositionRef<'_>> {
        let position_ids = self.position_ids(venue, instrument_id, strategy_id, account_id);
        self.get_positions_for_ids(&position_ids, side)
    }

    /// Returns borrows of all positions matching the optional filter parameters.
    ///
    /// Prefer [`Self::positions_refs`] in new native code.
    #[must_use]
    pub fn positions(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<PositionRef<'_>> {
        self.positions_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all open positions matching the optional filter parameters.
    #[must_use]
    pub fn positions_open_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<PositionRef<'_>> {
        let position_ids = self.position_open_ids(venue, instrument_id, strategy_id, account_id);
        self.get_positions_for_ids(&position_ids, side)
    }

    /// Returns borrows of all open positions matching the optional filter parameters.
    ///
    /// Prefer [`Self::positions_open_refs`] in new native code.
    #[must_use]
    pub fn positions_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<PositionRef<'_>> {
        self.positions_open_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns borrows of all closed positions matching the optional filter parameters.
    #[must_use]
    pub fn positions_closed_refs(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<PositionRef<'_>> {
        let position_ids = self.position_closed_ids(venue, instrument_id, strategy_id, account_id);
        self.get_positions_for_ids(&position_ids, side)
    }

    /// Returns borrows of all closed positions matching the optional filter parameters.
    ///
    /// Prefer [`Self::positions_closed_refs`] in new native code.
    #[must_use]
    pub fn positions_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> Vec<PositionRef<'_>> {
        self.positions_closed_refs(venue, instrument_id, strategy_id, account_id, side)
    }

    /// Returns whether a position with the `position_id` exists.
    #[must_use]
    pub fn position_exists(&self, position_id: &PositionId) -> bool {
        self.index.positions.contains(position_id)
    }

    /// Returns whether a position with the `position_id` is open.
    #[must_use]
    pub fn is_position_open(&self, position_id: &PositionId) -> bool {
        self.index.positions_open.contains(position_id)
    }

    /// Returns whether a position with the `position_id` is closed.
    #[must_use]
    pub fn is_position_closed(&self, position_id: &PositionId) -> bool {
        self.index.positions_closed.contains(position_id)
    }

    /// Returns the count of all open positions.
    #[must_use]
    pub fn positions_open_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize {
        self.count_positions_in_bucket(
            &self.index.positions_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the count of all closed positions.
    #[must_use]
    pub fn positions_closed_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize {
        self.count_positions_in_bucket(
            &self.index.positions_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns the count of all positions.
    #[must_use]
    pub fn positions_total_count(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> usize {
        self.count_positions_in_bucket(
            &self.index.positions,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any open position matches the optional filter parameters.
    ///
    /// Short-circuits on the first match, avoiding the full intersection walk performed by
    /// [`Self::positions_open_count`]. Prefer this over `positions_open_count(...) > 0` when
    /// only existence matters.
    #[must_use]
    pub fn has_positions_open(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool {
        self.any_positions_in_bucket(
            &self.index.positions_open,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any closed position matches the optional filter parameters.
    #[must_use]
    pub fn has_positions_closed(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool {
        self.any_positions_in_bucket(
            &self.index.positions_closed,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    /// Returns whether any position (open or closed) matches the optional filter parameters.
    #[must_use]
    pub fn has_positions(
        &self,
        venue: Option<&Venue>,
        instrument_id: Option<&InstrumentId>,
        strategy_id: Option<&StrategyId>,
        account_id: Option<&AccountId>,
        side: Option<PositionSide>,
    ) -> bool {
        self.any_positions_in_bucket(
            &self.index.positions,
            venue,
            instrument_id,
            strategy_id,
            account_id,
            side,
        )
    }

    // -- STRATEGY QUERIES ------------------------------------------------------------------------

    /// Gets a reference to the strategy ID for the `client_order_id` (if found).
    #[must_use]
    pub fn strategy_id_for_order(&self, client_order_id: &ClientOrderId) -> Option<&StrategyId> {
        self.index.order_strategy.get(client_order_id)
    }

    /// Gets a reference to the strategy ID for the `position_id` (if found).
    #[must_use]
    pub fn strategy_id_for_position(&self, position_id: &PositionId) -> Option<&StrategyId> {
        self.index.position_strategy.get(position_id)
    }

    // -- GENERAL ---------------------------------------------------------------------------------

    /// Gets a reference to the general value for the `key` (if found).
    ///
    /// # Errors
    ///
    /// Returns an error if the `key` is invalid.
    pub fn get(&self, key: &str) -> anyhow::Result<Option<&Bytes>> {
        check_valid_string_utf8(key, stringify!(key))?;

        Ok(self.general.get(key))
    }

    /// Iterates over in-memory general cache keys in arbitrary order.
    ///
    /// Includes cache-owned keys, such as position snapshot blobs and position OMS entries.
    pub fn general_keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.general.keys().map(String::as_str)
    }

    // -- DATA QUERIES ----------------------------------------------------------------------------

    /// Returns the price for the `instrument_id` and `price_type` (if found).
    ///
    /// For `Mid`, returns `None` if no quote is cached or either price is a sentinel.
    /// For quote precision `p`, the midpoint has precision `p + 1` when exactly representable,
    /// otherwise `p`, rounded half-even if necessary. The fallback applies when the precision
    /// limit or raw range rules out `p + 1`, and when `p` is the maximum float precision (16),
    /// so a midpoint of a float-convertible quote stays float-convertible.
    #[must_use]
    pub fn price(&self, instrument_id: &InstrumentId, price_type: PriceType) -> Option<Price> {
        match price_type {
            PriceType::Bid => self.quote(instrument_id).map(|quote| quote.bid_price),
            PriceType::Ask => self.quote(instrument_id).map(|quote| quote.ask_price),
            PriceType::Mid => self.quote(instrument_id).and_then(|quote| {
                let bid = quote.bid_price;
                let ask = quote.ask_price;
                if bid.is_undefined() || bid.is_error() || ask.is_undefined() || ask.is_error() {
                    return None;
                }

                // Also rejects `ERROR_PRICE`, whose precision is 255
                let precision = bid.precision;
                check_fixed_precision(precision).ok()?;

                #[allow(
                    clippy::useless_conversion,
                    reason = "i128::from is a widening conversion when PriceRaw is i64"
                )]
                let (mut bid_raw, mut ask_raw) = (i128::from(bid.raw()), i128::from(ask.raw()));

                if precision < FIXED_PRECISION {
                    let factor = 10_i128.pow(u32::from(FIXED_PRECISION - precision));
                    bid_raw = (bid_raw / factor) * factor;
                    ask_raw = (ask_raw / factor) * factor;
                }

                let sum = bid_raw.checked_add(ask_raw)?;
                if precision < FIXED_PRECISION {
                    let raw = PriceRaw::try_from(sum / 2).ok()?;
                    return Price::from_raw_checked(raw, precision + 1).ok();
                }

                if precision != MAX_FLOAT_PRECISION
                    && let Some(price) = sum
                        .checked_mul(5)
                        .and_then(|raw| PriceRaw::try_from(raw).ok())
                        .and_then(|raw| Price::from_raw_checked(raw, precision + 1).ok())
                {
                    return Some(price);
                }

                let mut raw = sum / 2;
                if sum % 2 != 0 && raw % 2 != 0 {
                    raw += sum.signum();
                }

                let raw = PriceRaw::try_from(raw).ok()?;
                Price::from_raw_checked(raw, precision).ok()
            }),
            PriceType::Last => self.trade(instrument_id).map(|trade| trade.price),
            PriceType::Mark => self.mark_price(instrument_id).map(|mark| mark.value),
        }
    }

    /// Returns cached quotes for the `instrument_id` in reverse insertion order.
    ///
    /// Index 0 is the most recently added quote. Entries are not sorted by timestamp.
    /// Returns `None` when no quotes are cached for the instrument.
    #[must_use]
    pub fn quotes(&self, instrument_id: &InstrumentId) -> Option<Vec<QuoteTick>> {
        self.quotes
            .get(instrument_id)
            .map(|quotes| quotes.iter().copied().collect())
    }

    /// Returns cached trades for the `instrument_id` in reverse insertion order.
    ///
    /// Index 0 is the most recently added trade. Entries are not sorted by timestamp.
    /// Returns `None` when no trades are cached for the instrument.
    #[must_use]
    pub fn trades(&self, instrument_id: &InstrumentId) -> Option<Vec<TradeTick>> {
        self.trades
            .get(instrument_id)
            .map(|trades| trades.iter().copied().collect())
    }

    /// Returns cached mark price updates for the `instrument_id` in reverse insertion order.
    ///
    /// Index 0 is the most recently added update. Entries are not sorted by timestamp.
    /// Returns `None` when no mark price updates are cached for the instrument.
    #[must_use]
    pub fn mark_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<MarkPriceUpdate>> {
        self.mark_prices
            .get(instrument_id)
            .map(|mark_prices| mark_prices.iter().copied().collect())
    }

    /// Returns cached index price updates for the `instrument_id` in reverse insertion order.
    ///
    /// Index 0 is the most recently added update. Entries are not sorted by timestamp.
    /// Returns `None` when no index price updates are cached for the instrument.
    #[must_use]
    pub fn index_prices(&self, instrument_id: &InstrumentId) -> Option<Vec<IndexPriceUpdate>> {
        self.index_prices
            .get(instrument_id)
            .map(|index_prices| index_prices.iter().copied().collect())
    }

    /// Returns cached funding rate updates for the `instrument_id` in reverse insertion order.
    ///
    /// Index 0 is the most recently added update. Entries are not sorted by timestamp.
    /// Returns `None` when no funding rate updates are cached for the instrument.
    #[must_use]
    pub fn funding_rates(&self, instrument_id: &InstrumentId) -> Option<Vec<FundingRateUpdate>> {
        self.funding_rates
            .get(instrument_id)
            .map(|funding_rates| funding_rates.iter().copied().collect())
    }

    /// Returns cached instrument status updates for the `instrument_id` in reverse insertion order.
    ///
    /// Index 0 is the most recently added update. Entries are not sorted by timestamp.
    /// Returns `None` when no instrument status updates are cached for the instrument.
    #[must_use]
    pub fn instrument_statuses(
        &self,
        instrument_id: &InstrumentId,
    ) -> Option<Vec<InstrumentStatus>> {
        self.instrument_statuses
            .get(instrument_id)
            .map(|statuses| statuses.iter().copied().collect())
    }

    /// Returns cached bars for the `bar_type` in reverse chronological order by `ts_event`.
    ///
    /// Index 0 is the most recent bar. Returns `None` when no bars are cached for the bar type.
    #[must_use]
    pub fn bars(&self, bar_type: &BarType) -> Option<Vec<Bar>> {
        self.bars
            .get(bar_type)
            .map(|bars| bars.iter().copied().collect())
    }

    /// Returns custom data for the `data_type` in reverse insertion order.
    ///
    /// Entries are not sorted by timestamp. The history is empty when no data is cached.
    #[must_use]
    pub fn custom_data_history(&self, data_type: &DataType) -> Vec<CustomData> {
        self.custom_data
            .get(data_type)
            .map_or_default(|history| history.iter().cloned().collect())
    }

    /// Iterates over the data types with retained custom data in arbitrary order.
    pub fn custom_data_types(&self) -> impl ExactSizeIterator<Item = &DataType> {
        self.custom_data.keys()
    }

    /// Returns the current order book for the `instrument_id`, or `None` if absent.
    ///
    /// The cache holds the current book state, not a history of book updates.
    #[must_use]
    pub fn order_book(&self, instrument_id: &InstrumentId) -> Option<&OrderBook> {
        self.books.get(instrument_id)
    }

    /// Gets a reference to the order book for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the order book is not present in the cache.
    pub fn try_order_book(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<&OrderBook, OrderBookLookupError> {
        self.books
            .get(instrument_id)
            .ok_or_else(|| OrderBookLookupError::not_found(*instrument_id))
    }

    /// Gets a reference to the order book for the `instrument_id`.
    #[must_use]
    pub fn order_book_mut(&mut self, instrument_id: &InstrumentId) -> Option<&mut OrderBook> {
        self.books.get_mut(instrument_id)
    }

    /// Gets a reference to the own order book for the `instrument_id`.
    #[must_use]
    pub fn own_order_book(&self, instrument_id: &InstrumentId) -> Option<&OwnOrderBook> {
        self.own_books.get(instrument_id)
    }

    /// Gets a reference to the own order book for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the own order book is not present in the cache.
    pub fn try_own_order_book(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<&OwnOrderBook, OwnOrderBookLookupError> {
        self.own_books
            .get(instrument_id)
            .ok_or_else(|| OwnOrderBookLookupError::not_found(*instrument_id))
    }

    /// Gets a reference to the own order book for the `instrument_id`.
    #[must_use]
    pub fn own_order_book_mut(
        &mut self,
        instrument_id: &InstrumentId,
    ) -> Option<&mut OwnOrderBook> {
        self.own_books.get_mut(instrument_id)
    }

    /// Returns the most recently added quote for the `instrument_id`, or `None` if absent.
    #[must_use]
    #[inline]
    pub fn quote(&self, instrument_id: &InstrumentId) -> Option<&QuoteTick> {
        self.quotes
            .get(instrument_id)
            .and_then(|quotes| quotes.front())
    }

    /// Returns the quote at `index` for the `instrument_id`.
    ///
    /// Index 0 is the most recently added quote; index 1 is the previous insertion.
    /// Entries are not sorted by timestamp. Returns `None` when no quote exists at the index.
    #[must_use]
    pub fn quote_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<&QuoteTick> {
        self.quotes
            .get(instrument_id)
            .and_then(|quotes| quotes.get(index))
    }

    /// Returns the most recently added trade for the `instrument_id`, or `None` if absent.
    #[must_use]
    #[inline]
    pub fn trade(&self, instrument_id: &InstrumentId) -> Option<&TradeTick> {
        self.trades
            .get(instrument_id)
            .and_then(|trades| trades.front())
    }

    /// Returns the trade at `index` for the `instrument_id`.
    ///
    /// Index 0 is the most recently added trade; index 1 is the previous insertion.
    /// Entries are not sorted by timestamp. Returns `None` when no trade exists at the index.
    #[must_use]
    pub fn trade_at_index(&self, instrument_id: &InstrumentId, index: usize) -> Option<&TradeTick> {
        self.trades
            .get(instrument_id)
            .and_then(|trades| trades.get(index))
    }

    /// Returns the most recently added mark price update for the `instrument_id`, or `None` if absent.
    #[must_use]
    #[inline]
    pub fn mark_price(&self, instrument_id: &InstrumentId) -> Option<&MarkPriceUpdate> {
        self.mark_prices
            .get(instrument_id)
            .and_then(|mark_prices| mark_prices.front())
    }

    /// Returns the mark price update at `index` for the `instrument_id`.
    ///
    /// Index 0 is the most recently added update; index 1 is the previous insertion.
    /// Entries are not sorted by timestamp. Returns `None` when no update exists at the index.
    #[must_use]
    pub fn mark_price_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<&MarkPriceUpdate> {
        self.mark_prices
            .get(instrument_id)
            .and_then(|mark_prices| mark_prices.get(index))
    }

    /// Returns the most recently added index price update for the `instrument_id`, or `None` if absent.
    #[must_use]
    pub fn index_price(&self, instrument_id: &InstrumentId) -> Option<&IndexPriceUpdate> {
        self.index_prices
            .get(instrument_id)
            .and_then(|index_prices| index_prices.front())
    }

    /// Returns the index price update at `index` for the `instrument_id`.
    ///
    /// Index 0 is the most recently added update; index 1 is the previous insertion.
    /// Entries are not sorted by timestamp. Returns `None` when no update exists at the index.
    #[must_use]
    pub fn index_price_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<&IndexPriceUpdate> {
        self.index_prices
            .get(instrument_id)
            .and_then(|index_prices| index_prices.get(index))
    }

    /// Returns the most recently added funding rate update for the `instrument_id`, or `None` if absent.
    #[must_use]
    pub fn funding_rate(&self, instrument_id: &InstrumentId) -> Option<&FundingRateUpdate> {
        self.funding_rates
            .get(instrument_id)
            .and_then(|funding_rates| funding_rates.front())
    }

    /// Returns the funding rate update at `index` for the `instrument_id`.
    ///
    /// Index 0 is the most recently added update; index 1 is the previous insertion.
    /// Entries are not sorted by timestamp. Returns `None` when no update exists at the index.
    #[must_use]
    pub fn funding_rate_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<&FundingRateUpdate> {
        self.funding_rates
            .get(instrument_id)
            .and_then(|funding_rates| funding_rates.get(index))
    }

    /// Returns the most recently added instrument status for the `instrument_id`, or `None` if absent.
    #[must_use]
    pub fn instrument_status(&self, instrument_id: &InstrumentId) -> Option<&InstrumentStatus> {
        self.instrument_status_at_index(instrument_id, 0)
    }

    /// Returns the instrument status at `index` for the `instrument_id`.
    ///
    /// Index 0 is the most recently added status. Entries are not sorted by timestamp.
    /// Returns `None` when no status exists at the index.
    #[must_use]
    pub fn instrument_status_at_index(
        &self,
        instrument_id: &InstrumentId,
        index: usize,
    ) -> Option<&InstrumentStatus> {
        self.instrument_statuses
            .get(instrument_id)
            .and_then(|statuses| statuses.get(index))
    }

    /// Returns the close cached for `instrument_id`, if present.
    ///
    /// A later insertion replaces the cached close for the instrument; no history is kept.
    #[must_use]
    pub fn instrument_close(&self, instrument_id: &InstrumentId) -> Option<&InstrumentClose> {
        self.instrument_closes.get(instrument_id)
    }

    /// Returns the cached contract expiry close for `instrument_id`, if present.
    #[must_use]
    pub fn instrument_expiry_close(
        &self,
        instrument_id: &InstrumentId,
    ) -> Option<&InstrumentClose> {
        self.instrument_close(instrument_id)
            .filter(|close| close.close_type == InstrumentCloseType::ContractExpired)
    }

    /// Returns references to all instrument IDs with a cached close.
    #[must_use]
    pub fn instrument_close_ids(&self) -> Vec<&InstrumentId> {
        self.instrument_closes.keys().collect()
    }

    /// Returns the most recent bar by `ts_event` for the `bar_type`, or `None` if absent.
    #[must_use]
    pub fn bar(&self, bar_type: &BarType) -> Option<&Bar> {
        self.bars.get(bar_type).and_then(|bars| bars.front())
    }

    /// Returns the bar at `index` for the `bar_type`.
    ///
    /// Bars are ordered by `ts_event`, newest first. Index 0 is the most recent bar;
    /// index 1 is the previous bar. Returns `None` when no bar exists at the index.
    #[must_use]
    pub fn bar_at_index(&self, bar_type: &BarType, index: usize) -> Option<&Bar> {
        self.bars.get(bar_type).and_then(|bars| bars.get(index))
    }

    /// Returns the most recently added custom data for the `data_type`, or `None` if absent.
    #[must_use]
    pub fn custom_data(&self, data_type: &DataType) -> Option<&CustomData> {
        self.custom_data_at_index(data_type, 0)
    }

    /// Returns custom data at `index` for the `data_type`.
    ///
    /// Index 0 is the most recently added item. Entries are not sorted by timestamp.
    /// Returns `None` when no item exists at the index.
    #[must_use]
    pub fn custom_data_at_index(&self, data_type: &DataType, index: usize) -> Option<&CustomData> {
        self.custom_data
            .get(data_type)
            .and_then(|history| history.get(index))
    }

    /// Gets the order book update count for the `instrument_id`.
    #[must_use]
    pub fn book_update_count(&self, instrument_id: &InstrumentId) -> usize {
        self.books
            .get(instrument_id)
            .map_or(0, |book| book.update_count) as usize
    }

    /// Gets the quote tick count for the `instrument_id`.
    #[must_use]
    pub fn quote_count(&self, instrument_id: &InstrumentId) -> usize {
        self.quotes
            .get(instrument_id)
            .map_or(0, BoundedVecDeque::len)
    }

    /// Gets the trade tick count for the `instrument_id`.
    #[must_use]
    pub fn trade_count(&self, instrument_id: &InstrumentId) -> usize {
        self.trades
            .get(instrument_id)
            .map_or(0, BoundedVecDeque::len)
    }

    /// Gets the mark price update count for the `instrument_id`.
    #[must_use]
    pub fn mark_price_count(&self, instrument_id: &InstrumentId) -> usize {
        self.mark_prices
            .get(instrument_id)
            .map_or(0, BoundedVecDeque::len)
    }

    /// Gets the index price update count for the `instrument_id`.
    #[must_use]
    pub fn index_price_count(&self, instrument_id: &InstrumentId) -> usize {
        self.index_prices
            .get(instrument_id)
            .map_or(0, BoundedVecDeque::len)
    }

    /// Gets the funding rate update count for the `instrument_id`.
    #[must_use]
    pub fn funding_rate_count(&self, instrument_id: &InstrumentId) -> usize {
        self.funding_rates
            .get(instrument_id)
            .map_or(0, BoundedVecDeque::len)
    }

    /// Gets the instrument status update count for the `instrument_id`.
    #[must_use]
    pub fn instrument_status_count(&self, instrument_id: &InstrumentId) -> usize {
        self.instrument_statuses
            .get(instrument_id)
            .map_or(0, BoundedVecDeque::len)
    }

    /// Gets the bar count for the `instrument_id`.
    #[must_use]
    pub fn bar_count(&self, bar_type: &BarType) -> usize {
        self.bars.get(bar_type).map_or(0, BoundedVecDeque::len)
    }

    /// Returns the number of retained custom data records for `data_type`.
    #[must_use]
    pub fn custom_data_count(&self, data_type: &DataType) -> usize {
        self.custom_data
            .get(data_type)
            .map_or(0, BoundedVecDeque::len)
    }

    /// Returns whether the cache contains an order book for the `instrument_id`.
    #[must_use]
    pub fn has_order_book(&self, instrument_id: &InstrumentId) -> bool {
        self.books.contains_key(instrument_id)
    }

    /// Returns whether the cache contains quotes for the `instrument_id`.
    #[must_use]
    pub fn has_quotes(&self, instrument_id: &InstrumentId) -> bool {
        self.quote_count(instrument_id) > 0
    }

    /// Returns whether the cache contains trades for the `instrument_id`.
    #[must_use]
    pub fn has_trades(&self, instrument_id: &InstrumentId) -> bool {
        self.trade_count(instrument_id) > 0
    }

    /// Returns whether the cache contains mark price updates for the `instrument_id`.
    #[must_use]
    pub fn has_mark_prices(&self, instrument_id: &InstrumentId) -> bool {
        self.mark_price_count(instrument_id) > 0
    }

    /// Returns whether the cache contains index price updates for the `instrument_id`.
    #[must_use]
    pub fn has_index_prices(&self, instrument_id: &InstrumentId) -> bool {
        self.index_price_count(instrument_id) > 0
    }

    /// Returns whether the cache contains funding rate updates for the `instrument_id`.
    #[must_use]
    pub fn has_funding_rates(&self, instrument_id: &InstrumentId) -> bool {
        self.funding_rate_count(instrument_id) > 0
    }

    /// Returns whether the cache contains instrument status updates for the `instrument_id`.
    #[must_use]
    pub fn has_instrument_statuses(&self, instrument_id: &InstrumentId) -> bool {
        self.instrument_status_count(instrument_id) > 0
    }

    /// Returns whether the cache contains a close for the `instrument_id`.
    #[must_use]
    pub fn has_instrument_close(&self, instrument_id: &InstrumentId) -> bool {
        self.instrument_closes.contains_key(instrument_id)
    }

    /// Returns whether the cache contains bars for the `bar_type`.
    #[must_use]
    pub fn has_bars(&self, bar_type: &BarType) -> bool {
        self.bar_count(bar_type) > 0
    }

    #[must_use]
    pub fn get_xrate(
        &self,
        venue: Venue,
        from_currency: Currency,
        to_currency: Currency,
        price_type: PriceType,
    ) -> Option<Decimal> {
        match self.try_get_xrate(venue, from_currency, to_currency, price_type) {
            Ok(rate) => rate,
            Err(e) => {
                log::error!("Failed to calculate xrate: {e}");
                None
            }
        }
    }

    /// Tries to calculate the exchange rate without logging calculation errors.
    ///
    /// If preferred quotes cannot form a rate, tries alternate quote selections by replacement
    /// count, then source preference. This can take exponential time in the number of alternates.
    ///
    /// # Errors
    ///
    /// Returns an error if the cached quotes cannot form a valid exchange rate calculation.
    pub fn try_get_xrate(
        &self,
        venue: Venue,
        from_currency: Currency,
        to_currency: Currency,
        price_type: PriceType,
    ) -> anyhow::Result<Option<Decimal>> {
        if from_currency == to_currency {
            // When the source and target currencies are identical,
            // no conversion is needed; return an exchange rate of one.
            return Ok(Some(Decimal::ONE));
        }

        let (bid_quote, ask_quote, alternates) = self.build_quote_table(&venue);
        if alternates.is_empty() {
            get_exchange_rate(
                from_currency.code,
                to_currency.code,
                price_type,
                bid_quote,
                ask_quote,
            )
        } else {
            get_exchange_rate_with_alternates(
                from_currency.code,
                to_currency.code,
                price_type,
                &bid_quote,
                &ask_quote,
                &alternates,
            )
        }
    }

    fn build_quote_table(&self, venue: &Venue) -> QuoteTable {
        let mut bid_quotes = AHashMap::new();
        let mut ask_quotes = AHashMap::new();
        let mut quote_sources = AHashMap::new();
        let mut alternates = Vec::new();
        let mut bar_quotes = None;
        let mut pair_buffer = String::new();

        for (instrument_id, instrument) in &self.instruments {
            if instrument_id.venue != *venue {
                continue;
            }

            let Some(base_currency) = instrument.base_currency() else {
                continue;
            };

            let (bid_price, ask_price) = if let Some(ticks) = self.quotes.get(instrument_id) {
                if let Some(tick) = ticks.front() {
                    (tick.bid_price, tick.ask_price)
                } else {
                    continue; // Empty ticks vector
                }
            } else {
                let quotes = bar_quotes.get_or_insert_with(|| self.build_bar_quote_table(venue));

                match (
                    quotes.get(&(*instrument_id, PriceType::Bid)),
                    quotes.get(&(*instrument_id, PriceType::Ask)),
                ) {
                    (Some((_, bid_bar)), Some((_, ask_bar))) => (bid_bar.close, ask_bar.close),
                    _ => continue,
                }
            };

            let base = base_currency.code.as_str();
            let quote = instrument.quote_currency().code.as_str();
            pair_buffer.clear();
            pair_buffer.reserve(base.len() + 1 + quote.len());
            pair_buffer.push_str(base);
            pair_buffer.push('/');
            pair_buffer.push_str(quote);
            let pair = Ustr::from(pair_buffer.as_str());

            let preference = (
                bid_price.is_positive() && ask_price.is_positive(),
                instrument.instrument_class() == InstrumentClass::Spot,
                Reverse(*instrument_id),
            );

            if quote_sources
                .get(&pair)
                .is_some_and(|current| current >= &preference)
            {
                alternates.push((
                    preference,
                    pair,
                    bid_price.as_decimal(),
                    ask_price.as_decimal(),
                ));
                continue;
            }

            let previous = quote_sources.insert(pair, preference);
            if let (Some(preference), Some(bid), Some(ask)) = (
                previous,
                bid_quotes.insert(pair, bid_price.as_decimal()),
                ask_quotes.insert(pair, ask_price.as_decimal()),
            ) {
                alternates.push((preference, pair, bid, ask));
            }
        }

        alternates.sort_unstable_by_key(|entry| Reverse(entry.0));
        let alternates = alternates
            .into_iter()
            .map(|(_, pair, bid, ask)| (pair, bid, ask))
            .collect();

        (bid_quotes, ask_quotes, alternates)
    }

    fn build_bar_quote_table(
        &self,
        venue: &Venue,
    ) -> AHashMap<(InstrumentId, PriceType), (&BarType, &Bar)> {
        let mut quotes: AHashMap<_, (&BarType, &Bar)> = AHashMap::new();

        for (bar_type, bars) in &self.bars {
            let instrument_id = bar_type.instrument_id();
            let price_type = bar_type.spec().price_type;

            if instrument_id.venue != *venue
                || !matches!(price_type, PriceType::Bid | PriceType::Ask)
            {
                continue;
            }

            let Some(bar) = bars.front() else {
                continue;
            };

            // Select the newest front bar per side, breaking timestamp ties by bar type
            quotes
                .entry((instrument_id, price_type))
                .and_modify(|current| {
                    if (current.1.ts_init, current.0) < (bar.ts_init, bar_type) {
                        *current = (bar_type, bar);
                    }
                })
                .or_insert((bar_type, bar));
        }

        quotes
    }

    /// Returns the mark exchange rate for the given currency pair, or `None` if not set.
    #[must_use]
    pub fn get_mark_xrate(&self, from_currency: Currency, to_currency: Currency) -> Option<f64> {
        self.mark_xrates.get(&(from_currency, to_currency)).copied()
    }

    /// Iterates over stored mark exchange rates as `(from, to, rate)` in arbitrary order.
    ///
    /// Each stored direction has its own entry. Either direction can be cleared independently.
    pub fn mark_xrates(&self) -> impl ExactSizeIterator<Item = (Currency, Currency, f64)> + '_ {
        self.mark_xrates
            .iter()
            .map(|(&(from, to), &rate)| (from, to, rate))
    }

    /// Sets the mark exchange rate for the given currency pair and automatically sets the inverse rate.
    ///
    /// # Panics
    ///
    /// Panics if `xrate` is not positive.
    pub fn set_mark_xrate(&mut self, from_currency: Currency, to_currency: Currency, xrate: f64) {
        assert!(xrate > 0.0, "xrate was zero");
        self.mark_xrates.insert((from_currency, to_currency), xrate);
        self.mark_xrates
            .insert((to_currency, from_currency), 1.0 / xrate);
    }

    /// Clears the mark exchange rate for the given currency pair direction.
    ///
    /// Removes only the `(from_currency, to_currency)` entry; the inverse rate written
    /// by [`Self::set_mark_xrate`] is retained until cleared separately or
    /// [`Self::clear_mark_xrates`] is called.
    pub fn clear_mark_xrate(&mut self, from_currency: Currency, to_currency: Currency) {
        let _ = self.mark_xrates.remove(&(from_currency, to_currency));
    }

    /// Clears all mark exchange rates.
    pub fn clear_mark_xrates(&mut self) {
        self.mark_xrates.clear();
    }

    /// Returns a reference to the currency for the `code` (if found).
    #[must_use]
    pub fn currency(&self, code: &Ustr) -> Option<&Currency> {
        self.currencies.get(code)
    }

    /// Returns a reference to the currency for the `code`.
    ///
    /// # Errors
    ///
    /// Returns an error if the currency is not present in the cache.
    pub fn try_currency(&self, code: &Ustr) -> Result<&Currency, CurrencyLookupError> {
        self.currencies
            .get(code)
            .ok_or_else(|| CurrencyLookupError::not_found(*code))
    }

    /// Iterates over currency definitions held in the cache in arbitrary order.
    pub fn currencies(&self) -> impl ExactSizeIterator<Item = &Currency> {
        self.currencies.values()
    }

    // -- INSTRUMENT QUERIES ----------------------------------------------------------------------

    /// Returns a reference to the instrument for the `instrument_id` (if found).
    #[must_use]
    pub fn instrument(&self, instrument_id: &InstrumentId) -> Option<&InstrumentAny> {
        self.instruments.get(instrument_id)
    }

    /// Returns a reference to the instrument for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not present in the cache.
    pub fn try_instrument(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<&InstrumentAny, InstrumentLookupError> {
        self.instruments
            .get(instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(*instrument_id))
    }

    /// Returns references to all instrument IDs for the `venue`.
    #[must_use]
    pub fn instrument_ids(&self, venue: Option<&Venue>) -> Vec<&InstrumentId> {
        match venue {
            Some(v) => self.instruments.keys().filter(|i| &i.venue == v).collect(),
            None => self.instruments.keys().collect(),
        }
    }

    /// Returns references to all instruments for the `venue`.
    #[must_use]
    pub fn instruments(&self, venue: &Venue, underlying: Option<&Ustr>) -> Vec<&InstrumentAny> {
        self.instruments
            .values()
            .filter(|i| &i.id().venue == venue)
            .filter(|i| underlying.is_none_or(|u| i.underlying() == Some(*u)))
            .collect()
    }

    /// Returns references to all instruments for the `venue` whose underlying
    /// equals `root` and whose [`InstrumentClass`] equals `class`.
    ///
    /// Use when expanding a parent-symbol subscription: filtering by class as
    /// well as root prevents leaves of a different class (e.g. options when
    /// the user asked for futures, or vice versa) from being pulled in.
    #[must_use]
    pub fn instruments_by_parent(
        &self,
        venue: &Venue,
        root: &Ustr,
        class: InstrumentClass,
    ) -> Vec<&InstrumentAny> {
        self.instruments
            .values()
            .filter(|i| &i.id().venue == venue)
            .filter(|i| i.underlying() == Some(*root))
            .filter(|i| i.instrument_class() == class)
            .collect()
    }

    /// Returns instrument IDs for cached order books, own order books, ticks, bars,
    /// mark and index prices, funding rates, statuses, closes, and Greeks.
    ///
    /// Includes IDs without an instrument definition. Custom data is keyed separately by
    /// [`DataType`] and is discoverable through [`Self::custom_data_types`].
    #[must_use]
    pub fn market_data_instrument_ids(&self) -> AHashSet<InstrumentId> {
        self.books
            .keys()
            .chain(self.own_books.keys())
            .chain(self.quotes.keys())
            .chain(self.trades.keys())
            .chain(self.mark_prices.keys())
            .chain(self.index_prices.keys())
            .chain(self.funding_rates.keys())
            .chain(self.instrument_statuses.keys())
            .chain(self.instrument_closes.keys())
            .chain(self.greeks.keys())
            .chain(self.option_greeks.keys())
            .copied()
            .chain(self.bars.keys().map(BarType::instrument_id))
            .collect()
    }

    /// Returns references to all bar types contained in the cache.
    #[must_use]
    pub fn bar_types(
        &self,
        instrument_id: Option<&InstrumentId>,
        price_type: Option<&PriceType>,
        aggregation_source: AggregationSource,
    ) -> Vec<&BarType> {
        let mut bar_types = self
            .bars
            .keys()
            .filter(|bar_type| bar_type.aggregation_source() == aggregation_source)
            .collect::<Vec<&BarType>>();

        if let Some(instrument_id) = instrument_id {
            bar_types.retain(|bar_type| bar_type.instrument_id() == *instrument_id);
        }

        if let Some(price_type) = price_type {
            bar_types.retain(|bar_type| &bar_type.spec().price_type == price_type);
        }

        bar_types
    }

    // -- SYNTHETIC QUERIES -----------------------------------------------------------------------

    /// Returns a reference to the synthetic instrument for the `instrument_id` (if found).
    #[must_use]
    pub fn synthetic(&self, instrument_id: &InstrumentId) -> Option<&SyntheticInstrument> {
        self.synthetics.get(instrument_id)
    }

    /// Returns a reference to the synthetic instrument for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the synthetic instrument is not present in the cache.
    pub fn try_synthetic(
        &self,
        instrument_id: &InstrumentId,
    ) -> Result<&SyntheticInstrument, SyntheticInstrumentLookupError> {
        self.synthetics
            .get(instrument_id)
            .ok_or_else(|| SyntheticInstrumentLookupError::not_found(*instrument_id))
    }

    /// Returns references to instrument IDs for all synthetic instruments contained in the cache.
    #[must_use]
    pub fn synthetic_ids(&self) -> Vec<&InstrumentId> {
        self.synthetics.keys().collect()
    }

    /// Returns references to all synthetic instruments contained in the cache.
    #[must_use]
    pub fn synthetics(&self) -> Vec<&SyntheticInstrument> {
        self.synthetics.values().collect()
    }

    // -- ACCOUNT QUERIES -----------------------------------------------------------------------

    /// Returns a borrow of the account for the `account_id` (if found).
    #[must_use]
    pub fn account_ref(&self, account_id: &AccountId) -> Option<AccountRef<'_>> {
        self.accounts
            .get(account_id)
            .map(|account_cell| AccountRef::new(account_cell.borrow()))
    }

    /// Returns a borrow of the account for the `account_id` (if found).
    ///
    /// Prefer [`Self::account_ref`] in new native code.
    #[must_use]
    pub fn account(&self, account_id: &AccountId) -> Option<AccountRef<'_>> {
        self.account_ref(account_id)
    }

    /// Returns a borrow of the account for the `account_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the account is not present in the cache.
    pub fn try_account_ref(
        &self,
        account_id: &AccountId,
    ) -> Result<AccountRef<'_>, AccountLookupError> {
        self.accounts
            .get(account_id)
            .map(|account_cell| AccountRef::new(account_cell.borrow()))
            .ok_or_else(|| AccountLookupError::not_found(*account_id))
    }

    /// Returns a borrow of the account for the `account_id`.
    ///
    /// Prefer [`Self::try_account_ref`] in new native code.
    ///
    /// # Errors
    ///
    /// Returns an error if the account is not present in the cache.
    pub fn try_account(
        &self,
        account_id: &AccountId,
    ) -> Result<AccountRef<'_>, AccountLookupError> {
        self.try_account_ref(account_id)
    }

    /// Gets an exclusive write borrow of the account with the `account_id` (if found).
    ///
    /// Requires `&mut Cache` so cache writes are reachable only by privileged crates that hold
    /// `Rc<RefCell<Cache>>` directly. Adapter-facing code receives [`CacheView`], which only
    /// exposes immutable cache borrows and therefore cannot reach this method.
    ///
    /// While the returned [`AccountRefMut`] is alive, no other read or write of the same account
    /// is permitted. Drop the borrow before dispatching events or taking any other cache borrow
    /// that may re-enter the same account.
    #[must_use]
    pub fn account_mut(&mut self, account_id: &AccountId) -> Option<AccountRefMut<'_>> {
        self.accounts
            .get(account_id)
            .map(|account_cell| AccountRefMut::new(account_cell.borrow_mut()))
    }

    /// Gets an owned snapshot of the account with the `account_id` when present and not mutably
    /// borrowed.
    ///
    /// Use when downstream needs an owned [`AccountAny`] that crosses a boundary. The snapshot
    /// will not reflect later cache mutations.
    #[must_use]
    pub fn account_owned(&self, account_id: &AccountId) -> Option<AccountAny> {
        self.accounts.get(account_id).and_then(|account_cell| {
            account_cell
                .try_borrow()
                .ok()
                .map(|account| account.clone())
        })
    }

    /// Returns a borrow of the account for the `venue` (if found).
    ///
    /// Returns `None` when more than one account is issued under the `venue`; look those
    /// accounts up by account ID instead.
    #[must_use]
    pub fn account_for_venue(&self, venue: &Venue) -> Option<AccountRef<'_>> {
        self.account_id(venue)
            .and_then(|account_id| self.accounts.get(account_id))
            .map(|account_cell| AccountRef::new(account_cell.borrow()))
    }

    /// Returns an owned snapshot of the account for the `venue` (if found).
    ///
    /// Use when downstream needs an owned [`AccountAny`] that crosses a boundary. The snapshot
    /// will not reflect later cache mutations. Returns `None` when more than one account is
    /// issued under the `venue`.
    #[must_use]
    pub fn account_for_venue_owned(&self, venue: &Venue) -> Option<AccountAny> {
        self.account_id(venue)
            .and_then(|account_id| self.accounts.get(account_id))
            .map(|account_cell| account_cell.borrow().clone())
    }

    /// Returns a reference to the account ID for the `venue` (if found).
    ///
    /// Returns `None` when more than one account is issued under the `venue`.
    #[must_use]
    pub fn account_id(&self, venue: &Venue) -> Option<&AccountId> {
        let mut account_ids = self.index.venue_accounts.get(venue)?.iter();
        let account_id = account_ids.next()?;
        account_ids.next().is_none().then_some(account_id)
    }

    /// Returns borrows of all accounts for the `account_id`.
    ///
    /// Each [`AccountRef`] in the returned vector borrows its underlying cell; mutating any of
    /// those accounts while the vector is alive will panic at runtime. Drop the vector before
    /// issuing writes.
    #[must_use]
    pub fn accounts(&self, account_id: &AccountId) -> Vec<AccountRef<'_>> {
        self.accounts
            .values()
            .filter(|account_cell| &account_cell.borrow().id() == account_id)
            .map(|account_cell| AccountRef::new(account_cell.borrow()))
            .collect()
    }

    /// Returns owned copies of every account in the cache.
    #[must_use]
    pub fn accounts_all_owned(&self) -> Vec<AccountAny> {
        self.accounts_all_refs()
            .map(|account| account.cloned())
            .collect()
    }

    /// Iterates over the cached accounts. Drop each borrow before mutating its account.
    pub fn accounts_all_refs(&self) -> impl Iterator<Item = AccountRef<'_>> {
        self.accounts
            .values()
            .map(|account_cell| AccountRef::new(account_cell.borrow()))
    }

    /// Updates the own order book with an order.
    ///
    /// This method adds, updates, or removes an order from the own order book
    /// based on the order's current state.
    ///
    /// Orders without prices (MARKET, etc.) are skipped as they cannot be
    /// represented in own books.
    pub fn update_own_order_book(&mut self, order: &OrderAny) {
        if !order.has_price() {
            return;
        }

        let instrument_id = order.instrument_id();
        if !self.own_books.contains_key(&instrument_id) {
            if order.is_closed() {
                return;
            }

            self.own_books
                .insert(instrument_id, OwnOrderBook::new(instrument_id));
        }

        let Some(own_book) = self.own_books.get_mut(&instrument_id) else {
            return;
        };

        let own_book_order = order.to_own_book_order();
        if order.is_closed() {
            if let Err(e) = own_book.delete(own_book_order) {
                log::debug!(
                    "Failed to delete order {} from own book: {e}",
                    order.client_order_id(),
                );
            } else {
                log::debug!("Deleted order {} from own book", order.client_order_id());
            }
        } else {
            // Add or update the order in the own book
            if let Err(e) = own_book.update(own_book_order) {
                log::debug!(
                    "Failed to update order {} in own book: {e}; inserting instead",
                    order.client_order_id(),
                );
                own_book.add(own_book_order);
            }

            log::debug!("Updated order {} in own book", order.client_order_id());
        }
    }

    /// Force removal of an order from own order books and clean up all indexes.
    ///
    /// This method is used when order event application fails and we need to ensure
    /// terminal orders are properly cleaned up from own books and all relevant indexes.
    /// Replicates the index cleanup that `update_order` performs for closed orders.
    pub fn force_remove_from_own_order_book(&mut self, client_order_id: &ClientOrderId) {
        let Some(order_cell) = self.orders.get(client_order_id) else {
            return;
        };

        let order = order_cell.borrow();
        let instrument_id = order.instrument_id();
        let own_book_order = if order.has_price() {
            Some(order.to_own_book_order())
        } else {
            None
        };

        drop(order);

        self.index.orders_open.remove(client_order_id);
        self.index.orders_pending_cancel.remove(client_order_id);
        self.index.orders_inflight.remove(client_order_id);
        self.index.orders_emulated.remove(client_order_id);
        self.index.orders_active_local.remove(client_order_id);

        if let Some(own_book) = self.own_books.get_mut(&instrument_id)
            && let Some(own_book_order) = own_book_order
        {
            if let Err(e) = own_book.delete(own_book_order) {
                log::debug!("Could not force delete {client_order_id} from own book: {e}");
            } else {
                log::debug!("Force deleted {client_order_id} from own book");
            }
        }

        self.index.orders_closed.insert(*client_order_id);
    }

    /// Audit all own order books against active order indexes.
    ///
    /// Ensures orders absent from the open, inflight, and active-local indexes are removed from
    /// own order books.
    pub fn audit_own_order_books(&mut self) {
        log::debug!("Starting own books audit");
        let start = std::time::Instant::now();

        let valid_order_ids: AHashSet<ClientOrderId> = self
            .index
            .orders_open
            .iter()
            .chain(&self.index.orders_inflight)
            .chain(&self.index.orders_active_local)
            .copied()
            .collect();

        for own_book in self.own_books.values_mut() {
            own_book.audit_open_orders(&valid_order_ids);
        }

        log::debug!("Completed own books audit in {:?}", start.elapsed());
    }
}

enum OrderPurgeCleanup {
    None,
    SweepIndexes { removed_order: bool },
}

enum PositionPurgeCleanup {
    None,
    RemoveOrderLinks,
}

enum HedgingPositionLink {
    NoFlip,
    ProvenRoute {
        previous: PositionId,
        current: PositionId,
    },
    RetainIndexedLink,
}

type QuoteTable = (
    AHashMap<Ustr, Decimal>,
    AHashMap<Ustr, Decimal>,
    Vec<(Ustr, Decimal, Decimal)>,
);

const INTEGRITY_FAILURE: &str = "Integrity failure";

#[cfg_attr(
    not(feature = "defi"),
    expect(
        clippy::unnecessary_wraps,
        reason = "only DeFi integrity rejections propagate"
    )
)]
fn handle_persistence_result(
    operation: impl Display,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    if let Err(e) = result {
        #[cfg(feature = "defi")]
        if e.is::<IntegrityError>() {
            return Err(e);
        }

        log::error!("Failed to {operation}: {e:#}");
    }

    Ok(())
}

fn position_oms_key(position_id: PositionId) -> String {
    format!("{POSITION_OMS_KEY_PREFIX}{position_id}")
}

fn resolve_position_oms(position: &Position, oms_type: OmsType) -> OmsType {
    if oms_type == OmsType::Unspecified
        && (position.id.as_str() == format!("{}-{}", position.instrument_id, position.strategy_id)
            || position.strategy_id.is_external()
                && position.id
                    == external_netting_position_id(position.instrument_id, position.account_id))
    {
        OmsType::Netting
    } else {
        oms_type
    }
}

fn legacy_external_netting_position_id(instrument_id: InstrumentId) -> PositionId {
    PositionId::new(format!("{instrument_id}-EXTERNAL"))
}

/// Returns the account-scoped position ID for automatic EXTERNAL NETTING.
///
/// Uses `<account_id>:<instrument_id>-EXTERNAL` with reserved characters escaped.
#[must_use]
pub fn external_netting_position_id(
    instrument_id: InstrumentId,
    account_id: AccountId,
) -> PositionId {
    let suffix = "-EXTERNAL";
    let account = account_id.as_str();
    let symbol = instrument_id.symbol.as_str();
    let venue = instrument_id.venue.as_str();
    let mut id =
        String::with_capacity(account.len() + symbol.len() + venue.len() + suffix.len() + 2);
    // The position ID's P- prefix is reserved for virtual positions
    push_external_position_id_component(&mut id, account, account.starts_with("P-"));
    id.push(':');
    push_external_position_id_component(&mut id, symbol, false);
    id.push('.');
    // A venue hyphen could make the suffix look like a tagged strategy ID
    push_external_position_id_component(&mut id, venue, true);
    id.push_str(suffix);
    PositionId::new(id)
}

fn push_external_position_id_component(id: &mut String, component: &str, escape_hyphen: bool) {
    for ch in component.chars() {
        match ch {
            '%' => id.push_str("%25"),
            ':' => id.push_str("%3A"),
            '.' => id.push_str("%2E"),
            '*' => id.push_str("%2A"),
            '?' => id.push_str("%3F"),
            '-' if escape_hyphen => id.push_str("%2D"),
            _ => id.push(ch),
        }
    }
}

/// Inserts `bar` into the newest-first bars deque for a `bar_type`.
///
/// A newer bar is pushed, an older `ts_event` is skipped, and an equal
/// `ts_event` replaces the front bar for time bars.
fn insert_bar(bars: &mut BoundedVecDeque<Bar>, bar: Bar) {
    match bars.front() {
        None => bars.push_front(bar),
        Some(front) => match bar.ts_event.cmp(&front.ts_event) {
            Ordering::Greater => bars.push_front(bar),
            Ordering::Equal => {
                if bar.bar_type.spec().is_time_aggregated() {
                    bars.replace_front(bar);
                } else {
                    bars.push_front(bar);
                }
            }
            Ordering::Less => log::debug!(
                "Skipping bar {bar} with `ts_event` older than last bar `ts_event` {}",
                front.ts_event,
            ),
        },
    }
}

/// Inserts `bar` at its ordered position in the newest-first bars deque.
///
/// Bars older than the front are kept; a time bar replaces the cached bar
/// with an equal `ts_event`.
fn insert_bar_historical(bars: &mut BoundedVecDeque<Bar>, bar: Bar) {
    let index = bars.partition_point(|cached| cached.ts_event > bar.ts_event);
    if bar.bar_type.spec().is_time_aggregated()
        && bars
            .get(index)
            .is_some_and(|cached| cached.ts_event == bar.ts_event)
    {
        bars.replace(index, bar);
    } else {
        bars.insert(index, bar);
    }
}
