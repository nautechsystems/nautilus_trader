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

use std::{
    any::Any,
    cell::{Ref, RefCell, RefMut},
    collections::HashMap,
    fmt::Debug,
    num::NonZeroUsize,
    rc::{Rc, Weak},
    sync::Arc,
};

use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use jiff::Timestamp;
use nautilus_core::{Params, UUID4, UnixNanos, correctness::check_predicate_true};
#[cfg(feature = "defi")]
use nautilus_model::defi::{
    Block, Blockchain, Pool, PoolLiquidityUpdate, PoolSwap, data::PoolFeeCollect, data::PoolFlash,
};
use nautilus_model::{
    data::{
        Bar, BarType, CustomData, DataType, FundingRateUpdate, IndexPriceUpdate, InstrumentStatus,
        MarkPriceUpdate, OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        close::InstrumentClose,
        option_chain::{
            OptionChainLegSource, OptionChainReference, OptionChainSlice, OptionGreeks, StrikeRange,
        },
    },
    enums::BookType,
    identifiers::{ActorId, ClientId, ComponentId, InstrumentId, OptionSeriesId, TraderId, Venue},
    instruments::{InstrumentAny, SyntheticInstrument},
    orderbook::OrderBook,
};
use serde::{Deserialize, Serialize};
use ustr::Ustr;

#[cfg(feature = "defi")]
use super::binding::{
    DataActorBlockBinding, DataActorPoolBinding, DataActorPoolFeeCollectBinding,
    DataActorPoolFlashBinding, DataActorPoolLiquidityUpdateBinding, DataActorPoolSwapBinding,
};
use super::{
    Actor,
    access::{ActorAccessError, ActorGuard, BorrowAddressGuard, is_component_busy_sync},
    binding::{
        DataActorBarBinding, DataActorBinding, DataActorBookDeltaBinding,
        DataActorBookDepthBinding, DataActorBookIntervalBinding, DataActorCustomDataBinding,
        DataActorFundingRateBinding, DataActorIndexPriceBinding, DataActorInstrumentBinding,
        DataActorInstrumentCloseBinding, DataActorInstrumentStatusBinding,
        DataActorInstrumentsBinding, DataActorMarkPriceBinding, DataActorOptionChainBinding,
        DataActorOptionGreeksBinding, DataActorQuoteBinding, DataActorQuoteUnsubscribeBinding,
        DataActorTradeBinding,
    },
    dispatch::queued,
    indicators::{Indicators, SharedActorIndicator},
    registry::{
        ActorEntry, actor_exists, advance_lifecycle, get_actor, registration_identity,
        registration_identity_for_address, reserve_actor, try_get_actor_unchecked,
    },
    storage::Payload,
    warmup_buffer::{BarReplay, BarWarmupBuffer},
};
#[cfg(feature = "defi")]
#[allow(unused_imports)]
use crate::defi::data_actor as _; // Brings DeFi impl blocks into scope
#[cfg(feature = "python")]
use crate::python::msgbus::PyMessageBusScope;
use crate::{
    actor::requests::{RequestLifecycle, ResponseScope},
    cache::{Cache, CacheApi},
    clock::{Clock, ClockApi},
    component::{
        ActiveComponentGuard, Component, ComponentAccessError, DetachedHook, Lifecycle,
        LifecycleStepGuard, Retired, ensure_component_state_bus_available, is_active_component,
        publish_component_state_changed, short_type_name, with_component_borrow,
    },
    enums::{ComponentState, ComponentTrigger},
    logging::{CMD, RECV, SEND},
    messages::{
        data::{
            BarsResponse, BookDeltasResponse, BookDepthResponse, BookResponse, CustomDataResponse,
            DataCommand, DataResponse, DataResponseEnvelope, FundingRatesResponse,
            InstrumentResponse, InstrumentsResponse, IntoBarTypes, IntoInstrumentIds, QuoteRouting,
            QuotesResponse, RequestBars, RequestBookDeltas, RequestBookDepth, RequestBookSnapshot,
            RequestCommand, RequestCustomData, RequestFundingRates, RequestInstrument,
            RequestInstruments, RequestQuotes, RequestTrades, SpreadQuoteParams, SubscribeBars,
            SubscribeBookDeltas, SubscribeBookDepth, SubscribeBookSnapshots, SubscribeCommand,
            SubscribeCustomData, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeInstruments,
            SubscribeMarkPrices, SubscribeOptionChain, SubscribeOptionGreeks, SubscribeQuotes,
            SubscribeTrades, TradesResponse, UnsubscribeBars, UnsubscribeBookDeltas,
            UnsubscribeBookDepth, UnsubscribeBookSnapshots, UnsubscribeCommand,
            UnsubscribeCustomData, UnsubscribeFundingRates, UnsubscribeIndexPrices,
            UnsubscribeInstrument, UnsubscribeInstrumentClose, UnsubscribeInstrumentStatus,
            UnsubscribeInstruments, UnsubscribeMarkPrices, UnsubscribeOptionChain,
            UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
            ensure_routable_bar_types, ensure_routable_instrument_ids, ensure_subscription_routes,
            ensure_valid_quote_bar_params, is_parent_subscription, quote_routing,
        },
        system::{ComponentStateChanged, QueueStateChanged, ShutdownSystem, SocketStateChanged},
    },
    msgbus::{
        self, MStr, Pattern, ShareableMessageHandler, Topic, TypedHandler, get_message_bus,
        switchboard::{
            MessagingSwitchboard, get_bars_topic, get_book_deltas_pattern, get_book_deltas_topic,
            get_book_depth_pattern, get_book_depth_topic, get_book_snapshots_topic,
            get_custom_subscription_topics, get_custom_topic, get_funding_rate_topic,
            get_index_price_topic, get_instrument_close_topic, get_instrument_status_topic,
            get_instrument_topic, get_instruments_pattern, get_mark_price_topic,
            get_option_chain_topic, get_option_greeks_topic, get_quotes_topic, get_signal_pattern,
            get_trades_topic,
        },
    },
    runner::SystemChannel,
    signal::Signal,
    timer::{TimeEvent, TimeEventCallback},
};
#[cfg(feature = "live")]
use crate::{
    live::try_get_system_command_sender,
    messages::{
        SystemCommand,
        system::{ReconnectSocket, socket_endpoint},
    },
};

/// Common configuration for [`DataActor`] based components.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.common")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.common", subclass, from_py_object)
)]
pub struct DataActorConfig {
    /// The custom identifier for the Actor.
    pub actor_id: Option<ActorId>,
    /// If events should be logged.
    pub log_events: bool,
    /// If commands should be logged.
    pub log_commands: bool,
}

impl Default for DataActorConfig {
    fn default() -> Self {
        Self {
            actor_id: None,
            log_events: true,
            log_commands: true,
        }
    }
}

/// Configuration for creating actors from importable paths.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.common", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.common")
)]
pub struct ImportableActorConfig {
    /// The fully qualified name of the Actor class.
    pub actor_path: String,
    /// The fully qualified name of the Actor config class.
    pub config_path: String,
    /// The actor configuration as a dictionary.
    pub config: HashMap<String, serde_json::Value>,
}

/// Explicit native-only access for data actor runtime state.
///
/// Normal actor and strategy code should use facade methods such as
/// [`DataActor::clock`] and [`DataActor::cache`]. Import this trait only from
/// Rust code compiled into the same native binary as the engine, when a
/// performance-sensitive path or host integration needs access below the facade
/// API.
///
/// Do not import this trait in strategy code intended to run through Python or
/// the plug-in authoring surface. Native borrows, `Rc<RefCell<_>>`, and core
/// references do not cross those boundaries.
pub trait DataActorNative {
    /// Returns the actor core.
    fn core(&self) -> &DataActorCore;

    /// Returns the mutable actor core.
    fn core_mut(&mut self) -> &mut DataActorCore;

    /// Dispatches framework startup and the user-facing start callback.
    ///
    /// Overrides call [`DataActor::on_start`] once after successful framework startup.
    /// The default implementation only calls [`DataActor::on_start`].
    ///
    /// # Errors
    ///
    /// Returns an error if framework startup or the user callback fails.
    fn dispatch_start(&mut self) -> anyhow::Result<()>
    where
        Self: DataActor,
    {
        DataActor::on_start(self)
    }

    /// Returns the mutable clock borrow for the actor.
    ///
    /// # Panics
    ///
    /// Panics if the actor is unregistered or the clock is already borrowed.
    fn clock_mut(&mut self) -> RefMut<'_, dyn Clock> {
        self.try_clock_mut().unwrap_or_else(|e| panic!("{e}"))
    }

    /// Returns a mutable clock borrow without panicking on an access conflict.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is unregistered or the clock is already borrowed.
    fn try_clock_mut(&mut self) -> Result<RefMut<'_, dyn Clock>, ComponentAccessError> {
        self.core_mut()
            .clock
            .as_ref()
            .ok_or(ComponentAccessError::NotRegistered {
                resource: "clock",
                operation: "clock_mut",
            })?
            .try_borrow_mut()
            .map_err(|_| ComponentAccessError::WriteConflict {
                resource: "clock",
                operation: "clock_mut",
            })
    }

    /// Returns a clone of the reference-counted clock.
    ///
    /// # Panics
    ///
    /// Panics if the actor has not yet been registered.
    fn clock_rc(&self) -> Rc<RefCell<dyn Clock>> {
        self.core()
            .clock
            .as_ref()
            .expect("DataActor must be registered before accessing clock")
            .clone()
    }

    /// Returns a read-only cache borrow.
    ///
    /// # Panics
    ///
    /// Panics if the actor is unregistered or the cache is already mutably borrowed.
    fn cache_ref(&self) -> Ref<'_, Cache> {
        self.try_cache_ref().unwrap_or_else(|e| panic!("{e}"))
    }

    /// Returns a cache borrow without panicking on an access conflict.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is unregistered or the cache is already mutably borrowed.
    fn try_cache_ref(&self) -> Result<Ref<'_, Cache>, ComponentAccessError> {
        self.core()
            .cache
            .as_ref()
            .ok_or(ComponentAccessError::NotRegistered {
                resource: "cache",
                operation: "cache_ref",
            })?
            .try_borrow()
            .map_err(|_| ComponentAccessError::ReadConflict {
                resource: "cache",
                operation: "cache_ref",
            })
    }

    /// Returns a clone of the reference-counted cache.
    ///
    /// # Panics
    ///
    /// Panics if the actor has not yet been registered.
    fn cache_rc(&self) -> Rc<RefCell<Cache>> {
        self.core()
            .cache
            .as_ref()
            .expect("DataActor must be registered before accessing cache")
            .clone()
    }
}

/// Defines lifecycle callbacks, data handlers, and subscription/request
/// methods for data actors.
///
/// Default methods backed only by the native runtime carry explicit
/// [`DataActorNative`] and [`Component`] bounds. Actors without a native core can
/// implement custom bindings for identity, clock access, and subscribing to and
/// unsubscribing from market and custom data streams. The streaming method
/// documentation describes the native bindings.
pub trait DataActor {
    /// Returns the actor ID.
    ///
    /// # Panics
    ///
    /// Panics if a callback-scoped binding is used outside an active callback.
    fn actor_id(&self) -> ActorId
    where
        Self: DataActorBinding,
    {
        self.binding_actor_id()
    }

    /// Returns the trader ID this actor is registered to.
    fn trader_id(&self) -> Option<TraderId>
    where
        Self: DataActorNative,
    {
        self.core().trader_id()
    }

    /// Returns whether the actor is registered with a trader.
    fn is_registered(&self) -> bool
    where
        Self: DataActorNative,
    {
        self.core().is_registered()
    }

    /// Returns the actor configuration.
    fn config(&self) -> &DataActorConfig
    where
        Self: DataActorNative,
    {
        &self.core().config
    }

    /// Actions to be performed when the actor state is saved.
    ///
    /// # Errors
    ///
    /// Returns an error if saving the actor state fails.
    fn on_save(&self) -> anyhow::Result<IndexMap<String, Vec<u8>>> {
        Ok(IndexMap::new())
    }

    /// Actions to be performed when the actor state is loaded.
    ///
    /// # Errors
    ///
    /// Returns an error if loading the actor state fails.
    #[allow(unused_variables)]
    fn on_load(&mut self, state: IndexMap<String, Vec<u8>>) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed on start.
    ///
    /// # Errors
    ///
    /// Returns an error if starting the actor fails.
    fn on_start(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_start` handler was called when not overridden, \
            it's expected that any actions required when starting the actor \
            occur here, such as subscribing/requesting data"
        );
        Ok(())
    }

    /// Actions to be performed on stop.
    ///
    /// # Errors
    ///
    /// Returns an error if stopping the actor fails.
    fn on_stop(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_stop` handler was called when not overridden, \
            it's expected that any actions required when stopping the actor \
            occur here, such as unsubscribing from data",
        );
        Ok(())
    }

    /// Actions to be performed on resume.
    ///
    /// # Errors
    ///
    /// Returns an error if resuming the actor fails.
    fn on_resume(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_resume` handler was called when not overridden, \
            it's expected that any actions required when resuming the actor \
            following a stop occur here"
        );
        Ok(())
    }

    /// Actions to be performed on reset.
    ///
    /// # Errors
    ///
    /// Returns an error if resetting the actor fails.
    fn on_reset(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_reset` handler was called when not overridden, \
            it's expected that any actions required when resetting the actor \
            occur here, such as resetting indicators and other state"
        );
        Ok(())
    }

    /// Actions to be performed on dispose.
    ///
    /// # Errors
    ///
    /// Returns an error if disposing the actor fails.
    fn on_dispose(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed on degrade.
    ///
    /// # Errors
    ///
    /// Returns an error if degrading the actor fails.
    fn on_degrade(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed on fault.
    ///
    /// # Errors
    ///
    /// Returns an error if faulting the actor fails.
    fn on_fault(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a time event.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the time event fails.
    #[allow(unused_variables)]
    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving custom data.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the data fails.
    #[allow(unused_variables)]
    fn on_data(&mut self, data: &CustomData) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a signal.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the signal fails.
    #[allow(unused_variables)]
    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a component state change.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the component state change fails.
    #[allow(unused_variables)]
    fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a queue state change.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the queue state change fails.
    #[allow(unused_variables)]
    fn on_queue_state(&mut self, event: &QueueStateChanged) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a socket state change.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the socket state change fails.
    #[allow(unused_variables)]
    fn on_socket_state(&mut self, event: &SocketStateChanged) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the instrument fails.
    #[allow(unused_variables)]
    fn on_instrument(&mut self, instrument: &InstrumentAny) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving order book deltas.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the book deltas fails.
    #[allow(unused_variables)]
    fn on_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving an order book depth snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the book depth fails.
    #[allow(unused_variables)]
    fn on_book_depth(&mut self, depth: &OrderBookDepth) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving an order book.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the book fails.
    #[allow(unused_variables)]
    fn on_book(&mut self, order_book: &OrderBook) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a quote.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the quote fails.
    #[allow(unused_variables)]
    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a trade.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the trade fails.
    #[allow(unused_variables)]
    fn on_trade(&mut self, tick: &TradeTick) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a bar.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the bar fails.
    #[allow(unused_variables)]
    fn on_bar(&mut self, bar: &Bar) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a mark price update.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the mark price update fails.
    #[allow(unused_variables)]
    fn on_mark_price(&mut self, mark_price: &MarkPriceUpdate) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving an index price update.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the index price update fails.
    #[allow(unused_variables)]
    fn on_index_price(&mut self, index_price: &IndexPriceUpdate) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving a funding rate update.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the funding rate update fails.
    #[allow(unused_variables)]
    fn on_funding_rate(&mut self, funding_rate: &FundingRateUpdate) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving exchange-provided option greeks.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the option greeks fails.
    #[allow(unused_variables)]
    fn on_option_greeks(&mut self, greeks: &OptionGreeks) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving an option chain slice snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the option chain slice fails.
    #[allow(unused_variables)]
    fn on_option_chain(&mut self, slice: &OptionChainSlice) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving an instrument status update.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the instrument status update fails.
    #[allow(unused_variables)]
    fn on_instrument_status(&mut self, data: &InstrumentStatus) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving an instrument close update.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the instrument close update fails.
    #[allow(unused_variables)]
    fn on_instrument_close(&mut self, update: &InstrumentClose) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Actions to be performed when receiving a block.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the block fails.
    #[allow(unused_variables)]
    fn on_block(&mut self, block: &Block) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Actions to be performed when receiving a pool.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the pool fails.
    #[allow(unused_variables)]
    fn on_pool(&mut self, pool: &Pool) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Actions to be performed when receiving a pool swap.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the pool swap fails.
    #[allow(unused_variables)]
    fn on_pool_swap(&mut self, swap: &PoolSwap) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Actions to be performed when receiving a pool liquidity update.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the pool liquidity update fails.
    #[allow(unused_variables)]
    fn on_pool_liquidity_update(&mut self, update: &PoolLiquidityUpdate) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Actions to be performed when receiving a pool fee collect event.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the pool fee collect fails.
    #[allow(unused_variables)]
    fn on_pool_fee_collect(&mut self, collect: &PoolFeeCollect) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Actions to be performed when receiving a pool flash event.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the pool flash fails.
    #[allow(unused_variables)]
    fn on_pool_flash(&mut self, flash: &PoolFlash) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical custom data.
    ///
    /// The callback runs once per response. A scalar [`CustomData`] remains scalar, while a
    /// `Vec<CustomData>` batch remains intact, including when empty.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical data fails.
    #[allow(unused_variables)]
    fn on_historical_data(&mut self, data: &dyn Any) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical book deltas.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical book deltas fails.
    #[allow(unused_variables)]
    fn on_historical_book_deltas(&mut self, deltas: &[OrderBookDelta]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical book depth.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical book depth fails.
    #[allow(unused_variables)]
    fn on_historical_book_depth(&mut self, depths: &[OrderBookDepth]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical quotes.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical quotes fails.
    #[allow(unused_variables)]
    fn on_historical_quotes(&mut self, quotes: &[QuoteTick]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical trades.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical trades fails.
    #[allow(unused_variables)]
    fn on_historical_trades(&mut self, trades: &[TradeTick]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical bars.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical bars fails.
    #[allow(unused_variables)]
    fn on_historical_bars(&mut self, bars: &[Bar]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical mark prices.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical mark prices fails.
    #[allow(unused_variables)]
    fn on_historical_mark_prices(&mut self, mark_prices: &[MarkPriceUpdate]) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical index prices.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical index prices fails.
    #[allow(unused_variables)]
    fn on_historical_index_prices(
        &mut self,
        index_prices: &[IndexPriceUpdate],
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed when receiving historical funding rates.
    ///
    /// # Errors
    ///
    /// Returns an error if handling the historical funding rates fails.
    #[allow(unused_variables)]
    fn on_historical_funding_rates(
        &mut self,
        funding_rates: &[FundingRateUpdate],
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Returns the user-facing clock API.
    ///
    /// # Panics
    ///
    /// Panics if the native actor is unregistered or a callback-scoped binding is
    /// used outside an active callback.
    fn clock(&self) -> ClockApi<'_>
    where
        Self: DataActorBinding,
    {
        self.binding_clock()
    }

    /// Returns the user-facing cache API.
    fn cache(&self) -> CacheApi<'_>
    where
        Self: DataActorNative,
    {
        self.core().cache_api()
    }

    /// Sends a shutdown command to the system with an optional reason.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered or has no trader ID.
    fn shutdown_system(&self, reason: Option<String>)
    where
        Self: DataActorNative,
    {
        self.core().shutdown_system(reason);
    }

    /// Publishes `data` on the message bus under the topic derived from `data_type`.
    ///
    /// `data_type` is kept as an explicit parameter to allow callers to override the
    /// routing topic from the payload's intrinsic type.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    fn publish_data(&self, data_type: &DataType, data: &CustomData)
    where
        Self: DataActorNative,
    {
        self.core().publish_data(data_type, data);
    }

    /// Publishes a [`Signal`] constructed from `name` and `value`.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    fn publish_signal(&self, name: &str, value: String, ts_event: UnixNanos)
    where
        Self: DataActorNative,
    {
        self.core().publish_signal(name, value, ts_event);
    }

    // panics-doc-ok
    /// Adds the `synthetic` instrument to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if a synthetic with the same ID already exists or the backing reports
    /// a DeFi currency integrity error.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    fn add_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()>
    where
        Self: DataActorNative,
    {
        self.core().add_synthetic(synthetic)
    }

    // panics-doc-ok
    /// Updates the `synthetic` instrument in the cache, replacing the existing entry.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if no synthetic with the same ID already exists or the backing reports
    /// a DeFi currency integrity error.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    fn update_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()>
    where
        Self: DataActorNative,
    {
        self.core().update_synthetic(synthetic)
    }

    /// Handles a received time event.
    fn handle_time_event(&mut self, event: &TimeEvent)
    where
        Self: Component,
    {
        log_received(&event);
        if self.not_running() {
            log_not_running(&event);
            return;
        }

        if let Err(e) = DataActor::on_time_event(self, event) {
            log_error(&e);
        }
    }

    /// Handles a received custom data point.
    fn handle_data(&mut self, data: &CustomData)
    where
        Self: Component,
    {
        log_received(&data);
        if self.not_running() {
            log_not_running(&data);
            return;
        }

        if let Err(e) = self.on_data(data) {
            log_error(&e);
        }
    }

    /// Handles a received signal.
    fn handle_signal(&mut self, signal: &Signal)
    where
        Self: Component,
    {
        log_received(&signal);
        if self.not_running() {
            log_not_running(&signal);
            return;
        }

        if let Err(e) = self.on_signal(signal) {
            log_error(&e);
        }
    }

    /// Handles a received component state change.
    fn handle_component_state(&mut self, event: &ComponentStateChanged)
    where
        Self: Component,
    {
        log_received(&event);

        if self.not_running() {
            log_not_running(&event);
            return;
        }

        if let Err(e) = self.on_component_state(event) {
            log_error(&e);
        }
    }

    /// Handles a received queue state change.
    fn handle_queue_state(&mut self, event: &QueueStateChanged)
    where
        Self: Component,
    {
        log_received(&event);
        if self.not_running() {
            log_not_running(&event);
            return;
        }

        if let Err(e) = self.on_queue_state(event) {
            log_error(&e);
        }
    }

    /// Handles a received socket state change.
    fn handle_socket_state(&mut self, event: &SocketStateChanged)
    where
        Self: Component,
    {
        log_received(&event);
        if self.not_running() {
            log_not_running(&event);
            return;
        }

        if let Err(e) = self.on_socket_state(event) {
            log_error(&e);
        }
    }

    /// Handles a received instrument.
    fn handle_instrument(&mut self, instrument: &InstrumentAny)
    where
        Self: Component,
    {
        log_received(&instrument);
        if self.not_running() {
            log_not_running(&instrument);
            return;
        }

        if let Err(e) = self.on_instrument(instrument) {
            log_error(&e);
        }
    }

    /// Handles received order book deltas.
    fn handle_book_deltas(&mut self, deltas: &OrderBookDeltas)
    where
        Self: Component,
    {
        log_received(&deltas);
        if self.not_running() {
            log_not_running(&deltas);
            return;
        }

        if let Err(e) = self.on_book_deltas(deltas) {
            log_error(&e);
        }
    }

    /// Handles a received order book depth snapshot.
    fn handle_book_depth(&mut self, depth: &OrderBookDepth)
    where
        Self: Component,
    {
        log_received(&depth);
        if self.not_running() {
            log_not_running(&depth);
            return;
        }

        if let Err(e) = self.on_book_depth(depth) {
            log_error(&e);
        }
    }

    /// Handles a received order book reference.
    fn handle_book(&mut self, book: &OrderBook)
    where
        Self: Component,
    {
        log_received(&book);
        if self.not_running() {
            log_not_running(&book);
            return;
        }

        if let Err(e) = self.on_book(book) {
            log_error(&e);
        }
    }

    /// Handles a received quote.
    fn handle_quote(&mut self, quote: &QuoteTick)
    where
        Self: DataActorNative + Component,
    {
        log_received(&quote);
        if let Err(e) = self.core().handle_indicators_for_quote(quote) {
            log_error(&e);
            return;
        }

        if self.not_running() {
            log_not_running(&quote);
            return;
        }

        if let Err(e) = self.on_quote(quote) {
            log_error(&e);
        }
    }

    /// Handles a received trade.
    fn handle_trade(&mut self, trade: &TradeTick)
    where
        Self: DataActorNative + Component,
    {
        log_received(&trade);
        if let Err(e) = self.core().handle_indicators_for_trade(trade) {
            log_error(&e);
            return;
        }

        if self.not_running() {
            log_not_running(&trade);
            return;
        }

        if let Err(e) = self.on_trade(trade) {
            log_error(&e);
        }
    }

    /// Handles a receiving bar.
    fn handle_bar(&mut self, bar: &Bar)
    where
        Self: DataActorNative + Component,
    {
        log_received(&bar);
        if let Err(e) = self.core().handle_indicators_for_bar(bar) {
            log_error(&e);
            return;
        }

        if self.not_running() {
            log_not_running(&bar);
            return;
        }

        if let Err(e) = self.on_bar(bar) {
            log_error(&e);
        }
    }

    /// Handles a received mark price update.
    fn handle_mark_price(&mut self, mark_price: &MarkPriceUpdate)
    where
        Self: Component,
    {
        log_received(&mark_price);
        if self.not_running() {
            log_not_running(&mark_price);
            return;
        }

        if let Err(e) = self.on_mark_price(mark_price) {
            log_error(&e);
        }
    }

    /// Handles a received index price update.
    fn handle_index_price(&mut self, index_price: &IndexPriceUpdate)
    where
        Self: Component,
    {
        log_received(&index_price);
        if self.not_running() {
            log_not_running(&index_price);
            return;
        }

        if let Err(e) = self.on_index_price(index_price) {
            log_error(&e);
        }
    }

    /// Handles a received funding rate update.
    fn handle_funding_rate(&mut self, funding_rate: &FundingRateUpdate)
    where
        Self: Component,
    {
        log_received(&funding_rate);
        if self.not_running() {
            log_not_running(&funding_rate);
            return;
        }

        if let Err(e) = self.on_funding_rate(funding_rate) {
            log_error(&e);
        }
    }

    /// Handles a received option greeks update.
    fn handle_option_greeks(&mut self, greeks: &OptionGreeks)
    where
        Self: Component,
    {
        log_received(&greeks);
        if self.not_running() {
            log_not_running(&greeks);
            return;
        }

        if let Err(e) = self.on_option_greeks(greeks) {
            log_error(&e);
        }
    }

    /// Handles a received option chain slice snapshot.
    fn handle_option_chain(&mut self, slice: &OptionChainSlice)
    where
        Self: Component,
    {
        log_received(&slice);
        if self.not_running() {
            log_not_running(&slice);
            return;
        }

        if let Err(e) = self.on_option_chain(slice) {
            log_error(&e);
        }
    }

    /// Handles a received instrument status.
    fn handle_instrument_status(&mut self, status: &InstrumentStatus)
    where
        Self: Component,
    {
        log_received(&status);
        if self.not_running() {
            log_not_running(&status);
            return;
        }

        if let Err(e) = self.on_instrument_status(status) {
            log_error(&e);
        }
    }

    /// Handles a received instrument close.
    fn handle_instrument_close(&mut self, close: &InstrumentClose)
    where
        Self: Component,
    {
        log_received(&close);
        if self.not_running() {
            log_not_running(&close);
            return;
        }

        if let Err(e) = self.on_instrument_close(close) {
            log_error(&e);
        }
    }

    #[cfg(feature = "defi")]
    /// Handles a received block.
    fn handle_block(&mut self, block: &Block)
    where
        Self: Component,
    {
        log_received(&block);
        if self.not_running() {
            log_not_running(&block);
            return;
        }

        if let Err(e) = self.on_block(block) {
            log_error(&e);
        }
    }

    #[cfg(feature = "defi")]
    /// Handles a received pool definition update.
    fn handle_pool(&mut self, pool: &Pool)
    where
        Self: Component,
    {
        log_received(&pool);
        if self.not_running() {
            log_not_running(&pool);
            return;
        }

        if let Err(e) = self.on_pool(pool) {
            log_error(&e);
        }
    }

    #[cfg(feature = "defi")]
    /// Handles a received pool swap.
    fn handle_pool_swap(&mut self, swap: &PoolSwap)
    where
        Self: Component,
    {
        log_received(&swap);
        if self.not_running() {
            log_not_running(&swap);
            return;
        }

        if let Err(e) = self.on_pool_swap(swap) {
            log_error(&e);
        }
    }

    #[cfg(feature = "defi")]
    /// Handles a received pool liquidity update.
    fn handle_pool_liquidity_update(&mut self, update: &PoolLiquidityUpdate)
    where
        Self: Component,
    {
        log_received(&update);
        if self.not_running() {
            log_not_running(&update);
            return;
        }

        if let Err(e) = self.on_pool_liquidity_update(update) {
            log_error(&e);
        }
    }

    #[cfg(feature = "defi")]
    /// Handles a received pool fee collect.
    fn handle_pool_fee_collect(&mut self, collect: &PoolFeeCollect)
    where
        Self: Component,
    {
        log_received(&collect);
        if self.not_running() {
            log_not_running(&collect);
            return;
        }

        if let Err(e) = self.on_pool_fee_collect(collect) {
            log_error(&e);
        }
    }

    #[cfg(feature = "defi")]
    /// Handles a received pool flash event.
    fn handle_pool_flash(&mut self, flash: &PoolFlash)
    where
        Self: Component,
    {
        log_received(&flash);
        if self.not_running() {
            log_not_running(&flash);
            return;
        }

        if let Err(e) = self.on_pool_flash(flash) {
            log_error(&e);
        }
    }

    /// Handles received historical data.
    fn handle_historical_data(&mut self, data: &dyn Any) {
        log_received(&data);
        if let Err(e) = self.on_historical_data(data) {
            log_error(&e);
        }
    }

    /// Handles a historical payload before its generic completion hook.
    ///
    /// After the completion hook, delivers the live bars a completed `update_subscriptions` request
    /// held. A successful final response of a request whose hold filled arrives as that failure.
    fn handle_response(&mut self, envelope: &DataResponseEnvelope)
    where
        Self: DataActorNative + Component + Debug + Sized + 'static,
    {
        let failure = self.core().bar_warmup.failure(envelope);
        let envelope = failure.as_ref().unwrap_or(envelope);
        let Some(scope) = self.core().begin_response(envelope.correlation_id()) else {
            return;
        };

        if let Some(response) = envelope.response() {
            let _history = self.core().bar_warmup.history(*envelope.correlation_id());

            match response {
                DataResponse::Data(r) => self.handle_data_response(r),
                DataResponse::Instrument(r) => self.handle_instrument_response(r),
                DataResponse::Instruments(r) => self.handle_instruments_response(r),
                DataResponse::Book(r) => self.handle_book_response(r),
                DataResponse::BookDeltas(r) => self.handle_book_deltas_response(r),
                DataResponse::BookDepth(r) => self.handle_book_depth_response(r),
                DataResponse::Quotes(r) => self.handle_quotes_response(r),
                DataResponse::Trades(r) => self.handle_trades_response(r),
                DataResponse::FundingRates(r) => self.handle_funding_rates_response(r),
                DataResponse::Bars(r) => self.handle_bars_response(r),
                DataResponse::OptionChainReferencePrice(_) => {}
            }
        }

        // Historical hooks can publish enough live bars to fill the hold
        let failure = self.core().bar_warmup.failure_after_history(envelope);
        let envelope = failure.as_ref().unwrap_or(envelope);

        // Replays queue ahead of anything the completion hook publishes
        if self.core().complete_request(envelope, &scope) {
            queue_released_bars(self);

            if let Err(e) = self.on_data_response(envelope) {
                log_error(&e);
            }
        }

        if scope.is_outermost() {
            handle_released_bars(self);
        }

        drop(scope);
        self.drain_request_groups();
    }

    /// Delivers ready completion groups after the active response hook returns.
    #[doc(hidden)]
    fn drain_request_groups(&mut self)
    where
        Self: DataActorNative,
    {
        while let Some((envelope, _handler)) = self.core().next_group_response() {
            let Some(scope) = self.core().begin_response(envelope.correlation_id()) else {
                continue;
            };

            if self.core().complete_request(&envelope, &scope)
                && let Err(e) = self.on_data_response(&envelope)
            {
                log_error(&e);
            }
        }
    }

    /// Receives each historical envelope after its typed payload hook.
    ///
    /// Terminal envelopes have already cleared pending request state. A failure can include
    /// partial data; a payload-free terminal envelope does not invoke a typed payload hook.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor's response hook fails.
    fn on_data_response(&mut self, _response: &DataResponseEnvelope) -> anyhow::Result<()> {
        Ok(())
    }

    /// Builds the response handler for this actor's binding.
    #[doc(hidden)]
    fn response_handler(&self) -> TypedHandler<DataResponseEnvelope>
    where
        Self: DataActorNative + Debug + Sized + 'static,
    {
        let actor_id = self.core().actor_id().inner();
        TypedHandler::from(move |response: &DataResponseEnvelope| {
            deliver_actor(actor_id, response, "response", Self::handle_response);
        })
    }

    /// Queues `event` for delivery to the registered actor `actor_id` at a later callback drain.
    ///
    /// The provided implementation holds checked access to the actor while `handler` runs. A
    /// component whose hooks run Python must override this to queue a
    /// [`DetachedCallback`](super::registry::DetachedCallback), which runs each hook after that
    /// access is released.
    ///
    /// Returns `false` when no actor is registered under `actor_id`.
    #[doc(hidden)]
    fn queue<E: Payload>(actor_id: Ustr, event: &E, handler: fn(&mut Self, &E)) -> bool
    where
        Self: DataActorNative + Debug + Sized + 'static,
    {
        let heap_bytes = event.heap_bytes();

        // A rejected admission is not a missing destination
        let Some(admission) = reserve_actor::<Self, Queued<Self, E>>(actor_id, heap_bytes) else {
            return actor_exists(&actor_id);
        };

        let queued = Queued {
            event: event.clone(),
            handler,
        };

        admission.commit(queued, |actor, queued, current| {
            actor.core_mut().stale_delivery = !current;
            let delivery = StaleDelivery(actor);
            (queued.handler)(&mut *delivery.0, &queued.event);
        });

        true
    }

    /// Returns the author hook of `operation` when it must run while no access to this actor is
    /// held.
    ///
    /// The provided implementation returns `None`: the lifecycle hooks of a native actor borrow it
    /// for the whole call. A component whose hooks run Python must override this. The override
    /// runs the native part of the hook, then returns the Python call.
    #[doc(hidden)]
    fn detached_hook(&mut self, _operation: Lifecycle) -> Option<DetachedHook> {
        None
    }

    /// Returns the author hook for `event` when it must run while no access to this actor is held
    /// under synchronous delivery.
    ///
    /// The provided implementation returns `None`: a native actor runs
    /// [`handle_component_state`](Self::handle_component_state) while holding checked access.
    /// A component whose hooks run Python overrides this to prepare the Python hook call and run
    /// it after releasing actor access.
    #[doc(hidden)]
    fn detached_component_state_hook(
        &mut self,
        _event: &ComponentStateChanged,
    ) -> Option<DetachedHook> {
        None
    }

    /// Calls [`on_save`](Self::on_save) for a synchronous entry.
    ///
    /// The provided implementation holds shared access to the actor while the hook runs. A
    /// component whose hooks run Python must override this to call the hook after releasing
    /// that access.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor cannot be accessed or the hook fails.
    #[doc(hidden)]
    fn save_state(entry: &ActorEntry<Self>) -> anyhow::Result<IndexMap<String, Vec<u8>>>
    where
        Self: Actor + Sized,
    {
        entry.read(Self::on_save)?
    }

    /// Calls [`on_load`](Self::on_load) for a synchronous entry.
    ///
    /// The provided implementation holds access to the actor while the hook runs. A component
    /// whose hooks run Python must override this to call the hook after releasing that access.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor cannot be accessed or the hook fails.
    #[doc(hidden)]
    fn load_state(entry: &ActorEntry<Self>, state: IndexMap<String, Vec<u8>>) -> anyhow::Result<()>
    where
        Self: Actor + Sized,
    {
        entry.step(|actor| actor.on_load(state))?
    }

    /// Handles a data response.
    fn handle_data_response(&mut self, resp: &CustomDataResponse) {
        if let Some(data) = resp.data.as_ref().downcast_ref::<Vec<CustomData>>() {
            log_received_bulk("CustomDataResponse", &resp.correlation_id, data.len());
            log::trace!("{RECV} {resp:?}");
        } else {
            log_received(&resp);
        }

        if let Err(e) = self.on_historical_data(resp.data.as_ref()) {
            log_error(&e);
        }
    }

    /// Handles an instrument response.
    fn handle_instrument_response(&mut self, resp: &InstrumentResponse) {
        log_received(&resp);
        if let Err(e) = self.on_instrument(&resp.data) {
            log_error(&e);
        }
    }

    /// Handles an instruments response.
    fn handle_instruments_response(&mut self, resp: &InstrumentsResponse) {
        log_received_bulk("InstrumentsResponse", &resp.correlation_id, resp.data.len());
        log::trace!("{RECV} {resp:?}");

        for inst in &resp.data {
            if let Err(e) = self.on_instrument(inst) {
                log_error(&e);
            }
        }
    }

    /// Handles a book response.
    fn handle_book_response(&mut self, resp: &BookResponse) {
        log_received(&resp);
        if let Err(e) = self.on_book(&resp.data) {
            log_error(&e);
        }
    }

    /// Handles a book deltas response.
    fn handle_book_deltas_response(&mut self, resp: &BookDeltasResponse) {
        log_received_bulk("BookDeltasResponse", &resp.correlation_id, resp.data.len());
        log::trace!("{RECV} {resp:?}");

        if let Err(e) = self.on_historical_book_deltas(&resp.data) {
            log_error(&e);
        }
    }

    /// Handles a book depth response.
    fn handle_book_depth_response(&mut self, resp: &BookDepthResponse) {
        log_received_bulk("BookDepthResponse", &resp.correlation_id, resp.data.len());
        log::trace!("{RECV} {resp:?}");

        if let Err(e) = self.on_historical_book_depth(&resp.data) {
            log_error(&e);
        }
    }

    /// Handles a quotes response.
    fn handle_quotes_response(&mut self, resp: &QuotesResponse)
    where
        Self: DataActorNative,
    {
        log_received_bulk("QuotesResponse", &resp.correlation_id, resp.data.len());
        log::trace!("{RECV} {resp:?}");

        if let Err(e) = self.core().handle_indicators_for_quotes(&resp.data) {
            log_error(&e);
            return;
        }

        if let Err(e) = self.on_historical_quotes(&resp.data) {
            log_error(&e);
        }
    }

    /// Handles a trades response.
    fn handle_trades_response(&mut self, resp: &TradesResponse)
    where
        Self: DataActorNative,
    {
        log_received_bulk("TradesResponse", &resp.correlation_id, resp.data.len());
        log::trace!("{RECV} {resp:?}");

        if let Err(e) = self.core().handle_indicators_for_trades(&resp.data) {
            log_error(&e);
            return;
        }

        if let Err(e) = self.on_historical_trades(&resp.data) {
            log_error(&e);
        }
    }

    /// Handles a bars response.
    fn handle_bars_response(&mut self, resp: &BarsResponse)
    where
        Self: DataActorNative,
    {
        log_received_bulk("BarsResponse", &resp.correlation_id, resp.data.len());
        log::trace!("{RECV} {resp:?}");

        if let Err(e) = self.core().handle_indicators_for_bars(&resp.data) {
            log_error(&e);
            return;
        }

        if let Err(e) = self.on_historical_bars(&resp.data) {
            log_error(&e);
        }
    }

    /// Handles a funding rates response.
    fn handle_funding_rates_response(&mut self, resp: &FundingRatesResponse) {
        log_received_bulk(
            "FundingRatesResponse",
            &resp.correlation_id,
            resp.data.len(),
        );
        log::trace!("{RECV} {resp:?}");

        if let Err(e) = self.on_historical_funding_rates(&resp.data) {
            log_error(&e);
        }
    }

    /// Subscribe to streaming `data_type` data.
    ///
    /// # Panics
    ///
    /// Panics if the native actor is unregistered.
    fn subscribe_data(
        &mut self,
        data_type: DataType,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorCustomDataBinding,
    {
        self.binding_subscribe_data(data_type, client_id, params);
    }

    /// Subscribe to [`Signal`] data by `name`.
    ///
    /// An empty `name` subscribes to every signal.
    ///
    /// # Parameters
    ///
    /// - `name`: signal name to subscribe to.
    /// - `priority`: optional dispatch priority. Pass `None` for default
    ///   ordering (by pattern then handler ID). Pass `Some(p)` when actors
    ///   sharing a signal need deterministic ordering: higher-priority
    ///   handlers receive the message before lower-priority handlers.
    ///
    /// Re-subscribing does not update an existing priority; call
    /// [`unsubscribe_signal`](Self::unsubscribe_signal) first.
    fn subscribe_signal(&mut self, name: &str, priority: Option<u32>)
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let actor_id = self.core().actor_id().inner();

        // Signals are published as `CustomData` wrapping a `Signal`; downcast
        // the inner value so subscribers receive the typed `Signal` in `on_signal`.
        let handler = ShareableMessageHandler::from_typed(move |data: &CustomData| {
            if let Some(signal) = data.data.as_any().downcast_ref::<Signal>() {
                deliver_actor(actor_id, signal, "signal", Self::handle_signal);
            }
        });

        DataActorCore::subscribe_signal(self.core_mut(), handler, name, priority);
    }

    /// Subscribes to [`ComponentStateChanged`] events.
    ///
    /// `component_id=None` matches all components. Supplied IDs match literally, including dots
    /// and wildcard characters.
    ///
    /// `priority` controls dispatch order when multiple actors subscribe to the event. Higher
    /// values receive the event first. Re-subscribing does not update an existing priority; call
    /// [`unsubscribe_component_state`](Self::unsubscribe_component_state) first.
    fn subscribe_component_state(
        &mut self,
        component_id: Option<ComponentId>,
        priority: Option<u32>,
    ) where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let actor_id = self.core().actor_id().inner();
        let address = std::ptr::from_ref(self).cast::<()>();
        self.core()
            .subscription_handle
            .bind_registration(&actor_id, address);
        let owner_weak = self.core().subscription_handle.downgrade();
        let handler = ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            let Some(owner) = owner_weak.upgrade() else {
                return;
            };

            if let Some(expected) = owner.registration.borrow().as_ref()
                && !registration_identity(&actor_id)
                    .is_some_and(|current| Rc::ptr_eq(&current, expected))
            {
                return;
            }

            if !queued() {
                deliver_component_state_sync::<Self>(actor_id, &owner, event);
                return;
            }

            if owner.registration.borrow().is_none() {
                let Some(actor_rc) = get_actor(&actor_id) else {
                    return;
                };

                let current_address = Rc::as_ptr(&actor_rc).cast::<()>();

                match ActorGuard::<Self>::acquire(actor_rc) {
                    Ok(actor) if actor.core().subscription_handle.matches(&owner) => {
                        actor
                            .core()
                            .subscription_handle
                            .bind_registration(&actor_id, current_address);
                    }
                    Ok(_) | Err(_) => return,
                }
            }

            deliver_actor(
                actor_id,
                event,
                "component state change",
                Self::handle_component_state,
            );
        });

        DataActorCore::subscribe_component_state(self.core_mut(), handler, component_id, priority);
    }

    /// Subscribes to [`QueueStateChanged`] events.
    ///
    /// `channel=None` matches all runner channels.
    ///
    /// `priority` controls dispatch order when multiple actors subscribe to the event. Higher
    /// values receive the event first. Re-subscribing does not update an existing priority; call
    /// [`unsubscribe_queue_state`](Self::unsubscribe_queue_state) first.
    fn subscribe_queue_state(&mut self, channel: Option<SystemChannel>, priority: Option<u32>)
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let actor_id = self.core().actor_id().inner();

        let handler = ShareableMessageHandler::from_typed(move |event: &QueueStateChanged| {
            deliver_actor(
                actor_id,
                event,
                "queue state change",
                Self::handle_queue_state,
            );
        });

        DataActorCore::subscribe_queue_state(self.core_mut(), handler, channel, priority);
    }

    /// Subscribes to [`SocketStateChanged`] events.
    ///
    /// `client_id=None` and `endpoint=None` each match all values of that field.
    /// Supplied filters match literal values, including dots and wildcard characters.
    ///
    /// `priority` controls dispatch order when multiple actors subscribe to the event. Higher
    /// values receive the event first. Re-subscribing does not update an existing priority; call
    /// [`unsubscribe_socket_state`](Self::unsubscribe_socket_state) first.
    fn subscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
        priority: Option<u32>,
    ) where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let actor_id = self.core().actor_id().inner();

        let handler = ShareableMessageHandler::from_typed(move |event: &SocketStateChanged| {
            deliver_actor(
                actor_id,
                event,
                "socket state change",
                Self::handle_socket_state,
            );
        });

        DataActorCore::subscribe_socket_state(
            self.core_mut(),
            handler,
            client_id,
            endpoint,
            priority,
        );
    }

    /// Subscribes to streaming [`QuoteTick`] data for one or more instruments.
    ///
    /// The native binding removes duplicate IDs in first-occurrence order. An explicit
    /// external client routes the full list. Otherwise, a cached spread uses the spread
    /// route when `aggregate_spread_quotes` is enabled.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The actor is unregistered or a cache, clock, or message bus borrow conflicts.
    /// - The identifier collection is empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list mixes client, synthetic, or spread quote routes.
    /// - The client is not external and `aggregate_spread_quotes` is neither null nor a boolean.
    /// - The route is spread and a setting is invalid for [`SpreadQuoteParams::from_params`].
    fn subscribe_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorQuoteBinding,
    {
        self.binding_subscribe_quotes(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`InstrumentAny`] data for the `venue`.
    fn subscribe_instruments(
        &mut self,
        venue: Venue,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentsBinding,
    {
        self.binding_subscribe_instruments(venue, client_id, params);
    }

    /// Subscribe to streaming [`InstrumentAny`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    fn subscribe_instrument(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentBinding,
    {
        self.binding_subscribe_instrument(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`OrderBookDeltas`] data for one or more instruments.
    ///
    /// When `managed` is true, the data engine maintains an [`OrderBook`] in the cache for each
    /// instrument the subscription resolves to, applying each batch of deltas as it arrives.
    /// A parent subscription resolves to every matching underlying instrument.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    fn subscribe_book_deltas(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        managed: bool,
        params: Option<Params>,
    ) where
        Self: DataActorBookDeltaBinding,
    {
        self.binding_subscribe_book_deltas(
            instrument_ids,
            book_type,
            depth,
            client_id,
            managed,
            params,
        );
    }

    /// Subscribe to streaming [`OrderBookDepth`] data for one or more instruments.
    ///
    /// `depth` limits the number of levels per side; `None` uses the adapter default.
    /// Venue channel limits still apply.
    ///
    /// When `managed` is true, the data engine maintains an [`OrderBook`] in the cache for each
    /// instrument the subscription resolves to, applying each update as it arrives.
    /// A parent subscription resolves to every matching underlying instrument.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    fn subscribe_book_depth(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        managed: bool,
        params: Option<Params>,
    ) where
        Self: DataActorBookDepthBinding,
    {
        self.binding_subscribe_book_depth(
            instrument_ids,
            book_type,
            depth,
            client_id,
            managed,
            params,
        );
    }

    /// Subscribe to [`OrderBook`] snapshots at a specified interval for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    fn subscribe_book_at_interval(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        depth: Option<NonZeroUsize>,
        interval_ms: NonZeroUsize,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBookIntervalBinding,
    {
        self.binding_subscribe_book_at_interval(
            instrument_ids,
            book_type,
            depth,
            interval_ms,
            client_id,
            params,
        );
    }

    /// Subscribe to streaming [`TradeTick`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier collection is empty.
    /// - The IDs span venues without an explicit client.
    fn subscribe_trades(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorTradeBinding,
    {
        self.binding_subscribe_trades(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`Bar`] data for one or more bar types.
    ///
    /// Duplicate types are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The list is empty or spans venues without an explicit client.
    /// - A bar type fails [`ensure_valid_quote_bar_params`].
    fn subscribe_bars(
        &mut self,
        bar_types: impl IntoBarTypes,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBarBinding,
    {
        self.binding_subscribe_bars(bar_types, client_id, params);
    }

    /// Subscribe to streaming [`MarkPriceUpdate`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn subscribe_mark_prices(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorMarkPriceBinding,
    {
        self.binding_subscribe_mark_prices(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`IndexPriceUpdate`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn subscribe_index_prices(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorIndexPriceBinding,
    {
        self.binding_subscribe_index_prices(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`FundingRateUpdate`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn subscribe_funding_rates(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorFundingRateBinding,
    {
        self.binding_subscribe_funding_rates(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`OptionGreeks`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    fn subscribe_option_greeks(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorOptionGreeksBinding,
    {
        self.binding_subscribe_option_greeks(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`InstrumentStatus`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    fn subscribe_instrument_status(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentStatusBinding,
    {
        self.binding_subscribe_instrument_status(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`InstrumentClose`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    fn subscribe_instrument_close(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentCloseBinding,
    {
        self.binding_subscribe_instrument_close(instrument_ids, client_id, params);
    }

    /// Subscribe to streaming [`OptionChainSlice`] snapshots for the option `series_id`.
    ///
    /// Repeated subscriptions to the same series retain the first configuration.
    /// Unsubscribe before changing the subscription.
    ///
    /// The leg price source selects quotes, trades, or both. When an explicit ATM reference
    /// is selected, it controls ATM independently of the option legs and venue Greeks.
    /// Otherwise, a requested reference price can seed ATM and forward prices in the selected
    /// Greeks convention update it. See [`SubscribeOptionChain::greeks_convention`].
    ///
    /// # Errors
    ///
    /// Returns an error if the snapshot interval is zero or the Greeks convention parameter
    /// is invalid.
    #[expect(
        clippy::too_many_arguments,
        reason = "matches the subscription configuration"
    )]
    fn subscribe_option_chain(
        &mut self,
        series_id: OptionSeriesId,
        strike_range: StrikeRange,
        snapshot_interval_ms: Option<u64>,
        client_id: Option<ClientId>,
        leg_source: OptionChainLegSource,
        atm_reference: Option<OptionChainReference>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: DataActorOptionChainBinding,
    {
        self.binding_subscribe_option_chain(
            series_id,
            strike_range,
            snapshot_interval_ms,
            client_id,
            leg_source,
            atm_reference,
            params,
        )
    }

    #[cfg(feature = "defi")]
    /// Subscribe to streaming [`Block`] data for the `chain`.
    fn subscribe_blocks(
        &mut self,
        chain: Blockchain,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBlockBinding,
    {
        self.binding_subscribe_blocks(chain, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Subscribe to streaming [`Pool`] definition updates for the AMM pool at the `instrument_id`.
    fn subscribe_pool(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolBinding,
    {
        self.binding_subscribe_pool(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Subscribe to streaming [`PoolSwap`] data for the `instrument_id`.
    fn subscribe_pool_swaps(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolSwapBinding,
    {
        self.binding_subscribe_pool_swaps(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Subscribe to streaming [`PoolLiquidityUpdate`] data for the `instrument_id`.
    fn subscribe_pool_liquidity_updates(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolLiquidityUpdateBinding,
    {
        self.binding_subscribe_pool_liquidity_updates(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Subscribe to streaming [`PoolFeeCollect`] data for the `instrument_id`.
    fn subscribe_pool_fee_collects(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolFeeCollectBinding,
    {
        self.binding_subscribe_pool_fee_collects(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Subscribe to streaming [`PoolFlash`] events for the given `instrument_id`.
    fn subscribe_pool_flash_events(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolFlashBinding,
    {
        self.binding_subscribe_pool_flash_events(instrument_id, client_id, params);
    }

    /// Unsubscribe from streaming `data_type` data.
    ///
    /// # Panics
    ///
    /// Panics if the native actor is unregistered.
    fn unsubscribe_data(
        &mut self,
        data_type: DataType,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorCustomDataBinding,
    {
        self.binding_unsubscribe_data(data_type, client_id, params);
    }

    /// Unsubscribe from [`Signal`] data by `name`.
    fn unsubscribe_signal(&mut self, name: &str)
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        DataActorCore::unsubscribe_signal(self.core_mut(), name);
    }

    /// Unsubscribes from [`ComponentStateChanged`] events for the same subscription filters.
    ///
    /// Omitted filters identify the all-components subscription, not every filtered subscription.
    fn unsubscribe_component_state(&mut self, component_id: Option<ComponentId>)
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        DataActorCore::unsubscribe_component_state(self.core_mut(), component_id);
    }

    /// Unsubscribes from [`QueueStateChanged`] events for the same subscription filters.
    ///
    /// Omitted filters identify the all-values subscription, not every filtered subscription.
    fn unsubscribe_queue_state(&mut self, channel: Option<SystemChannel>)
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        DataActorCore::unsubscribe_queue_state(self.core_mut(), channel);
    }

    /// Unsubscribes from [`SocketStateChanged`] events for the same subscription filters.
    ///
    /// Omitted filters identify the all-values subscription, not every filtered subscription.
    fn unsubscribe_socket_state(&mut self, client_id: Option<ClientId>, endpoint: Option<&str>)
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        DataActorCore::unsubscribe_socket_state(self.core_mut(), client_id, endpoint);
    }

    /// Unsubscribe from streaming [`InstrumentAny`] data for the `venue`.
    fn unsubscribe_instruments(
        &mut self,
        venue: Venue,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentsBinding,
    {
        self.binding_unsubscribe_instruments(venue, client_id, params);
    }

    /// Unsubscribe from streaming [`InstrumentAny`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_instrument(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentBinding,
    {
        self.binding_unsubscribe_instrument(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`OrderBookDeltas`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_book_deltas(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBookDeltaBinding,
    {
        self.binding_unsubscribe_book_deltas(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`OrderBookDepth`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_book_depth(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBookDepthBinding,
    {
        self.binding_unsubscribe_book_depth(instrument_ids, client_id, params);
    }

    /// Unsubscribe from [`OrderBook`] snapshots at a specified interval for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_book_at_interval(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        interval_ms: NonZeroUsize,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBookIntervalBinding,
    {
        self.binding_unsubscribe_book_at_interval(instrument_ids, interval_ms, client_id, params);
    }

    /// Unsubscribe from streaming [`QuoteTick`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier collection is empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorQuoteUnsubscribeBinding,
    {
        self.binding_unsubscribe_quotes(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`TradeTick`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier collection is empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_trades(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorTradeBinding,
    {
        self.binding_unsubscribe_trades(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`Bar`] data for one or more bar types.
    ///
    /// Duplicate types are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if the list is empty or spans venues without an explicit client.
    fn unsubscribe_bars(
        &mut self,
        bar_types: impl IntoBarTypes,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBarBinding,
    {
        self.binding_unsubscribe_bars(bar_types, client_id, params);
    }

    /// Unsubscribe from streaming [`MarkPriceUpdate`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_mark_prices(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorMarkPriceBinding,
    {
        self.binding_unsubscribe_mark_prices(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`IndexPriceUpdate`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_index_prices(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorIndexPriceBinding,
    {
        self.binding_unsubscribe_index_prices(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`FundingRateUpdate`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_funding_rates(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorFundingRateBinding,
    {
        self.binding_unsubscribe_funding_rates(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`OptionGreeks`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_option_greeks(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorOptionGreeksBinding,
    {
        self.binding_unsubscribe_option_greeks(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`InstrumentStatus`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_instrument_status(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentStatusBinding,
    {
        self.binding_unsubscribe_instrument_status(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`InstrumentClose`] data for one or more instruments.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    fn unsubscribe_instrument_close(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorInstrumentCloseBinding,
    {
        self.binding_unsubscribe_instrument_close(instrument_ids, client_id, params);
    }

    /// Unsubscribe from streaming [`OptionChainSlice`] snapshots for the option `series_id`.
    fn unsubscribe_option_chain(&mut self, series_id: OptionSeriesId, client_id: Option<ClientId>)
    where
        Self: DataActorOptionChainBinding,
    {
        self.binding_unsubscribe_option_chain(series_id, client_id);
    }

    #[cfg(feature = "defi")]
    /// Unsubscribe from streaming [`Block`] data for the `chain`.
    fn unsubscribe_blocks(
        &mut self,
        chain: Blockchain,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorBlockBinding,
    {
        self.binding_unsubscribe_blocks(chain, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Unsubscribe from streaming [`Pool`] definition updates for the AMM pool at the `instrument_id`.
    fn unsubscribe_pool(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolBinding,
    {
        self.binding_unsubscribe_pool(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Unsubscribe from streaming [`PoolSwap`] data for the `instrument_id`.
    fn unsubscribe_pool_swaps(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolSwapBinding,
    {
        self.binding_unsubscribe_pool_swaps(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Unsubscribe from streaming [`PoolLiquidityUpdate`] data for the `instrument_id`.
    fn unsubscribe_pool_liquidity_updates(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolLiquidityUpdateBinding,
    {
        self.binding_unsubscribe_pool_liquidity_updates(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Unsubscribe from streaming [`PoolFeeCollect`] data for the `instrument_id`.
    fn unsubscribe_pool_fee_collects(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolFeeCollectBinding,
    {
        self.binding_unsubscribe_pool_fee_collects(instrument_id, client_id, params);
    }

    #[cfg(feature = "defi")]
    /// Unsubscribe from streaming [`PoolFlash`] events for the given `instrument_id`.
    fn unsubscribe_pool_flash_events(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) where
        Self: DataActorPoolFlashBinding,
    {
        self.binding_unsubscribe_pool_flash_events(instrument_id, client_id, params);
    }

    /// Request historical custom data of the given `data_type`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_data(
        &mut self,
        data_type: DataType,
        client_id: ClientId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_data(
            self.core_mut(),
            data_type,
            client_id,
            start,
            end,
            limit,
            params,
            handler,
        )
    }

    /// Request historical [`InstrumentResponse`] data for the given `instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_instrument(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_instrument(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            client_id,
            params,
            handler,
        )
    }

    /// Request historical [`InstrumentsResponse`] definitions for the optional `venue`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_instruments(
        &mut self,
        venue: Option<Venue>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_instruments(
            self.core_mut(),
            venue,
            start,
            end,
            client_id,
            params,
            handler,
        )
    }

    /// Request an [`OrderBook`] snapshot for the given `instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_book_snapshot(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_book_snapshot(
            self.core_mut(),
            instrument_ids,
            depth,
            client_id,
            params,
            handler,
        )
    }

    /// Request historical [`OrderBookDelta`] data for the given `instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_book_deltas(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_book_deltas(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    /// Request historical [`OrderBookDepth`] data for the given `instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    fn request_book_depth(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_book_depth(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            depth,
            client_id,
            params,
            handler,
        )
    }

    /// Request historical [`QuoteTick`] data for the given `instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_quotes(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    /// Request historical [`TradeTick`] data for the given `instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_trades(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_trades(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    /// Request historical [`Bar`] data for the given `bar_types`.
    ///
    /// With `update_subscriptions` set in `params`, live bars of the requested time bar types wait
    /// until the request completes and then follow its completion hook.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_bars(
        &mut self,
        bar_types: impl IntoBarTypes,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_bars(
            self.core_mut(),
            bar_types,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    /// Request historical [`FundingRateUpdate`] data for the given `instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    fn request_funding_rates(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
        Self: 'static + Debug + Sized,
    {
        let handler = self.response_handler();

        DataActorCore::request_funding_rates(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    /// Registers a completion group for this actor's historical requests and returns its ID.
    ///
    /// Each child keeps its own payload delivery. The group emits one payload-free terminal
    /// envelope through [`Self::on_data_response`] after every child completes. Failure reports
    /// the first failed child in the supplied order, without cancelling the other children.
    /// Completed IDs remain available for grouping until request cleanup on successful reset or
    /// disposal, fault, or [`Component::release_subscriptions`].
    /// Groups can contain other groups and can share children.
    ///
    /// A group of completed requests can notify before this method returns. While held warmup
    /// bars await a queued replay, it notifies after that replay instead. Groups created in
    /// a response hook notify after that hook returns, in readiness order. Groups made ready by
    /// the same child notify in registration order. Hook errors are logged and do not block groups.
    /// Supply a previously stored `request_id` to correlate completion that occurs before return.
    /// Passing `None` generates a new group ID.
    /// Invalid input returns an error without registering a group.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The child list is empty or contains duplicate or unknown IDs.
    /// - The group ID is already used by one of this actor's requests or groups.
    fn request_group(
        &mut self,
        request_ids: Vec<UUID4>,
        request_id: Option<UUID4>,
    ) -> anyhow::Result<UUID4>
    where
        Self: DataActorNative,
    {
        self.core().check_registered();
        let id = self
            .core()
            .register_request_group(request_ids, request_id, None)?;
        self.drain_request_groups();
        Ok(id)
    }

    /// Requests reconnect of one socket endpoint owned by `client_id`.
    ///
    /// This is a fire-and-observe command. A successful return means the live runner queued the
    /// request. [`SocketStateChanged`] events for the same endpoint report whether the transport
    /// enters reconnect mode and later recovers.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is not registered, the endpoint label is invalid, the live
    /// runner is unavailable, or the runner command channel is closed.
    #[cfg(feature = "live")]
    fn reconnect_socket(&self, client_id: ClientId, endpoint: &str) -> anyhow::Result<()>
    where
        Self: DataActorNative,
    {
        DataActorCore::reconnect_socket(self.core(), client_id, endpoint)
    }
}

// Blanket implementation: any DataActor automatically implements Actor
impl<T> Actor for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn id(&self) -> Ustr {
        self.core().actor_id.inner()
    }

    #[allow(unused_variables)]
    fn handle(&mut self, msg: &dyn Any) {
        // Default empty implementation - concrete actors can override if needed
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl<T> Component for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn component_id(&self) -> ComponentId {
        ComponentId::from(self.core().actor_id)
    }

    fn release_subscriptions(&mut self) {
        drop(self.retire_subscriptions());
    }

    fn retire_subscriptions(&mut self) -> Retired {
        let core = self.core_mut();
        let pending = core.clear_pending_requests();
        core.unsubscribe_all();

        // Finish clearing topics before pending request finalizers can subscribe again
        #[cfg(feature = "python")]
        let retired = (core.message_bus.clear(), pending);
        #[cfg(not(feature = "python"))]
        let retired = pending;

        Some(Box::new(retired))
    }

    fn state(&self) -> ComponentState {
        self.core().state
    }

    fn is_running(&self) -> bool {
        self.core().is_running()
    }

    fn transition_state(&mut self, trigger: ComponentTrigger) -> anyhow::Result<()> {
        let address = std::ptr::from_ref(self).cast::<()>();
        let event = apply_data_actor_state_transition(self, trigger)?;
        if let Some(event) = event {
            let _active = ActiveComponentGuard::enter(address);
            let _borrowed = BorrowAddressGuard::enter(address);
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    fn register(
        &mut self,
        trader_id: TraderId,
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
    ) -> anyhow::Result<()> {
        register_data_actor_without_initialize(self, trader_id, clock, cache)?;
        self.initialize()
    }

    fn detach(&mut self, operation: Lifecycle) -> Option<anyhow::Result<DetachedHook>> {
        if let Err(e) = operation.begin(self) {
            return Some(Err(e));
        }

        let hook = self.detached_hook(operation).unwrap_or_else(|| {
            let result = operation.hook(self);
            Box::new(move || result)
        });

        Some(Ok(hook))
    }

    fn on_start(&mut self) -> anyhow::Result<()> {
        DataActorNative::dispatch_start(self)
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        DataActor::on_stop(self)
    }

    fn on_resume(&mut self) -> anyhow::Result<()> {
        DataActor::on_resume(self)
    }

    fn on_degrade(&mut self) -> anyhow::Result<()> {
        DataActor::on_degrade(self)
    }

    fn on_fault(&mut self) -> anyhow::Result<()> {
        DataActor::on_fault(self)
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        DataActor::on_reset(self)
    }

    fn on_dispose(&mut self) -> anyhow::Result<()> {
        DataActor::on_dispose(self)
    }
}

/// Registers a [`DataActor`] core and default time event handler without transitioning to `Ready`.
///
/// # Errors
///
/// Returns an error if the actor core is already registered.
pub fn register_data_actor_without_initialize<T>(
    actor: &mut T,
    trader_id: TraderId,
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
) -> anyhow::Result<()>
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    DataActorCore::register(actor.core_mut(), trader_id, clock, cache)?;

    let actor_id = actor.core().actor_id().inner();
    let callback = TimeEventCallback::from(move |event: TimeEvent| {
        deliver_actor(actor_id, &event, "time event", T::handle_time_event);
    });

    actor
        .core()
        .clock_rc()
        .borrow_mut()
        .register_default_handler(callback);
    Ok(())
}

/// Transitions a registered [`DataActor`] from `PreInitialized` to `Ready` without publishing its
/// `ComponentStateChanged` event yet, returning that event for publication after enclosing borrows
/// drop.
///
/// # Errors
///
/// Returns an error if the actor is missing, busy, or cannot transition to `Ready`.
pub fn initialize_registered_actor_event<T>(
    actor_id: &Ustr,
) -> anyhow::Result<Option<ComponentStateChanged>>
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    let entry = ActorEntry::<T>::find(actor_id)
        .ok_or_else(|| anyhow::anyhow!("Actor '{actor_id}' not found in global registry"))?;
    entry
        .step(|actor| apply_data_actor_state_transition(actor, ComponentTrigger::Initialize))
        .map_err(|e| anyhow::anyhow!("Failed to initialize actor {actor_id}: {e}"))?
}

fn apply_data_actor_state_transition<T>(
    actor: &mut T,
    trigger: ComponentTrigger,
) -> anyhow::Result<Option<ComponentStateChanged>>
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    let address = std::ptr::from_ref(actor).cast::<()>();
    let core = actor.core_mut();
    let next_state = core.state.transition(&trigger)?;
    let event = core.prepare_component_state_changed(next_state, short_type_name::<T>)?;

    core.state = next_state;
    advance_lifecycle(address);
    core.bar_warmup.advance_lifecycle();

    if core.state == ComponentState::Disposed {
        core.subscription_handle = SubscriptionHandle::new();
    } else {
        core.subscription_handle
            .bind_registration(&core.actor_id.inner(), address);
    }

    #[cfg(feature = "python")]
    if core.state == ComponentState::Disposed {
        core.message_bus.invalidate();
    }

    log::info!(
        component = core.actor_id.inner().as_str();
        "{}",
        core.state.variant_name()
    );

    Ok(event)
}

/// Core functionality for all actors.
#[derive(Clone)]
pub struct DataActorCore {
    /// The actor identifier.
    pub actor_id: ActorId,
    /// The actors configuration.
    pub config: DataActorConfig,
    component_type: Option<Ustr>,
    trader_id: Option<TraderId>,
    clock: Option<Rc<RefCell<dyn Clock>>>, // Wired up on registration
    cache: Option<Rc<RefCell<Cache>>>,     // Wired up on registration
    state: ComponentState,
    stale_delivery: bool,
    subscription_handle: SubscriptionHandle,
    topic_handlers: AHashMap<MStr<Pattern>, Subscription<ShareableMessageHandler>>,
    instrument_handlers: AHashMap<MStr<Pattern>, Subscription<TypedHandler<InstrumentAny>>>,
    deltas_handlers: AHashMap<MStr<Pattern>, Subscription<TypedHandler<OrderBookDeltas>>>,
    depth_handlers: AHashMap<MStr<Pattern>, Subscription<TypedHandler<OrderBookDepth>>>,
    book_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<OrderBook>>>,
    quote_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<QuoteTick>>>,
    trade_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<TradeTick>>>,
    bar_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<Bar>>>,
    mark_price_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<MarkPriceUpdate>>>,
    index_price_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<IndexPriceUpdate>>>,
    funding_rate_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<FundingRateUpdate>>>,
    option_greeks_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<OptionGreeks>>>,
    option_chain_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<OptionChainSlice>>>,
    indicators: Indicators,
    warning_events: AHashSet<String>, // TODO: TBD
    requests: RefCell<RequestLifecycle>,
    bar_warmup: BarWarmupBuffer,
    #[cfg(feature = "defi")]
    block_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<Block>>>,
    #[cfg(feature = "defi")]
    pool_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<Pool>>>,
    #[cfg(feature = "defi")]
    pool_swap_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<PoolSwap>>>,
    #[cfg(feature = "defi")]
    pool_liquidity_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<PoolLiquidityUpdate>>>,
    #[cfg(feature = "defi")]
    pool_collect_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<PoolFeeCollect>>>,
    #[cfg(feature = "defi")]
    pool_flash_handlers: AHashMap<MStr<Topic>, Subscription<TypedHandler<PoolFlash>>>,
    #[cfg(feature = "python")]
    message_bus: Rc<PyMessageBusScope>,
}

#[derive(Debug)]
struct SubscriptionOwner {
    registration: RefCell<Option<Rc<()>>>,
}

#[derive(Debug)]
struct SubscriptionHandle(Rc<SubscriptionOwner>);

impl SubscriptionHandle {
    fn new() -> Self {
        Self(Rc::new(SubscriptionOwner {
            registration: RefCell::new(None),
        }))
    }

    fn bind_registration(&self, actor_id: &Ustr, address: *const ()) {
        let mut registration = self.0.registration.borrow_mut();
        if registration.is_none() {
            *registration = registration_identity_for_address(actor_id, address);
        }
    }

    fn downgrade(&self) -> Weak<SubscriptionOwner> {
        Rc::downgrade(&self.0)
    }

    fn matches(&self, owner: &Rc<SubscriptionOwner>) -> bool {
        Rc::ptr_eq(&self.0, owner)
    }
}

impl Clone for SubscriptionHandle {
    fn clone(&self) -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct Subscription<T> {
    handler: T,
    command: Option<DataCommand>,
}

impl Debug for DataActorCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(DataActorCore))
            .field("actor_id", &self.actor_id)
            .field("config", &self.config)
            .field("state", &self.state)
            .field("trader_id", &self.trader_id)
            .finish()
    }
}

impl DataActorCore {
    /// Adds a subscription handler for the `topic`.
    //// Logs a warning if the actor is already subscribed to the topic.
    pub(crate) fn add_subscription_any(
        &mut self,
        topic: impl Into<MStr<Pattern>>,
        handler: ShareableMessageHandler,
        priority: Option<u32>,
        command: Option<DataCommand>,
    ) -> bool {
        let pattern: MStr<Pattern> = topic.into();
        if let Some(subscription) = self.topic_handlers.get_mut(&pattern) {
            if subscription.command.is_none() && command.is_some() {
                subscription.command = command;
                return true;
            }

            log::warn!(
                "Actor {} attempted duplicate subscription to topic '{pattern}'",
                self.actor_id,
            );
            return false;
        }

        self.topic_handlers.insert(
            pattern,
            Subscription {
                handler: handler.clone(),
                command,
            },
        );

        msgbus::subscribe_any(pattern, handler, priority);
        true
    }

    /// Removes a subscription handler for the `topic` if present.
    ///
    /// Logs a warning if the actor is not currently subscribed to the topic.
    pub(crate) fn remove_subscription_any(
        &mut self,
        topic: impl Into<MStr<Pattern>>,
    ) -> Option<DataCommand> {
        let pattern: MStr<Pattern> = topic.into();
        if let Some(subscription) = self.topic_handlers.remove(&pattern) {
            msgbus::unsubscribe_any(pattern, &subscription.handler);
            subscription.command
        } else {
            log::warn!(
                "Actor {} attempted to unsubscribe from topic '{pattern}' when not subscribed",
                self.actor_id,
            );
            None
        }
    }

    pub(crate) fn add_quote_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<QuoteTick>,
        command: DataCommand,
    ) -> bool {
        if self.quote_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate quote subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.quote_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_quotes(topic.into(), handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_quote_subscription(&mut self, topic: MStr<Topic>) -> Option<DataCommand> {
        let subscription = self.quote_handlers.remove(&topic)?;
        msgbus::unsubscribe_quotes(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_trade_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<TradeTick>,
        command: DataCommand,
    ) -> bool {
        if self.trade_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate trade subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.trade_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_trades(topic.into(), handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_trade_subscription(&mut self, topic: MStr<Topic>) -> Option<DataCommand> {
        let subscription = self.trade_handlers.remove(&topic)?;
        msgbus::unsubscribe_trades(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_bar_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<Bar>,
        command: DataCommand,
    ) -> bool {
        if self.bar_handlers.contains_key(&topic) {
            return false;
        }

        self.bar_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_bars(topic.into(), handler, None);
        true
    }

    fn remove_bar_subscription(&mut self, bar_type: BarType) -> Option<DataCommand> {
        let topic = get_bars_topic(bar_type.standard());
        let subscription = self.bar_handlers.remove(&topic)?;
        msgbus::unsubscribe_bars(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_deltas_subscription(
        &mut self,
        pattern: MStr<Pattern>,
        handler: TypedHandler<OrderBookDeltas>,
        command: DataCommand,
    ) -> bool {
        if self.deltas_handlers.contains_key(&pattern) {
            log::warn!(
                "Actor {} attempted duplicate deltas subscription to '{pattern}'",
                self.actor_id
            );
            return false;
        }

        self.deltas_handlers.insert(
            pattern,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_book_deltas(pattern, handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_deltas_subscription(
        &mut self,
        pattern: MStr<Pattern>,
    ) -> Option<DataCommand> {
        let subscription = self.deltas_handlers.remove(&pattern)?;
        msgbus::unsubscribe_book_deltas(pattern, &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_depth_subscription(
        &mut self,
        pattern: MStr<Pattern>,
        handler: TypedHandler<OrderBookDepth>,
        command: DataCommand,
    ) -> bool {
        if self.depth_handlers.contains_key(&pattern) {
            log::warn!(
                "Actor {} attempted duplicate depth subscription to '{pattern}'",
                self.actor_id
            );
            return false;
        }

        self.depth_handlers.insert(
            pattern,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_book_depth(pattern, handler, None);
        true
    }

    pub(crate) fn remove_depth_subscription(
        &mut self,
        pattern: MStr<Pattern>,
    ) -> Option<DataCommand> {
        let subscription = self.depth_handlers.remove(&pattern)?;
        msgbus::unsubscribe_book_depth(pattern, &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_instrument_subscription(
        &mut self,
        pattern: MStr<Pattern>,
        handler: TypedHandler<InstrumentAny>,
        command: DataCommand,
    ) -> bool {
        if self.instrument_handlers.contains_key(&pattern) {
            log::warn!(
                "Actor {} attempted duplicate instrument subscription to '{pattern}'",
                self.actor_id
            );
            return false;
        }

        self.instrument_handlers.insert(
            pattern,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_instruments(pattern, handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_instrument_subscription(
        &mut self,
        pattern: MStr<Pattern>,
    ) -> Option<DataCommand> {
        let subscription = self.instrument_handlers.remove(&pattern)?;
        msgbus::unsubscribe_instruments(pattern, &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_instrument_close_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: ShareableMessageHandler,
        command: DataCommand,
    ) -> bool {
        let pattern: MStr<Pattern> = topic.into();
        if self.topic_handlers.contains_key(&pattern) {
            log::warn!(
                "Actor {} attempted duplicate instrument close subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.topic_handlers.insert(
            pattern,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_any(pattern, handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_instrument_close_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let pattern: MStr<Pattern> = topic.into();
        let subscription = self.topic_handlers.remove(&pattern)?;
        msgbus::unsubscribe_any(pattern, &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_book_snapshot_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<OrderBook>,
        command: DataCommand,
    ) -> bool {
        if self.book_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate book snapshot subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.book_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_book_snapshots(topic.into(), handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_book_snapshot_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.book_handlers.remove(&topic)?;
        msgbus::unsubscribe_book_snapshots(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_mark_price_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<MarkPriceUpdate>,
        command: DataCommand,
    ) -> bool {
        if self.mark_price_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate mark price subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.mark_price_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_mark_prices(topic.into(), handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_mark_price_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.mark_price_handlers.remove(&topic)?;
        msgbus::unsubscribe_mark_prices(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_index_price_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<IndexPriceUpdate>,
        command: DataCommand,
    ) -> bool {
        if self.index_price_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate index price subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.index_price_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_index_prices(topic.into(), handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_index_price_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.index_price_handlers.remove(&topic)?;
        msgbus::unsubscribe_index_prices(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_funding_rate_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<FundingRateUpdate>,
        command: DataCommand,
    ) -> bool {
        if self.funding_rate_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate funding rate subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.funding_rate_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_funding_rates(topic.into(), handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_funding_rate_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.funding_rate_handlers.remove(&topic)?;
        msgbus::unsubscribe_funding_rates(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_option_greeks_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<OptionGreeks>,
        command: DataCommand,
    ) -> bool {
        if self.option_greeks_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate option greeks subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.option_greeks_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_option_greeks(topic.into(), handler, None);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn remove_option_greeks_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.option_greeks_handlers.remove(&topic)?;
        msgbus::unsubscribe_option_greeks(topic.into(), &subscription.handler);
        subscription.command
    }

    pub(crate) fn add_option_chain_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<OptionChainSlice>,
        command: SubscribeOptionChain,
    ) -> bool {
        if self.option_chain_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate option chain subscription to '{topic}'",
                self.actor_id,
            );
            return false;
        }

        let owner_id = command.owner_id();
        self.option_chain_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(DataCommand::Subscribe(SubscribeCommand::OptionChain(
                    command,
                ))),
            },
        );

        msgbus::register_option_chain_owner(owner_id, handler);
        true
    }

    pub(crate) fn remove_option_chain_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.option_chain_handlers.remove(&topic)?;

        if let Some(DataCommand::Subscribe(SubscribeCommand::OptionChain(command))) =
            &subscription.command
        {
            msgbus::unregister_option_chain_owner(command.owner_id());
        }

        subscription.command
    }

    #[cfg(feature = "defi")]
    pub(crate) fn add_block_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<Block>,
        command: DataCommand,
    ) -> bool {
        if self.block_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate block subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.block_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_defi_blocks(topic.into(), handler, None);
        true
    }

    #[cfg(feature = "defi")]
    #[allow(dead_code)]
    pub(crate) fn remove_block_subscription(&mut self, topic: MStr<Topic>) -> Option<DataCommand> {
        let subscription = self.block_handlers.remove(&topic)?;
        msgbus::unsubscribe_defi_blocks(topic.into(), &subscription.handler);
        subscription.command
    }

    #[cfg(feature = "defi")]
    pub(crate) fn add_pool_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<Pool>,
        command: DataCommand,
    ) -> bool {
        if self.pool_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate pool subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.pool_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_defi_pools(topic.into(), handler, None);
        true
    }

    #[cfg(feature = "defi")]
    #[allow(dead_code)]
    pub(crate) fn remove_pool_subscription(&mut self, topic: MStr<Topic>) -> Option<DataCommand> {
        let subscription = self.pool_handlers.remove(&topic)?;
        msgbus::unsubscribe_defi_pools(topic.into(), &subscription.handler);
        subscription.command
    }

    #[cfg(feature = "defi")]
    pub(crate) fn add_pool_swap_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<PoolSwap>,
        command: DataCommand,
    ) -> bool {
        if self.pool_swap_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate pool swap subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.pool_swap_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_defi_swaps(topic.into(), handler, None);
        true
    }

    #[cfg(feature = "defi")]
    #[allow(dead_code)]
    pub(crate) fn remove_pool_swap_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.pool_swap_handlers.remove(&topic)?;
        msgbus::unsubscribe_defi_swaps(topic.into(), &subscription.handler);
        subscription.command
    }

    #[cfg(feature = "defi")]
    pub(crate) fn add_pool_liquidity_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<PoolLiquidityUpdate>,
        command: DataCommand,
    ) -> bool {
        if self.pool_liquidity_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate pool liquidity subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.pool_liquidity_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_defi_liquidity(topic.into(), handler, None);
        true
    }

    #[cfg(feature = "defi")]
    #[allow(dead_code)]
    pub(crate) fn remove_pool_liquidity_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.pool_liquidity_handlers.remove(&topic)?;
        msgbus::unsubscribe_defi_liquidity(topic.into(), &subscription.handler);
        subscription.command
    }

    #[cfg(feature = "defi")]
    pub(crate) fn add_pool_collect_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<PoolFeeCollect>,
        command: DataCommand,
    ) -> bool {
        if self.pool_collect_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate pool collect subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.pool_collect_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_defi_collects(topic.into(), handler, None);
        true
    }

    #[cfg(feature = "defi")]
    #[allow(dead_code)]
    pub(crate) fn remove_pool_collect_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.pool_collect_handlers.remove(&topic)?;
        msgbus::unsubscribe_defi_collects(topic.into(), &subscription.handler);
        subscription.command
    }

    #[cfg(feature = "defi")]
    pub(crate) fn add_pool_flash_subscription(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<PoolFlash>,
        command: DataCommand,
    ) -> bool {
        if self.pool_flash_handlers.contains_key(&topic) {
            log::warn!(
                "Actor {} attempted duplicate pool flash subscription to '{topic}'",
                self.actor_id
            );
            return false;
        }

        self.pool_flash_handlers.insert(
            topic,
            Subscription {
                handler: handler.clone(),
                command: Some(command),
            },
        );

        msgbus::subscribe_defi_flash(topic.into(), handler, None);
        true
    }

    #[cfg(feature = "defi")]
    #[allow(dead_code)]
    pub(crate) fn remove_pool_flash_subscription(
        &mut self,
        topic: MStr<Topic>,
    ) -> Option<DataCommand> {
        let subscription = self.pool_flash_handlers.remove(&topic)?;
        msgbus::unsubscribe_defi_flash(topic.into(), &subscription.handler);
        subscription.command
    }

    /// Removes native message bus handlers and releases each retained venue subscription.
    ///
    /// Called on disposal so retirement leaves no handler which would resolve an actor that
    /// deregistration has already removed.
    pub(crate) fn unsubscribe_all(&mut self) {
        let mut commands = Vec::new();

        Self::drain_subscriptions(
            std::mem::take(&mut self.topic_handlers),
            &mut commands,
            msgbus::unsubscribe_any,
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.instrument_handlers),
            &mut commands,
            msgbus::unsubscribe_instruments,
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.deltas_handlers),
            &mut commands,
            msgbus::unsubscribe_book_deltas,
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.depth_handlers),
            &mut commands,
            msgbus::unsubscribe_book_depth,
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.book_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_book_snapshots(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.quote_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_quotes(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.trade_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_trades(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.bar_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_bars(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.mark_price_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_mark_prices(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.index_price_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_index_prices(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.funding_rate_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_funding_rates(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.option_greeks_handlers),
            &mut commands,
            |topic, handler| msgbus::unsubscribe_option_greeks(topic.into(), handler),
        );
        let mut topics: Vec<_> = self.option_chain_handlers.keys().copied().collect();
        topics.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
        for topic in topics {
            if let Some(command) = self.remove_option_chain_subscription(topic) {
                commands.push(command);
            }
        }

        #[cfg(feature = "defi")]
        self.unsubscribe_all_defi(&mut commands);

        let mut retained = Vec::new();
        commands.retain(|command| {
            if matches!(command, DataCommand::Subscribe(subscribe)
                if subscribe.instrument_ids().is_some() || subscribe.bar_types().is_some())
            {
                retained.push(command.clone());
                false
            } else {
                true
            }
        });

        self.release_subscriptions(retained);

        for command in commands {
            if let Some(command) = command.into_unsubscribe(UUID4::new(), self.timestamp_ns()) {
                self.send_data_cmd(command);
            }
        }
    }

    #[cfg(feature = "defi")]
    fn unsubscribe_all_defi(&mut self, commands: &mut Vec<DataCommand>) {
        Self::drain_subscriptions(
            std::mem::take(&mut self.block_handlers),
            commands,
            |topic, handler| msgbus::unsubscribe_defi_blocks(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.pool_handlers),
            commands,
            |topic, handler| msgbus::unsubscribe_defi_pools(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.pool_swap_handlers),
            commands,
            |topic, handler| msgbus::unsubscribe_defi_swaps(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.pool_liquidity_handlers),
            commands,
            |topic, handler| msgbus::unsubscribe_defi_liquidity(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.pool_collect_handlers),
            commands,
            |topic, handler| msgbus::unsubscribe_defi_collects(topic.into(), handler),
        );
        Self::drain_subscriptions(
            std::mem::take(&mut self.pool_flash_handlers),
            commands,
            |topic, handler| msgbus::unsubscribe_defi_flash(topic.into(), handler),
        );
    }

    fn drain_subscriptions<K, T>(
        subscriptions: AHashMap<K, Subscription<T>>,
        commands: &mut Vec<DataCommand>,
        mut unsubscribe: impl FnMut(K, &T),
    ) where
        K: AsRef<str>,
    {
        let mut subscriptions = subscriptions.into_iter().collect::<Vec<_>>();
        subscriptions.sort_unstable_by(|(left, _), (right, _)| left.as_ref().cmp(right.as_ref()));
        for (key, subscription) in subscriptions {
            unsubscribe(key, &subscription.handler);
            commands.extend(subscription.command);
        }
    }

    /// Creates a new [`DataActorCore`] instance.
    pub fn new(config: DataActorConfig) -> Self {
        let actor_id = config.actor_id.unwrap_or_else(Self::default_actor_id);

        Self {
            actor_id,
            config,
            component_type: None,
            trader_id: None, // None until registered
            clock: None,     // None until registered
            cache: None,     // None until registered
            state: ComponentState::default(),
            stale_delivery: false,
            subscription_handle: SubscriptionHandle::new(),
            topic_handlers: AHashMap::new(),
            instrument_handlers: AHashMap::new(),
            deltas_handlers: AHashMap::new(),
            depth_handlers: AHashMap::new(),
            book_handlers: AHashMap::new(),
            quote_handlers: AHashMap::new(),
            trade_handlers: AHashMap::new(),
            bar_handlers: AHashMap::new(),
            mark_price_handlers: AHashMap::new(),
            index_price_handlers: AHashMap::new(),
            funding_rate_handlers: AHashMap::new(),
            option_greeks_handlers: AHashMap::new(),
            option_chain_handlers: AHashMap::new(),
            indicators: Indicators::default(),
            warning_events: AHashSet::new(),
            requests: RefCell::new(RequestLifecycle::default()),
            bar_warmup: BarWarmupBuffer::default(),
            #[cfg(feature = "defi")]
            block_handlers: AHashMap::new(),
            #[cfg(feature = "defi")]
            pool_handlers: AHashMap::new(),
            #[cfg(feature = "defi")]
            pool_swap_handlers: AHashMap::new(),
            #[cfg(feature = "defi")]
            pool_liquidity_handlers: AHashMap::new(),
            #[cfg(feature = "defi")]
            pool_collect_handlers: AHashMap::new(),
            #[cfg(feature = "defi")]
            pool_flash_handlers: AHashMap::new(),
            #[cfg(feature = "python")]
            message_bus: Rc::default(),
        }
    }

    /// Returns the registered indicators.
    #[must_use]
    pub fn registered_indicators(&self) -> Vec<SharedActorIndicator> {
        self.indicators.registered_indicators()
    }

    /// Returns whether all registered indicators are initialized.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot report readiness.
    pub fn indicators_initialized(&self) -> anyhow::Result<bool> {
        self.indicators.initialized()
    }

    /// Registers an indicator to receive quote ticks for an instrument.
    pub fn register_indicator_for_quotes(
        &mut self,
        instrument_id: InstrumentId,
        indicator: SharedActorIndicator,
    ) {
        self.indicators
            .register_indicator_for_quotes(instrument_id, indicator);
    }

    /// Registers an indicator to receive trade ticks for an instrument.
    pub fn register_indicator_for_trades(
        &mut self,
        instrument_id: InstrumentId,
        indicator: SharedActorIndicator,
    ) {
        self.indicators
            .register_indicator_for_trades(instrument_id, indicator);
    }

    /// Registers an indicator to receive bars for a bar type.
    pub fn register_indicator_for_bars(
        &mut self,
        bar_type: BarType,
        indicator: SharedActorIndicator,
    ) {
        self.indicators
            .register_indicator_for_bars(bar_type, indicator);
    }

    #[cfg(feature = "python")]
    pub(crate) fn indicators(&self) -> &Indicators {
        &self.indicators
    }

    #[cfg(feature = "python")]
    pub(crate) fn indicators_for_quotes(
        &self,
        instrument_id: &InstrumentId,
    ) -> Vec<SharedActorIndicator> {
        self.indicators.for_quotes(instrument_id)
    }

    #[cfg(feature = "python")]
    pub(crate) fn indicators_for_trades(
        &self,
        instrument_id: &InstrumentId,
    ) -> Vec<SharedActorIndicator> {
        self.indicators.for_trades(instrument_id)
    }

    #[cfg(feature = "python")]
    pub(crate) fn indicators_for_bars(&self, bar: &Bar) -> Vec<SharedActorIndicator> {
        self.indicators.for_bars(bar)
    }

    pub(crate) fn handle_indicators_for_quote(&self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.indicators.handle_quote(quote)
    }

    pub(crate) fn handle_indicators_for_quotes(&self, quotes: &[QuoteTick]) -> anyhow::Result<()> {
        self.indicators.handle_quotes(quotes)
    }

    pub(crate) fn handle_indicators_for_trade(&self, trade: &TradeTick) -> anyhow::Result<()> {
        self.indicators.handle_trade(trade)
    }

    pub(crate) fn handle_indicators_for_trades(&self, trades: &[TradeTick]) -> anyhow::Result<()> {
        self.indicators.handle_trades(trades)
    }

    pub(crate) fn handle_indicators_for_bar(&self, bar: &Bar) -> anyhow::Result<()> {
        self.indicators.handle_bar(bar)
    }

    pub(crate) fn handle_indicators_for_bars(&self, bars: &[Bar]) -> anyhow::Result<()> {
        self.bar_warmup.handle_history(&self.indicators, bars)
    }

    /// Returns the memory address of this instance as a hexadecimal string.
    #[must_use]
    pub fn mem_address(&self) -> String {
        format!("{self:p}")
    }

    /// Returns the actors state.
    pub fn state(&self) -> ComponentState {
        self.state
    }

    /// Returns whether the actor is running and may run author hooks.
    ///
    /// Returns `false` while the actor handles a queued delivery admitted before its last
    /// lifecycle transition.
    pub fn is_running(&self) -> bool {
        self.state == ComponentState::Running && !self.stale_delivery
    }

    /// Returns the trader ID this actor is registered to.
    pub fn trader_id(&self) -> Option<TraderId> {
        self.trader_id
    }

    /// Returns the actors ID.
    pub fn actor_id(&self) -> ActorId {
        self.actor_id
    }

    fn default_actor_id() -> ActorId {
        ActorId::from(stringify!(DataActor))
    }

    /// Returns a UNIX nanoseconds timestamp from the actor's internal clock.
    pub fn timestamp_ns(&self) -> UnixNanos {
        self.clock_ref().timestamp_ns()
    }

    pub(super) fn clock_api(&self) -> ClockApi<'_> {
        let clock = self.clock.as_ref().unwrap_or_else(|| {
            panic!(
                "DataActor {} must be registered before calling `clock()` - trader_id: {:?}",
                self.actor_id, self.trader_id
            )
        });

        ClockApi::new(clock.as_ref())
    }

    fn clock_ref(&self) -> Ref<'_, dyn Clock> {
        self.clock
            .as_ref()
            .unwrap_or_else(|| {
                panic!(
                    "DataActor {} must be registered before calling `clock_ref()` - trader_id: {:?}",
                    self.actor_id, self.trader_id
                )
            })
            .borrow()
    }

    fn cache_api(&self) -> CacheApi<'_> {
        let cache = self.cache.as_ref().unwrap_or_else(|| {
            panic!(
                "DataActor {} must be registered before calling `cache()` - trader_id: {:?}",
                self.actor_id, self.trader_id
            )
        });

        CacheApi::new(cache.as_ref())
    }

    /// Register the data actor with a trader.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has already been registered with a trader
    /// or if the provided dependencies are invalid.
    pub fn register(
        &mut self,
        trader_id: TraderId,
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
    ) -> anyhow::Result<()> {
        if let Some(existing_trader_id) = self.trader_id {
            anyhow::bail!(
                "DataActor {} already registered with trader {existing_trader_id}",
                self.actor_id
            );
        }

        // Validate state, clock, cache, and message bus before mutating registration state
        let mut next_state = self.state;
        next_state.transition(&ComponentTrigger::Initialize)?;

        {
            let _timestamp = clock
                .try_borrow_mut()
                .map_err(|_| anyhow::anyhow!("Clock is already borrowed"))?
                .timestamp_ns();
        }

        {
            let _cache_borrow = cache
                .try_borrow()
                .map_err(|_| anyhow::anyhow!("Cache is already mutably borrowed"))?;
        }

        ensure_component_state_bus_available()?;

        #[cfg(feature = "python")]
        self.message_bus.register();

        self.trader_id = Some(trader_id);
        self.clock = Some(clock);
        self.cache = Some(cache);

        // Verify complete registration
        if !self.is_properly_registered() {
            anyhow::bail!(
                "DataActor {} registration incomplete - validation failed",
                self.actor_id
            );
        }

        log::debug!("Registered {} with trader {trader_id}", self.actor_id);
        Ok(())
    }

    /// Register an event type for warning log levels.
    pub fn register_warning_event(&mut self, event_type: &str) {
        self.warning_events.insert(event_type.to_string());
        log::debug!("Registered event type '{event_type}' for warning logs");
    }

    /// Deregister an event type from warning log levels.
    pub fn deregister_warning_event(&mut self, event_type: &str) {
        self.warning_events.remove(event_type);
        log::debug!("Deregistered event type '{event_type}' from warning logs");
    }

    /// Returns this component's shared Python message-bus state.
    #[cfg(feature = "python")]
    pub fn message_bus(&self) -> Rc<PyMessageBusScope> {
        Rc::clone(&self.message_bus)
    }

    pub fn is_registered(&self) -> bool {
        self.trader_id.is_some()
    }

    pub(crate) fn check_registered(&self) {
        assert!(
            self.is_registered(),
            "Actor has not been registered with a Trader"
        );
    }

    /// Validates registration state without panicking.
    fn is_properly_registered(&self) -> bool {
        self.trader_id.is_some() && self.clock.is_some() && self.cache.is_some()
    }

    pub(crate) fn send_data_cmd(&self, command: DataCommand) {
        if self.config.log_commands {
            log::info!("{CMD}{SEND} {command:?}");
        }

        let endpoint = MessagingSwitchboard::data_engine_queue_execute();
        msgbus::send_data_command(endpoint, command);
    }

    pub(crate) fn send_unsubscribe_cmd(
        &self,
        retained: Option<DataCommand>,
        fallback: DataCommand,
    ) {
        let Some(retained) = retained else {
            return;
        };

        let command = retained
            .into_unsubscribe(UUID4::new(), self.timestamp_ns())
            .unwrap_or(fallback);
        self.send_data_cmd(command);
    }

    /// Sends a shutdown command to the system with an optional reason.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered or has no trader ID.
    pub fn shutdown_system(&self, reason: Option<String>) {
        self.check_registered();

        // Checked registered before unwrapping trader ID
        let command = ShutdownSystem::new(
            self.trader_id().unwrap(),
            self.actor_id.inner(),
            reason,
            UUID4::new(),
            self.timestamp_ns(),
            None, // correlation_id
        );

        let topic = MessagingSwitchboard::shutdown_system_topic();
        msgbus::publish_any(topic, command.as_any());
    }

    /// Publishes `data` on the message bus under the topic derived from `data_type`.
    ///
    /// `data_type` is kept as an explicit parameter (rather than deriving it from
    /// `data.data_type`) to mirror the v1 Python `publish_data(data_type, data)` API and
    /// to allow callers to override the routing topic from the payload's intrinsic type.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn publish_data(&self, data_type: &DataType, data: &CustomData) {
        self.check_registered();
        publish_custom_data(data_type, data);
    }

    /// Publishes a [`Signal`] constructed from `name` and `value`, wrapped in [`CustomData`]
    /// so it is consumed by signal subscribers and by any `CustomData`-aware pipeline
    /// (for example the feather persistence writer).
    ///
    /// The topic mirrors the v1 Python scheme `data.Signal<TitleName>` so subscribers
    /// using either a specific name or the global wildcard are both notified.
    /// If `ts_event` is zero then the current clock timestamp is used.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn publish_signal(&self, name: &str, value: String, ts_event: UnixNanos) {
        let data = self.signal_data(name, value, ts_event);
        publish_custom_data(&data.data_type, &data);
    }

    /// Returns the [`Signal`] that [`publish_signal`](Self::publish_signal) publishes, wrapped
    /// in [`CustomData`].
    ///
    /// A caller that must not hold the actor while subscribers run builds the data here, ends
    /// its access, and then calls [`publish_custom_data`].
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    #[doc(hidden)]
    #[must_use]
    pub fn signal_data(&self, name: &str, value: String, ts_event: UnixNanos) -> CustomData {
        self.check_registered();

        let now = self.timestamp_ns();
        let ts_event = if ts_event.as_u64() == 0 {
            now
        } else {
            ts_event
        };

        let signal = Signal::new(Ustr::from(name), value, ts_event, now);

        let data_type = DataType::new(
            &format!(
                "Signal{}",
                nautilus_core::string::conversions::title_case(name)
            ),
            None,
            None,
        );

        CustomData::new(Arc::new(signal), data_type)
    }

    /// Adds the `synthetic` instrument to the cache.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if a synthetic with the same ID already exists or the backing reports
    /// a DeFi currency integrity error. Panics if the actor is not registered
    /// with a trader. // panics-doc-ok
    pub fn add_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()> {
        self.check_registered();

        let cache = self.cache_rc();
        if cache.borrow().synthetic(&synthetic.id).is_some() {
            anyhow::bail!("`synthetic` {} already exists", synthetic.id);
        }

        cache.borrow_mut().add_synthetic(synthetic)
    }

    /// Updates the `synthetic` instrument in the cache, replacing the existing entry.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if no synthetic with the same ID already exists or the backing reports
    /// a DeFi currency integrity error. Panics if the actor is not registered
    /// with a trader. // panics-doc-ok
    pub fn update_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()> {
        self.check_registered();

        let cache = self.cache_rc();
        if cache.borrow().synthetic(&synthetic.id).is_none() {
            anyhow::bail!("`synthetic` {} does not exist", synthetic.id);
        }

        cache.borrow_mut().add_synthetic(synthetic)
    }

    /// Subscribes the actor to data.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not properly registered.
    pub fn subscribe_data(
        &mut self,
        handler: ShareableMessageHandler,
        data_type: DataType,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) {
        assert!(
            self.is_properly_registered(),
            "DataActor {} is not properly registered - trader_id: {:?}, clock: {}, cache: {}",
            self.actor_id,
            self.trader_id,
            self.clock.is_some(),
            self.cache.is_some()
        );

        let mut topics = get_custom_subscription_topics(&data_type);

        let Some(topic) = topics.pop() else {
            return;
        };

        for alias in topics {
            self.add_subscription_any(alias, handler.clone(), None, None);
        }

        // If no client ID specified, just subscribe to the topic
        if client_id.is_none() {
            self.add_subscription_any(topic, handler, None, None);
            return;
        }

        let command = DataCommand::Subscribe(SubscribeCommand::Data(SubscribeCustomData {
            data_type,
            client_id,
            venue: None,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        }));

        if self.add_subscription_any(topic, handler, None, Some(command.clone())) {
            self.send_data_cmd(command);
        }
    }

    /// Subscribes the actor to signal.
    ///
    /// An empty `name` subscribes to every signal via the `data.Signal*` wildcard pattern.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn subscribe_signal(
        &mut self,
        handler: ShareableMessageHandler,
        name: &str,
        priority: Option<u32>,
    ) {
        self.check_registered();

        let pattern = get_signal_pattern(name);
        if self.topic_handlers.contains_key(&pattern) {
            log::warn!(
                "Actor {} attempted duplicate signal subscription to '{pattern}'",
                self.actor_id,
            );
            return;
        }

        self.topic_handlers.insert(
            pattern,
            Subscription {
                handler: handler.clone(),
                command: None,
            },
        );

        msgbus::subscribe_any(pattern, handler, priority);
    }

    /// Sets the component type reported in [`ComponentStateChanged`] events.
    #[doc(hidden)]
    pub fn set_component_type(&mut self, component_type: Ustr) {
        self.component_type = Some(component_type);
    }

    fn prepare_component_state_changed(
        &self,
        next_state: ComponentState,
        default_type: impl FnOnce() -> Ustr,
    ) -> anyhow::Result<Option<ComponentStateChanged>> {
        if next_state == ComponentState::PreInitialized {
            return Ok(None);
        }

        let Some(trader_id) = self.trader_id else {
            return Ok(None);
        };

        let Some(clock) = self.clock.as_ref() else {
            return Ok(None);
        };

        let ts_now = clock
            .try_borrow()
            .map_err(|_| anyhow::anyhow!("Clock is already mutably borrowed"))?
            .timestamp_ns();
        ensure_component_state_bus_available()?;

        let component_type = self.component_type.unwrap_or_else(default_type);

        Ok(Some(ComponentStateChanged::new(
            trader_id,
            self.actor_id.inner(),
            component_type,
            next_state,
            IndexMap::new(),
            UUID4::new(),
            ts_now,
            ts_now,
        )))
    }

    /// Registers a component state change subscription from the trait.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn subscribe_component_state(
        &mut self,
        handler: ShareableMessageHandler,
        component_id: Option<ComponentId>,
        priority: Option<u32>,
    ) {
        self.check_registered();

        let topic = MessagingSwitchboard::component_state_changed_pattern(component_id);
        self.add_subscription_any(topic, handler, priority, None);
    }

    /// Registers a queue state change subscription from the trait.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn subscribe_queue_state(
        &mut self,
        handler: ShareableMessageHandler,
        channel: Option<SystemChannel>,
        priority: Option<u32>,
    ) {
        self.check_registered();

        let topic = MessagingSwitchboard::queue_state_changed_pattern(channel);
        self.add_subscription_any(topic, handler, priority, None);
    }

    /// Registers a socket state change subscription from the trait.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn subscribe_socket_state(
        &mut self,
        handler: ShareableMessageHandler,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
        priority: Option<u32>,
    ) {
        self.check_registered();

        let topic = MessagingSwitchboard::socket_state_changed_pattern(client_id, endpoint);
        self.add_subscription_any(topic, handler, priority, None);
    }

    /// Subscribes the actor to quotes.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The list is empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list mixes client, synthetic, or spread quote routes.
    /// - The client is not external and `aggregate_spread_quotes` is neither null nor a boolean.
    /// - The route is spread and a setting is invalid for [`SpreadQuoteParams::from_params`].
    pub fn subscribe_quotes(
        &mut self,
        handler: TypedHandler<QuoteTick>,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let routing = quote_routing(
            &instrument_ids,
            client_id.as_ref(),
            params.as_ref(),
            &self.cache_ref(),
        )?;

        if routing == QuoteRouting::Spread {
            SpreadQuoteParams::from_params(params.as_ref())?;
        }

        let first_venue = instrument_ids[0].venue;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == first_venue)
            .then_some(first_venue);

        let command = SubscribeQuotes {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::with_capacity(command.instrument_ids.len());
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(*instrument_id);

            let topic = get_quotes_topic(*instrument_id);
            if self.add_quote_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::Quotes(member)),
            ) {
                acquired.push(*instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::Quotes(dispatch)));
        }

        Ok(())
    }

    /// Subscribes the actor to instruments.
    pub fn subscribe_instruments(
        &mut self,
        pattern: MStr<Pattern>,
        handler: TypedHandler<InstrumentAny>,
        venue: Venue,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) {
        self.check_registered();

        let command = DataCommand::Subscribe(SubscribeCommand::Instruments(SubscribeInstruments {
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        }));

        if self.add_instrument_subscription(pattern, handler, command.clone()) {
            self.send_data_cmd(command);
        }
    }

    /// Subscribes the actor to instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    pub fn subscribe_instrument(
        &mut self,
        handler: TypedHandler<InstrumentAny>,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        self.validate_subscription(&instrument_ids, client_id.as_ref())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeInstrument {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_instrument_topic(instrument_id);
            if self.add_instrument_subscription(
                topic.into(),
                handler,
                DataCommand::Subscribe(SubscribeCommand::Instrument(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::Instrument(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to book deltas.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    #[expect(clippy::too_many_arguments)]
    pub fn subscribe_book_deltas(
        &mut self,
        handler: TypedHandler<OrderBookDeltas>,
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        managed: bool,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        self.validate_subscription(&instrument_ids, client_id.as_ref())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeBookDeltas {
            instrument_ids,
            book_type,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            depth,
            managed,
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);
            let topic = if is_parent_subscription(command.params.as_ref()) {
                get_book_deltas_pattern(instrument_id)
            } else {
                get_book_deltas_topic(instrument_id).into()
            };

            if self.add_deltas_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::BookDeltas(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::BookDeltas(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to book depth.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    #[expect(clippy::too_many_arguments)]
    pub fn subscribe_book_depth(
        &mut self,
        handler: TypedHandler<OrderBookDepth>,
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        managed: bool,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        self.validate_subscription(&instrument_ids, client_id.as_ref())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeBookDepth {
            instrument_ids,
            book_type,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            depth,
            managed,
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);
            let topic = if is_parent_subscription(command.params.as_ref()) {
                get_book_depth_pattern(instrument_id)
            } else {
                get_book_depth_topic(instrument_id).into()
            };

            if self.add_depth_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::BookDepth(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::BookDepth(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to book snapshots.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    #[expect(clippy::too_many_arguments)]
    pub fn subscribe_book_at_interval(
        &mut self,
        handler: TypedHandler<OrderBook>,
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        depth: Option<NonZeroUsize>,
        interval_ms: NonZeroUsize,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        self.validate_subscription(&instrument_ids, client_id.as_ref())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeBookSnapshots {
            instrument_ids,
            book_type,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            depth,
            interval_ms,
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_book_snapshots_topic(instrument_id, interval_ms);
            if self.add_book_snapshot_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::BookSnapshots(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::BookSnapshots(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to trades.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The list is empty.
    /// - The IDs span venues without an explicit client.
    pub fn subscribe_trades(
        &mut self,
        handler: TypedHandler<TradeTick>,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut groups: IndexMap<Option<Venue>, Vec<InstrumentId>> = IndexMap::new();
        for id in instrument_ids {
            groups
                .entry(id.is_synthetic().then_some(id.venue))
                .or_default()
                .push(id);
        }

        let contexts = std::iter::repeat_n((handler, params), groups.len());
        for ((venue, ids), (handler, params)) in groups.into_iter().zip(contexts) {
            let venue = venue.or_else(|| {
                ids.iter()
                    .all(|id| id.venue == ids[0].venue)
                    .then_some(ids[0].venue)
            });

            let command = SubscribeTrades::new(
                ids,
                client_id,
                venue,
                UUID4::new(),
                self.timestamp_ns(),
                None,
                params,
            );

            let mut acquired = Vec::new();

            let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
            for (id, handler) in command.instrument_ids.iter().zip(handlers) {
                let member = command.with_instrument_ids(*id);

                let topic = get_trades_topic(*id);
                if self.add_trade_subscription(
                    topic,
                    handler,
                    DataCommand::Subscribe(SubscribeCommand::Trades(member)),
                ) {
                    acquired.push(*id);
                }
            }

            if !acquired.is_empty() {
                let dispatch = command.with_instrument_ids(acquired);
                self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::Trades(dispatch)));
            }
        }

        Ok(())
    }

    pub(super) fn bar_subscription_handler<T>(&self) -> TypedHandler<Bar>
    where
        T: DataActor + DataActorNative + Debug + 'static,
    {
        let actor_id = self.actor_id().inner();
        let warmup = self.bar_warmup.clone();
        let handler_id = Ustr::from(&UUID4::new().to_string());
        TypedHandler::from_with_id(handler_id, move |bar: &Bar| {
            let is_subscribed = || {
                let topic = get_bars_topic(bar.bar_type.standard());
                get_message_bus()
                    .borrow()
                    .router_bars
                    .is_subscribed_id(topic.into(), handler_id)
            };

            if !warmup.hold(bar, is_subscribed) {
                deliver_actor(actor_id, bar, "bar", T::handle_bar);
            }
        })
    }

    /// Subscribes the actor to bars for one or more full bar types.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The list is empty or spans venues without an explicit client.
    /// - A bar type fails [`ensure_valid_quote_bar_params`].
    #[expect(
        clippy::needless_pass_by_value,
        reason = "preserves the owned bar handler API"
    )]
    pub fn subscribe_bars(
        &mut self,
        handler: TypedHandler<Bar>,
        bar_types: impl IntoBarTypes,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let bar_types = bar_types.into_bar_types()?;
        ensure_routable_bar_types(&bar_types, client_id.is_some())?;

        for bar_type in &bar_types {
            ensure_valid_quote_bar_params(
                *bar_type,
                client_id.as_ref(),
                params.as_ref(),
                &self.cache_ref(),
            )?;
        }

        let first_venue = bar_types[0].instrument_id().venue;
        let venue = bar_types
            .iter()
            .all(|bt| bt.instrument_id().venue == first_venue)
            .then_some(first_venue);

        let command = SubscribeBars::new(
            bar_types,
            client_id,
            venue,
            UUID4::new(),
            self.timestamp_ns(),
            None,
            params,
        );

        let mut acquired = Vec::new();

        for bar_type in &command.bar_types {
            let member = command.with_bar_types(*bar_type);
            let topic = get_bars_topic(bar_type.standard());
            if self.add_bar_subscription(
                topic,
                handler.clone(),
                DataCommand::Subscribe(SubscribeCommand::Bars(member)),
            ) {
                acquired.push(*bar_type);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_bar_types(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::Bars(dispatch)));
        }

        Ok(())
    }

    /// Subscribes the actor to mark prices.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn subscribe_mark_prices(
        &mut self,
        handler: TypedHandler<MarkPriceUpdate>,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeMarkPrices {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_mark_price_topic(instrument_id);
            if self.add_mark_price_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::MarkPrices(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::MarkPrices(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to index prices.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn subscribe_index_prices(
        &mut self,
        handler: TypedHandler<IndexPriceUpdate>,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeIndexPrices {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_index_price_topic(instrument_id);
            if self.add_index_price_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::IndexPrices(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::IndexPrices(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to funding rates.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn subscribe_funding_rates(
        &mut self,
        handler: TypedHandler<FundingRateUpdate>,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeFundingRates {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_funding_rate_topic(instrument_id);
            if self.add_funding_rate_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::FundingRates(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::FundingRates(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to option greeks.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    pub fn subscribe_option_greeks(
        &mut self,
        handler: TypedHandler<OptionGreeks>,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        self.validate_subscription(&instrument_ids, client_id.as_ref())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeOptionGreeks {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_option_greeks_topic(instrument_id);
            if self.add_option_greeks_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::OptionGreeks(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::OptionGreeks(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to instrument status.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    pub fn subscribe_instrument_status(
        &mut self,
        handler: ShareableMessageHandler,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        self.validate_subscription(&instrument_ids, client_id.as_ref())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeInstrumentStatus {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_instrument_status_topic(instrument_id);
            if self.add_subscription_any(
                topic,
                handler,
                None,
                Some(DataCommand::Subscribe(SubscribeCommand::InstrumentStatus(
                    member,
                ))),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::InstrumentStatus(
                dispatch,
            )));
        }

        Ok(())
    }

    /// Subscribes the actor to instrument close.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    /// - The client is not external and the list contains multiple IDs with a synthetic member.
    pub fn subscribe_instrument_close(
        &mut self,
        handler: ShareableMessageHandler,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        self.validate_subscription(&instrument_ids, client_id.as_ref())?;
        let venue = instrument_ids
            .iter()
            .all(|id| id.venue == instrument_ids[0].venue)
            .then_some(instrument_ids[0].venue);

        let command = SubscribeInstrumentClose {
            instrument_ids,
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        };

        let mut acquired = Vec::new();
        let handlers = std::iter::repeat_n(handler, command.instrument_ids.len());
        for (&instrument_id, handler) in command.instrument_ids.iter().zip(handlers) {
            let member = command.with_instrument_ids(instrument_id);

            let topic = get_instrument_close_topic(instrument_id);
            if self.add_instrument_close_subscription(
                topic,
                handler,
                DataCommand::Subscribe(SubscribeCommand::InstrumentClose(member)),
            ) {
                acquired.push(instrument_id);
            }
        }

        if !acquired.is_empty() {
            let dispatch = command.with_instrument_ids(acquired);
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::InstrumentClose(
                dispatch,
            )));
        }

        Ok(())
    }

    fn validate_subscription(
        &self,
        instrument_ids: &[InstrumentId],
        client_id: Option<&ClientId>,
    ) -> anyhow::Result<()> {
        ensure_routable_instrument_ids(instrument_ids, client_id.is_some())?;
        ensure_subscription_routes(instrument_ids, client_id, &self.cache_ref())
    }

    /// Subscribes the actor to option chain snapshots.
    ///
    /// Repeated subscriptions to the same series retain the first configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the snapshot interval is zero or the Greeks convention parameter
    /// is invalid.
    #[expect(
        clippy::too_many_arguments,
        reason = "subscription command mirrors the option chain request fields"
    )]
    pub fn subscribe_option_chain(
        &mut self,
        topic: MStr<Topic>,
        handler: TypedHandler<OptionChainSlice>,
        series_id: OptionSeriesId,
        strike_range: StrikeRange,
        snapshot_interval_ms: Option<u64>,
        client_id: Option<ClientId>,
        leg_source: OptionChainLegSource,
        atm_reference: Option<OptionChainReference>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();

        let mut subscribe = SubscribeOptionChain::new(
            series_id,
            strike_range,
            snapshot_interval_ms,
            UUID4::new(),
            self.timestamp_ns(),
            client_id,
            Some(series_id.venue),
            params,
        )?;

        subscribe.leg_source = leg_source;
        subscribe.atm_reference = atm_reference;

        if self.add_option_chain_subscription(topic, handler, subscribe.clone()) {
            self.send_data_cmd(DataCommand::Subscribe(SubscribeCommand::OptionChain(
                subscribe,
            )));
        }

        Ok(())
    }

    /// Unsubscribes the actor from data.
    pub fn unsubscribe_data(
        &mut self,
        data_type: DataType,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) {
        self.check_registered();

        let mut retained = None;

        for topic in get_custom_subscription_topics(&data_type) {
            if let Some(command) = self.remove_subscription_any(topic) {
                retained = Some(command);
            }
        }

        if client_id.is_none() && retained.is_none() {
            return;
        }

        let command = UnsubscribeCommand::Data(UnsubscribeCustomData {
            data_type,
            client_id,
            venue: None,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        });

        self.send_unsubscribe_cmd(retained, DataCommand::Unsubscribe(command));
    }

    /// Unsubscribes the actor from signals.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn unsubscribe_signal(&mut self, name: &str) {
        self.check_registered();

        let pattern = get_signal_pattern(name);
        if let Some(subscription) = self.topic_handlers.remove(&pattern) {
            msgbus::unsubscribe_any(pattern, &subscription.handler);
        } else {
            log::warn!(
                "Actor {} attempted to unsubscribe from signal pattern '{pattern}' when not subscribed",
                self.actor_id,
            );
        }
    }

    /// Unsubscribes from component state changes.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn unsubscribe_component_state(&mut self, component_id: Option<ComponentId>) {
        self.check_registered();

        let topic = MessagingSwitchboard::component_state_changed_pattern(component_id);
        let _ = self.remove_subscription_any(topic);
    }

    /// Unsubscribes from queue state changes.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn unsubscribe_queue_state(&mut self, channel: Option<SystemChannel>) {
        self.check_registered();

        let topic = MessagingSwitchboard::queue_state_changed_pattern(channel);
        let _ = self.remove_subscription_any(topic);
    }

    /// Unsubscribes from socket state changes.
    ///
    /// # Panics
    ///
    /// Panics if the actor is not registered with a trader.
    pub fn unsubscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
    ) {
        self.check_registered();

        let topic = MessagingSwitchboard::socket_state_changed_pattern(client_id, endpoint);
        let _ = self.remove_subscription_any(topic);
    }

    /// Unsubscribes the actor from instruments.
    pub fn unsubscribe_instruments(
        &mut self,
        venue: Venue,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) {
        self.check_registered();

        let pattern = get_instruments_pattern(venue);
        let retained = self.remove_instrument_subscription(pattern);

        let command = UnsubscribeCommand::Instruments(UnsubscribeInstruments {
            client_id,
            venue,
            command_id: UUID4::new(),
            ts_init: self.timestamp_ns(),
            correlation_id: None,
            params,
        });

        self.send_unsubscribe_cmd(retained, DataCommand::Unsubscribe(command));
    }

    /// Unsubscribes the actor from instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_instrument(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_instrument_topic(instrument_id);
            if let Some(command) = self.remove_instrument_subscription(topic.into()) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from book deltas.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "preserves the instrument unsubscribe API"
    )]
    pub fn unsubscribe_book_deltas(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = if is_parent_subscription(params.as_ref()) {
                get_book_deltas_pattern(instrument_id)
            } else {
                get_book_deltas_topic(instrument_id).into()
            };

            if let Some(command) = self.remove_deltas_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from book depth snapshots.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "preserves the instrument unsubscribe API"
    )]
    pub fn unsubscribe_book_depth(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = if is_parent_subscription(params.as_ref()) {
                get_book_depth_pattern(instrument_id)
            } else {
                get_book_depth_topic(instrument_id).into()
            };

            if let Some(command) = self.remove_depth_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from book snapshots at interval.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_book_at_interval(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        interval_ms: NonZeroUsize,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_book_snapshots_topic(instrument_id, interval_ms);
            if let Some(command) = self.remove_book_snapshot_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from quotes.
    ///
    /// Groups releases by acquisition and assigns a unique ID to each emitted command.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The list is empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();
        for instrument_id in instrument_ids {
            retained.extend(self.remove_quote_subscription(get_quotes_topic(instrument_id)));
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from trades using each instrument's retained route.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The list is empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_trades(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();
        for instrument_id in instrument_ids {
            retained.extend(self.remove_trade_subscription(get_trades_topic(instrument_id)));
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    fn release_subscriptions(&self, retained: Vec<DataCommand>) {
        let ts_init = self.timestamp_ns();
        let mut releases = IndexMap::new();

        for retained in retained {
            let DataCommand::Subscribe(subscribe) = &retained else {
                unreachable!("instrument subscriptions retain a subscribe command");
            };

            let acquisition_id = subscribe.command_id();

            let Some(DataCommand::Unsubscribe(command)) =
                retained.into_unsubscribe(acquisition_id, ts_init)
            else {
                unreachable!("instrument subscriptions retain a subscribe command");
            };

            releases
                .entry(acquisition_id)
                .or_insert_with(Vec::new)
                .push(command);
        }

        for group in releases.into_values() {
            for command in UnsubscribeCommand::group(group) {
                let command_id = UUID4::new();

                let command = match command {
                    UnsubscribeCommand::Instrument(command) => {
                        UnsubscribeCommand::Instrument(UnsubscribeInstrument {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::BookDeltas(command) => {
                        UnsubscribeCommand::BookDeltas(UnsubscribeBookDeltas {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::BookDepth(command) => {
                        UnsubscribeCommand::BookDepth(UnsubscribeBookDepth {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::BookSnapshots(command) => {
                        UnsubscribeCommand::BookSnapshots(UnsubscribeBookSnapshots {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::Quotes(command) => {
                        UnsubscribeCommand::Quotes(UnsubscribeQuotes {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::Trades(command) => {
                        UnsubscribeCommand::Trades(UnsubscribeTrades {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::Bars(command) => {
                        UnsubscribeCommand::Bars(UnsubscribeBars {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::MarkPrices(command) => {
                        UnsubscribeCommand::MarkPrices(UnsubscribeMarkPrices {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::IndexPrices(command) => {
                        UnsubscribeCommand::IndexPrices(UnsubscribeIndexPrices {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::FundingRates(command) => {
                        UnsubscribeCommand::FundingRates(UnsubscribeFundingRates {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::InstrumentStatus(command) => {
                        UnsubscribeCommand::InstrumentStatus(UnsubscribeInstrumentStatus {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::InstrumentClose(command) => {
                        UnsubscribeCommand::InstrumentClose(UnsubscribeInstrumentClose {
                            command_id,
                            ..command
                        })
                    }
                    UnsubscribeCommand::OptionGreeks(command) => {
                        UnsubscribeCommand::OptionGreeks(UnsubscribeOptionGreeks {
                            command_id,
                            ..command
                        })
                    }
                    _ => unreachable!("instrument releases retain instrument commands"),
                };

                self.send_data_cmd(DataCommand::Unsubscribe(command));
            }
        }
    }

    /// Unsubscribes the actor from bars using each type's retained route.
    ///
    /// # Errors
    ///
    /// Returns an error if the list is empty or spans venues without an explicit client.
    pub fn unsubscribe_bars(
        &mut self,
        bar_types: impl IntoBarTypes,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let bar_types = bar_types.into_bar_types()?;
        ensure_routable_bar_types(&bar_types, client_id.is_some())?;
        // A composite bar type receives the bars of its standard bar type
        for bar_type in &bar_types {
            self.bar_warmup.drop_held(bar_type.standard());
        }
        let retained = bar_types
            .into_iter()
            .filter_map(|bar_type| self.remove_bar_subscription(bar_type))
            .collect();
        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from mark prices.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_mark_prices(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_mark_price_topic(instrument_id);
            if let Some(command) = self.remove_mark_price_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from index prices.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_index_prices(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_index_price_topic(instrument_id);
            if let Some(command) = self.remove_index_price_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from funding rates.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_funding_rates(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_funding_rate_topic(instrument_id);
            if let Some(command) = self.remove_funding_rate_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from option greeks.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_option_greeks(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_option_greeks_topic(instrument_id);
            if let Some(command) = self.remove_option_greeks_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from instrument status.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_instrument_status(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_instrument_status_topic(instrument_id);
            if let Some(command) = self.remove_subscription_any(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from instrument close.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The IDs are empty.
    /// - The IDs span venues without an explicit client.
    pub fn unsubscribe_instrument_close(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        _params: Option<Params>,
    ) -> anyhow::Result<()> {
        self.check_registered();
        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        let mut retained = Vec::new();

        for instrument_id in instrument_ids {
            let topic = get_instrument_close_topic(instrument_id);
            if let Some(command) = self.remove_instrument_close_subscription(topic) {
                retained.push(command);
            }
        }

        self.release_subscriptions(retained);
        Ok(())
    }

    /// Unsubscribes the actor from option chain snapshots.
    pub fn unsubscribe_option_chain(
        &mut self,
        series_id: OptionSeriesId,
        client_id: Option<ClientId>,
    ) {
        self.check_registered();

        let topic = get_option_chain_topic(series_id);
        let retained = self.remove_option_chain_subscription(topic);

        let command = UnsubscribeCommand::OptionChain(UnsubscribeOptionChain::new(
            series_id,
            UUID4::new(),
            self.timestamp_ns(),
            client_id,
            Some(series_id.venue),
        ));

        self.send_unsubscribe_cmd(retained, DataCommand::Unsubscribe(command));
    }

    /// Requests data for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    pub fn request_data(
        &self,
        data_type: DataType,
        client_id: ClientId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::Data(RequestCustomData {
            client_id,
            data_type,
            start,
            end,
            limit,
            request_id,
            ts_init: self.timestamp_ns(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests instrument for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    pub fn request_instrument(
        &self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::Instrument(RequestInstrument {
            instrument_ids,
            start,
            end,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests instruments for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    pub fn request_instruments(
        &self,
        venue: Option<Venue>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::Instruments(RequestInstruments {
            venue,
            start,
            end,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests book snapshot for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    pub fn request_book_snapshot(
        &self,
        instrument_ids: impl IntoInstrumentIds,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;

        let request_id = UUID4::new();

        let command = RequestCommand::BookSnapshot(RequestBookSnapshot {
            instrument_ids,
            depth,
            client_id,
            request_id,
            ts_init: self.timestamp_ns(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests book deltas for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    pub fn request_book_deltas(
        &self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::BookDeltas(RequestBookDeltas {
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Sends a request for historical book depth.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    pub fn request_book_depth(
        &self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::BookDepth(RequestBookDepth {
            instrument_ids,
            start,
            end,
            limit,
            depth,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests quotes for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    pub fn request_quotes(
        &self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        anyhow::ensure!(
            instrument_ids.len() == 1 || limit.is_none(),
            "A record limit is unsupported for multi-instrument quotes requests",
        );

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::Quotes(RequestQuotes {
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests trades for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    pub fn request_trades(
        &self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;
        anyhow::ensure!(
            instrument_ids.len() == 1 || limit.is_none(),
            "A record limit is unsupported for multi-instrument trades requests",
        );

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::Trades(RequestTrades {
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests bars for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    pub fn request_bars(
        &self,
        bar_types: impl IntoBarTypes,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let bar_types = bar_types.into_bar_types()?;
        ensure_routable_bar_types(&bar_types, client_id.is_some())?;
        for bar_type in &bar_types {
            anyhow::ensure!(
                bar_type.is_standard(),
                "Composite bar types are not supported for `request_bars`, was {bar_type}; \
                 request aggregation via the `bar_types` params instead",
            );
        }

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();
        let update_subscriptions = params
            .as_ref()
            .and_then(|params| params.get_bool("update_subscriptions"))
            .unwrap_or(false);
        let held_bar_types: Vec<_> = bar_types
            .iter()
            .copied()
            .filter(|bar_type| update_subscriptions && bar_type.spec().is_time_aggregated())
            .collect();

        let command = RequestCommand::Bars(RequestBars {
            bar_types,
            start,
            end,
            limit,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        if !held_bar_types.is_empty()
            && let Some(client_id) = client_id
            && self.cache_ref().is_external_data_client(&client_id)
        {
            anyhow::bail!(
                "Bar warmup requires historical data, external client {client_id} only streams live data"
            );
        }
        self.bar_warmup.check_open(&held_bar_types)?;
        self.register_request_handler(command.request_id(), handler)?;
        self.bar_warmup.open(request_id, held_bar_types);

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    /// Requests funding rates for the actor.
    ///
    /// # Errors
    ///
    /// Returns an error if input parameters are invalid.
    #[expect(clippy::too_many_arguments)]
    pub fn request_funding_rates(
        &self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<UUID4> {
        self.check_registered();

        let instrument_ids = instrument_ids.into_instrument_ids()?;
        ensure_routable_instrument_ids(&instrument_ids, client_id.is_some())?;

        let now = self.clock_ref().utc_now();
        check_timestamps(now, start, end)?;

        let request_id = UUID4::new();

        let command = RequestCommand::FundingRates(RequestFundingRates {
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            request_id,
            ts_init: now.into(),
            params,
        });

        self.register_request_handler(command.request_id(), handler)?;

        self.send_data_cmd(DataCommand::Request(command));

        Ok(request_id)
    }

    fn register_request_handler(
        &self,
        request_id: &UUID4,
        handler: TypedHandler<DataResponseEnvelope>,
    ) -> anyhow::Result<()> {
        get_message_bus()
            .borrow_mut()
            .register_response_handler(request_id, handler)?;
        self.requests.borrow_mut().register(*request_id);
        Ok(())
    }

    /// Returns whether this actor is awaiting completion of a request.
    #[must_use]
    pub fn is_pending_request(&self, request_id: &UUID4) -> bool {
        self.requests.borrow().is_pending(request_id)
    }

    /// Returns the IDs of this actor's pending historical requests and groups in unspecified order.
    #[must_use]
    pub fn pending_requests(&self) -> Vec<UUID4> {
        self.requests.borrow().pending()
    }

    pub(crate) fn register_request_group(
        &self,
        request_ids: Vec<UUID4>,
        request_id: Option<UUID4>,
        handler: Option<TypedHandler<DataResponseEnvelope>>,
    ) -> anyhow::Result<UUID4> {
        self.requests
            .borrow_mut()
            .register_group(request_ids, request_id, handler)
    }

    pub(crate) fn begin_response(&self, request_id: &UUID4) -> Option<ResponseScope> {
        if self.bar_warmup.defers_failure(request_id) {
            return None;
        }
        self.requests.borrow().begin(request_id)
    }

    #[cfg(feature = "python")]
    pub(crate) fn is_response_current(&self, scope: &ResponseScope) -> bool {
        self.requests.borrow().is_current(scope)
    }

    pub(crate) fn complete_request(
        &self,
        response: &DataResponseEnvelope,
        scope: &ResponseScope,
    ) -> bool {
        if response.completed() && self.bar_warmup.defers_failure(response.correlation_id()) {
            return false;
        }

        if !self.requests.borrow_mut().complete(response, scope) {
            return false;
        }

        self.bar_warmup.complete(response);
        true
    }

    #[cfg(feature = "python")]
    pub(crate) fn bar_warmup(&self) -> &BarWarmupBuffer {
        &self.bar_warmup
    }

    // Ready groups wait for the queued replay of the bars that completed requests released
    pub(crate) fn next_group_response(
        &self,
    ) -> Option<(
        DataResponseEnvelope,
        Option<TypedHandler<DataResponseEnvelope>>,
    )> {
        if self.bar_warmup.replay_queued() {
            return None;
        }
        self.requests.borrow_mut().next_group_response()
    }

    #[cfg(feature = "python")]
    pub(crate) fn groups_await_replay(&self) -> bool {
        self.bar_warmup.replay_queued() && self.requests.borrow().has_ready_groups()
    }

    // Returns whether groups that await the last queued replay need a group step behind it
    #[cfg(feature = "python")]
    pub(crate) fn claim_group_step(&self) -> bool {
        let Some(registration) = registration_identity(&self.actor_id.inner()) else {
            return false;
        };
        let replayed_through = self.bar_warmup.replayed_through();
        self.requests
            .borrow_mut()
            .claim_group_step(replayed_through, registration)
    }

    // Returns the handlers of the cleared requests, whose destruction can run author code
    fn clear_pending_requests(&self) -> Vec<TypedHandler<DataResponseEnvelope>> {
        self.bar_warmup.clear();
        let (ids, mut handlers) = self.requests.borrow_mut().clear();
        let bus = get_message_bus();
        let mut bus = bus.borrow_mut();
        handlers.extend(ids.iter().filter_map(|id| bus.take_response_handler(id)));
        handlers
    }

    /// Sends a fire-and-observe reconnect command.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is not registered, the endpoint label is invalid, the live
    /// runner is unavailable, or the command channel is closed.
    #[cfg(feature = "live")]
    pub fn reconnect_socket(&self, client_id: ClientId, endpoint: &str) -> anyhow::Result<()> {
        let endpoint = socket_endpoint(endpoint)?;

        if !self.is_properly_registered() {
            anyhow::bail!(
                "Actor {} has not been registered with a Trader",
                self.actor_id
            );
        }

        let sender = try_get_system_command_sender()
            .ok_or_else(|| anyhow::anyhow!("Live runner system command channel is unavailable"))?;
        let trader_id = self
            .trader_id
            .ok_or_else(|| anyhow::anyhow!("Actor {} has no trader ID", self.actor_id))?;
        let command = ReconnectSocket::new(trader_id, client_id, endpoint, self.timestamp_ns());
        sender
            .send(SystemCommand::ReconnectSocket(command))
            .map_err(|_| anyhow::anyhow!("Live runner system command channel is closed"))?;
        Ok(())
    }

    #[cfg(test)]
    pub fn quote_handler_count(&self) -> usize {
        self.quote_handlers.len()
    }

    #[cfg(test)]
    pub fn trade_handler_count(&self) -> usize {
        self.trade_handlers.len()
    }

    #[cfg(test)]
    pub fn bar_handler_count(&self) -> usize {
        self.bar_handlers.len()
    }

    #[cfg(test)]
    pub fn deltas_handler_count(&self) -> usize {
        self.deltas_handlers.len()
    }

    #[cfg(test)]
    pub fn depth_handler_count(&self) -> usize {
        self.depth_handlers.len()
    }

    #[cfg(test)]
    pub fn has_quote_handler(&self, topic: &str) -> bool {
        self.quote_handlers
            .contains_key(&MStr::<Topic>::from(topic))
    }

    #[cfg(test)]
    pub fn has_trade_handler(&self, topic: &str) -> bool {
        self.trade_handlers
            .contains_key(&MStr::<Topic>::from(topic))
    }

    #[cfg(test)]
    pub fn has_bar_handler(&self, topic: &str) -> bool {
        self.bar_handlers.contains_key(&MStr::<Topic>::from(topic))
    }

    #[cfg(test)]
    pub fn has_deltas_handler(&self, pattern: &str) -> bool {
        self.deltas_handlers
            .contains_key(&MStr::<Pattern>::from(pattern))
    }

    #[cfg(test)]
    pub fn has_depth_handler(&self, pattern: &str) -> bool {
        self.depth_handlers
            .contains_key(&MStr::<Pattern>::from(pattern))
    }
}

impl DataActorNative for DataActorCore {
    fn core(&self) -> &DataActorCore {
        self
    }

    fn core_mut(&mut self) -> &mut DataActorCore {
        self
    }
}

fn deliver_component_state_sync<T>(
    actor_id: Ustr,
    expected_owner: &Rc<SubscriptionOwner>,
    event: &ComponentStateChanged,
) where
    T: DataActor + DataActorNative + Debug + 'static,
{
    let Some(actor_rc) = get_actor(&actor_id) else {
        log::error!("Actor {actor_id} not found for component state change handling");
        return;
    };

    let address = Rc::as_ptr(&actor_rc).cast::<()>();
    if is_active_component(address) {
        return;
    }

    let detached = {
        let _lifecycle_step = LifecycleStepGuard::enter();
        with_component_borrow(actor_id, |acquired| {
            if !acquired {
                return None;
            }

            match ActorGuard::<T>::acquire(actor_rc) {
                Ok(mut actor) => {
                    if !actor.core().subscription_handle.matches(expected_owner) {
                        return None;
                    }

                    actor
                        .core()
                        .subscription_handle
                        .bind_registration(&actor_id, address);

                    if let Some(hook) = actor.detached_component_state_hook(event) {
                        return Some(hook);
                    }

                    T::handle_component_state(&mut actor, event);
                    None
                }
                Err(ActorAccessError::Busy) => None,
                Err(ActorAccessError::WrongType { .. } | ActorAccessError::Missing) => {
                    if expected_owner.registration.borrow().is_some() {
                        log::error!(
                            "Actor {actor_id} not found for component state change handling"
                        );
                    }

                    None
                }
            }
        })
    };

    if let Some(hook) = detached
        && let Err(e) = hook()
    {
        log_error(&e);
    }
}

pub(super) fn deliver_actor<T, E>(actor_id: Ustr, event: &E, route: &str, handler: fn(&mut T, &E))
where
    T: DataActor + DataActorNative + Debug + 'static,
    E: Payload,
{
    if !deliver(actor_id, event, handler) {
        log::error!("Actor {actor_id} not found for {route} handling");
    }
}

/// Publishes `data` on the custom data topic of `data_type`.
#[doc(hidden)]
pub fn publish_custom_data(data_type: &DataType, data: &CustomData) {
    let topic = get_custom_topic(data_type);
    msgbus::publish_any(topic, data);
}

/// Delivers `event` to the registered actor `actor_id` through `handler`.
///
/// Synchronous delivery, the default, runs `handler` before returning. When the hosting runtime
/// selects queued delivery, this copies `event` and runs `handler` at a later callback drain. A
/// Python component does not run `handler` under queued delivery: it queues the steps of its hooks
/// through [`DataActor::queue`].
///
/// Returns `false` when no actor is registered under `actor_id`, so the caller can log the
/// missing destination under its own log target. Synchronous delivery also returns `false` for
/// an actor of another type. Queued delivery returns `true` for one and latches an invalid
/// destination failure at the drain. `true` means only that the caller has no missing
/// destination to report: queued delivery can still reject or drop the event.
#[doc(hidden)]
#[must_use]
pub fn deliver<T, E>(actor_id: Ustr, event: &E, handler: fn(&mut T, &E)) -> bool
where
    T: DataActor + DataActorNative + Debug + 'static,
    E: Payload,
{
    if !queued() {
        let Some(actor_rc) = get_actor(&actor_id) else {
            return false;
        };

        if is_component_busy_sync(Rc::as_ptr(&actor_rc).cast::<()>()) {
            log::debug!("Skipping synchronous delivery to busy component {actor_id}");
            return true;
        }

        let _lifecycle_step = LifecycleStepGuard::enter();

        {
            let Some(mut actor) = try_get_actor_unchecked::<T>(&actor_id) else {
                return false;
            };

            let _active = ActiveComponentGuard::enter(std::ptr::from_ref(&*actor).cast::<()>());
            handler(&mut actor, event);
        }

        return true;
    }

    T::queue(actor_id, event, handler)
}

/// Queues the bars released by completed `update_subscriptions` requests under queued delivery.
/// Each replayed bar counts as one callback delivery.
///
/// Synchronous delivery replays them in [`handle_released_bars`].
pub(crate) fn queue_released_bars<T>(actor: &T)
where
    T: DataActor + DataActorNative + Component + Debug + 'static,
{
    if !queued() {
        return;
    }
    let actor_id = actor.core().actor_id().inner();

    if let Some(replay) = actor.core().bar_warmup.queue_replay() {
        T::queue(actor_id, &replay, handle_released_bar::<T>);
    }
}

// Delivers a replayed bar while it is still the next bar to replay, then the groups that waited
// for the replay once it ends
fn handle_released_bar<T>(actor: &mut T, replay: &BarReplay)
where
    T: DataActor + DataActorNative + Component + ?Sized,
{
    if let Some((bar, current)) = actor.core().bar_warmup.begin_replay(replay) {
        let stale = actor.core().stale_delivery;
        if !current {
            actor.core_mut().stale_delivery = true;
        }
        actor.handle_bar(&bar);
        actor.core().bar_warmup.finish_replay(replay);

        // The groups below see the staleness of this callback, not of the bar
        actor.core_mut().stale_delivery = stale;
    }

    actor.drain_request_groups();
}

/// Delivers to `actor` the live bars its completed `update_subscriptions` requests released
/// that have no replay queued.
///
/// A bar that arrived before the actor's last lifecycle transition skips author hooks, like a
/// queued delivery admitted before it.
pub(crate) fn handle_released_bars<T>(actor: &mut T)
where
    T: DataActor + DataActorNative + Component + ?Sized,
{
    while let Some((bar, current, _replay)) = actor.core().bar_warmup.next_released() {
        actor.core_mut().stale_delivery = !current;
        StaleDelivery(&mut *actor).0.handle_bar(&bar);
    }
}

// Clears the stale flag when the handler returns or unwinds
struct StaleDelivery<'a, T: DataActorNative + ?Sized>(&'a mut T);

impl<T: DataActorNative + ?Sized> Drop for StaleDelivery<'_, T> {
    fn drop(&mut self) {
        self.0.core_mut().stale_delivery = false;
    }
}

struct Queued<T, E> {
    event: E,
    handler: fn(&mut T, &E),
}

fn check_timestamps(
    now: Timestamp,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
) -> anyhow::Result<()> {
    if let Some(start) = start {
        check_predicate_true(start <= now, "start was > now")?;
    }

    if let Some(end) = end {
        check_predicate_true(end <= now, "end was > now")?;
    }

    if let (Some(start), Some(end)) = (start, end) {
        check_predicate_true(start <= end, "start was > end")?;
    }

    Ok(())
}

pub(crate) fn log_error(e: &anyhow::Error) {
    log::error!("{e}");
}

pub(crate) fn log_not_running<T>(msg: &T)
where
    T: Debug,
{
    log::trace!("Received message when not running - skipping {msg:?}");
}

pub(crate) fn log_received<T>(msg: &T)
where
    T: Debug,
{
    log::debug!("{RECV} {msg:?}");
}

fn log_received_bulk(kind: &str, correlation_id: &UUID4, records: usize) {
    log::debug!("{RECV} {kind} correlation_id={correlation_id} records={records}");
}
