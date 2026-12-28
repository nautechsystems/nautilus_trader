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

//! Configuration for sandbox execution client.

use ahash::AHashMap;
use nautilus_common::config::{ConfigError, ConfigResult, check_unique_values};
use nautilus_execution::{
    matching_engine::config::{OrderMatchingEngineConfig, OrderPriorityResetPolicy},
    models::{fee::FeeModelAny, fill::FillModelAny, latency::LatencyModelAny},
};
use nautilus_model::{
    accounts::margin_model::MarginModelAny,
    enums::{AccountType, BookType, OmsType},
    identifiers::{AccountId, InstrumentId, Venue},
    types::{Currency, Money},
};
use rust_decimal::Decimal;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, IgnoredAny},
};

/// Configuration for `SandboxExecutionClient` instances.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.sandbox", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.sandbox")
)]
pub struct SandboxExecutionClientConfig {
    /// The account ID for this client.
    #[builder(default = AccountId::from("SANDBOX-001"))]
    pub account_id: AccountId,
    /// The venue for this sandbox execution client.
    #[builder(default = Venue::new("SANDBOX"))]
    pub venue: Venue,
    /// The starting balances for this sandbox venue.
    #[builder(default)]
    pub starting_balances: Vec<Money>,
    /// The base currency for this venue (None for multi-currency).
    pub base_currency: Option<Currency>,
    /// The order management system type used by the exchange.
    #[builder(default = OmsType::Netting)]
    pub oms_type: OmsType,
    /// The account type for the client.
    #[builder(default = AccountType::Margin)]
    pub account_type: AccountType,
    /// The account default leverage (for margin accounts).
    #[builder(default = Decimal::ONE)]
    pub default_leverage: Decimal,
    /// Per-instrument leverage overrides.
    #[builder(default)]
    pub leverages: AHashMap<InstrumentId, Decimal>,
    /// The order book type for the matching engine.
    #[builder(default = BookType::L1_MBP)]
    pub book_type: BookType,
    /// The fill model for sandbox matching engines.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_fill_model",
        deserialize_with = "deserialize_fill_model"
    )]
    pub fill_model: Option<FillModelAny>,
    /// The fee model for sandbox matching engines.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_fee_model",
        deserialize_with = "deserialize_fee_model"
    )]
    pub fee_model: Option<FeeModelAny>,
    /// The margin model for the sandbox margin account.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_margin_model",
        deserialize_with = "deserialize_margin_model"
    )]
    pub margin_model: Option<MarginModelAny>,
    /// The latency model for sandbox matching engines.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_latency_model",
        deserialize_with = "deserialize_latency_model"
    )]
    pub latency_model: Option<LatencyModelAny>,
    /// If True, account balances won't change (frozen).
    #[builder(default)]
    pub frozen_account: bool,
    /// If bars should be processed by the matching engine (and move the market).
    #[builder(default = true)]
    pub bar_execution: bool,
    /// If trades should be processed by the matching engine (and move the market).
    #[builder(default = true)]
    pub trade_execution: bool,
    /// If stop orders are rejected on submission if trigger price is in the market.
    #[builder(default = true)]
    pub reject_stop_orders: bool,
    /// If orders with GTD time in force will be supported by the venue.
    #[builder(default = true)]
    pub support_gtd_orders: bool,
    /// If contingent orders will be supported/respected by the venue.
    #[builder(default = true)]
    pub support_contingent_orders: bool,
    /// If venue position IDs will be generated on order fills.
    #[builder(default = true)]
    pub use_position_ids: bool,
    /// If venue order IDs and position IDs will be random UUID4's.
    /// Trade IDs are always deterministic and not affected by this flag.
    #[builder(default)]
    pub use_random_ids: bool,
    /// If the `reduce_only` execution instruction on orders will be enforced.
    /// If false, reduce-only orders are rejected.
    #[builder(default = true)]
    pub use_reduce_only: bool,
    /// If limit order queue position tracking is enabled during trade execution.
    #[builder(default)]
    pub queue_position: bool,
    /// If simulated fills should consume order book liquidity.
    #[builder(default)]
    pub liquidity_consumption: bool,
    /// If bar high/low processing order adapts to the bar's shape.
    #[builder(default)]
    pub bar_adaptive_high_low_ordering: bool,
    /// If `OrderAccepted` events should be generated for market orders.
    #[builder(default)]
    pub use_market_order_acks: bool,
    /// If OTO child orders wait for a full parent fill before release.
    #[builder(default)]
    pub oto_full_trigger: bool,
    /// Exchange-calculated price boundary for aggressive market fills.
    ///
    /// A value of `0` disables protection.
    #[builder(default)]
    pub price_protection_points: u32,
    /// The queue-priority reset policy for successful modify commands.
    #[builder(default)]
    pub order_priority_reset_policy: OrderPriorityResetPolicy,
    /// If positions are liquidated when maintenance margin is breached.
    #[builder(default)]
    pub liquidation_enabled: bool,
    /// The equity-to-maintenance-margin ratio at or below which liquidation triggers.
    /// The comparison uses the ratio's shortest round-trip decimal representation.
    #[builder(default = 1.0)]
    pub liquidation_trigger_ratio: f64,
    /// If open orders are canceled before liquidating positions.
    #[builder(default = true)]
    pub liquidation_cancel_open_orders: bool,
}

impl SandboxExecutionClientConfig {
    /// Validates the starting balances and liquidation trigger ratio.
    ///
    /// # Errors
    ///
    /// Returns an error if a starting-balance currency repeats, or if
    /// `liquidation_trigger_ratio` is not positive and finite.
    pub fn validate(&self) -> ConfigResult<()> {
        let currencies: Vec<_> = self
            .starting_balances
            .iter()
            .map(|balance| balance.currency)
            .collect();
        check_unique_values("starting_balances", &currencies)?;

        if !self.liquidation_trigger_ratio.is_finite() || self.liquidation_trigger_ratio <= 0.0 {
            return Err(ConfigError::range(
                "liquidation_trigger_ratio",
                format!(
                    "must be a positive finite value, was {}",
                    self.liquidation_trigger_ratio
                ),
            ));
        }

        Ok(())
    }

    /// Creates an [`OrderMatchingEngineConfig`] from this sandbox config.
    #[must_use]
    pub fn to_matching_engine_config(&self) -> OrderMatchingEngineConfig {
        let price_protection = if self.price_protection_points == 0 {
            None
        } else {
            Some(self.price_protection_points)
        };

        OrderMatchingEngineConfig::builder()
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
            .maybe_price_protection_points(price_protection)
            .build()
    }
}

impl Default for SandboxExecutionClientConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

fn serialize_fill_model<S>(
    fill_model: &Option<FillModelAny>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match fill_model {
        None => serializer.serialize_none(),
        Some(_) => Err(serde::ser::Error::custom(
            "SandboxExecutionClientConfig.fill_model is runtime-only and cannot be serialized",
        )),
    }
}

fn deserialize_fill_model<'de, D>(deserializer: D) -> Result<Option<FillModelAny>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<IgnoredAny>::deserialize(deserializer)?;

    match value {
        None => Ok(None),
        Some(_) => Err(de::Error::custom(
            "SandboxExecutionClientConfig.fill_model must be configured at runtime, not deserialized",
        )),
    }
}

fn serialize_fee_model<S>(fee_model: &Option<FeeModelAny>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match fee_model {
        None => serializer.serialize_none(),
        Some(_) => Err(serde::ser::Error::custom(
            "SandboxExecutionClientConfig.fee_model is runtime-only and cannot be serialized",
        )),
    }
}

fn deserialize_fee_model<'de, D>(deserializer: D) -> Result<Option<FeeModelAny>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<IgnoredAny>::deserialize(deserializer)?;

    match value {
        None => Ok(None),
        Some(_) => Err(de::Error::custom(
            "SandboxExecutionClientConfig.fee_model must be configured at runtime, not deserialized",
        )),
    }
}

fn serialize_margin_model<S>(
    margin_model: &Option<MarginModelAny>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match margin_model {
        None => serializer.serialize_none(),
        Some(_) => Err(serde::ser::Error::custom(
            "SandboxExecutionClientConfig.margin_model is runtime-only and cannot be serialized",
        )),
    }
}

fn deserialize_margin_model<'de, D>(deserializer: D) -> Result<Option<MarginModelAny>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<IgnoredAny>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(_) => Err(de::Error::custom(
            "SandboxExecutionClientConfig.margin_model must be configured at runtime, not deserialized",
        )),
    }
}

fn serialize_latency_model<S>(
    latency_model: &Option<LatencyModelAny>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match latency_model {
        None => serializer.serialize_none(),
        Some(_) => Err(serde::ser::Error::custom(
            "SandboxExecutionClientConfig.latency_model is runtime-only and cannot be serialized",
        )),
    }
}

fn deserialize_latency_model<'de, D>(deserializer: D) -> Result<Option<LatencyModelAny>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<IgnoredAny>::deserialize(deserializer)?;

    match value {
        None => Ok(None),
        Some(_) => Err(de::Error::custom(
            "SandboxExecutionClientConfig.latency_model must be configured at runtime, not deserialized",
        )),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::DurationNanos;
    use nautilus_execution::models::{
        fee::{FeeModelAny, ProbabilityPriceFeeModel},
        fill::{DefaultFillModel, FillModelAny},
        latency::{LatencyModelAny, StaticLatencyModel},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    #[rstest]
    fn test_exec_config_toml_empty_uses_defaults() {
        let config: SandboxExecutionClientConfig = toml::from_str("").unwrap();
        let expected = SandboxExecutionClientConfig::default();
        assert_eq!(config.account_id, expected.account_id);
        assert_eq!(config.venue, expected.venue);
        assert_eq!(config.oms_type, expected.oms_type);
        assert_eq!(config.account_type, expected.account_type);
        assert_eq!(config.default_leverage, expected.default_leverage);
        assert_eq!(config.book_type, expected.book_type);
        assert!(config.fill_model.is_none());
        assert!(config.fee_model.is_none());
        assert!(config.margin_model.is_none());
        assert!(config.latency_model.is_none());
        assert_eq!(config.bar_execution, expected.bar_execution);
        assert_eq!(config.trade_execution, expected.trade_execution);
        assert_eq!(config.use_position_ids, expected.use_position_ids);
        assert!(!config.queue_position);
        assert_eq!(
            config.order_priority_reset_policy,
            OrderPriorityResetPolicy::PriceChange
        );
        assert!(!config.liquidity_consumption);
        assert!(!config.bar_adaptive_high_low_ordering);
        assert!(!config.use_market_order_acks);
        assert!(!config.oto_full_trigger);
        assert_eq!(config.price_protection_points, 0);
        assert!(!config.liquidation_enabled);
        assert_eq!(config.liquidation_trigger_ratio, 1.0);
        assert!(config.liquidation_cancel_open_orders);
    }

    #[rstest]
    fn test_to_matching_engine_config_forwards_matching_knobs() {
        let config = SandboxExecutionClientConfig {
            queue_position: true,
            order_priority_reset_policy: OrderPriorityResetPolicy::AnyModify,
            liquidity_consumption: true,
            bar_adaptive_high_low_ordering: true,
            use_market_order_acks: true,
            oto_full_trigger: true,
            price_protection_points: 100,
            ..SandboxExecutionClientConfig::default()
        };
        let engine_config = config.to_matching_engine_config();

        assert!(engine_config.queue_position);
        assert_eq!(
            engine_config.order_priority_reset_policy,
            OrderPriorityResetPolicy::AnyModify
        );
        assert!(engine_config.liquidity_consumption);
        assert!(engine_config.bar_adaptive_high_low_ordering);
        assert!(engine_config.use_market_order_acks);
        assert!(engine_config.oto_full_trigger);
        assert_eq!(engine_config.price_protection_points, Some(100));
    }

    #[rstest]
    fn test_exec_config_toml_margin_model_is_runtime_only() {
        let deserialized =
            toml::from_str::<SandboxExecutionClientConfig>("margin_model = 'custom'");

        let config = SandboxExecutionClientConfig {
            margin_model: Some(MarginModelAny::default()),
            ..Default::default()
        };

        let serialized = toml::Value::try_from(&config);

        assert!(
            deserialized
                .unwrap_err()
                .to_string()
                .contains("margin_model must be configured at runtime")
        );
        assert!(
            serialized
                .unwrap_err()
                .to_string()
                .contains("margin_model is runtime-only")
        );
    }

    #[rstest]
    fn test_exec_config_toml_rejects_fill_model_field() {
        let result =
            toml::from_str::<SandboxExecutionClientConfig>("fill_model = \"runtime-only\"");

        assert!(result.is_err());
    }

    #[rstest]
    fn test_exec_config_toml_rejects_fee_model_field() {
        let result = toml::from_str::<SandboxExecutionClientConfig>("fee_model = \"runtime-only\"");

        assert!(result.is_err());
    }

    #[rstest]
    fn test_exec_config_toml_rejects_latency_model_field() {
        let result =
            toml::from_str::<SandboxExecutionClientConfig>("latency_model = \"runtime-only\"");

        assert!(result.is_err());
    }

    #[rstest]
    fn test_exec_config_toml_rejects_serializing_runtime_fee_model() {
        let config = SandboxExecutionClientConfig {
            fee_model: Some(FeeModelAny::ProbabilityPrice(
                ProbabilityPriceFeeModel::new(dec!(0.01), dec!(0.02)),
            )),
            ..SandboxExecutionClientConfig::default()
        };

        let result = toml::Value::try_from(&config);

        assert!(result.is_err());
    }

    #[rstest]
    fn test_exec_config_toml_rejects_serializing_runtime_fill_model() {
        let config = SandboxExecutionClientConfig {
            fill_model: Some(FillModelAny::Default(DefaultFillModel::default())),
            ..SandboxExecutionClientConfig::default()
        };

        let result = toml::Value::try_from(&config);

        assert!(result.is_err());
    }

    #[rstest]
    fn test_exec_config_toml_rejects_serializing_runtime_latency_model() {
        let config = SandboxExecutionClientConfig {
            latency_model: Some(LatencyModelAny::Static(StaticLatencyModel::new(
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::ZERO,
                DurationNanos::ZERO,
            ))),
            ..SandboxExecutionClientConfig::default()
        };

        let result = toml::Value::try_from(&config);

        assert!(result.is_err());
    }

    #[rstest]
    #[case::same_currency(vec![Money::from("100 USD"), Money::from("200 USD")], true)]
    #[case::same_balance(vec![Money::from("100 USD"), Money::from("100 USD")], true)]
    #[case::distinct(vec![Money::from("100 USD"), Money::from("200 EUR")], false)]
    #[case::empty(vec![], false)]
    fn test_starting_balance_currency_uniqueness(
        #[case] starting_balances: Vec<Money>,
        #[case] duplicate: bool,
    ) {
        let config = SandboxExecutionClientConfig {
            starting_balances: starting_balances.clone(),
            ..Default::default()
        };

        let expected = if duplicate {
            Err(ConfigError::duplicate("starting_balances", None))
        } else {
            Ok(())
        };

        assert_eq!(config.validate(), expected);
        assert_eq!(config.starting_balances, starting_balances);
    }

    #[rstest]
    #[case::positive(1.2, true)]
    #[case::zero(0.0, false)]
    #[case::negative(-1.0, false)]
    #[case::nan(f64::NAN, false)]
    #[case::infinite(f64::INFINITY, false)]
    fn test_liquidation_trigger_ratio_range(#[case] ratio: f64, #[case] valid: bool) {
        let config = SandboxExecutionClientConfig {
            liquidation_trigger_ratio: ratio,
            ..Default::default()
        };

        let expected = if valid {
            Ok(())
        } else {
            Err(ConfigError::range(
                "liquidation_trigger_ratio",
                format!("must be a positive finite value, was {ratio}"),
            ))
        };

        assert_eq!(config.validate(), expected);
    }
}
