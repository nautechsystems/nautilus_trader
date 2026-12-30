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

//! Configuration types for the backtest engine, venues, data, and run parameters.

use std::time::Duration;

use ahash::AHashMap;
use nautilus_common::{
    cache::CacheConfig,
    config::{ConfigError, ConfigErrorCollector, ConfigResult},
    enums::Environment,
    logging::logger::LoggerConfig,
    msgbus::MessageBusConfig,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_data::engine::config::DataEngineConfig;
use nautilus_execution::{
    engine::config::ExecutionEngineConfig,
    matching_engine::config::OrderPriorityResetPolicy,
    models::{
        fee::{FeeModelAny, FeeModelHandle},
        fill::{FillModelAny, FillModelHandle},
        latency::{LatencyModelAny, LatencyModelHandle},
    },
};
use nautilus_model::{
    accounts::margin_model::{MarginModelAny, MarginModelHandle},
    data::{BarSpecification, BarType, NautilusDataType},
    enums::{AccountType, BookType, OmsType, OtoTriggerMode},
    identifiers::{ClientId, InstrumentId, TraderId, Venue},
    instruments::NautilusInstrumentType,
    types::{Currency, Money},
};
#[cfg(feature = "streaming")]
use nautilus_persistence::config::DataCatalogConfig;
use nautilus_portfolio::config::PortfolioConfig;
use nautilus_risk::engine::config::RiskEngineConfig;
use nautilus_system::config::NautilusKernelConfig;
#[cfg(feature = "streaming")]
use nautilus_system::config::StreamingConfig;
use nautilus_trading::ImportableControllerConfig;
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::modules::{SimulationModuleAny, SimulationModuleHandle};

pub(crate) const MAX_BACKTEST_CHUNK_SIZE: usize = 1_000_000;

/// Configuration for ``BacktestEngine`` instances.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.backtest", from_py_object, unsendable)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.backtest")
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "config fields mirror the existing Rust and Python backtest engine surfaces"
)]
#[derive(Clone, Debug, bon::Builder)]
pub struct BacktestEngineConfig {
    /// The kernel environment context.
    #[builder(default = Environment::Backtest)]
    pub environment: Environment,
    /// The trader ID for the node.
    #[builder(default)]
    pub trader_id: TraderId,
    /// If actor and strategy state should be loaded from the database on start.
    #[builder(default)]
    pub load_state: bool,
    /// If actor and strategy state should be saved to the database on stop.
    #[builder(default)]
    pub save_state: bool,
    /// If the system should request shutdown when an error log is emitted.
    ///
    /// Filtered or bypassed error logs still request shutdown.
    #[builder(default)]
    pub shutdown_on_error: bool,
    /// The logging configuration for the kernel.
    #[builder(default)]
    pub logging: LoggerConfig,
    /// The unique instance identifier for the kernel.
    pub instance_id: Option<UUID4>,
    /// The timeout for all clients to connect and initialize.
    #[builder(default = Duration::from_mins(1))]
    pub timeout_connection: Duration,
    /// The timeout for execution state to reconcile.
    #[builder(default = Duration::from_secs(30))]
    pub timeout_reconciliation: Duration,
    /// The timeout for portfolio to initialize margins and unrealized pnls.
    #[builder(default = Duration::from_secs(10))]
    pub timeout_portfolio: Duration,
    /// The timeout for all engine clients to disconnect.
    #[builder(default = Duration::from_secs(10))]
    pub timeout_disconnection: Duration,
    /// The delay after stopping the node to await residual events before final shutdown.
    #[builder(default = Duration::from_secs(10))]
    pub delay_post_stop: Duration,
    /// The cache configuration.
    ///
    /// [`crate::engine::BacktestEngine`] always overrides
    /// `drop_instruments_on_reset` to `false` on this config so that
    /// successive runs can reuse the same dataset.
    pub cache: Option<CacheConfig>,
    /// The message bus configuration.
    pub msgbus: Option<MessageBusConfig>,
    /// The data engine configuration.
    pub data_engine: Option<DataEngineConfig>,
    /// The risk engine configuration.
    pub risk_engine: Option<RiskEngineConfig>,
    /// The execution engine configuration.
    pub exec_engine: Option<ExecutionEngineConfig>,
    /// The portfolio configuration.
    pub portfolio: Option<PortfolioConfig>,
    /// The importable controller configuration.
    pub controller: Option<ImportableControllerConfig>,
    /// The configuration for streaming to feather files.
    #[cfg(feature = "streaming")]
    pub streaming: Option<StreamingConfig>,
    /// Configurations for existing data catalogs.
    #[cfg(feature = "streaming")]
    #[builder(default)]
    pub catalogs: Vec<DataCatalogConfig>,
    /// If logging should be bypassed.
    #[builder(default)]
    pub bypass_logging: bool,
    /// If post backtest performance analysis should be run.
    #[builder(default = true)]
    pub run_analysis: bool,
}

impl NautilusKernelConfig for BacktestEngineConfig {
    fn environment(&self) -> Environment {
        self.environment
    }

    fn trader_id(&self) -> TraderId {
        self.trader_id
    }

    fn load_state(&self) -> bool {
        self.load_state
    }

    fn save_state(&self) -> bool {
        self.save_state
    }

    fn shutdown_on_error(&self) -> bool {
        self.shutdown_on_error
    }

    fn logging(&self) -> LoggerConfig {
        let mut logging = self.logging.clone();
        logging.bypass_logging |= self.bypass_logging;
        logging
    }

    fn instance_id(&self) -> Option<UUID4> {
        self.instance_id
    }

    fn timeout_connection(&self) -> Duration {
        self.timeout_connection
    }

    fn timeout_reconciliation(&self) -> Duration {
        self.timeout_reconciliation
    }

    fn timeout_portfolio(&self) -> Duration {
        self.timeout_portfolio
    }

    fn timeout_disconnection(&self) -> Duration {
        self.timeout_disconnection
    }

    fn delay_post_stop(&self) -> Duration {
        self.delay_post_stop
    }

    fn cache(&self) -> Option<CacheConfig> {
        self.cache.clone()
    }

    fn msgbus(&self) -> Option<MessageBusConfig> {
        self.msgbus.clone()
    }

    fn data_engine(&self) -> Option<DataEngineConfig> {
        self.data_engine.clone()
    }

    fn risk_engine(&self) -> Option<RiskEngineConfig> {
        self.risk_engine.clone()
    }

    fn exec_engine(&self) -> Option<ExecutionEngineConfig> {
        self.exec_engine.clone()
    }

    fn portfolio(&self) -> Option<PortfolioConfig> {
        self.portfolio
    }

    #[cfg(feature = "streaming")]
    fn streaming(&self) -> Option<StreamingConfig> {
        self.streaming.clone()
    }

    #[cfg(feature = "streaming")]
    fn catalogs(&self) -> Vec<DataCatalogConfig> {
        self.catalogs.clone()
    }
}

impl Default for BacktestEngineConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

/// Imperative-API configuration for registering a simulated venue on
/// [`crate::engine::BacktestEngine`].
///
/// Constructed via [`bon::Builder`] so callers only specify what differs from
/// the documented defaults. Field types mirror the internal
/// `SimulatedExchange` shapes (runtime handles for modules and models,
/// and typed `Money` balances), which is why this is distinct from the
/// YAML-friendly [`BacktestVenueConfig`] used by `BacktestNode`.
///
/// # Option Settlement Deferral
///
/// With `defer_option_settlement`, the caller schedules expiration processing after
/// all market data at the expiry timestamp. This defaults to `true`; `BacktestEngine`
/// schedules the required expiry timers.
///
/// Cancellation and market closure remain immediate; explicit contract-close events
/// bypass deferral, and automatic checks after expiry can also settle.
#[allow(missing_debug_implementations)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "venue config fields mirror the existing imperative backtest API"
)]
#[derive(bon::Builder)]
#[builder(finish_fn(name = build_inner, vis = ""))]
pub struct SimulatedVenueConfig {
    /// The simulated venue identifier.
    pub venue: Venue,
    /// The order management mode for position tracking.
    pub oms_type: OmsType,
    /// The account type used for balance and margin calculations.
    pub account_type: AccountType,
    /// The order book type used for matching.
    pub book_type: BookType,
    /// The initial account balances.
    pub starting_balances: Vec<Money>,
    /// The account base currency, or `None` for a multi-currency account.
    pub base_currency: Option<Currency>,
    /// The default leverage, falling back to 10x for margin accounts and 1x otherwise.
    pub default_leverage: Option<Decimal>,
    /// The leverage overrides for individual instruments.
    #[builder(default)]
    pub leverages: AHashMap<InstrumentId, Decimal>,
    /// The model used to simulate order fills.
    #[builder(default)]
    pub fill_model: FillModelHandle,
    /// The model used to calculate trading fees.
    ///
    /// Must be configured explicitly, including an explicit zero-fee model.
    /// Missing configuration must not silently turn a fee-paying replay into
    /// a zero-fee replay.
    pub fee_model: FeeModelHandle,
    /// The model used to calculate margin requirements.
    pub margin_model: Option<MarginModelHandle>,
    /// The optional model used to simulate command latency.
    pub latency_model: Option<LatencyModelHandle>,
    /// The simulation modules run by the exchange.
    #[builder(default)]
    pub modules: Vec<SimulationModuleHandle>,
    /// If the execution client supports routing orders to other venues.
    #[builder(default = false)]
    pub routing: bool,
    /// If stop orders already in the market are rejected on submission.
    #[builder(default = true)]
    pub reject_stop_orders: bool,
    /// If good-till-date order expiry is supported.
    #[builder(default = true)]
    pub support_gtd_orders: bool,
    /// If contingent order relationships are supported.
    #[builder(default = true)]
    pub support_contingent_orders: bool,
    /// If venue position IDs are generated.
    #[builder(default = true)]
    pub use_position_ids: bool,
    /// If generated identifiers use random values instead of sequential counters.
    #[builder(default = false)]
    pub use_random_ids: bool,
    /// If reduce-only order restrictions are enforced.
    #[builder(default = true)]
    pub use_reduce_only: bool,
    /// If trading commands are queued instead of processed immediately.
    #[builder(default = true)]
    pub use_message_queue: bool,
    /// If market orders emit acceptance events before filling.
    #[builder(default = false)]
    pub use_market_order_acks: bool,
    /// If bars drive order execution.
    #[builder(default = true)]
    pub bar_execution: bool,
    /// If bar execution visits the high or low closest to the open first.
    #[builder(default = false)]
    pub bar_adaptive_high_low_ordering: bool,
    /// If trade ticks drive order execution.
    #[builder(default = true)]
    pub trade_execution: bool,
    /// If fills consume available liquidity.
    #[builder(default = false)]
    pub liquidity_consumption: bool,
    /// If cash accounts may borrow funds.
    #[builder(default = false)]
    pub allow_cash_borrowing: bool,
    /// If account balances remain unchanged by simulated trading.
    #[builder(default = false)]
    pub frozen_account: bool,
    /// If passive fills account for queue position.
    #[builder(default = false)]
    pub queue_position: bool,
    /// If one-triggers-other orders wait for the parent to fill completely.
    #[builder(default = false)]
    pub oto_full_trigger: bool,
    /// If option settlement waits for expiry processing after same-timestamp market data.
    #[builder(default = true)]
    pub defer_option_settlement: bool,
    /// Requires the underlying future's settlement at expiry for physical exercise.
    #[builder(default)]
    pub use_futures_settlement_for_exercise: bool,
    /// The market order price protection distance in ticks, or zero to disable protection.
    #[builder(default = 0)]
    pub price_protection_points: u32,
    /// If positions are liquidated when maintenance margin is breached.
    #[builder(default = false)]
    pub liquidation_enabled: bool,
    /// The equity-to-maintenance-margin ratio at or below which liquidation triggers.
    /// The comparison uses the ratio's shortest round-trip decimal representation.
    #[builder(default = 1.0)]
    pub liquidation_trigger_ratio: f64,
    /// If open orders are canceled before liquidating positions.
    #[builder(default = true)]
    pub liquidation_cancel_open_orders: bool,
    /// The queue-priority reset policy for successful modify commands.
    #[builder(default)]
    pub order_priority_reset_policy: OrderPriorityResetPolicy,
}

impl<S: simulated_venue_config_builder::IsComplete> SimulatedVenueConfigBuilder<S> {
    /// Validates and builds the [`SimulatedVenueConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation (see [`SimulatedVenueConfig::validate`]).
    pub fn build(self) -> ConfigResult<SimulatedVenueConfig> {
        let config = self.build_inner();
        config.validate()?;
        Ok(config)
    }
}

impl SimulatedVenueConfig {
    /// Validates the venue configuration, collecting every field violation.
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation. Multiple validation failures are collected
    /// into one error.
    pub fn validate(&self) -> ConfigResult<()> {
        let mut errors = ConfigErrorCollector::new();

        if self.starting_balances.is_empty() {
            errors.push(ConfigError::empty_field("starting_balances"));
        }

        if let Some(default_leverage) = self.default_leverage {
            errors.check(
                default_leverage > Decimal::ZERO,
                ConfigError::range(
                    "default_leverage",
                    format!("must be positive, was {default_leverage}"),
                ),
            );
        }

        for (instrument_id, leverage) in &self.leverages {
            errors.check(
                *leverage > Decimal::ZERO,
                ConfigError::range(
                    "leverages",
                    format!("leverage for {instrument_id} must be positive, was {leverage}"),
                ),
            );
        }

        errors.check(
            self.liquidation_trigger_ratio.is_finite() && self.liquidation_trigger_ratio > 0.0,
            ConfigError::range(
                "liquidation_trigger_ratio",
                format!(
                    "must be a positive finite value, was {}",
                    self.liquidation_trigger_ratio
                ),
            ),
        );

        errors.into_result()
    }
}

/// Represents a venue configuration for one specific backtest engine.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.backtest", from_py_object, unsendable)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.backtest")
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "venue config fields mirror the existing Rust and Python backtest surfaces"
)]
#[derive(Clone, Debug, bon::Builder)]
#[builder(finish_fn(name = build_inner, vis = ""))]
pub struct BacktestVenueConfig {
    /// The name of the venue.
    #[builder(into)]
    name: Ustr,
    /// The order management system type for the exchange. If ``HEDGING`` will generate new position IDs.
    oms_type: OmsType,
    /// The account type for the exchange.
    account_type: AccountType,
    /// The default order book type.
    book_type: BookType,
    /// The starting account balances (specify one for a single asset account).
    #[builder(default)]
    starting_balances: Vec<String>,
    /// If multi-venue routing should be enabled for the execution client.
    #[builder(default)]
    routing: bool,
    /// If the account for this exchange is frozen (balances will not change).
    #[builder(default)]
    frozen_account: bool,
    /// If stop orders are rejected on submission if trigger price is in the market.
    #[builder(default = true)]
    reject_stop_orders: bool,
    /// If orders with GTD time in force will be supported by the venue.
    #[builder(default = true)]
    support_gtd_orders: bool,
    /// If contingent orders will be supported/respected by the venue.
    /// If False, then it's expected the strategy will be managing any contingent orders.
    #[builder(default = true)]
    support_contingent_orders: bool,
    /// If venue position IDs will be generated on order fills.
    #[builder(default = true)]
    use_position_ids: bool,
    /// If venue order IDs and position IDs will be random UUID4's.
    /// Trade IDs are always deterministic and not affected by this flag.
    #[builder(default)]
    use_random_ids: bool,
    /// If the `reduce_only` execution instruction on orders will be enforced.
    /// If false, reduce-only orders are rejected.
    #[builder(default = true)]
    use_reduce_only: bool,
    /// If trading commands are queued instead of processed immediately.
    #[builder(default = true)]
    use_message_queue: bool,
    /// If bars should be processed by the matching engine(s) (and move the market).
    #[builder(default = true)]
    bar_execution: bool,
    /// Determines whether the processing order of bar prices is adaptive based on a heuristic.
    /// This setting is only relevant when `bar_execution` is True.
    /// If False, bar prices are always processed in the fixed order: Open, High, Low, Close.
    /// If True, the processing order adapts with the heuristic:
    /// - If High is closer to Open than Low then the processing order is Open, High, Low, Close.
    /// - If Low is closer to Open than High then the processing order is Open, Low, High, Close.
    #[builder(default)]
    bar_adaptive_high_low_ordering: bool,
    /// If trades should be processed by the matching engine(s) (and move the market).
    #[builder(default = true)]
    trade_execution: bool,
    /// If `OrderAccepted` events should be generated for market orders.
    #[builder(default)]
    use_market_order_acks: bool,
    /// Requires the underlying future's settlement at expiry for physical exercise.
    #[builder(default)]
    use_futures_settlement_for_exercise: bool,
    /// If simulated fills should consume order book liquidity.
    #[builder(default)]
    liquidity_consumption: bool,
    /// If negative cash balances are allowed (borrowing).
    #[builder(default)]
    allow_cash_borrowing: bool,
    /// If limit order queue position tracking is enabled during trade execution.
    #[builder(default)]
    queue_position: bool,
    /// When OTO child orders are released relative to parent fills.
    #[builder(default)]
    oto_trigger_mode: OtoTriggerMode,
    /// If option settlement waits for expiry processing after same-timestamp market data.
    #[builder(default = true)]
    defer_option_settlement: bool,
    /// The account base currency for the exchange. Use `None` for multi-currency accounts.
    base_currency: Option<Currency>,
    /// The account default leverage, or `None` to use the account-type default.
    default_leverage: Option<Decimal>,
    /// The instrument specific leverage configuration (for margin accounts).
    leverages: Option<AHashMap<InstrumentId, Decimal>>,
    /// The fill model for the venue.
    fill_model: Option<FillModelAny>,
    /// The fee model for the venue.
    ///
    /// Required when building engines from this config, including an explicit
    /// zero-fee model; node build fails without one.
    fee_model: Option<FeeModelAny>,
    /// The margin model for the venue.
    margin_model: Option<MarginModelAny>,
    /// The latency model for the venue.
    latency_model: Option<LatencyModelAny>,
    /// The simulation modules for the venue.
    #[builder(default)]
    modules: Vec<SimulationModuleAny>,
    /// Defines an exchange-calculated price boundary to prevent a market order from being
    /// filled at an extremely aggressive price.
    #[builder(default)]
    price_protection_points: u32,
    /// If liquidation of positions should be triggered when maintenance margin is breached.
    #[builder(default)]
    liquidation_enabled: bool,
    /// The ratio of equity to maintenance margin at which liquidation is triggered.
    /// A value of 1.0 means liquidation triggers when equity <= `maintenance_margin`.
    /// The comparison uses the ratio's shortest round-trip decimal representation.
    #[builder(default = 1.0)]
    liquidation_trigger_ratio: f64,
    /// If open orders should be canceled before closing positions during liquidation.
    #[builder(default = true)]
    liquidation_cancel_open_orders: bool,
    #[builder(default)]
    order_priority_reset_policy: OrderPriorityResetPolicy,
}

impl<S: backtest_venue_config_builder::IsComplete> BacktestVenueConfigBuilder<S> {
    /// Validates and builds the [`BacktestVenueConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation (see [`BacktestVenueConfig::validate`]).
    pub fn build(self) -> ConfigResult<BacktestVenueConfig> {
        let config = self.build_inner();
        config.validate()?;
        Ok(config)
    }

    #[cfg(feature = "python")]
    pub(crate) fn build_simulated(
        self,
        starting_balances: Vec<Money>,
        models: BehavioralModels,
        modules: Vec<SimulationModuleHandle>,
    ) -> ConfigResult<SimulatedVenueConfig> {
        // Runtime balances and models replace builder values; validate only the simulated
        // config to preserve Python's validation errors and their timing.
        let mut config = self.build_inner();
        let leverages = config.leverages.take().unwrap_or_default();
        build_simulated_venue(&config, starting_balances, leverages, models, modules)
    }
}

impl BacktestVenueConfig {
    /// Validates the venue configuration, collecting every field violation.
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation. Multiple validation failures are collected
    /// into one error.
    pub fn validate(&self) -> ConfigResult<()> {
        let mut errors = ConfigErrorCollector::new();

        if self.name.is_empty() {
            errors.push(ConfigError::empty_field("name"));
        } else if let Err(e) = Venue::new_checked(self.name.as_str()) {
            errors.push(ConfigError::invalid_value(
                "name",
                format!("must be a valid venue identifier ({e})"),
            ));
        }

        if let Some(default_leverage) = self.default_leverage {
            errors.check(
                default_leverage > Decimal::ZERO,
                ConfigError::range(
                    "default_leverage",
                    format!("must be positive, was {default_leverage}"),
                ),
            );
        }

        if let Some(leverages) = &self.leverages {
            for (instrument_id, leverage) in leverages {
                errors.check(
                    *leverage > Decimal::ZERO,
                    ConfigError::range(
                        "leverages",
                        format!("leverage for {instrument_id} must be positive, was {leverage}"),
                    ),
                );
            }
        }
        errors.check(
            self.liquidation_trigger_ratio.is_finite() && self.liquidation_trigger_ratio > 0.0,
            ConfigError::range(
                "liquidation_trigger_ratio",
                format!(
                    "must be a positive finite value, was {}",
                    self.liquidation_trigger_ratio
                ),
            ),
        );

        for balance in &self.starting_balances {
            if let Err(reason) = balance.parse::<Money>() {
                errors.push(ConfigError::invalid_format(
                    "starting_balances",
                    format!("a valid money string, was '{balance}' ({reason})"),
                ));
            }
        }

        errors.into_result()
    }

    #[must_use]
    pub fn name(&self) -> Ustr {
        self.name
    }

    #[must_use]
    pub fn oms_type(&self) -> OmsType {
        self.oms_type
    }

    #[must_use]
    pub fn account_type(&self) -> AccountType {
        self.account_type
    }

    #[must_use]
    pub fn book_type(&self) -> BookType {
        self.book_type
    }

    #[must_use]
    pub fn starting_balances(&self) -> &[String] {
        &self.starting_balances
    }

    #[must_use]
    pub fn routing(&self) -> bool {
        self.routing
    }

    #[must_use]
    pub fn frozen_account(&self) -> bool {
        self.frozen_account
    }

    #[must_use]
    pub fn reject_stop_orders(&self) -> bool {
        self.reject_stop_orders
    }

    #[must_use]
    pub fn support_gtd_orders(&self) -> bool {
        self.support_gtd_orders
    }

    #[must_use]
    pub fn support_contingent_orders(&self) -> bool {
        self.support_contingent_orders
    }

    #[must_use]
    pub fn use_position_ids(&self) -> bool {
        self.use_position_ids
    }

    #[must_use]
    pub fn use_random_ids(&self) -> bool {
        self.use_random_ids
    }

    #[must_use]
    pub fn use_reduce_only(&self) -> bool {
        self.use_reduce_only
    }

    #[must_use]
    pub fn use_message_queue(&self) -> bool {
        self.use_message_queue
    }

    #[must_use]
    pub fn bar_execution(&self) -> bool {
        self.bar_execution
    }

    #[must_use]
    pub fn bar_adaptive_high_low_ordering(&self) -> bool {
        self.bar_adaptive_high_low_ordering
    }

    #[must_use]
    pub fn trade_execution(&self) -> bool {
        self.trade_execution
    }

    #[must_use]
    pub fn use_market_order_acks(&self) -> bool {
        self.use_market_order_acks
    }

    #[must_use]
    pub fn use_futures_settlement_for_exercise(&self) -> bool {
        self.use_futures_settlement_for_exercise
    }

    #[must_use]
    pub fn liquidity_consumption(&self) -> bool {
        self.liquidity_consumption
    }

    #[must_use]
    pub fn allow_cash_borrowing(&self) -> bool {
        self.allow_cash_borrowing
    }

    #[must_use]
    pub fn order_priority_reset_policy(&self) -> OrderPriorityResetPolicy {
        self.order_priority_reset_policy
    }

    #[must_use]
    pub fn queue_position(&self) -> bool {
        self.queue_position
    }

    #[must_use]
    pub fn oto_trigger_mode(&self) -> OtoTriggerMode {
        self.oto_trigger_mode
    }

    #[must_use]
    pub fn defer_option_settlement(&self) -> bool {
        self.defer_option_settlement
    }

    #[must_use]
    pub fn base_currency(&self) -> Option<Currency> {
        self.base_currency
    }

    #[must_use]
    pub fn default_leverage(&self) -> Option<Decimal> {
        self.default_leverage
    }

    #[must_use]
    pub fn leverages(&self) -> Option<&AHashMap<InstrumentId, Decimal>> {
        self.leverages.as_ref()
    }

    #[must_use]
    pub fn fill_model(&self) -> Option<&FillModelAny> {
        self.fill_model.as_ref()
    }

    #[must_use]
    pub fn fee_model(&self) -> Option<&FeeModelAny> {
        self.fee_model.as_ref()
    }

    #[must_use]
    pub fn margin_model(&self) -> Option<&MarginModelAny> {
        self.margin_model.as_ref()
    }

    #[must_use]
    pub fn latency_model(&self) -> Option<&LatencyModelAny> {
        self.latency_model.as_ref()
    }

    #[must_use]
    pub fn modules(&self) -> &[SimulationModuleAny] {
        &self.modules
    }

    #[must_use]
    pub fn price_protection_points(&self) -> u32 {
        self.price_protection_points
    }

    #[must_use]
    pub fn liquidation_enabled(&self) -> bool {
        self.liquidation_enabled
    }

    #[must_use]
    pub fn liquidation_trigger_ratio(&self) -> f64 {
        self.liquidation_trigger_ratio
    }

    #[must_use]
    pub fn liquidation_cancel_open_orders(&self) -> bool {
        self.liquidation_cancel_open_orders
    }

    #[cfg(feature = "streaming")]
    pub(crate) fn to_simulated(&self) -> anyhow::Result<SimulatedVenueConfig> {
        let starting_balances: Vec<Money> = self
            .starting_balances()
            .iter()
            .map(|s| s.parse::<Money>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow::anyhow!("Invalid starting balance: {e}"))?;

        let leverages = self.leverages().cloned().unwrap_or_default();
        let fill_model = self.fill_model().cloned().unwrap_or_default().into();

        let fee_model = self
            .fee_model()
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "BacktestVenueConfig for '{}' requires an explicit fee_model, including an explicit zero-fee model",
                    self.name()
                )
            })?
            .into();

        let margin_model = self.margin_model().cloned().map(Into::into);

        let latency_model = self.latency_model().cloned().map(Into::into);

        let modules = self.modules().iter().cloned().map(Into::into).collect();

        let models = BehavioralModels {
            fill: fill_model,
            fee: fee_model,
            margin: margin_model,
            latency: latency_model,
        };

        Ok(build_simulated_venue(
            self,
            starting_balances,
            leverages,
            models,
            modules,
        )?)
    }
}

#[cfg(feature = "streaming")]
fn build_simulated_venue(
    config: &BacktestVenueConfig,
    starting_balances: Vec<Money>,
    leverages: AHashMap<InstrumentId, Decimal>,
    models: BehavioralModels,
    modules: Vec<SimulationModuleHandle>,
) -> ConfigResult<SimulatedVenueConfig> {
    SimulatedVenueConfig::builder()
        .venue(Venue::from(config.name().as_str()))
        .oms_type(config.oms_type())
        .account_type(config.account_type())
        .book_type(config.book_type())
        .starting_balances(starting_balances)
        .maybe_base_currency(config.base_currency())
        .maybe_default_leverage(config.default_leverage())
        .leverages(leverages)
        .fill_model(models.fill)
        .fee_model(models.fee)
        .maybe_margin_model(models.margin)
        .maybe_latency_model(models.latency)
        .modules(modules)
        .routing(config.routing())
        .reject_stop_orders(config.reject_stop_orders())
        .support_gtd_orders(config.support_gtd_orders())
        .support_contingent_orders(config.support_contingent_orders())
        .use_position_ids(config.use_position_ids())
        .use_random_ids(config.use_random_ids())
        .use_reduce_only(config.use_reduce_only())
        .use_message_queue(config.use_message_queue())
        .use_market_order_acks(config.use_market_order_acks())
        .use_futures_settlement_for_exercise(config.use_futures_settlement_for_exercise())
        .bar_execution(config.bar_execution())
        .bar_adaptive_high_low_ordering(config.bar_adaptive_high_low_ordering())
        .trade_execution(config.trade_execution())
        .liquidity_consumption(config.liquidity_consumption())
        .allow_cash_borrowing(config.allow_cash_borrowing())
        .frozen_account(config.frozen_account())
        .queue_position(config.queue_position())
        .order_priority_reset_policy(config.order_priority_reset_policy())
        .oto_full_trigger(config.oto_trigger_mode() == OtoTriggerMode::Full)
        .defer_option_settlement(config.defer_option_settlement())
        .price_protection_points(config.price_protection_points())
        .liquidation_enabled(config.liquidation_enabled())
        .liquidation_trigger_ratio(config.liquidation_trigger_ratio())
        .liquidation_cancel_open_orders(config.liquidation_cancel_open_orders())
        .build()
}

#[cfg(feature = "streaming")]
#[derive(Debug)]
pub(crate) struct BehavioralModels {
    pub(crate) fill: FillModelHandle,
    pub(crate) fee: FeeModelHandle,
    pub(crate) margin: Option<MarginModelHandle>,
    pub(crate) latency: Option<LatencyModelHandle>,
}

/// Represents the data configuration for one specific backtest run.
#[derive(Clone, Debug, bon::Builder)]
#[builder(finish_fn(name = build_inner, vis = ""))]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.backtest", from_py_object, unsendable)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.backtest")
)]
pub struct BacktestDataConfig {
    /// The type of data to query from the catalog.
    data_type: NautilusDataType,
    /// The catalog to query for instruments and replay data.
    #[cfg(feature = "streaming")]
    catalog: DataCatalogConfig,
    /// The instrument ID for the data configuration (single).
    instrument_id: Option<InstrumentId>,
    /// Multiple instrument IDs for the data configuration.
    instrument_ids: Option<Vec<InstrumentId>>,
    /// The start time for the data configuration.
    start_time: Option<UnixNanos>,
    /// The end time for the data configuration.
    end_time: Option<UnixNanos>,
    /// The additional filter expressions for the data catalog query.
    filter_expr: Option<String>,
    /// The client ID for the data configuration.
    client_id: Option<ClientId>,
    /// The metadata for the data catalog query.
    metadata: Option<AHashMap<String, String>>,
    /// The bar specification for the data catalog query.
    bar_spec: Option<BarSpecification>,
    /// Explicit bar type strings for the data catalog query (e.g. "EUR/USD.SIM-1-MINUTE-LAST-EXTERNAL").
    bar_types: Option<Vec<String>>,
    /// If directory-based file registration should be used for more efficient loading.
    #[builder(default)]
    optimize_file_loading: bool,
    /// If order book deltas should replay as `OrderBookDeltas` batches closed by the `F_LAST` flag.
    #[builder(default = true)]
    batch_deltas: bool,
    /// Optional instrument class filter when `data_type` is `Instrument`.
    instrument_type: Option<NautilusInstrumentType>,
    /// Backend-specific query parameters forwarded to catalog data queries (not startup instrument loads).
    params: Option<Params>,
}

impl<S: backtest_data_config_builder::IsComplete> BacktestDataConfigBuilder<S> {
    /// Validates and builds the [`BacktestDataConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation (see [`BacktestDataConfig::validate`]).
    pub fn build(self) -> ConfigResult<BacktestDataConfig> {
        let config = self.build_inner();
        config.validate()?;
        Ok(config)
    }
}

impl BacktestDataConfig {
    /// Validates the data configuration, collecting every field violation.
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation. Multiple validation failures are collected
    /// into one error.
    pub fn validate(&self) -> ConfigResult<()> {
        let mut errors = ConfigErrorCollector::new();

        errors.check(
            matches!(
                self.data_type,
                NautilusDataType::OrderBookDelta
                    | NautilusDataType::OrderBookDepth
                    | NautilusDataType::QuoteTick
                    | NautilusDataType::TradeTick
                    | NautilusDataType::Bar
                    | NautilusDataType::MarkPriceUpdate
                    | NautilusDataType::IndexPriceUpdate
                    | NautilusDataType::FundingRateUpdate
                    | NautilusDataType::OptionGreeks
                    | NautilusDataType::InstrumentStatus
                    | NautilusDataType::InstrumentClose
                    | NautilusDataType::Instrument
            ),
            ConfigError::unsupported_value(
                "data_type",
                format!("{} is not supported by BacktestDataConfig", self.data_type),
            ),
        );

        #[cfg(feature = "streaming")]
        {
            if self.catalog.path().trim().is_empty() {
                errors.push(ConfigError::empty_field("catalog.path"));
            }

            errors.collect(self.catalog.validate());
        }

        if let (Some(start), Some(end)) = (self.start_time, self.end_time) {
            errors.check(
                start <= end,
                ConfigError::range(
                    "start_time",
                    format!("must be <= end_time, was {start} > {end}"),
                ),
            );
        }

        let has_identifier = self.instrument_id.is_some()
            || self
                .instrument_ids
                .as_ref()
                .is_some_and(|ids| !ids.is_empty())
            || self.bar_types.as_ref().is_some_and(|bars| !bars.is_empty());
        errors.check(
            has_identifier,
            ConfigError::required_one_of(["instrument_id", "instrument_ids", "bar_types"]),
        );

        if self.instrument_type.is_some() {
            errors.check(
                self.data_type == NautilusDataType::Instrument,
                ConfigError::dependency(
                    "instrument_type",
                    "data_type",
                    "requires data_type to be Instrument",
                ),
            );
        }

        if let Some(params) = &self.params {
            errors.check(
                !params.contains_key("optimize_file_loading"),
                ConfigError::invalid_value(
                    "params",
                    "must not contain 'optimize_file_loading'; use the optimize_file_loading field instead",
                ),
            );

            if self.data_type == NautilusDataType::Instrument {
                errors.check(
                    !params.contains_key("only_last"),
                    ConfigError::invalid_value(
                        "params",
                        "must not contain 'only_last' for Instrument data; replay always disables only_last",
                    ),
                );
            }
        }

        errors.into_result()
    }

    #[must_use]
    pub const fn data_type(&self) -> &NautilusDataType {
        &self.data_type
    }

    /// Returns the catalog queried for instruments and replay data.
    #[must_use]
    #[cfg(feature = "streaming")]
    pub const fn catalog(&self) -> &DataCatalogConfig {
        &self.catalog
    }

    #[must_use]
    pub fn instrument_id(&self) -> Option<InstrumentId> {
        self.instrument_id
    }

    #[must_use]
    pub fn instrument_ids(&self) -> Option<&[InstrumentId]> {
        self.instrument_ids.as_deref()
    }

    #[must_use]
    pub fn start_time(&self) -> Option<UnixNanos> {
        self.start_time
    }

    #[must_use]
    pub fn end_time(&self) -> Option<UnixNanos> {
        self.end_time
    }

    #[must_use]
    pub fn filter_expr(&self) -> Option<&str> {
        self.filter_expr.as_deref()
    }

    #[must_use]
    pub fn client_id(&self) -> Option<ClientId> {
        self.client_id
    }

    #[must_use]
    pub fn metadata(&self) -> Option<&AHashMap<String, String>> {
        self.metadata.as_ref()
    }

    #[must_use]
    pub fn bar_spec(&self) -> Option<BarSpecification> {
        self.bar_spec
    }

    #[must_use]
    pub fn bar_types(&self) -> Option<&[String]> {
        self.bar_types.as_deref()
    }

    #[must_use]
    pub fn optimize_file_loading(&self) -> bool {
        self.optimize_file_loading
    }

    #[must_use]
    pub fn batch_deltas(&self) -> bool {
        self.batch_deltas
    }

    #[must_use]
    pub const fn instrument_type(&self) -> Option<NautilusInstrumentType> {
        self.instrument_type
    }

    #[must_use]
    pub const fn params(&self) -> Option<&Params> {
        self.params.as_ref()
    }

    /// Constructs identifier strings for catalog queries.
    ///
    /// Follows the same logic as Python's `BacktestDataConfig.query`:
    /// - For bars: prefer `bar_types`, else construct from instrument(s) + `bar_spec` + "-EXTERNAL"
    /// - For other types: use `instrument_id` or `instrument_ids`
    #[must_use]
    pub fn query_identifiers(&self) -> Option<Vec<String>> {
        if let Some(bar_types) = self.explicit_bar_types() {
            return Some(bar_types.to_vec());
        }

        if self.data_type == NautilusDataType::Bar {
            // Construct from instrument_id + bar_spec
            if let Some(bar_spec) = &self.bar_spec {
                if let Some(id) = self.instrument_id {
                    return Some(vec![format!("{id}-{bar_spec}-EXTERNAL")]);
                }

                if let Some(ids) = &self.instrument_ids {
                    let bar_types: Vec<String> = ids
                        .iter()
                        .map(|id| format!("{id}-{bar_spec}-EXTERNAL"))
                        .collect();

                    if !bar_types.is_empty() {
                        return Some(bar_types);
                    }
                }
            }
        }

        // Fallback: instrument_id or instrument_ids
        if let Some(id) = self.instrument_id {
            return Some(vec![id.to_string()]);
        }

        if let Some(ids) = &self.instrument_ids {
            let strs: Vec<String> = ids.iter().map(ToString::to_string).collect();
            if !strs.is_empty() {
                return Some(strs);
            }
        }

        None
    }

    /// Returns the instrument IDs selected by this config.
    ///
    /// For bar data, a nonempty `bar_types` list takes precedence over instrument selectors.
    /// Each selected bar type contributes its instrument ID.
    ///
    /// # Errors
    ///
    /// Returns an error if a selected bar type string cannot be parsed.
    pub fn get_instrument_ids(&self) -> anyhow::Result<Vec<InstrumentId>> {
        let bar_types = if let Some(bar_types) = self.explicit_bar_types() {
            bar_types
        } else {
            if let Some(id) = self.instrument_id {
                return Ok(vec![id]);
            }

            if let Some(ids) = &self.instrument_ids {
                return Ok(ids.clone());
            }

            self.bar_types().unwrap_or_default()
        };

        bar_types
            .iter()
            .map(|bt| {
                bt.parse::<BarType>()
                    .map(|b| b.instrument_id())
                    .map_err(|_| anyhow::anyhow!("Invalid bar type string: '{bt}'"))
            })
            .collect()
    }

    fn explicit_bar_types(&self) -> Option<&[String]> {
        self.bar_types()
            .filter(|bar_types| self.data_type == NautilusDataType::Bar && !bar_types.is_empty())
    }
}

/// Represents the configuration for one specific backtest run.
/// This includes a backtest engine with its actors and strategies, with the external inputs of venues and data.
#[derive(Clone, Debug, bon::Builder)]
#[builder(finish_fn(name = build_inner, vis = ""))]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.backtest", from_py_object, unsendable)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.backtest")
)]
pub struct BacktestRunConfig {
    /// The unique identifier for this run configuration.
    #[builder(default = UUID4::new().to_string())]
    id: String,
    /// The venue configurations for the backtest run.
    venues: Vec<BacktestVenueConfig>,
    /// The data configurations for the backtest run.
    data: Vec<BacktestDataConfig>,
    /// The backtest engine configuration (the core system kernel).
    #[builder(default)]
    engine: BacktestEngineConfig,
    /// The number of data points to process in each chunk during streaming mode
    /// (range `[1, 1_000_000]`).
    /// If `None`, the backtest will run without streaming, loading all data at once.
    chunk_size: Option<usize>,
    /// If exceptions during build or run should interrupt processing.
    #[builder(default)]
    raise_exception: bool,
    /// If the backtest engine should be disposed on completion of the run.
    /// If `True`, then will drop data and all state.
    /// If `False`, then will *only* drop data.
    #[builder(default = true)]
    dispose_on_completion: bool,
    /// The start datetime (UTC) for the backtest run.
    /// If `None` engine runs from the start of the data.
    start: Option<UnixNanos>,
    /// The end datetime (UTC) for the backtest run.
    /// If `None` engine runs to the end of the data.
    end: Option<UnixNanos>,
}

impl<S: backtest_run_config_builder::IsComplete> BacktestRunConfigBuilder<S> {
    /// Validates and builds the [`BacktestRunConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation (see [`BacktestRunConfig::validate`]).
    pub fn build(self) -> ConfigResult<BacktestRunConfig> {
        let config = self.build_inner();
        config.validate()?;
        Ok(config)
    }
}

impl BacktestRunConfig {
    /// Validates the run configuration, collecting every field violation.
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation. Multiple validation failures are collected
    /// into one error.
    pub fn validate(&self) -> ConfigResult<()> {
        let mut errors = ConfigErrorCollector::new();

        if self.venues.is_empty() {
            errors.push(ConfigError::empty_field("venues"));
        }

        if let (Some(start), Some(end)) = (self.start, self.end) {
            errors.check(
                start <= end,
                ConfigError::range("start", format!("must be <= end, was {start} > {end}")),
            );
        }

        if let Some(chunk_size) = self.chunk_size {
            errors.check(
                (1..=MAX_BACKTEST_CHUNK_SIZE).contains(&chunk_size),
                ConfigError::range(
                    "chunk_size",
                    format!("must be in range [1, {MAX_BACKTEST_CHUNK_SIZE}], was {chunk_size}"),
                ),
            );
        }

        errors.into_result()
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn venues(&self) -> &[BacktestVenueConfig] {
        &self.venues
    }

    #[must_use]
    pub fn data(&self) -> &[BacktestDataConfig] {
        &self.data
    }

    #[must_use]
    pub fn engine(&self) -> &BacktestEngineConfig {
        &self.engine
    }

    #[must_use]
    pub fn chunk_size(&self) -> Option<usize> {
        self.chunk_size
    }

    #[must_use]
    pub fn raise_exception(&self) -> bool {
        self.raise_exception
    }

    #[must_use]
    pub fn dispose_on_completion(&self) -> bool {
        self.dispose_on_completion
    }

    #[must_use]
    pub fn start(&self) -> Option<UnixNanos> {
        self.start
    }

    #[must_use]
    pub fn end(&self) -> Option<UnixNanos> {
        self.end
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "streaming")]
    use nautilus_core::{
        Params,
        string::secret::{REDACTED, SecretString},
    };
    use nautilus_execution::models::fee::MakerTakerFeeModel;
    #[cfg(feature = "streaming")]
    use nautilus_persistence::config::{CatalogBackendType, CatalogCompression};
    #[cfg(feature = "python")]
    use pyo3::{
        Python,
        types::{PyAnyMethods, PyDict, PyDictMethods},
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(false, false, false)]
    #[case(false, true, true)]
    #[case(true, false, true)]
    #[case(true, true, true)]
    fn test_engine_logging_bypass(
        #[case] engine_bypass: bool,
        #[case] logger_bypass: bool,
        #[case] expected_bypass: bool,
    ) {
        let logging = LoggerConfig {
            bypass_logging: logger_bypass,
            ..Default::default()
        };

        let config = BacktestEngineConfig::builder()
            .bypass_logging(engine_bypass)
            .logging(logging)
            .build();

        assert_eq!(config.logging().bypass_logging, expected_bypass);
    }

    macro_rules! minimal_builder {
        () => {
            BacktestVenueConfig::builder()
                .name("SIM")
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
        };
    }

    macro_rules! data_builder {
        ($data_type:expr, $catalog_path:expr) => {{
            let builder = BacktestDataConfig::builder().data_type($data_type);
            #[cfg(feature = "streaming")]
            let builder = builder.catalog(DataCatalogConfig::new($catalog_path, None, None));
            builder
        }};
    }

    #[rstest]
    #[case(NautilusDataType::OrderBookDelta)]
    #[case(NautilusDataType::OrderBookDepth)]
    #[case(NautilusDataType::QuoteTick)]
    #[case(NautilusDataType::TradeTick)]
    #[case(NautilusDataType::Bar)]
    #[case(NautilusDataType::MarkPriceUpdate)]
    #[case(NautilusDataType::IndexPriceUpdate)]
    #[case(NautilusDataType::FundingRateUpdate)]
    #[case(NautilusDataType::OptionGreeks)]
    #[case(NautilusDataType::InstrumentStatus)]
    #[case(NautilusDataType::InstrumentClose)]
    fn test_data_config_accepts_supported_family(#[case] data_type: NautilusDataType) {
        let config = data_builder!(data_type.clone(), "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build()
            .unwrap();

        assert_eq!(config.data_type(), &data_type);
    }

    #[rstest]
    fn test_data_config_accepts_the_instrument_family() {
        let config = data_builder!(NautilusDataType::Instrument, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build()
            .unwrap();

        assert_eq!(config.data_type(), &NautilusDataType::Instrument);
    }

    #[rstest]
    #[case(NautilusDataType::Custom { type_name: "Signal".to_string() })]
    fn test_data_config_rejects_unsupported_family(#[case] data_type: NautilusDataType) {
        let error = data_builder!(data_type.clone(), "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build()
            .unwrap_err();

        assert_eq!(
            error,
            ConfigError::unsupported_value(
                "data_type",
                format!("{data_type} is not supported by BacktestDataConfig"),
            ),
        );
    }

    macro_rules! minimal_simulated_builder {
        () => {
            SimulatedVenueConfig::builder()
                .venue(Venue::from("SIM"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        };
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    fn test_venue_config_forwards_runtime_policy() {
        let instrument_id = InstrumentId::from("EUR/USD.SIM");
        let config = minimal_builder!()
            .starting_balances(vec!["12_345 USD".to_string()])
            .base_currency(Currency::USD())
            .default_leverage(Decimal::new(25, 1))
            .leverages(AHashMap::from_iter([(instrument_id, Decimal::new(35, 1))]))
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
            .routing(true)
            .reject_stop_orders(false)
            .support_gtd_orders(false)
            .support_contingent_orders(false)
            .use_position_ids(false)
            .use_random_ids(true)
            .use_reduce_only(false)
            .use_message_queue(false)
            .use_market_order_acks(true)
            .use_futures_settlement_for_exercise(true)
            .bar_execution(false)
            .bar_adaptive_high_low_ordering(true)
            .trade_execution(false)
            .liquidity_consumption(true)
            .allow_cash_borrowing(true)
            .frozen_account(true)
            .queue_position(true)
            .oto_trigger_mode(OtoTriggerMode::Full)
            .defer_option_settlement(false)
            .price_protection_points(7)
            .liquidation_enabled(true)
            .liquidation_trigger_ratio(1.5)
            .liquidation_cancel_open_orders(false)
            .order_priority_reset_policy(OrderPriorityResetPolicy::AnyModify)
            .build()
            .unwrap();

        let runtime = config.to_simulated().unwrap();

        assert_eq!(runtime.venue, Venue::from("SIM"));
        assert_eq!(runtime.oms_type, OmsType::Netting);
        assert_eq!(runtime.account_type, AccountType::Margin);
        assert_eq!(runtime.book_type, BookType::L1_MBP);
        assert_eq!(runtime.starting_balances, vec![Money::from("12_345 USD")]);
        assert_eq!(runtime.base_currency, Some(Currency::USD()));
        assert_eq!(runtime.default_leverage, Some(Decimal::new(25, 1)));
        assert_eq!(
            runtime.leverages,
            AHashMap::from_iter([(instrument_id, Decimal::new(35, 1))])
        );
        assert_eq!(
            (
                runtime.routing,
                runtime.reject_stop_orders,
                runtime.support_gtd_orders,
                runtime.support_contingent_orders,
                runtime.use_position_ids,
                runtime.use_random_ids,
                runtime.use_reduce_only,
                runtime.use_message_queue,
                runtime.use_market_order_acks
            ),
            (true, false, false, false, false, true, false, false, true),
        );
        assert_eq!(
            (
                runtime.bar_execution,
                runtime.bar_adaptive_high_low_ordering,
                runtime.trade_execution,
                runtime.liquidity_consumption,
                runtime.allow_cash_borrowing,
                runtime.frozen_account,
                runtime.queue_position,
                runtime.oto_full_trigger,
                runtime.defer_option_settlement
            ),
            (false, true, false, true, true, true, true, true, false),
        );
        assert_eq!(runtime.price_protection_points, 7);
        assert!(runtime.use_futures_settlement_for_exercise);
        assert!(runtime.liquidation_enabled);
        assert_eq!(
            runtime.liquidation_trigger_ratio.to_bits(),
            1.5_f64.to_bits()
        );
        assert!(!runtime.liquidation_cancel_open_orders);
        assert_eq!(
            runtime.order_priority_reset_policy,
            OrderPriorityResetPolicy::AnyModify
        );
    }

    #[rstest]
    fn test_minimal_config_is_valid() {
        let config = minimal_builder!().build().unwrap();
        assert!(config.use_message_queue());
        assert!(config.defer_option_settlement());
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_order_priority_reset_policy_python_keyword(
        #[values(
            OrderPriorityResetPolicy::PriceChange,
            OrderPriorityResetPolicy::PriceOrQuantityIncrease,
            OrderPriorityResetPolicy::AnyModify
        )]
        policy: OrderPriorityResetPolicy,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            kwargs
                .set_item("order_priority_reset_policy", policy)
                .unwrap();
            let config = py
                .get_type::<BacktestVenueConfig>()
                .call(
                    ("SIM", "NETTING", "MARGIN", vec!["1_000 USD"]),
                    Some(&kwargs),
                )
                .unwrap();
            assert_eq!(
                config
                    .getattr("order_priority_reset_policy")
                    .unwrap()
                    .extract::<OrderPriorityResetPolicy>()
                    .unwrap(),
                policy
            );
            let config = config.extract::<BacktestVenueConfig>().unwrap();
            assert_eq!(config.order_priority_reset_policy(), policy);
        });
    }

    #[rstest]
    fn test_order_priority_reset_policy_defaults_and_builder() {
        let defaults = minimal_builder!().build().unwrap();
        assert_eq!(
            defaults.order_priority_reset_policy(),
            OrderPriorityResetPolicy::PriceChange
        );
        assert_eq!(
            minimal_simulated_builder!()
                .build()
                .unwrap()
                .order_priority_reset_policy,
            OrderPriorityResetPolicy::PriceChange
        );
        let config = minimal_builder!()
            .order_priority_reset_policy(OrderPriorityResetPolicy::AnyModify)
            .build()
            .unwrap();
        assert_eq!(
            config.order_priority_reset_policy(),
            OrderPriorityResetPolicy::AnyModify
        );
    }

    #[rstest]
    fn test_default_leverage_is_optional() {
        let config = minimal_builder!().build().unwrap();

        assert_eq!(config.default_leverage(), None);
    }

    #[rstest]
    fn test_empty_name_rejected() {
        let result = BacktestVenueConfig::builder()
            .name("")
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .build();
        assert!(matches!(result, Err(ConfigError::EmptyField { field }) if field == "name"));
    }

    #[rstest]
    #[case("   ")]
    #[case("vénue")]
    fn test_invalid_venue_name_rejected(#[case] name: &str) {
        let result = BacktestVenueConfig::builder()
            .name(name)
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .build();
        assert!(matches!(result, Err(ConfigError::InvalidValue { field, .. }) if field == "name"));
    }

    #[rstest]
    #[case(Decimal::ZERO)]
    #[case(Decimal::from(-1))]
    fn test_non_positive_default_leverage_rejected(#[case] leverage: Decimal) {
        let result = minimal_builder!().default_leverage(leverage).build();
        assert!(
            matches!(result, Err(ConfigError::Range { field, .. }) if field == "default_leverage")
        );
    }

    #[rstest]
    fn test_non_positive_instrument_leverage_rejected() {
        let mut leverages = AHashMap::new();
        leverages.insert(InstrumentId::from("ESZ21.GLBX"), Decimal::ZERO);
        let result = minimal_builder!().leverages(leverages).build();
        assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "leverages"));
    }

    #[rstest]
    #[case(Decimal::ZERO)]
    #[case(Decimal::from(-1))]
    fn test_simulated_non_positive_instrument_leverage_rejected(#[case] leverage: Decimal) {
        let mut leverages = AHashMap::new();
        leverages.insert(InstrumentId::from("ESZ21.GLBX"), leverage);
        let result = minimal_simulated_builder!().leverages(leverages).build();
        assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "leverages"));
    }

    #[rstest]
    fn test_simulated_positive_instrument_leverage_accepted() {
        let mut leverages = AHashMap::new();
        leverages.insert(InstrumentId::from("ESZ21.GLBX"), Decimal::from(10));
        let result = minimal_simulated_builder!().leverages(leverages).build();
        assert!(result.is_ok());
    }

    #[rstest]
    #[case(0.0)]
    #[case(-1.0)]
    #[case(f64::INFINITY)]
    #[case(f64::NAN)]
    fn test_invalid_liquidation_trigger_ratio_rejected(#[case] ratio: f64) {
        let result = minimal_builder!().liquidation_trigger_ratio(ratio).build();
        assert!(
            matches!(result, Err(ConfigError::Range { field, .. }) if field == "liquidation_trigger_ratio")
        );
    }

    #[rstest]
    fn test_unparsable_starting_balance_rejected() {
        let result = minimal_builder!()
            .starting_balances(vec!["not a balance".to_string()])
            .build();
        assert!(
            matches!(result, Err(ConfigError::InvalidFormat { field, .. }) if field == "starting_balances")
        );
    }

    #[rstest]
    fn test_valid_starting_balance_accepted() {
        let result = minimal_builder!()
            .starting_balances(vec!["1_000_000 USD".to_string()])
            .build();
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_multiple_violations_collected() {
        let result = BacktestVenueConfig::builder()
            .name("")
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .default_leverage(Decimal::ZERO)
            .starting_balances(vec!["bad".to_string()])
            .build();
        let ConfigError::Multiple { errors } = result.unwrap_err() else {
            panic!("expected ConfigError::Multiple");
        };
        assert_eq!(errors.len(), 3);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ConfigError::EmptyField { field } if field == "name"))
        );
        assert!(
            errors.iter().any(
                |e| matches!(e, ConfigError::Range { field, .. } if field == "default_leverage")
            )
        );
        assert!(errors.iter().any(
            |e| matches!(e, ConfigError::InvalidFormat { field, .. } if field == "starting_balances")
        ));
    }

    #[rstest]
    fn test_minimal_data_config_is_valid() {
        let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build();
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_data_config_preserves_instrument_type_and_params() {
        let params = Params::new(indexmap::IndexMap::from([(
            "snapshot_id".to_string(),
            serde_json::json!(42),
        )]));

        let config = data_builder!(NautilusDataType::Instrument, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .instrument_type(NautilusInstrumentType::Equity)
            .params(params.clone())
            .build()
            .unwrap();

        assert_eq!(
            config.instrument_type(),
            Some(NautilusInstrumentType::Equity)
        );
        assert_eq!(config.params(), Some(&params));
    }

    #[rstest]
    fn test_data_config_rejects_instrument_type_for_non_instrument_data() {
        let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("EUR/USD.SIM"))
            .instrument_type(NautilusInstrumentType::Equity)
            .build();
        assert!(matches!(
            result,
            Err(ConfigError::Dependency { field, depends_on, .. })
                if field == "instrument_type" && depends_on == "data_type"
        ));
    }

    #[rstest]
    fn test_data_config_rejects_optimize_file_loading_in_params() {
        let params = Params::new(indexmap::IndexMap::from([(
            "optimize_file_loading".to_string(),
            serde_json::json!(true),
        )]));

        let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("EUR/USD.SIM"))
            .params(params)
            .build();
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue { field, .. }) if field == "params"
        ));
    }

    #[rstest]
    fn test_data_config_rejects_only_last_in_params_for_instrument_data() {
        let params = Params::new(indexmap::IndexMap::from([(
            "only_last".to_string(),
            serde_json::json!(true),
        )]));

        let result = data_builder!(NautilusDataType::Instrument, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .params(params)
            .build();
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue { field, .. }) if field == "params"
        ));
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    #[case("")]
    #[case("   ")]
    fn test_empty_catalog_path_rejected(#[case] catalog_path: &str) {
        let result = data_builder!(NautilusDataType::QuoteTick, catalog_path.to_string())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build();
        assert!(
            matches!(result, Err(ConfigError::EmptyField { field }) if field == "catalog.path")
        );
    }

    #[rstest]
    fn test_inverted_time_range_rejected() {
        let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .start_time(UnixNanos::from(5_000_000_000_u64))
            .end_time(UnixNanos::from(1_000_000_000_u64))
            .build();
        assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "start_time"));
    }

    #[rstest]
    fn test_equal_time_range_accepted() {
        let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .start_time(UnixNanos::from(1_000_000_000_u64))
            .end_time(UnixNanos::from(1_000_000_000_u64))
            .build();
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_missing_identifier_rejected() {
        let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string()).build();
        assert!(matches!(result, Err(ConfigError::RequiredOneOf { fields }) if fields.len() == 3));
    }

    #[rstest]
    fn test_empty_instrument_ids_rejected() {
        let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
            .instrument_ids(vec![])
            .build();
        assert!(matches!(result, Err(ConfigError::RequiredOneOf { .. })));
    }

    #[rstest]
    fn test_bar_types_satisfies_identifier_requirement() {
        let result = data_builder!(NautilusDataType::Bar, "/tmp/catalog".to_string())
            .bar_types(vec!["ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string()])
            .build();
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_data_config_multiple_violations_collected() {
        let result = data_builder!(NautilusDataType::QuoteTick, String::new())
            .start_time(UnixNanos::from(5_000_000_000_u64))
            .end_time(UnixNanos::from(1_000_000_000_u64))
            .build();
        let ConfigError::Multiple { errors } = result.unwrap_err() else {
            panic!("expected ConfigError::Multiple");
        };

        assert_eq!(errors.len(), 2 + usize::from(cfg!(feature = "streaming")));
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    #[case::local("/data/catalog", "file", "file:///data/catalog")]
    #[case::object_store("bucket/history", "s3", "s3://bucket/history")]
    fn test_data_config_preserves_catalog_connection_settings(
        #[case] path: &str,
        #[case] protocol: &str,
        #[case] uri: &str,
    ) {
        let options =
            AHashMap::from([("region".to_string(), SecretString::from("ap-southeast-2"))]);

        let params = Params::new(indexmap::IndexMap::from([(
            "snapshot_id".to_string(),
            serde_json::json!(7),
        )]));
        let catalog = DataCatalogConfig::builder()
            .path(path.to_string())
            .name("history".to_string())
            .fs_protocol(protocol.to_string())
            .catalog_backend(CatalogBackendType::External("Research".to_string()))
            .batch_size(512)
            .compression(CatalogCompression::Snappy)
            .max_row_group_size(2048)
            .params(params.clone())
            .fs_rust_storage_options(options.clone())
            .read_only(true)
            .build()
            .unwrap();
        let config = BacktestDataConfig::builder()
            .data_type(NautilusDataType::QuoteTick)
            .catalog(catalog.clone())
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build()
            .unwrap();
        let connect = config.catalog().connect_config();

        assert_eq!(config.catalog(), &catalog);
        assert_eq!(config.catalog().fs_rust_storage_options(), Some(&options));
        assert_eq!(connect.uri, uri);
        assert_eq!(
            connect.storage_options,
            Some(AHashMap::from([(
                "region".to_string(),
                "ap-southeast-2".to_string()
            )]))
        );
        assert_eq!(connect.batch_size, Some(512));
        assert_eq!(connect.compression, Some(CatalogCompression::Snappy));
        assert_eq!(connect.max_row_group_size, Some(2048));
        assert_eq!(connect.params, Some(params));
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    #[case::batch_size("batch_size")]
    #[case::row_group("max_row_group_size")]
    fn test_data_config_validates_deserialized_catalog(#[case] field: &str) {
        let catalog: DataCatalogConfig = serde_json::from_value(serde_json::json!({
            "path": "/data/catalog",
            (field): 0,
        }))
        .unwrap();
        let error = BacktestDataConfig::builder()
            .data_type(NautilusDataType::QuoteTick)
            .catalog(catalog)
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build()
            .unwrap_err();

        assert_eq!(
            error,
            ConfigError::range(
                field,
                "must be a positive number of rows; omit the field for the backend default",
            )
        );
    }

    #[cfg(feature = "streaming")]
    #[rstest]
    fn test_data_config_debug_redacts_storage_option_values() {
        let catalog = DataCatalogConfig::builder()
            .path("/tmp/catalog".to_string())
            .fs_rust_storage_options(AHashMap::from([(
                "aws_secret_access_key".to_string(),
                SecretString::from("rust-secret-sentinel"),
            )]))
            .build()
            .unwrap();
        let config = BacktestDataConfig::builder()
            .data_type(NautilusDataType::QuoteTick)
            .catalog(catalog)
            .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
            .build()
            .unwrap();

        let debug_output = format!("{config:?}");

        assert!(!debug_output.contains("rust-secret-sentinel"));
        assert!(debug_output.contains(&format!(
            "fs_rust_storage_options: Some({{\"aws_secret_access_key\": {REDACTED}}})"
        )));
    }

    macro_rules! minimal_sim_builder {
        () => {
            SimulatedVenueConfig::builder()
                .venue(Venue::from("SIM"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        };
    }

    #[rstest]
    fn test_minimal_sim_config_is_valid() {
        let config = minimal_sim_builder!().build().unwrap();
        assert!(config.defer_option_settlement);
        assert!(!config.use_futures_settlement_for_exercise);
    }

    #[rstest]
    fn test_empty_starting_balances_rejected() {
        let result = SimulatedVenueConfig::builder()
            .venue(Venue::from("SIM"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build();
        assert!(
            matches!(result, Err(ConfigError::EmptyField { field }) if field == "starting_balances")
        );
    }

    #[rstest]
    #[case(Decimal::ZERO)]
    #[case(Decimal::from(-1))]
    fn test_non_positive_sim_default_leverage_rejected(#[case] leverage: Decimal) {
        let result = minimal_sim_builder!().default_leverage(leverage).build();
        assert!(
            matches!(result, Err(ConfigError::Range { field, .. }) if field == "default_leverage")
        );
    }

    #[rstest]
    fn test_positive_sim_default_leverage_accepted() {
        assert!(
            minimal_sim_builder!()
                .default_leverage(Decimal::from(5))
                .build()
                .is_ok()
        );
    }

    #[rstest]
    #[case(0.0)]
    #[case(-1.0)]
    #[case(f64::INFINITY)]
    #[case(f64::NAN)]
    fn test_invalid_sim_liquidation_trigger_ratio_rejected(#[case] ratio: f64) {
        let result = minimal_sim_builder!()
            .liquidation_trigger_ratio(ratio)
            .build();
        assert!(
            matches!(result, Err(ConfigError::Range { field, .. }) if field == "liquidation_trigger_ratio")
        );
    }

    fn minimal_venue() -> BacktestVenueConfig {
        minimal_builder!().build().unwrap()
    }

    #[rstest]
    fn test_minimal_run_config_is_valid() {
        let result = BacktestRunConfig::builder()
            .venues(vec![minimal_venue()])
            .data(vec![])
            .build();
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_run_config_requires_venues() {
        let result = BacktestRunConfig::builder()
            .venues(vec![])
            .data(vec![])
            .build();
        assert!(matches!(result, Err(ConfigError::EmptyField { field }) if field == "venues"));
    }

    #[rstest]
    fn test_run_config_inverted_time_range_rejected() {
        let result = BacktestRunConfig::builder()
            .venues(vec![minimal_venue()])
            .data(vec![])
            .start(UnixNanos::from(5_000_000_000_u64))
            .end(UnixNanos::from(1_000_000_000_u64))
            .build();
        assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "start"));
    }

    #[rstest]
    fn test_run_config_equal_time_range_accepted() {
        let result = BacktestRunConfig::builder()
            .venues(vec![minimal_venue()])
            .data(vec![])
            .start(UnixNanos::from(1_000_000_000_u64))
            .end(UnixNanos::from(1_000_000_000_u64))
            .build();
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_run_config_accepts_chunk_size() {
        let config = BacktestRunConfig::builder()
            .venues(vec![minimal_venue()])
            .data(vec![])
            .chunk_size(10)
            .build()
            .unwrap();
        assert_eq!(config.chunk_size(), Some(10));
    }

    #[rstest]
    fn test_run_config_accepts_maximum_chunk_size() {
        let config = BacktestRunConfig::builder()
            .venues(vec![minimal_venue()])
            .data(vec![])
            .chunk_size(MAX_BACKTEST_CHUNK_SIZE)
            .build()
            .unwrap();

        assert_eq!(config.chunk_size(), Some(MAX_BACKTEST_CHUNK_SIZE));
    }

    #[rstest]
    fn test_run_config_zero_chunk_size_rejected() {
        let result = BacktestRunConfig::builder()
            .venues(vec![minimal_venue()])
            .data(vec![])
            .chunk_size(0)
            .build();
        assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "chunk_size"));
    }

    #[rstest]
    #[case(MAX_BACKTEST_CHUNK_SIZE + 1)]
    #[case(usize::MAX)]
    fn test_run_config_rejects_oversized_chunk_size(#[case] chunk_size: usize) {
        let result = BacktestRunConfig::builder()
            .venues(vec![minimal_venue()])
            .data(vec![])
            .chunk_size(chunk_size)
            .build();

        assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "chunk_size"));
    }

    #[rstest]
    fn test_run_config_multiple_violations_collected() {
        let result = BacktestRunConfig::builder()
            .venues(vec![])
            .data(vec![])
            .start(UnixNanos::from(5_000_000_000_u64))
            .end(UnixNanos::from(1_000_000_000_u64))
            .build();
        let ConfigError::Multiple { errors } = result.unwrap_err() else {
            panic!("expected ConfigError::Multiple");
        };
        assert_eq!(errors.len(), 2);
    }
}
