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

use std::num::NonZeroUsize;

use jiff::Timestamp;
use nautilus_common::{
    actor::DataActorConfig,
    config::{ConfigError, ConfigErrorCollector, ConfigResult},
};
use nautilus_core::Params;
use nautilus_model::{
    data::bar::BarType,
    enums::BookType,
    identifiers::{ClientId, InstrumentId},
};
use serde::{Deserialize, Serialize};

/// Configuration for the data tester actor.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[builder(finish_fn(name = build_inner, vis = ""))]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.testkit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.testkit")
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "tester configuration exposes independent scenario toggles"
)]
#[allow(
    clippy::unsafe_derive_deserialize,
    reason = "config type deserializes plain field values; unsafe PyO3 methods are unrelated"
)]
pub struct DataTesterConfig {
    /// Base data actor configuration.
    #[builder(default)]
    pub base: DataActorConfig,
    /// Instrument IDs to subscribe to.
    #[builder(default)]
    pub instrument_ids: Vec<InstrumentId>,
    /// Client ID to use for subscriptions.
    pub client_id: Option<ClientId>,
    /// Bar types to subscribe to.
    pub bar_types: Option<Vec<BarType>>,
    /// Whether to subscribe to order book deltas.
    #[builder(default = false)]
    pub subscribe_book_deltas: bool,
    /// Whether to subscribe to order book depth snapshots.
    #[builder(default = false)]
    pub subscribe_book_depth: bool,
    /// Whether to subscribe to order book at interval.
    #[builder(default = false)]
    pub subscribe_book_at_interval: bool,
    /// Whether to subscribe to quotes.
    #[builder(default = false)]
    pub subscribe_quotes: bool,
    /// Whether to subscribe to trades.
    #[builder(default = false)]
    pub subscribe_trades: bool,
    /// Whether to subscribe to mark prices.
    #[builder(default = false)]
    pub subscribe_mark_prices: bool,
    /// Whether to subscribe to index prices.
    #[builder(default = false)]
    pub subscribe_index_prices: bool,
    /// Whether to subscribe to funding rates.
    #[builder(default = false)]
    pub subscribe_funding_rates: bool,
    /// Whether to subscribe to bars.
    #[builder(default = false)]
    pub subscribe_bars: bool,
    /// Whether to subscribe to instrument updates.
    #[builder(default = false)]
    pub subscribe_instrument: bool,
    /// Whether to subscribe to instrument status.
    #[builder(default = false)]
    pub subscribe_instrument_status: bool,
    /// Whether to subscribe to instrument close.
    #[builder(default = false)]
    pub subscribe_instrument_close: bool,
    /// Whether to subscribe to option greeks.
    #[builder(default = false)]
    pub subscribe_option_greeks: bool,
    /// Optional parameters passed to all subscribe calls.
    pub subscribe_params: Option<Params>,
    /// Optional parameters passed to all request calls.
    pub request_params: Option<Params>,
    /// Whether unsubscribe is supported on stop.
    #[builder(default = true)]
    pub can_unsubscribe: bool,
    /// Whether to request instruments on start.
    #[builder(default = false)]
    pub request_instruments: bool,
    /// Whether to request historical quotes.
    #[builder(default = false)]
    pub request_quotes: bool,
    /// Whether to request historical trades.
    #[builder(default = false)]
    pub request_trades: bool,
    /// Whether to request historical bars.
    #[builder(default = false)]
    pub request_bars: bool,
    /// Whether to request order book snapshots.
    #[builder(default = false)]
    pub request_book_snapshot: bool,
    /// Whether to request historical order book deltas on start.
    #[builder(default = false)]
    pub request_book_deltas: bool,
    /// Whether to request historical funding rates.
    #[builder(default = false)]
    pub request_funding_rates: bool,
    /// Book type for order book subscriptions.
    #[builder(default = BookType::L2_MBP)]
    pub book_type: BookType,
    /// Order book depth for subscriptions.
    pub book_depth: Option<usize>,
    // TODO: Support book_group_size when order book grouping is implemented
    /// Order book interval in milliseconds for `at_interval` subscriptions.
    #[builder(default = 1000)]
    pub book_interval_ms: usize,
    /// Number of order book levels to print when logging.
    #[builder(default = 10)]
    pub book_levels_to_print: usize,
    /// Whether to manage local order book from deltas.
    #[builder(default = true)]
    pub manage_book: bool,
    /// Whether to log received data.
    #[builder(default = true)]
    pub log_data: bool,
    /// Stats logging interval in seconds (0 to disable).
    #[builder(default = 5)]
    pub stats_interval_secs: u64,
    /// Start time for historical book deltas, quotes, trades, bars, and funding rates.
    /// The default lookback is one hour, or seven days for funding rates, from the configured end
    /// or current time.
    pub request_start: Option<Timestamp>,
    /// End time for historical book deltas, quotes, trades, bars, and funding rates.
    /// `None` leaves the request end unset.
    pub request_end: Option<Timestamp>,
    /// Requested record limit for historical book deltas, quotes, trades, bars, and funding rates.
    pub request_limit: Option<NonZeroUsize>,
}

impl<S: data_tester_config_builder::IsComplete> DataTesterConfigBuilder<S> {
    /// Validates and builds the [`DataTesterConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation (see [`DataTesterConfig::validate`]).
    pub fn build(self) -> ConfigResult<DataTesterConfig> {
        let config = self.build_inner();
        config.validate()?;
        Ok(config)
    }
}

impl DataTesterConfig {
    /// Validates the data tester configuration, collecting every field violation.
    ///
    /// # Errors
    ///
    /// Returns an error if any field fails validation. Multiple validation failures are collected
    /// into one error.
    pub fn validate(&self) -> ConfigResult<()> {
        let mut errors = ConfigErrorCollector::new();

        errors.check(
            self.book_interval_ms > 0,
            ConfigError::range("book_interval_ms", "must be positive, was 0"),
        );

        if let Some(book_depth) = self.book_depth {
            errors.check(
                book_depth > 0,
                ConfigError::range("book_depth", "must be positive, was 0"),
            );
        }

        if let (Some(start), Some(end)) = (self.request_start, self.request_end) {
            errors.check(
                start <= end,
                ConfigError::range("request_start", "must not be later than request_end"),
            );
        }

        errors.into_result()
    }

    /// Creates a new [`DataTesterConfig`] instance with minimal settings.
    #[must_use]
    pub fn new(client_id: ClientId, instrument_ids: Vec<InstrumentId>) -> Self {
        Self {
            base: DataActorConfig::default(),
            instrument_ids,
            client_id: Some(client_id),
            bar_types: None,
            subscribe_book_deltas: false,
            subscribe_book_depth: false,
            subscribe_book_at_interval: false,
            subscribe_quotes: false,
            subscribe_trades: false,
            subscribe_mark_prices: false,
            subscribe_index_prices: false,
            subscribe_funding_rates: false,
            subscribe_bars: false,

            subscribe_instrument: false,
            subscribe_instrument_status: false,
            subscribe_instrument_close: false,
            subscribe_option_greeks: false,
            subscribe_params: None,
            request_params: None,
            can_unsubscribe: true,
            request_instruments: false,
            request_quotes: false,
            request_trades: false,
            request_bars: false,
            request_book_snapshot: false,
            request_book_deltas: false,
            request_funding_rates: false,
            book_type: BookType::L2_MBP,
            book_depth: None,
            book_interval_ms: 1000,
            book_levels_to_print: 10,
            manage_book: true,
            log_data: true,
            stats_interval_secs: 5,
            request_start: None,
            request_end: None,
            request_limit: None,
        }
    }
}

impl Default for DataTesterConfig {
    fn default() -> Self {
        Self::builder()
            .build()
            .expect("default DataTesterConfig should be valid")
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_default_config_is_valid() {
        assert!(DataTesterConfig::builder().build().is_ok());
    }

    #[rstest]
    fn test_zero_book_interval_ms_rejected() {
        let result = DataTesterConfig::builder().book_interval_ms(0).build();
        assert!(
            matches!(result, Err(ConfigError::Range { field, .. }) if field == "book_interval_ms")
        );
    }

    #[rstest]
    fn test_zero_book_depth_rejected() {
        let result = DataTesterConfig::builder().book_depth(0).build();
        assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "book_depth"));
    }

    #[rstest]
    #[case(1, true)]
    #[case(0, true)]
    #[case(-1, false)]
    fn test_request_window_validation(#[case] end_seconds: i64, #[case] valid: bool) {
        let start = Timestamp::from_second(1_700_000_000).unwrap();
        let end = start + jiff::SignedDuration::from_secs(end_seconds);
        let result = DataTesterConfig::builder()
            .request_start(start)
            .request_end(end)
            .build();

        if valid {
            let config = result.unwrap();
            assert_eq!(config.request_start, Some(start));
            assert_eq!(config.request_end, Some(end));
        } else {
            assert!(matches!(result, Err(ConfigError::Range { field, reason })
                if field == "request_start" && reason == "must not be later than request_end"));
        }
    }

    #[rstest]
    fn test_request_bounds_serde_roundtrip() {
        let start = Timestamp::from_second(1_700_000_000).unwrap();
        let end = Timestamp::from_second(1_700_000_123).unwrap();
        let limit = NonZeroUsize::new(37).unwrap();
        let config = DataTesterConfig::builder()
            .request_start(start)
            .request_end(end)
            .request_limit(limit)
            .build()
            .unwrap();

        let value = serde_json::to_value(config).unwrap();
        let decoded: DataTesterConfig = serde_json::from_value(value).unwrap();

        assert_eq!(decoded.request_start, Some(start));
        assert_eq!(decoded.request_end, Some(end));
        assert_eq!(decoded.request_limit, Some(limit));
    }
}
