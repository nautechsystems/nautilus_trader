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

//! Provides a configuration for `RiskEngine` instances.

use ahash::{AHashMap, AHashSet};
use nautilus_common::{
    config::{ConfigError, ConfigErrorCollector, ConfigResult},
    throttler::RateLimit,
};
use nautilus_core::DurationNanos;
use nautilus_model::{
    enums::TradingState,
    identifiers::{InstrumentId, Venue},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Configuration for `RiskEngineConfig` instances.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.risk", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.risk")
)]
#[cfg_attr(
    feature = "python",
    expect(
        clippy::unsafe_derive_deserialize,
        reason = "config deserializes plain fields; unsafe methods come from generated PyO3 integration"
    )
)]
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[builder(finish_fn(name = build_inner, vis = ""))]
#[serde(default, deny_unknown_fields)]
pub struct RiskEngineConfig {
    /// Whether to bypass risk checks and order rate limits.
    #[builder(default)]
    pub bypass: bool,
    /// Rate limit for order submission commands.
    #[builder(default = RateLimit::new(100, DurationNanos::from_secs(1)))]
    pub max_order_submit: RateLimit,
    /// Rate limit for order modifications, counting each batch child separately.
    #[builder(default = RateLimit::new(100, DurationNanos::from_secs(1)))]
    pub max_order_modify: RateLimit,
    /// Maximum notional per order by instrument, in each instrument's quote currency.
    #[builder(default)]
    pub max_notional_per_order: AHashMap<InstrumentId, Decimal>,
    /// Venues whose execution clients enforce whole-position conditional exits.
    ///
    /// Validated exits skip bounds that apply only to their placeholder quantity and notional.
    #[builder(default)]
    pub full_position_exit_venues: AHashSet<Venue>,
    /// Whether to emit additional debug logs.
    #[builder(default)]
    pub debug: bool,
    /// Initial trading state for risk control enforcement (defaults to [`TradingState::Active`]).
    ///
    /// [`RiskEngine::reset`](super::RiskEngine::reset) restores this state. Validation fails when
    /// `bypass` is `true` and this field is not [`TradingState::Active`].
    #[builder(default)]
    pub initial_trading_state: TradingState,
}

impl<S: risk_engine_config_builder::IsComplete> RiskEngineConfigBuilder<S> {
    /// Validates and builds the [`RiskEngineConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation (see [`RiskEngineConfig::validate`]).
    pub fn build(self) -> ConfigResult<RiskEngineConfig> {
        let config = self.build_inner();
        config.validate()?;
        Ok(config)
    }
}

impl RiskEngineConfig {
    /// Validates that `initial_trading_state` is compatible with `bypass`.
    ///
    /// # Errors
    ///
    /// Returns an error if `bypass` is `true` and `initial_trading_state` is not
    /// [`TradingState::Active`].
    pub fn validate_initial_trading_state(&self) -> ConfigResult<()> {
        if self.bypass && self.initial_trading_state != TradingState::Active {
            return Err(ConfigError::invalid_value(
                "initial_trading_state",
                "cannot be non-ACTIVE when bypass is enabled",
            ));
        }

        Ok(())
    }

    /// Validates the risk engine configuration, collecting every field violation.
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation. Multiple validation failures are collected
    /// into one error.
    pub fn validate(&self) -> ConfigResult<()> {
        let mut errors = ConfigErrorCollector::new();

        for (instrument_id, notional) in &self.max_notional_per_order {
            errors.check(
                *notional > Decimal::ZERO,
                ConfigError::range(
                    "max_notional_per_order",
                    format!("notional for {instrument_id} must be positive, was {notional}"),
                ),
            );
        }

        errors.collect(self.validate_initial_trading_state());

        errors.into_result()
    }
}

impl Default for RiskEngineConfig {
    fn default() -> Self {
        Self::builder()
            .build()
            .expect("default `RiskEngineConfig` should be valid")
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_default_config_is_valid() {
        let config = RiskEngineConfig::builder().build().unwrap();

        assert!(config.full_position_exit_venues.is_empty());
        assert_eq!(config.initial_trading_state, TradingState::Active);
    }

    #[rstest]
    #[case(TradingState::Active)]
    #[case(TradingState::Reducing)]
    #[case(TradingState::Halted)]
    fn test_initial_trading_state_accepted_when_not_bypassed(#[case] state: TradingState) {
        let config = RiskEngineConfig::builder()
            .initial_trading_state(state)
            .build()
            .unwrap();

        assert_eq!(config.initial_trading_state, state);
    }

    #[rstest]
    #[case(TradingState::Reducing)]
    #[case(TradingState::Halted)]
    fn test_bypass_with_non_active_initial_trading_state_rejected(#[case] state: TradingState) {
        let result = RiskEngineConfig::builder()
            .bypass(true)
            .initial_trading_state(state)
            .build();

        assert!(
            matches!(result, Err(ConfigError::InvalidValue { field, .. }) if field == "initial_trading_state")
        );
    }

    #[rstest]
    fn test_bypass_with_active_initial_trading_state_accepted() {
        let config = RiskEngineConfig::builder()
            .bypass(true)
            .initial_trading_state(TradingState::Active)
            .build()
            .unwrap();

        assert!(config.bypass);
        assert_eq!(config.initial_trading_state, TradingState::Active);
    }

    #[rstest]
    #[case(Decimal::ZERO)]
    #[case(Decimal::from(-1))]
    fn test_non_positive_notional_rejected(#[case] notional: Decimal) {
        let mut notionals = AHashMap::new();
        notionals.insert(InstrumentId::from("ESZ21.GLBX"), notional);
        let result = RiskEngineConfig::builder()
            .max_notional_per_order(notionals)
            .build();
        assert!(
            matches!(result, Err(ConfigError::Range { field, .. }) if field == "max_notional_per_order")
        );
    }

    #[rstest]
    fn test_positive_notional_accepted() {
        let mut notionals = AHashMap::new();
        notionals.insert(InstrumentId::from("ESZ21.GLBX"), Decimal::from(1_000_000));
        let result = RiskEngineConfig::builder()
            .max_notional_per_order(notionals)
            .build();
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_multiple_violations_collected() {
        let mut notionals = AHashMap::new();
        notionals.insert(InstrumentId::from("ESZ21.GLBX"), Decimal::ZERO);
        notionals.insert(InstrumentId::from("CLZ21.NYMEX"), Decimal::from(-1));
        let result = RiskEngineConfig::builder()
            .max_notional_per_order(notionals)
            .build();
        let ConfigError::Multiple { errors } = result.unwrap_err() else {
            panic!("expected ConfigError::Multiple");
        };
        assert_eq!(errors.len(), 2);
        assert!(errors.iter().all(
            |e| matches!(e, ConfigError::Range { field, .. } if field == "max_notional_per_order")
        ));
    }
}
