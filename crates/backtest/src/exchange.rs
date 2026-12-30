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

//! Provides a `SimulatedExchange` venue for backtesting on historical data.

use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque},
    fmt::Debug,
    rc::Rc,
};

use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    clock::{Clock, VirtualClock},
    messages::execution::{ModifyOrder, SubmitOrderList, TradingCommand},
    msgbus::{self, MessagingSwitchboard, TypedHandler, switchboard},
};
use nautilus_core::{
    DurationNanos, UUID4, UnixNanos,
    correctness::{CorrectnessResultExt, FAILED, check_equal},
};
use nautilus_execution::{
    matching::RestingOrder,
    matching_engine::{
        OrderMatchingEngine,
        config::{OrderMatchingEngineConfig, OrderPriorityResetPolicy},
        inflight::InflightOrders,
        orders::{MatchingOrders, OtoCommand},
    },
    models::{
        fee::FeeModelHandle,
        fill::{FillModel, FillModelHandle},
        latency::{LatencyModel, LatencyModelHandle},
    },
};
use nautilus_model::{
    accounts::{
        Account, AccountAny, MarginAccount, margin::OptionVariation,
        margin_model::MarginModelHandle,
    },
    data::{
        Bar, BarType, Data, FundingRateUpdate, InstrumentClose, InstrumentStatus, MarkPriceUpdate,
        OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, BookType, InstrumentCloseType, OmsType,
        OptionPremiumStyle, OrderStatus, PositionAdjustmentType, PositionSide, PriceType,
    },
    events::{
        AccountState, FundingSettlement, OrderEventAny, OrderUpdated, PositionAdjusted,
        PositionEvent,
    },
    identifiers::{AccountId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    orders::{Order, OrderAny},
    position::Position,
    types::{
        AccountBalance, Currency, Money, Price, Quantity,
        fixed::{check_float_precision, fixed_i128_to_f64},
    },
};
use ruint::aliases::U256;
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    config::SimulatedVenueConfig,
    modules::{
        AccountAdjustmentError, AccountAdjustmentOutcome, ExchangeContext, SimulationModule,
        SimulationModuleHandle, SimulationModuleResult,
    },
};

/// Represents commands with simulated network latency in a min-heap priority queue.
/// The commands are ordered by timestamp for FIFO processing, with the
/// earliest timestamp having the highest priority in the queue.
#[derive(Debug, PartialEq, Eq)]
struct InflightCommand {
    timestamp: UnixNanos,
    counter: u32,
    command: TradingCommand,
}

impl InflightCommand {
    const fn new(timestamp: UnixNanos, counter: u32, command: TradingCommand) -> Self {
        Self {
            timestamp,
            counter,
            command,
        }
    }

    fn matches_scope(&self, ts_now: UnixNanos, scope: SettlementScope) -> bool {
        match scope {
            SettlementScope::All => true,
            SettlementScope::Data(instrument_id) => {
                self.command.ts_init() == ts_now
                    || instrument_id.is_some_and(|id| self.command.instrument_id() == id)
            }
        }
    }
}

impl Ord for InflightCommand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Reverse ordering for min-heap (earliest timestamp first then lowest counter)
        other
            .timestamp
            .cmp(&self.timestamp)
            .then_with(|| other.counter.cmp(&self.counter))
    }
}

impl PartialOrd for InflightCommand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Simulated exchange venue for realistic trading execution during backtesting.
///
/// The `SimulatedExchange` provides a simulation of a trading venue,
/// including order matching engines, account management, and realistic execution
/// models. It maintains order books, processes market data, and executes trades
/// with configurable latency and fill models to accurately simulate real market
/// conditions during backtesting.
///
/// Key features:
/// - Multi-instrument order matching with realistic execution
/// - Configurable fee, fill, and latency models
/// - Support for various order types and execution options
/// - Account balance and position management
/// - Market data processing and order book maintenance
/// - Simulation modules for custom venue behaviors
#[expect(
    clippy::struct_excessive_bools,
    reason = "exchange state mirrors the existing venue configuration flags"
)]
pub struct SimulatedExchange {
    /// The venue identifier.
    pub id: Venue,
    /// The order management system type.
    pub oms_type: OmsType,
    /// The account type for the venue.
    pub account_type: AccountType,
    /// The optional base currency for single-currency accounts.
    pub base_currency: Option<Currency>,
    starting_balances: Vec<Money>,
    book_type: BookType,
    default_leverage: Decimal,
    exec_client: Option<Rc<dyn ExecutionClient>>,
    event_handler: Option<Rc<dyn Fn(OrderEventAny)>>,
    /// Set only while a trading command is being processed synchronously, which is the
    /// window in which the execution engine holds a borrow and a re-entrant event would
    /// panic. Outside it (market data, iteration, expiration, liquidation, open-order
    /// loading) events dispatch directly, so immediate mode keeps its synchronous timing.
    deferring_events: Rc<Cell<bool>>,
    fill_model: FillModelHandle,
    fee_model: FeeModelHandle,
    margin_model: Option<MarginModelHandle>,
    latency_model: Option<LatencyModelHandle>,
    instruments: AHashMap<InstrumentId, InstrumentAny>,
    initial_instruments: AHashMap<InstrumentId, InstrumentAny>,
    matching_engines: IndexMap<InstrumentId, OrderMatchingEngine>,
    last_raw_id: u32,
    pending_funding_rates: BTreeMap<(UnixNanos, InstrumentId), FundingRateUpdate>,
    funding_settlements: AHashSet<(UnixNanos, InstrumentId)>,
    option_variation_expirations: BTreeSet<(UnixNanos, InstrumentId)>,
    exercise_settlements: BTreeMap<(InstrumentId, UnixNanos), InstrumentClose>,
    leverages: AHashMap<InstrumentId, Decimal>,
    modules: Vec<SimulationModuleHandle>,
    callback_error: Option<String>,
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
    message_queue: VecDeque<TradingCommand>,
    inflight_queue: BinaryHeap<InflightCommand>,
    inflight_orders: InflightOrders,
    matching_orders: MatchingOrders,
    inflight_counter: AHashMap<UnixNanos, u32>,
    bar_execution: bool,
    bar_adaptive_high_low_ordering: bool,
    trade_execution: bool,
    liquidity_consumption: bool,
    reject_stop_orders: bool,
    support_gtd_orders: bool,
    support_contingent_orders: bool,
    use_position_ids: bool,
    use_random_ids: bool,
    use_reduce_only: bool,
    use_message_queue: bool,
    use_market_order_acks: bool,
    allow_cash_borrowing: bool,
    frozen_account: bool,
    queue_position: bool,
    order_priority_reset_policy: OrderPriorityResetPolicy,
    oto_full_trigger: bool,
    defer_option_settlement: bool,
    use_futures_settlement_for_exercise: bool,
    price_protection_points: u32,
    liquidation_trigger_ratio: Option<LiquidationRatio>,
    liquidation_cancel_open_orders: bool,
}

impl Debug for SimulatedExchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SimulatedExchange))
            .field("id", &self.id)
            .field("account_type", &self.account_type)
            .finish_non_exhaustive()
    }
}

impl SimulatedExchange {
    /// Creates a new [`SimulatedExchange`] instance from a venue configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `starting_balances` is empty.
    /// - `base_currency` is `Some` but `starting_balances` contains multiple currencies.
    /// - Liquidation is enabled and `liquidation_trigger_ratio` is not positive and finite.
    pub fn new(
        config: SimulatedVenueConfig,
        cache: Rc<RefCell<Cache>>,
        clock: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Self> {
        if config.starting_balances.is_empty() {
            anyhow::bail!("Starting balances must be provided")
        }

        if config.base_currency.is_some() && config.starting_balances.len() > 1 {
            anyhow::bail!("single-currency account has multiple starting currencies")
        }

        let default_leverage = config.default_leverage.unwrap_or_else(|| {
            if config.account_type == AccountType::Margin {
                Decimal::from(10)
            } else {
                Decimal::from(1)
            }
        });

        Ok(Self {
            id: config.venue,
            oms_type: config.oms_type,
            account_type: config.account_type,
            base_currency: config.base_currency,
            starting_balances: config.starting_balances,
            book_type: config.book_type,
            default_leverage,
            exec_client: None,
            event_handler: None,
            deferring_events: Rc::new(Cell::new(false)),
            fill_model: config.fill_model,
            fee_model: config.fee_model,
            margin_model: config.margin_model,
            latency_model: config.latency_model,
            instruments: AHashMap::new(),
            initial_instruments: AHashMap::new(),
            matching_engines: IndexMap::new(),
            last_raw_id: 0,
            pending_funding_rates: BTreeMap::new(),
            funding_settlements: AHashSet::new(),
            option_variation_expirations: BTreeSet::new(),
            exercise_settlements: BTreeMap::new(),
            leverages: config.leverages,
            modules: config.modules,
            callback_error: None,
            clock,
            cache,
            message_queue: VecDeque::new(),
            inflight_queue: BinaryHeap::new(),
            inflight_orders: InflightOrders::default(),
            matching_orders: MatchingOrders::default(),
            inflight_counter: AHashMap::new(),
            bar_execution: config.bar_execution,
            bar_adaptive_high_low_ordering: config.bar_adaptive_high_low_ordering,
            trade_execution: config.trade_execution,
            liquidity_consumption: config.liquidity_consumption,
            reject_stop_orders: config.reject_stop_orders,
            support_gtd_orders: config.support_gtd_orders,
            support_contingent_orders: config.support_contingent_orders,
            use_position_ids: config.use_position_ids,
            use_random_ids: config.use_random_ids,
            use_reduce_only: config.use_reduce_only,
            use_message_queue: config.use_message_queue,
            use_market_order_acks: config.use_market_order_acks,
            allow_cash_borrowing: config.allow_cash_borrowing,
            frozen_account: config.frozen_account,
            queue_position: config.queue_position,
            order_priority_reset_policy: config.order_priority_reset_policy,
            oto_full_trigger: config.oto_full_trigger,
            defer_option_settlement: config.defer_option_settlement,
            use_futures_settlement_for_exercise: config.use_futures_settlement_for_exercise,
            price_protection_points: config.price_protection_points,
            liquidation_trigger_ratio: config
                .liquidation_enabled
                .then(|| LiquidationRatio::new(config.liquidation_trigger_ratio))
                .transpose()?,
            liquidation_cancel_open_orders: config.liquidation_cancel_open_orders,
        })
    }

    /// Registers the execution client for the exchange.
    pub fn register_client(&mut self, client: Rc<dyn ExecutionClient>) {
        self.exec_client = Some(client);
    }

    /// Registers the spread quote endpoint used by the data engine.
    pub fn register_spread_quote_endpoint(exchange: &Rc<RefCell<Self>>) {
        let venue = exchange.borrow().id;
        let endpoint = format!("SimulatedExchange.process_new_quote.{venue}");
        let handler_id = endpoint.clone();
        let exchange = Rc::clone(exchange);
        let handler = TypedHandler::from_with_id(handler_id, move |quote: &QuoteTick| {
            if let Err(e) = exchange.borrow_mut().process_quote_tick(quote) {
                log::error!("{e:#}");
            }
        });

        msgbus::register_quote_endpoint(endpoint.into(), handler);
    }

    /// Sets the fill model for the exchange.
    pub fn set_fill_model(&mut self, fill_model: FillModelHandle) {
        for matching_engine in self.matching_engines.values_mut() {
            matching_engine.set_fill_model(fill_model.clone());
            log::info!("Setting fill model for {}", matching_engine.venue);
        }
        self.fill_model = fill_model;
    }

    /// Sets the latency model for the exchange.
    pub fn set_latency_model(&mut self, latency_model: LatencyModelHandle) {
        self.latency_model = Some(latency_model);
    }

    #[must_use]
    pub(crate) const fn has_modules(&self) -> bool {
        !self.modules.is_empty()
    }

    #[must_use]
    pub(crate) const fn liquidation_enabled(&self) -> bool {
        self.liquidation_trigger_ratio.is_some()
    }

    pub(crate) fn check_callback_error(&self) -> anyhow::Result<()> {
        if let Some(error) = &self.callback_error {
            anyhow::bail!("Simulation callback failure requires exchange reset: {error}");
        }
        Ok(())
    }

    #[must_use]
    pub(crate) const fn has_callback_error(&self) -> bool {
        self.callback_error.is_some()
    }

    fn store_module_error(
        &mut self,
        module_index: usize,
        method: &str,
        error: &anyhow::Error,
    ) -> anyhow::Error {
        let error = format!("Simulation module {module_index} {method} failed: {error:#}");
        self.callback_error = Some(error.clone());
        anyhow::anyhow!(error)
    }

    fn pre_process_modules(&mut self, make_data: impl FnOnce() -> Data) -> anyhow::Result<()> {
        self.check_callback_error()?;

        if !self.has_modules() {
            return Ok(());
        }

        let data = make_data();
        for module_index in 0..self.modules.len() {
            if let Err(e) = self.modules[module_index].pre_process(&data) {
                return Err(self.store_module_error(module_index, "pre_process", &e));
            }
        }
        Ok(())
    }

    /// Returns the configured book type for this venue.
    #[must_use]
    pub const fn book_type(&self) -> BookType {
        self.book_type
    }

    /// Returns an iterator over the instrument IDs registered with this exchange.
    pub fn instrument_ids(&self) -> impl Iterator<Item = &InstrumentId> {
        self.instruments.keys()
    }

    /// Returns whether `instrument` is already registered with this exchange, failing when its
    /// ID is registered with a different definition.
    ///
    /// Definitions are compared without their event timestamps.
    ///
    /// # Errors
    ///
    /// Returns an error if an instrument with the same ID is registered with a
    /// different definition.
    pub(crate) fn is_instrument_registered(
        &self,
        instrument: &InstrumentAny,
    ) -> anyhow::Result<bool> {
        match self.instruments.get(&instrument.id()) {
            None => Ok(false),
            Some(existing) if instrument_definitions_match(existing, instrument) => Ok(true),
            Some(_) => anyhow::bail!(
                "Instrument {} is already registered with a different definition",
                instrument.id()
            ),
        }
    }

    pub fn initialize_account(&mut self) {
        self.generate_fresh_account_state();
    }

    /// Loads non-emulated open orders from the cache into matching engines.
    pub fn load_open_orders(&mut self) {
        let mut open_orders: Vec<(OrderAny, AccountId)> = {
            let cache = self.cache.as_ref().borrow();
            cache
                .orders_open(Some(&self.id), None, None, None, None)
                .into_iter()
                .filter(|order| !order.is_emulated())
                .filter_map(|order| {
                    order
                        .account_id()
                        .map(|account_id| (order.clone(), account_id))
                })
                .collect()
        };

        // Sort for deterministic insertion order
        open_orders.sort_by(|(a, _), (b, _)| {
            a.ts_init()
                .cmp(&b.ts_init())
                .then_with(|| a.client_order_id().cmp(&b.client_order_id()))
        });

        for (mut order, account_id) in open_orders {
            let instrument_id = order.instrument_id();
            if let Some(matching_engine) = self.matching_engines.get_mut(&instrument_id) {
                matching_engine.process_order(&mut order, account_id);
            } else {
                log::error!(
                    "No matching engine for {instrument_id} to load open order {}",
                    order.client_order_id()
                );
            }

            self.drain_oto_commands();
        }
    }

    // panics-doc-ok (transitive via expect_display on venue mismatch)
    /// Adds an instrument to the simulated exchange and initializes its matching engine.
    ///
    /// Adding an instrument that is already registered with the same definition is a
    /// no-op, so its matching engine and generated ID sequences are preserved.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - An instrument with the same ID is already registered with a different definition.
    /// - The exchange account type is `Cash` and the instrument is a `CryptoPerpetual`,
    ///   `CryptoFuture`, `FuturesContract`, or `PerpetualContract`.
    /// - The matching engine raw ID is exhausted.
    ///
    /// # Panics
    ///
    /// Panics if the instrument cannot be added to the exchange.
    pub fn add_instrument(&mut self, instrument: InstrumentAny) -> anyhow::Result<()> {
        check_equal(
            &instrument.id().venue,
            &self.id,
            "Venue of instrument id",
            "Venue of simulated exchange",
        )
        .expect_display(FAILED);

        if self.is_instrument_registered(&instrument)? {
            return Ok(());
        }

        OrderMatchingEngine::validate_account_instrument(self.account_type, &instrument)?;
        self.validate_option_variation_instrument(&instrument)?;

        let price_protection = if self.price_protection_points == 0 {
            None
        } else {
            Some(self.price_protection_points)
        };

        let matching_engine_config = OrderMatchingEngineConfig::builder()
            .bar_execution(self.bar_execution)
            .bar_adaptive_high_low_ordering(self.bar_adaptive_high_low_ordering)
            .trade_execution(self.trade_execution)
            .liquidity_consumption(self.liquidity_consumption)
            .reject_stop_orders(self.reject_stop_orders)
            .support_gtd_orders(self.support_gtd_orders)
            .support_contingent_orders(self.support_contingent_orders)
            .use_position_ids(self.use_position_ids)
            .use_random_ids(self.use_random_ids)
            .use_reduce_only(self.use_reduce_only)
            .use_market_order_acks(self.use_market_order_acks)
            .queue_position(self.queue_position)
            .order_priority_reset_policy(self.order_priority_reset_policy)
            .oto_full_trigger(self.oto_full_trigger)
            .defer_option_settlement(self.defer_option_settlement)
            .use_futures_settlement_for_exercise(self.use_futures_settlement_for_exercise)
            .maybe_price_protection_points(price_protection)
            .build();
        let instrument_id = instrument.id();
        let raw_id = self
            .last_raw_id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("matching engine raw ID exhausted at u32::MAX"))?;
        self.last_raw_id = raw_id;
        let mut matching_engine = OrderMatchingEngine::new(
            instrument.clone(),
            raw_id,
            self.fill_model.clone(),
            self.fee_model.clone(),
            self.book_type,
            self.oms_type,
            self.account_type,
            self.clock.clone(),
            Rc::clone(&self.cache),
            matching_engine_config,
        );

        if let Some(handler) = &self.event_handler {
            matching_engine.set_event_handler(Rc::clone(handler));
        }

        if instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
            && let Some(expiration) = instrument.expiration_ns().filter(|ts| !ts.is_zero())
        {
            self.option_variation_expirations
                .insert((expiration, instrument_id));
        }

        self.instruments.insert(instrument_id, instrument);
        matching_engine.set_inflight_orders(self.inflight_orders.clone());
        matching_engine.set_matching_orders(self.matching_orders.clone());
        self.matching_engines.insert(instrument_id, matching_engine);

        log::info!("Added instrument {instrument_id} and created matching engine");
        Ok(())
    }

    /// Applies replay definitions using the existing matching engine lifecycle.
    pub(crate) fn update_instrument(&mut self, instrument: &InstrumentAny) -> anyhow::Result<()> {
        let instrument_id = instrument.id();
        self.validate_option_variation_instrument(instrument)?;

        if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
            anyhow::ensure!(
                instrument.expiration_ns() == engine.instrument.expiration_ns()
                    || matches!(
                        (&engine.instrument, instrument),
                        (
                            InstrumentAny::BinaryOption(_),
                            InstrumentAny::BinaryOption(_)
                        )
                    ),
                "Cannot change expiration for instrument {instrument_id} during replay"
            );
            let previous = &engine.instrument;
            if previous.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
                || instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
            {
                anyhow::ensure!(
                    previous.premium_style() == instrument.premium_style()
                        && previous.settlement_currency() == instrument.settlement_currency()
                        && previous.multiplier() == instrument.multiplier(),
                    "Cannot change option variation terms for {instrument_id} during replay"
                );
            }

            self.cache.borrow_mut().add_instrument(instrument.clone())?;
            self.initial_instruments
                .entry(instrument_id)
                .or_insert_with(|| engine.instrument.clone());
            engine.update_instrument(instrument.clone())?;
            self.instruments.insert(instrument_id, instrument.clone());
            let ts_now = self.clock.borrow().timestamp_ns();

            if instrument.expiration_ns().is_some_and(|ns| ns < ts_now) {
                engine.process_instrument_expiration(ts_now);
            }
        }

        self.drain_oto_commands();
        Ok(())
    }

    fn validate_option_variation_instrument(
        &self,
        instrument: &InstrumentAny,
    ) -> anyhow::Result<()> {
        if instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle) {
            let instrument_id = instrument.id();
            let currency = instrument.settlement_currency();
            anyhow::ensure!(
                self.account_type == AccountType::Margin,
                "Futures-style option {instrument_id} requires a margin account"
            );
            anyhow::ensure!(
                instrument.quote_currency() == currency && instrument.cost_currency() == currency,
                "An explicit conversion is required to clear futures-style option {instrument_id} in {currency}"
            );
            anyhow::ensure!(
                self.starting_balances
                    .iter()
                    .any(|balance| balance.currency == currency),
                "Futures-style option {instrument_id} requires an account balance in {currency}"
            );
        }

        Ok(())
    }

    /// Sets the deferred event handler used while a trading command is processed
    /// synchronously.
    ///
    /// The supplied handler is wrapped so it applies only inside that window; outside it
    /// events go straight to the execution engine as before.
    pub(crate) fn set_event_handler(&mut self, handler: Rc<dyn Fn(OrderEventAny)>) {
        let deferring = Rc::clone(&self.deferring_events);
        let gated: Rc<dyn Fn(OrderEventAny)> = Rc::new(move |event| {
            if deferring.get() {
                handler(event);
            } else {
                msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
            }
        });

        for matching_engine in self.matching_engines.values_mut() {
            matching_engine.set_event_handler(Rc::clone(&gated));
        }
        self.event_handler = Some(gated);
    }

    /// Returns the best bid price for the given instrument, if available.
    #[must_use]
    pub fn best_bid_price(&self, instrument_id: InstrumentId) -> Option<Price> {
        self.matching_engines
            .get(&instrument_id)
            .and_then(OrderMatchingEngine::best_bid_price)
    }

    /// Returns the best ask price for the given instrument, if available.
    #[must_use]
    pub fn best_ask_price(&self, instrument_id: InstrumentId) -> Option<Price> {
        self.matching_engines
            .get(&instrument_id)
            .and_then(OrderMatchingEngine::best_ask_price)
    }

    /// Returns a reference to the order book for the given instrument, if available.
    pub fn get_book(&self, instrument_id: InstrumentId) -> Option<&OrderBook> {
        self.matching_engines
            .get(&instrument_id)
            .map(OrderMatchingEngine::get_book)
    }

    /// Returns a reference to the matching engine for the given instrument, if available.
    #[must_use]
    pub fn get_matching_engine(
        &self,
        instrument_id: &InstrumentId,
    ) -> Option<&OrderMatchingEngine> {
        self.matching_engines.get(instrument_id)
    }

    /// Returns a reference to all matching engines keyed by instrument ID.
    #[must_use]
    pub const fn get_matching_engines(&self) -> &IndexMap<InstrumentId, OrderMatchingEngine> {
        &self.matching_engines
    }

    pub(crate) fn skipped_precision_mismatch(&self) -> u64 {
        self.matching_engines
            .values()
            .map(OrderMatchingEngine::skipped_precision_mismatch)
            .sum()
    }

    /// Returns all order books keyed by instrument ID.
    #[must_use]
    pub fn get_books(&self) -> AHashMap<InstrumentId, OrderBook> {
        let mut books = AHashMap::new();
        for (instrument_id, matching_engine) in &self.matching_engines {
            books.insert(*instrument_id, matching_engine.get_book().clone());
        }
        books
    }

    /// Returns all open orders, optionally filtered by instrument ID.
    ///
    /// An instrument ID with no matching engine returns no orders.
    #[must_use]
    pub fn get_open_orders(&self, instrument_id: Option<InstrumentId>) -> Vec<RestingOrder> {
        match instrument_id {
            Some(id) => self
                .matching_engines
                .get(&id)
                .map_or_else(Vec::new, OrderMatchingEngine::get_open_orders),
            None => self
                .matching_engines
                .values()
                .flat_map(OrderMatchingEngine::get_open_orders)
                .collect(),
        }
    }

    /// Returns all open bid orders, optionally filtered by instrument ID.
    ///
    /// An instrument ID with no matching engine returns no orders.
    #[must_use]
    pub fn get_open_bid_orders(&self, instrument_id: Option<InstrumentId>) -> Vec<RestingOrder> {
        match instrument_id {
            Some(id) => self
                .matching_engines
                .get(&id)
                .map_or_else(Vec::new, OrderMatchingEngine::get_open_bid_orders),
            None => self
                .matching_engines
                .values()
                .flat_map(OrderMatchingEngine::get_open_bid_orders)
                .collect(),
        }
    }

    /// Returns all open ask orders, optionally filtered by instrument ID.
    ///
    /// An instrument ID with no matching engine returns no orders.
    #[must_use]
    pub fn get_open_ask_orders(&self, instrument_id: Option<InstrumentId>) -> Vec<RestingOrder> {
        match instrument_id {
            Some(id) => self
                .matching_engines
                .get(&id)
                .map_or_else(Vec::new, OrderMatchingEngine::get_open_ask_orders),
            None => self
                .matching_engines
                .values()
                .flat_map(OrderMatchingEngine::get_open_ask_orders)
                .collect(),
        }
    }

    /// Returns the account for this exchange, if an execution client is registered.
    #[must_use]
    pub fn get_account(&self) -> Option<AccountAny> {
        self.exec_client
            .as_ref()
            .and_then(|client| client.get_account())
    }

    /// Returns a reference to the cache.
    #[must_use]
    pub fn cache(&self) -> &Rc<RefCell<Cache>> {
        &self.cache
    }

    /// Adjusts the account balance by the given amount.
    ///
    /// Returns whether the adjustment was applied successfully.
    pub fn adjust_account(&mut self, adjustment: Money) -> bool {
        self.adjust_account_balance(adjustment, false)
    }

    fn adjust_account_balance(&self, adjustment: Money, lock_margins: bool) -> bool {
        if self.frozen_account {
            // Nothing to adjust
            return true;
        }

        if let Some(exec_client) = &self.exec_client {
            log::debug!("Adjusting account for venue {}", exec_client.venue());
        }

        match self.try_adjust_account_balance(adjustment, lock_margins) {
            Ok(()) => true,
            Err(e) => {
                log::error!("{e}");
                false
            }
        }
    }

    /// Tries to adjust the account balance by the given amount without logging failures.
    ///
    /// # Errors
    ///
    /// Returns an error if the account or currency balance is unavailable, the
    /// resulting balance exceeds [`Money`] bounds, or account state generation fails.
    pub fn try_adjust_account(&mut self, adjustment: Money) -> Result<(), AccountAdjustmentError> {
        self.try_adjust_account_balance(adjustment, false)
    }

    // With `lock_margins`, a margin account that calculates its own state locks its margins the
    // way `MarginAccount::recalculate_balance` does, capped at the new total.
    fn try_adjust_account_balance(
        &self,
        adjustment: Money,
        lock_margins: bool,
    ) -> Result<(), AccountAdjustmentError> {
        if self.frozen_account {
            // Nothing to adjust
            return Ok(());
        }

        let Some(exec_client) = &self.exec_client else {
            return Ok(());
        };

        let venue = exec_client.venue();

        let (balances, margins, ts_event) = {
            let cache = self.cache.borrow();
            let account = cache
                .account_for_venue(&venue)
                .ok_or(AccountAdjustmentError::MissingAccount(venue))?;
            let balance = account
                .balance(Some(adjustment.currency))
                .ok_or(AccountAdjustmentError::MissingBalance(adjustment.currency))?;
            let total = balance
                .total
                .checked_add(adjustment)
                .ok_or(AccountAdjustmentError::TotalOverflow(adjustment.currency))?;

            let current_balance = match &*account {
                AccountAny::Margin(margin_account)
                    if lock_margins && margin_account.calculate_account_state =>
                {
                    margin_account.balance_locking_margins(total)
                }
                _ => {
                    let free = balance.free.checked_add(adjustment).ok_or(
                        AccountAdjustmentError::FreeBalanceOverflow(adjustment.currency),
                    )?;
                    let mut current_balance = *balance;
                    current_balance.total = total;
                    current_balance.free = free;
                    current_balance
                }
            };

            // Carry account-wide margins too, applying the state replaces both sets
            let margins = match &*account {
                AccountAny::Margin(margin_account) => margin_account
                    .margins
                    .values()
                    .chain(margin_account.account_margins.values())
                    .copied()
                    .collect(),
                _ => Vec::new(),
            };

            (
                vec![current_balance],
                margins,
                self.clock.borrow().timestamp_ns(),
            )
        };

        exec_client
            .generate_account_state(balances, margins, true, ts_event, None)
            .map_err(|e| AccountAdjustmentError::AccountStateGeneration(e.to_string()))?;
        Ok(())
    }

    /// Returns whether there are pending commands at or before `ts_now`.
    #[must_use]
    pub fn has_pending_commands(&self, ts_now: UnixNanos) -> bool {
        if !self.message_queue.is_empty() {
            return true;
        }

        self.next_inflight_command_ts()
            .is_some_and(|ts| ts <= ts_now)
    }

    pub(crate) fn has_pending_commands_for_scope(
        &self,
        ts_now: UnixNanos,
        scope: SettlementScope,
    ) -> bool {
        if matches!(scope, SettlementScope::All) {
            return self.has_pending_commands(ts_now);
        }

        if !self.message_queue.is_empty() {
            return true;
        }

        self.inflight_queue
            .iter()
            .any(|inflight| inflight.timestamp <= ts_now && inflight.matches_scope(ts_now, scope))
    }

    #[must_use]
    pub(crate) fn next_inflight_command_ts(&self) -> Option<UnixNanos> {
        self.inflight_queue.peek().map(|command| command.timestamp)
    }

    /// Returns the latest arrival timestamp across all latency-deferred
    /// inflight commands, or `None` when the inflight queue is empty.
    ///
    /// Used at shutdown to advance the clock past the configured `LatencyModel`
    /// delay so trailing commands (those emitted on the final data tick or
    /// in `on_stop`) settle before the engines stop.
    #[must_use]
    pub fn max_inflight_command_ts(&self) -> Option<UnixNanos> {
        self.inflight_queue.iter().map(|c| c.timestamp).max()
    }

    /// Iterates all matching engines so newly submitted orders can match
    /// against the current market state.
    pub fn iterate_matching_engines(&mut self, ts_now: UnixNanos) {
        for index in 0..self.matching_engines.len() {
            if let Some((_, engine)) = self.matching_engines.get_index_mut(index) {
                engine.iterate(ts_now, AggressorSide::NoAggressor);
            }

            self.drain_oto_commands();
        }
    }

    /// Processes instrument expirations due at the given timestamp.
    pub fn process_instrument_expirations(&mut self, ts_now: UnixNanos) {
        for matching_engine in self.matching_engines.values_mut() {
            if let Some(expiration) = matching_engine.instrument.expiration_ns()
                && ts_now >= expiration
            {
                if let Some(id) = matching_engine.futures_exercise_underlying()
                    && let Some(mark) = self.exercise_settlements.get(&(id, expiration))
                {
                    matching_engine.process_futures_option_expiration(ts_now, *mark);
                } else {
                    matching_engine.process_instrument_expiration(ts_now);
                }
            }
        }

        if !self.exercise_settlements.is_empty() {
            let active: AHashSet<_> = self
                .matching_engines
                .values()
                .filter(|engine| !engine.is_expiration_processed())
                .filter_map(|engine| engine.futures_exercise_underlying())
                .collect();
            self.exercise_settlements
                .retain(|(id, _), mark| mark.ts_init >= ts_now || active.contains(id));
        }

        self.drain_oto_commands();
    }

    /// Returns unprocessed instrument expirations for timer scheduling.
    #[must_use]
    pub fn instrument_expirations(&self) -> Vec<(InstrumentId, UnixNanos)> {
        self.matching_engines
            .values()
            .filter(|matching_engine| !matching_engine.is_expiration_processed())
            .filter_map(|matching_engine| {
                matching_engine
                    .instrument
                    .expiration_ns()
                    .filter(|expiration_ns| *expiration_ns > UnixNanos::default())
                    .map(|expiration_ns| (matching_engine.instrument.id(), expiration_ns))
            })
            .collect()
    }

    /// Advances the exchange clock to the given timestamp so that any event
    /// generators (modules, account state) see the correct time even when
    /// no commands are pending.
    ///
    /// # Panics
    ///
    /// Panics if the clock is not a [`VirtualClock`].
    pub fn set_clock_time(&self, ts_now: UnixNanos) {
        let mut clock_ref = self.clock.borrow_mut();
        let test_clock = clock_ref
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .expect("SimulatedExchange requires VirtualClock");
        test_clock.set_time(ts_now);
    }

    /// Sends a trading command to the exchange for processing.
    ///
    /// Ignores commands while a callback failure is latched, until [`Self::reset`] clears it.
    /// [`Self::process_modules`] returns the latched error.
    pub fn send(&mut self, command: TradingCommand) {
        if matches!(
            &command,
            TradingCommand::QueryOrder(_) | TradingCommand::QueryAccount(_)
        ) {
            log::warn!("Simulated exchange does not support queries: {command}");
            return;
        }

        if self.callback_error.is_some() {
            return;
        }

        if !self.use_message_queue {
            let _guard = DeferEventsGuard::new(Rc::clone(&self.deferring_events));
            self.process_trading_command(command);
        } else if self.latency_model.is_none() {
            self.inflight_orders.insert(&command);
            self.message_queue.push_back(command);
        } else {
            let (timestamp, counter) = match self.generate_inflight_command(&command) {
                Ok(arrival) => arrival,
                Err(e) => {
                    self.callback_error = Some(format!("Latency model failed: {e:#}"));
                    return;
                }
            };

            self.inflight_orders.insert(&command);
            self.inflight_queue
                .push(InflightCommand::new(timestamp, counter, command));
        }
    }

    fn generate_inflight_command(
        &mut self,
        command: &TradingCommand,
    ) -> anyhow::Result<(UnixNanos, u32)> {
        if let Some(latency_model) = &self.latency_model {
            let ts_now = self.clock.borrow().timestamp_ns();

            let latency = match command {
                TradingCommand::SubmitOrder(_) | TradingCommand::SubmitOrderList(_) => {
                    latency_model.get_insert_latency(command, ts_now)?
                }
                TradingCommand::ModifyOrder(_) | TradingCommand::ModifyOrders(_) => {
                    latency_model.get_update_latency(command, ts_now)?
                }
                TradingCommand::CancelOrder(_)
                | TradingCommand::CancelOrders(_)
                | TradingCommand::CancelAllOrders(_) => {
                    latency_model.get_delete_latency(command, ts_now)?
                }
                _ => anyhow::bail!("Cannot handle command: {command:?}"),
            };

            let ts = command.ts_init().checked_add(latency).ok_or_else(|| {
                anyhow::anyhow!("Latency arrival timestamp exceeds u64 nanoseconds")
            })?;

            let counter = self
                .inflight_counter
                .entry(ts)
                .and_modify(|e| *e += 1)
                .or_insert(1);

            Ok((ts, *counter))
        } else {
            anyhow::bail!("Latency model should be initialized");
        }
    }

    /// Processes a single order book delta.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or matching engine processing fails.
    pub fn process_order_book_delta(&mut self, delta: OrderBookDelta) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(delta))?;
        self.dispatch_market_data(delta.instrument_id, |matching_engine| {
            matching_engine.process_order_book_delta(&delta)?;
            Ok(())
        })
    }

    /// Processes a batch of order book deltas.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or matching engine processing fails.
    pub fn process_order_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(deltas.clone()))?;
        self.dispatch_market_data(deltas.instrument_id, |matching_engine| {
            matching_engine.process_order_book_deltas(deltas)?;
            Ok(())
        })
    }

    /// Processes an L2 order book depth snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or matching engine processing fails.
    pub fn process_order_book_depth(&mut self, depth: &OrderBookDepth) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(depth.clone()))?;
        self.dispatch_market_data(depth.instrument_id, |matching_engine| {
            matching_engine.process_order_book_depth(depth)?;
            Ok(())
        })
    }

    /// Processes a mark price update and updates the matching engine.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or matching engine initialization fails.
    pub fn process_mark_price(&mut self, mark: &MarkPriceUpdate) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(*mark))?;
        self.dispatch_market_data(mark.instrument_id, |matching_engine| {
            matching_engine.process_mark_price(mark);
            Ok(())
        })
    }

    /// Processes a quote tick and updates the matching engine.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or matching engine processing fails.
    pub fn process_quote_tick(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(*quote))?;
        self.dispatch_market_data(quote.instrument_id, |matching_engine| {
            matching_engine.process_quote_tick(quote);
            Ok(())
        })
    }

    /// Processes a trade tick and updates the matching engine.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or matching engine processing fails.
    pub fn process_trade_tick(&mut self, trade: &TradeTick) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(*trade))?;
        self.dispatch_market_data(trade.instrument_id, |matching_engine| {
            matching_engine.process_trade_tick(trade);
            Ok(())
        })
    }

    /// Processes a bar and updates the matching engine. Ignores INDEX bars.
    ///
    /// # Errors
    ///
    /// Returns an error if L1 bar execution receives a non-time external LAST, BID, ASK, or MID bar,
    /// or if module pre-processing or matching engine processing fails.
    pub fn process_bar(&mut self, bar: Bar) -> anyhow::Result<()> {
        if bar.bar_type.spec().price_type == PriceType::Index {
            return Ok(());
        }

        if self.bar_execution
            && self.book_type == BookType::L1_MBP
            && bar.bar_type.is_externally_aggregated()
            && bar.bar_type.spec().price_type != PriceType::Mark
        {
            anyhow::ensure!(
                bar.bar_type.spec().is_time_aggregated(),
                "Bar execution requires time-aggregated bars, received {}",
                bar.bar_type,
            );
        }

        self.pre_process_modules(|| Data::from(bar))?;
        self.dispatch_market_data(bar.instrument_id(), |matching_engine| {
            matching_engine.process_bar(&bar);
            Ok(())
        })
    }

    /// Processes an instrument status update.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or matching engine processing fails.
    pub fn process_instrument_status(&mut self, status: InstrumentStatus) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(status))?;
        self.dispatch_market_data(status.instrument_id, |matching_engine| {
            matching_engine.process_status(status.action);
            Ok(())
        })
    }

    /// Processes an instrument close event.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing, matching engine processing, or option
    /// variation settlement fails.
    pub fn process_instrument_close(&mut self, close: InstrumentClose) -> anyhow::Result<()> {
        self.pre_process_modules(|| Data::from(close))?;
        let mut accepted = false;
        self.dispatch_market_data(close.instrument_id, |matching_engine| {
            accepted = matching_engine.process_instrument_close(close);
            Ok(())
        })?;

        if !accepted {
            return Ok(());
        }

        self.process_futures_close(close)?;

        // A delayed expiry notice can refer to an earlier backfill
        if close.close_type == InstrumentCloseType::ContractExpired
            && let Some(engine) = self.matching_engines.get_mut(&close.instrument_id)
            && let Some(id) = engine.futures_exercise_underlying()
            && let Some(mark) = self.exercise_settlements.get(&(id, close.ts_event))
            && mark.ts_init <= close.ts_init
        {
            engine.retry_option_exercise(*mark);
        }

        if let Some(instrument) = self.instruments.get(&close.instrument_id)
            && instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
        {
            match close.close_type {
                InstrumentCloseType::Settlement => {
                    if instrument
                        .expiration_ns()
                        .filter(|ts| !ts.is_zero())
                        .is_none_or(|ts| close.ts_init < ts)
                        && self
                            .cache
                            .borrow()
                            .instrument_expiry_close(&close.instrument_id)
                            .is_none_or(|expiry| close.ts_init < expiry.ts_init)
                    {
                        self.settle_option_variation(close)?;
                    }

                    return Ok(());
                }
                InstrumentCloseType::ContractExpired => {
                    self.cache.borrow_mut().cache_instrument_close(close);
                    self.option_variation_expirations
                        .retain(|(_, id)| *id != close.instrument_id);
                    self.option_variation_expirations
                        .insert((close.ts_init, close.instrument_id));
                }
                InstrumentCloseType::EndOfSession => (),
            }
        }

        Ok(())
    }

    pub(crate) fn process_futures_close(&mut self, close: InstrumentClose) -> anyhow::Result<()> {
        if !self.use_futures_settlement_for_exercise {
            return Ok(());
        }

        let id = close.instrument_id;

        if !matches!(
            self.cache.borrow().instrument(&id),
            Some(InstrumentAny::FuturesContract(_))
        ) || !self
            .matching_engines
            .values()
            .any(|engine| engine.futures_exercise_underlying() == Some(id))
        {
            return Ok(());
        }

        let mut cache = self.cache.borrow_mut();

        let expired = cache.instrument_expiry_close(&id).is_some();

        if close.close_type == InstrumentCloseType::ContractExpired {
            if !expired {
                cache.cache_instrument_close(close);
            }
            return Ok(());
        }

        if close.close_type != InstrumentCloseType::Settlement {
            return Ok(());
        }

        if close.ts_event > close.ts_init || close.close_price.is_sentinel() {
            log::warn!("Ignoring invalid futures settlement {close}");
            return Ok(());
        }

        // A later expiry notice can select a backfill older than the latest cached report.
        // Keep the terminal close intact so a settlement cannot reopen delivery.
        let key = (id, close.ts_event);
        let latest = cache.instrument_close(&id);

        if let Some(prior) = self.exercise_settlements.get(&key).or(latest)
            && prior.close_type == InstrumentCloseType::Settlement
            && prior.ts_event == close.ts_event
        {
            anyhow::ensure!(
                prior.close_price == close.close_price,
                "Conflicting futures settlement prices for {id} at {}",
                close.ts_event
            );
        } else if !expired && latest.is_none_or(|prior| prior.ts_event <= close.ts_event) {
            cache.cache_instrument_close(close);
        }

        self.exercise_settlements.insert(key, close);

        // Only open positions can be waiting for exercise, even in a large option chain
        let ids: BTreeSet<_> = cache
            .positions_open_refs(Some(&self.id), None, None, None, None)
            .iter()
            .map(|position| position.instrument_id)
            .collect();
        drop(cache);

        for id in ids {
            if let Some(engine) = self.matching_engines.get_mut(&id) {
                engine.retry_option_exercise(close);
            }
        }

        Ok(())
    }

    pub(crate) fn option_variation_due(&self, ts_now: UnixNanos) -> bool {
        self.option_variation_expirations
            .first()
            .is_some_and(|(expiration, _)| *expiration <= ts_now)
    }

    pub(crate) fn settle_expired_option_variations(
        &mut self,
        ts_now: UnixNanos,
    ) -> anyhow::Result<()> {
        if !self.option_variation_due(ts_now) {
            return Ok(());
        }

        let expired: Vec<_> = self
            .option_variation_expirations
            .iter()
            .copied()
            .take_while(|(expiration, _)| *expiration <= ts_now)
            .filter(|(_, id)| self.matching_engines[id].is_expiration_processed())
            .collect();

        for (expiration, instrument_id) in expired {
            let option = &self.instruments[&instrument_id];
            let price = Price::zero(option.price_precision());

            let close = InstrumentClose::new(
                instrument_id,
                price,
                InstrumentCloseType::ContractExpired,
                ts_now,
                ts_now,
            );

            self.settle_option_variation(close)?;
            self.option_variation_expirations
                .remove(&(expiration, instrument_id));
        }

        Ok(())
    }

    fn settle_option_variation(&self, close: InstrumentClose) -> anyhow::Result<()> {
        let instrument_id = close.instrument_id;
        let instrument = &self.instruments[&instrument_id];

        let client = self.exec_client.as_ref().ok_or_else(|| {
            anyhow::anyhow!("No execution client for option clearing of {instrument_id}")
        })?;

        let account_id = client.account_id();

        let states = {
            let mut cache = self.cache.borrow_mut();
            let accounts = prepare_option_clearing(&cache, account_id, instrument, close)?;
            let mut states = Vec::new();

            for (account, state) in accounts {
                if let Some(state) = state {
                    cache.update_account_owned(account)?;
                    states.push(state);
                } else {
                    cache.cache_account_owned(account);
                }
            }

            states
        };

        let endpoint = MessagingSwitchboard::portfolio_update_account();
        for state in states {
            msgbus::send_account_state(endpoint, &state);
        }

        Ok(())
    }

    fn dispatch_market_data(
        &mut self,
        instrument_id: InstrumentId,
        process: impl FnOnce(&mut OrderMatchingEngine) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if !self.matching_engines.contains_key(&instrument_id) {
            let instrument = {
                let cache = self.cache.as_ref().borrow();
                cache.instrument(&instrument_id).cloned()
            };

            if let Some(instrument) = instrument {
                self.add_instrument(instrument)?;
            } else {
                anyhow::bail!("No matching engine found for instrument {instrument_id}");
            }
        }

        if let Some(matching_engine) = self.matching_engines.get_mut(&instrument_id) {
            process(matching_engine)?;
        } else {
            anyhow::bail!("Matching engine should be initialized");
        }

        self.drain_oto_commands();
        Ok(())
    }

    /// Processes a funding rate update.
    ///
    /// Returns the funding boundary timestamp when the engine should schedule a settlement.
    ///
    /// # Errors
    ///
    /// Returns an error if module pre-processing or funding settlement fails.
    pub fn process_funding_rate(
        &mut self,
        funding_rate: FundingRateUpdate,
    ) -> anyhow::Result<Option<UnixNanos>> {
        let replay_ts = self.clock.borrow().timestamp_ns();
        let instrument_id = funding_rate.instrument_id;
        let boundary = Self::funding_boundary(&funding_rate);
        let next_boundary = self.queue_funding_rate(funding_rate)?;

        if let Some(boundary) = boundary
            && boundary <= replay_ts
        {
            self.process_funding_settlement(instrument_id, boundary)?;
            return Ok(None);
        }

        Ok(next_boundary)
    }

    pub(crate) fn process_funding_rate_deferred(
        &mut self,
        funding_rate: FundingRateUpdate,
        replay_ts: UnixNanos,
    ) -> anyhow::Result<Option<UnixNanos>> {
        self.queue_funding_rate(funding_rate)?;
        Ok(self
            .next_funding_boundary()
            .filter(|boundary| *boundary > replay_ts))
    }

    fn queue_funding_rate(
        &mut self,
        funding_rate: FundingRateUpdate,
    ) -> anyhow::Result<Option<UnixNanos>> {
        self.pre_process_modules(|| Data::from(funding_rate))?;

        let Some(boundary) = Self::funding_boundary(&funding_rate) else {
            log::debug!(
                "Funding rate update for {} does not define a settlement boundary",
                funding_rate.instrument_id
            );
            return Ok(None);
        };

        let key = (boundary, funding_rate.instrument_id);
        if !self.funding_settlements.contains(&key) {
            self.pending_funding_rates.insert(key, funding_rate);
        }
        Ok(Some(boundary))
    }

    /// Processes a scheduled funding settlement for the instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if a prior simulation module failure requires reset.
    pub fn process_funding_settlement(
        &mut self,
        instrument_id: InstrumentId,
        ts_event: UnixNanos,
    ) -> anyhow::Result<()> {
        self.check_callback_error()?;
        let key = (ts_event, instrument_id);
        let Some(funding_rate) = self.pending_funding_rates.remove(&key) else {
            return Ok(());
        };

        if !self.settle_funding_rate(&funding_rate, ts_event) {
            self.pending_funding_rates.insert(key, funding_rate);
        }
        Ok(())
    }

    #[must_use]
    pub(crate) fn funding_boundaries_due(
        &self,
        replay_ts: UnixNanos,
    ) -> Vec<(UnixNanos, InstrumentId)> {
        self.pending_funding_rates
            .keys()
            .copied()
            .take_while(|(boundary, _)| *boundary <= replay_ts)
            .collect()
    }

    pub(crate) fn settle_funding_boundary(
        &mut self,
        boundary: UnixNanos,
        instrument_id: InstrumentId,
    ) -> bool {
        let key = (boundary, instrument_id);
        let Some(funding_rate) = self.pending_funding_rates.remove(&key) else {
            return true;
        };

        if self.settle_funding_rate(&funding_rate, boundary) {
            true
        } else {
            self.pending_funding_rates.insert(key, funding_rate);
            false
        }
    }

    #[must_use]
    pub(crate) fn next_funding_boundary(&self) -> Option<UnixNanos> {
        self.pending_funding_rates
            .first_key_value()
            .map(|((boundary, _), _)| *boundary)
    }

    fn settle_funding_rate(
        &mut self,
        funding_rate: &FundingRateUpdate,
        ts_event: UnixNanos,
    ) -> bool {
        let settlement_key = (ts_event, funding_rate.instrument_id);
        if self.funding_settlements.contains(&settlement_key) {
            return true;
        }

        let Some(exec_client) = &self.exec_client else {
            log::warn!(
                "Cannot settle funding for {}: execution client is not registered",
                funding_rate.instrument_id
            );
            return false;
        };
        let account_id = exec_client.account_id();
        let account_venue = exec_client.venue();

        if !self.prepare_funding_instrument(funding_rate.instrument_id) {
            return false;
        }

        // Snapshots without history: valuation reads only position state, and the snapshot is the
        // rollback point if settlement fails after the cached positions are adjusted in place
        let open_positions: Vec<Position> = {
            let cache = self.cache.borrow();
            cache
                .positions_open(
                    Some(&self.id),
                    Some(&funding_rate.instrument_id),
                    None,
                    Some(&account_id),
                    None,
                )
                .into_iter()
                .map(|position| position.clone_without_events())
                .collect()
        };

        if open_positions.is_empty() {
            self.funding_settlements.insert(settlement_key);
            return true;
        }

        let Some(settlement_price) = self.funding_settlement_price(funding_rate.instrument_id)
        else {
            log::warn!(
                "Cannot settle funding for {}: no mark price or top-of-book price",
                funding_rate.instrument_id
            );
            return false;
        };

        let settlement_currency = open_positions[0].settlement_currency;

        let Some(FundingValuation {
            positions: valued_positions,
            mut account_adjustments,
        }) = value_funding_positions(
            funding_rate,
            settlement_price,
            open_positions,
            settlement_currency,
        )
        else {
            return false;
        };

        if !self.validate_funding_account_adjustments(
            funding_rate.instrument_id,
            account_venue,
            &mut account_adjustments,
        ) {
            return false;
        }

        let ts_init = self.clock.borrow().timestamp_ns();
        let settlement = FundingSettlement::new(
            msgbus::get_message_bus().borrow().trader_id,
            funding_rate.instrument_id,
            account_id,
            funding_rate.rate,
            settlement_price,
            settlement_currency,
            UUID4::new(),
            ts_event,
            ts_init,
        );
        let mut adjusted_positions = Vec::with_capacity(valued_positions.len());
        for (original, pnl_change) in valued_positions {
            let adjustment = PositionAdjusted::new(
                settlement.trader_id,
                original.strategy_id,
                original.instrument_id,
                original.id,
                original.account_id,
                PositionAdjustmentType::Funding,
                None,
                Some(pnl_change),
                Some(Ustr::from(&format!(
                    "funding_settlement:{}",
                    settlement.event_id
                ))),
                UUID4::new(),
                settlement.ts_event,
                settlement.ts_init,
            );
            adjusted_positions.push((original, adjustment));
        }

        if !self.apply_funding_adjustments(&adjusted_positions, &account_adjustments) {
            return false;
        }

        self.funding_settlements.insert(settlement_key);
        let settlement_topic = switchboard::get_funding_settlement_topic(settlement.instrument_id);
        msgbus::publish_any(settlement_topic, &settlement);

        for (_, adjustment) in adjusted_positions {
            let strategy_id = adjustment.strategy_id;
            let event = PositionEvent::PositionAdjusted(adjustment);
            let topic = switchboard::get_event_position_topic(strategy_id);
            msgbus::publish_position_event(topic, &event);
        }

        true
    }

    fn prepare_funding_instrument(&mut self, instrument_id: InstrumentId) -> bool {
        if self.matching_engines.contains_key(&instrument_id) {
            return true;
        }

        let instrument = {
            let cache = self.cache.as_ref().borrow();
            cache.instrument(&instrument_id).cloned()
        };

        let Some(instrument) = instrument else {
            log::warn!(
                "Cannot settle funding for {instrument_id}: no matching engine or instrument"
            );
            return false;
        };

        if let Err(e) = self.add_instrument(instrument) {
            log::error!("Cannot settle funding for {instrument_id}: failed to add instrument: {e}");
            return false;
        }

        true
    }

    fn validate_funding_account_adjustments(
        &self,
        instrument_id: InstrumentId,
        account_venue: Venue,
        account_adjustments: &mut [Money],
    ) -> bool {
        if self.frozen_account {
            return true;
        }

        let cache = self.cache.borrow();

        let Some(account) = cache.account_for_venue(&account_venue) else {
            log::error!("Cannot settle funding: no account for venue {account_venue}");
            return false;
        };

        // A single-currency account holds only its base currency, so the cash
        // adjustment is converted there; position PnL keeps the settlement currency
        if let Some(base_currency) = account.base_currency() {
            for adjustment in account_adjustments.iter_mut() {
                if adjustment.currency == base_currency {
                    continue;
                }

                let Some(converted) = convert_funding_adjustment(
                    &cache,
                    instrument_id,
                    account_venue,
                    base_currency,
                    *adjustment,
                ) else {
                    return false;
                };

                *adjustment = converted;
            }
        }

        for adjustment in account_adjustments.iter() {
            let Some(balance) = account.balance(Some(adjustment.currency)) else {
                log::error!(
                    "Cannot settle funding: no account balance for currency {}",
                    adjustment.currency
                );
                return false;
            };

            if balance.total.checked_add(*adjustment).is_none()
                || balance.free.checked_add(*adjustment).is_none()
            {
                log::error!(
                    "Cannot settle funding: {} account adjustment exceeds Money bounds",
                    adjustment.currency
                );
                return false;
            }
        }

        true
    }

    fn apply_funding_adjustments(
        &self,
        adjusted_positions: &[(Position, PositionAdjusted)],
        account_adjustments: &[Money],
    ) -> bool {
        {
            let mut cache = self.cache.borrow_mut();

            for (index, (original, adjustment)) in adjusted_positions.iter().enumerate() {
                if let Err(e) = cache.update_position_from_adjustment(original.id, *adjustment) {
                    log::error!(
                        "Cannot update position {} after funding settlement: {e}",
                        original.id
                    );

                    // Include the failing position in case its adjustment was applied before
                    // a backing integrity check rejected it.
                    revert_funding_adjustments(
                        &mut cache,
                        &adjusted_positions[..=index],
                        "funding settlement",
                    );
                    return false;
                }
            }
        }

        for adjustment in account_adjustments {
            if !self.adjust_account_balance(*adjustment, true) {
                let mut cache = self.cache.borrow_mut();
                revert_funding_adjustments(&mut cache, adjusted_positions, "account adjustment");
                return false;
            }
        }

        true
    }

    fn funding_settlement_price(&self, instrument_id: InstrumentId) -> Option<Price> {
        if let Some(mark_price) = self.cache.borrow().mark_price(&instrument_id) {
            return Some(mark_price.value);
        }

        let bid = self.best_bid_price(instrument_id)?;
        let ask = self.best_ask_price(instrument_id)?;
        let midpoint = (bid.as_decimal() + ask.as_decimal()) / Decimal::from(2);
        Price::from_decimal_dp(midpoint, bid.precision.max(ask.precision)).ok()
    }

    fn is_interval_funding_boundary(funding_rate: &FundingRateUpdate) -> bool {
        let Some(interval_mins) = funding_rate.interval else {
            return false;
        };
        let Ok(interval) = DurationNanos::try_from_mins(u64::from(interval_mins)) else {
            return false;
        };

        !interval.is_zero() && funding_rate.ts_event.floor(interval) == funding_rate.ts_event
    }

    fn funding_boundary(funding_rate: &FundingRateUpdate) -> Option<UnixNanos> {
        funding_rate.next_funding_ns.or_else(|| {
            Self::is_interval_funding_boundary(funding_rate).then_some(funding_rate.ts_event)
        })
    }

    /// Advances the exchange clock and processes all pending inflight and queued trading commands
    /// up to `ts_now`.
    ///
    /// Does nothing while a callback failure is latched, until [`Self::reset`] clears it.
    /// [`Self::process_modules`] returns the latched error.
    ///
    /// # Panics
    ///
    /// Panics if the exchange clock is not a [`VirtualClock`] or popping an inflight command fails
    /// during processing.
    pub fn process(&mut self, ts_now: UnixNanos) {
        self.process_commands(ts_now, SettlementScope::All);
    }

    pub(crate) fn process_for_scope(&mut self, ts_now: UnixNanos, scope: SettlementScope) {
        self.process_commands(ts_now, scope);
    }

    fn process_commands(&mut self, ts_now: UnixNanos, scope: SettlementScope) {
        if self.callback_error.is_some() {
            return;
        }

        self.set_clock_time(ts_now);

        let mut deferred = Vec::new();
        let mut processed_timestamps = BTreeSet::new();

        while let Some(inflight) = self.inflight_queue.peek() {
            if inflight.timestamp > ts_now {
                break;
            }
            let inflight = self.inflight_queue.pop().unwrap();

            if !inflight.matches_scope(ts_now, scope) {
                deferred.push(inflight);
                continue;
            }

            processed_timestamps.insert(inflight.timestamp);
            self.message_queue.push_back(inflight.command);
        }

        let deferred_timestamps: BTreeSet<_> =
            deferred.iter().map(|inflight| inflight.timestamp).collect();
        self.inflight_queue.extend(deferred);

        for timestamp in processed_timestamps.difference(&deferred_timestamps) {
            self.inflight_counter.remove(timestamp);
        }

        while let Some(command) = self.message_queue.pop_front() {
            self.process_trading_command(command);
        }
    }

    /// Runs all simulation modules for the given timestamp.
    ///
    /// Must be called once per time step after all command queues have fully
    /// settled, not inside the settle loop.
    ///
    /// # Errors
    ///
    /// Returns an error if a latency model or simulation module fails.
    /// The exchange retains the failure and rejects further processing until reset.
    pub fn process_modules(&mut self, ts_now: UnixNanos) -> anyhow::Result<()> {
        self.check_callback_error()?;

        if self.frozen_account || self.exec_client.is_none() {
            return Ok(());
        }

        let results = {
            let cache = self.cache.borrow();
            let ctx = ExchangeContext {
                venue: self.id,
                base_currency: self.base_currency,
                instruments: &self.instruments,
                matching_engines: &self.matching_engines,
                cache: &cache,
            };
            self.modules
                .iter()
                .enumerate()
                .map(|(module_index, module)| {
                    module
                        .process(ts_now, &ctx)
                        .map(|result| (module_index, result))
                        .map_err(|e| (module_index, e))
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let results = match results {
            Ok(results) => results,
            Err((module_index, error)) => {
                return Err(self.store_module_error(module_index, "process", &error));
            }
        };

        for (module_index, result) in results {
            if let SimulationModuleResult::Completed(adjustments) = result {
                let outcomes = adjustments
                    .into_iter()
                    .map(|adjustment| match self.try_adjust_account(adjustment) {
                        Ok(()) => AccountAdjustmentOutcome::Applied,
                        Err(e) => AccountAdjustmentOutcome::Failed(e),
                    })
                    .collect::<Vec<_>>();

                if let Err(e) = self.modules[module_index].acknowledge(&outcomes) {
                    return Err(self.store_module_error(module_index, "acknowledge", &e));
                }
            }
        }
        Ok(())
    }

    /// Resets the exchange to its initial state.
    ///
    /// # Errors
    ///
    /// Returns an error if a module or fill model cannot reset, or if an instrument cannot be
    /// restored.
    pub fn reset(&mut self) -> anyhow::Result<()> {
        if !self.account_at_starting_balances() {
            self.generate_fresh_account_state();
        }

        let mut callback_error = None;

        for (module_index, module) in self.modules.iter().enumerate() {
            if let Err(e) = module.reset()
                && callback_error.is_none()
            {
                callback_error = Some(format!(
                    "Simulation module {module_index} reset failed: {e:#}"
                ));
            }
        }

        for (instrument_id, matching_engine) in &mut self.matching_engines {
            matching_engine.reset();

            if let Some(instrument) = self.initial_instruments.get(instrument_id) {
                if let Err(e) = self.cache.borrow_mut().add_instrument(instrument.clone()) {
                    callback_error.get_or_insert_with(|| e.to_string());
                    continue;
                }

                matching_engine.update_instrument(instrument.clone())?;
                self.instruments.insert(*instrument_id, instrument.clone());
            }
        }

        self.pending_funding_rates.clear();
        self.funding_settlements.clear();
        self.exercise_settlements.clear();
        self.option_variation_expirations = self
            .instruments
            .values()
            .filter(|instrument| {
                instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
            })
            .filter_map(|instrument| {
                instrument
                    .expiration_ns()
                    .filter(|ts| !ts.is_zero())
                    .map(|ts| (ts, instrument.id()))
            })
            .collect();

        if let Some(account_id) = self.exec_client.as_ref().map(|client| client.account_id()) {
            let mut cache = self.cache.borrow_mut();
            if let Some(mut account) = cache.account_mut(&account_id)
                && let AccountAny::Margin(margin) = &mut *account
            {
                margin.initialize_option_variations();
            }
        }

        self.message_queue.clear();
        self.inflight_queue.clear();
        self.inflight_orders.clear();
        self.inflight_counter.clear();

        log::info!("Resetting exchange state");
        self.callback_error = callback_error;
        let fill_reset = self.fill_model.reset();
        self.check_callback_error().and(fill_reset)
    }

    pub(crate) fn retain_instruments(&mut self, keep: impl Fn(&InstrumentId) -> bool) {
        self.instruments.retain(|id, _| keep(id));
        self.initial_instruments.retain(|id, _| keep(id));
        self.matching_engines.retain(|id, _| keep(id));
        self.option_variation_expirations.retain(|(_, id)| keep(id));
        self.last_raw_id = self
            .matching_engines
            .last()
            .map_or(0, |(_, engine)| engine.raw_id);
    }

    /// Logs diagnostic information from all simulation modules.
    ///
    /// # Errors
    ///
    /// Returns an error if a simulation module cannot produce its diagnostics.
    pub fn log_diagnostics(&self) -> anyhow::Result<()> {
        for (module_index, module) in self.modules.iter().enumerate() {
            module.log_diagnostics().map_err(|e| {
                anyhow::anyhow!("Simulation module {module_index} log_diagnostics failed: {e:#}")
            })?;
        }
        Ok(())
    }

    /// Checks if any margin accounts have breached maintenance margin and liquidates open
    /// positions when the trigger threshold is met.
    ///
    /// Liquidation is scoped to the breached settlement currency: only positions whose
    /// instrument settles in the same currency as the breached margin account are closed.
    /// Positions settled in other currencies remain open, isolating the liquidation to
    /// the currency whose equity fell below the maintenance threshold.
    ///
    /// > **Note**: A future `cross_margin_mode` venue configuration could extend this to
    /// > liquidate all positions across all settlement currencies simultaneously.
    ///
    /// # Errors
    ///
    /// Returns an error if a balance, maintenance margin, or PnL exceeds the supported
    /// precision or if the fixed-point equity calculation overflows.
    /// The check runs before sending liquidation orders.
    pub fn process_liquidations(&mut self, ts_now: UnixNanos) -> anyhow::Result<()> {
        if let Some(plan) = self.plan_liquidations()? {
            self.execute_liquidations(plan, ts_now);
        }

        Ok(())
    }

    #[allow(
        clippy::useless_conversion,
        reason = "i128::from widens MoneyRaw in standard-precision builds"
    )]
    pub(crate) fn plan_liquidations(&self) -> anyhow::Result<Option<LiquidationPlan>> {
        let Some(ratio) = &self.liquidation_trigger_ratio else {
            return Ok(None);
        };

        if self.frozen_account {
            return Ok(None);
        }

        let account = {
            let cache = self.cache.borrow();
            cache.account_for_venue_owned(&self.id)
        };

        let Some(AccountAny::Margin(margin_account)) = account else {
            return Ok(None);
        };
        let account_id = margin_account.id();

        let currencies: Vec<Currency> = margin_account.currencies();

        let open_positions: Vec<Position> = {
            let cache = self.cache.borrow();
            cache
                .positions_open(None, None, None, Some(&account_id), None)
                .into_iter()
                .map(|p| p.cloned())
                .collect()
        };

        // Pre-bucket position indices by settlement currency to avoid repeated full scans.
        let mut positions_by_currency: AHashMap<Currency, Vec<usize>> = AHashMap::new();
        for (i, p) in open_positions.iter().enumerate() {
            positions_by_currency
                .entry(p.settlement_currency)
                .or_default()
                .push(i);
        }

        let mut triggers = Vec::new();

        for currency in currencies {
            let Some(indices) = positions_by_currency.get(&currency) else {
                continue;
            };

            let Some(balance) = margin_account.balance(Some(currency)) else {
                continue;
            };

            // The precision checks keep balance, PnL, and margin on the same raw scale
            check_float_precision(currency.precision.max(balance.total.currency.precision))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Cannot check liquidation balance for {account_id} ({currency}): {e}"
                    )
                })?;

            let adjustment = {
                let cache = self.cache.borrow();
                liquidation_equity_adjustment(
                    &cache,
                    &margin_account,
                    currency,
                    &open_positions,
                    indices,
                )?
            };

            let Some(adjustment) = adjustment else {
                continue; // defer until all positions are priced
            };

            let equity = i128::from(balance.total.raw()).checked_add(adjustment).ok_or_else(|| {
                anyhow::anyhow!("Cannot calculate liquidation equity for {account_id} ({currency}): overflow")
            })?;

            for margin in margin_account.margins_in(currency) {
                check_float_precision(margin.maintenance.currency.precision).map_err(|e| {
                    let margin_source = margin.instrument_id.map_or_else(
                        || account_id.to_string(),
                        |id| id.to_string(),
                    );
                    anyhow::anyhow!(
                        "Cannot check liquidation maintenance margin for {margin_source} ({currency}): {e}"
                    )
                })?;
            }

            let maintenance = i128::from(margin_account.total_maintenance_margin(currency).raw());
            if maintenance == 0 || !ratio.breached(equity, maintenance) {
                continue;
            }

            triggers.push(LiquidationTrigger {
                currency,
                equity,
                maintenance,
            });
        }

        Ok(Some(LiquidationPlan {
            account_id,
            ratio: ratio.value,
            triggers,
        }))
    }

    pub(crate) fn execute_liquidations(&mut self, plan: LiquidationPlan, ts_now: UnixNanos) {
        for trigger in plan.triggers {
            log::warn!(
                "LIQUIDATION triggered for account {} currency {}: equity={:.4}, maintenance={:.4}, ratio={}",
                plan.account_id,
                trigger.currency,
                fixed_i128_to_f64(trigger.equity),
                fixed_i128_to_f64(trigger.maintenance),
                plan.ratio,
            );

            for matching_engine in self.matching_engines.values_mut() {
                matching_engine.liquidate_open_positions(
                    ts_now,
                    self.liquidation_cancel_open_orders,
                    trigger.currency,
                );
            }
        }

        self.drain_oto_commands();
    }

    fn process_trading_command(&mut self, command: TradingCommand) {
        self.inflight_orders.remove(&command);
        let instrument_id = command.instrument_id();
        assert!(
            self.matching_engines.contains_key(&instrument_id),
            "Matching engine not found for instrument {instrument_id}",
        );

        let Some(command) = self.normalize_trading_command(command) else {
            return;
        };

        let account_id = if let Some(exec_client) = &self.exec_client {
            exec_client.account_id()
        } else {
            panic!("Execution client should be initialized");
        };

        if let TradingCommand::SubmitOrderList(ref command) = command {
            self.process_order_list(command, account_id);

            self.drain_oto_commands();
            return;
        }

        if let Some(matching_engine) = self.matching_engines.get_mut(&instrument_id) {
            match command {
                TradingCommand::SubmitOrder(command) => {
                    let mut order = self
                        .cache
                        .borrow()
                        .order(&command.client_order_id)
                        .map(|o| o.clone())
                        .expect("Order must exist in cache");
                    matching_engine.process_order_with_causation(
                        &mut order,
                        account_id,
                        Some(command.command_id),
                    );
                }
                TradingCommand::ModifyOrder(ref command) => {
                    matching_engine.process_modify(command, account_id);
                }
                TradingCommand::ModifyOrders(ref command) => {
                    matching_engine.process_batch_modify(command, account_id);
                }
                TradingCommand::CancelOrder(ref command) => {
                    matching_engine.process_cancel(command, account_id);
                }
                TradingCommand::CancelOrders(ref command) => {
                    matching_engine.process_batch_cancel(command, account_id);
                }
                TradingCommand::CancelAllOrders(ref command) => {
                    matching_engine.process_cancel_all(command, account_id);
                }
                _ => {}
            }
        } else {
            panic!("Matching engine not found for instrument {instrument_id}");
        }

        self.drain_oto_commands();
    }

    fn normalize_trading_command(&self, command: TradingCommand) -> Option<TradingCommand> {
        match command {
            TradingCommand::ModifyOrder(ref command)
                if self.process_modify_submitted_order(command) =>
            {
                None
            }
            TradingCommand::ModifyOrders(mut command) => {
                command
                    .modifies
                    .retain(|modify| !self.process_modify_submitted_order(modify));

                if command.modifies.is_empty() {
                    return None;
                }

                Some(TradingCommand::ModifyOrders(command))
            }
            command => Some(command),
        }
    }

    fn process_order_list(&mut self, command: &SubmitOrderList, account_id: AccountId) {
        let mut orders: Vec<OrderAny> = self
            .cache
            .borrow()
            .orders_for_ids(&command.order_list.client_order_ids, command);

        for order in &mut orders {
            let order_instrument_id = order.instrument_id();
            if let Some(matching_engine) = self.matching_engines.get_mut(&order_instrument_id) {
                matching_engine.process_order_with_causation(
                    order,
                    account_id,
                    Some(command.command_id),
                );
            } else {
                panic!("Matching engine not found for instrument {order_instrument_id}");
            }
        }
    }

    fn drain_oto_commands(&mut self) {
        while let Some(command) = self.matching_orders.pop_command() {
            let instrument_id = command.instrument_id();
            if let Some(engine) = self.matching_engines.get_mut(&instrument_id) {
                engine.process_oto_command(&command);
            } else {
                log::error!("Cannot process OTO action: no matching engine for {instrument_id}");
            }

            if let OtoCommand::Release {
                parent_quantity: Some(quantity),
                parent_order_id,
                parent_instrument_id,
                causation_id,
                ..
            } = command
                && !self.matching_orders.has_pending_oto_resize(parent_order_id)
                && let Some(engine) = self.matching_engines.get_mut(&parent_instrument_id)
            {
                engine.process_oto_resize_with_causation(parent_order_id, quantity, causation_id);
            }
        }
    }

    fn process_modify_submitted_order(&self, command: &ModifyOrder) -> bool {
        let Some(order) = self
            .cache
            .borrow()
            .order(&command.client_order_id)
            .map(|o| o.clone())
        else {
            return false;
        };

        let modifies_submitted_order = matches!(order.status(), OrderStatus::Submitted)
            || (matches!(order.status(), OrderStatus::PendingUpdate)
                && order
                    .previous_status()
                    .is_some_and(|status| matches!(status, OrderStatus::Submitted)));

        if !modifies_submitted_order {
            return false;
        }

        self.generate_order_updated(
            &order,
            command.quantity.unwrap_or_else(|| order.quantity()),
            command.price.or_else(|| order.price()),
            command.trigger_price.or_else(|| order.trigger_price()),
            Some(command.command_id),
        );
        true
    }

    fn generate_order_updated(
        &self,
        order: &OrderAny,
        quantity: Quantity,
        price: Option<Price>,
        trigger_price: Option<Price>,
        causation_id: Option<UUID4>,
    ) {
        let ts_now = self.clock.borrow().timestamp_ns();

        let updated = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            quantity,
            UUID4::new(),
            ts_now,
            ts_now,
            false,
            order.venue_order_id(),
            order.account_id(),
            price,
            trigger_price,
            None,
            order.is_quote_quantity(),
            causation_id,
        );

        self.dispatch_order_event(OrderEventAny::Updated(updated));
    }

    fn dispatch_order_event(&self, event: OrderEventAny) {
        if let Some(handler) = &self.event_handler {
            handler(event);
        } else {
            msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
        }
    }

    fn account_at_starting_balances(&self) -> bool {
        let Some(account) = self.get_account() else {
            return false;
        };

        let balances = account.balances();

        for starting in &self.starting_balances {
            let Some(balance) = balances.get(&starting.currency) else {
                return false;
            };

            if balance.total != *starting || balance.free != *starting {
                return false;
            }
        }

        true
    }

    fn generate_fresh_account_state(&self) {
        let balances: Vec<AccountBalance> = self
            .starting_balances
            .iter()
            .map(|money| AccountBalance::new(*money, Money::zero(money.currency), *money))
            .collect();

        if let Some(exec_client) = &self.exec_client {
            let ts_event = self.clock.borrow().timestamp_ns();
            exec_client
                .generate_account_state(balances, vec![], true, ts_event, None)
                .unwrap();
        }

        let calculate_account_state = !self.frozen_account;

        if let Some(mut account) = self.get_account() {
            account.set_calculate_account_state(calculate_account_state);

            match &mut account {
                AccountAny::Margin(margin_account) => {
                    margin_account.initialize_option_variations();
                    margin_account.set_default_leverage(self.default_leverage);
                    for (instrument_id, leverage) in &self.leverages {
                        margin_account.set_leverage(*instrument_id, *leverage);
                    }

                    if let Some(model) = &self.margin_model {
                        margin_account.set_margin_model(model.clone());
                    }
                }
                AccountAny::Cash(cash_account) => {
                    cash_account.allow_borrowing = self.allow_cash_borrowing;
                }
                AccountAny::Betting(_) | AccountAny::Wallet(_) => {}
            }

            self.cache.borrow_mut().update_account(&account).unwrap();
        }
    }
}

fn prepare_option_clearing(
    cache: &Cache,
    listing_account_id: AccountId,
    instrument: &InstrumentAny,
    close: InstrumentClose,
) -> anyhow::Result<Vec<(AccountAny, Option<AccountState>)>> {
    let listing_account = cache.account_ref(&listing_account_id);

    let Some(AccountAny::Margin(listing_account)) = listing_account.as_deref() else {
        anyhow::bail!("No margin account {listing_account_id} for option clearing");
    };

    // The listing account sees every cycle, including marks before another account receives delivery
    if listing_account.option_settlement_is_duplicate(close)? {
        return Ok(Vec::new());
    }

    let mut quantities = option_clearing_quantities(cache, close)?;
    let mut accounts: Vec<_> = cache.accounts_all_refs().collect();
    accounts.sort_unstable_by_key(|account| account.id());
    let mut prepared = Vec::new();

    for account in accounts {
        let account_id = account.id();
        let quantity = quantities.remove(&account_id);

        let AccountAny::Margin(margin) = &*account else {
            anyhow::ensure!(
                quantity.is_none(),
                "Account {account_id} cannot clear options"
            );
            continue;
        };

        let recorded = margin
            .option_variation(&close.instrument_id)
            .map(OptionVariation::quantity);
        let quantity = quantity.filter(|_| margin.calculate_account_state);
        if account_id != listing_account_id && recorded.is_none() && quantity.is_none() {
            continue;
        }

        anyhow::ensure!(
            quantity.unwrap_or_default() == recorded.unwrap_or_default(),
            "Option clearing quantity mismatch for {} in account {account_id}: ledger {recorded:?}, positions {quantity:?}",
            close.instrument_id
        );
        let mut margin = margin.clone();
        let state = margin.settle_option_variation(instrument, close)?;
        prepared.push((AccountAny::Margin(margin), state));
    }

    anyhow::ensure!(
        quantities.is_empty(),
        "Missing position owner for option clearing of {}",
        close.instrument_id
    );
    Ok(prepared)
}

fn option_clearing_quantities(
    cache: &Cache,
    close: InstrumentClose,
) -> anyhow::Result<AHashMap<AccountId, Decimal>> {
    let instrument_id = close.instrument_id;
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    anyhow::ensure!(
        close.close_type != InstrumentCloseType::ContractExpired || positions.is_empty(),
        "Cannot clear final option variation for {instrument_id} before all expiry fills apply"
    );

    let mut quantities = AHashMap::<_, Decimal>::new();
    for position in positions {
        let quantity = quantities.entry(position.account_id).or_default();
        *quantity = quantity.checked_add(position.signed_qty).ok_or_else(|| {
            anyhow::anyhow!("Option position quantity overflow for {instrument_id}")
        })?;
    }

    Ok(quantities)
}

#[derive(Clone, Copy)]
pub(crate) enum SettlementScope {
    All,
    Data(Option<InstrumentId>),
}

/// Marks the window in which order events are routed to the deferred handler, and clears
/// it on drop so an unwind cannot leave the exchange deferring every later event.
#[derive(Debug)]
struct DeferEventsGuard {
    deferring: Rc<Cell<bool>>,
}

impl DeferEventsGuard {
    fn new(deferring: Rc<Cell<bool>>) -> Self {
        deferring.set(true);
        Self { deferring }
    }
}

impl Drop for DeferEventsGuard {
    fn drop(&mut self) {
        self.deferring.set(false);
    }
}

struct FundingValuation {
    positions: Vec<(Position, Money)>,
    account_adjustments: Vec<Money>,
}

fn value_funding_positions(
    funding_rate: &FundingRateUpdate,
    settlement_price: Price,
    open_positions: Vec<Position>,
    settlement_currency: Currency,
) -> Option<FundingValuation> {
    let mut valued_positions = Vec::with_capacity(open_positions.len());
    let mut account_adjustments: AHashMap<Currency, Money> = AHashMap::new();

    for position in open_positions {
        let pnl_change = value_funding_position(
            funding_rate,
            settlement_price,
            &position,
            settlement_currency,
        )?;

        let total_adjustment =
            if let Some(current) = account_adjustments.get(&pnl_change.currency).copied() {
                let Some(total) = current.checked_add(pnl_change) else {
                    log::error!(
                        "Cannot settle funding for {}: aggregate account adjustment overflow",
                        funding_rate.instrument_id
                    );
                    return None;
                };

                total
            } else {
                pnl_change
            };

        account_adjustments.insert(pnl_change.currency, total_adjustment);
        valued_positions.push((position, pnl_change));
    }

    let mut account_adjustments = account_adjustments.into_values().collect::<Vec<_>>();
    account_adjustments.sort_unstable_by_key(|adjustment| adjustment.currency.code);

    Some(FundingValuation {
        positions: valued_positions,
        account_adjustments,
    })
}

fn value_funding_position(
    funding_rate: &FundingRateUpdate,
    settlement_price: Price,
    position: &Position,
    settlement_currency: Currency,
) -> Option<Money> {
    if position.settlement_currency != settlement_currency {
        log::error!(
            "Cannot settle funding for {}: position settlement currencies differ",
            funding_rate.instrument_id
        );
        return None;
    }

    let notional = match position.try_notional_value(settlement_price) {
        Ok(notional) => notional,
        Err(e) => {
            log::error!(
                "Cannot settle funding for position {}: invalid notional value: {e}",
                position.id
            );
            return None;
        }
    };

    let side = if position.signed_qty > Decimal::ZERO {
        -Decimal::ONE
    } else {
        Decimal::ONE
    };

    let Some(amount) = notional
        .as_decimal()
        .checked_mul(funding_rate.rate)
        .and_then(|value| value.checked_mul(side))
    else {
        log::error!(
            "Cannot settle funding for position {}: funding amount overflow",
            position.id
        );
        return None;
    };

    let pnl_change = match Money::from_decimal(amount, notional.currency) {
        Ok(money) => money,
        Err(e) => {
            log::error!(
                "Cannot settle funding for position {}: invalid funding amount: {e}",
                position.id
            );
            return None;
        }
    };

    if pnl_change.currency != settlement_currency {
        log::error!(
            "Cannot settle funding for position {}: settlement currency {} differs from funding currency {}",
            position.id,
            settlement_currency,
            pnl_change.currency
        );
        return None;
    }

    if let Some(realized) = position.realized_pnl {
        if realized.currency != pnl_change.currency {
            log::error!(
                "Cannot settle funding for position {}: realized PnL currency {} differs from funding currency {}",
                position.id,
                realized.currency,
                pnl_change.currency
            );
            return None;
        }

        if realized.checked_add(pnl_change).is_none() {
            log::error!(
                "Cannot settle funding for position {}: realized PnL overflow",
                position.id
            );
            return None;
        }
    }

    Some(pnl_change)
}

fn convert_funding_adjustment(
    cache: &Cache,
    instrument_id: InstrumentId,
    account_venue: Venue,
    base_currency: Currency,
    adjustment: Money,
) -> Option<Money> {
    let xrate = match cache.try_get_xrate(
        account_venue,
        adjustment.currency,
        base_currency,
        PriceType::Mid,
    ) {
        Ok(Some(xrate)) => xrate,
        Ok(None) => {
            log::warn!(
                "Cannot settle funding for {}: no exchange rate from {} to {base_currency}",
                instrument_id,
                adjustment.currency
            );
            return None;
        }
        Err(e) => {
            log::warn!(
                "Cannot settle funding for {}: exchange rate from {} to {base_currency}: {e}",
                instrument_id,
                adjustment.currency
            );
            return None;
        }
    };

    let Some(amount) = adjustment.as_decimal().checked_mul(xrate) else {
        log::error!("Cannot settle funding for {instrument_id}: currency conversion overflow");
        return None;
    };

    let converted = match Money::from_decimal(amount, base_currency) {
        Ok(money) => money,
        Err(e) => {
            log::error!(
                "Cannot settle funding for {instrument_id}: invalid converted adjustment: {e}"
            );
            return None;
        }
    };

    Some(converted)
}

pub(crate) struct LiquidationPlan {
    account_id: AccountId,
    ratio: f64,
    triggers: Vec<LiquidationTrigger>,
}

struct LiquidationTrigger {
    currency: Currency,
    equity: i128,
    maintenance: i128,
}

struct LiquidationRatio {
    value: f64,
    numerator: U256,
    denominator: U256,
}

impl LiquidationRatio {
    fn new(value: f64) -> anyhow::Result<Self> {
        anyhow::ensure!(
            value.is_finite() && value > 0.0,
            "Liquidation trigger ratio must be positive and finite, was {value}"
        );

        let scientific = format!("{value:e}");
        let (significand, exponent) = scientific
            .split_once('e')
            .ok_or_else(|| anyhow::anyhow!("Invalid scientific notation for ratio {value}"))?;
        let significand = significand.parse::<Decimal>()?;
        let exponent = exponent.parse::<i32>()? - i32::try_from(significand.scale())?;
        let mantissa = U256::from(significand.mantissa().unsigned_abs());
        let power = U256::from(10_u8).saturating_pow(U256::from(exponent.unsigned_abs()));
        let (numerator, denominator) = if exponent < 0 {
            (mantissa, power)
        } else {
            (mantissa.saturating_mul(power), U256::ONE)
        };

        Ok(Self {
            value,
            numerator,
            denominator,
        })
    }

    fn breached(&self, equity: i128, maintenance: i128) -> bool {
        if equity.signum() != maintenance.signum() {
            return equity < maintenance;
        }

        // Only one side can saturate. The unscaled side fits in 128 bits plus
        // the at most 17 decimal digits of the ratio significand.
        let equity_magnitude = U256::from(equity.unsigned_abs()).saturating_mul(self.denominator);
        let threshold = U256::from(maintenance.unsigned_abs()).saturating_mul(self.numerator);
        if equity < 0 {
            equity_magnitude >= threshold
        } else {
            equity_magnitude <= threshold
        }
    }
}

#[allow(
    clippy::useless_conversion,
    reason = "i128::from widens MoneyRaw in standard-precision builds"
)]
fn liquidation_equity_adjustment(
    cache: &Cache,
    account: &MarginAccount,
    currency: Currency,
    positions: &[Position],
    indices: &[usize],
) -> anyhow::Result<Option<i128>> {
    let mut adjustment = 0_i128;
    let mut bar_types = None;
    let mut option_positions = AHashMap::<_, Vec<_>>::new();

    for &i in indices {
        let position = &positions[i];
        if cache
            .instrument(&position.instrument_id)
            .is_some_and(|instrument| {
                instrument.premium_style() == Some(OptionPremiumStyle::FuturesStyle)
            })
        {
            if position.account_id == account.id() {
                option_positions
                    .entry(position.instrument_id)
                    .or_default()
                    .push(position);
            }

            continue;
        }

        let Some(value) = liquidation_position_value(
            cache,
            position,
            account.calculate_account_state,
            &mut bar_types,
        ) else {
            return Ok(None);
        };

        check_float_precision(value.currency.precision).map_err(|e| {
            anyhow::anyhow!(
                "Cannot check liquidation value for {} ({}, {}): {e}",
                position.id,
                position.instrument_id,
                value.currency
            )
        })?;

        adjustment = adjustment
            .checked_add(i128::from(value.raw()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot sum liquidation position values for {}: overflow",
                    position.id
                )
            })?;
    }

    let Some(option_variation) =
        liquidation_option_variation(cache, account, currency, &option_positions, &mut bar_types)?
    else {
        return Ok(None);
    };

    let adjustment = adjustment.checked_add(option_variation).ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot sum liquidation equity adjustments for {}: overflow",
            account.id()
        )
    })?;

    Ok(Some(adjustment))
}

#[allow(
    clippy::useless_conversion,
    reason = "i128::from widens MoneyRaw in standard-precision builds"
)]
fn liquidation_option_variation(
    cache: &Cache,
    account: &MarginAccount,
    currency: Currency,
    positions: &AHashMap<InstrumentId, Vec<&Position>>,
    bar_types: &mut Option<AHashMap<InstrumentId, Vec<BarType>>>,
) -> anyhow::Result<Option<i128>> {
    let mut upnl = 0_i128;

    for (instrument_id, variation) in account.option_variations() {
        let Some(instrument) = cache.instrument(&instrument_id) else {
            return Ok(None);
        };

        if instrument.settlement_currency() != currency {
            continue;
        }

        let positions = positions.get(&instrument_id).into_iter().flatten().copied();

        let Some(pnl) = variation.pending_equity(instrument, positions, |position| {
            liquidation_price(cache, &instrument_id, position.side, bar_types)
        })?
        else {
            return Ok(None);
        };

        upnl = upnl.checked_add(i128::from(pnl.raw())).ok_or_else(|| {
            anyhow::anyhow!("Cannot sum liquidation option variation for {instrument_id}: overflow")
        })?;
    }

    Ok(Some(upnl))
}

// Reverts funding adjustments applied in place, newest first, restoring and persisting each
// position from the snapshot taken before settlement
fn revert_funding_adjustments(
    cache: &mut Cache,
    adjusted: &[(Position, PositionAdjusted)],
    failed_step: &str,
) {
    for (original, _) in adjusted.iter().rev() {
        if let Err(e) = cache.revert_position_adjustment(original) {
            log::error!(
                "Cannot roll back position {} after failed {failed_step}: {e}",
                original.id
            );
        }
    }
}

// Values a position for the liquidation check with the portfolio's price fallback: mark price,
// then the side-appropriate quote, then the last trade, then the most recent bar close.
fn liquidation_position_value(
    cache: &Cache,
    position: &Position,
    calculated_account: bool,
    bar_types: &mut Option<AHashMap<InstrumentId, Vec<BarType>>>,
) -> Option<Money> {
    if position.side == PositionSide::Flat {
        return Some(Money::zero(position.settlement_currency));
    }

    let instrument_id = &position.instrument_id;

    let Some(price) = liquidation_price(cache, instrument_id, position.side, bar_types) else {
        log::warn!(
            "Cannot value {} for liquidation, no mark, quote, trade or bar for {instrument_id}",
            position.id,
        );
        return None;
    };

    let value = if calculated_account && position.instrument_class.is_premium_based() {
        position.try_notional_value(price).map(|value| {
            if position.side == PositionSide::Short {
                -value
            } else {
                value
            }
        })
    } else {
        position.try_unrealized_pnl(price).map_err(Into::into)
    };

    value
        .inspect_err(|e| {
            log::warn!("Cannot value {} for liquidation: {e}", position.id);
        })
        .ok()
}

fn liquidation_price(
    cache: &Cache,
    instrument_id: &InstrumentId,
    side: PositionSide,
    bar_types: &mut Option<AHashMap<InstrumentId, Vec<BarType>>>,
) -> Option<Price> {
    let price_type = match side {
        PositionSide::Long => PriceType::Bid,
        PositionSide::Short => PriceType::Ask,
        PositionSide::Flat => return None,
    };

    let allows_non_positive = || {
        cache
            .instrument(instrument_id)
            .is_some_and(Instrument::allows_negative_price)
    };

    let is_valid = |price: &Price| {
        !price.is_sentinel() && (price.as_decimal() > Decimal::ZERO || allows_non_positive())
    };
    let quote_price = || {
        cache.quote(instrument_id).and_then(|quote| {
            let (price, size) = match price_type {
                PriceType::Bid => (quote.bid_price, quote.bid_size),
                _ => (quote.ask_price, quote.ask_size),
            };
            (is_valid(&price) && (price.as_decimal() > Decimal::ZERO || size.is_positive()))
                .then_some(price)
        })
    };

    // Bars closing together rank in the fallback order above, then mid, then the opposite quote
    // side, then by bar type, so the choice never depends on cache iteration order.
    // In a backtest `ts_init` is the bar close for open- and close-stamped bars alike
    let bar_close = || {
        // Index once per currency valuation, before any liquidation callbacks can change the cache
        let bar_types = bar_types.get_or_insert_with(|| liquidation_bar_types(cache));
        bar_types
            .get(instrument_id)
            .into_iter()
            .flatten()
            .filter_map(|bar_type| {
                let rank = match bar_type.spec().price_type {
                    PriceType::Index => return None,
                    PriceType::Mark => 0,
                    bar_price_type if bar_price_type == price_type => 1,
                    PriceType::Last => 2,
                    PriceType::Mid => 3,
                    PriceType::Bid | PriceType::Ask => 4,
                };

                cache
                    .bar(bar_type)
                    .filter(|bar| is_valid(&bar.close))
                    .map(|bar| ((Reverse(bar.ts_init), rank, bar.bar_type), bar.close))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, close)| close)
    };

    cache
        .price(instrument_id, PriceType::Mark)
        .filter(is_valid)
        .or_else(quote_price)
        .or_else(|| cache.price(instrument_id, PriceType::Last).filter(is_valid))
        .or_else(bar_close)
}

fn liquidation_bar_types(cache: &Cache) -> AHashMap<InstrumentId, Vec<BarType>> {
    let mut by_instrument: AHashMap<InstrumentId, Vec<BarType>> = AHashMap::new();

    for source in [AggregationSource::External, AggregationSource::Internal] {
        for bar_type in cache.bar_types(None, None, source) {
            by_instrument
                .entry(bar_type.instrument_id())
                .or_default()
                .push(*bar_type);
        }
    }

    by_instrument
}

// Compares two instruments' tradable definitions on their serialized form without event
// timestamps, so every field (including free-form `info`) takes part, and a serialization
// failure compares as changed so a different definition is never accepted.
fn instrument_definitions_match(a: &InstrumentAny, b: &InstrumentAny) -> bool {
    fn normalized(instrument: &InstrumentAny) -> Option<serde_json::Value> {
        let mut value = serde_json::to_value(instrument).ok()?;

        if let Some(definition) = value
            .as_object_mut()
            .and_then(|obj| obj.values_mut().next())
            .and_then(serde_json::Value::as_object_mut)
        {
            definition.remove("ts_event");
            definition.remove("ts_init");
        }

        Some(value)
    }

    match (normalized(a), normalized(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use nautilus_common::messages::execution::{QueryAccount, QueryOrder, SubmitOrder};
    use nautilus_core::DurationNanos;
    use nautilus_execution::models::{
        fee::{FeeModelAny, MakerTakerFeeModel},
        latency::{LatencyModelHandle, StaticLatencyModel},
    };
    use nautilus_model::{
        accounts::MarginAccount,
        data::BarSpecification,
        enums::{AccountType, BarAggregation, BookType, OrderSide, OrderType},
        events::{AccountState, account::stubs::margin_account_state},
        identifiers::{ClientOrderId, StrategyId, TradeId, TraderId},
        instruments::{
            CurrencyPair, InstrumentAny,
            stubs::{audusd_sim, futures_contract_es, gbpusd_sim, option_contract_appl},
        },
        orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
        stubs::TestDefault,
        types::{
            AccountBalance,
            money::MONEY_RAW_MAX,
            price::{PRICE_ERROR, PRICE_UNDEF},
        },
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::execution_client::BacktestExecutionClient;

    #[derive(Clone, Copy)]
    enum LiquidationPriceSource {
        Mark,
        Quote,
        Trade,
        Bar,
    }

    #[rstest]
    #[case::mark(LiquidationPriceSource::Mark)]
    #[case::quote(LiquidationPriceSource::Quote)]
    #[case::trade(LiquidationPriceSource::Trade)]
    #[case::bar(LiquidationPriceSource::Bar)]
    fn test_liquidation_rejects_sentinel_prices(
        #[case] source: LiquidationPriceSource,
        #[values(
            InstrumentAny::CurrencyPair(audusd_sim()),
            InstrumentAny::FuturesContract(futures_contract_es(None, None))
        )]
        instrument: InstrumentAny,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
        #[values(Price::from_raw(PRICE_UNDEF, 0), Price::from_raw(PRICE_ERROR, 0))] sentinel: Price,
        #[values(false, true)] has_fallback: bool,
    ) {
        let mut cache = Cache::default();
        cache.add_instrument(instrument.clone()).unwrap();
        let position = liquidation_position(&instrument, side);
        let ts = UnixNanos::from(2);
        let bar_spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::External);

        if has_fallback {
            let value = match side {
                OrderSide::Buy => dec!(90),
                OrderSide::Sell => dec!(110),
            };

            let close = Price::from_decimal_dp(value, instrument.price_precision()).unwrap();

            let bar = Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::from("1"),
                ts,
                ts,
            );
            cache.add_bar(bar).unwrap();
        }

        match source {
            LiquidationPriceSource::Mark => {
                let mark = MarkPriceUpdate::new(instrument.id(), sentinel, ts, ts);
                cache.add_mark_price(mark).unwrap();
            }
            LiquidationPriceSource::Quote => {
                let valid = Price::from("100");
                let (bid, ask) = match side {
                    OrderSide::Buy => (sentinel, valid),
                    OrderSide::Sell => (valid, sentinel),
                };

                let quote = QuoteTick::new(
                    instrument.id(),
                    bid,
                    ask,
                    Quantity::from("1"),
                    Quantity::from("2"),
                    ts,
                    ts,
                );
                cache.add_quote(quote).unwrap();
            }
            LiquidationPriceSource::Trade => {
                let trade = TradeTick::new(
                    instrument.id(),
                    sentinel,
                    Quantity::from("1"),
                    AggressorSide::Sell,
                    TradeId::from("T-SENTINEL"),
                    ts,
                    ts,
                );
                cache.add_trade(trade).unwrap();
            }
            LiquidationPriceSource::Bar => {
                let invalid_spec =
                    BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
                let invalid_type =
                    BarType::new(instrument.id(), invalid_spec, AggregationSource::Internal);
                let later = UnixNanos::from(3);

                let bar = Bar::new(
                    invalid_type,
                    sentinel,
                    sentinel,
                    sentinel,
                    sentinel,
                    Quantity::from("1"),
                    later,
                    later,
                );
                cache.add_bar(bar).unwrap();
            }
        }

        let mut bar_types = None;
        let actual = liquidation_position_value(&cache, &position, false, &mut bar_types);

        let expected = has_fallback.then(|| {
            let amount = dec!(-10) * instrument.multiplier().as_decimal();
            Money::from_decimal(amount, instrument.settlement_currency()).unwrap()
        });

        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case(None)]
    #[case(Some("90.00000"))]
    fn test_liquidation_ignores_index_bar(#[case] eligible_close: Option<&str>) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let id = instrument.id();
        let mut cache = Cache::default();
        cache.add_instrument(instrument).unwrap();

        let mut add = |source, value, ts| {
            let bar_type = BarType::new(
                id,
                BarSpecification::new(1, BarAggregation::Minute, source),
                AggregationSource::External,
            );

            let price = Price::from(value);
            cache
                .add_bar(Bar::new(
                    bar_type,
                    price,
                    price,
                    price,
                    price,
                    Quantity::from(0),
                    ts,
                    ts,
                ))
                .unwrap();
        };

        if let Some(close) = eligible_close {
            add(PriceType::Mark, close, 1.into());
        }

        add(PriceType::Index, "10.00000", 2.into());

        assert_eq!(
            liquidation_price(&cache, &id, PositionSide::Long, &mut None),
            eligible_close.map(Price::from),
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_liquidation_bar_index_keeps_instruments_and_sides_separate(#[case] reverse: bool) {
        let audusd = InstrumentAny::CurrencyPair(audusd_sim());
        let gbpusd = InstrumentAny::CurrencyPair(gbpusd_sim());
        let mut cache = Cache::default();
        for instrument in [&audusd, &gbpusd] {
            cache.add_instrument(instrument.clone()).unwrap();
        }

        let ts = UnixNanos::from(2);

        for (instrument, price_type, value, source) in [
            (
                &audusd,
                PriceType::Bid,
                dec!(90),
                AggregationSource::External,
            ),
            (
                &audusd,
                PriceType::Ask,
                dec!(110),
                AggregationSource::Internal,
            ),
            (
                &gbpusd,
                PriceType::Last,
                dec!(100),
                AggregationSource::External,
            ),
        ] {
            let spec = BarSpecification::new(1, BarAggregation::Minute, price_type);
            let bar_type = BarType::new(instrument.id(), spec, source);
            let close = Price::from_decimal_dp(value, instrument.price_precision()).unwrap();

            let bar = Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::from("1"),
                ts,
                ts,
            );
            cache.add_bar(bar).unwrap();
        }

        let mut positions = [
            (liquidation_position(&audusd, OrderSide::Buy), dec!(-10)),
            (liquidation_position(&audusd, OrderSide::Sell), dec!(-10)),
            (liquidation_position(&gbpusd, OrderSide::Buy), dec!(0)),
        ];

        if reverse {
            positions.reverse();
        }

        let mut bar_types = None;
        let actual: Vec<_> = positions
            .iter()
            .map(|(position, _)| {
                liquidation_position_value(&cache, position, false, &mut bar_types)
            })
            .collect();
        let expected: Vec<_> = positions
            .iter()
            .map(|(_, amount)| Some(Money::from_decimal(*amount, Currency::USD()).unwrap()))
            .collect();

        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case::long(false, false, "2 USD")]
    #[case::hedged(true, false, "-20 USD")]
    #[case::different_account(false, true, "2 USD")]
    fn test_futures_style_liquidation_uses_pending_variation(
        #[case] hedged: bool,
        #[case] different_account: bool,
        #[case] expected: &str,
    ) {
        let mut option = option_contract_appl();
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        let instrument = option.into_any();
        let instrument_id = instrument.id();
        let mut positions = vec![liquidation_position(&instrument, OrderSide::Buy)];
        if hedged {
            positions.push(liquidation_position(&instrument, OrderSide::Sell));
        }

        let mut account = MarginAccount::new(margin_account_state(), true);
        account.initialize_option_variations();
        for position in &positions {
            account
                .record_option_variation_fill(&instrument, &position.events[0])
                .unwrap();
        }

        let clearing = InstrumentClose::new(
            instrument_id,
            Price::from("101.00"),
            InstrumentCloseType::Settlement,
            1.into(),
            1.into(),
        );

        account
            .settle_option_variation(&instrument, clearing)
            .unwrap();

        if different_account {
            let mut fill = positions[0].events[0].clone();
            fill.account_id = AccountId::from("OTHER-001");
            positions.push(Position::new(&instrument, fill));
        }

        let mut cache = Cache::default();
        cache.add_instrument(instrument).unwrap();
        let qty = Quantity::from(1);

        let (bid, ask) = if hedged {
            ("90.00", "110.00")
        } else {
            ("103.00", "104.00")
        };

        let quote = QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            qty,
            qty,
            2.into(),
            2.into(),
        );

        cache.add_quote(quote).unwrap();

        let currency = Currency::USD();
        #[allow(
            clippy::useless_conversion,
            reason = "i128::from widens MoneyRaw in standard-precision builds"
        )]
        let expected = i128::from(Money::from(expected).raw());
        let indices: Vec<_> = (0..positions.len()).collect();
        let pnl = liquidation_equity_adjustment(&cache, &account, currency, &positions, &indices)
            .unwrap();
        assert_eq!(pnl, Some(expected));
    }

    fn liquidation_position(instrument: &InstrumentAny, side: OrderSide) -> Position {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(side)
            .quantity(Quantity::from("1"))
            .build();
        let price = Price::from_decimal_dp(dec!(100), instrument.price_precision()).unwrap();
        let fill = TestOrderEventStubs::filled(
            &order,
            instrument,
            None,
            None,
            Some(price),
            None,
            None,
            None,
            None,
            None,
        );
        Position::new(instrument, fill.into())
    }

    #[rstest]
    #[case::future(false, None, OrderSide::Buy, "3 USD")]
    #[case::futures_style(true, Some(OptionPremiumStyle::FuturesStyle), OrderSide::Buy, "3 USD")]
    #[case::upfront_long(true, Some(OptionPremiumStyle::Upfront), OrderSide::Buy, "103 USD")]
    #[case::legacy_short(true, None, OrderSide::Sell, "-104 USD")]
    fn test_liquidation_equity_marks_owned_positions_listed_on_another_venue(
        #[case] option_instrument: bool,
        #[case] premium_style: Option<OptionPremiumStyle>,
        #[case] side: OrderSide,
        #[case] expected_value: &str,
    ) {
        let mut exchange = setup_exchange(Dispatch::Queued);
        let instrument_id = InstrumentId::from("DELIVERED.OTHER");

        let instrument = if option_instrument {
            let mut option = option_contract_appl();
            option.id = instrument_id;
            option.premium_style = premium_style;
            option.into_any()
        } else {
            let mut future = futures_contract_es(None, None);
            future.id = instrument_id;
            future.multiplier = Quantity::from(1);
            future.into_any()
        };

        let mut state = margin_account_state();
        state.account_id = AccountId::from("SIM-001");

        let mut account = MarginAccount::new(state, true);
        account.initialize_option_variations();
        account.update_maintenance_margin(instrument_id, Money::from("1000000 USD"));
        let mut fill = liquidation_position(&instrument, side).events.remove(0);
        fill.account_id = account.id();
        let position = Position::new(&instrument, fill);

        if premium_style == Some(OptionPremiumStyle::FuturesStyle) {
            account
                .record_option_variation_fill(&instrument, &position.events[0])
                .unwrap();
        }

        let expected_equity =
            account.balance_total(Some(Currency::USD())).unwrap() + Money::from(expected_value);
        #[allow(
            clippy::useless_conversion,
            reason = "i128::from widens MoneyRaw in standard-precision builds"
        )]
        let expected_equity = i128::from(expected_equity.raw());

        {
            let mut cache = exchange.cache.borrow_mut();
            cache.add_account(AccountAny::Margin(account)).unwrap();
            cache.add_instrument(instrument).unwrap();
            cache
                .add_position_without_order(&position, OmsType::Netting)
                .unwrap();
            cache
                .add_quote(QuoteTick::new(
                    instrument_id,
                    Price::from("103.00"),
                    Price::from("104.00"),
                    Quantity::from(1),
                    Quantity::from(1),
                    1.into(),
                    1.into(),
                ))
                .unwrap();
        }

        exchange.liquidation_trigger_ratio = Some(LiquidationRatio::new(2.0).unwrap());
        let plan = exchange.plan_liquidations().unwrap().unwrap();

        let [trigger] = plan.triggers.as_slice() else {
            panic!("expected one liquidation trigger");
        };

        assert_eq!(plan.account_id, position.account_id);
        assert_eq!(trigger.currency, Currency::USD());
        assert_eq!(trigger.equity, expected_equity);
    }

    #[rstest]
    #[case::position_failure(false)]
    #[case::account_failure(true)]
    fn test_funding_application_rolls_back_positions(#[case] account_failure: bool) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let exchange = Rc::new(RefCell::new(setup_exchange(Dispatch::Queued)));
        let cache = exchange.borrow().cache.clone();
        let clock = exchange.borrow().clock.clone();

        let client = BacktestExecutionClient::new(
            TraderId::test_default(),
            AccountId::test_default(),
            &exchange,
            cache.clone(),
            clock,
            None,
            None,
        );

        exchange.borrow_mut().register_client(Rc::new(client));
        let mut adjusted_positions = Vec::new();

        for (index, id) in ["P-FUND-A", "P-FUND-B"].into_iter().enumerate() {
            let mut original = liquidation_position(&instrument, OrderSide::Buy);
            original.id = id.into();
            cache
                .borrow_mut()
                .add_position(&original, OmsType::Hedging)
                .unwrap();

            let currency = if index == 1 && !account_failure {
                Currency::AUD()
            } else {
                Currency::USD()
            };

            let pnl_change = Money::from_decimal(dec!(-3.25), currency).unwrap();

            let adjustment = PositionAdjusted::new(
                original.trader_id,
                original.strategy_id,
                original.instrument_id,
                original.id,
                original.account_id,
                PositionAdjustmentType::Funding,
                None,
                Some(pnl_change),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(3),
            );

            adjusted_positions.push((original, adjustment));
        }

        let applied = exchange
            .borrow()
            .apply_funding_adjustments(&adjusted_positions, &[Money::from("-6.50 USD")]);

        assert!(!applied);

        for (original, _) in adjusted_positions {
            let actual = cache.borrow().position_owned(&original.id).unwrap();
            assert_eq!(
                serde_json::to_value(&actual).unwrap(),
                serde_json::to_value(&original).unwrap()
            );
        }
    }

    #[rstest]
    #[case::decimal_overflow(Decimal::MAX)]
    #[case::money_bounds(Money::from_raw(MONEY_RAW_MAX, Currency::USD()).as_decimal())]
    fn test_funding_valuation_rejects_overflow(#[case] rate: Decimal) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let position = liquidation_position(&instrument, OrderSide::Buy);

        let funding_rate = FundingRateUpdate::new(
            instrument.id(),
            rate,
            Some(480),
            None,
            UnixNanos::from(2),
            UnixNanos::from(3),
        );

        let valued = value_funding_position(
            &funding_rate,
            Price::from("100.00000"),
            &position,
            Currency::USD(),
        );
        assert_eq!(valued, None);
    }

    /// The three `send` dispatch modes a query must be intercepted ahead of.
    #[derive(Clone, Copy)]
    enum Dispatch {
        /// `use_message_queue = true` with a latency model: `inflight_queue`.
        Latency,
        /// `use_message_queue = true`, no latency: `message_queue`.
        Queued,
        /// `use_message_queue = false`: synchronous `process_trading_command`.
        Immediate,
    }

    fn setup_exchange(dispatch: Dispatch) -> SimulatedExchange {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let mut config = SimulatedVenueConfig::builder()
            .venue(Venue::new("SIM"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L2_MBP)
            .starting_balances(vec![Money::new(1_000.0, Currency::USD())])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();

        match dispatch {
            Dispatch::Latency => {
                config.latency_model = Some(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )));
            }
            Dispatch::Queued => {} // Defaults: use_message_queue = true, no latency
            Dispatch::Immediate => config.use_message_queue = false,
        }

        SimulatedExchange::new(config, cache, clock).unwrap()
    }

    #[rstest]
    fn test_pre_process_skips_payload_without_modules() {
        let mut exchange = setup_exchange(Dispatch::Queued);

        exchange
            .pre_process_modules(|| panic!("constructing a payload without simulation modules"))
            .unwrap();
    }

    #[rstest]
    fn test_modify_order_priority_config_reaches_matching_engine(
        #[values(
            OrderPriorityResetPolicy::PriceChange,
            OrderPriorityResetPolicy::PriceOrQuantityIncrease,
            OrderPriorityResetPolicy::AnyModify
        )]
        policy: OrderPriorityResetPolicy,
    ) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let config = SimulatedVenueConfig::builder()
            .venue(Venue::from("SIM"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L2_MBP)
            .starting_balances(vec![Money::from("1_000 USD")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .order_priority_reset_policy(policy)
            .build()
            .unwrap();
        let mut exchange = SimulatedExchange::new(config, cache.clone(), clock).unwrap();
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        exchange.add_instrument(instrument.clone()).unwrap();
        let engine = exchange.matching_engines.get_mut(&instrument.id()).unwrap();
        engine.set_event_handler(Rc::new(move |event| {
            cache.borrow_mut().update_order(&event).unwrap();
        }));

        let ids = [
            ClientOrderId::from("MODIFY-FIRST"),
            ClientOrderId::from("MODIFY-SECOND"),
        ];

        for id in ids {
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id())
                .client_order_id(id)
                .side(OrderSide::Buy)
                .price(Price::from("1.00000"))
                .quantity(Quantity::from("5"))
                .submit(true)
                .build();
            exchange
                .cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            engine.process_order(&mut order, AccountId::from("SIM-001"));
        }

        let order = exchange.cache.borrow().order(&ids[0]).unwrap().clone();
        engine.process_modify(
            &ModifyOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                ids[0],
                order.venue_order_id(),
                Some(Quantity::from("3")),
                None,
                None,
                UUID4::new(),
                1.into(),
                None,
                None,
                None,
            ),
            AccountId::from("SIM-001"),
        );

        let expected = if policy == OrderPriorityResetPolicy::AnyModify {
            vec![ids[1], ids[0]]
        } else {
            ids.to_vec()
        };

        assert_eq!(
            engine
                .get_core()
                .get_orders_bid()
                .iter()
                .map(|o| o.client_order_id)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            exchange.cache.borrow().order(&ids[0]).unwrap().quantity(),
            Quantity::from("3")
        );
    }

    #[rstest]
    fn test_replay_instrument_expiration_change_is_rejected() {
        let mut exchange = setup_exchange(Dispatch::Queued);
        let mut option = nautilus_model::instruments::stubs::option_contract_appl();
        option.id = InstrumentId::from("TEST.SIM");
        let original = InstrumentAny::OptionContract(option.clone());
        exchange.add_instrument(original.clone()).unwrap();
        exchange.update_instrument(&original).unwrap();
        option.expiration_ns = UnixNanos::from(10);

        let error = exchange
            .update_instrument(&InstrumentAny::OptionContract(option))
            .unwrap_err();

        assert!(error.to_string().contains("Cannot change expiration"));
        let cache = exchange.cache.borrow();

        for instrument in [
            &exchange.instruments[&original.id()],
            &exchange.matching_engines[&original.id()].instrument,
            cache.instrument(&original.id()).unwrap(),
        ] {
            assert_eq!(instrument.expiration_ns(), original.expiration_ns());
        }
    }

    #[rstest]
    #[case::cash_account(
        AccountType::Cash,
        Currency::USD(),
        Currency::USD(),
        "Futures-style option TEST.SIM requires a margin account"
    )]
    #[case::different_currency(
        AccountType::Margin,
        Currency::EUR(),
        Currency::EUR(),
        "An explicit conversion is required to clear futures-style option TEST.SIM in EUR"
    )]
    #[case::unseeded_currency(
        AccountType::Margin,
        Currency::USD(),
        Currency::EUR(),
        "Futures-style option TEST.SIM requires an account balance in USD"
    )]
    fn test_futures_style_option_rejects_incompatible_terms(
        #[case] account_type: AccountType,
        #[case] settlement_currency: Currency,
        #[case] account_currency: Currency,
        #[case] expected: &str,
    ) {
        let mut exchange = setup_exchange(Dispatch::Queued);
        exchange.account_type = account_type;
        exchange.starting_balances = vec![Money::zero(account_currency)];
        let mut option = option_contract_appl();
        option.id = InstrumentId::from("TEST.SIM");
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        option.settlement_currency = settlement_currency;
        let e = exchange.add_instrument(option.into_any()).unwrap_err();
        assert_eq!(e.to_string(), expected);
        assert!(exchange.instruments.is_empty());
    }

    #[rstest]
    #[case(false, 1.0, Ok(false))]
    #[case(true, 1.0, Ok(true))]
    #[case(false, f64::NAN, Ok(false))]
    #[case(
        true,
        f64::NAN,
        Err("Liquidation trigger ratio must be positive and finite, was NaN")
    )]
    fn test_liquidation_enabled(
        #[case] enabled: bool,
        #[case] ratio: f64,
        #[case] expected: Result<bool, &str>,
    ) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let mut config = SimulatedVenueConfig::builder()
            .venue(Venue::new("SIM"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::new(1_000.0, Currency::USD())])
            .liquidation_enabled(enabled)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        config.liquidation_trigger_ratio = ratio;

        let actual = SimulatedExchange::new(config, cache, clock)
            .map(|exchange| exchange.liquidation_enabled())
            .map_err(|e| e.to_string());

        assert_eq!(actual.as_ref().copied().map_err(String::as_str), expected);
    }

    #[rstest]
    #[case(1.2, 6, 5, true)]
    #[case(1.2_f64.next_down(), 6, 5, false)]
    #[case(0.3, 9, 30, true)]
    #[case(1.5, i128::MAX, i128::MAX, true)]
    #[case(1.2, -6, -5, true)]
    #[case(1.2, -5, -5, false)]
    #[case(f64::MAX, i128::MAX, 1, true)]
    #[case(f64::MAX, -1, -1, false)]
    #[case(f64::from_bits(1), 1, i128::MAX, false)]
    #[case(f64::from_bits(1), 0, i128::MAX, true)]
    #[case(f64::from_bits(1), 0, -1, false)]
    fn test_liquidation_ratio_comparison(
        #[case] ratio: f64,
        #[case] equity: i128,
        #[case] maintenance: i128,
        #[case] breached: bool,
    ) {
        assert_eq!(
            LiquidationRatio::new(ratio)
                .unwrap()
                .breached(equity, maintenance),
            breached
        );
    }

    #[rstest]
    #[case(AccountType::Margin, Decimal::from(10))]
    #[case(AccountType::Cash, Decimal::ONE)]
    fn test_default_leverage_uses_account_type(
        #[case] account_type: AccountType,
        #[case] expected: Decimal,
    ) {
        let config = SimulatedVenueConfig::builder()
            .venue(Venue::new("SIM"))
            .oms_type(OmsType::Netting)
            .account_type(account_type)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000 USD")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap();
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));

        let exchange = SimulatedExchange::new(config, cache, clock).unwrap();

        assert_eq!(exchange.default_leverage, expected);
    }

    fn query_order() -> TradingCommand {
        TradingCommand::QueryOrder(QueryOrder::new(
            TraderId::test_default(),
            None,
            StrategyId::test_default(),
            InstrumentId::from("AUD/USD.SIM"),
            ClientOrderId::from("O-001"),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
    }

    fn query_account() -> TradingCommand {
        TradingCommand::QueryAccount(QueryAccount::new(
            TraderId::test_default(),
            None,
            AccountId::test_default(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
    }

    #[rstest]
    fn test_inflight_command_matches_settlement_scope() {
        let inflight = InflightCommand::new(UnixNanos::from(1), 0, query_order());
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let other_id = InstrumentId::from("GBP/USD.SIM");

        assert!(inflight.matches_scope(UnixNanos::from(1), SettlementScope::All));
        assert!(inflight.matches_scope(
            UnixNanos::from(1),
            SettlementScope::Data(Some(instrument_id)),
        ));
        assert!(
            !inflight.matches_scope(UnixNanos::from(1), SettlementScope::Data(Some(other_id)),)
        );
        assert!(!inflight.matches_scope(UnixNanos::from(1), SettlementScope::Data(None)));
        assert!(inflight.matches_scope(UnixNanos::default(), SettlementScope::Data(None)));
    }

    #[rstest]
    #[case(Dispatch::Latency)]
    #[case(Dispatch::Queued)]
    #[case(Dispatch::Immediate)]
    fn test_send_query_order_is_no_op(#[case] dispatch: Dispatch) {
        let mut exchange = setup_exchange(dispatch);

        exchange.send(query_order());

        assert!(!exchange.has_pending_commands(UnixNanos::from(u64::MAX)));
        assert_eq!(exchange.max_inflight_command_ts(), None);
    }

    #[rstest]
    #[case(Dispatch::Latency)]
    #[case(Dispatch::Queued)]
    #[case(Dispatch::Immediate)]
    fn test_send_query_account_is_no_op(#[case] dispatch: Dispatch) {
        let mut exchange = setup_exchange(dispatch);

        exchange.send(query_account());

        assert!(!exchange.has_pending_commands(UnixNanos::from(u64::MAX)));
        assert_eq!(exchange.max_inflight_command_ts(), None);
    }

    #[rstest]
    fn test_add_instrument_raw_id_overflow_does_not_mutate_maps(audusd_sim: CurrencyPair) {
        let mut exchange = setup_exchange(Dispatch::Immediate);
        exchange.last_raw_id = u32::MAX;

        let result = exchange.add_instrument(InstrumentAny::CurrencyPair(audusd_sim));

        assert!(result.is_err());
        assert!(exchange.instruments.is_empty());
        assert!(exchange.matching_engines.is_empty());
        assert_eq!(exchange.last_raw_id, u32::MAX);
    }

    #[rstest]
    fn test_add_identical_instrument_is_noop(audusd_sim: CurrencyPair) {
        let mut exchange = setup_exchange(Dispatch::Immediate);
        exchange
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
            .unwrap();

        let mut restamped = audusd_sim.clone();
        restamped.ts_event = UnixNanos::from(1);
        restamped.ts_init = UnixNanos::from(1);
        exchange
            .add_instrument(InstrumentAny::CurrencyPair(restamped))
            .unwrap();

        assert_eq!(exchange.instruments.len(), 1);
        assert_eq!(exchange.matching_engines.len(), 1);
        assert_eq!(exchange.matching_engines[&audusd_sim.id].raw_id, 1);
        assert_eq!(exchange.last_raw_id, 1);
        assert_eq!(
            exchange.instruments[&audusd_sim.id].ts_init(),
            UnixNanos::default()
        );
    }

    #[rstest]
    #[case::price_increment(|pair: &mut CurrencyPair| {
        pair.price_precision = 4;
        pair.price_increment = Price::from("0.0001");
    })]
    #[case::lot_size(|pair: &mut CurrencyPair| pair.lot_size = Some(Quantity::from(100)))]
    #[case::margin_init(|pair: &mut CurrencyPair| pair.margin_init = dec!(0.5))]
    #[case::max_quantity(|pair: &mut CurrencyPair| pair.max_quantity = Some(Quantity::from(10)))]
    fn test_add_changed_instrument_is_rejected_without_state_change(
        audusd_sim: CurrencyPair,
        #[case] change: fn(&mut CurrencyPair),
    ) {
        let mut exchange = setup_exchange(Dispatch::Immediate);
        exchange
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
            .unwrap();
        let mut changed = audusd_sim.clone();
        change(&mut changed);

        let result = exchange.add_instrument(InstrumentAny::CurrencyPair(changed));

        assert_eq!(
            result.unwrap_err().to_string(),
            "Instrument AUD/USD.SIM is already registered with a different definition"
        );
        assert_eq!(exchange.instruments.len(), 1);
        assert_eq!(exchange.matching_engines.len(), 1);
        assert_eq!(exchange.matching_engines[&audusd_sim.id].raw_id, 1);
        assert_eq!(exchange.last_raw_id, 1);
        assert_eq!(
            serde_json::to_value(&exchange.instruments[&audusd_sim.id]).unwrap(),
            serde_json::to_value(InstrumentAny::CurrencyPair(audusd_sim)).unwrap()
        );
    }

    #[rstest]
    fn test_reset_clears_inflight_counter() {
        let mut exchange = setup_exchange(Dispatch::Latency);
        let account = MarginAccount::new(
            AccountState::new(
                AccountId::test_default(),
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("1000 USD"),
                    Money::from("0 USD"),
                    Money::from("1000 USD"),
                )],
                vec![],
                false,
                UUID4::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            ),
            false,
        );
        exchange
            .cache
            .borrow_mut()
            .add_account(AccountAny::Margin(account))
            .unwrap();

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .client_order_id(ClientOrderId::from("O-RESET"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("1.00000"))
            .build();
        exchange
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        exchange
            .cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                &order,
                AccountId::test_default(),
            ))
            .unwrap();
        exchange.send(TradingCommand::SubmitOrder(SubmitOrder::new(
            TraderId::test_default(),
            None,
            StrategyId::test_default(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            None,
            None,
            None,
            UUID4::default(),
            UnixNanos::from(100),
            None,
            None,
        )));

        assert_eq!(exchange.inflight_counter.len(), 1);

        exchange.reset().unwrap();

        assert!(exchange.inflight_counter.is_empty());
    }

    #[cfg(feature = "python")]
    mod python_latency {
        use std::ffi::CString;

        use nautilus_common::messages::execution::CancelAllOrders;
        use nautilus_execution::python::latency::{PyLatencyModel, pyobject_to_latency_model_any};
        use pyo3::{prelude::*, types::PyDict};

        use super::*;

        #[rstest]
        fn test_python_latency_schedules_once_with_clock_and_command_time() {
            let mut exchange = setup_exchange(Dispatch::Latency);
            exchange.set_clock_time(UnixNanos::new(500));
            let (model, obj) = recorded_latency("11");
            exchange.set_latency_model(model);
            exchange.send(cancel_command());

            let calls = Python::attach(|py| {
                obj.bind(py)
                    .getattr("calls")
                    .unwrap()
                    .extract::<Vec<(u64, u64)>>()
                    .unwrap()
            });

            assert_eq!(calls, vec![(100, 500)]);
            assert_eq!(
                exchange.max_inflight_command_ts(),
                Some(UnixNanos::new(111))
            );
            assert_eq!(exchange.inflight_queue.len(), 1);
            assert_eq!(
                exchange.inflight_counter.get(&UnixNanos::new(111)),
                Some(&1)
            );
            assert!(exchange.callback_error.is_none());
        }

        #[rstest]
        #[case("-1", "Python LatencyModel.get_delete_latency failed:")]
        #[case("2 ** 64 - 1", "Latency arrival timestamp exceeds u64 nanoseconds")]
        #[case(
            "(_ for _ in ()).throw(ValueError('sample failed'))",
            "ValueError: sample failed"
        )]
        fn test_python_latency_failure_latches_without_queuing(
            #[case] delay: &str,
            #[case] message: &str,
        ) {
            let mut exchange = setup_exchange(Dispatch::Latency);
            let (model, obj) = recorded_latency(delay);
            exchange.set_latency_model(model);
            exchange.send(cancel_command());
            exchange.send(cancel_command());

            let calls = Python::attach(|py| {
                obj.bind(py)
                    .getattr("calls")
                    .unwrap()
                    .extract::<Vec<(u64, u64)>>()
                    .unwrap()
            });

            assert_eq!(calls, vec![(100, 0)]);
            assert!(
                exchange
                    .check_callback_error()
                    .unwrap_err()
                    .to_string()
                    .contains(message)
            );
            assert_eq!(exchange.max_inflight_command_ts(), None);
            assert!(exchange.inflight_queue.is_empty());
            assert!(exchange.message_queue.is_empty());
            assert!(exchange.inflight_counter.is_empty());
        }

        fn cancel_command() -> TradingCommand {
            TradingCommand::CancelAllOrders(CancelAllOrders::new(
                TraderId::test_default(),
                None,
                StrategyId::test_default(),
                InstrumentId::from("AUD/USD.SIM"),
                None,
                UUID4::new(),
                UnixNanos::new(100),
                None,
                None,
                None,
            ))
        }

        fn recorded_latency(delay: &str) -> (LatencyModelHandle, Py<PyAny>) {
            Python::initialize();
            Python::attach(|py| {
                let locals = PyDict::new(py);
                locals
                    .set_item("LatencyModel", py.get_type::<PyLatencyModel>())
                    .unwrap();
                let source = format!(
                    "type('RecordedLatency', (LatencyModel,), {{'calls': [], 'get_delete_latency': lambda self, command, ts_now: self.calls.append((command.ts_init, ts_now)) or ({delay})}})()"
                );
                let source = CString::new(source).unwrap();
                let obj = py.eval(&source, Some(&locals), None).unwrap();
                let model = pyobject_to_latency_model_any(&obj).unwrap().into();
                (model, obj.unbind())
            })
        }
    }
}
