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

//! Provides a `Cache` database backing.

use std::fmt::Debug;

use ahash::AHashMap;
use bytes::Bytes;
use futures::future::LocalBoxFuture;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, CustomData, DataType, FundingRateUpdate, InstrumentClose, QuoteTick, TradeTick,
        greeks::{GreeksData, YieldCurve},
    },
    enums::OmsType,
    events::{OrderEventAny, OrderSnapshot, position::snapshot::PositionSnapshot},
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId,
        TraderId, VenueOrderId,
    },
    instruments::{InstrumentAny, SyntheticInstrument},
    orderbook::OrderBook,
    orders::{Order, OrderAny},
    position::Position,
    types::{Currency, Money, Price},
};
use ustr::Ustr;

use super::{config::CacheConfig, position_oms_key};
use crate::signal::Signal;

/// Logical general-cache key prefix reserved for position OMS metadata.
pub const POSITION_OMS_KEY_PREFIX: &str = "position_oms:";

/// Registers currencies loaded from a cache database, keeping the registry's definition.
///
/// A `Money` or `Currency` decoded afterwards resolves its code through the global registry, so a
/// loaded currency must reach it before the dependent payloads are read. `Currency::register` does
/// not overwrite, so a built-in constant or a currency an adapter registered first keeps its
/// definition; the map takes that definition too, so the cache and the decoded payloads agree, and a
/// stored record that differs from it is logged.
///
/// # Errors
///
/// Returns an error if `Currency::register` does; it does not at present, so the result only
/// keeps callers forward-compatible.
pub fn register_loaded_currencies(currencies: &mut AHashMap<Ustr, Currency>) -> anyhow::Result<()> {
    for (code, currency) in currencies.iter_mut() {
        Currency::register(*currency, false)?;

        let Some(registered) = Currency::try_from_str(code) else {
            continue;
        };

        let mut differences: Vec<String> = Vec::new();
        if registered.precision != currency.precision {
            differences.push(format!(
                "precision {} vs registered {}",
                currency.precision, registered.precision
            ));
        }

        if registered.iso4217 != currency.iso4217 {
            differences.push(format!(
                "iso4217 {} vs registered {}",
                currency.iso4217, registered.iso4217
            ));
        }

        if registered.name != currency.name {
            differences.push(format!(
                "name {} vs registered {}",
                currency.name, registered.name
            ));
        }

        if registered.currency_type != currency.currency_type {
            differences.push(format!(
                "type {:?} vs registered {:?}",
                currency.currency_type, registered.currency_type
            ));
        }

        if !differences.is_empty() {
            log::warn!(
                "Stored currency {code} differs from the registered definition ({}); using the registered one",
                differences.join(", "),
            );
            *currency = registered;
        }
    }

    Ok(())
}

#[derive(Debug, Default)]
pub struct CacheMap {
    pub currencies: AHashMap<Ustr, Currency>,
    pub instruments: AHashMap<InstrumentId, InstrumentAny>,
    pub instrument_closes: AHashMap<InstrumentId, InstrumentClose>,
    pub synthetics: AHashMap<InstrumentId, SyntheticInstrument>,
    pub accounts: AHashMap<AccountId, AccountAny>,
    pub orders: AHashMap<ClientOrderId, OrderAny>,
    pub positions: AHashMap<PositionId, Position>,
    pub greeks: AHashMap<InstrumentId, GreeksData>,
    pub yield_curves: AHashMap<String, YieldCurve>,
}

/// Persisted mappings from orders to their positions and execution clients.
#[derive(Debug)]
pub struct CacheOrderIndexes {
    pub order_position: AHashMap<ClientOrderId, PositionId>,
    pub order_client: AHashMap<ClientOrderId, ClientId>,
}

/// Factory for constructing cache database adapters at runtime.
///
/// Implementations own the concrete database configuration and return the transport-neutral
/// [`CacheDatabaseAdapter`] surface used by the cache.
#[async_trait::async_trait]
pub trait CacheDatabaseFactory: Debug + Send + Sync {
    /// Creates a cache database adapter for the given cache runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if adapter construction or connection setup fails.
    async fn create(
        &self,
        trader_id: TraderId,
        instance_id: UUID4,
        config: CacheConfig,
    ) -> anyhow::Result<Box<dyn CacheDatabaseAdapter>>;
}

#[async_trait::async_trait]
pub trait CacheDatabaseAdapter {
    /// Closes the cache database connection.
    ///
    /// # Errors
    ///
    /// Returns an error if the database fails to close properly.
    fn close(&mut self) -> anyhow::Result<()>;

    /// Clears persisted data according to the backing's scope.
    ///
    /// Redis clears the entire logical database, including other traders and user keys.
    /// PostgreSQL removes only this trader's rows and saved component state.
    ///
    /// # Errors
    ///
    /// Returns an error if removing the persisted data fails.
    fn flush(&mut self) -> anyhow::Result<()>;

    /// Loads all cached data into memory.
    ///
    /// # Errors
    ///
    /// Returns an error if loading data from the database fails.
    async fn load_all(&self) -> anyhow::Result<CacheMap>;

    /// Loads general data and core entities for recovery.
    ///
    /// With `positions_only`, only the positions map in [`CacheMap`] is populated.
    /// # Errors
    ///
    /// Returns an error if a backing read fails.
    fn load_for_recovery(
        &self,
        positions_only: bool,
    ) -> LocalBoxFuture<'_, anyhow::Result<(AHashMap<String, Bytes>, CacheMap)>> {
        Box::pin(async move {
            let cache = if positions_only {
                CacheMap {
                    positions: self.load_positions().await?,
                    ..CacheMap::default()
                }
            } else {
                self.load_all().await?
            };

            Ok((self.load()?, cache))
        })
    }

    /// Loads persisted order indexes during recovery.
    ///
    /// The default calls the synchronous index readers. Backends that support asynchronous reads
    /// can override it to keep recovery from blocking the executor.
    ///
    /// # Errors
    ///
    /// Returns an error if either index read fails.
    fn load_order_indexes(&self) -> LocalBoxFuture<'_, anyhow::Result<CacheOrderIndexes>> {
        Box::pin(async move {
            let order_position = self.load_index_order_position()?;
            let order_client = self.load_index_order_client()?;
            Ok(CacheOrderIndexes {
                order_position,
                order_client,
            })
        })
    }

    /// Loads raw key-value data from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if the load operation fails.
    fn load(&self) -> anyhow::Result<AHashMap<String, Bytes>>;

    /// Loads all currencies from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading currencies fails.
    async fn load_currencies(&self) -> anyhow::Result<AHashMap<Ustr, Currency>>;

    /// Loads all instruments from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading instruments fails.
    async fn load_instruments(&self) -> anyhow::Result<AHashMap<InstrumentId, InstrumentAny>>;

    /// Loads all instrument closes from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading instrument closes fails.
    async fn load_instrument_closes(
        &self,
    ) -> anyhow::Result<AHashMap<InstrumentId, InstrumentClose>>;

    /// Loads all synthetic instruments from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading synthetic instruments fails.
    async fn load_synthetics(&self) -> anyhow::Result<AHashMap<InstrumentId, SyntheticInstrument>>;

    /// Loads all accounts from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading accounts fails.
    async fn load_accounts(&self) -> anyhow::Result<AHashMap<AccountId, AccountAny>>;

    /// Loads all orders from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading orders fails.
    async fn load_orders(&self) -> anyhow::Result<AHashMap<ClientOrderId, OrderAny>>;

    /// Loads all positions from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading positions fails.
    async fn load_positions(&self) -> anyhow::Result<AHashMap<PositionId, Position>>;

    /// Loads all [`GreeksData`] from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading greeks data fails or the adapter does not support it.
    async fn load_greeks(&self) -> anyhow::Result<AHashMap<InstrumentId, GreeksData>> {
        anyhow::bail!("Loading greeks for cache adapter not supported")
    }

    /// Loads all [`YieldCurve`] from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if loading yield curve data fails or the adapter does not support it.
    async fn load_yield_curves(&self) -> anyhow::Result<AHashMap<String, YieldCurve>> {
        anyhow::bail!("Loading yield curves for cache adapter not supported")
    }

    /// Loads mapping from order IDs to position IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if loading the index order-position mapping fails.
    fn load_index_order_position(&self) -> anyhow::Result<AHashMap<ClientOrderId, PositionId>>;

    /// Loads mapping from order IDs to client IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if loading the index order-client mapping fails.
    fn load_index_order_client(&self) -> anyhow::Result<AHashMap<ClientOrderId, ClientId>>;

    /// Loads a single currency by code.
    ///
    /// # Errors
    ///
    /// Returns an error if loading a single currency fails.
    async fn load_currency(&self, code: &Ustr) -> anyhow::Result<Option<Currency>>;

    /// Loads a single instrument by ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading a single instrument fails.
    async fn load_instrument(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>>;

    /// Loads a single synthetic instrument by ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading a single synthetic instrument fails.
    async fn load_synthetic(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>>;

    /// Loads an instrument for a synchronous cache caller.
    ///
    /// # Errors
    ///
    /// Returns an error if loading fails or synchronous reads are unsupported.
    fn load_instrument_sync(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        anyhow::bail!("Synchronous instrument loading is not supported by this cache database")
    }

    /// Loads a synthetic instrument for a synchronous cache caller.
    ///
    /// # Errors
    ///
    /// Returns an error if loading fails or synchronous reads are unsupported.
    fn load_synthetic_sync(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        anyhow::bail!("Synchronous synthetic loading is not supported by this cache database")
    }

    /// Loads a single account by ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading a single account fails.
    async fn load_account(&self, account_id: &AccountId) -> anyhow::Result<Option<AccountAny>>;

    /// Loads a single order by client order ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading a single order fails.
    async fn load_order(&self, client_order_id: &ClientOrderId)
    -> anyhow::Result<Option<OrderAny>>;

    /// Loads a single position by position ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading a single position fails.
    async fn load_position(&self, position_id: &PositionId) -> anyhow::Result<Option<Position>>;

    /// Loads actor state by actor ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading actor state fails.
    fn load_actor(&self, actor_id: &ActorId) -> anyhow::Result<AHashMap<String, Bytes>>;

    /// Loads strategy state by strategy ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading strategy state fails.
    fn load_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<AHashMap<String, Bytes>>;

    /// Loads signals by name.
    ///
    /// # Errors
    ///
    /// Returns an error if loading signals fails.
    fn load_signals(&self, name: &str) -> anyhow::Result<Vec<Signal>>;

    /// Loads custom data by data type.
    ///
    /// # Errors
    ///
    /// Returns an error if loading custom data fails.
    fn load_custom_data(&self, data_type: &DataType) -> anyhow::Result<Vec<CustomData>>;

    /// Loads an order snapshot by client order ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading the order snapshot fails.
    fn load_order_snapshot(
        &self,
        client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderSnapshot>>;

    /// Loads a position snapshot by position ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading the position snapshot fails.
    fn load_position_snapshot(
        &self,
        position_id: &PositionId,
    ) -> anyhow::Result<Option<PositionSnapshot>>;

    /// Loads quote ticks by instrument ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading quotes fails.
    fn load_quotes(&self, instrument_id: &InstrumentId) -> anyhow::Result<Vec<QuoteTick>>;

    /// Loads trade ticks by instrument ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading trades fails.
    fn load_trades(&self, instrument_id: &InstrumentId) -> anyhow::Result<Vec<TradeTick>>;

    /// Loads funding rate updates by instrument ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading funding rates fails.
    fn load_funding_rates(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Vec<FundingRateUpdate>>;

    /// Loads bars by instrument ID.
    ///
    /// # Errors
    ///
    /// Returns an error if loading bars fails.
    fn load_bars(&self, instrument_id: &InstrumentId) -> anyhow::Result<Vec<Bar>>;

    /// Adds a generic key-value pair to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a generic key/value fails.
    fn add(&self, key: String, value: Bytes) -> anyhow::Result<()>;

    /// Adds a currency to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a currency fails.
    fn add_currency(&self, currency: &Currency) -> anyhow::Result<()>;

    /// Adds an instrument to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding an instrument fails.
    fn add_instrument(&self, instrument: &InstrumentAny) -> anyhow::Result<()>;

    /// Persists a token instrument, checking legacy replacement before committing it.
    ///
    /// # Errors
    ///
    /// Returns an error if integrity or migration checks fail, or the backend lacks DeFi support.
    #[cfg(feature = "defi")]
    fn add_defi_instrument(
        &self,
        _instrument: &InstrumentAny,
        _migration: crate::defi::cache::InstrumentMigration,
    ) -> anyhow::Result<()> {
        anyhow::bail!("DeFi instrument persistence is unsupported by this backend")
    }

    /// Adds an instrument close to the cache, replacing any existing value for the instrument.
    /// Implementations must queue persistence without waiting for the database operation to
    /// complete.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument close cannot be queued for persistence.
    fn add_instrument_close(&self, close: &InstrumentClose) -> anyhow::Result<()>;

    /// Adds a synthetic instrument to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a synthetic instrument fails.
    fn add_synthetic(&self, synthetic: &SyntheticInstrument) -> anyhow::Result<()>;

    /// Adds an account to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding an account fails.
    fn add_account(&self, account: &AccountAny) -> anyhow::Result<()>;

    /// Adds an order to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding an order fails.
    fn add_order(&self, order: &OrderAny, client_id: Option<ClientId>) -> anyhow::Result<()>;

    /// Adds an order snapshot to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding an order snapshot fails.
    fn add_order_snapshot(&self, snapshot: &OrderSnapshot) -> anyhow::Result<()>;

    /// Adds a position to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a position fails.
    fn add_position(&self, position: &Position) -> anyhow::Result<()>;

    /// Adds a position and its OMS type.
    ///
    /// # Errors
    ///
    /// Returns an error if persisting the position or its OMS type fails.
    fn add_position_with_oms(&self, position: &Position, oms_type: OmsType) -> anyhow::Result<()> {
        let value = Bytes::from(serde_json::to_vec(&oms_type)?);
        self.add_position(position)?;
        self.add(position_oms_key(position.id), value)
    }

    /// Adds a position snapshot to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a position snapshot fails.
    fn add_position_snapshot(&self, snapshot: &PositionSnapshot) -> anyhow::Result<()>;

    /// Adds an order book to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding an order book fails.
    fn add_order_book(&self, order_book: &OrderBook) -> anyhow::Result<()>;

    /// Adds a signal to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a signal fails.
    fn add_signal(&self, signal: &Signal) -> anyhow::Result<()>;

    /// Adds custom data to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding custom data fails.
    fn add_custom_data(&self, data: &CustomData) -> anyhow::Result<()>;

    /// Adds a quote tick to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a quote tick fails.
    fn add_quote(&self, quote: &QuoteTick) -> anyhow::Result<()>;

    /// Adds a trade tick to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a trade tick fails.
    fn add_trade(&self, trade: &TradeTick) -> anyhow::Result<()>;

    /// Adds a funding rate update to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a funding rate update fails.
    fn add_funding_rate(&self, funding_rate: &FundingRateUpdate) -> anyhow::Result<()>;

    /// Adds a bar to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding a bar fails.
    fn add_bar(&self, bar: &Bar) -> anyhow::Result<()>;

    /// Adds greeks data to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding greeks data fails or the adapter does not support it.
    fn add_greeks(&self, _greeks: &GreeksData) -> anyhow::Result<()> {
        anyhow::bail!("Saving greeks for cache adapter not supported")
    }

    /// Adds yield curve data to the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if adding yield curve data fails or the adapter does not support it.
    fn add_yield_curve(&self, _yield_curve: &YieldCurve) -> anyhow::Result<()> {
        anyhow::bail!("Saving yield curves for cache adapter not supported")
    }

    /// Deletes actor state from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if deleting actor state fails.
    fn delete_actor(&self, actor_id: &ActorId) -> anyhow::Result<()>;

    /// Deletes strategy state from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if deleting strategy state fails.
    fn delete_strategy(&self, component_id: &StrategyId) -> anyhow::Result<()>;

    /// Deletes an order from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if deleting an order fails.
    fn delete_order(&self, client_order_id: &ClientOrderId) -> anyhow::Result<()>;

    /// Deletes a position from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if deleting a position fails.
    fn delete_position(&self, position_id: &PositionId) -> anyhow::Result<()>;

    /// Requests deletion of an account event from the database.
    ///
    /// # Errors
    ///
    /// Returns an error if deleting account events fails.
    fn delete_account_event(&self, account_id: &AccountId, event_id: &str) -> anyhow::Result<()>;

    /// Requests a purge of persisted events for one account.
    ///
    /// The default implementation calls [`Self::delete_account_event`] for each ID in
    /// `removed_event_ids` and logs persistence failures. Adapters can override it to apply
    /// the lookback in seconds to their stored history.
    ///
    /// # Errors
    ///
    /// Returns an error if a DeFi currency integrity check fails in the default implementation.
    /// Adapters that override this method may return other errors.
    fn purge_account_events(
        &self,
        account_id: &AccountId,
        removed_event_ids: &[UUID4],
        _ts_now: UnixNanos,
        _lookback_secs: u64,
    ) -> anyhow::Result<()> {
        for event_id in removed_event_ids {
            super::handle_persistence_result(
                format_args!("delete account event {event_id}"),
                self.delete_account_event(account_id, event_id.as_str()),
            )?;
        }

        Ok(())
    }

    /// Indexes a venue order ID with its client order ID.
    ///
    /// # Errors
    ///
    /// Returns an error if indexing venue order ID fails.
    fn index_venue_order_id(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> anyhow::Result<()>;

    /// Indexes an order-position mapping.
    ///
    /// # Errors
    ///
    /// Returns an error if indexing order-position mapping fails.
    fn index_order_position(
        &self,
        client_order_id: ClientOrderId,
        position_id: PositionId,
    ) -> anyhow::Result<()>;

    /// Indexes order-client mappings as one batch operation.
    ///
    /// # Errors
    ///
    /// Returns an error if batch order-client indexing is unsupported or cannot be enqueued.
    fn index_order_clients(&self, claims: &[(ClientOrderId, ClientId)]) -> anyhow::Result<()> {
        if claims.is_empty() {
            return Ok(());
        }

        anyhow::bail!("Batch order-client indexing is not supported by this cache database")
    }

    /// Updates actor state in the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if updating actor state fails.
    fn update_actor(
        &self,
        actor_id: &ActorId,
        state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()>;

    /// Updates strategy state in the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if updating strategy state fails.
    fn update_strategy(
        &self,
        strategy_id: &StrategyId,
        state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()>;

    /// Updates an account in the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if updating an account fails.
    fn update_account(&self, account: &AccountAny) -> anyhow::Result<()>;

    /// Updates an order in the cache with an order event.
    ///
    /// # Errors
    ///
    /// Returns an error if updating an order fails.
    fn update_order(&self, order_event: &OrderEventAny) -> anyhow::Result<()>;

    /// Persists the order's latest event with its current initialization context.
    ///
    /// # Errors
    ///
    /// Returns an error if updating the order fails.
    fn update_order_from_state(&self, order: &OrderAny) -> anyhow::Result<()> {
        self.update_order(order.last_event())
    }

    /// Stores runtime trailing-stop activation for an order.
    ///
    /// Recovery applies the record only when `init_id` matches the order's initialization.
    /// The default implementation leaves activation in memory only.
    ///
    /// # Errors
    ///
    /// Returns an error if preparing, queueing, or writing the activation record fails.
    fn store_trailing_stop_activation(
        &self,
        _client_order_id: ClientOrderId,
        _init_id: UUID4,
        _activation_price: Price,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Updates a position in the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if updating a position fails.
    fn update_position(&self, position: &Position) -> anyhow::Result<()>;

    /// Creates a snapshot of order state.
    ///
    /// # Errors
    ///
    /// Returns an error if snapshotting order state fails.
    fn snapshot_order_state(&self, order: &OrderAny) -> anyhow::Result<()>;

    /// Creates a snapshot of position state.
    ///
    /// # Errors
    ///
    /// Returns an error if snapshotting position state fails.
    fn snapshot_position_state(
        &self,
        position: &Position,
        ts_snapshot: UnixNanos,
        unrealized_pnl: Option<Money>,
    ) -> anyhow::Result<()>;

    /// Records a heartbeat timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if heartbeat recording fails.
    fn heartbeat(&self, timestamp: UnixNanos) -> anyhow::Result<()>;
}
