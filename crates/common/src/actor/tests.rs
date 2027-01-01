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
    cell::{Cell, RefCell, UnsafeCell},
    collections::BTreeMap,
    num::NonZeroUsize,
    rc::Rc,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use ahash::AHashSet;
use bytes::Bytes;
use indexmap::IndexMap;
use log::LevelFilter;
use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos};
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, BarType, BookOrder, CustomData, DataType, FundingRateUpdate, GreeksData, HasTsInit,
        IndexPriceUpdate, InstrumentStatus, MarkPriceUpdate, OrderBookDelta, OrderBookDeltas,
        OrderBookDepth, QuoteTick, TradeTick,
        close::InstrumentClose,
        custom::CustomDataTrait,
        greeks::OptionGreekValues,
        option_chain::{
            OptionChainLegSource, OptionChainReference, OptionChainSlice, OptionGreeks, StrikeRange,
        },
        stubs::*,
    },
    enums::{
        BookAction, BookType, GreeksConvention, OrderSide, OrderType, PositionSide, PriceType,
    },
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, ComponentId, ExecAlgorithmId, InstrumentId,
        OptionSeriesId, OrderListId, PositionId, StrategyId, Symbol, TraderId, Venue, VenueOrderId,
    },
    instruments::{CurrencyPair, Instrument, InstrumentAny, SyntheticInstrument, stubs::*},
    orderbook::{OrderBook, own::OwnOrderBook},
    orders::{Order, OrderAny, OrderList, builder::OrderTestBuilder},
    position::Position,
    stubs::TestDefault,
    types::{Currency, Price, Quantity},
};
use rstest::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Serialize;
use ustr::Ustr;
#[cfg(feature = "defi")]
use {
    alloy_primitives::{Address, I256, U160, U256},
    nautilus_model::defi::{
        Block, Blockchain, Dex, DexType, Pool, PoolFeeCollect, PoolFlash, PoolIdentifier,
        PoolLiquidityUpdate, PoolLiquidityUpdateType, PoolProfiler, PoolSwap, SharedChain,
        SharedDex, Token, chain::chains, dex::AmmType,
    },
};

#[cfg(feature = "defi")]
use super::storage::Payload;
use super::{
    Actor, DataActor, DataActorCore, DataActorNative, binding::subscribe_quotes_native,
    data_actor::DataActorConfig, indicators::ActorIndicator,
};
use crate::{
    actor::{
        QueuedCallbackScope, callback_failure, drain_callbacks,
        registry::{
            ActorEntry, ActorRef, deregister_actor, get_actor, get_actor_unchecked, register_actor,
        },
    },
    cache::Cache,
    clock::{Clock, VirtualClock},
    component::{
        Component, ComponentAccessError, register_component_actor, start_component, stop_component,
    },
    enums::ComponentState,
    logging::{
        arm_shutdown_on_error, disarm_shutdown_on_error, logger::LogGuard, logging_is_initialized,
        take_shutdown_on_error_trigger,
    },
    messages::{
        data::{
            BarsResponse, BookDeltasResponse, BookDepthResponse, BookResponse, CustomDataResponse,
            DataCommand, DataResponse, DataResponseEnvelope, FundingRatesResponse,
            InstrumentResponse, InstrumentsResponse, PARAMS_IS_PARENT, QuotesResponse,
            RequestCommand, SubscribeCommand, TradesResponse, UnsubscribeCommand,
        },
        system::{
            ComponentStateChanged, QueueCondition, QueueState, QueueStateChanged, SocketState,
            SocketStateChanged,
        },
    },
    msgbus::{
        self, MessageBus, ShareableMessageHandler, TypedHandler, TypedIntoHandler, get_message_bus,
        stubs::get_typed_into_message_saving_handler,
        switchboard::{
            MessagingSwitchboard, get_bars_topic, get_book_deltas_topic, get_book_depth_topic,
            get_book_snapshots_topic, get_custom_topic, get_funding_rate_topic,
            get_index_price_topic, get_instrument_close_topic, get_instrument_status_topic,
            get_instrument_topic, get_mark_price_topic, get_option_greeks_topic, get_quotes_topic,
            get_trades_topic,
        },
    },
    nautilus_actor,
    runner::{
        SyncDataCommandSender, SystemChannel, data_cmd_queue_is_empty, drain_data_cmd_queue,
        get_data_cmd_sender, set_data_cmd_sender,
    },
    signal::Signal,
    testing::init_logger_for_testing,
    timer::TimeEvent,
};
#[cfg(feature = "defi")]
use crate::{
    defi::switchboard::{
        get_defi_blocks_topic, get_defi_collect_topic, get_defi_flash_topic,
        get_defi_liquidity_topic, get_defi_pool_swaps_topic, get_defi_pool_topic,
    },
    messages::defi::{DefiSubscribeCommand, DefiUnsubscribeCommand},
};
#[cfg(feature = "live")]
use crate::{live::runner::replace_system_command_sender, messages::SystemCommand};

/// Minimal custom data type for actor tests.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct TestActorCustomData {
    label: String,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
}

impl HasTsInit for TestActorCustomData {
    fn ts_init(&self) -> UnixNanos {
        self.ts_init
    }
}

impl CustomDataTrait for TestActorCustomData {
    fn type_name(&self) -> &'static str {
        "TestActorCustomData"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn ts_event(&self) -> UnixNanos {
        self.ts_event
    }

    fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    fn clone_arc(&self) -> Arc<dyn CustomDataTrait> {
        Arc::new(self.clone())
    }

    fn eq_arc(&self, other: &dyn CustomDataTrait) -> bool {
        if let Some(other) = other.as_any().downcast_ref::<Self>() {
            self == other
        } else {
            false
        }
    }
}

pub(crate) fn make_test_custom_data(label: &str) -> CustomData {
    CustomData::from_arc(Arc::new(TestActorCustomData {
        label: label.to_string(),
        ts_event: UnixNanos::default(),
        ts_init: UnixNanos::default(),
    }))
}

fn make_queue_state_changed(state: QueueState, queue_depth: usize) -> QueueStateChanged {
    QueueStateChanged::new(
        TraderId::from("TRADER-001"),
        SystemChannel::ExecCommands,
        QueueCondition::Backlogged,
        state,
        queue_depth,
        59,
        UUID4::new(),
        UnixNanos::from(61),
        UnixNanos::from(67),
    )
}

fn make_socket_state_changed(state: SocketState) -> SocketStateChanged {
    SocketStateChanged::new(
        TraderId::from("TRADER-001"),
        ClientId::from("BINANCE"),
        Some(Venue::from("BINANCE")),
        Ustr::from("binance-futures-market-streams"),
        state,
        UUID4::from("00000000-0000-4000-8000-000000000003"),
        UnixNanos::from(71),
        UnixNanos::from(73),
    )
}

#[cfg(feature = "defi")]
fn defi_event_context() -> (SharedChain, SharedDex, InstrumentId, PoolIdentifier) {
    let chain = Arc::new(chains::ARBITRUM.clone());

    let dex = Arc::new(Dex::new(
        chains::ARBITRUM.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    ));

    let pool_address = Address::from([0x12; 20]);
    let pool_identifier = PoolIdentifier::from_address(pool_address);
    let instrument_id = Pool::create_instrument_id(chain.name, &dex, pool_identifier.as_ref());
    (chain, dex, instrument_id, pool_identifier)
}

#[cfg(feature = "defi")]
fn make_pool_event_set(block: u64) -> (PoolLiquidityUpdate, PoolFeeCollect, PoolFlash) {
    let (chain, dex, instrument_id, pool_identifier) = defi_event_context();

    let liquidity = PoolLiquidityUpdate::new(
        chain.clone(),
        dex.clone(),
        instrument_id,
        pool_identifier,
        PoolLiquidityUpdateType::Mint,
        block,
        format!("0xliquidity{block}"),
        3,
        5,
        Some(Address::from([0x21; 20])),
        Address::from([0x22; 20]),
        101,
        U256::from(103_u64),
        U256::from(107_u64),
        -109,
        113,
        UnixNanos::from(127),
        UnixNanos::from(131),
    );

    let collect = PoolFeeCollect::new(
        chain.clone(),
        dex.clone(),
        instrument_id,
        pool_identifier,
        block,
        format!("0xcollect{block}"),
        7,
        11,
        Address::from([0x23; 20]),
        137,
        139,
        -149,
        151,
        UnixNanos::from(157),
        UnixNanos::from(163),
    );

    let flash = PoolFlash::new(
        chain,
        dex,
        instrument_id,
        pool_identifier,
        block,
        format!("0xflash{block}"),
        13,
        17,
        UnixNanos::from(167),
        UnixNanos::from(173),
        Address::from([0x24; 20]),
        Address::from([0x25; 20]),
        U256::from(179_u64),
        U256::from(181_u64),
        U256::from(191_u64),
        U256::from(193_u64),
    );

    (liquidity, collect, flash)
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_event_payloads_charge_owned_hashes() {
    fn hash(capacity: usize) -> String {
        let mut hash = String::with_capacity(capacity);
        hash.push_str("0x");
        hash
    }

    let (chain, dex, instrument_id, pool_identifier) = defi_event_context();
    let (mut liquidity, mut collect, mut flash) = make_pool_event_set(7);

    let mut swap = PoolSwap::new(
        chain,
        dex,
        instrument_id,
        pool_identifier,
        7,
        String::new(),
        0,
        0,
        UnixNanos::default(),
        UnixNanos::default(),
        Address::from([0x12; 20]),
        Address::from([0x12; 20]),
        I256::from_str("1000000000000000000").unwrap(),
        I256::from_str("400000000000000").unwrap(),
        U160::from(59000000000000_u128),
        1000000,
        100,
    );

    liquidity.transaction_hash = hash(71);
    liquidity.block_hash = Some(hash(67));
    collect.transaction_hash = hash(73);
    collect.block_hash = Some(hash(67));
    flash.transaction_hash = hash(79);
    flash.block_hash = Some(hash(67));
    swap.transaction_hash = hash(83);
    swap.block_hash = None;

    assert_eq!(
        [
            liquidity.heap_bytes(),
            collect.heap_bytes(),
            flash.heap_bytes(),
            swap.heap_bytes(),
        ],
        [138, 140, 146, 83]
    );
}

#[derive(Debug)]
struct TestDataActor {
    core: DataActorCore,
    pub received_time_events: Vec<TimeEvent>,
    pub received_instruments: Vec<InstrumentAny>,
    pub received_data: Vec<String>, // Use string for simplicity
    pub received_books: Vec<OrderBook>,
    pub received_deltas: Vec<OrderBookDelta>,
    pub received_depths: Vec<OrderBookDepth>,
    pub received_quotes: Vec<QuoteTick>,
    pub received_trades: Vec<TradeTick>,
    pub received_bars: Vec<Bar>,
    pub received_mark_prices: Vec<MarkPriceUpdate>,
    pub received_index_prices: Vec<IndexPriceUpdate>,
    pub received_funding_rates: Vec<FundingRateUpdate>,
    pub received_status: Vec<InstrumentStatus>,
    pub received_closes: Vec<InstrumentClose>,
    pub received_greeks: Vec<OptionGreeks>,
    pub received_chain_slices: Vec<OptionChainSlice>,
    pub received_signals: Vec<Signal>,
    pub received_component_state_changes: Vec<ComponentStateChanged>,
    pub received_queue_state_changes: Vec<QueueStateChanged>,
    pub received_socket_state_changes: Vec<SocketStateChanged>,
    pub received_custom_data: Vec<CustomData>,
    responses: Vec<(UUID4, bool, Option<String>, usize, bool)>,
    request_after_completion: Option<InstrumentId>,
    chained_request: Option<UUID4>,
    response_action: Option<(UUID4, ResponseAction)>,
    grouped_request: Option<UUID4>,
    in_response: bool,
    reset_after_quotes: bool,
    #[cfg(feature = "defi")]
    pub received_blocks: Vec<Block>,
    #[cfg(feature = "defi")]
    pub received_pools: Vec<Pool>,
    #[cfg(feature = "defi")]
    pub received_pool_swaps: Vec<PoolSwap>,
    #[cfg(feature = "defi")]
    pub received_pool_liquidity_updates: Vec<PoolLiquidityUpdate>,
    #[cfg(feature = "defi")]
    pub received_pool_fee_collects: Vec<PoolFeeCollect>,
    #[cfg(feature = "defi")]
    pub received_pool_flash_events: Vec<PoolFlash>,
}

#[derive(Debug)]
struct FacadeOnlyActor {
    started: bool,
}

#[derive(Debug)]
enum ResponseAction {
    Group,
    Reset,
    Fail,
}

impl DataActor for FacadeOnlyActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.started = true;
        Ok(())
    }
}

nautilus_actor!(TestDataActor);

impl DataActor for TestDataActor {
    #[expect(clippy::panic_in_result_fn)] // Hook errors are logged, so overlap must panic
    fn on_data_response(
        &mut self,
        response: &crate::messages::data::DataResponseEnvelope,
    ) -> anyhow::Result<()> {
        assert!(!self.in_response, "response hooks must not overlap");
        self.in_response = true;
        self.responses.push((
            *response.correlation_id(),
            response.completed(),
            response.failure_reason().map(str::to_owned),
            self.received_quotes.len(),
            self.core.is_pending_request(response.correlation_id()),
        ));

        if response.completed()
            && let Some(id) = self.request_after_completion.take()
        {
            self.chained_request = Some(self.request_trades(id, None, None, None, None, None)?);
        }

        if self
            .response_action
            .as_ref()
            .is_some_and(|(id, _)| id == response.correlation_id())
        {
            let (_, action) = self.response_action.take().unwrap();
            match action {
                ResponseAction::Group => {
                    self.grouped_request =
                        Some(self.request_group(vec![*response.correlation_id()], None)?);
                }
                ResponseAction::Reset => self.reset()?,
                ResponseAction::Fail => {
                    self.in_response = false;
                    anyhow::bail!("response hook failed");
                }
            }
        }

        self.in_response = false;

        Ok(())
    }

    fn on_start(&mut self) -> anyhow::Result<()> {
        log::info!("Starting actor"); // Custom log
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        self.received_time_events.push(event.clone());
        Ok(())
    }

    fn on_instrument(&mut self, instrument: &InstrumentAny) -> anyhow::Result<()> {
        self.received_instruments.push(instrument.clone());
        Ok(())
    }

    fn on_data(&mut self, data: &CustomData) -> anyhow::Result<()> {
        self.received_data.push(data.data_type.to_string());
        self.received_custom_data.push(data.clone());
        Ok(())
    }

    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        self.received_signals.push(signal.clone());
        Ok(())
    }

    fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
        self.received_component_state_changes.push(event.clone());
        Ok(())
    }

    fn on_queue_state(&mut self, event: &QueueStateChanged) -> anyhow::Result<()> {
        self.received_queue_state_changes.push(event.clone());
        Ok(())
    }

    fn on_socket_state(&mut self, event: &SocketStateChanged) -> anyhow::Result<()> {
        self.received_socket_state_changes.push(event.clone());
        Ok(())
    }

    fn on_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        self.received_deltas.extend(&deltas.deltas);
        Ok(())
    }

    fn on_book_depth(&mut self, depth: &OrderBookDepth) -> anyhow::Result<()> {
        self.received_depths.push(depth.clone());
        Ok(())
    }

    fn on_book(&mut self, book: &OrderBook) -> anyhow::Result<()> {
        self.received_books.push(book.clone());
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.received_quotes.push(*quote);
        Ok(())
    }

    fn on_trade(&mut self, trade: &TradeTick) -> anyhow::Result<()> {
        self.received_trades.push(*trade);
        Ok(())
    }

    fn on_bar(&mut self, bar: &Bar) -> anyhow::Result<()> {
        self.received_bars.push(*bar);
        Ok(())
    }

    fn on_historical_quotes(&mut self, quotes: &[QuoteTick]) -> anyhow::Result<()> {
        // Push to common received vec
        self.received_quotes.extend(quotes);

        if self.reset_after_quotes {
            self.reset()?;
        }

        Ok(())
    }

    fn on_historical_trades(&mut self, trades: &[TradeTick]) -> anyhow::Result<()> {
        // Push to common received vec
        self.received_trades.extend(trades);
        Ok(())
    }

    fn on_historical_book_deltas(&mut self, deltas: &[OrderBookDelta]) -> anyhow::Result<()> {
        self.received_deltas.extend(deltas);
        Ok(())
    }

    fn on_historical_book_depth(&mut self, depths: &[OrderBookDepth]) -> anyhow::Result<()> {
        self.received_depths.extend(depths.iter().cloned());
        Ok(())
    }

    fn on_historical_funding_rates(
        &mut self,
        funding_rates: &[FundingRateUpdate],
    ) -> anyhow::Result<()> {
        self.received_funding_rates.extend(funding_rates);
        Ok(())
    }

    fn on_historical_bars(&mut self, bars: &[Bar]) -> anyhow::Result<()> {
        // Push to common received vec
        self.received_bars.extend(bars);
        Ok(())
    }

    fn on_historical_data(&mut self, data: &dyn Any) -> anyhow::Result<()> {
        if let Some(custom_data) = data.downcast_ref::<CustomData>() {
            self.received_custom_data.push(custom_data.clone());
        } else if let Some(custom_data) = data.downcast_ref::<Vec<CustomData>>() {
            self.received_custom_data.extend_from_slice(custom_data);
        }

        self.received_data.push(format!("{data:?}"));
        Ok(())
    }

    fn on_mark_price(&mut self, mark_price: &MarkPriceUpdate) -> anyhow::Result<()> {
        self.received_mark_prices.push(*mark_price);
        Ok(())
    }

    fn on_index_price(&mut self, index_price: &IndexPriceUpdate) -> anyhow::Result<()> {
        self.received_index_prices.push(*index_price);
        Ok(())
    }

    fn on_funding_rate(&mut self, funding_rate: &FundingRateUpdate) -> anyhow::Result<()> {
        self.received_funding_rates.push(*funding_rate);
        Ok(())
    }

    fn on_instrument_status(&mut self, status: &InstrumentStatus) -> anyhow::Result<()> {
        self.received_status.push(*status);
        Ok(())
    }

    fn on_instrument_close(&mut self, close: &InstrumentClose) -> anyhow::Result<()> {
        self.received_closes.push(*close);
        Ok(())
    }

    fn on_option_greeks(&mut self, greeks: &OptionGreeks) -> anyhow::Result<()> {
        self.received_greeks.push(*greeks);
        Ok(())
    }

    fn on_option_chain(&mut self, slice: &OptionChainSlice) -> anyhow::Result<()> {
        self.received_chain_slices.push(slice.clone());
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn on_block(&mut self, block: &Block) -> anyhow::Result<()> {
        self.received_blocks.push(block.clone());
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn on_pool(&mut self, pool: &Pool) -> anyhow::Result<()> {
        self.received_pools.push(pool.clone());
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn on_pool_swap(&mut self, swap: &PoolSwap) -> anyhow::Result<()> {
        self.received_pool_swaps.push(swap.clone());
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn on_pool_liquidity_update(&mut self, update: &PoolLiquidityUpdate) -> anyhow::Result<()> {
        self.received_pool_liquidity_updates.push(update.clone());
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn on_pool_fee_collect(&mut self, collect: &PoolFeeCollect) -> anyhow::Result<()> {
        self.received_pool_fee_collects.push(collect.clone());
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn on_pool_flash(&mut self, flash: &PoolFlash) -> anyhow::Result<()> {
        self.received_pool_flash_events.push(flash.clone());
        Ok(())
    }
}

#[derive(Debug)]
struct MacroTestCustomFieldActor {
    inner: DataActorCore,
}

nautilus_actor!(MacroTestCustomFieldActor, inner);

impl DataActor for MacroTestCustomFieldActor {}

// Custom functionality as required
impl TestDataActor {
    pub(crate) fn new(config: DataActorConfig) -> Self {
        Self {
            core: DataActorCore::new(config),
            received_time_events: Vec::new(),
            received_instruments: Vec::new(),
            received_data: Vec::new(),
            received_books: Vec::new(),
            received_deltas: Vec::new(),
            received_depths: Vec::new(),
            received_quotes: Vec::new(),
            received_trades: Vec::new(),
            received_bars: Vec::new(),
            received_mark_prices: Vec::new(),
            received_index_prices: Vec::new(),
            received_funding_rates: Vec::new(),
            received_status: Vec::new(),
            received_closes: Vec::new(),
            received_greeks: Vec::new(),
            received_chain_slices: Vec::new(),
            received_signals: Vec::new(),
            received_component_state_changes: Vec::new(),
            received_queue_state_changes: Vec::new(),
            received_socket_state_changes: Vec::new(),
            received_custom_data: Vec::new(),
            responses: Vec::new(),
            request_after_completion: None,
            chained_request: None,
            response_action: None,
            grouped_request: None,
            in_response: false,
            reset_after_quotes: false,
            #[cfg(feature = "defi")]
            received_blocks: Vec::new(),
            #[cfg(feature = "defi")]
            received_pools: Vec::new(),
            #[cfg(feature = "defi")]
            received_pool_swaps: Vec::new(),
            #[cfg(feature = "defi")]
            received_pool_liquidity_updates: Vec::new(),
            #[cfg(feature = "defi")]
            received_pool_fee_collects: Vec::new(),
            #[cfg(feature = "defi")]
            received_pool_flash_events: Vec::new(),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn custom_function(&self) {}
}

#[fixture]
pub fn clock() -> Rc<RefCell<VirtualClock>> {
    Rc::new(RefCell::new(VirtualClock::new()))
}

#[fixture]
pub fn cache() -> Rc<RefCell<Cache>> {
    Rc::new(RefCell::new(Cache::new(None, None)))
}

#[fixture]
fn switchboard() -> Arc<MessagingSwitchboard> {
    Arc::new(MessagingSwitchboard::default())
}

#[fixture]
fn trader_id() -> TraderId {
    TraderId::test_default()
}

#[fixture]
fn test_logging() -> Option<LogGuard> {
    // Avoid reinitializing logger if already set
    if logging_is_initialized() {
        return None;
    }

    Some(init_logger_for_testing(Some(LevelFilter::Trace)).unwrap())
}

/// A simple Actor implementation for testing.
#[derive(Debug)]
struct DummyActor {
    id_str: Ustr,
    count: usize,
}

impl DummyActor {
    fn new<S: AsRef<str>>(s: S) -> Self {
        Self {
            id_str: Ustr::from_str(s.as_ref()).unwrap(),
            count: 0,
        }
    }
}

impl Actor for DummyActor {
    fn id(&self) -> Ustr {
        self.id_str
    }

    fn handle(&mut self, _msg: &dyn std::any::Any) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn register_data_actor(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) -> Ustr {
    // Set up sync data command sender for tests
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));

    let config = DataActorConfig::default();
    // Ensure clean message bus state for this actor's subscriptions
    let bus = get_message_bus();
    *bus.borrow_mut() = MessageBus::default();
    let mut actor = TestDataActor::new(config);
    actor.register(trader_id, clock, cache).unwrap();

    let actor_id = actor.actor_id();

    register_actor(actor);
    actor_id.inner()
}

#[rstest]
fn test_data_actor_facade_behavior_does_not_require_native_core_access() {
    fn assert_data_actor<T: DataActor>() {}

    assert_data_actor::<FacadeOnlyActor>();

    let mut actor = FacadeOnlyActor { started: false };

    DataActor::on_start(&mut actor).unwrap();
    let state = DataActor::on_save(&actor).unwrap();

    assert!(actor.started);
    assert!(state.is_empty());
}

#[rstest]
fn test_nautilus_actor_macro_custom_field_generates_native_core_access() {
    let actor_id = ActorId::from("MACRO-ACTOR-001");

    let mut actor = MacroTestCustomFieldActor {
        inner: DataActorCore::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        }),
    };

    assert_eq!(DataActorNative::core(&actor).actor_id(), actor_id);
    assert_eq!(DataActorNative::core_mut(&mut actor).actor_id(), actor_id);
}

#[rstest]
fn test_data_actor_default_actor_id_is_the_type_name() {
    let first = TestDataActor::new(DataActorConfig::default());
    let second = TestDataActor::new(DataActorConfig::default());

    assert_eq!(first.actor_id(), ActorId::from("DataActor"));
    assert_eq!(second.actor_id(), ActorId::from("DataActor"));
}

#[rstest]
fn test_data_actor_component_id_erases_actor_id() {
    let actor = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::from("COMPONENT-ID-ACTOR-001")),
        ..Default::default()
    });

    assert_eq!(actor.component_id().as_str(), "COMPONENT-ID-ACTOR-001");
}

#[rstest]
fn test_registered_clock_dispatches_time_events_only_while_actor_is_running(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock.clone(), cache, trader_id);

    let dispatch_alert = |name, time| {
        clock
            .borrow_mut()
            .set_time_alert_ns(name, time, None, None)
            .unwrap();
        let events = clock.borrow_mut().advance_time(time, true);
        let handlers = clock.borrow().match_handlers(events.clone());
        for handler in handlers {
            handler.callback.call(handler.event);
        }

        events
    };

    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    drop(actor);

    let expected = dispatch_alert("running-alert", UnixNanos::from(101));

    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_time_events, expected);
    actor.stop().unwrap();
    drop(actor);

    let _ = dispatch_alert("stopped-alert", UnixNanos::from(211));

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_time_events, expected);
}

#[rstest]
fn test_data_actor_rejects_second_registration_without_replacing_dependencies(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = ActorId::from("REGISTER-ONCE-ACTOR");

    let mut actor = TestDataActor::new(DataActorConfig {
        actor_id: Some(actor_id),
        ..Default::default()
    });

    let initial_clock: Rc<RefCell<dyn Clock>> = clock;
    let replacement_clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let replacement_cache = Rc::new(RefCell::new(Cache::new(None, None)));
    let replacement_trader_id = TraderId::from("REPLACEMENT-TRADER");

    actor
        .register(trader_id, initial_clock.clone(), cache.clone())
        .unwrap();
    let error = actor
        .register(replacement_trader_id, replacement_clock, replacement_cache)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("DataActor {actor_id} already registered with trader {trader_id}")
    );
    assert_eq!(actor.trader_id(), Some(trader_id));
    assert!(Rc::ptr_eq(&actor.clock_rc(), &initial_clock));
    assert!(Rc::ptr_eq(&actor.cache_rc(), &cache));
}

#[rstest]
fn test_data_actor_clock_api(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache).unwrap();

    actor
        .clock()
        .set_timer(
            "TEST-TIMER",
            Duration::from_secs(1),
            None,
            None,
            None,
            Some(true),
            Some(false),
        )
        .unwrap();

    assert_eq!(actor.clock().timestamp_ns(), UnixNanos::default());
    assert_eq!(actor.clock().timestamp_us(), 0);
    assert_eq!(actor.clock().timestamp_ms(), 0);
    assert_eq!(actor.clock().timestamp(), 0.0);
    assert_eq!(actor.clock().timer_count(), 1);
    assert_eq!(actor.clock().timer_names(), vec!["TEST-TIMER".to_string()]);
    assert!(actor.clock().timer_exists("TEST-TIMER"));
    assert!(!actor.clock().timer_exists("MISSING-TIMER"));
    assert_eq!(
        actor.clock().next_time_ns("TEST-TIMER"),
        Some(UnixNanos::from(1_000_000_000_u64))
    );

    actor.clock().cancel_timer("TEST-TIMER");

    assert_eq!(actor.clock().timer_count(), 0);
    assert_eq!(actor.clock().timer_names(), Vec::<String>::new());
    assert!(!actor.clock().timer_exists("TEST-TIMER"));

    actor
        .clock()
        .set_timer_ns(
            "TEST-TIMER-NS",
            DurationNanos::from_secs(2),
            None,
            None,
            None,
            Some(true),
            Some(false),
        )
        .unwrap();

    assert_eq!(
        actor.clock().next_time_ns("TEST-TIMER-NS"),
        Some(UnixNanos::from(2_000_000_000_u64))
    );

    actor.clock().cancel_timers();

    assert_eq!(actor.clock().timer_count(), 0);
    assert_eq!(actor.clock().timer_names(), Vec::<String>::new());
}

#[rstest]
fn test_data_actor_cache_api_returns_owned_point_reads(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache.clone()).unwrap();

    let instrument_id = audusd_sim.id;
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let order_strategy_id = order.strategy_id();
    let order_list_id = OrderListId::from("OL-001");
    let order_list_ts_init = UnixNanos::default();

    let order_list = OrderList::new(
        order_list_id,
        instrument_id,
        order_strategy_id,
        vec![client_order_id],
        order_list_ts_init,
    );

    let account = AccountAny::default();
    let account_id = account.id();
    let account_venue = account_id.get_issuer();

    {
        let mut cache = cache.borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache.add_account(account.clone()).unwrap();
        cache.add_order_list(order_list).unwrap();
        cache.add_order(order, None, None, false).unwrap();
    }

    let cache_api = actor.cache();
    let cached_instrument = cache_api.try_instrument(&instrument_id).unwrap();
    let maybe_instrument = cache_api.instrument(&instrument_id);
    let cached_order = cache_api.try_order(&client_order_id).unwrap();
    let maybe_order = cache_api.order(&client_order_id).unwrap();
    let maybe_order_list = cache_api.order_list(&order_list_id).unwrap();
    let cached_account = cache_api.try_account(&account_id).unwrap();
    let maybe_account = cache_api.account(&account_id).unwrap();
    let venue_account = cache_api.account_for_venue(&account_venue).unwrap();
    let missing_instrument_id = InstrumentId::from("MISSING.SIM");
    let missing_instrument = cache_api
        .try_instrument(&missing_instrument_id)
        .unwrap_err();
    let missing_order_id = ClientOrderId::from("O-MISSING");
    let missing_order = cache_api.try_order(&missing_order_id).unwrap_err();
    let missing_order_list = cache_api.order_list(&OrderListId::from("OL-MISSING"));
    let missing_account_id = AccountId::from("MISSING-001");
    let missing_account = cache_api.try_account(&missing_account_id).unwrap_err();

    let _cache_write = cache.borrow_mut();

    assert_eq!(cached_instrument, instrument);
    assert_eq!(maybe_instrument, Some(instrument));
    assert_eq!(cached_order.client_order_id(), client_order_id);
    assert_eq!(maybe_order.client_order_id(), client_order_id);
    assert_eq!(maybe_order_list.id, order_list_id);
    assert_eq!(maybe_order_list.instrument_id, instrument_id);
    assert_eq!(maybe_order_list.strategy_id, order_strategy_id);
    assert_eq!(maybe_order_list.client_order_ids, vec![client_order_id]);
    assert_eq!(maybe_order_list.ts_init, order_list_ts_init);
    assert_eq!(cached_account.id(), account_id);
    assert_eq!(cached_account.balances(), account.balances());
    assert_eq!(maybe_account.id(), account_id);
    assert_eq!(venue_account.id(), account_id);
    assert_eq!(
        missing_instrument,
        crate::cache::InstrumentLookupError::not_found(missing_instrument_id)
    );
    assert_eq!(
        missing_order,
        crate::cache::OrderLookupError::not_found(missing_order_id)
    );
    assert_eq!(
        missing_account,
        crate::cache::AccountLookupError::not_found(missing_account_id)
    );
    assert_eq!(missing_order_list, None);
}

#[rstest]
fn test_data_actor_cache_api_returns_owned_market_data_point_reads(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    quote_audusd: QuoteTick,
    stub_bar: Bar,
    stub_instrument_status: InstrumentStatus,
) {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache.clone()).unwrap();

    let instrument_id = audusd_sim.id;
    let venue = instrument_id.venue;

    let quote = QuoteTick {
        instrument_id,
        ..quote_audusd
    };

    let trade = TradeTick {
        instrument_id,
        price: Price::from("1.00020"),
        ..TradeTick::default()
    };

    let bar = stub_bar;
    let bar_type = bar.bar_type;

    let mark_price = MarkPriceUpdate::new(
        instrument_id,
        Price::from("1.00030"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let index_price = IndexPriceUpdate::new(
        instrument_id,
        Price::from("1.00040"),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    let funding_rate = FundingRateUpdate::new(
        instrument_id,
        dec!(0.0001),
        None,
        None,
        UnixNanos::from(5),
        UnixNanos::from(6),
    );

    let status = InstrumentStatus {
        instrument_id,
        ..stub_instrument_status
    };

    let greeks = GreeksData::new(
        instrument_id,
        true,
        1.0,
        20_260_101,
        30,
        30.0 / 365.0,
        100_000.0,
        1.0,
        1.00020,
        0.05,
        0.0,
        0.2,
        12.5,
        0.01,
        OptionGreekValues {
            delta: 0.5,
            gamma: 0.1,
            vega: 0.2,
            theta: -0.01,
            rho: 0.03,
        },
        0.6,
        UnixNanos::from(8),
        UnixNanos::from(7),
    );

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
        underlying_price: Some(1.00020),
        open_interest: Some(1000.0),
        ts_event: UnixNanos::from(9),
        ts_init: UnixNanos::from(10),
    };

    let synthetic_formula = format!("{instrument_id} * 1.0");
    let synthetic = SyntheticInstrument::builder()
        .symbol(Symbol::from("SYN"))
        .price_precision(5)
        .components(vec![instrument_id])
        .formula(&synthetic_formula)
        .ts_event(UnixNanos::from(11))
        .ts_init(UnixNanos::from(12))
        .build()
        .unwrap();
    let synthetic_id = synthetic.id;
    let usd = Currency::USD();
    let usdt = Currency::USDT();

    {
        let mut cache = cache.borrow_mut();
        let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);
        book.update_quote_tick(&quote).unwrap();

        cache
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
            .unwrap();
        cache.add_order_book(book).unwrap();
        cache.add_quote(quote).unwrap();
        cache.add_trade(trade).unwrap();
        cache.add_bar(bar).unwrap();
        cache.add_mark_price(mark_price).unwrap();
        cache.add_index_price(index_price).unwrap();
        cache.add_funding_rate(funding_rate).unwrap();
        cache.add_instrument_status(status).unwrap();
        cache.add_greeks(greeks.clone()).unwrap();
        cache.add_option_greeks(option_greeks);
        cache.add_synthetic(synthetic).unwrap();
        cache.add_currency(usd).unwrap();
        cache.set_mark_xrate(usd, usdt, 1.1);
    }

    let cache_api = actor.cache();
    let cached_synthetic = cache_api.synthetic(&synthetic_id).unwrap();
    let bid_price = cache_api.price(&instrument_id, PriceType::Bid);
    let latest_quote = cache_api.quote(&instrument_id);
    let indexed_quote = cache_api.quote_at_index(&instrument_id, 0);
    let latest_trade = cache_api.trade(&instrument_id);
    let indexed_trade = cache_api.trade_at_index(&instrument_id, 0);
    let latest_bar = cache_api.bar(&bar_type);
    let indexed_bar = cache_api.bar_at_index(&bar_type, 0);
    let latest_mark_price = cache_api.mark_price(&instrument_id);
    let indexed_mark_price = cache_api.mark_price_at_index(&instrument_id, 0);
    let latest_index_price = cache_api.index_price(&instrument_id);
    let indexed_index_price = cache_api.index_price_at_index(&instrument_id, 0);
    let latest_funding_rate = cache_api.funding_rate(&instrument_id);
    let indexed_funding_rate = cache_api.funding_rate_at_index(&instrument_id, 0);
    let latest_status = cache_api.instrument_status(&instrument_id);
    let book_update_count = cache_api.book_update_count(&instrument_id);
    let quote_count = cache_api.quote_count(&instrument_id);
    let trade_count = cache_api.trade_count(&instrument_id);
    let bar_count = cache_api.bar_count(&bar_type);
    let has_order_book = cache_api.has_order_book(&instrument_id);
    let has_quotes = cache_api.has_quotes(&instrument_id);
    let has_trades = cache_api.has_trades(&instrument_id);
    let has_bars = cache_api.has_bars(&bar_type);
    let cached_currency = cache_api.currency(&usd.code);
    let required_currency = cache_api.try_currency(&usd.code).unwrap();
    let same_currency_xrate = cache_api.get_xrate(venue, usd, usd, PriceType::Mid);
    let mark_xrate = cache_api.get_mark_xrate(usd, usdt);
    let cached_greeks = cache_api.greeks(&instrument_id).unwrap();
    let cached_option_greeks = cache_api.option_greeks(&instrument_id);
    let quote_out_of_range = cache_api.quote_at_index(&instrument_id, 1);
    let trade_out_of_range = cache_api.trade_at_index(&instrument_id, 1);
    let bar_out_of_range = cache_api.bar_at_index(&bar_type, 1);
    let mark_price_out_of_range = cache_api.mark_price_at_index(&instrument_id, 1);
    let index_price_out_of_range = cache_api.index_price_at_index(&instrument_id, 1);
    let funding_rate_out_of_range = cache_api.funding_rate_at_index(&instrument_id, 1);
    let missing_currency_code = Ustr::from("ZZZ");
    let missing_currency = cache_api.currency(&missing_currency_code);
    let missing_currency_error = cache_api.try_currency(&missing_currency_code).unwrap_err();

    let _cache_write = cache.borrow_mut();

    assert_eq!(cached_synthetic.id, synthetic_id);
    assert_eq!(bid_price, Some(quote.bid_price));
    assert_eq!(latest_quote, Some(quote));
    assert_eq!(indexed_quote, Some(quote));
    assert_eq!(latest_trade, Some(trade));
    assert_eq!(indexed_trade, Some(trade));
    assert_eq!(latest_bar, Some(bar));
    assert_eq!(indexed_bar, Some(bar));
    assert_eq!(latest_mark_price, Some(mark_price));
    assert_eq!(indexed_mark_price, Some(mark_price));
    assert_eq!(latest_index_price, Some(index_price));
    assert_eq!(indexed_index_price, Some(index_price));
    assert_eq!(latest_funding_rate, Some(funding_rate));
    assert_eq!(indexed_funding_rate, Some(funding_rate));
    assert_eq!(latest_status, Some(status));
    assert_eq!(book_update_count, 1);
    assert_eq!(quote_count, 1);
    assert_eq!(trade_count, 1);
    assert_eq!(bar_count, 1);
    assert!(has_order_book);
    assert!(has_quotes);
    assert!(has_trades);
    assert!(has_bars);
    assert_eq!(cached_currency, Some(usd));
    assert_eq!(required_currency, usd);
    assert_eq!(same_currency_xrate, Some(Decimal::ONE));
    assert_eq!(mark_xrate, Some(1.1));
    assert_eq!(cached_greeks.instrument_id, instrument_id);
    assert_eq!(cached_greeks.price, greeks.price);
    assert_eq!(cached_option_greeks, Some(option_greeks));
    assert_eq!(quote_out_of_range, None);
    assert_eq!(trade_out_of_range, None);
    assert_eq!(mark_price_out_of_range, None);
    assert_eq!(index_price_out_of_range, None);
    assert_eq!(funding_rate_out_of_range, None);
    assert_eq!(bar_out_of_range, None);
    assert_eq!(missing_currency, None);
    assert_eq!(
        missing_currency_error,
        crate::cache::CurrencyLookupError::not_found(missing_currency_code)
    );
}

#[rstest]
fn test_data_actor_cache_api_returns_owned_market_data_collection_reads(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    quote_audusd: QuoteTick,
    stub_bar: Bar,
    stub_instrument_status: InstrumentStatus,
) {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache.clone()).unwrap();

    let instrument_id = audusd_sim.id;

    let quote_earlier = QuoteTick {
        instrument_id,
        ts_event: UnixNanos::from(1),
        ts_init: UnixNanos::from(2),
        ..quote_audusd
    };

    let quote_latest = QuoteTick {
        instrument_id,
        bid_price: Price::from("1.00010"),
        ask_price: Price::from("1.00020"),
        ts_event: UnixNanos::from(3),
        ts_init: UnixNanos::from(4),
        ..quote_audusd
    };

    let trade_earlier = TradeTick {
        instrument_id,
        price: Price::from("1.00030"),
        ts_event: UnixNanos::from(5),
        ts_init: UnixNanos::from(6),
        ..TradeTick::default()
    };

    let trade_latest = TradeTick {
        instrument_id,
        price: Price::from("1.00040"),
        ts_event: UnixNanos::from(7),
        ts_init: UnixNanos::from(8),
        ..TradeTick::default()
    };

    let bar_type = BarType::from(format!("{instrument_id}-1-MINUTE-BID-EXTERNAL").as_str());

    let bar_earlier = Bar {
        bar_type,
        ts_event: UnixNanos::from(9),
        ts_init: UnixNanos::from(10),
        ..stub_bar
    };

    let bar_latest = Bar {
        bar_type,
        close: Price::from("1.00010"),
        ts_event: UnixNanos::from(11),
        ts_init: UnixNanos::from(12),
        ..stub_bar
    };

    let mark_price_earlier = MarkPriceUpdate::new(
        instrument_id,
        Price::from("1.00050"),
        UnixNanos::from(13),
        UnixNanos::from(14),
    );

    let mark_price_latest = MarkPriceUpdate::new(
        instrument_id,
        Price::from("1.00060"),
        UnixNanos::from(15),
        UnixNanos::from(16),
    );

    let index_price_earlier = IndexPriceUpdate::new(
        instrument_id,
        Price::from("1.00070"),
        UnixNanos::from(17),
        UnixNanos::from(18),
    );

    let index_price_latest = IndexPriceUpdate::new(
        instrument_id,
        Price::from("1.00080"),
        UnixNanos::from(19),
        UnixNanos::from(20),
    );

    let funding_rate_earlier = FundingRateUpdate::new(
        instrument_id,
        dec!(0.0001),
        None,
        None,
        UnixNanos::from(21),
        UnixNanos::from(22),
    );

    let funding_rate_latest = FundingRateUpdate::new(
        instrument_id,
        dec!(0.0002),
        None,
        None,
        UnixNanos::from(23),
        UnixNanos::from(24),
    );

    let status_earlier = InstrumentStatus {
        instrument_id,
        ts_event: UnixNanos::from(25),
        ts_init: UnixNanos::from(26),
        ..stub_instrument_status
    };

    let status_latest = InstrumentStatus {
        instrument_id,
        ts_event: UnixNanos::from(27),
        ts_init: UnixNanos::from(28),
        ..stub_instrument_status
    };

    let synthetic_one_formula = format!("{instrument_id} * 1.0");
    let synthetic_one = SyntheticInstrument::builder()
        .symbol(Symbol::from("SYN"))
        .price_precision(5)
        .components(vec![instrument_id])
        .formula(&synthetic_one_formula)
        .ts_event(UnixNanos::from(29))
        .ts_init(UnixNanos::from(30))
        .build()
        .unwrap();
    let synthetic_two_formula = format!("{instrument_id} * 2.0");
    let synthetic_two = SyntheticInstrument::builder()
        .symbol(Symbol::from("SYN2"))
        .price_precision(5)
        .components(vec![instrument_id])
        .formula(&synthetic_two_formula)
        .ts_event(UnixNanos::from(31))
        .ts_init(UnixNanos::from(32))
        .build()
        .unwrap();
    let synthetic_one_id = synthetic_one.id;
    let synthetic_two_id = synthetic_two.id;

    let expected_order_book = {
        let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);
        book.update_quote_tick(&quote_latest).unwrap();
        book
    };

    {
        let mut cache = cache.borrow_mut();
        cache.add_order_book(expected_order_book.clone()).unwrap();
        cache.add_quote(quote_earlier).unwrap();
        cache.add_quote(quote_latest).unwrap();
        cache.add_trade(trade_earlier).unwrap();
        cache.add_trade(trade_latest).unwrap();
        cache.add_bar(bar_earlier).unwrap();
        cache.add_bar(bar_latest).unwrap();
        cache.add_mark_price(mark_price_earlier).unwrap();
        cache.add_mark_price(mark_price_latest).unwrap();
        cache.add_index_price(index_price_earlier).unwrap();
        cache.add_index_price(index_price_latest).unwrap();
        cache.add_funding_rate(funding_rate_earlier).unwrap();
        cache.add_funding_rate(funding_rate_latest).unwrap();
        cache.add_instrument_status(status_earlier).unwrap();
        cache.add_instrument_status(status_latest).unwrap();
        cache.add_synthetic(synthetic_one).unwrap();
        cache.add_synthetic(synthetic_two).unwrap();
    }

    let cache_api = actor.cache();
    let cached_quotes = cache_api.quotes(&instrument_id).unwrap();
    let cached_trades = cache_api.trades(&instrument_id).unwrap();
    let cached_bars = cache_api.bars(&bar_type).unwrap();
    let cached_mark_prices = cache_api.mark_prices(&instrument_id).unwrap();
    let cached_index_prices = cache_api.index_prices(&instrument_id).unwrap();
    let cached_funding_rates = cache_api.funding_rates(&instrument_id).unwrap();
    let cached_statuses = cache_api.instrument_statuses(&instrument_id).unwrap();
    let cached_order_book = cache_api.order_book(&instrument_id).unwrap();
    let cached_synthetics = cache_api.synthetics();
    let missing_instrument_id = InstrumentId::from("MISSING.SIM");
    let missing_bar_type = BarType::from("MISSING.SIM-1-MINUTE-BID-EXTERNAL");
    let missing_quotes = cache_api.quotes(&missing_instrument_id);
    let missing_trades = cache_api.trades(&missing_instrument_id);
    let missing_bars = cache_api.bars(&missing_bar_type);
    let missing_order_book = cache_api.order_book(&missing_instrument_id);

    let _cache_write = cache.borrow_mut();
    let cached_synthetic_ids: AHashSet<InstrumentId> = cached_synthetics
        .iter()
        .map(|synthetic| synthetic.id)
        .collect();
    let expected_synthetic_ids: AHashSet<InstrumentId> =
        [synthetic_one_id, synthetic_two_id].into_iter().collect();
    let cached_synthetic_one = cached_synthetics
        .iter()
        .find(|synthetic| synthetic.id == synthetic_one_id)
        .unwrap();
    let cached_synthetic_two = cached_synthetics
        .iter()
        .find(|synthetic| synthetic.id == synthetic_two_id)
        .unwrap();

    assert_eq!(cached_quotes, vec![quote_latest, quote_earlier]);
    assert_eq!(cached_trades, vec![trade_latest, trade_earlier]);
    assert_eq!(cached_bars, vec![bar_latest, bar_earlier]);
    assert_eq!(
        cached_mark_prices,
        vec![mark_price_latest, mark_price_earlier]
    );
    assert_eq!(
        cached_index_prices,
        vec![index_price_latest, index_price_earlier]
    );
    assert_eq!(
        cached_funding_rates,
        vec![funding_rate_latest, funding_rate_earlier]
    );
    assert_eq!(cached_statuses, vec![status_latest, status_earlier]);
    assert_eq!(cached_order_book, expected_order_book);
    assert_eq!(
        cached_order_book.update_count,
        expected_order_book.update_count
    );
    assert_eq!(cached_synthetic_ids, expected_synthetic_ids);
    assert_eq!(cached_synthetic_one.formula, synthetic_one_formula);
    assert_eq!(cached_synthetic_two.formula, synthetic_two_formula);
    assert_eq!(missing_quotes, None);
    assert_eq!(missing_trades, None);
    assert_eq!(missing_bars, None);
    assert_eq!(missing_order_book, None);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_data_actor_cache_api_returns_owned_pool(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache.clone()).unwrap();

    let chain = Arc::new(chains::ETHEREUM.clone());

    let dex = Dex::new(
        chains::ETHEREUM.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    );

    let token0 = Token::new(
        chain.clone(),
        Address::from([0x11; 20]),
        "USDC".to_string(),
        "USDC".to_string(),
        6,
    );

    let token1 = Token::new(
        chain.clone(),
        Address::from([0x12; 20]),
        "WETH".to_string(),
        "WETH".to_string(),
        18,
    );

    let pool_address = Address::from([0x12; 20]);

    let pool = Pool::new(
        chain,
        Arc::new(dex),
        pool_address,
        PoolIdentifier::from_address(pool_address),
        1000000,
        token0,
        token1,
        Some(3000),
        Some(60),
        UnixNanos::from(1),
    );

    let instrument_id = pool.instrument_id;
    let pool_profiler = PoolProfiler::new(Arc::new(pool.clone()));

    {
        let mut cache = cache.borrow_mut();
        cache.add_pool(pool.clone()).unwrap();
        cache.add_pool_profiler(pool_profiler).unwrap();
    }

    let cache_api = actor.cache();
    let cached_pool = cache_api.pool(&instrument_id);
    let cached_pool_ids = cache_api.pool_ids(Some(&instrument_id.venue));
    let cached_pools = cache_api.pools(Some(&instrument_id.venue));
    let cached_pool_profiler = cache_api.pool_profiler(&instrument_id).unwrap();
    let cached_pool_profiler_ids = cache_api.pool_profiler_ids(Some(&instrument_id.venue));
    let cached_pool_profilers = cache_api.pool_profilers(Some(&instrument_id.venue));

    let _cache_write = cache.borrow_mut();

    assert_eq!(cached_pool, Some(pool));
    assert_eq!(cached_pool_ids, vec![instrument_id]);
    assert_eq!(cached_pools.len(), 1);
    assert_eq!(cached_pools[0].instrument_id, instrument_id);
    assert_eq!(cached_pool_profiler.pool.instrument_id, instrument_id);
    assert_eq!(cached_pool_profiler_ids, vec![instrument_id]);
    assert_eq!(cached_pool_profilers.len(), 1);
    assert_eq!(cached_pool_profilers[0].pool.instrument_id, instrument_id);
}

#[rstest]
fn test_data_actor_cache_api_surface_returns_owned_values(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache).unwrap();

    let instrument_id = audusd_sim.id;
    let venue = instrument_id.venue;
    let bar_type = BarType::from("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL");
    let currency = Currency::USD();
    let currency_code = currency.code;
    let account_id = AccountId::from("ACC-001");
    let client_order_id = ClientOrderId::from("O-001");
    let position_id = PositionId::from("P-001");
    let strategy_id = StrategyId::from("S-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let cache_api = actor.cache();

    let _: Option<InstrumentAny> = cache_api.instrument(&instrument_id);
    let _: Result<InstrumentAny, crate::cache::InstrumentLookupError> =
        cache_api.try_instrument(&instrument_id);
    let _: Vec<InstrumentId> = cache_api.instrument_ids(Some(&venue));
    let _: Vec<InstrumentAny> = cache_api.instruments(&venue, None);
    let _: Vec<InstrumentId> = cache_api.synthetic_ids();
    let _: Option<SyntheticInstrument> = cache_api.synthetic(&instrument_id);
    let _: Vec<SyntheticInstrument> = cache_api.synthetics();
    let _: Option<Price> = cache_api.price(&instrument_id, PriceType::Bid);
    let _: Option<QuoteTick> = cache_api.quote(&instrument_id);
    let _: Option<QuoteTick> = cache_api.quote_at_index(&instrument_id, 0);
    let _: Option<TradeTick> = cache_api.trade(&instrument_id);
    let _: Option<TradeTick> = cache_api.trade_at_index(&instrument_id, 0);
    let _: Option<Bar> = cache_api.bar(&bar_type);
    let _: Option<Bar> = cache_api.bar_at_index(&bar_type, 0);
    let _: Option<MarkPriceUpdate> = cache_api.mark_price(&instrument_id);
    let _: Option<MarkPriceUpdate> = cache_api.mark_price_at_index(&instrument_id, 0);
    let _: Option<IndexPriceUpdate> = cache_api.index_price(&instrument_id);
    let _: Option<IndexPriceUpdate> = cache_api.index_price_at_index(&instrument_id, 0);
    let _: Option<FundingRateUpdate> = cache_api.funding_rate(&instrument_id);
    let _: Option<FundingRateUpdate> = cache_api.funding_rate_at_index(&instrument_id, 0);
    let _: Option<InstrumentStatus> = cache_api.instrument_status(&instrument_id);
    let _: Option<Vec<QuoteTick>> = cache_api.quotes(&instrument_id);
    let _: Option<Vec<TradeTick>> = cache_api.trades(&instrument_id);
    let _: Option<Vec<Bar>> = cache_api.bars(&bar_type);
    let _: Option<Vec<MarkPriceUpdate>> = cache_api.mark_prices(&instrument_id);
    let _: Option<Vec<IndexPriceUpdate>> = cache_api.index_prices(&instrument_id);
    let _: Option<Vec<FundingRateUpdate>> = cache_api.funding_rates(&instrument_id);
    let _: Option<Vec<InstrumentStatus>> = cache_api.instrument_statuses(&instrument_id);
    let _: Option<OrderBook> = cache_api.order_book(&instrument_id);
    let _: usize = cache_api.book_update_count(&instrument_id);
    let _: usize = cache_api.quote_count(&instrument_id);
    let _: usize = cache_api.trade_count(&instrument_id);
    let _: usize = cache_api.bar_count(&bar_type);
    let _: bool = cache_api.has_order_book(&instrument_id);
    let _: bool = cache_api.has_quotes(&instrument_id);
    let _: bool = cache_api.has_trades(&instrument_id);
    let _: bool = cache_api.has_bars(&bar_type);
    let _: Option<Currency> = cache_api.currency(&currency_code);
    let _: Result<Currency, crate::cache::CurrencyLookupError> =
        cache_api.try_currency(&currency_code);
    let _: Option<Decimal> = cache_api.get_xrate(venue, currency, currency, PriceType::Mid);
    let _: Option<f64> = cache_api.get_mark_xrate(currency, currency);
    let _: Option<GreeksData> = cache_api.greeks(&instrument_id);
    let _: Option<OptionGreeks> = cache_api.option_greeks(&instrument_id);
    let _: Option<OwnOrderBook> = cache_api.own_order_book(&instrument_id);
    #[cfg(feature = "defi")]
    let _: Option<Pool> = cache_api.pool(&instrument_id);
    #[cfg(feature = "defi")]
    let _: Vec<InstrumentId> = cache_api.pool_ids(Some(&venue));
    #[cfg(feature = "defi")]
    let _: Vec<Pool> = cache_api.pools(Some(&venue));
    #[cfg(feature = "defi")]
    let _: Vec<InstrumentId> = cache_api.pool_profiler_ids(Some(&venue));
    #[cfg(feature = "defi")]
    let _: Option<PoolProfiler> = cache_api.pool_profiler(&instrument_id);
    #[cfg(feature = "defi")]
    let _: Vec<PoolProfiler> = cache_api.pool_profilers(Some(&venue));
    let _: Option<AccountAny> = cache_api.account(&account_id);
    let _: Result<AccountAny, crate::cache::AccountLookupError> =
        cache_api.try_account(&account_id);
    let _: Option<AccountAny> = cache_api.account_for_venue(&venue);
    let _: Option<AccountId> = cache_api.account_id(&venue);
    let _: AHashSet<StrategyId> = cache_api.strategy_ids();
    let _: AHashSet<ExecAlgorithmId> = cache_api.exec_algorithm_ids();
    let _: Option<OrderAny> = cache_api.order(&client_order_id);
    let _: Result<OrderAny, crate::cache::OrderLookupError> = cache_api.try_order(&client_order_id);
    let _: bool = cache_api.order_exists(&client_order_id);
    let _: bool = cache_api.is_order_open(&client_order_id);
    let _: bool = cache_api.is_order_closed(&client_order_id);
    let _: bool = cache_api.is_order_active_local(&client_order_id);
    let _: bool = cache_api.is_order_emulated(&client_order_id);
    let _: bool = cache_api.is_order_inflight(&client_order_id);
    let _: Option<ClientOrderId> = cache_api.client_order_id(&venue_order_id);
    let _: Option<VenueOrderId> = cache_api.venue_order_id(&client_order_id);
    let _: Option<ClientId> = cache_api.client_id(&client_order_id);
    let _: AHashSet<ClientOrderId> = cache_api.client_order_ids(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: AHashSet<ClientOrderId> = cache_api.client_order_ids_open(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: AHashSet<ClientOrderId> = cache_api.client_order_ids_closed(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: AHashSet<ClientOrderId> = cache_api.client_order_ids_active_local(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: AHashSet<ClientOrderId> = cache_api.client_order_ids_emulated(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: AHashSet<ClientOrderId> = cache_api.client_order_ids_inflight(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: Vec<OrderAny> = cache_api.orders_open(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: Vec<OrderAny> = cache_api.orders_active_local(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: Vec<OrderAny> = cache_api.orders_emulated(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: Vec<OrderAny> = cache_api.orders_inflight(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: usize = cache_api.orders_open_count(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: usize = cache_api.orders_inflight_count(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: bool = cache_api.has_orders_open(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: bool = cache_api.has_orders_active_local(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: bool = cache_api.has_orders_emulated(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: bool = cache_api.has_orders_inflight(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(OrderSide::Buy),
    );
    let _: Option<OrderList> = cache_api.order_list(&OrderListId::from("OL-001"));
    let _: Vec<OrderList> =
        cache_api.order_lists(None, Some(&instrument_id), Some(&strategy_id), None);
    let _: Option<Position> = cache_api.position(&position_id);
    let _: Option<Position> = cache_api.position_for_order(&client_order_id);
    let _: Option<PositionId> = cache_api.position_id(&client_order_id);
    let _: bool = cache_api.position_exists(&position_id);
    let _: bool = cache_api.is_position_open(&position_id);
    let _: AHashSet<PositionId> = cache_api.position_ids(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: AHashSet<PositionId> = cache_api.position_open_ids(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: AHashSet<PositionId> = cache_api.position_closed_ids(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
    );
    let _: Vec<Position> = cache_api.positions_open(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(PositionSide::Long),
    );
    let _: usize = cache_api.positions_open_count(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(PositionSide::Long),
    );
    let _: bool = cache_api.has_positions_open(
        None,
        Some(&instrument_id),
        Some(&strategy_id),
        Some(&account_id),
        Some(PositionSide::Long),
    );
}

/// Registers a dummy actor and returns its `Rc`.
fn register_dummy(name: &str) -> Rc<UnsafeCell<dyn Actor>> {
    let actor = DummyActor::new(name);
    register_actor(actor)
}

#[rstest]
#[case("actor-001")]
#[case("actor-002")]
fn test_register_and_get(#[case] name: &str) {
    let rc = register_dummy(name);
    // Retrieve by id
    let id = unsafe { &*rc.get() }.id();
    let found = get_actor(&id).expect("actor not found");
    // Should be same Rc pointer
    assert!(Rc::ptr_eq(&rc, &found));
}

#[rstest]
fn test_get_nonexistent() {
    let id = Ustr::from_str("no_such_actor").unwrap();
    assert!(get_actor(&id).is_none());
}

#[should_panic(expected = "Actor for")]
#[rstest]
fn test_get_actor_unchecked_panic() {
    let id = Ustr::from_str("unknown").unwrap();
    // Should panic due to missing actor
    let _guard = get_actor_unchecked::<DummyActor>(&id);
}

#[rstest]
fn test_get_actor_unchecked_mutate() {
    let name = "mutant";
    let _rc = register_dummy(name);
    let id = Ustr::from_str(name).unwrap();

    // Mutate via unchecked - must scope the borrow
    {
        let mut actor_ref = get_actor_unchecked::<DummyActor>(&id);
        actor_ref.count = 42;
    } // Guard dropped here, releasing borrow

    // Read back via unchecked again (now allowed since previous borrow dropped)
    let actor_ref2 = get_actor_unchecked::<DummyActor>(&id);
    assert_eq!(actor_ref2.count, 42);
}

#[rstest]
fn test_subscription_facade_sends_exact_command_matrix(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let now_ns = UnixNanos::from(1_700_000_000_123_456_789);
    clock.borrow_mut().set_time(now_ns);
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let instrument_id = audusd_sim.id;
    let venue = instrument_id.venue;
    let client_id = ClientId::from("MATRIX-CLIENT");
    let data_type = DataType::new("MatrixData", None, None);
    let depth = NonZeroUsize::new(19);
    let interval_ms = NonZeroUsize::new(250).unwrap();
    let bar_type = BarType::from_str(&format!("{instrument_id}-3-MINUTE-LAST-EXTERNAL")).unwrap();
    let series_id = OptionSeriesId::new_derived(
        Venue::from("OPRA"),
        Ustr::from("AAPL"),
        Ustr::from("USD"),
        UnixNanos::from(1_711_036_800_000_000_000),
    );

    let strike_range = StrikeRange::AtmRelative {
        strikes_above: 7,
        strikes_below: 11,
    };

    let snapshot_interval_ms = Some(1_003);
    let params = Params::new([("matrix".to_string(), serde_json::json!(23))].into());
    let caller_client_id = ClientId::from("CALLER-MATRIX-CLIENT");
    let caller_params = Params::new([("matrix".to_string(), serde_json::json!(29))].into());

    for (client_id, params) in [
        (client_id, params.clone()),
        (caller_client_id, caller_params.clone()),
    ] {
        actor.subscribe_data(data_type.clone(), Some(client_id), Some(params.clone()));
        actor.subscribe_instrument(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_instruments(venue, Some(client_id), Some(params.clone()));
        actor.subscribe_book_deltas(
            instrument_id,
            BookType::L3_MBO,
            depth,
            Some(client_id),
            true,
            Some(params.clone()),
        );
        actor.subscribe_book_depth(
            instrument_id,
            BookType::L2_MBP,
            depth,
            Some(client_id),
            false,
            Some(params.clone()),
        );
        actor.subscribe_book_at_interval(
            instrument_id,
            BookType::L1_MBP,
            depth,
            interval_ms,
            Some(client_id),
            Some(params.clone()),
        );
        actor.subscribe_quotes(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_trades(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_bars(bar_type, Some(client_id), Some(params.clone()));
        actor.subscribe_mark_prices(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_index_prices(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_funding_rates(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_instrument_status(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_instrument_close(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_option_greeks(instrument_id, Some(client_id), Some(params));
    }

    actor
        .subscribe_option_chain(
            series_id,
            strike_range.clone(),
            snapshot_interval_ms,
            Some(client_id),
            OptionChainLegSource::QuotesAndTrades,
            Some(OptionChainReference::Bar { bar_type }),
            Some(params.clone()),
        )
        .unwrap();

    actor.unsubscribe_data(
        data_type.clone(),
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_instrument(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_instruments(venue, Some(caller_client_id), Some(caller_params.clone()));
    actor.unsubscribe_book_deltas(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_book_depth(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_book_at_interval(
        instrument_id,
        interval_ms,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_quotes(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_trades(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_bars(
        bar_type,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_mark_prices(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_index_prices(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_funding_rates(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_instrument_status(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_instrument_close(
        instrument_id,
        Some(caller_client_id),
        Some(caller_params.clone()),
    );
    actor.unsubscribe_option_greeks(instrument_id, Some(caller_client_id), Some(caller_params));
    actor.unsubscribe_option_chain(series_id, Some(caller_client_id));

    let commands = saver.get_messages();
    let (subscribe_commands, unsubscribe_commands) = commands.split_at(16);

    let [
        DataCommand::Subscribe(SubscribeCommand::Data(data)),
        DataCommand::Subscribe(SubscribeCommand::Instrument(instrument)),
        DataCommand::Subscribe(SubscribeCommand::Instruments(instruments)),
        DataCommand::Subscribe(SubscribeCommand::BookDeltas(deltas)),
        DataCommand::Subscribe(SubscribeCommand::BookDepth(book_depth)),
        DataCommand::Subscribe(SubscribeCommand::BookSnapshots(snapshots)),
        DataCommand::Subscribe(SubscribeCommand::Quotes(quotes)),
        DataCommand::Subscribe(SubscribeCommand::Trades(trades)),
        DataCommand::Subscribe(SubscribeCommand::Bars(bars)),
        DataCommand::Subscribe(SubscribeCommand::MarkPrices(mark_prices)),
        DataCommand::Subscribe(SubscribeCommand::IndexPrices(index_prices)),
        DataCommand::Subscribe(SubscribeCommand::FundingRates(funding_rates)),
        DataCommand::Subscribe(SubscribeCommand::InstrumentStatus(status)),
        DataCommand::Subscribe(SubscribeCommand::InstrumentClose(close)),
        DataCommand::Subscribe(SubscribeCommand::OptionGreeks(greeks)),
        DataCommand::Subscribe(SubscribeCommand::OptionChain(chain)),
    ] = subscribe_commands
    else {
        panic!("expected exact subscribe command matrix, was {subscribe_commands:?}");
    };

    let [
        DataCommand::Unsubscribe(UnsubscribeCommand::Data(unsub_data)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Instrument(unsub_instrument)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Instruments(unsub_instruments)),
        DataCommand::Unsubscribe(UnsubscribeCommand::BookDeltas(unsub_deltas)),
        DataCommand::Unsubscribe(UnsubscribeCommand::BookDepth(unsub_depth)),
        DataCommand::Unsubscribe(UnsubscribeCommand::BookSnapshots(unsub_snapshots)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(unsub_quotes)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Trades(unsub_trades)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Bars(unsub_bars)),
        DataCommand::Unsubscribe(UnsubscribeCommand::MarkPrices(unsub_mark_prices)),
        DataCommand::Unsubscribe(UnsubscribeCommand::IndexPrices(unsub_index_prices)),
        DataCommand::Unsubscribe(UnsubscribeCommand::FundingRates(unsub_funding_rates)),
        DataCommand::Unsubscribe(UnsubscribeCommand::InstrumentStatus(unsub_status)),
        DataCommand::Unsubscribe(UnsubscribeCommand::InstrumentClose(unsub_close)),
        DataCommand::Unsubscribe(UnsubscribeCommand::OptionGreeks(unsub_greeks)),
        DataCommand::Unsubscribe(UnsubscribeCommand::OptionChain(unsub_chain)),
    ] = unsubscribe_commands
    else {
        panic!("expected exact unsubscribe command matrix, was {unsubscribe_commands:?}");
    };

    let subscriptions = subscribe_commands
        .iter()
        .map(|command| match command {
            DataCommand::Subscribe(command) => command,
            _ => unreachable!(),
        })
        .collect::<Vec<_>>();

    let unsubscriptions = unsubscribe_commands
        .iter()
        .map(|command| match command {
            DataCommand::Unsubscribe(command) => command,
            _ => unreachable!(),
        })
        .collect::<Vec<_>>();

    let expected_venues = [None]
        .into_iter()
        .chain(std::iter::repeat_n(Some(venue), 14))
        .chain([Some(series_id.venue)])
        .collect::<Vec<_>>();
    assert_eq!(
        subscriptions
            .iter()
            .map(|command| command.client_id().copied())
            .collect::<Vec<_>>(),
        vec![Some(client_id); 16]
    );
    assert_eq!(
        unsubscriptions
            .iter()
            .map(|command| command.client_id().copied())
            .collect::<Vec<_>>(),
        vec![Some(client_id); 16]
    );
    assert_eq!(
        subscriptions
            .iter()
            .map(|command| command.ts_init())
            .collect::<Vec<_>>(),
        vec![now_ns; 16]
    );
    assert_eq!(
        unsubscriptions
            .iter()
            .map(|command| command.ts_init())
            .collect::<Vec<_>>(),
        vec![now_ns; 16]
    );
    assert!(
        subscriptions
            .iter()
            .all(|command| command.correlation_id().is_none())
    );

    for (subscribe, unsubscribe) in subscriptions.iter().zip(&unsubscriptions) {
        let expected = matches!(
            subscribe,
            SubscribeCommand::BookDeltas(_)
                | SubscribeCommand::BookDepth(_)
                | SubscribeCommand::BookSnapshots(_)
                | SubscribeCommand::OptionChain(_)
        )
        .then(|| subscribe.command_id());
        assert_eq!(unsubscribe.correlation_id(), expected);
    }

    assert_eq!(
        subscriptions
            .iter()
            .map(|command| command.params())
            .collect::<Vec<_>>(),
        vec![Some(&params); 16]
    );
    assert_eq!(
        subscriptions
            .iter()
            .map(|command| command.venue().copied())
            .collect::<Vec<_>>(),
        expected_venues
    );
    assert_eq!(
        unsubscriptions
            .iter()
            .map(|command| command.venue().copied())
            .collect::<Vec<_>>(),
        expected_venues
    );
    let command_ids = subscriptions
        .iter()
        .map(|command| command.command_id())
        .chain(unsubscriptions.iter().map(|command| command.command_id()))
        .collect::<AHashSet<_>>();
    assert_eq!(command_ids.len(), 32);

    assert_eq!((&data.data_type, data.venue), (&data_type, None));
    assert_eq!(instruments.venue, venue);
    assert_eq!(
        [
            instrument.single_instrument_id().unwrap(),
            deltas.single_instrument_id().unwrap(),
            book_depth.single_instrument_id().unwrap(),
            snapshots.single_instrument_id().unwrap(),
            quotes.single_instrument_id().unwrap(),
            trades.single_instrument_id().unwrap(),
            mark_prices.single_instrument_id().unwrap(),
            index_prices.single_instrument_id().unwrap(),
            funding_rates.single_instrument_id().unwrap(),
            status.single_instrument_id().unwrap(),
            close.single_instrument_id().unwrap(),
            greeks.single_instrument_id().unwrap(),
        ],
        [instrument_id; 12]
    );
    assert_eq!(
        (deltas.book_type, deltas.depth, deltas.managed),
        (BookType::L3_MBO, depth, true)
    );
    assert_eq!(
        (book_depth.book_type, book_depth.depth, book_depth.managed),
        (BookType::L2_MBP, depth, false)
    );
    assert_eq!(
        (snapshots.book_type, snapshots.depth, snapshots.interval_ms,),
        (BookType::L1_MBP, depth, interval_ms)
    );
    assert_eq!(bars.bar_types, vec![bar_type]);
    assert_eq!(
        (
            chain.series_id,
            &chain.strike_range,
            chain.snapshot_interval_ms,
        ),
        (series_id, &strike_range, snapshot_interval_ms)
    );
    assert_eq!(chain.leg_source, OptionChainLegSource::QuotesAndTrades);
    assert_eq!(
        chain.atm_reference,
        Some(OptionChainReference::Bar { bar_type })
    );

    assert_eq!(
        (&unsub_data.data_type, unsub_data.venue),
        (&data_type, None)
    );
    assert_eq!(unsub_instruments.venue, venue);
    assert_eq!(
        [
            unsub_instrument.single_instrument_id().unwrap(),
            unsub_deltas.single_instrument_id().unwrap(),
            unsub_depth.single_instrument_id().unwrap(),
            unsub_snapshots.single_instrument_id().unwrap(),
            unsub_quotes.single_instrument_id().unwrap(),
            unsub_trades.single_instrument_id().unwrap(),
            unsub_mark_prices.single_instrument_id().unwrap(),
            unsub_index_prices.single_instrument_id().unwrap(),
            unsub_funding_rates.single_instrument_id().unwrap(),
            unsub_status.single_instrument_id().unwrap(),
            unsub_close.single_instrument_id().unwrap(),
            unsub_greeks.single_instrument_id().unwrap(),
        ],
        [instrument_id; 12]
    );
    assert_eq!(unsub_snapshots.interval_ms, interval_ms);
    assert_eq!(unsub_bars.bar_types, vec![bar_type]);
    assert_eq!(unsub_chain.series_id, series_id);
    assert_eq!(
        [
            unsub_data.params.as_ref(),
            unsub_instrument.params.as_ref(),
            unsub_instruments.params.as_ref(),
            unsub_deltas.params.as_ref(),
            unsub_depth.params.as_ref(),
            unsub_snapshots.params.as_ref(),
            unsub_quotes.params.as_ref(),
            unsub_trades.params.as_ref(),
            unsub_bars.params.as_ref(),
            unsub_mark_prices.params.as_ref(),
            unsub_index_prices.params.as_ref(),
            unsub_funding_rates.params.as_ref(),
            unsub_status.params.as_ref(),
            unsub_close.params.as_ref(),
            unsub_greeks.params.as_ref(),
            unsub_chain.params.as_ref(),
        ],
        [Some(&params); 16]
    );
}

#[rstest]
fn test_trade_lists_preserve_explicit_client_and_synthetic_routes(
    #[values("OTHER", "SYNTH")] second_venue: &str,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let now = UnixNanos::from(47);
    clock.borrow_mut().set_time(now);
    let actor_id = register_data_actor(clock, cache, trader_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first = InstrumentId::from("BTC/USD.SIM");
    let second = InstrumentId::from(format!("ETH/USD.{second_venue}").as_str());
    let third = InstrumentId::from("SOL/USD.SIM");
    let client_id = Some(ClientId::from("ORIGINAL"));
    let params: Params = serde_json::from_value(serde_json::json!({"route": 59})).unwrap();

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        actor.subscribe_trades(
            [third, second, first, third],
            client_id,
            Some(params.clone()),
        );
        actor.subscribe_trades([first, second], client_id, None);
        actor.unsubscribe_trades(
            [first, third, second],
            Some(ClientId::from("FALLBACK")),
            None,
        );
    }

    let commands = saver.get_messages();

    let expected_subscribes = if second_venue == "SYNTH" {
        vec![
            (vec![third, first], Some(first.venue)),
            (vec![second], Some(second.venue)),
        ]
    } else {
        vec![(vec![third, second, first], None)]
    };

    let subscribe_count = expected_subscribes.len();

    let releases = if second_venue == "SYNTH" {
        vec![
            (false, vec![first, third], Some(first.venue)),
            (false, vec![second], Some(second.venue)),
        ]
    } else {
        vec![(false, vec![first, third, second], None)]
    };

    let release_count = releases.len();
    let expected = expected_subscribes
        .into_iter()
        .map(|(ids, venue)| (true, ids, venue))
        .chain(releases)
        .collect::<Vec<_>>();
    assert_eq!(commands.len(), subscribe_count + release_count);
    let mut identities = AHashSet::new();

    for (command, (subscribe, ids, venue)) in commands.iter().zip(expected) {
        let actual = match command {
            DataCommand::Subscribe(SubscribeCommand::Trades(cmd)) => {
                assert!(subscribe);
                serde_json::to_value(cmd).unwrap()
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(cmd)) => {
                assert!(!subscribe);
                serde_json::to_value(cmd).unwrap()
            }
            _ => panic!("unexpected trade command {command:?}"),
        };

        let command_id: UUID4 = serde_json::from_value(actual["command_id"].clone()).unwrap();
        identities.insert(command_id);
        assert_eq!(
            actual,
            serde_json::json!({
                "instrument_ids": ids, "client_id": client_id, "venue": venue,
                "command_id": command_id, "ts_init": now, "correlation_id": null, "params": params,
            })
        );
    }

    assert_eq!(identities.len(), commands.len());
}

#[rstest]
fn test_quote_list_release_preserves_acquisition_boundaries(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let now = UnixNanos::from(23);
    clock.borrow_mut().set_time(now);
    let actor_id = register_data_actor(clock, cache, trader_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first = InstrumentId::from("(1)ESM4___((1))ESU4.GLBX");
    let second = InstrumentId::from("ESM4.GLBX");
    let params: Params =
        serde_json::from_value(serde_json::json!({"aggregate_spread_quotes": true})).unwrap();

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        actor.subscribe_quotes(first, None, Some(params.clone()));
        actor.subscribe_quotes(second, None, Some(params.clone()));
        actor.unsubscribe_quotes([first, second], None, Some(params.clone()));
    }

    let commands = saver.get_messages();

    let [
        DataCommand::Subscribe(SubscribeCommand::Quotes(first_subscribe)),
        DataCommand::Subscribe(SubscribeCommand::Quotes(second_subscribe)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(first_release)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(second_release)),
    ] = commands.as_slice()
    else {
        panic!("expected separate release for each acquisition, was {commands:?}");
    };

    assert_eq!(first_subscribe.instrument_ids, [first]);
    assert_eq!(second_subscribe.instrument_ids, [second]);
    assert_eq!(first_release.instrument_ids, [first]);
    assert_eq!(second_release.instrument_ids, [second]);
    assert_eq!(
        [first_release.client_id, second_release.client_id],
        [None, None]
    );
    assert_eq!(
        [first_release.venue, second_release.venue],
        [Some(first.venue), Some(second.venue)]
    );
    assert_eq!(
        [
            first_release.params.as_ref(),
            second_release.params.as_ref()
        ],
        [Some(&params), Some(&params)]
    );
    assert_eq!([first_release.ts_init, second_release.ts_init], [now; 2]);
    assert_eq!(
        [first_release.correlation_id, second_release.correlation_id],
        [None, None]
    );
    assert_ne!(first_release.command_id, second_release.command_id);
    assert_ne!(first_release.command_id, first_subscribe.command_id);
    assert_ne!(second_release.command_id, second_subscribe.command_id);
}

#[rstest]
#[case::quotes(true)]
#[case::trades(false)]
fn test_identifier_list_subscriptions_retain_each_instrument_route(
    #[case] quotes: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let now = UnixNanos::from(123_456_789);
    clock.borrow_mut().set_time(now);
    let actor_id = register_data_actor(clock, cache, trader_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first = InstrumentId::from("BTC/USD.SIM");
    let second = InstrumentId::from("ETH/USD.OTHER");
    let third = InstrumentId::from("SOL/USD.SIM");
    let first_client = ClientId::from("FIRST-CLIENT");
    let second_client = ClientId::from("SECOND-CLIENT");
    let first_params: Params = serde_json::from_value(serde_json::json!({"route": 37})).unwrap();
    let second_params: Params = serde_json::from_value(serde_json::json!({"route": 59})).unwrap();

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        if quotes {
            actor.subscribe_quotes(
                [second, first, second],
                Some(first_client),
                Some(first_params.clone()),
            );
            actor.subscribe_quotes(first, Some(second_client), Some(second_params.clone()));
            actor.unsubscribe_quotes(
                [second, second],
                Some(second_client),
                Some(second_params.clone()),
            );
            actor.subscribe_quotes(
                vec![first, third],
                Some(second_client),
                Some(second_params.clone()),
            );
            actor.unsubscribe_quotes(
                [third, second, first, third],
                Some(second_client),
                Some(second_params.clone()),
            );
        } else {
            actor.subscribe_trades(
                [second, first, second],
                Some(first_client),
                Some(first_params.clone()),
            );
            actor.subscribe_trades(first, Some(second_client), Some(second_params.clone()));
            actor.unsubscribe_trades(
                [second, second],
                Some(second_client),
                Some(second_params.clone()),
            );
            actor.subscribe_trades(
                vec![first, third],
                Some(second_client),
                Some(second_params.clone()),
            );
            actor.unsubscribe_trades(
                [third, second, first, third],
                Some(second_client),
                Some(second_params.clone()),
            );
        }
    }

    let expected = vec![
        (true, vec![second, first], first_client, None, &first_params),
        (false, vec![second], first_client, None, &first_params),
        (
            true,
            vec![third],
            second_client,
            Some(first.venue),
            &second_params,
        ),
        (
            false,
            vec![third],
            second_client,
            Some(first.venue),
            &second_params,
        ),
        (false, vec![first], first_client, None, &first_params),
    ];

    let commands = saver.get_messages();
    assert_eq!(commands.len(), expected.len());
    let mut command_ids = Vec::new();

    for (command, (subscribe, ids, client_id, venue, params)) in commands.iter().zip(expected) {
        let (actual_subscribe, data) = match command {
            DataCommand::Subscribe(SubscribeCommand::Quotes(cmd)) if quotes => {
                (true, serde_json::to_value(cmd).unwrap())
            }
            DataCommand::Subscribe(SubscribeCommand::Trades(cmd)) if !quotes => {
                (true, serde_json::to_value(cmd).unwrap())
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(cmd)) if quotes => {
                (false, serde_json::to_value(cmd).unwrap())
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(cmd)) if !quotes => {
                (false, serde_json::to_value(cmd).unwrap())
            }
            _ => panic!("Unexpected subscription command {command:?}"),
        };

        let command_id: UUID4 = serde_json::from_value(data["command_id"].clone()).unwrap();
        command_ids.push(command_id);
        let mut expected_data = serde_json::json!({
            "client_id": client_id,
            "venue": venue,
            "command_id": command_id,
            "ts_init": now,
            "correlation_id": null,
            "params": params,
        });

        expected_data["instrument_ids"] = serde_json::to_value(ids).unwrap();

        assert_eq!(actual_subscribe, subscribe);
        assert_eq!(data, expected_data);
    }

    assert_ne!(command_ids[3], command_ids[4]);
    assert_eq!(command_ids.into_iter().collect::<AHashSet<_>>().len(), 5);
}

#[rstest]
#[case::quotes(true)]
#[case::trades(false)]
fn test_identifier_list_subscription_delivers_and_releases_each_topic(
    #[case] quotes: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let (handler, _) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first = InstrumentId::from("BTC/USD.SIM");
    let second = InstrumentId::from("ETH/USD.SIM");

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        actor.start().unwrap();
        if quotes {
            actor.subscribe_quotes([second, first, second], None, None);
        } else {
            actor.subscribe_trades([second, first, second], None, None);
        }
    }

    let quote_first = QuoteTick {
        instrument_id: first,
        ts_init: UnixNanos::from(17),
        ..QuoteTick::default()
    };

    let quote_second = QuoteTick {
        instrument_id: second,
        ts_init: UnixNanos::from(23),
        ..QuoteTick::default()
    };

    let trade_first = TradeTick {
        instrument_id: first,
        ts_init: UnixNanos::from(31),
        ..TradeTick::default()
    };

    let trade_second = TradeTick {
        instrument_id: second,
        ts_init: UnixNanos::from(41),
        ..TradeTick::default()
    };

    if quotes {
        msgbus::publish_quote(get_quotes_topic(first), &quote_first);
        msgbus::publish_quote(get_quotes_topic(second), &quote_second);
    } else {
        msgbus::publish_trade(get_trades_topic(first), &trade_first);
        msgbus::publish_trade(get_trades_topic(second), &trade_second);
    }

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        if quotes {
            actor.unsubscribe_quotes([first], None, None);
        } else {
            actor.unsubscribe_trades([first], None, None);
        }
    }

    if quotes {
        msgbus::publish_quote(get_quotes_topic(first), &quote_first);
        msgbus::publish_quote(get_quotes_topic(second), &quote_second);
    } else {
        msgbus::publish_trade(get_trades_topic(first), &trade_first);
        msgbus::publish_trade(get_trades_topic(second), &trade_second);
    }

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        if quotes {
            actor.unsubscribe_quotes([first, second], None, None);
        } else {
            actor.unsubscribe_trades([first, second], None, None);
        }
    }

    if quotes {
        msgbus::publish_quote(get_quotes_topic(second), &quote_second);
    } else {
        msgbus::publish_trade(get_trades_topic(second), &trade_second);
    }

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(
        actor.received_quotes,
        if quotes {
            vec![quote_first, quote_second, quote_second]
        } else {
            vec![]
        }
    );
    assert_eq!(
        actor.received_trades,
        if quotes {
            vec![]
        } else {
            vec![trade_first, trade_second, trade_second]
        }
    );
}

#[rstest]
#[case::quotes_subscribe(true, true)]
#[case::quotes_unsubscribe(true, false)]
#[case::trades_subscribe(false, true)]
#[case::trades_unsubscribe(false, false)]
fn test_invalid_identifier_list_has_no_subscription_effects(
    #[case] quotes: bool,
    #[case] subscribe: bool,
    #[values(false, true)] mixed_venues: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first = InstrumentId::from("BTC/USD.SIM");
    let second = InstrumentId::from("ETH/USD.OTHER");

    let ids = if mixed_venues {
        vec![first, second]
    } else {
        vec![]
    };

    if mixed_venues && !subscribe {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        let client_id = Some(ClientId::from("ORIGINAL"));
        if quotes {
            actor.subscribe_quotes(&ids, client_id, None);
        } else {
            actor.subscribe_trades(&ids, client_id, None);
        }
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        match (quotes, subscribe) {
            (true, true) => actor.subscribe_quotes(ids, None, None),
            (true, false) => actor.unsubscribe_quotes(ids, None, None),
            (false, true) => actor.subscribe_trades(ids, None, None),
            (false, false) => actor.unsubscribe_trades(ids, None, None),
        }
    }));

    let panic = result.unwrap_err();
    let message = panic.downcast_ref::<String>().unwrap();
    let prefix = match (quotes, subscribe) {
        (true, true) => "invalid quote subscription identifier list or parameters",
        (true, false) => "invalid quote subscription identifier list",
        (false, _) => "invalid trade subscription identifier list",
    };
    assert_eq!(
        message.lines().next().unwrap(),
        if mixed_venues {
            format!("{prefix}: multiple instrument venues require an explicit client ID")
        } else {
            format!("{prefix}: instrument IDs cannot be empty")
        }
    );
    assert_eq!(
        saver.get_messages().len(),
        usize::from(mixed_venues && !subscribe)
    );

    for id in [first, second] {
        assert_eq!(
            msgbus::exact_subscriber_count_quotes(get_quotes_topic(id)),
            usize::from(mixed_venues && !subscribe && quotes),
        );
        assert_eq!(
            msgbus::exact_subscriber_count_trades(get_trades_topic(id)),
            usize::from(mixed_venues && !subscribe && !quotes),
        );
    }
}

#[rstest]
fn test_release_subscriptions_emits_retained_unsubscribe_commands(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let subscribe_ns = UnixNanos::from(1_700_000_000_123_456_789);
    let release_ns = UnixNanos::from(1_700_000_001_987_654_321);
    clock.borrow_mut().set_time(subscribe_ns);
    let actor_id = register_data_actor(clock.clone(), cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );

    let instrument_id = audusd_sim.id;
    let data_type = DataType::new("RetainedData", None, None);
    let data_client_id = ClientId::from("RETAINED-DATA-CLIENT");
    let book_client_id = ClientId::from("RETAINED-BOOK-CLIENT");
    let bar_client_id = ClientId::from("RETAINED-BAR-CLIENT");
    let chain_client_id = ClientId::from("RETAINED-CHAIN-CLIENT");
    let remaining_client_id = ClientId::from("RETAINED-REMAINING-CLIENT");
    let interval_ms = NonZeroUsize::new(347).unwrap();
    let bar_type = BarType::from_str(&format!("{instrument_id}-3-MINUTE-LAST-EXTERNAL")).unwrap();
    let series_id = OptionSeriesId::new_derived(
        Venue::from("OPRA"),
        Ustr::from("MSFT"),
        Ustr::from("USD"),
        UnixNanos::from(1_721_174_400_000_000_000),
    );
    let data_params = Params::new([("data-route".to_string(), serde_json::json!(31))].into());
    let book_params = Params::new([("book-route".to_string(), serde_json::json!(37))].into());
    let bar_params = Params::new([("bar-route".to_string(), serde_json::json!(41))].into());
    let chain_params = Params::new([("chain-route".to_string(), serde_json::json!(43))].into());
    let remaining_params =
        Params::new([("remaining-route".to_string(), serde_json::json!(47))].into());

    actor.subscribe_data(
        data_type.clone(),
        Some(data_client_id),
        Some(data_params.clone()),
    );
    actor.subscribe_book_at_interval(
        instrument_id,
        BookType::L3_MBO,
        NonZeroUsize::new(29),
        interval_ms,
        Some(book_client_id),
        Some(book_params.clone()),
    );
    actor.subscribe_bars(bar_type, Some(bar_client_id), Some(bar_params.clone()));
    actor
        .subscribe_option_chain(
            series_id,
            StrikeRange::AtmRelative {
                strikes_above: 13,
                strikes_below: 17,
            },
            Some(1_009),
            Some(chain_client_id),
            OptionChainLegSource::Quotes,
            None,
            Some(chain_params),
        )
        .unwrap();

    actor.subscribe_instrument(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_instruments(
        instrument_id.venue,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_book_deltas(
        instrument_id,
        BookType::L2_MBP,
        NonZeroUsize::new(23),
        Some(remaining_client_id),
        false,
        Some(remaining_params.clone()),
    );
    actor.subscribe_book_depth(
        instrument_id,
        BookType::L2_MBP,
        None,
        Some(remaining_client_id),
        false,
        Some(remaining_params.clone()),
    );
    actor.subscribe_quotes(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_trades(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_mark_prices(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_index_prices(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_funding_rates(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_instrument_status(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_instrument_close(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );
    actor.subscribe_option_greeks(
        instrument_id,
        Some(remaining_client_id),
        Some(remaining_params.clone()),
    );

    let subscribe_ids = saver
        .get_messages()
        .iter()
        .filter_map(|command| match command {
            DataCommand::Subscribe(command) => Some(command.command_id()),
            _ => None,
        })
        .collect::<AHashSet<_>>();

    assert_eq!(subscribe_ids.len(), 16);

    let snapshot_subscription_id = saver
        .get_messages()
        .iter()
        .find_map(|command| match command {
            DataCommand::Subscribe(SubscribeCommand::BookSnapshots(command)) => {
                Some(command.command_id)
            }
            _ => None,
        })
        .unwrap();

    saver.clear();
    clock.borrow_mut().set_time(release_ns);

    actor.release_subscriptions();
    actor.release_subscriptions();

    let commands = saver.get_messages();
    assert_eq!(commands.len(), 16);

    let command_ids = commands
        .iter()
        .map(|command| match command {
            DataCommand::Unsubscribe(command) => command.command_id(),
            other => panic!("expected unsubscribe command, was {other:?}"),
        })
        .collect::<AHashSet<_>>();

    assert_eq!(command_ids.len(), 16);
    assert!(command_ids.is_disjoint(&subscribe_ids));

    let assert_remaining_identity = |client_id, params: Option<&Params>| {
        assert_eq!(client_id, Some(remaining_client_id));
        assert_eq!(params, Some(&remaining_params));
    };

    let mut released = commands
        .iter()
        .map(|command| match command {
            DataCommand::Unsubscribe(UnsubscribeCommand::Data(_)) => "data",
            DataCommand::Unsubscribe(UnsubscribeCommand::Instrument(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "instrument"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Instruments(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "instruments"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::BookDeltas(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "book_deltas"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::BookDepth(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "book_depth"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::BookSnapshots(_)) => "book_snapshots",
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "quotes"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "trades"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Bars(_)) => "bars",
            DataCommand::Unsubscribe(UnsubscribeCommand::MarkPrices(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "mark_prices"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::IndexPrices(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "index_prices"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::FundingRates(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "funding_rates"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::InstrumentStatus(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "instrument_status"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::InstrumentClose(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "instrument_close"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::OptionGreeks(command)) => {
                assert_remaining_identity(command.client_id, command.params.as_ref());
                "option_greeks"
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::OptionChain(_)) => "option_chain",
            other => panic!("expected standard unsubscribe command, was {other:?}"),
        })
        .collect::<Vec<_>>();

    released.sort_unstable();
    assert_eq!(
        released,
        [
            "bars",
            "book_deltas",
            "book_depth",
            "book_snapshots",
            "data",
            "funding_rates",
            "index_prices",
            "instrument",
            "instrument_close",
            "instrument_status",
            "instruments",
            "mark_prices",
            "option_chain",
            "option_greeks",
            "quotes",
            "trades",
        ]
    );

    let data = commands.iter().find_map(|command| match command {
        DataCommand::Unsubscribe(UnsubscribeCommand::Data(command)) => Some(command),
        _ => None,
    });

    let snapshots = commands.iter().find_map(|command| match command {
        DataCommand::Unsubscribe(UnsubscribeCommand::BookSnapshots(command)) => Some(command),
        _ => None,
    });

    let bars = commands.iter().find_map(|command| match command {
        DataCommand::Unsubscribe(UnsubscribeCommand::Bars(command)) => Some(command),
        _ => None,
    });

    let chain = commands.iter().find_map(|command| match command {
        DataCommand::Unsubscribe(UnsubscribeCommand::OptionChain(command)) => Some(command),
        _ => None,
    });

    assert_eq!(
        data.map(|command| (
            &command.data_type,
            command.client_id,
            command.venue,
            command.ts_init,
            command.correlation_id,
            command.params.as_ref(),
        )),
        Some((
            &data_type,
            Some(data_client_id),
            None,
            release_ns,
            None,
            Some(&data_params),
        ))
    );
    assert_eq!(
        snapshots.map(|command| (
            command.single_instrument_id().unwrap(),
            command.interval_ms,
            command.client_id,
            command.venue,
            command.ts_init,
            command.correlation_id,
            command.params.as_ref(),
        )),
        Some((
            instrument_id,
            interval_ms,
            Some(book_client_id),
            Some(instrument_id.venue),
            release_ns,
            Some(snapshot_subscription_id),
            Some(&book_params),
        ))
    );
    assert_eq!(
        bars.map(|command| (
            command.single_bar_type().unwrap(),
            command.client_id,
            command.venue,
            command.ts_init,
            command.correlation_id,
            command.params.as_ref(),
        )),
        Some((
            bar_type,
            Some(bar_client_id),
            Some(instrument_id.venue),
            release_ns,
            None,
            Some(&bar_params),
        ))
    );
    assert_eq!(
        chain.map(|command| (
            command.series_id,
            command.client_id,
            command.venue,
            command.ts_init,
        )),
        Some((
            series_id,
            Some(chain_client_id),
            Some(series_id.venue),
            release_ns,
        ))
    );
}

#[rstest]
fn test_release_subscriptions_emits_commands_in_topic_order(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );

    let instrument_ids = [
        InstrumentId::from("AUD/USD.SIM"),
        InstrumentId::from("CAD/USD.SIM"),
        InstrumentId::from("CHF/USD.SIM"),
        InstrumentId::from("EUR/USD.SIM"),
        InstrumentId::from("GBP/USD.SIM"),
        InstrumentId::from("JPY/USD.SIM"),
        InstrumentId::from("NZD/USD.SIM"),
        InstrumentId::from("SGD/USD.SIM"),
    ];

    for instrument_id in instrument_ids.iter().rev() {
        actor.subscribe_quotes(*instrument_id, None, None);
    }

    saver.clear();

    actor.release_subscriptions();

    let released = saver
        .get_messages()
        .iter()
        .map(|command| match command {
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command)) => {
                command.single_instrument_id().unwrap()
            }
            other => panic!("expected quotes unsubscribe command, was {other:?}"),
        })
        .collect::<Vec<_>>();

    let mut expected = instrument_ids;
    expected.sort_unstable_by(|left, right| {
        get_quotes_topic(*left)
            .as_ref()
            .cmp(get_quotes_topic(*right).as_ref())
    });

    assert_eq!(released, expected);
}

#[rstest]
fn test_duplicate_subscription_keeps_first_identity(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first_client_id = ClientId::from("FIRST-QUOTE-CLIENT");
    let second_client_id = ClientId::from("SECOND-QUOTE-CLIENT");
    let first_params = Params::new([("route".to_string(), serde_json::json!(53))].into());
    let second_params = Params::new([("route".to_string(), serde_json::json!(59))].into());

    actor.subscribe_quotes(
        audusd_sim.id,
        Some(first_client_id),
        Some(first_params.clone()),
    );
    actor.subscribe_quotes(
        audusd_sim.id,
        Some(second_client_id),
        Some(second_params.clone()),
    );

    assert_eq!(saver.get_messages().len(), 1);
    saver.clear();
    actor.unsubscribe_quotes(audusd_sim.id, Some(second_client_id), Some(second_params));

    let commands = saver.get_messages();

    let [DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))] = commands.as_slice()
    else {
        panic!("expected one retained quotes unsubscribe, was {commands:?}");
    };

    assert_eq!(command.instrument_ids, vec![audusd_sim.id]);
    assert_eq!(command.client_id, Some(first_client_id));
    assert_eq!(command.venue, Some(audusd_sim.id.venue));
    assert_eq!(command.params.as_ref(), Some(&first_params));
}

#[rstest]
fn test_repeated_unsubscribe_does_not_emit_fallback_command(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let client_id = ClientId::from("QUOTE-CLIENT");

    actor.subscribe_quotes(audusd_sim.id, Some(client_id), None);
    saver.clear();

    actor.unsubscribe_quotes(audusd_sim.id, Some(client_id), None);
    actor.unsubscribe_quotes(audusd_sim.id, Some(client_id), None);

    let commands = saver.get_messages();

    let [DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))] = commands.as_slice()
    else {
        panic!("expected one retained quotes unsubscribe, was {commands:?}");
    };

    assert_eq!(command.instrument_ids, vec![audusd_sim.id]);
    assert_eq!(command.client_id, Some(client_id));
}

#[rstest]
fn test_reset_releases_subscription_before_restart(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let bar_type = BarType::from_str(&format!("{}-1-MINUTE-LAST-INTERNAL", audusd_sim.id)).unwrap();

    actor.start().unwrap();
    actor.subscribe_bars(bar_type, None, None);
    assert_eq!(actor.core.bar_handler_count(), 1);
    saver.clear();

    actor.stop().unwrap();
    actor.reset().unwrap();

    let commands = saver.get_messages();

    let [DataCommand::Unsubscribe(UnsubscribeCommand::Bars(command))] = commands.as_slice() else {
        panic!("expected one bars unsubscribe on reset, was {commands:?}");
    };

    assert_eq!(command.bar_types, vec![bar_type]);
    assert_eq!(actor.core.bar_handler_count(), 0);
    saver.clear();

    actor.start().unwrap();
    actor.subscribe_bars(bar_type, None, None);

    let commands = saver.get_messages();

    let [DataCommand::Subscribe(SubscribeCommand::Bars(command))] = commands.as_slice() else {
        panic!("expected one bars subscribe after restart, was {commands:?}");
    };

    assert_eq!(command.bar_types, vec![bar_type]);
    assert_eq!(actor.core.bar_handler_count(), 1);
}

#[rstest]
fn test_option_chain_duplicate_subscription_keeps_first_identity(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let series_id = OptionSeriesId::new_derived(
        Venue::from("OPRA"),
        Ustr::from("AAPL"),
        Ustr::from("USD"),
        UnixNanos::from(1_711_036_800_000_000_000),
    );
    let first_client_id = ClientId::from("FIRST-CHAIN-CLIENT");
    let second_client_id = ClientId::from("SECOND-CHAIN-CLIENT");
    let fallback_client_id = ClientId::from("FALLBACK-CHAIN-CLIENT");

    let first_range = StrikeRange::AtmRelative {
        strikes_above: 3,
        strikes_below: 5,
    };

    let second_range = StrikeRange::AtmRelative {
        strikes_above: 7,
        strikes_below: 11,
    };

    actor
        .subscribe_option_chain(
            series_id,
            first_range.clone(),
            Some(1_000),
            Some(first_client_id),
            OptionChainLegSource::Quotes,
            None,
            None,
        )
        .unwrap();
    actor
        .subscribe_option_chain(
            series_id,
            second_range,
            Some(2_000),
            Some(second_client_id),
            OptionChainLegSource::Quotes,
            None,
            None,
        )
        .unwrap();

    assert_eq!(get_message_bus().borrow().option_chain_owners.len(), 1,);

    let commands = saver.get_messages();

    let [DataCommand::Subscribe(SubscribeCommand::OptionChain(first))] = commands.as_slice() else {
        panic!("expected one option chain subscribe command, was {commands:?}");
    };

    assert_eq!(first.series_id, series_id);
    assert_eq!(first.strike_range, first_range);
    assert_eq!(first.snapshot_interval_ms, Some(1_000));
    assert_eq!(first.client_id, Some(first_client_id));
    assert_eq!(first.correlation_id, None);
    let owner_id = first.command_id;

    saver.clear();
    actor.unsubscribe_option_chain(series_id, Some(fallback_client_id));

    let commands = saver.get_messages();

    let [DataCommand::Unsubscribe(UnsubscribeCommand::OptionChain(command))] = commands.as_slice()
    else {
        panic!("expected one option chain unsubscribe command, was {commands:?}");
    };

    assert_eq!(command.series_id, series_id);
    assert_eq!(command.client_id, Some(first_client_id));
    assert_eq!(command.correlation_id, Some(owner_id));
    assert_eq!(get_message_bus().borrow().option_chain_owners.len(), 0,);
}

#[rstest]
fn test_subscribe_and_receive_custom_data(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let data_type = DataType::new(TestActorCustomData::type_name_static(), None, None);
    actor.subscribe_data(data_type.clone(), None, None);

    let topic = get_custom_topic(&data_type);
    let data = make_test_custom_data("CustomData-01");
    msgbus::publish_any(topic, &data);
    let data = make_test_custom_data("CustomData-02");
    msgbus::publish_any(topic, &data);

    assert_eq!(actor.received_data.len(), 2);
}

#[rstest]
fn test_local_custom_subscription_upgrades_to_client_backed(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let data_type = DataType::new(TestActorCustomData::type_name_static(), None, None);
    let topic = get_custom_topic(&data_type);
    let client_id = ClientId::new("CUSTOM-DATA-CLIENT");
    let params = Params::new([("source".to_string(), serde_json::json!("remote"))].into());

    actor.subscribe_data(data_type.clone(), None, None);
    assert!(saver.get_messages().is_empty());
    assert_eq!(msgbus::subscriptions_count_any(topic).unwrap(), 1);

    actor.subscribe_data(data_type.clone(), Some(client_id), Some(params.clone()));

    let commands = saver.get_messages();

    let [DataCommand::Subscribe(SubscribeCommand::Data(subscribe))] = commands.as_slice() else {
        panic!("expected one custom-data subscribe, was {commands:?}");
    };

    assert_eq!(subscribe.data_type, data_type);
    assert_eq!(subscribe.client_id, Some(client_id));
    assert_eq!(subscribe.params.as_ref(), Some(&params));
    assert_eq!(msgbus::subscriptions_count_any(topic).unwrap(), 1);
    saver.clear();

    actor.unsubscribe_data(data_type.clone(), None, None);

    let commands = saver.get_messages();

    let [DataCommand::Unsubscribe(UnsubscribeCommand::Data(unsubscribe))] = commands.as_slice()
    else {
        panic!("expected one custom-data unsubscribe, was {commands:?}");
    };

    assert_eq!(unsubscribe.data_type, data_type);
    assert_eq!(unsubscribe.client_id, Some(client_id));
    assert_eq!(unsubscribe.params.as_ref(), Some(&params));
    assert_eq!(msgbus::subscriptions_count_any(topic).unwrap(), 0);
}

#[rstest]
fn test_unsubscribe_custom_data(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let data_type = DataType::new(TestActorCustomData::type_name_static(), None, None);
    actor.subscribe_data(data_type.clone(), None, None);

    let topic = get_custom_topic(&data_type);
    let first = make_test_custom_data("CustomData-01");
    msgbus::publish_any(topic, &first);
    let second = make_test_custom_data("CustomData-02");
    msgbus::publish_any(topic, &second);

    actor.unsubscribe_data(data_type, None, None);

    // Publish more data
    let data = make_test_custom_data("CustomData-03");
    msgbus::publish_any(topic, &data);
    let data = make_test_custom_data("CustomData-04");
    msgbus::publish_any(topic, &data);

    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_custom_data, [first, second]);
}

#[rstest]
fn test_subscribe_and_receive_book_deltas(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_book_deltas(audusd_sim.id, BookType::L2_MBP, None, None, false, None);

    let topic = get_book_deltas_topic(audusd_sim.id);

    let order = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.00000"),
        Quantity::from("100000"),
        123456,
    );

    let delta = OrderBookDelta::new(
        audusd_sim.id,
        BookAction::Add,
        order,
        0,
        1,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let deltas = OrderBookDeltas::new(audusd_sim.id, vec![delta]);

    msgbus::publish_deltas(topic, &deltas);

    assert_eq!(actor.received_deltas.len(), 1);
}

#[rstest]
fn test_subscribe_and_receive_book_depth(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    actor.subscribe_book_depth(audusd_sim.id, BookType::L2_MBP, None, None, false, None);

    let topic = get_book_depth_topic(audusd_sim.id);
    let mut depth = stub_depth10();
    depth.instrument_id = audusd_sim.id;
    msgbus::publish_depth(topic, &depth);

    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.core.depth_handler_count(), 1);
    assert!(actor.core.has_depth_handler(topic.as_str()));
    assert_eq!(actor.received_depths, vec![depth]);
}

#[rstest]
fn test_unsubscribe_book_depth_stops_delivery(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    actor.subscribe_book_depth(audusd_sim.id, BookType::L2_MBP, None, None, false, None);
    actor.unsubscribe_book_depth(audusd_sim.id, None, None);

    let topic = get_book_depth_topic(audusd_sim.id);
    let mut depth = stub_depth10();
    depth.instrument_id = audusd_sim.id;
    msgbus::publish_depth(topic, &depth);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.core.depth_handler_count(), 0);
    assert!(!actor.core.has_depth_handler(topic.as_str()));
    assert!(actor.received_depths.is_empty());
}

#[rstest]
fn test_stopped_actor_does_not_receive_book_depth(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_book_depth(audusd_sim.id, BookType::L2_MBP, None, None, false, None);
    actor.stop().unwrap();

    let topic = get_book_depth_topic(audusd_sim.id);
    let mut depth = stub_depth10();
    depth.instrument_id = audusd_sim.id;
    msgbus::publish_depth(topic, &depth);

    assert!(actor.received_depths.is_empty());
}

#[rstest]
fn test_duplicate_book_depth_subscription_delivers_once(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_book_depth(audusd_sim.id, BookType::L2_MBP, None, None, false, None);
    actor.subscribe_book_depth(audusd_sim.id, BookType::L2_MBP, None, None, false, None);

    let topic = get_book_depth_topic(audusd_sim.id);
    let mut depth = stub_depth10();
    depth.instrument_id = audusd_sim.id;
    msgbus::publish_depth(topic, &depth);

    assert_eq!(actor.core.depth_handler_count(), 1);
    assert_eq!(actor.received_depths, vec![depth]);
}

#[rstest]
fn test_book_depth_facade_sends_subscribe_and_unsubscribe_commands(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );

    let client_id = Some(ClientId::new("DEPTH-CLIENT"));
    actor.subscribe_book_depth(audusd_sim.id, BookType::L2_MBP, None, client_id, true, None);

    actor.unsubscribe_book_depth(audusd_sim.id, client_id, None);

    let commands = saver.get_messages();

    let [
        DataCommand::Subscribe(SubscribeCommand::BookDepth(subscribe)),
        DataCommand::Unsubscribe(UnsubscribeCommand::BookDepth(unsubscribe)),
    ] = commands.as_slice()
    else {
        panic!("expected BookDepth subscribe and unsubscribe commands, was {commands:?}");
    };

    assert_eq!(subscribe.single_instrument_id().unwrap(), audusd_sim.id);
    assert_eq!(subscribe.book_type, BookType::L2_MBP);
    assert_eq!(subscribe.depth, None);
    assert_eq!(subscribe.client_id, client_id);
    assert_eq!(subscribe.venue, Some(audusd_sim.id.venue));
    assert!(subscribe.managed);
    assert!(subscribe.correlation_id.is_none());
    assert!(subscribe.params.is_none());
    assert_eq!(unsubscribe.single_instrument_id().unwrap(), audusd_sim.id);
    assert_eq!(unsubscribe.client_id, client_id);
    assert_eq!(unsubscribe.venue, Some(audusd_sim.id.venue));
    assert_eq!(unsubscribe.correlation_id, Some(subscribe.command_id));
    assert!(unsubscribe.params.is_none());
}

fn parent_params() -> Params {
    Params::new([(PARAMS_IS_PARENT.to_string(), serde_json::json!(true))].into())
}

#[rstest]
fn test_parent_book_depth_subscription_receives_and_unsubscribes(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let parent_id = InstrumentId::from("ES.FUT.XCME");
    let underlying_id = InstrumentId::from("ESZ24.XCME");
    actor.subscribe_book_depth(
        parent_id,
        BookType::L2_MBP,
        None,
        None,
        false,
        Some(parent_params()),
    );

    let topic = get_book_depth_topic(underlying_id);
    let mut depth = stub_depth10();
    depth.instrument_id = underlying_id;
    msgbus::publish_depth(topic, &depth);

    actor.unsubscribe_book_depth(parent_id, None, Some(parent_params()));
    msgbus::publish_depth(topic, &depth);

    assert_eq!(actor.core.depth_handler_count(), 0);
    assert_eq!(actor.received_depths, vec![depth]);
}

#[rstest]
fn test_parent_book_deltas_subscription_receives_per_underlying(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let parent_id = InstrumentId::from("ES.FUT.XCME");
    let underlying_id = InstrumentId::from("ESZ24.XCME");

    actor.subscribe_book_deltas(
        parent_id,
        BookType::L2_MBP,
        None,
        None,
        false,
        Some(parent_params()),
    );

    let underlying_topic = get_book_deltas_topic(underlying_id);

    let order = BookOrder::new(
        OrderSide::Buy,
        Price::from("4000.00"),
        Quantity::from("1"),
        123456,
    );

    let delta = OrderBookDelta::new(
        underlying_id,
        BookAction::Add,
        order,
        0,
        1,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let deltas = OrderBookDeltas::new(underlying_id, vec![delta]);

    msgbus::publish_deltas(underlying_topic, &deltas);

    assert_eq!(actor.received_deltas.len(), 1);
}

#[rstest]
fn test_parent_book_deltas_unsubscribe_removes_per_underlying_handler(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let parent_id = InstrumentId::from("ES.FUT.XCME");
    let underlying_id = InstrumentId::from("ESZ24.XCME");

    actor.subscribe_book_deltas(
        parent_id,
        BookType::L2_MBP,
        None,
        None,
        false,
        Some(parent_params()),
    );
    assert_eq!(actor.core.deltas_handler_count(), 1);

    actor.unsubscribe_book_deltas(parent_id, None, Some(parent_params()));
    assert_eq!(actor.core.deltas_handler_count(), 0);

    let underlying_topic = get_book_deltas_topic(underlying_id);

    let order = BookOrder::new(
        OrderSide::Buy,
        Price::from("4000.00"),
        Quantity::from("1"),
        123456,
    );

    let delta = OrderBookDelta::new(
        underlying_id,
        BookAction::Add,
        order,
        0,
        1,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let deltas = OrderBookDeltas::new(underlying_id, vec![delta]);

    msgbus::publish_deltas(underlying_topic, &deltas);

    assert_eq!(actor.received_deltas.len(), 0);
}

#[rstest]
fn test_betfair_runner_subscription_does_not_cross_leak(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let runner_a = InstrumentId::from("1.211334112-31570229.BETFAIR");
    let runner_b = InstrumentId::from("1.211334112-99887766.BETFAIR");

    actor.subscribe_book_deltas(runner_a, BookType::L2_MBP, None, None, false, None);

    let runner_b_topic = get_book_deltas_topic(runner_b);

    let order = BookOrder::new(
        OrderSide::Buy,
        Price::from("2.00"),
        Quantity::from("100"),
        1,
    );

    let delta = OrderBookDelta::new(
        runner_b,
        BookAction::Add,
        order,
        0,
        1,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let deltas = OrderBookDeltas::new(runner_b, vec![delta]);

    msgbus::publish_deltas(runner_b_topic, &deltas);

    assert_eq!(
        actor.received_deltas.len(),
        0,
        "subscriber for runner A must not receive deltas published for runner B \
         even though their symbols share the leading digit `1`",
    );

    let runner_a_topic = get_book_deltas_topic(runner_a);

    let runner_a_delta = OrderBookDelta::new(
        runner_a,
        BookAction::Add,
        BookOrder::new(OrderSide::Buy, Price::from("3.00"), Quantity::from("50"), 2),
        0,
        1,
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    let runner_a_deltas = OrderBookDeltas::new(runner_a, vec![runner_a_delta]);

    msgbus::publish_deltas(runner_a_topic, &runner_a_deltas);

    assert_eq!(
        actor.received_deltas.len(),
        1,
        "subscriber for runner A must receive deltas published on runner A",
    );
    assert_eq!(actor.received_deltas[0].instrument_id, runner_a);
}

#[rstest]
fn test_unsubscribe_book_deltas(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    actor.subscribe_book_deltas(audusd_sim.id, BookType::L2_MBP, None, None, false, None);

    let topic = get_book_deltas_topic(audusd_sim.id);

    let order = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.00000"),
        Quantity::from("100000"),
        123456,
    );

    let delta = OrderBookDelta::new(
        audusd_sim.id,
        BookAction::Add,
        order,
        0,
        1,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let deltas = OrderBookDeltas::new(audusd_sim.id, vec![delta]);

    msgbus::publish_deltas(topic, &deltas);

    // Unsubscribe
    actor.unsubscribe_book_deltas(audusd_sim.id, None, None);

    let delta2 = OrderBookDelta::new(
        audusd_sim.id,
        BookAction::Add,
        order,
        0,
        2,
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    let deltas2 = OrderBookDeltas::new(audusd_sim.id, vec![delta2]);

    // Publish again
    msgbus::publish_deltas(topic, &deltas2);

    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_deltas, [delta]);
}

#[rstest]
fn test_subscribe_and_receive_book_at_interval(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let book_type = BookType::L2_MBP;
    let interval_ms = NonZeroUsize::new(1_000).unwrap();

    actor.subscribe_book_at_interval(audusd_sim.id, book_type, None, interval_ms, None, None);

    let topic = get_book_snapshots_topic(audusd_sim.id, interval_ms);
    let book = OrderBook::new(audusd_sim.id, book_type);

    msgbus::publish_book(topic, &book);

    assert_eq!(actor.received_books.len(), 1);
}

#[rstest]
fn test_unsubscribe_book_at_interval(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let book_type = BookType::L2_MBP;
    let interval_ms = NonZeroUsize::new(1_000).unwrap();

    actor.subscribe_book_at_interval(audusd_sim.id, book_type, None, interval_ms, None, None);

    let topic = get_book_snapshots_topic(audusd_sim.id, interval_ms);
    let book = OrderBook::new(audusd_sim.id, book_type);

    msgbus::publish_book(topic, &book);

    assert_eq!(actor.received_books.len(), 1);

    actor.unsubscribe_book_at_interval(audusd_sim.id, interval_ms, None, None);

    // Publish more book refs
    msgbus::publish_book(topic, &book);
    msgbus::publish_book(topic, &book);

    // Should still only have one book
    assert_eq!(actor.received_books.len(), 1);
}

#[rstest]
fn test_unsubscribe_book_at_interval_keeps_other_intervals(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let book_type = BookType::L2_MBP;
    let fast_interval_ms = NonZeroUsize::new(500).unwrap();
    let slow_interval_ms = NonZeroUsize::new(1_000).unwrap();

    actor.subscribe_book_at_interval(audusd_sim.id, book_type, None, fast_interval_ms, None, None);
    actor.subscribe_book_at_interval(audusd_sim.id, book_type, None, slow_interval_ms, None, None);

    let fast_topic = get_book_snapshots_topic(audusd_sim.id, fast_interval_ms);
    let slow_topic = get_book_snapshots_topic(audusd_sim.id, slow_interval_ms);
    let book = OrderBook::new(audusd_sim.id, book_type);

    msgbus::publish_book(fast_topic, &book);
    msgbus::publish_book(slow_topic, &book);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_books.len(), 2);

    actor.unsubscribe_book_at_interval(audusd_sim.id, fast_interval_ms, None, None);

    msgbus::publish_book(fast_topic, &book);
    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_books.len(), 2);

    msgbus::publish_book(slow_topic, &book);
    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_books.len(), 3);
}

#[rstest]
#[case::facade(false)]
#[case::runtime(true)]
fn test_subscribe_and_receive_quotes(
    #[case] runtime: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    if runtime {
        let subscribe: fn(&mut DataActorCore, Vec<InstrumentId>, Option<ClientId>, Option<Params>) =
            subscribe_quotes_native::<TestDataActor>;
        subscribe(actor.core_mut(), vec![audusd_sim.id], None, None);
    } else {
        actor.subscribe_quotes(audusd_sim.id, None, None);
    }

    let topic = get_quotes_topic(audusd_sim.id);

    let first = QuoteTick {
        instrument_id: audusd_sim.id,
        ts_init: UnixNanos::from(17),
        ..QuoteTick::default()
    };

    let second = QuoteTick {
        ts_init: UnixNanos::from(23),
        ..first
    };

    msgbus::publish_quote(topic, &first);
    msgbus::publish_quote(topic, &second);

    assert_eq!(actor.received_quotes, [first, second]);
}

fn drain_stream_callbacks(
    actor: ActorRef<TestDataActor>,
    queued: bool,
    expect_callbacks: bool,
) -> ActorRef<TestDataActor> {
    if !queued {
        return actor;
    }

    let actor_id = actor.actor_id().inner();
    drop(actor);
    assert_eq!(super::dispatch::has_pending(), expect_callbacks);
    assert_eq!(super::drain_callbacks(64), Ok(false));
    assert_eq!(super::callback_failure(), None);
    get_actor_unchecked(&actor_id)
}

#[rstest]
fn test_unsubscribe_quotes(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_quotes(audusd_sim.id, None, None);

    let _delivery = queued.then(super::QueuedCallbackScope::enter);
    let topic = get_quotes_topic(audusd_sim.id);
    let quote = QuoteTick::default();
    msgbus::publish_quote(topic, &quote);
    msgbus::publish_quote(topic, &quote);

    actor.unsubscribe_quotes(audusd_sim.id, None, None);

    let late = QuoteTick {
        ts_init: UnixNanos::from(17),
        ..quote
    };

    msgbus::publish_quote(topic, &late);

    if queued {
        assert_eq!(actor.received_quotes, []);
    }

    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_quotes, [quote, quote]);
}

#[rstest]
fn test_subscribe_and_receive_trades(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_trades(audusd_sim.id, None, None);

    let topic = get_trades_topic(audusd_sim.id);
    let trade = TradeTick::default();
    msgbus::publish_trade(topic, &trade);
    msgbus::publish_trade(topic, &trade);

    assert_eq!(actor.received_trades.len(), 2);
}

#[rstest]
fn test_unsubscribe_trades(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_trades(audusd_sim.id, None, None);

    let _delivery = queued.then(super::QueuedCallbackScope::enter);
    let topic = get_trades_topic(audusd_sim.id);
    let trade = TradeTick::default();
    msgbus::publish_trade(topic, &trade);
    msgbus::publish_trade(topic, &trade);

    actor.unsubscribe_trades(audusd_sim.id, None, None);

    let late = TradeTick {
        ts_init: UnixNanos::from(17),
        ..trade
    };

    msgbus::publish_trade(topic, &late);

    if queued {
        assert_eq!(actor.received_trades, []);
    }

    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_trades, [trade, trade]);
}

#[rstest]
fn test_subscribe_and_receive_bars(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let bar_type = BarType::from_str(&format!("{}-1-MINUTE-LAST-INTERNAL", audusd_sim.id)).unwrap();
    actor.subscribe_bars(bar_type, None, None);

    let topic = get_bars_topic(bar_type);
    let bar = Bar::default();
    msgbus::publish_bar(topic, &bar);

    assert_eq!(actor.received_bars.len(), 1);
}

#[rstest]
fn test_unsubscribe_bars(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let bar_type = BarType::from_str(&format!("{}-1-MINUTE-LAST-INTERNAL", audusd_sim.id)).unwrap();
    actor.subscribe_bars(bar_type, None, None);

    let topic = get_bars_topic(bar_type);
    let bar = Bar::default();
    msgbus::publish_bar(topic, &bar);

    // Unsubscribe
    actor.unsubscribe_bars(bar_type, None, None);

    // Publish more bars
    msgbus::publish_bar(topic, &bar);
    msgbus::publish_bar(topic, &bar);

    // Should still only have one bar
    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_bars.len(), 1);
}

#[rstest]
fn test_request_instrument(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let request_id = actor
        .request_instrument(audusd_sim.id, None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");
    let instrument = InstrumentAny::CurrencyPair(audusd_sim.clone());
    let data = instrument.clone();
    let ts_init = UnixNanos::default();

    let response = InstrumentResponse::new(
        request_id,
        client_id,
        audusd_sim.id,
        data,
        Some(UnixNanos::from(946_684_800_000_000_000)), // 2000-01-01
        Some(UnixNanos::from(946_771_200_000_000_000)), // 2000-01-02
        ts_init,
        None,
    );

    let data_response = DataResponse::Instrument(Box::new(response));
    msgbus::send_response(&request_id, &data_response);

    assert_eq!(actor.received_instruments.len(), 1);
    assert_eq!(actor.received_instruments[0], instrument);
}

#[rstest]
fn test_request_instruments(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let venue = Venue::test_default();
    let request_id = actor
        .request_instruments(Some(venue), None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");
    let instrument1 = InstrumentAny::CurrencyPair(audusd_sim);
    let instrument2 = InstrumentAny::CurrencyPair(gbpusd_sim);
    let data = vec![instrument1.clone(), instrument2.clone()];
    let ts_init = UnixNanos::default();

    let response = InstrumentsResponse::new(
        request_id,
        client_id,
        venue,
        data,
        Some(UnixNanos::from(946_684_800_000_000_000)), // 2000-01-01
        Some(UnixNanos::from(946_771_200_000_000_000)), // 2000-01-02
        ts_init,
        None,
    );

    let data_response = DataResponse::Instruments(response);
    msgbus::send_response(&request_id, &data_response);

    assert_eq!(actor.received_instruments.len(), 2);
    assert_eq!(actor.received_instruments[0], instrument1);
    assert_eq!(actor.received_instruments[1], instrument2);
}

#[rstest]
fn test_request_quotes(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let request_id = actor
        .request_quotes(audusd_sim.id, None, None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");
    let quote = QuoteTick::default();
    let data = vec![quote];
    let ts_init = UnixNanos::default();

    let response = QuotesResponse::new(
        request_id,
        client_id,
        audusd_sim.id,
        data,
        Some(UnixNanos::from(1_690_000_000_000_000_000)),
        Some(UnixNanos::from(1_700_000_000_000_000_000)),
        ts_init,
        None,
    );

    let data_response = DataResponse::Quotes(response);
    msgbus::send_response(&request_id, &data_response);

    assert_eq!(actor.received_quotes.len(), 1);
    assert_eq!(actor.received_quotes[0], quote);
}

#[rstest]
fn test_request_quotes_accepts_equal_start_and_end(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let now_ns = UnixNanos::from(1_700_000_000_123_456_789);
    clock.borrow_mut().set_time(now_ns);
    let point = clock.borrow().utc_now();
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );

    let client_id = Some(ClientId::new("POINT-CLIENT"));
    let limit = NonZeroUsize::new(1);
    let request_id = actor
        .request_quotes(
            audusd_sim.id,
            Some(point),
            Some(point),
            limit,
            client_id,
            None,
        )
        .unwrap();

    let commands = saver.get_messages();

    let [DataCommand::Request(RequestCommand::Quotes(request))] = commands.as_slice() else {
        panic!("expected one quotes request command, was {commands:?}");
    };

    assert_eq!(request.instrument_ids, vec![audusd_sim.id]);
    assert_eq!(request.start, Some(point));
    assert_eq!(request.end, Some(point));
    assert_eq!(request.limit, limit);
    assert_eq!(request.client_id, client_id);
    assert_eq!(request.request_id, request_id);
    assert_eq!(request.ts_init, now_ns);
    assert!(request.params.is_none());
}

#[rstest]
#[case(Some(1), None, "start was > now")]
#[case(None, Some(1), "end was > now")]
#[case(Some(-1), Some(-2), "start was > end")]
fn test_request_quotes_rejects_invalid_time_range(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    #[case] start_offset_secs: Option<i64>,
    #[case] end_offset_secs: Option<i64>,
    #[case] expected_error: &str,
) {
    let now_ns = UnixNanos::from(1_700_000_000_123_456_789);
    clock.borrow_mut().set_time(now_ns);
    let now = clock.borrow().utc_now();
    let start = start_offset_secs.map(|offset| now + jiff::SignedDuration::from_secs(offset));
    let end = end_offset_secs.map(|offset| now + jiff::SignedDuration::from_secs(offset));
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );

    let error = actor
        .request_quotes(audusd_sim.id, start, end, None, None, None)
        .unwrap_err();

    assert_eq!(error.to_string(), expected_error);
    assert!(saver.get_messages().is_empty());
}

#[rstest]
fn test_request_bars_rejects_composite_type_without_registering_or_sending(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let bar_type = BarType::from("AUD/USD.SIM-1-TICK-LAST-INTERNAL@1-TICK-EXTERNAL");

    let error = actor
        .request_bars(bar_type, None, None, None, None, None)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Composite bar types are not supported for `request_bars`, was {bar_type}; \
             request aggregation via the `bar_types` params instead"
        )
    );
    assert!(saver.get_messages().is_empty());
    assert!(get_message_bus().borrow().correlation_index.is_empty());
}

#[rstest]
fn test_request_facade_sends_exact_command_matrix(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let now_ns = UnixNanos::from(1_700_000_000_123_456_789);
    clock.borrow_mut().set_time(now_ns);
    let now = clock.borrow().utc_now();
    let start = now + jiff::SignedDuration::from_secs(-2);
    let end = now + jiff::SignedDuration::from_secs(-1);
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let instrument_id = audusd_sim.id;
    let venue = instrument_id.venue;
    let client_id = ClientId::from("MATRIX-CLIENT");
    let data_type = DataType::new("MatrixData", None, None);
    let limit = NonZeroUsize::new(17);
    let depth = NonZeroUsize::new(19);
    let bar_type = BarType::from_str(&format!("{instrument_id}-3-MINUTE-LAST-EXTERNAL")).unwrap();
    let params = Params::new([("matrix".to_string(), serde_json::json!(23))].into());

    let data_id = actor
        .request_data(
            data_type.clone(),
            client_id,
            Some(start),
            Some(end),
            limit,
            Some(params.clone()),
        )
        .unwrap();
    let instrument_request_id = actor
        .request_instrument(
            instrument_id,
            Some(start),
            Some(end),
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();
    let instruments_id = actor
        .request_instruments(
            Some(venue),
            Some(start),
            Some(end),
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();
    let snapshot_id = actor
        .request_book_snapshot(instrument_id, depth, Some(client_id), Some(params.clone()))
        .unwrap();
    let deltas_id = actor
        .request_book_deltas(
            instrument_id,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();
    let book_depth_id = actor
        .request_book_depth(
            instrument_id,
            Some(start),
            Some(end),
            limit,
            depth,
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();
    let trades_id = actor
        .request_trades(
            instrument_id,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();
    let funding_id = actor
        .request_funding_rates(
            instrument_id,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();
    let bars_id = actor
        .request_bars(
            bar_type,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();

    let commands = saver.get_messages();

    let [
        DataCommand::Request(RequestCommand::Data(data)),
        DataCommand::Request(RequestCommand::Instrument(instrument)),
        DataCommand::Request(RequestCommand::Instruments(instruments)),
        DataCommand::Request(RequestCommand::BookSnapshot(snapshot)),
        DataCommand::Request(RequestCommand::BookDeltas(deltas)),
        DataCommand::Request(RequestCommand::BookDepth(book_depth)),
        DataCommand::Request(RequestCommand::Trades(trades)),
        DataCommand::Request(RequestCommand::FundingRates(funding)),
        DataCommand::Request(RequestCommand::Bars(bars)),
    ] = commands.as_slice()
    else {
        panic!("expected exact request command matrix, was {commands:?}");
    };

    assert_eq!(
        (
            data.client_id,
            &data.data_type,
            data.start,
            data.end,
            data.limit,
            data.request_id,
            data.ts_init,
            data.params.as_ref(),
        ),
        (
            client_id,
            &data_type,
            Some(start),
            Some(end),
            limit,
            data_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            instrument.single_instrument_id().unwrap(),
            instrument.start,
            instrument.end,
            instrument.client_id,
            instrument.request_id,
            instrument.ts_init,
            instrument.params.as_ref(),
        ),
        (
            instrument_id,
            Some(start),
            Some(end),
            Some(client_id),
            instrument_request_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            instruments.venue,
            instruments.start,
            instruments.end,
            instruments.client_id,
            instruments.request_id,
            instruments.ts_init,
            instruments.params.as_ref(),
        ),
        (
            Some(venue),
            Some(start),
            Some(end),
            Some(client_id),
            instruments_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            snapshot.single_instrument_id().unwrap(),
            snapshot.depth,
            snapshot.client_id,
            snapshot.request_id,
            snapshot.ts_init,
            snapshot.params.as_ref(),
        ),
        (
            instrument_id,
            depth,
            Some(client_id),
            snapshot_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            deltas.single_instrument_id().unwrap(),
            deltas.start,
            deltas.end,
            deltas.limit,
            deltas.client_id,
            deltas.request_id,
            deltas.ts_init,
            deltas.params.as_ref(),
        ),
        (
            instrument_id,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            deltas_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            book_depth.single_instrument_id().unwrap(),
            book_depth.start,
            book_depth.end,
            book_depth.limit,
            book_depth.depth,
            book_depth.client_id,
            book_depth.request_id,
            book_depth.ts_init,
            book_depth.params.as_ref(),
        ),
        (
            instrument_id,
            Some(start),
            Some(end),
            limit,
            depth,
            Some(client_id),
            book_depth_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            trades.single_instrument_id().unwrap(),
            trades.start,
            trades.end,
            trades.limit,
            trades.client_id,
            trades.request_id,
            trades.ts_init,
            trades.params.as_ref(),
        ),
        (
            instrument_id,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            trades_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            funding.single_instrument_id().unwrap(),
            funding.start,
            funding.end,
            funding.limit,
            funding.client_id,
            funding.request_id,
            funding.ts_init,
            funding.params.as_ref(),
        ),
        (
            instrument_id,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            funding_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(
        (
            bars.single_bar_type().unwrap(),
            bars.start,
            bars.end,
            bars.limit,
            bars.client_id,
            bars.request_id,
            bars.ts_init,
            bars.params.as_ref(),
        ),
        (
            bar_type,
            Some(start),
            Some(end),
            limit,
            Some(client_id),
            bars_id,
            now_ns,
            Some(&params),
        )
    );
    assert_eq!(get_message_bus().borrow().correlation_index.len(), 9);
}

#[rstest]
fn test_request_trades(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let request_id = actor
        .request_trades(audusd_sim.id, None, None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");
    let trade = TradeTick::default();
    let data = vec![trade];
    let ts_init = UnixNanos::default();

    let response = TradesResponse::new(
        request_id,
        client_id,
        audusd_sim.id,
        data,
        Some(UnixNanos::from(1_695_000_000_000_000_000)),
        Some(UnixNanos::from(1_699_000_000_000_000_000)),
        ts_init,
        None,
    );

    let data_response = DataResponse::Trades(response);
    msgbus::send_response(&request_id, &data_response);

    assert_eq!(actor.received_trades.len(), 1);
    assert_eq!(actor.received_trades[0], trade);
}

#[rstest]
fn test_request_book_deltas(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let request_id = actor
        .request_book_deltas(audusd_sim.id, None, None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");
    let delta = stub_delta();

    let response = BookDeltasResponse::new(
        request_id,
        client_id,
        audusd_sim.id,
        vec![delta],
        None,
        None,
        UnixNanos::default(),
        None,
    );

    msgbus::send_response(&request_id, &DataResponse::BookDeltas(response));

    assert_eq!(actor.received_deltas.len(), 1);
    assert_eq!(actor.received_deltas[0], delta);
}

#[rstest]
fn test_request_book_depth(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let request_id = actor
        .request_book_depth(audusd_sim.id, None, None, None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");
    let mut depth = stub_depth10();
    depth.instrument_id = audusd_sim.id;

    let response = BookDepthResponse::new(
        request_id,
        client_id,
        audusd_sim.id,
        vec![depth.clone()],
        None,
        None,
        UnixNanos::default(),
        None,
    );

    msgbus::send_response(&request_id, &DataResponse::BookDepth(response));

    assert_eq!(actor.received_depths.len(), 1);
    assert_eq!(actor.received_depths[0], depth);
}

#[rstest]
fn test_request_funding_rates(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let request_id = actor
        .request_funding_rates(audusd_sim.id, None, None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");

    let funding_rate = FundingRateUpdate::new(
        audusd_sim.id,
        dec!(0.0001),
        None,
        None,
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let data = vec![funding_rate];
    let ts_init = UnixNanos::default();

    let response = FundingRatesResponse::new(
        request_id,
        client_id,
        audusd_sim.id,
        data,
        Some(UnixNanos::from(1_695_000_000_000_000_000)),
        Some(UnixNanos::from(1_699_000_000_000_000_000)),
        ts_init,
        None,
    );

    let data_response = DataResponse::FundingRates(response);
    msgbus::send_response(&request_id, &data_response);

    assert_eq!(actor.received_funding_rates.len(), 1);
    assert_eq!(actor.received_funding_rates[0], funding_rate);
}

#[rstest]
fn test_request_bars(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let bar_type = BarType::from_str(&format!("{}-1-MINUTE-LAST-INTERNAL", audusd_sim.id)).unwrap();
    let request_id = actor
        .request_bars(bar_type, None, None, None, None, None)
        .unwrap();

    let client_id = ClientId::new("TestClient");
    let bar_type = BarType::from_str("AUDUSD.SIM-1-MINUTE-LAST-EXTERNAL").unwrap();
    let bar = Bar::default();
    let data = vec![bar];
    let ts_init = UnixNanos::default();

    let response = BarsResponse::new(
        request_id,
        client_id,
        bar_type,
        data,
        Some(UnixNanos::from(1_700_000_000_000_000_000)),
        Some(UnixNanos::from(1_705_000_000_000_000_000)),
        ts_init,
        None,
    );

    let data_response = DataResponse::Bars(response);
    msgbus::send_response(&request_id, &data_response);

    assert_eq!(actor.received_bars.len(), 1);
    assert_eq!(actor.received_bars[0], bar);
}

#[rstest]
fn test_subscribe_and_receive_instruments(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let venue = Venue::test_default();
    actor.subscribe_instruments(venue, None, None);

    let inst1 = InstrumentAny::CurrencyPair(audusd_sim);
    let topic1 = get_instrument_topic(inst1.id());
    msgbus::publish_instrument(topic1, &inst1);
    let inst2 = InstrumentAny::CurrencyPair(gbpusd_sim);
    let topic2 = get_instrument_topic(inst2.id());
    msgbus::publish_instrument(topic2, &inst2);

    assert_eq!(actor.received_instruments.len(), 2);
    assert_eq!(actor.received_instruments[0], inst1);
    assert_eq!(actor.received_instruments[1], inst2);
}

#[rstest]
fn test_subscribe_and_receive_instrument(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_instrument(audusd_sim.id, None, None);

    let topic = get_instrument_topic(audusd_sim.id);
    let inst1 = InstrumentAny::CurrencyPair(audusd_sim);
    let inst2 = InstrumentAny::CurrencyPair(gbpusd_sim);
    msgbus::publish_instrument(topic, &inst1);
    msgbus::publish_instrument(topic, &inst2);

    assert_eq!(actor.received_instruments.len(), 2);
    assert_eq!(actor.received_instruments[0], inst1);
    assert_eq!(actor.received_instruments[1], inst2);
}

#[rstest]
fn test_subscribe_and_receive_mark_prices(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_mark_prices(audusd_sim.id, None, None);

    let topic = get_mark_price_topic(audusd_sim.id);

    let mp1 = MarkPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00000"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    msgbus::publish_mark_price(topic, &mp1);

    let mp2 = MarkPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00010"),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    msgbus::publish_mark_price(topic, &mp2);

    assert_eq!(actor.received_mark_prices.len(), 2);
    assert_eq!(actor.received_mark_prices[0], mp1);
    assert_eq!(actor.received_mark_prices[1], mp2);
}

#[rstest]
fn test_subscribe_and_receive_index_prices(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_index_prices(audusd_sim.id, None, None);

    let topic = get_index_price_topic(audusd_sim.id);

    let ip = IndexPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00000"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    msgbus::publish_index_price(topic, &ip);

    assert_eq!(actor.received_index_prices.len(), 1);
    assert_eq!(actor.received_index_prices[0], ip);
}

#[rstest]
fn test_subscribe_and_receive_funding_rates(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_funding_rates(audusd_sim.id, None, None);

    let topic = get_funding_rate_topic(audusd_sim.id);

    let fr1 = FundingRateUpdate::new(
        audusd_sim.id,
        "0.0001".parse().unwrap(),
        None,
        None,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    msgbus::publish_funding_rate(topic, &fr1);

    let fr2 = FundingRateUpdate::new(
        audusd_sim.id,
        "0.0002".parse().unwrap(),
        None,
        None,
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    msgbus::publish_funding_rate(topic, &fr2);

    assert_eq!(actor.received_funding_rates.len(), 2);
    assert_eq!(actor.received_funding_rates[0], fr1);
    assert_eq!(actor.received_funding_rates[1], fr2);
}

#[rstest]
fn test_subscribe_and_receive_instrument_status(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    stub_instrument_status: InstrumentStatus,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let instrument_id = stub_instrument_status.instrument_id;
    actor.subscribe_instrument_status(instrument_id, None, None);

    let topic = get_instrument_status_topic(instrument_id);
    msgbus::publish_any(topic, &stub_instrument_status);

    assert_eq!(actor.received_status.len(), 1);
    assert_eq!(actor.received_status[0], stub_instrument_status);
}

#[rstest]
fn test_subscribe_and_receive_instrument_close(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    stub_instrument_close: InstrumentClose,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let instrument_id = stub_instrument_close.instrument_id;
    actor.subscribe_instrument_close(instrument_id, None, None);

    let topic = get_instrument_close_topic(instrument_id);
    msgbus::publish_any(topic, &stub_instrument_close);

    assert_eq!(actor.received_closes.len(), 1);
    assert_eq!(actor.received_closes[0], stub_instrument_close);
}

#[rstest]
fn test_subscribe_and_receive_option_greeks(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let instrument_id = InstrumentId::from("AAPL-20250321-200C.OPRA");
    actor.subscribe_option_greeks(instrument_id, None, None);

    let greeks = OptionGreeks {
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
        underlying_price: Some(195.0),
        open_interest: Some(1000.0),
        ts_event: UnixNanos::default(),
        ts_init: UnixNanos::default(),
    };

    let topic = get_option_greeks_topic(instrument_id);
    msgbus::publish_option_greeks(topic, &greeks);

    assert_eq!(actor.received_greeks.len(), 1);
    assert_eq!(actor.received_greeks[0], greeks);
}

#[rstest]
fn test_subscribe_and_receive_option_chain(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );

    let series_id = OptionSeriesId::new_derived(
        Venue::from("OPRA"),
        Ustr::from("AAPL"),
        Ustr::from("USD"),
        UnixNanos::from(1_711_036_800_000_000_000),
    );

    let strike_range = StrikeRange::AtmRelative {
        strikes_above: 5,
        strikes_below: 5,
    };

    actor
        .subscribe_option_chain(
            series_id,
            strike_range,
            None,
            None,
            OptionChainLegSource::Quotes,
            None,
            None,
        )
        .unwrap();

    let slice = OptionChainSlice {
        series_id,
        atm_strike: Some(Price::from("200.00")),
        calls: BTreeMap::new(),
        puts: BTreeMap::new(),
        ts_event: UnixNanos::default(),
        ts_init: UnixNanos::default(),
    };

    let commands = saver.get_messages();

    let [DataCommand::Subscribe(SubscribeCommand::OptionChain(command))] = commands.as_slice()
    else {
        panic!("expected one option chain subscribe");
    };

    let owner_id = command.owner_id();
    msgbus::publish_option_chain_owner(owner_id, &slice);

    assert_eq!(actor.received_chain_slices.len(), 1);
    assert_eq!(actor.received_chain_slices[0].series_id, series_id);
}

#[rstest]
fn test_unsubscribe_instruments(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let venue = Venue::test_default();
    actor.subscribe_instruments(venue, None, None);

    let inst1 = InstrumentAny::CurrencyPair(audusd_sim.clone());
    let topic1 = get_instrument_topic(inst1.id());
    msgbus::publish_instrument(topic1, &inst1);
    let inst2 = InstrumentAny::CurrencyPair(gbpusd_sim.clone());
    let topic2 = get_instrument_topic(inst2.id());
    msgbus::publish_instrument(topic2, &inst2);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_instruments.len(), 2);

    actor.unsubscribe_instruments(venue, None, None);

    let inst3 = InstrumentAny::CurrencyPair(audusd_sim);
    msgbus::publish_instrument(topic1, &inst3);
    let inst4 = InstrumentAny::CurrencyPair(gbpusd_sim);
    msgbus::publish_instrument(topic2, &inst4);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_instruments.len(), 2);
}

#[rstest]
fn test_unsubscribe_instrument(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);
    actor.subscribe_instrument(audusd_sim.id, None, None);

    let topic = get_instrument_topic(audusd_sim.id);
    let inst3 = InstrumentAny::CurrencyPair(audusd_sim.clone());
    msgbus::publish_instrument(topic, &inst3);
    let inst4 = InstrumentAny::CurrencyPair(gbpusd_sim.clone());
    msgbus::publish_instrument(topic, &inst4);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_instruments.len(), 2);

    actor.unsubscribe_instrument(audusd_sim.id, None, None);

    let inst3 = InstrumentAny::CurrencyPair(audusd_sim);
    msgbus::publish_instrument(topic, &inst3);
    let inst4 = InstrumentAny::CurrencyPair(gbpusd_sim);
    msgbus::publish_instrument(topic, &inst4);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_instruments.len(), 2);
}

#[rstest]
fn test_unsubscribe_mark_prices(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    actor.subscribe_mark_prices(audusd_sim.id, None, None);

    let topic = get_mark_price_topic(audusd_sim.id);

    let mp1 = MarkPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00000"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    msgbus::publish_mark_price(topic, &mp1);

    let mp2 = MarkPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00010"),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    msgbus::publish_mark_price(topic, &mp2);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_mark_prices.len(), 2);

    actor.unsubscribe_mark_prices(audusd_sim.id, None, None);

    let mp3 = MarkPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00020"),
        UnixNanos::from(5),
        UnixNanos::from(6),
    );

    msgbus::publish_mark_price(topic, &mp3);

    let mp4 = MarkPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00030"),
        UnixNanos::from(7),
        UnixNanos::from(8),
    );

    msgbus::publish_mark_price(topic, &mp4);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_mark_prices.len(), 2);
}

#[rstest]
fn test_unsubscribe_index_prices(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    actor.subscribe_index_prices(audusd_sim.id, None, None);

    let topic = get_index_price_topic(audusd_sim.id);

    let ip1 = IndexPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00000"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    msgbus::publish_index_price(topic, &ip1);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_index_prices.len(), 1);

    actor.unsubscribe_index_prices(audusd_sim.id, None, None);

    let ip2 = IndexPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00010"),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    msgbus::publish_index_price(topic, &ip2);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_index_prices.len(), 1);
}

#[rstest]
fn test_unsubscribe_funding_rates(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    actor.subscribe_funding_rates(audusd_sim.id, None, None);

    let topic = get_funding_rate_topic(audusd_sim.id);

    let fr1 = FundingRateUpdate::new(
        audusd_sim.id,
        "0.0001".parse().unwrap(),
        None,
        None,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    msgbus::publish_funding_rate(topic, &fr1);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_funding_rates.len(), 1);

    actor.unsubscribe_funding_rates(audusd_sim.id, None, None);

    let fr2 = FundingRateUpdate::new(
        audusd_sim.id,
        "0.0002".parse().unwrap(),
        None,
        None,
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    msgbus::publish_funding_rate(topic, &fr2);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_funding_rates.len(), 1);
}

#[rstest]
fn test_unsubscribe_instrument_status(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    stub_instrument_status: InstrumentStatus,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let instrument_id = stub_instrument_status.instrument_id;
    actor.subscribe_instrument_status(instrument_id, None, None);

    let topic = get_instrument_status_topic(instrument_id);
    msgbus::publish_any(topic, &stub_instrument_status);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_status.len(), 1);

    actor.unsubscribe_instrument_status(instrument_id, None, None);

    let stub2 = stub_instrument_status;
    msgbus::publish_any(topic, &stub2);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_status.len(), 1);
}

#[rstest]
fn test_unsubscribe_instrument_close(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    stub_instrument_close: InstrumentClose,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let instrument_id = stub_instrument_close.instrument_id;
    actor.subscribe_instrument_close(instrument_id, None, None);

    let topic = get_instrument_close_topic(instrument_id);
    msgbus::publish_any(topic, &stub_instrument_close);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_closes.len(), 1);

    actor.unsubscribe_instrument_close(instrument_id, None, None);

    let stub2 = stub_instrument_close;
    msgbus::publish_any(topic, &stub2);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_closes.len(), 1);
}

#[rstest]
fn test_unsubscribe_option_greeks(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let instrument_id = InstrumentId::from("AAPL-20250321-200C.OPRA");
    actor.subscribe_option_greeks(instrument_id, None, None);

    let greeks = OptionGreeks {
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
        bid_iv: None,
        ask_iv: None,
        underlying_price: None,
        open_interest: None,
        ts_event: UnixNanos::default(),
        ts_init: UnixNanos::default(),
    };

    let topic = get_option_greeks_topic(instrument_id);
    msgbus::publish_option_greeks(topic, &greeks);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_greeks.len(), 1);

    actor.unsubscribe_option_greeks(instrument_id, None, None);

    msgbus::publish_option_greeks(topic, &greeks);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_greeks.len(), 1);
}

#[rstest]
fn test_unsubscribe_option_chain(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );

    let series_id = OptionSeriesId::new_derived(
        Venue::from("OPRA"),
        Ustr::from("AAPL"),
        Ustr::from("USD"),
        UnixNanos::from(1_711_036_800_000_000_000),
    );

    let strike_range = StrikeRange::AtmRelative {
        strikes_above: 5,
        strikes_below: 5,
    };

    actor
        .subscribe_option_chain(
            series_id,
            strike_range,
            None,
            None,
            OptionChainLegSource::Quotes,
            None,
            None,
        )
        .unwrap();

    let slice = OptionChainSlice {
        series_id,
        atm_strike: None,
        calls: BTreeMap::new(),
        puts: BTreeMap::new(),
        ts_event: UnixNanos::default(),
        ts_init: UnixNanos::default(),
    };

    let commands = saver.get_messages();

    let [DataCommand::Subscribe(SubscribeCommand::OptionChain(command))] = commands.as_slice()
    else {
        panic!("expected one option chain subscribe");
    };

    let owner_id = command.owner_id();
    msgbus::publish_option_chain_owner(owner_id, &slice);

    let mut actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_chain_slices.len(), 1);

    actor.unsubscribe_option_chain(series_id, None);

    msgbus::publish_option_chain_owner(owner_id, &slice);

    let actor = drain_stream_callbacks(actor, queued, false);
    assert_eq!(actor.received_chain_slices.len(), 1);
}

#[rstest]
fn test_request_book_snapshot(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    // Request a book snapshot
    let request_id = actor
        .request_book_snapshot(audusd_sim.id, None, None, None)
        .unwrap();

    // Build a dummy book and response
    let client_id = ClientId::new("Client2");
    let book = OrderBook::new(audusd_sim.id, BookType::L2_MBP);

    // Provide ts_init and no params
    let ts_init = UnixNanos::default();

    let response = BookResponse::new(
        request_id,
        client_id,
        audusd_sim.id,
        book.clone(),
        Some(UnixNanos::from(946_684_800_000_000_000)), // 2000-01-01
        Some(UnixNanos::from(946_771_200_000_000_000)), // 2000-01-02
        ts_init,
        None,
    );

    let data_response = DataResponse::Book(response);
    msgbus::send_response(&request_id, &data_response);

    // Should trigger on_book and record the book
    assert_eq!(actor.received_books.len(), 1);
    assert_eq!(actor.received_books[0], book);
}

#[rstest]
fn test_request_data(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    test_logging();

    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    // Request custom data
    let data_type = DataType::new("TestData", None, None);
    let client_id = ClientId::new("TestClient");
    let request_id = actor
        .request_data(data_type.clone(), client_id, None, None, None, None)
        .unwrap();

    // Build a response payload containing a String
    let payload = Arc::new(Bytes::from("Data-001"));
    let ts_init = UnixNanos::default();

    // Create response with payload type String
    let response = CustomDataResponse::new(
        request_id,
        client_id,
        None,
        data_type,
        payload,
        Some(UnixNanos::from(946_684_800_000_000_000)), // 2000-01-01
        Some(UnixNanos::from(946_771_200_000_000_000)), // 2000-01-02
        ts_init,
        None,
    );

    // Publish the response
    let data_response = DataResponse::Data(response);
    msgbus::send_response(&request_id, &data_response);

    // Actor should receive the custom data
    assert_eq!(actor.received_data.len(), 1);
    assert_eq!(actor.received_data[0], "Any { .. }");
}

#[rstest]
fn test_handle_data_response_preserves_custom_data_payload_shape(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    test_logging();

    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);

    let data = vec![
        make_test_custom_data("CustomData-01"),
        make_test_custom_data("CustomData-02"),
    ];
    let scalar = make_test_custom_data("CustomData-scalar");
    let data_type = data[0].data_type.clone();

    let scalar_response = CustomDataResponse::new(
        UUID4::new(),
        ClientId::new("TestClient"),
        None,
        scalar.data_type.clone(),
        scalar.clone(),
        None,
        None,
        UnixNanos::default(),
        None,
    );

    actor.handle_data_response(&scalar_response);

    assert_eq!(actor.received_data.len(), 1);
    assert_eq!(actor.received_custom_data, vec![scalar.clone()]);

    let empty_response = CustomDataResponse::new(
        UUID4::new(),
        ClientId::new("TestClient"),
        None,
        data_type.clone(),
        Vec::<CustomData>::new(),
        None,
        None,
        UnixNanos::default(),
        None,
    );

    actor.handle_data_response(&empty_response);

    assert_eq!(actor.received_data.len(), 2);
    assert_eq!(actor.received_custom_data, vec![scalar.clone()]);

    let client_id = ClientId::new("TestClient");

    let response = CustomDataResponse::new(
        UUID4::new(),
        client_id,
        None,
        data_type,
        data.clone(),
        None,
        None,
        UnixNanos::default(),
        None,
    );

    actor.handle_data_response(&response);

    let mut expected = vec![scalar];
    expected.extend(data);

    assert_eq!(actor.received_data.len(), 3);
    assert_eq!(actor.received_custom_data, expected);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_defi_subscription_facade_sends_exact_command_matrix(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let now_ns = UnixNanos::from(1_700_000_000_123_456_789);
    clock.borrow_mut().set_time(now_ns);
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let (_, _, instrument_id, _) = defi_event_context();
    let chain = Blockchain::Arbitrum;
    let client_id = ClientId::from("DEFI-MATRIX-CLIENT");
    let params = Params::new([("matrix".to_string(), serde_json::json!(29))].into());

    let duplicate_params = Params::new([("matrix".to_string(), serde_json::json!(31))].into());

    for (client_id, params) in [
        (client_id, params.clone()),
        (ClientId::from("DUPLICATE-DEFI-CLIENT"), duplicate_params),
    ] {
        actor.subscribe_blocks(chain, Some(client_id), Some(params.clone()));
        actor.subscribe_pool(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_pool_swaps(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_pool_liquidity_updates(
            instrument_id,
            Some(client_id),
            Some(params.clone()),
        );
        actor.subscribe_pool_fee_collects(instrument_id, Some(client_id), Some(params.clone()));
        actor.subscribe_pool_flash_events(instrument_id, Some(client_id), Some(params));
    }

    actor.unsubscribe_blocks(chain, Some(client_id), Some(params.clone()));
    actor.unsubscribe_pool(instrument_id, Some(client_id), Some(params.clone()));
    actor.unsubscribe_pool_swaps(instrument_id, Some(client_id), Some(params.clone()));
    actor.unsubscribe_pool_liquidity_updates(instrument_id, Some(client_id), Some(params.clone()));
    actor.unsubscribe_pool_fee_collects(instrument_id, Some(client_id), Some(params.clone()));
    actor.unsubscribe_pool_flash_events(instrument_id, Some(client_id), Some(params.clone()));

    let commands = saver.get_messages();

    let [
        DataCommand::DefiSubscribe(DefiSubscribeCommand::Blocks(blocks)),
        DataCommand::DefiSubscribe(DefiSubscribeCommand::Pool(pool)),
        DataCommand::DefiSubscribe(DefiSubscribeCommand::PoolSwaps(swaps)),
        DataCommand::DefiSubscribe(DefiSubscribeCommand::PoolLiquidityUpdates(liquidity)),
        DataCommand::DefiSubscribe(DefiSubscribeCommand::PoolFeeCollects(collects)),
        DataCommand::DefiSubscribe(DefiSubscribeCommand::PoolFlashEvents(flashes)),
        DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::Blocks(unsub_blocks)),
        DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::Pool(unsub_pool)),
        DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolSwaps(unsub_swaps)),
        DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolLiquidityUpdates(unsub_liquidity)),
        DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolFeeCollects(unsub_collects)),
        DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolFlashEvents(unsub_flashes)),
    ] = commands.as_slice()
    else {
        panic!("expected exact DeFi subscription command matrix, was {commands:?}");
    };

    let subscribe_commands = commands[..6]
        .iter()
        .map(|command| match command {
            DataCommand::DefiSubscribe(command) => command,
            _ => unreachable!(),
        })
        .collect::<Vec<_>>();

    let unsubscribe_commands = commands[6..]
        .iter()
        .map(|command| match command {
            DataCommand::DefiUnsubscribe(command) => command,
            _ => unreachable!(),
        })
        .collect::<Vec<_>>();

    assert_eq!(
        subscribe_commands
            .iter()
            .map(|command| command.blockchain())
            .collect::<Vec<_>>(),
        vec![chain; 6]
    );
    assert_eq!(
        unsubscribe_commands
            .iter()
            .map(|command| command.blockchain())
            .collect::<Vec<_>>(),
        vec![chain; 6]
    );
    assert_eq!(
        subscribe_commands
            .iter()
            .map(|command| command.client_id().copied())
            .collect::<Vec<_>>(),
        vec![Some(client_id); 6]
    );
    assert_eq!(
        unsubscribe_commands
            .iter()
            .map(|command| command.client_id().copied())
            .collect::<Vec<_>>(),
        vec![Some(client_id); 6]
    );
    assert_eq!(
        subscribe_commands
            .iter()
            .map(|command| command.ts_init())
            .collect::<Vec<_>>(),
        vec![now_ns; 6]
    );
    assert_eq!(
        unsubscribe_commands
            .iter()
            .map(|command| command.ts_init())
            .collect::<Vec<_>>(),
        vec![now_ns; 6]
    );
    assert!(
        subscribe_commands
            .iter()
            .all(|command| command.venue().is_none())
    );
    assert!(
        unsubscribe_commands
            .iter()
            .all(|command| command.venue().is_none())
    );
    let command_ids = subscribe_commands
        .iter()
        .map(|command| command.command_id())
        .chain(
            unsubscribe_commands
                .iter()
                .map(|command| command.command_id()),
        )
        .collect::<AHashSet<_>>();
    assert_eq!(command_ids.len(), 12);

    assert_eq!(blocks.chain, chain);
    assert_eq!(unsub_blocks.chain, chain);
    assert_eq!(
        [
            pool.instrument_id,
            swaps.instrument_id,
            liquidity.instrument_id,
            collects.instrument_id,
            flashes.instrument_id,
            unsub_pool.instrument_id,
            unsub_swaps.instrument_id,
            unsub_liquidity.instrument_id,
            unsub_collects.instrument_id,
            unsub_flashes.instrument_id,
        ],
        [instrument_id; 10]
    );
    assert_eq!(
        [
            blocks.params.as_ref(),
            pool.params.as_ref(),
            swaps.params.as_ref(),
            liquidity.params.as_ref(),
            collects.params.as_ref(),
            flashes.params.as_ref(),
            unsub_blocks.params.as_ref(),
            unsub_pool.params.as_ref(),
            unsub_swaps.params.as_ref(),
            unsub_liquidity.params.as_ref(),
            unsub_collects.params.as_ref(),
            unsub_flashes.params.as_ref(),
        ],
        [Some(&params); 12]
    );
}

#[cfg(feature = "defi")]
#[rstest]
fn test_release_subscriptions_emits_every_defi_unsubscribe_shape(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let release_ns = UnixNanos::from(1_700_000_009_123_456_789);
    let actor_id = register_data_actor(clock.clone(), cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let (_, _, instrument_id, _) = defi_event_context();
    let chain = Blockchain::Arbitrum;
    let client_id = ClientId::from("RETAINED-DEFI-CLIENT");
    let params = Params::new([("defi-route".to_string(), serde_json::json!(47))].into());

    actor.subscribe_blocks(chain, Some(client_id), Some(params.clone()));
    actor.subscribe_pool(instrument_id, Some(client_id), Some(params.clone()));
    actor.subscribe_pool_swaps(instrument_id, Some(client_id), Some(params.clone()));
    actor.subscribe_pool_liquidity_updates(instrument_id, Some(client_id), Some(params.clone()));
    actor.subscribe_pool_fee_collects(instrument_id, Some(client_id), Some(params.clone()));
    actor.subscribe_pool_flash_events(instrument_id, Some(client_id), Some(params.clone()));
    saver.clear();
    clock.borrow_mut().set_time(release_ns);

    actor.release_subscriptions();

    let mut released = saver
        .get_messages()
        .iter()
        .map(|command| match command {
            DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::Blocks(command)) => {
                assert_eq!(command.chain, chain);
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(command.ts_init, release_ns);
                assert_eq!(command.params.as_ref(), Some(&params));
                "blocks"
            }
            DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::Pool(command)) => {
                assert_eq!(command.instrument_id, instrument_id);
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(command.ts_init, release_ns);
                assert_eq!(command.params.as_ref(), Some(&params));
                "pool"
            }
            DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolSwaps(command)) => {
                assert_eq!(command.instrument_id, instrument_id);
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(command.ts_init, release_ns);
                assert_eq!(command.params.as_ref(), Some(&params));
                "swaps"
            }
            DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolLiquidityUpdates(command)) => {
                assert_eq!(command.instrument_id, instrument_id);
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(command.ts_init, release_ns);
                assert_eq!(command.params.as_ref(), Some(&params));
                "liquidity"
            }
            DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolFeeCollects(command)) => {
                assert_eq!(command.instrument_id, instrument_id);
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(command.ts_init, release_ns);
                assert_eq!(command.params.as_ref(), Some(&params));
                "collects"
            }
            DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::PoolFlashEvents(command)) => {
                assert_eq!(command.instrument_id, instrument_id);
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(command.ts_init, release_ns);
                assert_eq!(command.params.as_ref(), Some(&params));
                "flashes"
            }
            other => panic!("expected DeFi unsubscribe command, was {other:?}"),
        })
        .collect::<Vec<_>>();

    released.sort_unstable();

    assert_eq!(
        released,
        [
            "blocks",
            "collects",
            "flashes",
            "liquidity",
            "pool",
            "swaps"
        ]
    );
}

#[cfg(feature = "defi")]
#[rstest]
fn test_subscribe_and_receive_blocks(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let blockchain = Blockchain::Ethereum;
    actor.subscribe_blocks(blockchain, None, None);

    let topic = get_defi_blocks_topic(blockchain);

    let block = Block::new(
        "0x123".to_string(),
        "0x456".to_string(),
        1_u64,
        "miner".into(),
        1000000_u64,
        500000_u64,
        UnixNanos::from(1),
        Some(blockchain),
    );

    msgbus::publish_defi_block(topic, &block);

    assert_eq!(actor.received_blocks.len(), 1);
    assert_eq!(actor.received_blocks[0], block);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_unsubscribe_blocks(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let blockchain = Blockchain::Ethereum;
    actor.subscribe_blocks(blockchain, None, None);

    let topic = get_defi_blocks_topic(blockchain);

    let block1 = Block::new(
        "0x123".to_string(),
        "0x456".to_string(),
        1_u64,
        "miner".into(),
        1000000_u64,
        500000_u64,
        UnixNanos::from(1),
        Some(blockchain),
    );

    msgbus::publish_defi_block(topic, &block1);

    // Unsubscribe
    actor.unsubscribe_blocks(blockchain, None, None);

    let block2 = Block::new(
        "0x789".to_string(),
        "0xabc".to_string(),
        2_u64,
        "miner2".into(),
        1000001_u64,
        500001_u64,
        UnixNanos::from(2),
        Some(blockchain),
    );

    msgbus::publish_defi_block(topic, &block2);

    // Should still only have one block
    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_blocks.len(), 1);
    assert_eq!(actor.received_blocks[0], block1);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_subscribe_and_receive_pools(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let chain = Arc::new(chains::ETHEREUM.clone());

    let dex = Dex::new(
        chains::ETHEREUM.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    );

    let token0 = Token::new(
        chain.clone(),
        Address::from([0x11; 20]),
        "USDC".to_string(),
        "USDC".to_string(),
        6,
    );

    let token1 = Token::new(
        chain.clone(),
        Address::from([0x12; 20]),
        "WETH".to_string(),
        "WETH".to_string(),
        18,
    );

    let pool_address = Address::from([0x12; 20]);

    let pool = Pool::new(
        chain,
        Arc::new(dex),
        pool_address,
        PoolIdentifier::from_address(pool_address),
        1000000,
        token0,
        token1,
        Some(3000),
        Some(60),
        UnixNanos::from(1),
    );

    let instrument_id = pool.instrument_id;
    actor.subscribe_pool(instrument_id, None, None);

    let topic = get_defi_pool_topic(instrument_id);

    msgbus::publish_defi_pool(topic, &pool);

    actor.unsubscribe_pool(instrument_id, None, None);
    let mut later_pool = pool.clone();
    later_pool.creation_block = 2_000_000;
    msgbus::publish_defi_pool(topic, &later_pool);

    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_pools.len(), 1);
    assert_eq!(actor.received_pools[0], pool);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_subscribe_and_receive_pool_swaps(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let chain = Arc::new(chains::ETHEREUM.clone());

    let dex = Dex::new(
        chains::ETHEREUM.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    );

    let pool_address = Address::from_str("0xC31E54c7A869B9fCbECC14363CF510d1C41Fa443").unwrap();
    let instrument_id =
        InstrumentId::from("0xC31E54c7a869B9FcBEcc14363CF510d1c41fa443.Arbitrum:UniswapV3");

    let swap = PoolSwap::new(
        chain,
        Arc::new(dex),
        instrument_id,
        PoolIdentifier::from_address(pool_address),
        1000_u64,
        "0x123".to_string(),
        0,
        0,
        UnixNanos::default(),
        UnixNanos::default(),
        Address::from([0x12; 20]),
        Address::from([0x12; 20]),
        I256::from_str("1000000000000000000").unwrap(),
        I256::from_str("400000000000000").unwrap(),
        U160::from(59000000000000_u128),
        1000000,
        100,
    );

    actor.subscribe_pool_swaps(instrument_id, None, None);

    let topic = get_defi_pool_swaps_topic(instrument_id);

    msgbus::publish_defi_swap(topic, &swap);

    assert_eq!(actor.received_pool_swaps.len(), 1);
    assert_eq!(actor.received_pool_swaps[0], swap);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_unsubscribe_pool_swaps(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);

    let chain = Arc::new(chains::ETHEREUM.clone());

    let dex = Dex::new(
        chains::ETHEREUM.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    );

    let pool_address = Address::from_str("0xC31E54c7A869B9fCbECC14363CF510d1C41Fa443").unwrap();
    let pool_identifier = pool_address.to_string();
    let instrument_id = Pool::create_instrument_id(chain.name, &dex, &pool_identifier);

    actor.subscribe_pool_swaps(instrument_id, None, None);

    let topic = get_defi_pool_swaps_topic(instrument_id);

    let swap1 = PoolSwap::new(
        chain.clone(),
        Arc::new(dex.clone()),
        instrument_id,
        PoolIdentifier::from_address(pool_address),
        1000_u64,
        "0x123".to_string(),
        0,
        0,
        UnixNanos::default(),
        UnixNanos::default(),
        Address::from([0x12; 20]),
        Address::from([0x12; 20]),
        I256::from_str("1000000000000000000").unwrap(),
        I256::from_str("400000000000000").unwrap(),
        U160::from(59000000000000_u128),
        1000000,
        100,
    );

    msgbus::publish_defi_swap(topic, &swap1);

    // Unsubscribe
    actor.unsubscribe_pool_swaps(instrument_id, None, None);

    let swap2 = PoolSwap::new(
        chain,
        Arc::new(dex),
        instrument_id,
        PoolIdentifier::from_address(pool_address),
        2000_u64,
        "0x456".to_string(),
        0,
        0,
        UnixNanos::default(),
        UnixNanos::default(),
        Address::from([0x12; 20]),
        Address::from([0x12; 20]),
        I256::from_str("1000000000000000000").unwrap(),
        I256::from_str("400000000000000").unwrap(),
        U160::from(59000000000000_u128),
        1000000,
        100,
    );

    msgbus::publish_defi_swap(topic, &swap2);

    // Should still only have one swap
    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_pool_swaps.len(), 1);
    assert_eq!(actor.received_pool_swaps[0], swap1);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_subscribe_receive_and_unsubscribe_remaining_pool_events(
    #[values(false, true)] queued: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let _delivery = queued.then(super::QueuedCallbackScope::enter);
    let (liquidity, collect, flash) = make_pool_event_set(197);
    let instrument_id = liquidity.instrument_id;

    actor.subscribe_pool_liquidity_updates(instrument_id, None, None);
    actor.subscribe_pool_fee_collects(instrument_id, None, None);
    actor.subscribe_pool_flash_events(instrument_id, None, None);

    let liquidity_topic = get_defi_liquidity_topic(instrument_id);
    let collect_topic = get_defi_collect_topic(instrument_id);
    let flash_topic = get_defi_flash_topic(instrument_id);
    msgbus::publish_defi_liquidity(liquidity_topic, &liquidity);
    msgbus::publish_defi_collect(collect_topic, &collect);
    msgbus::publish_defi_flash(flash_topic, &flash);

    actor.unsubscribe_pool_liquidity_updates(instrument_id, None, None);
    actor.unsubscribe_pool_fee_collects(instrument_id, None, None);
    actor.unsubscribe_pool_flash_events(instrument_id, None, None);

    let (later_liquidity, later_collect, later_flash) = make_pool_event_set(199);
    msgbus::publish_defi_liquidity(liquidity_topic, &later_liquidity);
    msgbus::publish_defi_collect(collect_topic, &later_collect);
    msgbus::publish_defi_flash(flash_topic, &later_flash);

    let actor = drain_stream_callbacks(actor, queued, true);
    assert_eq!(actor.received_pool_liquidity_updates, vec![liquidity]);
    assert_eq!(actor.received_pool_fee_collects, vec![collect]);
    assert_eq!(actor.received_pool_flash_events, vec![flash]);
}

#[rstest]
fn test_duplicate_subscribe_custom_data(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    // Register actor
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    // Subscribe twice to the same DataType
    let data_type = DataType::new(TestActorCustomData::type_name_static(), None, None);
    actor.subscribe_data(data_type.clone(), None, None);
    actor.subscribe_data(data_type.clone(), None, None);

    // Publish a single message
    let topic = get_custom_topic(&data_type);
    let payload = make_test_custom_data("Custom-XYZ");
    msgbus::publish_any(topic, &payload);

    // Only a single handler should be active despite duplicate subscribe attempt
    assert_eq!(actor.received_data.len(), 1);
}

#[rstest]
fn test_unsubscribe_before_subscribe_custom_data(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let data_type = DataType::new(TestActorCustomData::type_name_static(), None, None);

    // Unsubscribe without prior subscription: should not panic and no data received
    actor.unsubscribe_data(data_type.clone(), None, None);

    let topic = get_custom_topic(&data_type);
    let payload = make_test_custom_data("Custom-ABC");
    msgbus::publish_any(topic, &payload);

    assert!(actor.received_data.is_empty());
}

#[derive(Debug)]
struct FailingRetirementActor {
    core: DataActorCore,
}

nautilus_actor!(FailingRetirementActor);

impl DataActor for FailingRetirementActor {
    fn on_reset(&mut self) -> anyhow::Result<()> {
        anyhow::bail!("reset failed");
    }

    fn on_fault(&mut self) -> anyhow::Result<()> {
        anyhow::bail!("fault failed");
    }

    fn on_dispose(&mut self) -> anyhow::Result<()> {
        anyhow::bail!("dispose failed");
    }
}

#[rstest]
fn test_failed_reset_retains_subscriptions(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let mut actor = FailingRetirementActor {
        core: DataActorCore::new(DataActorConfig::default()),
    };

    actor.register(trader_id, clock, cache).unwrap();
    let actor_id = actor.actor_id().inner();
    register_actor(actor);

    let mut actor = get_actor_unchecked::<FailingRetirementActor>(&actor_id);
    actor.subscribe_quotes(audusd_sim.id, None, None);
    let error = actor.reset().unwrap_err();

    assert_eq!(error.to_string(), "reset failed");
    assert_eq!(
        get_message_bus()
            .borrow()
            .router_quotes
            .subscription_count(),
        1
    );
}

#[derive(Clone, Copy, Debug)]
enum Retirement {
    Fault,
    Dispose,
}

#[rstest]
#[case::fault(Retirement::Fault, "fault failed", 0)]
#[case::dispose(Retirement::Dispose, "dispose failed", 1)]
fn test_failed_retirement_subscription_release(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    #[case] retirement: Retirement,
    #[case] expected_error: &str,
    #[case] expected_subscriptions: usize,
) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let mut actor = FailingRetirementActor {
        core: DataActorCore::new(DataActorConfig::default()),
    };

    actor.register(trader_id, clock, cache).unwrap();
    let actor_id = actor.actor_id().inner();
    register_actor(actor);

    let mut actor = get_actor_unchecked::<FailingRetirementActor>(&actor_id);
    if matches!(retirement, Retirement::Fault) {
        actor.start().unwrap();
    }

    actor.subscribe_quotes(audusd_sim.id, None, None);
    assert_eq!(
        get_message_bus()
            .borrow()
            .router_quotes
            .subscription_count(),
        1
    );

    let error = match retirement {
        Retirement::Fault => actor.fault().unwrap_err(),
        Retirement::Dispose => actor.dispose().unwrap_err(),
    };

    assert_eq!(error.to_string(), expected_error);
    assert_eq!(
        get_message_bus()
            .borrow()
            .router_quotes
            .subscription_count(),
        expected_subscriptions
    );
}

#[derive(Debug)]
struct SaveLoadActor {
    core: DataActorCore,
    loaded_state: Option<IndexMap<String, Vec<u8>>>,
}

impl SaveLoadActor {
    fn new(config: DataActorConfig) -> Self {
        Self {
            core: DataActorCore::new(config),
            loaded_state: None,
        }
    }
}

nautilus_actor!(SaveLoadActor);

impl DataActor for SaveLoadActor {
    fn on_save(&self) -> anyhow::Result<IndexMap<String, Vec<u8>>> {
        let mut map = IndexMap::new();
        map.insert("answer".to_string(), vec![4, 2]);
        Ok(map)
    }

    fn on_load(&mut self, state: IndexMap<String, Vec<u8>>) -> anyhow::Result<()> {
        self.loaded_state = Some(state);
        Ok(())
    }
}

#[rstest]
#[case::with_reason(Some("graceful exit".to_string()))]
#[case::no_reason(None)]
fn test_shutdown_system_publishes_command(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] reason: Option<String>,
) {
    use crate::{messages::system::ShutdownSystem, msgbus::typed_handler::ShareableMessageHandler};

    let actor_id = register_data_actor(clock, cache, trader_id);
    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);

    let received: Rc<RefCell<Vec<ShutdownSystem>>> = Rc::new(RefCell::new(Vec::new()));
    let received_clone = received.clone();
    let handler = ShareableMessageHandler::from_typed(move |cmd: &ShutdownSystem| {
        received_clone.borrow_mut().push(cmd.clone());
    });

    let topic = MessagingSwitchboard::shutdown_system_topic();
    msgbus::subscribe_any(topic.into(), handler, None);

    actor.shutdown_system(reason.clone());

    let received = received.borrow();
    assert_eq!(received.len(), 1);
    let cmd = &received[0];
    assert_eq!(cmd.trader_id, trader_id);
    assert_eq!(cmd.component_id, actor_id);
    assert_eq!(cmd.reason, reason);
}

#[rstest]
fn test_on_save_and_on_load(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let config = DataActorConfig::default();

    // Prepare actor & register
    let mut actor = SaveLoadActor::new(config);
    actor.register(trader_id, clock, cache).unwrap();
    let actor_id = actor.actor_id();
    register_actor(actor);

    // Fetch back to mutate
    let actor_key = actor_id.inner();
    let mut actor_ref = get_actor_unchecked::<SaveLoadActor>(&actor_key);

    // Invoke on_save - emulate persistence snapshot
    let snapshot = actor_ref.on_save().unwrap();
    assert!(snapshot.contains_key("answer"));

    // Invoke on_load with snapshot
    actor_ref.on_load(snapshot.clone()).unwrap();

    // Verify state stored
    assert_eq!(actor_ref.loaded_state.as_ref(), Some(&snapshot));
}

#[rstest]
fn test_data_actor_core_tracks_quote_handlers(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    assert_eq!(actor.core.quote_handler_count(), 0);

    actor.subscribe_quotes(audusd_sim.id, None, None);

    assert_eq!(actor.core.quote_handler_count(), 1);

    let topic = get_quotes_topic(audusd_sim.id);
    assert!(actor.core.has_quote_handler(topic.as_str()));
}

#[rstest]
fn test_data_actor_core_removes_quote_handler_on_unsubscribe(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_quotes(audusd_sim.id, None, None);
    assert_eq!(actor.core.quote_handler_count(), 1);

    actor.unsubscribe_quotes(audusd_sim.id, None, None);
    assert_eq!(actor.core.quote_handler_count(), 0);

    let topic = get_quotes_topic(audusd_sim.id);
    assert!(!actor.core.has_quote_handler(topic.as_str()));
}

#[rstest]
fn test_data_actor_core_tracks_trade_handlers(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    assert_eq!(actor.core.trade_handler_count(), 0);

    actor.subscribe_trades(audusd_sim.id, None, None);

    assert_eq!(actor.core.trade_handler_count(), 1);

    let topic = get_trades_topic(audusd_sim.id);
    assert!(actor.core.has_trade_handler(topic.as_str()));
}

#[rstest]
fn test_data_actor_core_removes_trade_handler_on_unsubscribe(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_trades(audusd_sim.id, None, None);
    assert_eq!(actor.core.trade_handler_count(), 1);

    actor.unsubscribe_trades(audusd_sim.id, None, None);
    assert_eq!(actor.core.trade_handler_count(), 0);
}

#[rstest]
fn test_data_actor_core_tracks_bar_handlers(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    assert_eq!(actor.core.bar_handler_count(), 0);

    let bar_type = BarType::from_str(&format!("{}-1-MINUTE-LAST-INTERNAL", audusd_sim.id)).unwrap();
    actor.subscribe_bars(bar_type, None, None);

    assert_eq!(actor.core.bar_handler_count(), 1);

    let topic = get_bars_topic(bar_type);
    assert!(actor.core.has_bar_handler(topic.as_str()));
}

#[rstest]
fn test_data_actor_core_removes_bar_handler_on_unsubscribe(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let bar_type = BarType::from_str(&format!("{}-1-MINUTE-LAST-INTERNAL", audusd_sim.id)).unwrap();
    actor.subscribe_bars(bar_type, None, None);
    assert_eq!(actor.core.bar_handler_count(), 1);

    actor.unsubscribe_bars(bar_type, None, None);
    assert_eq!(actor.core.bar_handler_count(), 0);
}

#[rstest]
fn test_data_actor_core_tracks_deltas_handlers(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    assert_eq!(actor.core.deltas_handler_count(), 0);

    actor.subscribe_book_deltas(audusd_sim.id, BookType::L2_MBP, None, None, false, None);

    assert_eq!(actor.core.deltas_handler_count(), 1);

    let topic = get_book_deltas_topic(audusd_sim.id);
    assert!(actor.core.has_deltas_handler(topic.as_str()));
}

#[rstest]
fn test_data_actor_core_removes_deltas_handler_on_unsubscribe(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_book_deltas(audusd_sim.id, BookType::L2_MBP, None, None, false, None);
    assert_eq!(actor.core.deltas_handler_count(), 1);

    actor.unsubscribe_book_deltas(audusd_sim.id, None, None);
    assert_eq!(actor.core.deltas_handler_count(), 0);
}

#[rstest]
fn test_data_actor_core_multiple_subscriptions_tracked(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_quotes(audusd_sim.id, None, None);
    actor.subscribe_quotes(gbpusd_sim.id, None, None);
    actor.subscribe_trades(audusd_sim.id, None, None);

    assert_eq!(actor.core.quote_handler_count(), 2);
    assert_eq!(actor.core.trade_handler_count(), 1);

    actor.unsubscribe_quotes(audusd_sim.id, None, None);

    assert_eq!(actor.core.quote_handler_count(), 1);
    assert_eq!(actor.core.trade_handler_count(), 1);

    let aud_topic = get_quotes_topic(audusd_sim.id);
    let gbp_topic = get_quotes_topic(gbpusd_sim.id);
    assert!(!actor.core.has_quote_handler(aud_topic.as_str()));
    assert!(actor.core.has_quote_handler(gbp_topic.as_str()));
}

#[rstest]
fn test_release_subscriptions_removes_every_handler_family_and_is_idempotent(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let instrument_id = audusd_sim.id;
    let interval_ms = NonZeroUsize::new(100).unwrap();
    let bar_type = BarType::from_str(&format!("{instrument_id}-1-MINUTE-LAST-INTERNAL")).unwrap();
    let series_id = OptionSeriesId::new_derived(
        Venue::from("OPRA"),
        Ustr::from("AAPL"),
        Ustr::from("USD"),
        UnixNanos::from(1_711_036_800_000_000_000),
    );

    let strike_range = StrikeRange::AtmRelative {
        strikes_above: 5,
        strikes_below: 3,
    };

    actor.subscribe_signal("release", None);
    actor.subscribe_instrument(instrument_id, None, None);
    actor.subscribe_book_deltas(instrument_id, BookType::L2_MBP, None, None, false, None);
    actor.subscribe_book_depth(instrument_id, BookType::L2_MBP, None, None, false, None);
    actor.subscribe_book_at_interval(
        instrument_id,
        BookType::L2_MBP,
        None,
        interval_ms,
        None,
        None,
    );
    actor.subscribe_quotes(instrument_id, None, None);
    actor.subscribe_trades(instrument_id, None, None);
    actor.subscribe_bars(bar_type, None, None);
    actor.subscribe_mark_prices(instrument_id, None, None);
    actor.subscribe_index_prices(instrument_id, None, None);
    actor.subscribe_funding_rates(instrument_id, None, None);
    actor.subscribe_option_greeks(instrument_id, None, None);
    actor
        .subscribe_option_chain(
            series_id,
            strike_range,
            Some(250),
            None,
            OptionChainLegSource::Quotes,
            None,
            None,
        )
        .unwrap();

    #[cfg(feature = "defi")]
    {
        let (_, _, pool_id, _) = defi_event_context();
        actor.subscribe_blocks(Blockchain::Arbitrum, None, None);
        actor.subscribe_pool(pool_id, None, None);
        actor.subscribe_pool_swaps(pool_id, None, None);
        actor.subscribe_pool_liquidity_updates(pool_id, None, None);
        actor.subscribe_pool_fee_collects(pool_id, None, None);
        actor.subscribe_pool_flash_events(pool_id, None, None);
    }

    let standard_counts = || {
        let message_bus = get_message_bus();
        let bus = message_bus.borrow();

        [
            bus.subscriptions.len(),
            bus.router_instruments.subscription_count(),
            bus.router_deltas.subscription_count(),
            bus.router_depth.subscription_count(),
            bus.router_book_snapshots.subscription_count(),
            bus.router_quotes.subscription_count(),
            bus.router_trades.subscription_count(),
            bus.router_bars.subscription_count(),
            bus.router_mark_prices.subscription_count(),
            bus.router_index_prices.subscription_count(),
            bus.router_funding_rates.subscription_count(),
            bus.router_option_greeks.subscription_count(),
            bus.option_chain_owners.len(),
        ]
    };

    #[cfg(feature = "defi")]
    let defi_counts = || {
        let message_bus = get_message_bus();
        let bus = message_bus.borrow();

        [
            bus.router_defi_blocks.subscription_count(),
            bus.router_defi_pools.subscription_count(),
            bus.router_defi_swaps.subscription_count(),
            bus.router_defi_liquidity.subscription_count(),
            bus.router_defi_collects.subscription_count(),
            bus.router_defi_flash.subscription_count(),
        ]
    };

    assert_eq!(standard_counts(), [1; 13]);
    #[cfg(feature = "defi")]
    assert_eq!(defi_counts(), [1; 6]);

    actor.release_subscriptions();
    actor.release_subscriptions();

    assert_eq!(standard_counts(), [0; 13]);
    #[cfg(feature = "defi")]
    assert_eq!(defi_counts(), [0; 6]);
}

#[rstest]
fn test_publish_data_reaches_subscriber(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    let data = make_test_custom_data("published-42");
    actor.subscribe_data(data.data_type.clone(), None, None);

    actor.publish_data(&data.data_type, &data);

    assert_eq!(actor.received_custom_data.len(), 1);
    assert_eq!(actor.received_custom_data[0], data);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_publish_data_panics_when_unregistered() {
    let actor = TestDataActor::new(DataActorConfig::default());
    let data = make_test_custom_data("x");
    actor.publish_data(&data.data_type, &data);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_publish_signal_panics_when_unregistered() {
    let actor = TestDataActor::new(DataActorConfig::default());
    actor.publish_signal("example", "1".to_string(), UnixNanos::default());
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_subscribe_signal_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.subscribe_signal("example", None);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_unsubscribe_signal_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.unsubscribe_signal("example");
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_subscribe_component_state_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.subscribe_component_state(None, None);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_unsubscribe_component_state_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.unsubscribe_component_state(None);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_subscribe_queue_state_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.subscribe_queue_state(None, None);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_unsubscribe_queue_state_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.unsubscribe_queue_state(None);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_subscribe_socket_state_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.subscribe_socket_state(None, None, None);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_unsubscribe_socket_state_panics_when_unregistered() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor.unsubscribe_socket_state(None, None);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_add_synthetic_panics_when_unregistered() {
    use std::str::FromStr;

    use nautilus_model::{
        identifiers::{InstrumentId, Symbol},
        instruments::SyntheticInstrument,
    };

    let actor = TestDataActor::new(DataActorConfig::default());
    let comp1 = InstrumentId::from_str("BTC-USD.VENUE").unwrap();
    let comp2 = InstrumentId::from_str("ETH-USD.VENUE").unwrap();
    let formula = format!("({comp1} + {comp2}) / 2.0");
    let synthetic = SyntheticInstrument::builder()
        .symbol(Symbol::from("SYN"))
        .price_precision(2)
        .components(vec![comp1, comp2])
        .formula(&formula)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let _ = actor.add_synthetic(synthetic);
}

#[rstest]
#[should_panic(expected = "Actor has not been registered")]
fn test_update_synthetic_panics_when_unregistered() {
    use std::str::FromStr;

    use nautilus_model::{
        identifiers::{InstrumentId, Symbol},
        instruments::SyntheticInstrument,
    };

    let actor = TestDataActor::new(DataActorConfig::default());
    let comp1 = InstrumentId::from_str("BTC-USD.VENUE").unwrap();
    let comp2 = InstrumentId::from_str("ETH-USD.VENUE").unwrap();
    let formula = format!("({comp1} + {comp2}) / 2.0");
    let synthetic = SyntheticInstrument::builder()
        .symbol(Symbol::from("SYN"))
        .price_precision(2)
        .components(vec![comp1, comp2])
        .formula(&formula)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let _ = actor.update_synthetic(synthetic);
}

#[rstest]
fn test_subscribe_signal_multi_word_name_matches_published_topic(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    // Multi-word / mixed-case names round-trip through the Python-compatible
    // title-case topic scheme (`data.Signal<TitleName>`), matching v1 behavior.
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_signal("hello world", None);
    drop(actor);

    let publisher = get_actor_unchecked::<TestDataActor>(&actor_id);
    publisher.publish_signal("hello world", "ok".to_string(), UnixNanos::default());
    // A differently-cased input produces a different title-cased topic and
    // therefore must not match the `hello world` subscription.
    publisher.publish_signal("unrelated", "skip".to_string(), UnixNanos::default());
    drop(publisher);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_signals.len(), 1);
    assert_eq!(actor.received_signals[0].name, "hello world");
    assert_eq!(actor.received_signals[0].value, "ok");
}

#[rstest]
#[case("example", "1.5", 0)]
#[case("risk", "HIGH", 1_700_000_000_000_000_000)]
fn test_publish_signal_reaches_subscriber(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] name: &str,
    #[case] value: &str,
    #[case] ts_event: u64,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_signal(name, None);
    drop(actor);

    let publisher = get_actor_unchecked::<TestDataActor>(&actor_id);
    publisher.publish_signal(name, value.to_string(), UnixNanos::from(ts_event));
    drop(publisher);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_signals.len(), 1);
    let signal = &actor.received_signals[0];
    assert_eq!(signal.name, name);
    assert_eq!(signal.value, value);

    if ts_event != 0 {
        assert_eq!(signal.ts_event, UnixNanos::from(ts_event));
    }
}

#[rstest]
#[case(None, None, vec![0, 1, 2, 3])]
#[case(Some("BINANCE"), None, vec![0, 1])]
#[case(None, Some("market"), vec![0, 2])]
#[case(Some("BINANCE"), Some("market"), vec![0])]
#[case(Some("MISSING"), None, vec![])]
fn test_socket_state_filters_route_matching_events(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] client_id: Option<&str>,
    #[case] endpoint: Option<&str>,
    #[case] expected: Vec<usize>,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_socket_state(client_id.map(ClientId::from), endpoint, Some(50));
    drop(actor);

    let mut events = Vec::new();

    for (client, endpoint) in [
        ("BINANCE", "market"),
        ("BINANCE", "orders"),
        ("BYBIT", "market"),
        ("BYBIT", "orders"),
    ] {
        let mut event = make_socket_state_changed(SocketState::Connected);
        event.client_id = ClientId::from(client);
        event.endpoint = Ustr::from(endpoint);
        msgbus::publish_any(
            MessagingSwitchboard::socket_state_changed_topic(event.client_id, endpoint),
            &event,
        );
        events.push(event);
    }

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(
        actor.received_socket_state_changes,
        expected
            .into_iter()
            .map(|i| events[i].clone())
            .collect::<Vec<_>>()
    );
}

#[rstest]
#[case(None, vec![0, 1, 2, 3, 4])]
#[case(Some(SystemChannel::ExecCommands), vec![2])]
#[case(Some(SystemChannel::DataEvents), vec![3])]
fn test_queue_state_filters_route_matching_events(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] channel: Option<SystemChannel>,
    #[case] expected: Vec<usize>,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_queue_state(channel, Some(50));
    drop(actor);

    let mut events = Vec::new();

    for channel in [
        SystemChannel::TimeEvents,
        SystemChannel::ExecEvents,
        SystemChannel::ExecCommands,
        SystemChannel::DataEvents,
        SystemChannel::DataCommands,
    ] {
        let mut event = make_queue_state_changed(QueueState::Triggered, 71);
        event.channel = channel;
        msgbus::publish_any(
            MessagingSwitchboard::queue_state_changed_topic(channel),
            &event,
        );
        events.push(event);
    }

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(
        actor.received_queue_state_changes,
        expected
            .into_iter()
            .map(|i| events[i].clone())
            .collect::<Vec<_>>()
    );
}

#[rstest]
fn test_socket_state_unsubscribe_preserves_other_filters(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let client_id = ClientId::from("BINANCE");
    actor.subscribe_socket_state(Some(client_id), Some("market"), None);
    actor.subscribe_socket_state(Some(client_id), Some("orders"), None);
    actor.subscribe_socket_state(None, None, None);
    actor.unsubscribe_socket_state(None, None);
    actor.unsubscribe_socket_state(Some(client_id), Some("market"));
    drop(actor);

    let mut event = make_socket_state_changed(SocketState::Connected);
    event.endpoint = Ustr::from("market");
    msgbus::publish_any(
        MessagingSwitchboard::socket_state_changed_topic(client_id, "market"),
        &event,
    );
    event.endpoint = Ustr::from("orders");
    msgbus::publish_any(
        MessagingSwitchboard::socket_state_changed_topic(client_id, "orders"),
        &event,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_socket_state_changes, vec![event]);
}

#[rstest]
fn test_queue_state_unsubscribe_preserves_other_filters(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_queue_state(Some(SystemChannel::ExecCommands), None);
    actor.subscribe_queue_state(Some(SystemChannel::DataEvents), None);
    actor.subscribe_queue_state(None, None);
    actor.unsubscribe_queue_state(None);
    actor.unsubscribe_queue_state(Some(SystemChannel::ExecCommands));
    drop(actor);

    let mut event = make_queue_state_changed(QueueState::Triggered, 71);
    msgbus::publish_any(
        MessagingSwitchboard::queue_state_changed_topic(event.channel),
        &event,
    );
    event.channel = SystemChannel::DataEvents;
    msgbus::publish_any(
        MessagingSwitchboard::queue_state_changed_topic(event.channel),
        &event,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_queue_state_changes, vec![event]);
}

#[rstest]
fn test_queue_state_changed_reaches_typed_subscriber(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_queue_state(None, None);
    drop(actor);

    let event = make_queue_state_changed(QueueState::Triggered, 71);
    msgbus::publish_any(
        MessagingSwitchboard::queue_state_changed_topic(SystemChannel::ExecCommands),
        &event,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_queue_state_changes, vec![event]);
}

#[rstest]
fn test_socket_state_changed_reaches_typed_subscriber(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_socket_state(None, None, None);
    drop(actor);

    let event = make_socket_state_changed(SocketState::Connected);
    msgbus::publish_any(
        MessagingSwitchboard::socket_state_changed_topic(
            ClientId::from("BINANCE"),
            "binance-futures-market-streams",
        ),
        &event,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_socket_state_changes, vec![event]);
}

#[cfg(feature = "live")]
#[rstest]
fn test_reconnect_socket_enqueues_typed_command(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_command_sender(system_tx);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor
        .reconnect_socket(ClientId::from("POLYMARKET"), "polymarket-market-streams")
        .expect("valid reconnect command");
    drop(actor);

    let SystemCommand::ReconnectSocket(command) =
        system_rx.try_recv().expect("reconnect command queued");

    assert_eq!(command.trader_id, trader_id);
    assert_eq!(command.client_id, ClientId::from("POLYMARKET"));
    assert_eq!(command.endpoint, "polymarket-market-streams");
    assert_eq!(command.ts_init, UnixNanos::default());
}

#[rstest]
fn test_socket_state_changed_skips_delivery_when_not_running(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.subscribe_socket_state(None, None, None);
    drop(actor);

    let event = make_socket_state_changed(SocketState::Connected);
    msgbus::publish_any(
        MessagingSwitchboard::socket_state_changed_topic(
            ClientId::from("BINANCE"),
            "binance-futures-market-streams",
        ),
        &event,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_socket_state_changes, Vec::new());
}

#[rstest]
fn test_unsubscribe_socket_state_stops_delivery(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_socket_state(None, None, None);
    drop(actor);

    let connected = make_socket_state_changed(SocketState::Connected);
    msgbus::publish_any(
        MessagingSwitchboard::socket_state_changed_topic(
            ClientId::from("BINANCE"),
            "binance-futures-market-streams",
        ),
        &connected,
    );

    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.unsubscribe_socket_state(None, None);
    drop(actor);

    let disconnected = make_socket_state_changed(SocketState::Disconnected);
    msgbus::publish_any(
        MessagingSwitchboard::socket_state_changed_topic(
            ClientId::from("BINANCE"),
            "binance-futures-market-streams",
        ),
        &disconnected,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_socket_state_changes, vec![connected]);
}

#[rstest]
fn test_subscribe_socket_state_dispatches_in_priority_order(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let mut actor_high = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("ACTOR-HIGH")),
        ..DataActorConfig::default()
    });

    actor_high
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    let high_id = actor_high.actor_id().inner();
    register_actor(actor_high);

    let mut actor_low = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("ACTOR-LOW")),
        ..DataActorConfig::default()
    });

    actor_low.register(trader_id, clock, cache).unwrap();
    let low_id = actor_low.actor_id().inner();
    register_actor(actor_low);

    let mut high = get_actor_unchecked::<TestDataActor>(&high_id);
    high.start().unwrap();
    high.subscribe_socket_state(None, None, Some(100));
    drop(high);

    let mut low = get_actor_unchecked::<TestDataActor>(&low_id);
    low.start().unwrap();
    low.subscribe_socket_state(None, None, Some(10));
    drop(low);

    let topic = MessagingSwitchboard::socket_state_changed_topic(
        ClientId::from("BINANCE"),
        "binance-futures-market-streams",
    );
    let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subscriptions.len(), 2);
    assert_eq!(subscriptions[0].priority, 100);
    assert_eq!(subscriptions[1].priority, 10);

    let event = make_socket_state_changed(SocketState::Disconnected);
    msgbus::publish_any(topic, &event);

    let high = get_actor_unchecked::<TestDataActor>(&high_id);
    let low = get_actor_unchecked::<TestDataActor>(&low_id);
    assert_eq!(high.received_socket_state_changes, vec![event.clone()]);
    assert_eq!(low.received_socket_state_changes, vec![event]);
}

#[rstest]
fn test_subscribe_socket_state_resubscribe_does_not_update_priority(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_socket_state(None, None, Some(10));
    actor.subscribe_socket_state(None, None, Some(100));
    drop(actor);

    let topic = MessagingSwitchboard::socket_state_changed_topic(
        ClientId::from("BINANCE"),
        "binance-futures-market-streams",
    );
    let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0].priority, 10);
}

#[rstest]
fn test_queue_state_changed_skips_delivery_when_not_running(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.subscribe_queue_state(None, None);
    drop(actor);

    let event = make_queue_state_changed(QueueState::Triggered, 73);
    msgbus::publish_any(
        MessagingSwitchboard::queue_state_changed_topic(SystemChannel::ExecCommands),
        &event,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_queue_state_changes, Vec::new());
}

#[rstest]
fn test_unsubscribe_queue_state_stops_delivery(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_queue_state(None, None);
    drop(actor);

    let triggered = make_queue_state_changed(QueueState::Triggered, 79);
    msgbus::publish_any(
        MessagingSwitchboard::queue_state_changed_topic(SystemChannel::ExecCommands),
        &triggered,
    );

    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.unsubscribe_queue_state(None);
    drop(actor);

    let cleared = make_queue_state_changed(QueueState::Cleared, 83);
    msgbus::publish_any(
        MessagingSwitchboard::queue_state_changed_topic(SystemChannel::ExecCommands),
        &cleared,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_queue_state_changes, vec![triggered]);
}

#[rstest]
fn test_subscribe_queue_state_dispatches_in_priority_order(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let mut actor_high = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("ACTOR-HIGH")),
        ..DataActorConfig::default()
    });

    actor_high
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    let high_id = actor_high.actor_id().inner();
    register_actor(actor_high);

    let mut actor_low = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("ACTOR-LOW")),
        ..DataActorConfig::default()
    });

    actor_low.register(trader_id, clock, cache).unwrap();
    let low_id = actor_low.actor_id().inner();
    register_actor(actor_low);

    let mut high = get_actor_unchecked::<TestDataActor>(&high_id);
    high.start().unwrap();
    high.subscribe_queue_state(None, Some(100));
    drop(high);

    let mut low = get_actor_unchecked::<TestDataActor>(&low_id);
    low.start().unwrap();
    low.subscribe_queue_state(None, Some(10));
    drop(low);

    let topic = MessagingSwitchboard::queue_state_changed_topic(SystemChannel::ExecCommands);
    let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subscriptions.len(), 2);
    assert_eq!(subscriptions[0].priority, 100);
    assert_eq!(subscriptions[1].priority, 10);

    let event = make_queue_state_changed(QueueState::Triggered, 89);
    msgbus::publish_any(topic, &event);

    let high = get_actor_unchecked::<TestDataActor>(&high_id);
    let low = get_actor_unchecked::<TestDataActor>(&low_id);
    assert_eq!(high.received_queue_state_changes, vec![event.clone()]);
    assert_eq!(low.received_queue_state_changes, vec![event]);
}

#[rstest]
fn test_subscribe_queue_state_resubscribe_does_not_update_priority(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_queue_state(None, Some(10));
    actor.subscribe_queue_state(None, Some(100));
    drop(actor);

    let topic = MessagingSwitchboard::queue_state_changed_topic(SystemChannel::ExecCommands);
    let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0].priority, 10);
}

fn make_component_state_changed(
    trader_id: TraderId,
    component_id: &str,
    state: ComponentState,
    ts: u64,
) -> ComponentStateChanged {
    ComponentStateChanged::new(
        trader_id,
        Ustr::from(component_id),
        Ustr::from("TestStrategy"),
        state,
        IndexMap::new(),
        UUID4::new(),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    )
}

#[rstest]
#[case(None, vec![0, 1, 2])]
#[case(Some("Strategy.A-001"), vec![0])]
#[case(Some("Strategy*-002"), vec![1])]
fn test_component_state_filters_route_matching_events(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] filter: Option<&str>,
    #[case] expected: Vec<usize>,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_component_state(filter.map(ComponentId::from), Some(50));
    drop(actor);

    let mut events = Vec::new();

    for (idx, component_id) in ["Strategy.A-001", "Strategy*-002", "StrategyB-003"]
        .into_iter()
        .enumerate()
    {
        let event = make_component_state_changed(
            trader_id,
            component_id,
            ComponentState::Running,
            (idx as u64) + 10,
        );
        msgbus::publish_any(
            MessagingSwitchboard::component_state_changed_topic(ComponentId::from(component_id)),
            &event,
        );
        events.push(event);
    }

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(
        actor.received_component_state_changes,
        expected
            .into_iter()
            .map(|i| events[i].clone())
            .collect::<Vec<_>>()
    );
}

#[rstest]
fn test_component_state_unsubscribe_preserves_other_filters(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let first = ComponentId::from("Strategy-001");
    let second = ComponentId::from("Strategy-002");
    actor.subscribe_component_state(Some(first), None);
    actor.subscribe_component_state(Some(second), None);
    actor.subscribe_component_state(None, None);
    actor.unsubscribe_component_state(None);
    actor.unsubscribe_component_state(Some(first));
    drop(actor);

    let first_event =
        make_component_state_changed(trader_id, first.as_str(), ComponentState::Running, 10);
    let second_event =
        make_component_state_changed(trader_id, second.as_str(), ComponentState::Stopped, 20);
    msgbus::publish_any(
        MessagingSwitchboard::component_state_changed_topic(first),
        &first_event,
    );
    msgbus::publish_any(
        MessagingSwitchboard::component_state_changed_topic(second),
        &second_event,
    );

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_component_state_changes, vec![second_event]);
}

#[rstest]
fn test_subscribe_component_state_dispatches_in_priority_order(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let mut actor_high = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("HIGH-COMP")),
        ..DataActorConfig::default()
    });

    actor_high
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    let high_id = actor_high.actor_id().inner();
    register_actor(actor_high);

    let mut actor_low = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("LOW-COMP")),
        ..DataActorConfig::default()
    });

    actor_low.register(trader_id, clock, cache).unwrap();
    let low_id = actor_low.actor_id().inner();
    register_actor(actor_low);

    let mut high = get_actor_unchecked::<TestDataActor>(&high_id);
    high.start().unwrap();
    drop(high);

    let mut low = get_actor_unchecked::<TestDataActor>(&low_id);
    low.start().unwrap();
    drop(low);

    let mut high = get_actor_unchecked::<TestDataActor>(&high_id);
    high.subscribe_component_state(None, Some(100));
    drop(high);

    let mut low = get_actor_unchecked::<TestDataActor>(&low_id);
    low.subscribe_component_state(None, Some(10));
    drop(low);

    let target = ComponentId::from("Observed-001");
    let topic = MessagingSwitchboard::component_state_changed_topic(target);
    let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subscriptions.len(), 2);
    assert_eq!(subscriptions[0].priority, 100);
    assert_eq!(subscriptions[1].priority, 10);

    let event =
        make_component_state_changed(trader_id, target.as_str(), ComponentState::Running, 42);
    msgbus::publish_any(topic, &event);

    let high = get_actor_unchecked::<TestDataActor>(&high_id);
    let low = get_actor_unchecked::<TestDataActor>(&low_id);
    assert_eq!(high.received_component_state_changes, vec![event.clone()]);
    assert_eq!(low.received_component_state_changes, vec![event]);
}

#[rstest]
#[case(false, false)]
#[case(false, true)]
#[case(true, false)]
#[case(true, true)]
fn test_subscribe_component_state_does_not_deliver_to_replacement_actor(
    #[case] use_queued: bool,
    #[case] subscribe_before_register: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let observer_id = ActorId::new("REPLACE-OBS-001");

    let mut original = TestDataActor::new(DataActorConfig {
        actor_id: Some(observer_id),
        ..DataActorConfig::default()
    });

    original
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    let actor_id = original.actor_id().inner();

    if subscribe_before_register {
        original.subscribe_component_state(None, Some(10));
    }

    register_actor(original);

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        actor.start().unwrap();

        if !subscribe_before_register {
            actor.subscribe_component_state(None, Some(10));
        }
    }

    let replacement_clock = clock;
    let replacement_cache = cache;
    let replaced = Rc::new(Cell::new(false));
    let replaced_flag = replaced.clone();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(None),
        ShareableMessageHandler::from_typed(move |_event: &ComponentStateChanged| {
            if replaced_flag.replace(true) {
                return;
            }

            deregister_actor(&actor_id);

            let mut replacement = TestDataActor::new(DataActorConfig {
                actor_id: Some(observer_id),
                ..DataActorConfig::default()
            });

            replacement
                .register(
                    trader_id,
                    replacement_clock.clone(),
                    replacement_cache.clone(),
                )
                .unwrap();
            register_actor(replacement);

            let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
            actor.start().unwrap();
        }),
        Some(100),
    );

    let target = ComponentId::from("Observed-001");
    let topic = MessagingSwitchboard::component_state_changed_topic(target);
    let event =
        make_component_state_changed(trader_id, target.as_str(), ComponentState::Running, 42);

    if use_queued {
        let _scope = QueuedCallbackScope::enter();
        msgbus::publish_any(topic, &event);
        drain_callbacks(10).unwrap();
    } else {
        msgbus::publish_any(topic, &event);
    }

    assert!(replaced.get());
    let replacement = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert!(replacement.received_component_state_changes.is_empty());
}

#[rstest]
fn test_subscribe_component_state_stale_live_actor_fails_closed_under_queued_delivery(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    #[derive(Debug)]
    struct AlternateActor {
        core: DataActorCore,
    }

    nautilus_actor!(AlternateActor);

    impl DataActor for AlternateActor {}

    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let shared_id = ActorId::new("STALE-LIVE-001");
    let shared_ustr = shared_id.inner();

    // Case 1: live actor A subscribed before register_actor while same-type busy B starts
    let mut live_a = TestDataActor::new(DataActorConfig {
        actor_id: Some(shared_id),
        ..DataActorConfig::default()
    });

    live_a
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    live_a.subscribe_component_state(None, Some(10));

    let mut replacement_b = TestDataActor::new(DataActorConfig {
        actor_id: Some(shared_id),
        ..DataActorConfig::default()
    });

    replacement_b
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    register_actor(replacement_b);

    {
        let _scope = QueuedCallbackScope::enter();
        let entry = ActorEntry::<TestDataActor>::find(&shared_ustr).unwrap();
        entry.step(|actor| actor.start()).unwrap().unwrap();
        drain_callbacks(10).unwrap();
    }

    assert!(
        get_actor_unchecked::<TestDataActor>(&shared_ustr)
            .received_component_state_changes
            .is_empty()
    );
    assert!(callback_failure().is_none());

    // Case 2: live actor A (including after dispose) calling subscribe while different-type B
    // occupies shared_id must neither bind to B nor latch InvalidDestination on drain
    live_a.dispose().unwrap();
    deregister_actor(&shared_ustr);

    let mut alt_b = AlternateActor {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(shared_id),
            ..DataActorConfig::default()
        }),
    };

    alt_b.register(trader_id, clock, cache).unwrap();
    register_actor(alt_b);

    live_a.subscribe_component_state(Some(ComponentId::from("Observed-001")), Some(10));

    let target = ComponentId::from("Observed-001");
    let topic = MessagingSwitchboard::component_state_changed_topic(target);
    let event =
        make_component_state_changed(trader_id, target.as_str(), ComponentState::Running, 42);

    {
        let _scope = QueuedCallbackScope::enter();
        msgbus::publish_any(topic, &event);
        drain_callbacks(10).unwrap();
    }

    assert!(callback_failure().is_none());
    drop(live_a);
}

#[rstest]
fn test_subscribe_component_state_resubscribe_does_not_update_priority(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_component_state(None, Some(10));
    actor.subscribe_component_state(None, Some(100));
    drop(actor);

    let topic =
        MessagingSwitchboard::component_state_changed_topic(ComponentId::from("Observed-001"));
    let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0].priority, 10);
}

#[rstest]
fn test_component_state_publishes_actual_transitions_in_order_and_skips_invalid(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    *get_message_bus().borrow_mut() = MessageBus::default();
    let received: Rc<RefCell<Vec<ComponentStateChanged>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = received.clone();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(None),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            sink.borrow_mut().push(event.clone());
        }),
        None,
    );

    clock.borrow_mut().set_time(UnixNanos::from(100));

    let mut actor = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("LIFE-ACTOR")),
        ..DataActorConfig::default()
    });

    actor.register(trader_id, clock.clone(), cache).unwrap();
    let actor_id = actor.actor_id().inner();
    register_actor(actor);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);

    clock.borrow_mut().set_time(UnixNanos::from(200));
    assert!(actor.stop().is_err());

    clock.borrow_mut().set_time(UnixNanos::from(300));
    actor.start().unwrap();
    assert!(actor.resume().is_err());

    clock.borrow_mut().set_time(UnixNanos::from(400));
    actor.stop().unwrap();

    clock.borrow_mut().set_time(UnixNanos::from(500));
    actor.resume().unwrap();

    clock.borrow_mut().set_time(UnixNanos::from(600));
    actor.degrade().unwrap();

    clock.borrow_mut().set_time(UnixNanos::from(700));
    actor.fault().unwrap();

    let events = received.borrow();
    let states: Vec<ComponentState> = events.iter().map(|e| e.state).collect();
    let timestamps: Vec<u64> = events.iter().map(|e| e.ts_event.as_u64()).collect();
    assert_eq!(
        states,
        vec![
            ComponentState::Ready,
            ComponentState::Starting,
            ComponentState::Running,
            ComponentState::Stopping,
            ComponentState::Stopped,
            ComponentState::Resuming,
            ComponentState::Running,
            ComponentState::Degrading,
            ComponentState::Degraded,
            ComponentState::Faulting,
            ComponentState::Faulted,
        ]
    );
    assert_eq!(
        timestamps,
        vec![100, 300, 300, 400, 400, 500, 500, 600, 600, 700, 700]
    );
    let mut unique_ids = AHashSet::new();

    for event in events.iter() {
        assert_eq!(event.trader_id, trader_id);
        assert_eq!(event.component_id, actor_id);
        assert_eq!(event.component_type, Ustr::from("TestDataActor"));
        assert_eq!(event.ts_event, event.ts_init);
        assert!(unique_ids.insert(event.event_id));
    }
}

#[rstest]
fn test_component_state_skips_unregistered_and_synchronous_self_reentry(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    #[derive(Debug)]
    struct SelfSubscribingActor {
        core: DataActorCore,
        observed: Vec<ComponentState>,
    }

    nautilus_actor!(SelfSubscribingActor);

    impl DataActor for SelfSubscribingActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_component_state(None, None);
            Ok(())
        }

        fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
            self.observed.push(event.state);
            Ok(())
        }
    }

    *get_message_bus().borrow_mut() = MessageBus::default();
    let bus_events: Rc<RefCell<Vec<ComponentState>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = bus_events.clone();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(None),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            sink.borrow_mut().push(event.state);
        }),
        None,
    );

    // Unregistered transition must not panic or publish
    let mut unregistered = TestDataActor::new(DataActorConfig::default());
    unregistered.initialize().unwrap();
    assert!(bus_events.borrow().is_empty());

    // Synchronous self-subscription skips self-delivery while transitioning to prevent aliasing
    let sync_id = ActorId::new("SELF-SUB-SYNC");

    let mut sync_actor = SelfSubscribingActor {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(sync_id),
            ..Default::default()
        }),
        observed: Vec::new(),
    };

    sync_actor
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    register_actor(sync_actor);
    get_actor_unchecked::<SelfSubscribingActor>(&sync_id.inner())
        .start()
        .unwrap();
    assert!(
        get_actor_unchecked::<SelfSubscribingActor>(&sync_id.inner())
            .observed
            .is_empty()
    );
    assert_eq!(
        *bus_events.borrow(),
        vec![
            ComponentState::Ready,
            ComponentState::Starting,
            ComponentState::Running,
        ]
    );

    // Queued delivery safely delivers self Running at the callback drain boundary
    let _queued = super::QueuedCallbackScope::enter();
    let queued_id = ActorId::new("SELF-SUB-QUEUED");

    let mut queued_actor = SelfSubscribingActor {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(queued_id),
            ..Default::default()
        }),
        observed: Vec::new(),
    };

    queued_actor.register(trader_id, clock, cache).unwrap();
    register_actor(queued_actor);
    get_actor_unchecked::<SelfSubscribingActor>(&queued_id.inner())
        .start()
        .unwrap();
    super::drain_callbacks(16).unwrap();
    assert_eq!(
        get_actor_unchecked::<SelfSubscribingActor>(&queued_id.inner()).observed,
        vec![ComponentState::Running]
    );
}

#[rstest]
fn test_component_state_sync_observer_preserves_fifo_order_and_blocks_reentry(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    #[derive(Debug)]
    struct PeerStartingObserver {
        core: DataActorCore,
        peer_to_start: Option<Ustr>,
        stop_self_result: Option<bool>,
        self_signal_count: usize,
        observed: Vec<(Ustr, ComponentState)>,
    }

    nautilus_actor!(PeerStartingObserver);

    impl DataActor for PeerStartingObserver {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_signal("self-sig", None);
            self.subscribe_component_state(None, Some(100));
            Ok(())
        }

        fn on_signal(&mut self, _signal: &Signal) -> anyhow::Result<()> {
            self.self_signal_count += 1;
            Ok(())
        }

        fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
            self.observed.push((event.component_id, event.state));
            self.publish_signal("self-sig", "1".to_string(), UnixNanos::default());

            if self.stop_self_result.is_none() {
                let id = self.actor_id().inner();
                self.stop_self_result = Some(stop_component(&id).is_err());
            }

            if event.state == ComponentState::Running
                && let Some(peer_id) = self.peer_to_start.take()
            {
                get_actor_unchecked::<TestDataActor>(&peer_id)
                    .start()
                    .unwrap();
            }

            Ok(())
        }
    }

    #[derive(Debug)]
    struct SignalStartingObserver {
        core: DataActorCore,
        peer_to_start: Option<Ustr>,
        signal_count: usize,
        observed: Vec<(Ustr, ComponentState)>,
    }

    nautilus_actor!(SignalStartingObserver);

    impl DataActor for SignalStartingObserver {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_signal("kick", None);
            self.subscribe_signal("echo", None);
            self.subscribe_component_state(None, None);
            Ok(())
        }

        fn on_signal(&mut self, _signal: &Signal) -> anyhow::Result<()> {
            self.signal_count += 1;

            if let Some(peer_id) = self.peer_to_start.take() {
                get_actor_unchecked::<TestDataActor>(&peer_id)
                    .start()
                    .unwrap();
            }

            Ok(())
        }

        fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
            self.observed.push((event.component_id, event.state));
            Ok(())
        }
    }

    #[derive(Debug)]
    struct StartPeerOnStartActor {
        core: DataActorCore,
        peer_id: Ustr,
        signals: usize,
    }

    nautilus_actor!(StartPeerOnStartActor);

    impl DataActor for StartPeerOnStartActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_signal("during-start", None);
            start_component(&self.peer_id)?;
            Ok(())
        }

        fn on_signal(&mut self, _signal: &Signal) -> anyhow::Result<()> {
            self.signals += 1;
            Ok(())
        }
    }

    *get_message_bus().borrow_mut() = MessageBus::default();

    let peer_b_id = ActorId::new("PEER-B");
    let peer_c_id = ActorId::new("PEER-C");
    let peer_d_id = ActorId::new("PEER-D");
    let observer_id = ActorId::new("OBS-REENTRY");
    let low_observer_id = ActorId::new("OBS-LOW");
    let signal_observer_id = ActorId::new("OBS-SIGNAL");

    for id in [peer_b_id, peer_c_id, peer_d_id] {
        let mut peer = TestDataActor::new(DataActorConfig {
            actor_id: Some(id),
            ..Default::default()
        });

        peer.register(trader_id, clock.clone(), cache.clone())
            .unwrap();
        register_actor(peer);
    }

    let mut low_observer = TestDataActor::new(DataActorConfig {
        actor_id: Some(low_observer_id),
        ..Default::default()
    });

    low_observer
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    register_actor(low_observer);

    {
        let mut low = get_actor_unchecked::<TestDataActor>(&low_observer_id.inner());
        low.start().unwrap();
        low.subscribe_component_state(None, Some(10));
    }

    let mut observer = PeerStartingObserver {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(observer_id),
            ..Default::default()
        }),
        peer_to_start: Some(peer_c_id.inner()),
        stop_self_result: None,
        self_signal_count: 0,
        observed: Vec::new(),
    };

    observer
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    register_component_actor(observer);
    start_component(&observer_id.inner()).unwrap();

    get_actor_unchecked::<TestDataActor>(&peer_b_id.inner())
        .start()
        .unwrap();

    assert_eq!(
        get_actor_unchecked::<TestDataActor>(&peer_c_id.inner()).state(),
        ComponentState::Running
    );

    let expected_order = vec![
        (peer_b_id.inner(), ComponentState::Starting),
        (peer_b_id.inner(), ComponentState::Running),
        (peer_c_id.inner(), ComponentState::Starting),
        (peer_c_id.inner(), ComponentState::Running),
    ];

    {
        let high = get_actor_unchecked::<PeerStartingObserver>(&observer_id.inner());
        assert_eq!(high.stop_self_result, Some(true));
        assert_eq!(high.self_signal_count, 0);
        assert_eq!(high.observed, expected_order);
    }

    let low_events: Vec<(Ustr, ComponentState)> =
        get_actor_unchecked::<TestDataActor>(&low_observer_id.inner())
            .received_component_state_changes
            .iter()
            .filter(|e| e.component_id == peer_b_id.inner() || e.component_id == peer_c_id.inner())
            .map(|e| (e.component_id, e.state))
            .collect();
    assert_eq!(low_events, expected_order);

    // Starting a peer from on_signal must not reenter the active signal handler mutably,
    // and a peer Starting subscriber calling stop_component on the active signal handler must fail
    let mut signal_observer = SignalStartingObserver {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(signal_observer_id),
            ..Default::default()
        }),
        peer_to_start: Some(peer_d_id.inner()),
        signal_count: 0,
        observed: Vec::new(),
    };

    signal_observer
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    register_component_actor(signal_observer);
    start_component(&signal_observer_id.inner()).unwrap();

    let stop_signal_obs_err: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
    let stop_signal_obs_sink = stop_signal_obs_err.clone();
    let entry_busy_err: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
    let entry_busy_sink = entry_busy_err.clone();
    let echo_publisher_id = low_observer_id.inner();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(peer_d_id))),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            if event.state == ComponentState::Starting {
                *stop_signal_obs_sink.borrow_mut() =
                    Some(stop_component(&signal_observer_id.inner()).is_err());
                let entry = super::registry::ActorEntry::<SignalStartingObserver>::find(
                    &signal_observer_id.inner(),
                )
                .unwrap();
                *entry_busy_sink.borrow_mut() = Some(matches!(
                    entry.step(|_| ()),
                    Err(super::registry::ActorAccessError::Busy)
                ));
                get_actor_unchecked::<TestDataActor>(&echo_publisher_id).publish_signal(
                    "echo",
                    "1".to_string(),
                    UnixNanos::default(),
                );
            }
        }),
        None,
    );

    get_actor_unchecked::<TestDataActor>(&low_observer_id.inner()).publish_signal(
        "kick",
        "1".to_string(),
        UnixNanos::default(),
    );

    assert_eq!(
        get_actor_unchecked::<TestDataActor>(&peer_d_id.inner()).state(),
        ComponentState::Running
    );
    assert_eq!(*stop_signal_obs_err.borrow(), Some(true));
    assert_eq!(*entry_busy_err.borrow(), Some(true));

    {
        let obs = get_actor_unchecked::<SignalStartingObserver>(&signal_observer_id.inner());
        assert_eq!(obs.signal_count, 1);
        assert!(obs.observed.is_empty());
    }

    // Observer publishing a signal back to the transitioning component during sync transition_state
    // must not reenter the transitioning component while `&mut self` is live
    let target_id = ActorId::new("SIG-TARGET");

    let mut target = TestDataActor::new(DataActorConfig {
        actor_id: Some(target_id),
        ..Default::default()
    });

    target
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    register_actor(target);

    {
        let mut target_ref = get_actor_unchecked::<TestDataActor>(&target_id.inner());
        target_ref.start().unwrap();
        target_ref.subscribe_signal("reenter-target", None);
        target_ref.stop().unwrap();
    }

    let publisher_id = low_observer_id.inner();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(target_id))),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            if event.state == ComponentState::Running {
                get_actor_unchecked::<TestDataActor>(&publisher_id).publish_signal(
                    "reenter-target",
                    "1".to_string(),
                    UnixNanos::default(),
                );
            }
        }),
        None,
    );

    get_actor_unchecked::<TestDataActor>(&target_id.inner())
        .resume()
        .unwrap();
    assert!(
        get_actor_unchecked::<TestDataActor>(&target_id.inner())
            .received_signals
            .is_empty()
    );

    // Native on_start running via start_component -> detach -> component::step must mark the
    // actor active so a peer state subscriber cannot deliver signals back into it
    let peer_e_id = ActorId::new("PEER-E");
    let starter_id = ActorId::new("STARTER-ON-START");

    let mut peer_e = TestDataActor::new(DataActorConfig {
        actor_id: Some(peer_e_id),
        ..Default::default()
    });

    peer_e
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    register_component_actor(peer_e);

    let mut starter = StartPeerOnStartActor {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(starter_id),
            ..Default::default()
        }),
        peer_id: peer_e_id.inner(),
        signals: 0,
    };

    starter.register(trader_id, clock, cache).unwrap();
    register_component_actor(starter);

    let starter_busy_in_peer_event: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
    let starter_busy_sink = starter_busy_in_peer_event.clone();
    let pub_id = low_observer_id.inner();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(peer_e_id))),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            if event.state == ComponentState::Starting {
                let entry =
                    super::registry::ActorEntry::<StartPeerOnStartActor>::find(&starter_id.inner())
                        .unwrap();
                *starter_busy_sink.borrow_mut() = Some(matches!(
                    entry.step(|_| ()),
                    Err(super::registry::ActorAccessError::Busy)
                ));
                get_actor_unchecked::<TestDataActor>(&pub_id).publish_signal(
                    "during-start",
                    "1".to_string(),
                    UnixNanos::default(),
                );
            }
        }),
        None,
    );

    start_component(&starter_id.inner()).unwrap();
    assert_eq!(*starter_busy_in_peer_event.borrow(), Some(true));
    assert_eq!(
        get_actor_unchecked::<StartPeerOnStartActor>(&starter_id.inner()).signals,
        0
    );
}

#[rstest]
fn test_component_state_fails_without_mutating_when_clock_or_bus_borrowed(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    *get_message_bus().borrow_mut() = MessageBus::default();
    let received: Rc<RefCell<Vec<ComponentState>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = received.clone();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(None),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            sink.borrow_mut().push(event.state);
        }),
        None,
    );

    let actor_id = ActorId::new("BORROW-GUARD-ACTOR");

    let mut actor = TestDataActor::new(DataActorConfig {
        actor_id: Some(actor_id),
        ..Default::default()
    });

    // Failed registration under borrowed bus or shared clock borrow must remain retryable
    {
        let bus = get_message_bus();
        let _bus_guard = bus.borrow();
        assert!(
            actor
                .register(trader_id, clock.clone(), cache.clone())
                .is_err()
        );
    }

    assert_eq!(actor.state(), ComponentState::PreInitialized);
    assert!(received.borrow().is_empty());

    {
        let _clock_ref = clock.borrow();
        assert!(
            actor
                .register(trader_id, clock.clone(), cache.clone())
                .is_err()
        );
    }

    assert_eq!(actor.state(), ComponentState::PreInitialized);
    assert!(received.borrow().is_empty());

    actor.register(trader_id, clock.clone(), cache).unwrap();
    assert_eq!(*received.borrow(), vec![ComponentState::Ready]);
    received.borrow_mut().clear();

    {
        let _clock_guard = clock.borrow_mut();
        assert!(actor.start().is_err());
    }

    assert_eq!(actor.state(), ComponentState::Ready);
    assert!(received.borrow().is_empty());

    {
        let bus = get_message_bus();
        let _bus_guard = bus.borrow();
        assert!(actor.start().is_err());
    }

    assert_eq!(actor.state(), ComponentState::Ready);
    assert!(received.borrow().is_empty());

    actor.start().unwrap();
    assert_eq!(actor.state(), ComponentState::Running);
    assert_eq!(
        *received.borrow(),
        vec![ComponentState::Starting, ComponentState::Running]
    );
}

#[rstest]
fn test_subscribe_signal_wildcard_matches_all_names(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    // Empty name = subscribe to all signals
    actor.subscribe_signal("", None);
    drop(actor);

    let publisher = get_actor_unchecked::<TestDataActor>(&actor_id);
    publisher.publish_signal("alpha", "1".to_string(), UnixNanos::default());
    publisher.publish_signal("beta", "2".to_string(), UnixNanos::default());
    drop(publisher);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_signals.len(), 2);
    assert_eq!(actor.received_signals[0].name, "alpha");
    assert_eq!(actor.received_signals[1].name, "beta");
}

#[rstest]
fn test_unsubscribe_signal_stops_delivery(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    actor.subscribe_signal("alpha", None);
    drop(actor);

    let publisher = get_actor_unchecked::<TestDataActor>(&actor_id);
    publisher.publish_signal("alpha", "1".to_string(), UnixNanos::default());
    drop(publisher);

    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_signals.len(), 1);

    actor.unsubscribe_signal("alpha");
    drop(actor);

    let publisher = get_actor_unchecked::<TestDataActor>(&actor_id);
    publisher.publish_signal("alpha", "2".to_string(), UnixNanos::default());
    drop(publisher);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(actor.received_signals.len(), 1);
}

#[rstest]
#[case(100, 10)]
#[case(1_000_000, 10)] // Above old u8 ceiling: locks in u32 widening
#[case(u32::MAX, 0)] // Saturated boundary
fn test_subscribe_signal_dispatches_in_priority_order(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] high_priority: u32,
    #[case] low_priority: u32,
) {
    use crate::msgbus::switchboard::get_signal_topic;

    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let mut actor_high = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("ACTOR-HIGH")),
        ..DataActorConfig::default()
    });

    actor_high
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    let high_id = actor_high.actor_id().inner();
    register_actor(actor_high);

    let mut actor_low = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::new("ACTOR-LOW")),
        ..DataActorConfig::default()
    });

    actor_low.register(trader_id, clock, cache).unwrap();
    let low_id = actor_low.actor_id().inner();
    register_actor(actor_low);

    let mut high = get_actor_unchecked::<TestDataActor>(&high_id);
    high.start().unwrap();
    high.subscribe_signal("trigger", Some(high_priority));
    drop(high);

    let mut low = get_actor_unchecked::<TestDataActor>(&low_id);
    low.start().unwrap();
    low.subscribe_signal("trigger", Some(low_priority));
    drop(low);

    // Bus must dispatch the high-priority subscription first regardless of
    // registration order, including for priorities above the old u8 ceiling.
    let topic = get_signal_topic("trigger");
    let subs = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0].priority, high_priority);
    assert_eq!(subs[1].priority, low_priority);

    // Both actors still receive the signal end-to-end.
    let publisher = get_actor_unchecked::<TestDataActor>(&high_id);
    publisher.publish_signal("trigger", "go".to_string(), UnixNanos::default());
    drop(publisher);

    let high = get_actor_unchecked::<TestDataActor>(&high_id);
    let low = get_actor_unchecked::<TestDataActor>(&low_id);
    assert_eq!(high.received_signals.len(), 1);
    assert_eq!(low.received_signals.len(), 1);
}

#[rstest]
fn test_subscribe_signal_resubscribe_does_not_update_priority(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    use crate::msgbus::switchboard::get_signal_topic;

    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();

    // First subscription wins; second is silently dropped (warn-only).
    actor.subscribe_signal("trigger", Some(10));
    actor.subscribe_signal("trigger", Some(100));
    drop(actor);

    let topic = get_signal_topic("trigger");
    let subs = get_message_bus().borrow_mut().matching_subscriptions(topic);
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].priority, 10);
}

#[rstest]
fn test_add_synthetic_stores_in_cache(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    use std::str::FromStr;

    use nautilus_model::{
        identifiers::{InstrumentId, Symbol},
        instruments::SyntheticInstrument,
    };

    let actor_id = register_data_actor(clock, cache.clone(), trader_id);
    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);

    let comp1 = InstrumentId::from_str("BTC-USD.VENUE").unwrap();
    let comp2 = InstrumentId::from_str("ETH-USD.VENUE").unwrap();
    let formula = format!("({comp1} + {comp2}) / 2.0");
    let synthetic = SyntheticInstrument::builder()
        .symbol(Symbol::from("SYN"))
        .price_precision(2)
        .components(vec![comp1, comp2])
        .formula(&formula)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let synthetic_id = synthetic.id;

    actor.add_synthetic(synthetic.clone()).unwrap();

    assert!(cache.borrow().synthetic(&synthetic_id).is_some());

    // Adding again should error
    let err = actor.add_synthetic(synthetic).unwrap_err().to_string();
    assert!(err.contains("already exists"));
}

#[rstest]
fn test_update_synthetic_replaces_existing(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    use std::str::FromStr;

    use nautilus_model::{
        identifiers::{InstrumentId, Symbol},
        instruments::SyntheticInstrument,
    };

    let actor_id = register_data_actor(clock, cache.clone(), trader_id);
    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);

    let comp1 = InstrumentId::from_str("BTC-USD.VENUE").unwrap();
    let comp2 = InstrumentId::from_str("ETH-USD.VENUE").unwrap();
    let symbol = Symbol::from("SYN");
    let original_formula = format!("({comp1} + {comp2}) / 2.0");
    let synthetic = SyntheticInstrument::builder()
        .symbol(symbol)
        .price_precision(2)
        .components(vec![comp1, comp2])
        .formula(&original_formula)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let synthetic_id = synthetic.id;

    // update before add should error
    let err = actor
        .update_synthetic(synthetic.clone())
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not exist"));

    actor.add_synthetic(synthetic).unwrap();

    let new_formula = format!("{comp1} + {comp2}");
    let updated = SyntheticInstrument::builder()
        .symbol(symbol)
        .price_precision(2)
        .components(vec![comp1, comp2])
        .formula(&new_formula)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    actor.update_synthetic(updated).unwrap();

    let guard = cache.borrow();
    let stored = guard.synthetic(&synthetic_id).unwrap();
    assert_eq!(stored.formula, new_formula);
}

#[rstest]
fn test_signal_publication_orders_reserved_deliveries_after_raw_republication(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    super::clear_callbacks().unwrap();
    *get_message_bus().borrow_mut() = MessageBus::default();
    let mut publisher = DataActorCore::new(DataActorConfig::default());
    publisher.register(trader_id, clock, cache.clone()).unwrap();
    let publisher = Rc::new(publisher);
    let nested = publisher.clone();
    msgbus::subscribe_any(
        "data.SignalReentry".into(),
        ShareableMessageHandler::from_typed(move |data: &CustomData| {
            let signal = data.data.as_any().downcast_ref::<Signal>().unwrap();
            if signal.value == "outer" {
                nested.publish_signal("reentry", "inner".to_string(), UnixNanos::from(2));
            }
        }),
        Some(100),
    );

    let received = Rc::new(RefCell::new(Vec::new()));
    let captured = received.clone();
    let callback_cache = cache.clone();
    msgbus::subscribe_any(
        "data.SignalReentry".into(),
        ShareableMessageHandler::from_typed(move |data: &CustomData| {
            let signal = data.data.as_any().downcast_ref::<Signal>().unwrap();
            super::dispatch::reserve(signal.value.capacity())
                .unwrap()
                .commit(
                    (captured.clone(), signal.clone(), callback_cache.clone()),
                    |capture| {
                        let _cache = capture.2.borrow_mut();
                        capture.0.borrow_mut().push(capture.1.clone());
                        true
                    },
                );
        }),
        None,
    );

    let cache_guard = cache.borrow_mut();
    publisher.publish_signal("reentry", "outer".to_string(), UnixNanos::from(1));
    assert!(received.borrow().is_empty());
    drop(cache_guard);
    assert_eq!(super::drain_callbacks(1), Ok(true));
    assert_eq!(super::drain_callbacks(1), Ok(false));
    assert_eq!(
        *received.borrow(),
        [
            Signal::new(
                "reentry".into(),
                "outer".to_string(),
                UnixNanos::from(1),
                UnixNanos::default()
            ),
            Signal::new(
                "reentry".into(),
                "inner".to_string(),
                UnixNanos::from(2),
                UnixNanos::default()
            ),
        ]
    );
    super::clear_callbacks().unwrap();
}

#[rstest]
#[case::self_publication(false)]
#[case::nested_fanout(true)]
fn test_reentrant_signal_publication_preserves_callback_order(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] fanout: bool,
) {
    let _queued_delivery = super::QueuedCallbackScope::enter();
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();
    let trace = Rc::new(RefCell::new(Vec::new()));

    for (name, priority) in [("A", 100), ("B", 10)] {
        if name == "B" && !fanout {
            continue;
        }

        let mut actor = ReentrantSignalActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::new(name)),
                ..DataActorConfig::default()
            }),
            name,
            trace: trace.clone(),
        };

        actor
            .register(trader_id, clock.clone(), cache.clone())
            .unwrap();
        let id = actor.actor_id().inner();
        register_actor(actor);
        let mut actor = get_actor_unchecked::<ReentrantSignalActor>(&id);
        actor.start().unwrap();
        actor.subscribe_signal("reentry", Some(priority));
    }

    let mut publisher = TestDataActor::new(DataActorConfig::default());
    publisher.register(trader_id, clock, cache).unwrap();
    publisher.publish_signal("reentry", "outer".to_string(), UnixNanos::from(1));
    assert!(!super::drain_callbacks(8).unwrap());

    let mut expected = Vec::new();

    for value in ["outer", "inner"] {
        for name in if fanout { &["A", "B"][..] } else { &["A"][..] } {
            expected.push(format!("{name}:{value}:enter"));
            expected.push(format!("{name}:{value}:exit"));
        }
    }

    assert_eq!(*trace.borrow(), expected);
}

#[rstest]
fn test_queued_delivery_runs_route_handlers_at_the_drain(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock.clone(), cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_quotes(audusd_sim.id, None, None);
    actor.subscribe_signal("level", None);
    let _queued_delivery = super::QueuedCallbackScope::enter();
    let quote = QuoteTick::default();

    msgbus::publish_quote(get_quotes_topic(audusd_sim.id), &quote);
    actor.publish_signal("level", "high".to_string(), UnixNanos::from(3));
    clock
        .borrow_mut()
        .set_time_alert_ns("alert", UnixNanos::from(101), None, None)
        .unwrap();
    let events = clock.borrow_mut().advance_time(UnixNanos::from(101), true);
    let handlers = clock.borrow().match_handlers(events.clone());
    for handler in handlers {
        handler.run();
    }

    let received_before = (
        actor.received_quotes.len(),
        actor.received_signals.len(),
        actor.received_time_events.len(),
    );

    drop(actor);
    let pending = super::drain_callbacks(8);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let signals: Vec<&str> = actor
        .received_signals
        .iter()
        .map(|signal| signal.value.as_str())
        .collect();
    assert_eq!(received_before, (0, 0, 0));
    assert_eq!(pending, Ok(false));
    assert_eq!(super::callback_failure(), None);
    assert_eq!(actor.received_quotes, [quote]);
    assert_eq!(signals, ["high"]);
    assert_eq!(actor.received_time_events, events);
}

#[rstest]
fn test_queued_delivery_reserves_nothing_for_a_missing_actor(
    #[from(test_logging)] _logging: Option<LogGuard>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_quotes(audusd_sim.id, None, None);
    let _queued_delivery = super::QueuedCallbackScope::enter();
    deregister_actor(&actor_id);
    arm_shutdown_on_error(true);

    msgbus::publish_quote(get_quotes_topic(audusd_sim.id), &QuoteTick::default());

    let trigger = take_shutdown_on_error_trigger();
    disarm_shutdown_on_error();
    assert_eq!(
        trigger.unwrap().message,
        format!("Actor {actor_id} not found for quote handling")
    );
    assert!(!super::dispatch::has_pending());
    assert_eq!(super::callback_failure(), None);
    assert_eq!(actor.received_quotes, []);
}

#[rstest]
fn test_queued_delivery_charges_the_payload_heap(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_signal("level", None);
    let _queued_delivery = super::QueuedCallbackScope::enter();
    let mut value = String::with_capacity(128 * 1024 * 1024);
    value.push_str("high");

    actor.publish_signal("level", value, UnixNanos::from(3));

    assert_eq!(
        super::callback_failure(),
        Some(super::CallbackDispatchError::Overflow)
    );
    assert_eq!(actor.received_signals, []);
}

#[rstest]
#[case::admitted_while_stopped(true)]
#[case::stopped_and_resumed_after_admission(false)]
fn test_queued_delivery_skips_the_hook_after_a_lifecycle_change(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
    #[case] admitted_while_stopped: bool,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let indicator = Rc::new(QuoteCountingIndicator::default());
    let stale = QuoteTick::default();
    actor.start().unwrap();
    actor.subscribe_quotes(audusd_sim.id, None, None);
    actor
        .core_mut()
        .register_indicator_for_quotes(stale.instrument_id, indicator.clone());
    let _queued_delivery = super::QueuedCallbackScope::enter();
    let topic = get_quotes_topic(audusd_sim.id);

    let current = QuoteTick {
        ts_event: UnixNanos::from(7),
        ..stale
    };

    if admitted_while_stopped {
        actor.stop().unwrap();
        msgbus::publish_quote(topic, &stale);
    } else {
        msgbus::publish_quote(topic, &stale);
        actor.stop().unwrap();
    }

    actor.resume().unwrap();
    drop(actor);
    let pending_stale = super::drain_callbacks(8);
    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let received_stale = actor.received_quotes.clone();
    let updates_stale = indicator.quotes.get();
    let not_running_stale = actor.not_running();
    drop(actor);
    msgbus::publish_quote(topic, &current);
    let pending_current = super::drain_callbacks(8);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(pending_stale, Ok(false));
    assert_eq!(received_stale, []);
    assert_eq!(updates_stale, 1);
    assert!(!not_running_stale);
    assert_eq!(pending_current, Ok(false));
    assert_eq!(actor.received_quotes, [current]);
    assert_eq!(indicator.quotes.get(), 2);
}

#[rstest]
fn test_queued_delivery_restores_running_state_when_a_stale_delivery_unwinds(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let quote = QuoteTick::default();

    let indicator = Rc::new(QuoteCountingIndicator {
        panics: true,
        ..Default::default()
    });

    actor.start().unwrap();
    actor.subscribe_quotes(audusd_sim.id, None, None);
    actor
        .core_mut()
        .register_indicator_for_quotes(quote.instrument_id, indicator);
    let _queued_delivery = super::QueuedCallbackScope::enter();

    msgbus::publish_quote(get_quotes_topic(audusd_sim.id), &quote);
    actor.stop().unwrap();
    actor.resume().unwrap();
    drop(actor);
    let unwound =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| super::drain_callbacks(8)));

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert!(unwound.is_err());
    assert!(actor.is_running());
}

#[rstest]
fn test_queued_delivery_runs_a_response_in_publication_order(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    actor.subscribe_quotes(audusd_sim.id, None, None);
    let (handler, _saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let root = actor
        .request_quotes(audusd_sim.id, None, None, None, None, None)
        .unwrap();

    let [first, historical, second] = [1, 2, 3].map(|ts| QuoteTick {
        ts_event: UnixNanos::from(ts),
        ..QuoteTick::default()
    });

    let payload = QuotesResponse::new(
        root,
        ClientId::new("SOURCE"),
        audusd_sim.id,
        vec![historical],
        None,
        None,
        UnixNanos::from(47),
        None,
    );

    let partial = DataResponseEnvelope::new(DataResponse::Quotes(payload), false, None);
    let _queued_delivery = super::QueuedCallbackScope::enter();

    msgbus::publish_quote(get_quotes_topic(audusd_sim.id), &first);
    msgbus::send_response_envelope(&partial);
    msgbus::publish_quote(get_quotes_topic(audusd_sim.id), &second);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(root, None));

    let received_before = (actor.received_quotes.len(), actor.responses.len());
    let pending_before = actor.core.is_pending_request(&root);
    drop(actor);
    let pending = super::drain_callbacks(8);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(received_before, (0, 0));
    assert!(pending_before);
    assert_eq!(pending, Ok(false));
    assert_eq!(super::callback_failure(), None);
    assert_eq!(actor.received_quotes, [first, historical, second]);
    assert_eq!(
        actor.responses,
        [(root, false, None, 2, true), (root, true, None, 3, false)]
    );
    assert!(!actor.core.is_pending_request(&root));
}

#[rstest]
fn test_queued_delivery_drops_a_response_for_a_cleared_request(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let (handler, _saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let root = actor
        .request_quotes(audusd_sim.id, None, None, None, None, None)
        .unwrap();

    let payload = QuotesResponse::new(
        root,
        ClientId::new("SOURCE"),
        audusd_sim.id,
        vec![QuoteTick::default()],
        None,
        None,
        UnixNanos::from(47),
        None,
    );

    let _queued_delivery = super::QueuedCallbackScope::enter();

    msgbus::send_response(&root, &DataResponse::Quotes(payload));
    actor.stop().unwrap();
    actor.reset().unwrap();
    drop(actor);
    let pending = super::drain_callbacks(8);

    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(pending, Ok(false));
    assert_eq!(super::callback_failure(), None);
    assert_eq!(actor.received_quotes, []);
    assert_eq!(actor.responses, []);
}

#[rstest]
#[case::synchronous(false)]
#[case::queued(true)]
fn test_response_for_a_missing_actor_logs_its_route(
    #[case] queued: bool,
    #[from(test_logging)] _logging: Option<LogGuard>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    audusd_sim: CurrencyPair,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    actor.start().unwrap();
    let (handler, _saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let root = actor
        .request_quotes(audusd_sim.id, None, None, None, None, None)
        .unwrap();
    let _queued_delivery = queued.then(super::QueuedCallbackScope::enter);
    deregister_actor(&actor_id);
    arm_shutdown_on_error(true);

    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(root, None));

    let trigger = take_shutdown_on_error_trigger();
    disarm_shutdown_on_error();
    assert_eq!(
        trigger.unwrap().message,
        format!("Actor {actor_id} not found for response handling")
    );
    assert!(!super::dispatch::has_pending());
    assert_eq!(super::callback_failure(), None);
    assert_eq!(actor.responses, []);
}

#[derive(Default)]
struct QuoteCountingIndicator {
    quotes: Cell<usize>,
    panics: bool,
}

impl ActorIndicator for QuoteCountingIndicator {
    fn key(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn initialized(&self) -> anyhow::Result<bool> {
        Ok(true)
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "the unwind test needs a maintenance step that panics"
    )]
    fn handle_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
        assert!(!self.panics, "indicator failure");
        self.quotes.set(self.quotes.get() + 1);
        Ok(())
    }

    fn handle_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn handle_bar(&self, _bar: &Bar) -> anyhow::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct ReentrantSignalActor {
    core: DataActorCore,
    name: &'static str,
    trace: Rc<RefCell<Vec<String>>>,
}

nautilus_actor!(ReentrantSignalActor);

impl DataActor for ReentrantSignalActor {
    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        self.trace
            .borrow_mut()
            .push(format!("{}:{}:enter", self.name, signal.value));

        if self.name == "A" && signal.value == "outer" {
            self.publish_signal("reentry", "inner".to_string(), UnixNanos::from(2));
        }

        self.trace
            .borrow_mut()
            .push(format!("{}:{}:exit", self.name, signal.value));
        Ok(())
    }
}

#[rstest]
fn test_native_borrow_conflicts_return_component_access_errors(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    actor
        .register(trader_id, clock.clone(), cache.clone())
        .unwrap();
    let cache_borrow = cache.borrow_mut();
    let cache_error = actor.try_cache_ref().unwrap_err();
    drop(cache_borrow);
    let clock_borrow = clock.borrow();
    let clock_error = actor.try_clock_mut().err().unwrap();
    drop(clock_borrow);

    assert_eq!(
        cache_error,
        ComponentAccessError::ReadConflict {
            resource: "cache",
            operation: "cache_ref",
        }
    );
    assert_eq!(
        clock_error,
        ComponentAccessError::WriteConflict {
            resource: "clock",
            operation: "clock_mut",
        }
    );
    assert!(actor.try_cache_ref().is_ok());
    assert!(actor.try_clock_mut().is_ok());
}

#[rstest]
fn test_native_borrow_before_registration_returns_component_access_error() {
    let mut actor = TestDataActor::new(DataActorConfig::default());
    let cache_error = actor.try_cache_ref().unwrap_err();
    let clock_error = actor.try_clock_mut().err().unwrap();

    assert_eq!(
        cache_error,
        ComponentAccessError::NotRegistered {
            resource: "cache",
            operation: "cache_ref",
        }
    );
    assert_eq!(
        clock_error,
        ComponentAccessError::NotRegistered {
            resource: "clock",
            operation: "clock_mut",
        }
    );
}

#[rstest]
#[case("Instrument")]
#[case("BookDeltas")]
#[case("BookDepth")]
#[case("BookSnapshots")]
#[case("MarkPrices")]
#[case("IndexPrices")]
#[case("FundingRates")]
#[case("InstrumentStatus")]
#[case("InstrumentClose")]
#[case("OptionGreeks")]
fn test_instrument_lists_acquire_and_release_original_routes(
    #[case] family: &str,
    #[values(false, true)] mixed_venues: bool,
    #[values(false, true)] disposal: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first = InstrumentId::from("BTC/USD.SIM");

    let second = InstrumentId::from(if mixed_venues {
        "ETH/USD.OTHER"
    } else {
        "ETH/USD.SIM"
    });

    let ids = [second, first, second];
    let client_id = Some(ClientId::from("ORIGINAL"));
    let params: Params = serde_json::from_value(serde_json::json!({"route": 59})).unwrap();
    let interval = NonZeroUsize::new(13).unwrap();

    {
        let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
        match family {
            "Instrument" => actor.subscribe_instrument(ids, client_id, Some(params.clone())),
            "BookDeltas" => actor.subscribe_book_deltas(
                ids,
                BookType::L2_MBP,
                NonZeroUsize::new(7),
                client_id,
                true,
                Some(params.clone()),
            ),
            "BookDepth" => actor.subscribe_book_depth(
                ids,
                BookType::L2_MBP,
                NonZeroUsize::new(7),
                client_id,
                true,
                Some(params.clone()),
            ),
            "BookSnapshots" => actor.subscribe_book_at_interval(
                ids,
                BookType::L2_MBP,
                NonZeroUsize::new(7),
                interval,
                client_id,
                Some(params.clone()),
            ),
            "MarkPrices" => actor.subscribe_mark_prices(ids, client_id, Some(params.clone())),
            "IndexPrices" => actor.subscribe_index_prices(ids, client_id, Some(params.clone())),
            "FundingRates" => actor.subscribe_funding_rates(ids, client_id, Some(params.clone())),
            "InstrumentStatus" => {
                actor.subscribe_instrument_status(ids, client_id, Some(params.clone()));
            }
            "InstrumentClose" => {
                actor.subscribe_instrument_close(ids, client_id, Some(params.clone()));
            }
            "OptionGreeks" => actor.subscribe_option_greeks(ids, client_id, Some(params.clone())),
            _ => unreachable!(),
        }

        if disposal {
            actor.core.unsubscribe_all();
        }

        for id in if disposal {
            vec![]
        } else {
            vec![first, second, first, second]
        } {
            match family {
                "Instrument" => {
                    actor.unsubscribe_instrument(id, Some(ClientId::from("FALLBACK")), None);
                }
                "BookDeltas" => {
                    actor.unsubscribe_book_deltas(id, Some(ClientId::from("FALLBACK")), None);
                }
                "BookDepth" => {
                    actor.unsubscribe_book_depth(id, Some(ClientId::from("FALLBACK")), None);
                }
                "BookSnapshots" => actor.unsubscribe_book_at_interval(
                    id,
                    interval,
                    Some(ClientId::from("FALLBACK")),
                    None,
                ),
                "MarkPrices" => {
                    actor.unsubscribe_mark_prices(id, Some(ClientId::from("FALLBACK")), None);
                }
                "IndexPrices" => {
                    actor.unsubscribe_index_prices(id, Some(ClientId::from("FALLBACK")), None);
                }
                "FundingRates" => {
                    actor.unsubscribe_funding_rates(id, Some(ClientId::from("FALLBACK")), None);
                }
                "InstrumentStatus" => {
                    actor.unsubscribe_instrument_status(id, Some(ClientId::from("FALLBACK")), None);
                }
                "InstrumentClose" => {
                    actor.unsubscribe_instrument_close(id, Some(ClientId::from("FALLBACK")), None);
                }
                "OptionGreeks" => {
                    actor.unsubscribe_option_greeks(id, Some(ClientId::from("FALLBACK")), None);
                }
                _ => unreachable!(),
            }
        }
    }

    let commands = saver.get_messages();
    assert_eq!(commands.len(), if disposal { 2 } else { 3 });

    let DataCommand::Subscribe(command) = &commands[0] else {
        panic!("expected acquisition")
    };

    assert_eq!(command.instrument_ids(), Some([second, first].as_slice()));
    assert_eq!(command.client_id(), client_id.as_ref());
    assert_eq!(command.params(), Some(&params));
    assert_eq!(
        command.venue().copied(),
        if mixed_venues {
            None
        } else {
            Some(first.venue)
        }
    );
    let mut command_ids = AHashSet::from_iter([command.command_id()]);

    let expected_ids = if disposal {
        vec![if mixed_venues {
            vec![second, first]
        } else {
            vec![first, second]
        }]
    } else {
        vec![vec![first], vec![second]]
    };

    for (release, ids) in commands[1..].iter().zip(expected_ids) {
        let DataCommand::Unsubscribe(release) = release else {
            panic!("expected release")
        };

        assert_eq!(release.instrument_ids(), Some(ids.as_slice()));
        assert_eq!(release.client_id(), client_id.as_ref());
        assert_eq!(release.venue(), command.venue());
        assert_eq!(
            serde_json::to_value(release).unwrap()[family]["params"],
            serde_json::to_value(&params).unwrap()
        );
        assert!(command_ids.insert(release.command_id()));
    }
}

#[rstest]
#[case::full_type_release(Some(false))]
#[case::standard_alias_release(Some(true))]
#[case::disposal(None)]
fn test_bar_lists_preserve_standard_ownership_and_original_routes(
    #[case] standard_alias: Option<bool>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let composite = BarType::from("AUD/USD.SIM-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let standard = composite.standard();
    let other = BarType::from("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL");
    let client_id = ClientId::from("BAR-CLIENT");
    let params: Params = serde_json::from_value(serde_json::json!({"route": 73})).unwrap();
    actor.subscribe_bars(
        [composite, standard, composite],
        Some(client_id),
        Some(params),
    );
    actor.subscribe_bars(
        [standard, other],
        Some(ClientId::from("OTHER-CLIENT")),
        None,
    );
    let messages = saver.get_messages();

    let [
        DataCommand::Subscribe(SubscribeCommand::Bars(first)),
        DataCommand::Subscribe(SubscribeCommand::Bars(second)),
    ] = messages.as_slice()
    else {
        panic!("expected two bar acquisitions, was {messages:?}");
    };

    assert_eq!(first.bar_types, vec![composite]);
    assert_eq!(second.bar_types, vec![other]);
    assert_ne!(first.command_id, second.command_id);
    assert_eq!(actor.core.bar_handler_count(), 2);
    saver.clear();

    if let Some(standard_alias) = standard_alias {
        let bar_type = if standard_alias { standard } else { composite };
        actor.unsubscribe_bars(bar_type, Some(ClientId::from("FALLBACK")), None);
        assert_eq!(actor.core.bar_handler_count(), 1);
        actor.unsubscribe_bars([composite, standard, other], None, None);
        actor.unsubscribe_bars([standard, other], None, None);
    } else {
        actor.core.unsubscribe_all();
    }

    let releases = saver.get_messages();

    let mut expected = vec![vec![composite], vec![other]];
    assert_eq!(releases.len(), expected.len());

    for release in &releases {
        let DataCommand::Unsubscribe(UnsubscribeCommand::Bars(command)) = release else {
            panic!("expected bars release, was {release:?}");
        };

        let index = expected
            .iter()
            .position(|bar_types| *bar_types == command.bar_types)
            .expect("each retained subscription releases once");
        let bar_types = expected.remove(index);
        let retained = if bar_types == vec![other] {
            second
        } else {
            first
        };

        let expected = SubscribeCommand::Bars(retained.with_bar_types(bar_types)).into_unsubscribe(
            command.command_id,
            command.ts_init,
            None,
        );
        assert_eq!(
            serde_json::to_value(UnsubscribeCommand::Bars(command.clone())).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    assert!(expected.is_empty());
    assert_eq!(actor.core.bar_handler_count(), 0);
}

#[rstest]
fn test_actor_bar_lists_reject_invalid_venues_before_effects(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let first = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL");
    let second = BarType::from("AUD/USD.OTHER-1-MINUTE-LAST-EXTERNAL");
    let handler = TypedHandler::from(|_: &Bar| {});

    for bar_types in [vec![], vec![first, second]] {
        assert!(
            actor
                .core
                .subscribe_bars(handler.clone(), bar_types.clone(), None, None)
                .is_err()
        );
        assert!(actor.core.unsubscribe_bars(bar_types, None, None).is_err());
    }

    assert_eq!(actor.core.bar_handler_count(), 0);
    assert!(saver.get_messages().is_empty());
    actor.subscribe_bars([first, second], Some(ClientId::from("CROSS-VENUE")), None);
    let commands = saver.get_messages();

    let [DataCommand::Subscribe(SubscribeCommand::Bars(command))] = commands.as_slice() else {
        panic!("expected one list command");
    };

    assert_eq!(command.bar_types, vec![first, second]);
    assert_eq!(command.venue, None);
    assert_eq!(actor.core.bar_handler_count(), 2);
}

#[rstest]
#[case("Quotes")]
#[case("Instrument")]
#[case("BookDeltas")]
#[case("BookDepth")]
#[case("BookSnapshots")]
#[case("InstrumentStatus")]
#[case("InstrumentClose")]
#[case("OptionGreeks")]
fn test_actor_lists_validate_routes_before_retaining_members(
    #[case] family: &str,
    #[values(false, true)] external: bool,
    #[values(false, true)] invalid_first: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let now = UnixNanos::from(47);
    clock.borrow_mut().set_time(now);
    let client_id = ClientId::from("ROUTED");
    if external {
        cache.borrow_mut().add_external_data_client(client_id);
    }

    cache.borrow_mut().add_external_exec_client(client_id);
    cache.borrow_mut().reset();
    let mut actor = DataActorCore::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache).unwrap();
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let real = InstrumentId::from("AUD/USD.SIM");
    let synthetic = InstrumentId::from("SYNTH.SYNTH");

    let ids = if invalid_first {
        vec![synthetic, real]
    } else {
        vec![real, synthetic]
    };

    let params: Params = serde_json::from_value(serde_json::json!({"route": 59})).unwrap();
    let depth = NonZeroUsize::new(5);
    let interval = NonZeroUsize::new(13).unwrap();

    let subscribe = |actor: &mut DataActorCore, ids: Vec<InstrumentId>| {
        let params = Some(params.clone());

        match family {
            "Quotes" => actor.subscribe_quotes(
                TypedHandler::from(|_: &QuoteTick| {}),
                ids,
                Some(client_id),
                params,
            ),
            "Instrument" => actor.subscribe_instrument(
                TypedHandler::from(|_: &InstrumentAny| {}),
                ids,
                Some(client_id),
                params,
            ),
            "BookDeltas" => actor.subscribe_book_deltas(
                TypedHandler::from(|_: &OrderBookDeltas| {}),
                ids,
                BookType::L2_MBP,
                depth,
                Some(client_id),
                true,
                params,
            ),
            "BookDepth" => actor.subscribe_book_depth(
                TypedHandler::from(|_: &OrderBookDepth| {}),
                ids,
                BookType::L2_MBP,
                depth,
                Some(client_id),
                true,
                params,
            ),
            "BookSnapshots" => actor.subscribe_book_at_interval(
                TypedHandler::from(|_: &OrderBook| {}),
                ids,
                BookType::L2_MBP,
                depth,
                interval,
                Some(client_id),
                params,
            ),
            "InstrumentStatus" => actor.subscribe_instrument_status(
                ShareableMessageHandler::from_typed(|_: &InstrumentStatus| {}),
                ids,
                Some(client_id),
                params,
            ),
            "InstrumentClose" => actor.subscribe_instrument_close(
                ShareableMessageHandler::from_typed(|_: &InstrumentClose| {}),
                ids,
                Some(client_id),
                params,
            ),
            "OptionGreeks" => actor.subscribe_option_greeks(
                TypedHandler::from(|_: &OptionGreeks| {}),
                ids,
                Some(client_id),
                params,
            ),
            _ => unreachable!(),
        }
    };

    let result = subscribe(&mut actor, ids.clone());
    if external {
        result.unwrap();
    } else {
        let expected = if family == "Quotes" {
            "quote identifier lists cannot mix client, synthetic, and spread routes"
        } else {
            "Cannot subscribe synthetic instruments for this data type"
        };

        assert_eq!(result.unwrap_err().to_string(), expected);
        actor.unsubscribe_all();
        assert!(saver.get_messages().is_empty());
        subscribe(&mut actor, vec![real]).unwrap();
    }

    actor.unsubscribe_all();
    let commands = saver.get_messages();

    let [
        DataCommand::Subscribe(acquired),
        DataCommand::Unsubscribe(released),
    ] = commands.as_slice()
    else {
        panic!("expected one acquisition and release: {commands:?}");
    };

    let mut expected_ids = if external { ids } else { vec![real] };
    let mut fields = serde_json::json!({
        "instrument_ids": expected_ids,
        "client_id": client_id, "venue": if external { None } else { Some(real.venue) },
        "command_id": acquired.command_id(), "ts_init": now, "correlation_id": null, "params": params,
    });

    if family.starts_with("Book") {
        fields["book_type"] = serde_json::json!(BookType::L2_MBP);
        fields["depth"] = serde_json::json!(depth);
    }

    match family {
        "BookDeltas" | "BookDepth" => fields["managed"] = serde_json::json!(true),
        "BookSnapshots" => fields["interval_ms"] = serde_json::json!(interval),
        _ => {}
    }

    assert_eq!(
        serde_json::to_value(acquired).unwrap(),
        serde_json::json!({family: fields})
    );
    fields["command_id"] = serde_json::json!(released.command_id());
    expected_ids.sort_unstable();
    fields["instrument_ids"] = serde_json::json!(expected_ids);
    if family.starts_with("Book") {
        fields["correlation_id"] = serde_json::json!(acquired.command_id());
    }

    fields.as_object_mut().unwrap().remove("book_type");
    fields.as_object_mut().unwrap().remove("depth");
    fields.as_object_mut().unwrap().remove("managed");
    assert_eq!(
        serde_json::to_value(released).unwrap(),
        serde_json::json!({family: fields})
    );
    assert_ne!(acquired.command_id(), released.command_id());
}

#[rstest]
fn test_actor_quote_lists_validate_cached_spread_routes(
    #[values(false, true)] cached: bool,
    #[values(false, true)] aggregate: bool,
    #[values(false, true)] external: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let spread = futures_spread_es();
    let spread_id = spread.id;
    let leg_id = InstrumentId::from("ESM4.GLBX");
    let client_id = ClientId::from("ROUTED");

    if cached {
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesSpread(spread))
            .unwrap();
    }

    if external {
        cache.borrow_mut().add_external_data_client(client_id);
    }

    let mut actor = DataActorCore::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache).unwrap();
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let params: Params =
        serde_json::from_value(serde_json::json!({"aggregate_spread_quotes": aggregate})).unwrap();
    let result = actor.subscribe_quotes(
        TypedHandler::from(|_: &QuoteTick| {}),
        [spread_id, leg_id],
        Some(client_id),
        Some(params.clone()),
    );

    if cached && aggregate && !external {
        assert_eq!(
            result.unwrap_err().to_string(),
            "quote identifier lists cannot mix client, synthetic, and spread routes"
        );
        actor.unsubscribe_all();
        assert!(saver.get_messages().is_empty());
        actor
            .subscribe_quotes(
                TypedHandler::from(|_: &QuoteTick| {}),
                leg_id,
                Some(client_id),
                Some(params.clone()),
            )
            .unwrap();
    } else {
        result.unwrap();
    }

    actor.unsubscribe_all();
    let commands = saver.get_messages();

    let [
        DataCommand::Subscribe(SubscribeCommand::Quotes(acquired)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(released)),
    ] = commands.as_slice()
    else {
        panic!("expected one quote acquisition and release: {commands:?}");
    };

    let mut expected_ids = if cached && aggregate && !external {
        vec![leg_id]
    } else {
        vec![spread_id, leg_id]
    };

    let mut fields = serde_json::json!({
        "instrument_ids": expected_ids, "client_id": client_id, "venue": leg_id.venue,
        "command_id": acquired.command_id, "ts_init": 0, "correlation_id": null, "params": params,
    });
    assert_eq!(serde_json::to_value(acquired).unwrap(), fields);
    fields["command_id"] = serde_json::json!(released.command_id);
    expected_ids.sort_unstable();
    fields["instrument_ids"] = serde_json::json!(expected_ids);
    assert_eq!(serde_json::to_value(released).unwrap(), fields);
}

#[rstest]
#[case::update_interval_float(
    "update_interval_seconds",
    serde_json::json!(5e8),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::update_interval_string(
    "update_interval_seconds",
    serde_json::json!("500"),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::update_interval_negative(
    "update_interval_seconds",
    serde_json::json!(-1),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::update_interval_boolean(
    "update_interval_seconds",
    serde_json::json!(true),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::quote_build_delay_float(
    "quote_build_delay",
    serde_json::json!(5e8),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
)]
#[case::quote_build_delay_string(
    "quote_build_delay",
    serde_json::json!("500"),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
)]
#[case::quote_build_delay_negative(
    "quote_build_delay",
    serde_json::json!(-1),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
)]
#[case::quote_build_delay_boolean(
    "quote_build_delay",
    serde_json::json!(true),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
)]
#[case::disable_vega_float(
    "disable_vega_pricing",
    serde_json::json!(1.0),
    "`disable_vega_pricing` parameter must be a boolean"
)]
#[case::disable_vega_string(
    "disable_vega_pricing",
    serde_json::json!("true"),
    "`disable_vega_pricing` parameter must be a boolean"
)]
#[case::disable_vega_negative(
    "disable_vega_pricing",
    serde_json::json!(-1),
    "`disable_vega_pricing` parameter must be a boolean"
)]
#[case::disable_vega_integer(
    "disable_vega_pricing",
    serde_json::json!(1),
    "`disable_vega_pricing` parameter must be a boolean"
)]
#[case::vega_timeout_float(
    "vega_pricing_timeout_seconds",
    serde_json::json!(5e8),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::vega_timeout_string(
    "vega_pricing_timeout_seconds",
    serde_json::json!("500"),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::vega_timeout_negative(
    "vega_pricing_timeout_seconds",
    serde_json::json!(-1),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::vega_timeout_boolean(
    "vega_pricing_timeout_seconds",
    serde_json::json!(true),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
#[case::max_quote_age_float(
    "max_quote_age_ns",
    serde_json::json!(5e8),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
)]
#[case::max_quote_age_string(
    "max_quote_age_ns",
    serde_json::json!("500"),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
)]
#[case::max_quote_age_negative(
    "max_quote_age_ns",
    serde_json::json!(-1),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
)]
#[case::max_quote_age_boolean(
    "max_quote_age_ns",
    serde_json::json!(true),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
)]
#[case::aggregate_string(
    "aggregate_spread_quotes",
    serde_json::json!("true"),
    "`aggregate_spread_quotes` parameter must be a boolean"
)]
#[case::aggregate_integer(
    "aggregate_spread_quotes",
    serde_json::json!(1),
    "`aggregate_spread_quotes` parameter must be a boolean"
)]
#[case::update_interval_too_large(
    "update_interval_seconds",
    serde_json::json!(u64::MAX),
    "`update_interval_seconds` parameter must not exceed i64::MAX nanoseconds"
)]
#[case::quote_build_delay_too_large(
    "quote_build_delay",
    serde_json::json!(u64::MAX),
    "`quote_build_delay` parameter must not exceed i64::MAX nanoseconds"
)]
#[case::vega_timeout_too_large(
    "vega_pricing_timeout_seconds",
    serde_json::json!(u64::MAX),
    "`vega_pricing_timeout_seconds` parameter must not exceed i64::MAX nanoseconds"
)]
fn test_actor_rejects_invalid_spread_quote_param_before_retaining_subscription(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[case] key: &str,
    #[case] value: serde_json::Value,
    #[case] expected_error: &str,
    #[values((false, false), (true, false), (true, true))] subscription: (bool, bool),
) {
    let (bars, continuous) = subscription;
    let spread = futures_spread_es();
    let spread_id = spread.id;
    let bar_type = if continuous {
        BarType::from("ES.GLBX-1-MINUTE-BID-INTERNAL")
    } else {
        BarType::from(format!("{spread_id}-1-MINUTE-BID-INTERNAL").as_str())
    };
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::FuturesSpread(spread))
        .unwrap();
    let mut actor = DataActorCore::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache).unwrap();
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let mut fields = serde_json::json!({
        "aggregate_spread_quotes": true,
        "max_quote_age_ns": 500,
    });

    if continuous {
        fields["continuous_future_transitions"] = serde_json::json!([]);
    }
    let valid_params: Params = serde_json::from_value(fields.clone()).unwrap();
    fields[key] = value;
    let invalid_params: Params = serde_json::from_value(fields).unwrap();
    let subscribe = |actor: &mut DataActorCore, params: Params| {
        if bars {
            actor.subscribe_bars(
                TypedHandler::from(|_: &Bar| {}),
                bar_type,
                None,
                Some(params),
            )
        } else {
            actor.subscribe_quotes(
                TypedHandler::from(|_: &QuoteTick| {}),
                spread_id,
                None,
                Some(params),
            )
        }
    };
    let handler_count = || {
        if bars {
            msgbus::exact_subscriber_count_bars(get_bars_topic(bar_type.standard()))
        } else {
            msgbus::exact_subscriber_count_quotes(get_quotes_topic(spread_id))
        }
    };

    let error = subscribe(&mut actor, invalid_params).unwrap_err();
    let handlers_after_rejection = handler_count();
    actor.unsubscribe_all();
    let commands_after_rejection = saver.get_messages().len();
    subscribe(&mut actor, valid_params.clone()).unwrap();

    assert_eq!(error.to_string(), expected_error);
    assert_eq!(handlers_after_rejection, 0);
    assert_eq!(commands_after_rejection, 0);
    assert_eq!(handler_count(), 1);
    let commands = saver.get_messages();
    match commands.as_slice() {
        [DataCommand::Subscribe(SubscribeCommand::Bars(acquired))] if bars => {
            assert_eq!(acquired.bar_types, [bar_type]);
            assert_eq!(acquired.params, Some(valid_params));
        }
        [DataCommand::Subscribe(SubscribeCommand::Quotes(acquired))] if !bars => {
            assert_eq!(acquired.instrument_ids, [spread_id]);
            assert_eq!(acquired.params, Some(valid_params));
        }
        _ => panic!("expected one acquisition: {commands:?}"),
    }
}

#[rstest]
fn test_actor_external_client_does_not_check_spread_quote_params(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let spread = futures_spread_es();
    let spread_id = spread.id;
    let bar_type = BarType::from(format!("{spread_id}-1-MINUTE-BID-INTERNAL").as_str());
    let client_id = ClientId::from("ROUTED");
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::FuturesSpread(spread))
        .unwrap();
    cache.borrow_mut().add_external_data_client(client_id);
    let mut actor = DataActorCore::new(DataActorConfig::default());
    actor.register(trader_id, clock, cache).unwrap();
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let params: Params = serde_json::from_value(serde_json::json!({
        "aggregate_spread_quotes": "true",
        "update_interval_seconds": 1.0,
    }))
    .unwrap();

    actor
        .subscribe_quotes(
            TypedHandler::from(|_: &QuoteTick| {}),
            spread_id,
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();
    actor
        .subscribe_bars(
            TypedHandler::from(|_: &Bar| {}),
            bar_type,
            Some(client_id),
            Some(params.clone()),
        )
        .unwrap();

    let commands = saver.get_messages();
    let [
        DataCommand::Subscribe(SubscribeCommand::Quotes(quotes)),
        DataCommand::Subscribe(SubscribeCommand::Bars(bars)),
    ] = commands.as_slice()
    else {
        panic!("expected quote and bar acquisitions: {commands:?}");
    };
    assert_eq!(quotes.params, Some(params.clone()));
    assert_eq!(bars.params, Some(params));
}

#[rstest]
#[should_panic(expected = "invalid quote subscription identifier list or parameters")]
fn test_subscribe_quotes_panic_covers_parameters(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let params: Params =
        serde_json::from_value(serde_json::json!({"aggregate_spread_quotes": "true"})).unwrap();

    actor.subscribe_quotes(InstrumentId::from("ESM4.GLBX"), None, Some(params));
}

#[rstest]
#[should_panic(expected = "invalid bar subscription type list or parameters")]
fn test_subscribe_bars_panic_covers_parameters(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let params: Params =
        serde_json::from_value(serde_json::json!({"aggregate_spread_quotes": "true"})).unwrap();

    actor.subscribe_bars(
        BarType::from("ESM4.GLBX-1-MINUTE-BID-INTERNAL"),
        None,
        Some(params),
    );
}

#[rstest]
fn test_request_envelopes_preserve_handler_and_allow_completion_chaining(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let id = InstrumentId::from("AUD/USD.SIM");
    actor.request_after_completion = Some(id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let root = actor
        .request_quotes(id, None, None, None, None, None)
        .unwrap();
    let group = actor.request_group(vec![root], None).unwrap();
    drop(actor);
    let quote = QuoteTick::default();
    let child = UUID4::new();

    let payload = QuotesResponse::new(
        root,
        ClientId::new("SOURCE"),
        id,
        vec![quote],
        None,
        None,
        UnixNanos::from(47),
        None,
    );

    msgbus::send_response_envelope(&crate::messages::data::DataResponseEnvelope::new(
        DataResponse::Quotes(payload),
        false,
        Some(child),
    ));
    let terminal = crate::messages::data::DataResponseEnvelope::terminal(
        root,
        Some("second source failed".to_owned()),
    );
    msgbus::send_response_envelope(&terminal);
    msgbus::send_response_envelope(&terminal);
    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let commands = saver.get_messages();

    let [
        DataCommand::Request(RequestCommand::Quotes(first)),
        DataCommand::Request(RequestCommand::Trades(next)),
    ] = commands.as_slice()
    else {
        panic!("expected quotes followed by trades");
    };

    assert_eq!(first.request_id, root);
    assert_eq!(next.instrument_ids, vec![id]);
    assert_eq!(actor.chained_request, Some(next.request_id));
    assert_eq!(actor.received_quotes, vec![quote]);
    assert_eq!(
        actor.responses,
        vec![
            (root, false, None, 1, true),
            (
                root,
                true,
                Some("second source failed".to_owned()),
                1,
                false
            ),
            (
                group,
                true,
                Some(format!("Request {root}: second source failed")),
                1,
                false
            )
        ]
    );
    assert!(actor.core.is_pending_request(&next.request_id));
    assert!(!actor.core.is_pending_request(&root));
    assert!(!actor.core.is_pending_request(&group));
    assert!(
        get_message_bus()
            .borrow()
            .get_response_handler(&root)
            .is_none()
    );
}

#[rstest]
#[case::child_hook(false)]
#[case::group_hook(true)]
fn test_request_group_preserves_payload_and_terminal_order(
    #[case] group_hook: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let child = actor
        .request_quotes(instrument_id, None, None, None, None, None)
        .unwrap();
    let first = actor.request_group(vec![child], None).unwrap();
    let second = actor.request_group(vec![child], None).unwrap();
    actor.response_action = Some((
        if group_hook { first } else { child },
        ResponseAction::Group,
    ));
    drop(actor);
    let quote = QuoteTick::default();

    let payload = QuotesResponse::new(
        child,
        ClientId::new("SOURCE"),
        instrument_id,
        vec![quote],
        None,
        None,
        UnixNanos::from(47),
        None,
    );

    let intermediate =
        DataResponseEnvelope::new(DataResponse::Quotes(payload), false, Some(UUID4::new()));
    msgbus::send_response_envelope(&intermediate);
    let terminal = DataResponseEnvelope::terminal(child, None);
    msgbus::send_response_envelope(&terminal);
    msgbus::send_response_envelope(&terminal);
    msgbus::send_response_envelope(&intermediate);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let nested = actor.grouped_request.unwrap();
    let late = UUID4::new();
    assert_eq!(actor.request_group(vec![child], Some(late)).unwrap(), late);
    assert_eq!(
        actor
            .request_group(vec![child], Some(late))
            .unwrap_err()
            .to_string(),
        format!("Request ID already registered: {late}"),
    );
    assert_eq!(actor.received_quotes, vec![quote]);
    assert_eq!(
        actor.responses,
        vec![
            (child, false, None, 1, true),
            (child, true, None, 1, false),
            (first, true, None, 1, false),
            (second, true, None, 1, false),
            (nested, true, None, 1, false),
            (late, true, None, 1, false),
        ]
    );
}

#[rstest]
fn test_request_group_cleanup_preserves_unrelated_bus_handler(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let child = actor
        .request_quotes(
            InstrumentId::from("AUD/USD.SIM"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let foreign = UUID4::new();
    let received = Rc::new(RefCell::new(Vec::new()));
    let target = Rc::clone(&received);
    let handler = TypedHandler::from(move |response: &DataResponseEnvelope| {
        target.borrow_mut().push(*response.correlation_id());
    });

    msgbus::register_response_handler(&foreign, handler);
    assert_eq!(
        actor.request_group(vec![child], Some(foreign)).unwrap(),
        foreign
    );
    actor.reset().unwrap();
    drop(actor);
    let terminal = DataResponseEnvelope::terminal(foreign, None);
    msgbus::send_response_envelope(&terminal);
    assert_eq!(*received.borrow(), vec![foreign]);
    assert!(
        get_message_bus()
            .borrow()
            .get_response_handler(&child)
            .is_none()
    );
}

#[rstest]
#[case::payload(0)]
#[case::child(1)]
#[case::group(2)]
#[case::hook_error(3)]
fn test_request_group_cleanup_during_delivery(
    #[case] phase: u8,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let child = actor
        .request_quotes(instrument_id, None, None, None, None, None)
        .unwrap();
    let first = actor.request_group(vec![child], None).unwrap();
    let second = actor.request_group(vec![child], None).unwrap();
    match phase {
        0 => actor.reset_after_quotes = true,
        1 => actor.response_action = Some((child, ResponseAction::Reset)),
        2 => actor.response_action = Some((first, ResponseAction::Reset)),
        3 => actor.response_action = Some((child, ResponseAction::Fail)),
        _ => unreachable!(),
    }

    drop(actor);
    let quote = QuoteTick::default();

    let payload = QuotesResponse::new(
        child,
        ClientId::new("SOURCE"),
        instrument_id,
        vec![quote],
        None,
        None,
        UnixNanos::from(47),
        None,
    );

    let response = DataResponseEnvelope::new(DataResponse::Quotes(payload), true, None);
    msgbus::send_response_envelope(&response);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);

    let expected: &[UUID4] = match phase {
        0 => &[],
        1 => &[child],
        2 => &[child, first],
        3 => &[child, first, second],
        _ => unreachable!(),
    };

    assert_eq!(
        actor.responses,
        expected
            .iter()
            .map(|id| (*id, true, None, 1, false))
            .collect::<Vec<_>>()
    );
    assert!(!actor.core.is_pending_request(&child));
    assert!(!actor.core.is_pending_request(&first));
    assert!(!actor.core.is_pending_request(&second));

    if phase != 3 {
        assert_eq!(
            actor
                .request_group(vec![child], None)
                .unwrap_err()
                .to_string(),
            format!("Unknown request ID: {child}")
        );
    }
}

#[rstest]
fn test_request_group_chains_through_sync_command_queue(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        TypedIntoHandler::from(|command: DataCommand| get_data_cmd_sender().execute(command)),
    );
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_execute(),
        TypedIntoHandler::from(|command: DataCommand| {
            let DataCommand::Request(request) = command else {
                panic!("expected historical request")
            };

            let terminal = DataResponseEnvelope::terminal(*request.request_id(), None);
            msgbus::send_response_envelope(&terminal);
        }),
    );

    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    actor.request_after_completion = Some(instrument_id);
    let child = actor
        .request_quotes(instrument_id, None, None, None, None, None)
        .unwrap();
    let group = actor.request_group(vec![child], None).unwrap();
    assert!(actor.responses.is_empty());
    drop(actor);
    drain_data_cmd_queue();
    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let chained = actor.chained_request.unwrap();
    assert_eq!(
        actor.responses,
        vec![(child, true, None, 0, false), (group, true, None, 0, false)]
    );
    assert!(actor.core.is_pending_request(&chained));
    drop(actor);
    drain_data_cmd_queue();
    let actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    assert_eq!(
        actor.responses,
        vec![
            (child, true, None, 0, false),
            (group, true, None, 0, false),
            (chained, true, None, 0, false)
        ]
    );
    assert!(!actor.core.is_pending_request(&chained));
    assert!(data_cmd_queue_is_empty());
}

#[rstest]
#[case::reset("reset", false)]
#[case::dispose("dispose", false)]
#[case::stop("stop", true)]
#[case::fault("fault", false)]
fn test_request_handler_lifecycle(
    #[case] operation: &str,
    #[case] retained: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    if matches!(operation, "stop" | "fault") {
        actor.start().unwrap();
    }

    let request = actor
        .request_instrument(InstrumentId::from("AUD/USD.SIM"), None, None, None, None)
        .unwrap();

    match operation {
        "reset" => actor.reset().unwrap(),
        "dispose" => actor.dispose().unwrap(),
        "stop" => actor.stop().unwrap(),
        "fault" => actor.fault().unwrap(),
        _ => unreachable!(),
    }

    assert_eq!(actor.core.is_pending_request(&request), retained);
    assert_eq!(
        get_message_bus()
            .borrow()
            .get_response_handler(&request)
            .is_some(),
        retained
    );
    assert!(actor.responses.is_empty());
}

#[rstest]
#[case::reset("reset", "reset failed", true)]
#[case::dispose("dispose", "dispose failed", true)]
#[case::fault("fault", "fault failed", false)]
fn test_failed_retirement_request_cleanup(
    #[case] operation: &str,
    #[case] expected_error: &str,
    #[case] retained: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();

    let mut actor = FailingRetirementActor {
        core: DataActorCore::new(DataActorConfig::default()),
    };

    actor.register(trader_id, clock, cache).unwrap();
    let actor_id = actor.actor_id().inner();
    crate::component::register_component_actor(actor);
    let mut actor = get_actor_unchecked::<FailingRetirementActor>(&actor_id);
    if operation == "fault" {
        actor.start().unwrap();
    }

    let request = actor
        .request_instrument(InstrumentId::from("AUD/USD.SIM"), None, None, None, None)
        .unwrap();

    let error = match operation {
        "reset" => actor.reset().unwrap_err(),
        "dispose" => actor.dispose().unwrap_err(),
        "fault" => actor.fault().unwrap_err(),
        _ => unreachable!(),
    };

    assert_eq!(error.to_string(), expected_error);
    assert_eq!(actor.core.is_pending_request(&request), retained);
    assert_eq!(
        get_message_bus()
            .borrow()
            .get_response_handler(&request)
            .is_some(),
        retained
    );
    drop(actor);

    crate::component::release_component_subscriptions(&actor_id).unwrap();

    let actor = get_actor_unchecked::<FailingRetirementActor>(&actor_id);
    assert!(!actor.core.is_pending_request(&request));
    assert!(
        get_message_bus()
            .borrow()
            .get_response_handler(&request)
            .is_none()
    );
    drop(actor);
    crate::component::deregister_component(&actor_id);
    crate::actor::registry::deregister_actor(&actor_id);
}

#[rstest]
fn test_option_chain_zero_interval_has_no_side_effects(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    trader_id: TraderId,
    #[values(false, true)] subscribed: bool,
) {
    let actor_id = register_data_actor(clock, cache, trader_id);
    let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id);
    let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    let series_id = OptionSeriesId::new_derived(
        Venue::from("DERIBIT"),
        Ustr::from("BTC"),
        Ustr::from("USD"),
        UnixNanos::from(37),
    );
    let client_id = ClientId::from("RETAINED-CHAIN-CLIENT");
    let params = Params::new([("owner".to_string(), serde_json::json!(37))].into());

    if subscribed {
        actor
            .subscribe_option_chain(
                series_id,
                StrikeRange::AtmRelative {
                    strikes_above: 2,
                    strikes_below: 3,
                },
                Some(750),
                Some(client_id),
                OptionChainLegSource::Quotes,
                None,
                Some(params.clone()),
            )
            .unwrap();

        saver.clear();
    }

    let error = actor
        .subscribe_option_chain(
            series_id,
            StrikeRange::Fixed(vec![]),
            Some(0),
            None,
            OptionChainLegSource::Quotes,
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid u64 for 'snapshot_interval_ms' not positive, was 0"
    );
    assert_eq!(
        get_message_bus().borrow().option_chain_owners.len(),
        usize::from(subscribed)
    );
    assert!(saver.get_messages().is_empty());

    if subscribed {
        actor.unsubscribe_option_chain(series_id, Some(ClientId::from("FALLBACK-CLIENT")));

        let commands = saver.get_messages();

        let [DataCommand::Unsubscribe(UnsubscribeCommand::OptionChain(command))] =
            commands.as_slice()
        else {
            panic!("expected the retained chain unsubscribe, was {commands:?}");
        };

        assert_eq!(command.series_id, series_id);
        assert_eq!(command.client_id, Some(client_id));
        assert_eq!(command.venue, Some(series_id.venue));
        assert_eq!(command.params, Some(params));
        assert_eq!(get_message_bus().borrow().option_chain_owners.len(), 0);
    }
}

const WARMUP_MINUTE_NS: u64 = 60_000_000_000;

/// A callback a warming actor receives, with the minute of each bar's `ts_event`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Warmup {
    Indicator(u64),
    Live(u64),
    History(Vec<u64>),
    Response(bool, Option<String>),
    Running(bool),
    OnBarEnd(u64),
}

type WarmupLog = Rc<RefCell<Vec<Warmup>>>;

fn warmup_minute(ts: UnixNanos) -> u64 {
    ts.as_u64() / WARMUP_MINUTE_NS
}

#[derive(Debug)]
struct BarWarmupActor {
    core: DataActorCore,
    log: WarmupLog,
    unsubscribe_on_response: Option<BarType>,
    respond_on_completion: Option<UUID4>,
    publish_on_history: Option<(BarType, u64)>,
    // Publishes the second minute's bar of the same bar type from `on_bar` for the first minute
    republish: Option<(u64, u64)>,
    // Records `is_running` after each response
    record_running: bool,
    // Requests a group of this request from `on_bar`, then records the end of `on_bar`
    group_on_bar: Option<UUID4>,
    // Unsubscribes this bar type from `on_bar`, before any group it requests
    unsubscribe_on_bar: Option<BarType>,
    // Releases subscriptions from `on_bar`, then completes a new warmup that held this minute's bar
    rewarm_on_bar: Option<u64>,
}

nautilus_actor!(BarWarmupActor);

impl DataActor for BarWarmupActor {
    fn on_bar(&mut self, bar: &Bar) -> anyhow::Result<()> {
        self.log
            .borrow_mut()
            .push(Warmup::Live(warmup_minute(bar.ts_event)));

        if let Some((after, minute)) = self.republish
            && warmup_minute(bar.ts_event) == after
        {
            publish_warmup_bar(bar.bar_type, minute);
        }

        if let Some(bar_type) = self.unsubscribe_on_bar.take() {
            self.unsubscribe_bars(bar_type, None, None);
        }

        if let Some(request_id) = self.group_on_bar.take() {
            self.request_group(vec![request_id], None)?;
            self.log
                .borrow_mut()
                .push(Warmup::OnBarEnd(warmup_minute(bar.ts_event)));
        }

        if let Some(minute) = self.rewarm_on_bar.take() {
            self.release_subscriptions();
            self.subscribe_bars(bar.bar_type, None, None);
            let params = update_subscriptions_params(true);
            let request_id =
                self.request_bars(bar.bar_type, None, None, None, None, Some(params))?;
            publish_warmup_bar(bar.bar_type, minute);
            let envelope = DataResponseEnvelope::terminal(request_id, None);
            self.handle_response(&envelope);
        }
        Ok(())
    }

    fn on_historical_bars(&mut self, bars: &[Bar]) -> anyhow::Result<()> {
        let minutes = bars.iter().map(|bar| warmup_minute(bar.ts_event)).collect();
        self.log.borrow_mut().push(Warmup::History(minutes));

        if let Some((bar_type, minute)) = self.publish_on_history.take() {
            publish_warmup_bar(bar_type, minute);
            publish_warmup_bar(bar_type, minute + 1);
        }
        Ok(())
    }

    fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
        self.log.borrow_mut().push(Warmup::Response(
            response.completed(),
            response.failure_reason().map(str::to_owned),
        ));

        if self.record_running {
            self.log
                .borrow_mut()
                .push(Warmup::Running(self.is_running()));
        }

        let unsubscribe = self.unsubscribe_on_response.take();
        if let Some(request_id) = self.respond_on_completion.take() {
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));
        }

        if let Some(bar_type) = unsubscribe {
            self.unsubscribe_bars(bar_type, None, None);
        }
        Ok(())
    }
}

#[derive(Debug)]
struct BarWarmupIndicator {
    log: WarmupLog,
}

impl ActorIndicator for BarWarmupIndicator {
    fn key(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn initialized(&self) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn handle_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn handle_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn handle_bar(&self, bar: &Bar) -> anyhow::Result<()> {
        self.log
            .borrow_mut()
            .push(Warmup::Indicator(warmup_minute(bar.ts_event)));
        Ok(())
    }
}

// Fails the first update with the bar of `minute`, and logs nothing
#[derive(Debug)]
struct FailOnceIndicator {
    minute: u64,
    failed: Cell<bool>,
}

impl ActorIndicator for FailOnceIndicator {
    fn key(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn initialized(&self) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn handle_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn handle_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn handle_bar(&self, bar: &Bar) -> anyhow::Result<()> {
        if warmup_minute(bar.ts_event) == self.minute && !self.failed.replace(true) {
            anyhow::bail!("indicator failed");
        }
        Ok(())
    }
}

fn warmup_time_bar_type() -> BarType {
    BarType::from_str("AUD/USD.SIM-1-MINUTE-LAST-INTERNAL").unwrap()
}

fn warmup_other_bar_type() -> BarType {
    BarType::from_str("GBP/USD.SIM-1-MINUTE-LAST-INTERNAL").unwrap()
}

fn warmup_composite_bar_type() -> BarType {
    BarType::from_str("AUD/USD.SIM-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL").unwrap()
}

fn warmup_tick_bar_type() -> BarType {
    BarType::from_str("AUD/USD.SIM-100-TICK-LAST-INTERNAL").unwrap()
}

// A live bar is stamped after its close, so `ts_init` trails `ts_event`
fn warmup_bar(bar_type: BarType, minute: u64) -> Bar {
    Bar {
        bar_type,
        ts_event: UnixNanos::from(minute * WARMUP_MINUTE_NS),
        ts_init: UnixNanos::from(minute * WARMUP_MINUTE_NS + 1_000),
        ..Bar::default()
    }
}

fn warmup_bars_response(request_id: UUID4, bar_type: BarType, minutes: &[u64]) -> DataResponse {
    let bars: Vec<_> = minutes
        .iter()
        .map(|minute| warmup_bar(bar_type, *minute))
        .collect();
    DataResponse::Bars(BarsResponse::new(
        request_id,
        ClientId::new("HISTORY"),
        bar_type,
        bars,
        None,
        None,
        UnixNanos::default(),
        None,
    ))
}

fn update_subscriptions_params(update_subscriptions: bool) -> Params {
    let entry = (
        "update_subscriptions".to_string(),
        serde_json::json!(update_subscriptions),
    );
    Params::new([entry].into())
}

/// Registers and starts an actor whose registered indicator and handlers write to one log.
fn start_bar_warmup_actor(bar_types: &[BarType]) -> (Ustr, WarmupLog) {
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();
    let log = WarmupLog::default();

    let mut actor = BarWarmupActor {
        core: DataActorCore::new(DataActorConfig::default()),
        log: log.clone(),
        unsubscribe_on_response: None,
        respond_on_completion: None,
        publish_on_history: None,
        republish: None,
        record_running: false,
        group_on_bar: None,
        unsubscribe_on_bar: None,
        rewarm_on_bar: None,
    };
    actor.register(trader_id(), clock(), cache()).unwrap();
    let indicator = Rc::new(BarWarmupIndicator { log: log.clone() });

    for bar_type in bar_types {
        actor
            .core_mut()
            .register_indicator_for_bars(bar_type.standard(), indicator.clone());
        actor.subscribe_bars(*bar_type, None, None);
    }

    actor.start().unwrap();
    let actor_id = actor.actor_id().inner();
    register_actor(actor);
    (actor_id, log)
}

fn request_warmup_bars(actor_id: &Ustr, bar_type: BarType, update_subscriptions: bool) -> UUID4 {
    let mut actor = get_actor_unchecked::<BarWarmupActor>(actor_id);
    let params = update_subscriptions_params(update_subscriptions);
    actor
        .request_bars(bar_type, None, None, None, None, Some(params))
        .unwrap()
}

fn publish_warmup_bar(bar_type: BarType, minute: u64) {
    msgbus::publish_bar(get_bars_topic(bar_type), &warmup_bar(bar_type, minute));
}

fn history(minutes: &[u64]) -> Vec<Warmup> {
    let mut expected: Vec<_> = minutes.iter().map(|m| Warmup::Indicator(*m)).collect();
    expected.push(Warmup::History(minutes.to_vec()));
    expected
}

fn live(minute: u64) -> Vec<Warmup> {
    vec![Warmup::Indicator(minute), Warmup::Live(minute)]
}

fn completed(failure: Option<&str>) -> Vec<Warmup> {
    vec![Warmup::Response(true, failure.map(str::to_owned))]
}

#[rstest]
#[case::live_bar_waits_for_history(
    true,
    warmup_time_bar_type(),
    warmup_time_bar_type(),
    &[1, 2, 3],
    &[4],
    [history(&[1, 2, 3]), completed(None), live(4)].concat()
)]
#[case::live_copy_of_history_is_read_once(
    true,
    warmup_time_bar_type(),
    warmup_time_bar_type(),
    &[1, 2, 3],
    &[3],
    [history(&[1, 2, 3]), completed(None)].concat()
)]
#[case::second_live_copy_of_one_history_bar_is_delivered(
    true,
    warmup_time_bar_type(),
    warmup_time_bar_type(),
    &[1, 2, 3],
    &[3, 3],
    [history(&[1, 2, 3]), completed(None), live(3)].concat()
)]
#[case::each_history_copy_absorbs_one_live_copy(
    true,
    warmup_time_bar_type(),
    warmup_time_bar_type(),
    &[1, 2, 3, 3],
    &[3, 3],
    [history(&[1, 2, 3, 3]), completed(None)].concat()
)]
#[case::request_without_parameter_delivers_live_bars_on_arrival(
    false,
    warmup_time_bar_type(),
    warmup_time_bar_type(),
    &[1, 2, 3],
    &[4],
    [live(4), history(&[1, 2, 3]), completed(None)].concat()
)]
#[case::bar_type_not_requested_passes(
    true,
    warmup_time_bar_type(),
    warmup_other_bar_type(),
    &[1, 2, 3],
    &[4],
    [live(4), history(&[1, 2, 3]), completed(None)].concat()
)]
#[case::non_time_bar_type_passes(
    true,
    warmup_tick_bar_type(),
    warmup_tick_bar_type(),
    &[1, 2, 3],
    &[4],
    [live(4), history(&[1, 2, 3]), completed(None)].concat()
)]
fn test_update_subscriptions_bar_request_orders_live_bars_after_history(
    #[case] update_subscriptions: bool,
    #[case] requested: BarType,
    #[case] live_bar_type: BarType,
    #[case] history_minutes: &[u64],
    #[case] live_minutes: &[u64],
    #[case] expected: Vec<Warmup>,
) {
    let (actor_id, log) = start_bar_warmup_actor(&[requested, live_bar_type]);
    let request_id = request_warmup_bars(&actor_id, requested, update_subscriptions);

    for minute in live_minutes {
        publish_warmup_bar(live_bar_type, *minute);
    }
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, requested, history_minutes),
    );

    assert_eq!(*log.borrow(), expected);
}

#[rstest]
#[case::with_history(
    true,
    [history(&[1, 2, 3]), completed(Some("venue unavailable")), live(4)].concat()
)]
#[case::without_history(
    false,
    [completed(Some("venue unavailable")), live(4)].concat()
)]
fn test_update_subscriptions_bar_request_failure_runs_before_held_bars(
    #[case] with_history: bool,
    #[case] expected: Vec<Warmup>,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let reason = "venue unavailable".to_string();
    let envelope = if with_history {
        let response = warmup_bars_response(request_id, bar_type, &[1, 2, 3]);
        DataResponseEnvelope::new(response, true, None).with_failure(reason)
    } else {
        DataResponseEnvelope::terminal(request_id, Some(reason))
    };

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&envelope);

    assert_eq!(*log.borrow(), expected);
}

// The documented hold limit for one bar type
const WARMUP_HOLD_LIMIT: u64 = 10_000;

fn fill_warmup_hold(bar_type: BarType) {
    for minute in 1..=WARMUP_HOLD_LIMIT {
        publish_warmup_bar(bar_type, minute);
    }
}

#[rstest]
fn test_update_subscriptions_bar_hold_limit_fails_request_before_releasing(
    #[values(false, true)] queued: bool,
    #[values(1, 2)] requests: usize,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_ids: Vec<_> = (0..requests)
        .map(|_| request_warmup_bars(&actor_id, bar_type, true))
        .collect();
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    for minute in 1..WARMUP_HOLD_LIMIT {
        publish_warmup_bar(bar_type, minute);
    }
    let before_limit = log.borrow().len();
    publish_warmup_bar(bar_type, WARMUP_HOLD_LIMIT);
    publish_warmup_bar(bar_type, WARMUP_HOLD_LIMIT + 1);
    assert_eq!(
        super::drain_callbacks(4 * WARMUP_HOLD_LIMIT as usize),
        Ok(false)
    );
    drop(queued_delivery);
    publish_warmup_bar(bar_type, WARMUP_HOLD_LIMIT + 2);

    let log = log.borrow();
    assert_eq!(before_limit, 0);
    assert!(
        log[..requests]
            .iter()
            .all(|entry| matches!(entry, Warmup::Response(true, Some(_))))
    );
    // Under queued delivery the bar after the limit arrives while the failure waits to run
    let dropped = queued.then_some(WARMUP_HOLD_LIMIT + 1);
    let delivered: Vec<_> = (1..=WARMUP_HOLD_LIMIT + 2)
        .filter(|minute| Some(*minute) != dropped)
        .flat_map(live)
        .collect();
    assert_eq!(log[requests..], delivered);
    let actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    assert!(
        request_ids
            .iter()
            .all(|request_id| !actor.core.is_pending_request(request_id))
    );
}

#[rstest]
fn test_update_subscriptions_bar_request_joining_full_hold_fails() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    request_warmup_bars(&actor_id, bar_type, true);
    let queued_delivery = super::QueuedCallbackScope::enter();

    fill_warmup_hold(bar_type);
    let late = request_warmup_bars(&actor_id, bar_type, true);
    assert_eq!(
        super::drain_callbacks(4 * WARMUP_HOLD_LIMIT as usize),
        Ok(false)
    );
    drop(queued_delivery);
    publish_warmup_bar(bar_type, WARMUP_HOLD_LIMIT + 1);

    let log = log.borrow();
    assert!(
        log[..2]
            .iter()
            .all(|entry| matches!(entry, Warmup::Response(true, Some(_))))
    );
    let delivered: Vec<_> = (1..=WARMUP_HOLD_LIMIT + 1).flat_map(live).collect();
    assert_eq!(log[2..], delivered);
    let actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    assert!(!actor.core.is_pending_request(&late));
}

#[rstest]
fn test_update_subscriptions_bar_history_after_hold_limit_is_ignored() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    fill_warmup_hold(bar_type);
    let after_limit = log.borrow().clone();

    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[0]),
    );

    assert_eq!(log.borrow()[after_limit.len()..], []);
}

#[rstest]
fn test_update_subscriptions_bar_request_holds_across_partial_responses() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let partial = |minutes: &[u64]| {
        let response = warmup_bars_response(request_id, bar_type, minutes);
        DataResponseEnvelope::new(response, false, None)
    };

    msgbus::send_response_envelope(&partial(&[1]));
    publish_warmup_bar(bar_type, 1);
    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&partial(&[2]));
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));

    let in_progress = vec![Warmup::Response(false, None)];
    let expected = [
        history(&[1]),
        in_progress.clone(),
        history(&[2]),
        in_progress,
        completed(None),
        live(4),
    ]
    .concat();
    assert_eq!(*log.borrow(), expected);
}

#[rstest]
#[case::reset("reset", live(5))]
#[case::fault("fault", vec![])]
fn test_update_subscriptions_bar_release_subscriptions_drops_held_bars(
    #[case] operation: &str,
    #[case] expected: Vec<Warmup>,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);

    publish_warmup_bar(bar_type, 4);
    let mut actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);

    match operation {
        "reset" => {
            actor.stop().unwrap();
            actor.reset().unwrap();
            actor.start().unwrap();
            actor.subscribe_bars(bar_type, None, None);
        }
        "fault" => actor.fault().unwrap(),
        _ => unreachable!(),
    }
    drop(actor);
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[1]),
    );
    publish_warmup_bar(bar_type, 5);

    assert_eq!(*log.borrow(), expected);
}

#[rstest]
fn test_update_subscriptions_bar_unsubscribe_drops_held_bars(
    #[values(false, true)] from_response_hook: bool,
    #[values(warmup_time_bar_type(), warmup_composite_bar_type())] subscribed: BarType,
) {
    let bar_type = subscribed.standard();
    let (actor_id, log) = start_bar_warmup_actor(&[subscribed]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);

    publish_warmup_bar(bar_type, 4);
    let mut actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    if from_response_hook {
        actor.unsubscribe_on_response = Some(subscribed);
    } else {
        actor.unsubscribe_bars(subscribed, None, None);
    }
    drop(actor);
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[1]),
    );

    assert_eq!(*log.borrow(), [history(&[1]), completed(None)].concat());
}

#[rstest]
fn test_update_subscriptions_bar_requests_for_one_bar_type_share_a_hold() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let first = request_warmup_bars(&actor_id, bar_type, true);
    let second = request_warmup_bars(&actor_id, bar_type, true);

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response(&first, &warmup_bars_response(first, bar_type, &[1]));
    let after_first = log.borrow().clone();
    msgbus::send_response(&second, &warmup_bars_response(second, bar_type, &[2]));

    assert_eq!(after_first, [history(&[1]), completed(None)].concat());
    assert_eq!(
        *log.borrow(),
        [
            history(&[1]),
            completed(None),
            history(&[2]),
            completed(None),
            live(4)
        ]
        .concat()
    );
}

#[rstest]
#[case::synchronous(false, false)]
#[case::queued(true, false)]
#[case::queued_response_before_transition(true, true)]
fn test_update_subscriptions_bar_lifecycle_transition_skips_hook_for_held_bars(
    #[case] queued: bool,
    #[case] response_first: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);
    let respond = || {
        msgbus::send_response(
            &request_id,
            &warmup_bars_response(request_id, bar_type, &[1]),
        );
    };

    publish_warmup_bar(bar_type, 4);

    if response_first {
        respond();
    }
    let mut actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    actor.stop().unwrap();
    actor.resume().unwrap();
    drop(actor);
    publish_warmup_bar(bar_type, 5);

    if !response_first {
        respond();
    }
    assert_eq!(super::drain_callbacks(64), Ok(false));
    drop(queued_delivery);

    let expected = [
        history(&[1]),
        completed(None),
        vec![Warmup::Indicator(4)],
        live(5),
    ]
    .concat();
    assert_eq!(*log.borrow(), expected);
}

#[rstest]
fn test_update_subscriptions_bar_group_notifies_after_held_bars(
    #[values(false, true)] queued: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let child = request_warmup_bars(&actor_id, bar_type, true);
    get_actor_unchecked::<BarWarmupActor>(&actor_id)
        .request_group(vec![child], None)
        .unwrap();
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(child, None));
    let drained = queued.then(|| super::drain_callbacks(64));
    drop(queued_delivery);

    assert!(drained.is_none_or(|drained| drained == Ok(false)));
    assert_eq!(
        *log.borrow(),
        [completed(None), live(4), completed(None)].concat()
    );
}

#[rstest]
fn test_update_subscriptions_bar_group_from_last_replayed_bar_notifies_after_it(
    #[values(false, true)] queued: bool,
    #[values(false, true)] unsubscribes: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let child = request_warmup_bars(&actor_id, bar_type, true);
    let mut actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    actor.request_group(vec![child], None).unwrap();
    actor.group_on_bar = Some(child);
    actor.unsubscribe_on_bar = unsubscribes.then_some(bar_type);
    drop(actor);
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(child, None));
    let drained = queued.then(|| super::drain_callbacks(64));
    drop(queued_delivery);

    assert!(drained.is_none_or(|drained| drained == Ok(false)));
    assert_eq!(
        *log.borrow(),
        [
            completed(None),
            live(4),
            vec![Warmup::OnBarEnd(4)],
            completed(None),
            completed(None),
        ]
        .concat()
    );
}

#[rstest]
fn test_update_subscriptions_bar_unsubscribe_from_replayed_bar_keeps_later_replay() {
    let bar_type = warmup_time_bar_type();
    let other_bar_type = warmup_other_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type, other_bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let other = request_warmup_bars(&actor_id, other_bar_type, true);
    get_actor_unchecked::<BarWarmupActor>(&actor_id).unsubscribe_on_bar = Some(bar_type);
    let queued_delivery = super::QueuedCallbackScope::enter();

    publish_warmup_bar(bar_type, 4);
    publish_warmup_bar(bar_type, 5);
    publish_warmup_bar(other_bar_type, 6);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(other, None));
    let drained = super::drain_callbacks(64);
    drop(queued_delivery);

    assert_eq!(drained, Ok(false));
    assert_eq!(
        *log.borrow(),
        [completed(None), completed(None), live(4), live(6)].concat()
    );
}

#[rstest]
fn test_update_subscriptions_bar_new_warmup_from_replayed_bar_keeps_its_bars() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    get_actor_unchecked::<BarWarmupActor>(&actor_id).rewarm_on_bar = Some(5);
    let queued_delivery = super::QueuedCallbackScope::enter();

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));
    let drained = super::drain_callbacks(64);
    drop(queued_delivery);

    assert_eq!(drained, Ok(false));
    assert_eq!(
        *log.borrow(),
        [completed(None), live(4), completed(None), live(5)].concat()
    );
}

#[rstest]
fn test_update_subscriptions_bar_group_after_restart_sees_running_actor(
    #[values(false, true)] queued: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let child = request_warmup_bars(&actor_id, bar_type, true);
    publish_warmup_bar(bar_type, 4);
    let mut actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    actor.request_group(vec![child], None).unwrap();
    actor.stop().unwrap();
    actor.resume().unwrap();
    actor.record_running = true;
    drop(actor);
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(child, None));
    let drained = queued.then(|| super::drain_callbacks(64));
    drop(queued_delivery);

    assert!(drained.is_none_or(|drained| drained == Ok(false)));
    assert_eq!(
        *log.borrow(),
        [
            Warmup::Response(true, None),
            Warmup::Running(true),
            Warmup::Indicator(4),
            Warmup::Response(true, None),
            Warmup::Running(true),
        ]
    );
}

#[rstest]
#[case::made_ready_ahead_of_replay(
    "ready_ahead",
    [completed(None), completed(None), live(4), completed(None)].concat()
)]
#[case::registered_while_replay_pending(
    "registered",
    [completed(None), live(4), completed(None)].concat()
)]
#[case::replay_cancelled_by_unsubscribe(
    "cancelled",
    [completed(None), completed(None)].concat()
)]
fn test_update_subscriptions_bar_queued_group_waits_for_replay(
    #[case] scenario: &str,
    #[case] expected: Vec<Warmup>,
) {
    let bar_type = warmup_time_bar_type();
    let other_bar_type = warmup_other_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type, other_bar_type]);
    let child = request_warmup_bars(&actor_id, bar_type, true);
    let queued_delivery = super::QueuedCallbackScope::enter();
    publish_warmup_bar(bar_type, 4);

    let drained = match scenario {
        "ready_ahead" => {
            let other = request_warmup_bars(&actor_id, other_bar_type, false);
            get_actor_unchecked::<BarWarmupActor>(&actor_id)
                .request_group(vec![child, other], None)
                .unwrap();
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(child, None));
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(other, None));
            super::drain_callbacks(64)
        }
        "registered" => {
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(child, None));
            assert_eq!(super::drain_callbacks(1), Ok(true));
            get_actor_unchecked::<BarWarmupActor>(&actor_id)
                .request_group(vec![child], None)
                .unwrap();
            super::drain_callbacks(64)
        }
        "cancelled" => {
            get_actor_unchecked::<BarWarmupActor>(&actor_id)
                .request_group(vec![child], None)
                .unwrap();
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(child, None));
            assert_eq!(super::drain_callbacks(1), Ok(true));
            get_actor_unchecked::<BarWarmupActor>(&actor_id).unsubscribe_bars(bar_type, None, None);
            super::drain_callbacks(64)
        }
        _ => unreachable!(),
    };
    drop(queued_delivery);

    assert_eq!(drained, Ok(false));
    assert_eq!(*log.borrow(), expected);
}

#[rstest]
fn test_update_subscriptions_bar_request_orders_queued_delivery() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let _queued_delivery = super::QueuedCallbackScope::enter();

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[1, 2, 3]),
    );
    publish_warmup_bar(bar_type, 5);
    let drained = super::drain_callbacks(64);

    assert_eq!(drained, Ok(false));
    assert_eq!(
        *log.borrow(),
        [history(&[1, 2, 3]), completed(None), live(4), live(5)].concat()
    );
}

#[rstest]
fn test_update_subscriptions_bar_queued_replay_takes_one_callback_per_bar() {
    let bar_type = warmup_time_bar_type();
    let other_bar_type = warmup_other_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type, other_bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let other = request_warmup_bars(&actor_id, other_bar_type, true);
    let queued_delivery = super::QueuedCallbackScope::enter();

    publish_warmup_bar(bar_type, 4);
    publish_warmup_bar(other_bar_type, 5);
    publish_warmup_bar(other_bar_type, 6);
    msgbus::send_response(&other, &warmup_bars_response(other, other_bar_type, &[2]));
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[1]),
    );
    let responses = super::drain_callbacks(2);
    let after_responses = log.borrow().clone();
    let first = super::drain_callbacks(1);
    let after_first = log.borrow().clone();
    let replays = super::drain_callbacks(2);
    drop(queued_delivery);

    let responded = [
        history(&[2]),
        completed(None),
        history(&[1]),
        completed(None),
    ]
    .concat();
    assert_eq!(responses, Ok(true));
    assert_eq!(after_responses, responded);
    assert_eq!(first, Ok(true));
    assert_eq!(after_first, [responded.clone(), live(5)].concat());
    assert_eq!(replays, Ok(false));
    assert_eq!(
        *log.borrow(),
        [responded, live(5), live(6), live(4)].concat()
    );
}

#[rstest]
#[case::success(None)]
#[case::failure(Some("venue unavailable"))]
fn test_update_subscriptions_bar_hold_filling_behind_queued_final_response_reports_failure(
    #[case] failure: Option<&str>,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let queued_delivery = super::QueuedCallbackScope::enter();

    match failure {
        Some(reason) => msgbus::send_response_envelope(&DataResponseEnvelope::terminal(
            request_id,
            Some(reason.to_string()),
        )),
        None => msgbus::send_response(
            &request_id,
            &warmup_bars_response(request_id, bar_type, &[0]),
        ),
    }
    fill_warmup_hold(bar_type);
    let drained = super::drain_callbacks(4 * WARMUP_HOLD_LIMIT as usize);
    drop(queued_delivery);

    let log = log.borrow();
    assert_eq!(drained, Ok(false));
    let Warmup::Response(true, Some(reason)) = &log[0] else {
        panic!("expected a failed final response first, was {:?}", log[0]);
    };

    // A queued failure keeps its own reason
    if let Some(failure) = failure {
        assert_eq!(reason, failure);
    }
    let delivered: Vec<_> = (1..=WARMUP_HOLD_LIMIT).flat_map(live).collect();
    assert_eq!(log[1..], delivered);
    let actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    assert!(!actor.core.is_pending_request(&request_id));
}

#[rstest]
#[case::subscriber_publishes_during_fan_out(false, &[4, 6, 5])]
#[case::actor_publishes_during_replay(true, &[4, 5, 6, 7])]
fn test_update_subscriptions_bar_replay_keeps_publication_order(
    #[case] during_replay: bool,
    #[case] expected_live: &[u64],
    #[values(false, true)] queued: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    if during_replay {
        let republish = TypedHandler::from(move |bar: &Bar| {
            if warmup_minute(bar.ts_event) == 6 {
                publish_warmup_bar(bar_type, 7);
            }
        });
        msgbus::subscribe_bars(get_bars_topic(bar_type).into(), republish, Some(1));
        get_actor_unchecked::<BarWarmupActor>(&actor_id).republish = Some((4, 6));
        publish_warmup_bar(bar_type, 4);
    } else {
        // A higher priority subscriber publishes bar 6 before the actor receives bar 4
        let republish = TypedHandler::from(move |bar: &Bar| {
            if warmup_minute(bar.ts_event) == 4 {
                publish_warmup_bar(bar_type, 6);
            }
        });
        msgbus::subscribe_bars(get_bars_topic(bar_type).into(), republish, Some(1));
        publish_warmup_bar(bar_type, 4);
    }
    publish_warmup_bar(bar_type, 5);
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[1]),
    );
    assert_eq!(super::drain_callbacks(64), Ok(false));
    drop(queued_delivery);

    let replayed = expected_live.iter().flat_map(|minute| live(*minute));
    let expected: Vec<_> = [history(&[1]), completed(None)]
        .concat()
        .into_iter()
        .chain(replayed)
        .collect();
    assert_eq!(*log.borrow(), expected);
}

#[rstest]
#[case::response_hook(false)]
#[case::callback_queued_before_replay(true)]
fn test_update_subscriptions_bar_unsubscribe_cancels_queued_replay(#[case] later_callback: bool) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let other = request_warmup_bars(&actor_id, warmup_other_bar_type(), false);
    let queued_delivery = super::QueuedCallbackScope::enter();

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[1]),
    );
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(other, None));

    if later_callback {
        assert_eq!(super::drain_callbacks(1), Ok(true));
    }
    get_actor_unchecked::<BarWarmupActor>(&actor_id).unsubscribe_on_response = Some(bar_type);
    assert_eq!(super::drain_callbacks(64), Ok(false));
    drop(queued_delivery);

    assert_eq!(
        *log.borrow(),
        [history(&[1]), completed(None), completed(None)].concat()
    );
}

#[rstest]
fn test_update_subscriptions_bar_indicator_failure_keeps_later_live_copies(
    #[values(false, true)] queued: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let failing = Rc::new(FailOnceIndicator {
        minute: 2,
        failed: Cell::new(false),
    });
    get_actor_unchecked::<BarWarmupActor>(&actor_id)
        .core_mut()
        .register_indicator_for_bars(bar_type, failing);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    for minute in [1, 2, 3] {
        publish_warmup_bar(bar_type, minute);
    }
    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[1, 2, 3]),
    );
    assert_eq!(super::drain_callbacks(64), Ok(false));
    drop(queued_delivery);

    // The batch stops at bar 2, which the failing indicator never received
    let expected = [
        vec![Warmup::Indicator(1), Warmup::Indicator(2)],
        completed(None),
        live(2),
        live(3),
    ]
    .concat();
    assert_eq!(*log.borrow(), expected);
}

#[rstest]
fn test_update_subscriptions_bar_replay_stays_within_callback_capacity() {
    let bar_types: Vec<_> = (1..=7)
        .map(|n| BarType::from_str(&format!("TEST{n}.SIM-1-MINUTE-LAST-INTERNAL")).unwrap())
        .collect();
    let (actor_id, log) = start_bar_warmup_actor(&bar_types);
    let queued_delivery = super::QueuedCallbackScope::enter();

    for bar_type in &bar_types {
        request_warmup_bars(&actor_id, *bar_type, true);
        fill_warmup_hold(*bar_type);
    }
    let responses = super::drain_callbacks(bar_types.len());
    let after_responses = log.borrow().clone();
    let count = WARMUP_HOLD_LIMIT as usize * bar_types.len();
    let replays = super::drain_callbacks(count);
    drop(queued_delivery);

    let failed: Vec<_> = bar_types
        .iter()
        .map(|bar_type| {
            Warmup::Response(
                true,
                Some(format!(
                    "Warmup hold for {bar_type} reached {WARMUP_HOLD_LIMIT} live bars"
                )),
            )
        })
        .collect();
    let expected: Vec<_> = failed
        .iter()
        .cloned()
        .chain(
            bar_types
                .iter()
                .flat_map(|_| (1..=WARMUP_HOLD_LIMIT).flat_map(live)),
        )
        .collect();

    assert_eq!(responses, Ok(true));
    assert_eq!(after_responses, failed);
    assert_eq!(replays, Ok(false));
    assert_eq!(*log.borrow(), expected);
}

#[rstest]
fn test_update_subscriptions_bar_overflow_during_terminal_history_reports_failure(
    #[values(false, true)] queued: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    get_actor_unchecked::<BarWarmupActor>(&actor_id).publish_on_history =
        Some((bar_type, WARMUP_HOLD_LIMIT));
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    for minute in 1..WARMUP_HOLD_LIMIT {
        publish_warmup_bar(bar_type, minute);
    }

    msgbus::send_response(
        &request_id,
        &warmup_bars_response(request_id, bar_type, &[0]),
    );
    let replays = super::drain_callbacks((WARMUP_HOLD_LIMIT + 1) as usize);
    drop(queued_delivery);

    let reason = format!("Warmup hold for {bar_type} reached {WARMUP_HOLD_LIMIT} live bars");
    let expected: Vec<_> = history(&[0])
        .into_iter()
        .chain(completed(Some(&reason)))
        .chain((1..=WARMUP_HOLD_LIMIT).flat_map(live))
        .collect();
    assert_eq!(replays, Ok(false));
    assert_eq!(*log.borrow(), expected);
}

#[rstest]
fn test_update_subscriptions_bar_nested_response_leaves_replay_until_outer_hook_returns() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let nested = request_warmup_bars(&actor_id, warmup_other_bar_type(), false);
    let mut actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    actor.respond_on_completion = Some(nested);
    actor.unsubscribe_on_response = Some(bar_type);
    drop(actor);

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));

    assert_eq!(*log.borrow(), [completed(None), completed(None)].concat());
}

#[rstest]
fn test_update_subscriptions_bar_unsubscribe_during_fanout_retires_handler(
    #[values(false, true)] queued: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let request_id = request_warmup_bars(&actor_id, bar_type, true);
    let unsubscribe = TypedHandler::from(move |_: &Bar| {
        get_actor_unchecked::<BarWarmupActor>(&actor_id).unsubscribe_bars(bar_type, None, None);
    });
    msgbus::subscribe_bars(get_bars_topic(bar_type).into(), unsubscribe, Some(1));
    let queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));
    let result = super::drain_callbacks(2);
    drop(queued_delivery);

    assert_eq!(result, Ok(false));
    assert_eq!(*log.borrow(), completed(None));
}

#[rstest]
fn test_update_subscriptions_bar_rejects_external_stream_history() {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let client_id = ClientId::new("EXTERNAL");
    let mut actor = get_actor_unchecked::<BarWarmupActor>(&actor_id);
    actor
        .cache_rc()
        .borrow_mut()
        .add_external_data_client(client_id);
    let result = actor.request_bars(
        bar_type,
        None,
        None,
        None,
        Some(client_id),
        Some(update_subscriptions_params(true)),
    );
    drop(actor);

    publish_warmup_bar(bar_type, 4);

    assert_eq!(
        result.unwrap_err().to_string(),
        "Bar warmup requires historical data, external client EXTERNAL only streams live data"
    );
    assert_eq!(*log.borrow(), live(4));
}

#[rstest]
fn test_update_subscriptions_bar_replay_cannot_revive_cleared_callbacks(
    #[values(false, true)] queued: bool,
) {
    let bar_type = warmup_time_bar_type();
    let (actor_id, log) = start_bar_warmup_actor(&[bar_type]);
    let queued_delivery = super::QueuedCallbackScope::enter();

    let cleared = request_warmup_bars(&actor_id, bar_type, true);
    publish_warmup_bar(bar_type, 4);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(cleared, None));
    assert_eq!(super::drain_callbacks(1), Ok(true));
    assert_eq!(super::clear_callbacks(), Ok(()));
    drop(queued_delivery);
    let _queued_delivery = queued.then(super::QueuedCallbackScope::enter);

    let current = request_warmup_bars(&actor_id, bar_type, true);
    publish_warmup_bar(bar_type, 5);
    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(current, None));

    assert_eq!(super::drain_callbacks(8), Ok(false));
    assert_eq!(
        *log.borrow(),
        [completed(None), completed(None), live(5)].concat()
    );
}

#[rstest]
#[case::run_lifecycle(false)]
#[case::actor_entry_step(true)]
fn test_sync_terminal_response_during_resuming_completes_after_lifecycle_step(
    #[case] via_entry_step: bool,
) {
    use crate::{
        actor::registry::ActorEntry,
        component::{Lifecycle, get_component, register_component_actor, run_lifecycle},
    };

    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();
    let bar_type = warmup_time_bar_type();
    let log = WarmupLog::default();

    let mut actor = BarWarmupActor {
        core: DataActorCore::new(DataActorConfig::default()),
        log: log.clone(),
        unsubscribe_on_response: None,
        respond_on_completion: None,
        publish_on_history: None,
        republish: None,
        record_running: false,
        group_on_bar: None,
        unsubscribe_on_bar: None,
        rewarm_on_bar: None,
    };

    actor.register(trader_id(), clock(), cache()).unwrap();
    let actor_id = actor.actor_id().inner();
    register_component_actor(actor);
    start_component(&actor_id).unwrap();

    let request_id = request_warmup_bars(&actor_id, bar_type, true);

    assert!(
        get_actor_unchecked::<BarWarmupActor>(&actor_id)
            .core()
            .is_pending_request(&request_id)
    );

    stop_component(&actor_id).unwrap();

    let delivered_during_resume = Rc::new(Cell::new(false));
    let delivered_cb = delivered_during_resume.clone();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
            actor_id.as_str(),
        ))),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            if event.state == ComponentState::Resuming {
                delivered_cb.set(true);
                msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));
            }
        }),
        None,
    );

    if via_entry_step {
        ActorEntry::<BarWarmupActor>::find(&actor_id)
            .unwrap()
            .step(Component::resume)
            .unwrap()
            .unwrap();
    } else {
        let component = get_component(&actor_id).unwrap();
        // SAFETY: No overlapping reference to the component is held
        unsafe { run_lifecycle(&component, Lifecycle::Resume) }.unwrap();
    }

    assert!(delivered_during_resume.get());
    assert!(
        !get_actor_unchecked::<BarWarmupActor>(&actor_id)
            .core()
            .is_pending_request(&request_id)
    );
    assert_eq!(*log.borrow(), completed(None));
}

#[rstest]
fn test_sync_native_component_state_observer_completes_own_pending_response_on_ready() {
    use indexmap::IndexMap;

    use crate::component::{publish_component_state_changed, register_component_actor};

    #[derive(Debug)]
    struct ReadyResponseObserverActor {
        core: DataActorCore,
        target_component_id: ComponentId,
        observed_ready: Rc<Cell<bool>>,
        completed_responses: Rc<RefCell<Vec<UUID4>>>,
        first_request_id: Option<UUID4>,
        nested_request_id: Option<UUID4>,
    }

    nautilus_actor!(ReadyResponseObserverActor);

    impl DataActor for ReadyResponseObserverActor {
        fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
            if event.component_id == self.target_component_id.inner()
                && event.state == ComponentState::Ready
            {
                self.observed_ready.set(true);

                if let Some(request_id) = self.first_request_id.take() {
                    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(
                        request_id, None,
                    ));
                }
            }

            Ok(())
        }

        fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
            if response.completed() {
                self.completed_responses
                    .borrow_mut()
                    .push(*response.correlation_id());

                if let Some(nested_id) = self.nested_request_id.take() {
                    msgbus::send_response_envelope(&DataResponseEnvelope::terminal(
                        nested_id, None,
                    ));
                }
            }

            Ok(())
        }
    }

    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();
    let bar_type = warmup_time_bar_type();
    let target_component_id = ComponentId::from("ObservedTarget-001");
    let observed_ready = Rc::new(Cell::new(false));
    let completed_responses = Rc::new(RefCell::new(Vec::new()));

    let mut actor = ReadyResponseObserverActor {
        core: DataActorCore::new(DataActorConfig::default()),
        target_component_id,
        observed_ready: observed_ready.clone(),
        completed_responses: completed_responses.clone(),
        first_request_id: None,
        nested_request_id: None,
    };

    actor.register(trader_id(), clock(), cache()).unwrap();
    let actor_id = actor.actor_id().inner();
    register_component_actor(actor);
    start_component(&actor_id).unwrap();

    let (first_request_id, nested_request_id) = {
        let mut actor = get_actor_unchecked::<ReadyResponseObserverActor>(&actor_id);
        actor.subscribe_component_state(Some(target_component_id), None);
        let first_request_id = actor
            .request_bars(
                bar_type,
                None,
                None,
                None,
                None,
                Some(update_subscriptions_params(true)),
            )
            .unwrap();
        let nested_request_id = actor
            .request_bars(
                warmup_other_bar_type(),
                None,
                None,
                None,
                None,
                Some(update_subscriptions_params(false)),
            )
            .unwrap();
        actor.first_request_id = Some(first_request_id);
        actor.nested_request_id = Some(nested_request_id);
        (first_request_id, nested_request_id)
    };

    {
        let actor = get_actor_unchecked::<ReadyResponseObserverActor>(&actor_id);
        assert!(actor.core().is_pending_request(&first_request_id));
        assert!(actor.core().is_pending_request(&nested_request_id));
    }

    let event = ComponentStateChanged::new(
        trader_id(),
        target_component_id.inner(),
        Ustr::from("TestDataActor"),
        ComponentState::Ready,
        IndexMap::new(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    publish_component_state_changed(&event);

    assert!(observed_ready.get());
    assert_eq!(
        *completed_responses.borrow(),
        vec![first_request_id, nested_request_id]
    );
    let actor = get_actor_unchecked::<ReadyResponseObserverActor>(&actor_id);
    assert!(!actor.core().is_pending_request(&first_request_id));
    assert!(!actor.core().is_pending_request(&nested_request_id));
}

#[rstest]
fn test_sync_deliver_peer_lifecycle_defers_outer_actor_response_until_deliver_returns() {
    use crate::component::register_component_actor;

    #[derive(Debug)]
    struct PeerStartOnBarActor {
        core: DataActorCore,
        peer_id: Ustr,
        in_on_bar: Rc<Cell<bool>>,
        reentered_during_on_bar: Rc<Cell<bool>>,
        completed_count: Rc<Cell<usize>>,
    }

    nautilus_actor!(PeerStartOnBarActor);

    impl DataActor for PeerStartOnBarActor {
        fn on_bar(&mut self, _bar: &Bar) -> anyhow::Result<()> {
            self.in_on_bar.set(true);
            start_component(&self.peer_id)?;
            self.in_on_bar.set(false);
            Ok(())
        }

        fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
            if response.completed() {
                if self.in_on_bar.get() {
                    self.reentered_during_on_bar.set(true);
                }

                self.completed_count.set(self.completed_count.get() + 1);
            }

            Ok(())
        }
    }

    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();
    let bar_type = warmup_time_bar_type();

    let mut peer = TestDataActor::new(DataActorConfig {
        actor_id: Some(ActorId::from("SyncDeliverPeer-001")),
        ..Default::default()
    });

    peer.register(trader_id(), clock(), cache()).unwrap();
    let peer_id = peer.actor_id().inner();
    register_component_actor(peer);

    let in_on_bar = Rc::new(Cell::new(false));
    let reentered_during_on_bar = Rc::new(Cell::new(false));
    let completed_count = Rc::new(Cell::new(0));

    let mut outer = PeerStartOnBarActor {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(ActorId::from("SyncDeliverOuter-001")),
            ..Default::default()
        }),
        peer_id,
        in_on_bar,
        reentered_during_on_bar: reentered_during_on_bar.clone(),
        completed_count: completed_count.clone(),
    };

    outer.register(trader_id(), clock(), cache()).unwrap();
    let outer_id = outer.actor_id().inner();
    register_component_actor(outer);
    start_component(&outer_id).unwrap();

    let request_id = {
        let mut actor = get_actor_unchecked::<PeerStartOnBarActor>(&outer_id);
        actor.subscribe_bars(bar_type, None, None);
        actor
            .request_bars(
                warmup_other_bar_type(),
                None,
                None,
                None,
                None,
                Some(update_subscriptions_params(false)),
            )
            .unwrap()
    };

    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
            peer_id.as_str(),
        ))),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            if event.state == ComponentState::Starting {
                msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));
            }
        }),
        None,
    );

    publish_warmup_bar(bar_type, 1);

    assert!(!reentered_during_on_bar.get());
    assert_eq!(completed_count.get(), 1);
    assert!(
        !get_actor_unchecked::<PeerStartOnBarActor>(&outer_id)
            .core()
            .is_pending_request(&request_id)
    );
}

#[rstest]
fn test_sync_deliver_direct_self_stop_completes_pending_response_after_deliver() {
    use crate::component::register_component_actor;

    #[derive(Debug)]
    struct SelfStopOnBarActor {
        core: DataActorCore,
        completed_count: Rc<Cell<usize>>,
    }

    nautilus_actor!(SelfStopOnBarActor);

    impl DataActor for SelfStopOnBarActor {
        fn on_bar(&mut self, _bar: &Bar) -> anyhow::Result<()> {
            self.stop()?;
            Ok(())
        }

        fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
            if response.completed() {
                self.completed_count.set(self.completed_count.get() + 1);
            }

            Ok(())
        }
    }

    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    *get_message_bus().borrow_mut() = MessageBus::default();
    let bar_type = warmup_time_bar_type();
    let completed_count = Rc::new(Cell::new(0));

    let mut actor = SelfStopOnBarActor {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(ActorId::from("SyncSelfStop-001")),
            ..Default::default()
        }),
        completed_count: completed_count.clone(),
    };

    actor.register(trader_id(), clock(), cache()).unwrap();
    let actor_id = actor.actor_id().inner();
    register_component_actor(actor);
    start_component(&actor_id).unwrap();

    let request_id = {
        let mut actor = get_actor_unchecked::<SelfStopOnBarActor>(&actor_id);
        actor.subscribe_bars(bar_type, None, None);
        actor
            .request_bars(
                warmup_other_bar_type(),
                None,
                None,
                None,
                None,
                Some(update_subscriptions_params(false)),
            )
            .unwrap()
    };

    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
            actor_id.as_str(),
        ))),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            if event.state == ComponentState::Stopping {
                msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request_id, None));
            }
        }),
        None,
    );

    publish_warmup_bar(bar_type, 1);

    let actor = get_actor_unchecked::<SelfStopOnBarActor>(&actor_id);
    assert_eq!(actor.state(), ComponentState::Stopped);
    assert_eq!(completed_count.get(), 1);
    assert!(!actor.core().is_pending_request(&request_id));
}
