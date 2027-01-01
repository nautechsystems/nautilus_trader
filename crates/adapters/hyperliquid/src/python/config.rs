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

//! Python bindings for Hyperliquid configuration.

use nautilus_core::{python::to_pyvalue_err, string::secret::SecretString};
use nautilus_live::config::InstrumentProviderConfig;
use nautilus_model::identifiers::AccountId;
use nautilus_network::websocket::TransportBackend;
use pyo3::prelude::*;

use crate::{
    common::enums::HyperliquidEnvironment,
    config::{HyperliquidDataClientConfig, HyperliquidExecutionClientConfig},
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl HyperliquidDataClientConfig {
    /// Configuration for the Hyperliquid data client.
    ///
    /// The `stale_stream_*` options control the stream health monitor. With recovery
    /// enabled, the monitor warns on the first stale check and acts once per recovery
    /// cooldown while the stream remains stale.
    ///
    /// Stale compact `l2` books, including depth-only, and stale `l2Book` streams with
    /// delta subscriptions, including depth that shares those streams, use per-book
    /// recovery. The client resubscribes until a fresh snapshot arrives.
    ///
    /// Stale depth-only `l2Book` streams and stale BBO streams receive targeted
    /// resubscriptions. `l2Book` resubscriptions preserve the original precision options.
    /// The client requests a full WebSocket reconnect after
    /// `stale_stream_max_targeted_resubscribes` attempts without fresh data. Fresh data
    /// resets the recovery ladder.
    ///
    /// See [Stream health and recovery](https://nautilustrader.io/docs/nightly/integrations/hyperliquid/#stream-health-and-recovery)
    /// in the Hyperliquid integration guide.
    #[new]
    #[pyo3(signature = (
        environment = None,
        private_key = None,
        base_url_http = None,
        base_url_ws = None,
        proxy_url = None,
        http_timeout_secs = None,
        ws_timeout_secs = None,
        update_instruments_interval_mins = None,
        transport_backend = None,
        stale_stream_receive_timeout_secs = None,
        stream_health_check_interval_secs = None,
        stale_stream_warning_cooldown_secs = None,
        stale_stream_recovery_enabled = None,
        stale_stream_recovery_cooldown_secs = None,
        stale_stream_max_targeted_resubscribes = None,
        book_snapshot_timeout_secs = None,
        book_feed = None,
        instrument_provider = None,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        environment: Option<HyperliquidEnvironment>,
        private_key: Option<String>,
        base_url_http: Option<String>,
        base_url_ws: Option<String>,
        proxy_url: Option<String>,
        http_timeout_secs: Option<u64>,
        ws_timeout_secs: Option<u64>,
        update_instruments_interval_mins: Option<u64>,
        transport_backend: Option<TransportBackend>,
        stale_stream_receive_timeout_secs: Option<u64>,
        stream_health_check_interval_secs: Option<u64>,
        stale_stream_warning_cooldown_secs: Option<u64>,
        stale_stream_recovery_enabled: Option<bool>,
        stale_stream_recovery_cooldown_secs: Option<u64>,
        stale_stream_max_targeted_resubscribes: Option<u32>,
        book_snapshot_timeout_secs: Option<u64>,
        book_feed: Option<String>,
        instrument_provider: Option<InstrumentProviderConfig>,
    ) -> PyResult<Self> {
        let defaults = Self::default();
        let book_feed = book_feed
            .map(|value| value.parse())
            .transpose()
            .map_err(|_| to_pyvalue_err("book_feed must be 'l2Book' or 'l2'"))?
            .unwrap_or(defaults.book_feed);

        Ok(Self {
            private_key: private_key.map(SecretString::from),
            base_url_http,
            base_url_ws,
            book_feed,
            proxy_url: proxy_url.map(SecretString::from),
            environment: environment.unwrap_or(defaults.environment),
            http_timeout_secs: http_timeout_secs.unwrap_or(defaults.http_timeout_secs),
            ws_timeout_secs: ws_timeout_secs.unwrap_or(defaults.ws_timeout_secs),
            stale_stream_receive_timeout_secs: stale_stream_receive_timeout_secs
                .unwrap_or(defaults.stale_stream_receive_timeout_secs),
            stream_health_check_interval_secs: stream_health_check_interval_secs
                .unwrap_or(defaults.stream_health_check_interval_secs),
            stale_stream_warning_cooldown_secs: stale_stream_warning_cooldown_secs
                .unwrap_or(defaults.stale_stream_warning_cooldown_secs),
            stale_stream_recovery_enabled: stale_stream_recovery_enabled
                .unwrap_or(defaults.stale_stream_recovery_enabled),
            stale_stream_recovery_cooldown_secs: stale_stream_recovery_cooldown_secs
                .unwrap_or(defaults.stale_stream_recovery_cooldown_secs),
            stale_stream_max_targeted_resubscribes: stale_stream_max_targeted_resubscribes
                .unwrap_or(defaults.stale_stream_max_targeted_resubscribes),
            book_snapshot_timeout_secs: book_snapshot_timeout_secs
                .unwrap_or(defaults.book_snapshot_timeout_secs),
            update_instruments_interval_mins: update_instruments_interval_mins
                .unwrap_or(defaults.update_instruments_interval_mins),
            transport_backend: transport_backend.unwrap_or(defaults.transport_backend),
            instrument_provider: instrument_provider.unwrap_or_default(),
        })
    }

    /// The fixed venue order book source.
    #[getter]
    fn book_feed(&self) -> &str {
        self.book_feed.as_ref()
    }

    #[getter]
    const fn has_proxy_url(&self) -> bool {
        self.proxy_url.is_some()
    }

    fn __repr__(&self) -> String {
        stringify!(HyperliquidDataClientConfig).to_string()
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl HyperliquidExecutionClientConfig {
    /// Configuration for the Hyperliquid execution client.
    #[new]
    #[pyo3(signature = (
        account_id = None,
        private_key = None,
        vault_address = None,
        account_address = None,
        environment = None,
        base_url_http = None,
        base_url_ws = None,
        base_url_exchange = None,
        proxy_url = None,
        http_timeout_secs = None,
        max_retries = None,
        retry_delay_initial_ms = None,
        retry_delay_max_ms = None,
        normalize_prices = None,
        market_order_slippage_bps = None,
        include_builder_attribution = None,
        ws_post_timeout_secs = None,
        transport_backend = None,
        scheduled_cancel_timeout_secs = None,
        product_types = None,
        perp_dexes = None,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        account_id: Option<AccountId>,
        private_key: Option<String>,
        vault_address: Option<String>,
        account_address: Option<String>,
        environment: Option<HyperliquidEnvironment>,
        base_url_http: Option<String>,
        base_url_ws: Option<String>,
        base_url_exchange: Option<String>,
        proxy_url: Option<String>,
        http_timeout_secs: Option<u64>,
        max_retries: Option<u32>,
        retry_delay_initial_ms: Option<u64>,
        retry_delay_max_ms: Option<u64>,
        normalize_prices: Option<bool>,
        market_order_slippage_bps: Option<u32>,
        include_builder_attribution: Option<bool>,
        ws_post_timeout_secs: Option<u64>,
        transport_backend: Option<TransportBackend>,
        scheduled_cancel_timeout_secs: Option<u64>,
        product_types: Option<Vec<crate::common::enums::HyperliquidProductType>>,
        perp_dexes: Option<Vec<String>>,
    ) -> Self {
        let defaults = Self::default();
        Self {
            account_id: account_id.unwrap_or(defaults.account_id),
            private_key: private_key.map(SecretString::from),
            vault_address,
            account_address,
            base_url_http,
            base_url_ws,
            base_url_exchange,
            proxy_url: proxy_url.map(SecretString::from),
            environment: environment.unwrap_or(defaults.environment),
            http_timeout_secs: http_timeout_secs.unwrap_or(defaults.http_timeout_secs),
            max_retries: max_retries.unwrap_or(defaults.max_retries),
            retry_delay_initial_ms: retry_delay_initial_ms
                .unwrap_or(defaults.retry_delay_initial_ms),
            retry_delay_max_ms: retry_delay_max_ms.unwrap_or(defaults.retry_delay_max_ms),
            normalize_prices: normalize_prices.unwrap_or(defaults.normalize_prices),
            market_order_slippage_bps: market_order_slippage_bps
                .unwrap_or(defaults.market_order_slippage_bps),
            include_builder_attribution: include_builder_attribution
                .unwrap_or(defaults.include_builder_attribution),
            ws_post_timeout_secs: ws_post_timeout_secs.unwrap_or(defaults.ws_post_timeout_secs),
            transport_backend: transport_backend.unwrap_or(defaults.transport_backend),
            outcome_settlement_poll_secs: defaults.outcome_settlement_poll_secs,
            scheduled_cancel_timeout_secs,
            product_types: product_types.unwrap_or(defaults.product_types),
            perp_dexes,
        }
    }

    #[getter]
    const fn has_proxy_url(&self) -> bool {
        self.proxy_url.is_some()
    }

    fn __repr__(&self) -> String {
        stringify!(HyperliquidExecutionClientConfig).to_string()
    }
}

#[cfg(test)]
mod tests {
    use pyo3::types::PyDict;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::default(None, 30)]
    #[case::configured(Some(2), 2)]
    fn test_python_websocket_timeout(#[case] timeout_secs: Option<u64>, #[case] expected: u64) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            if let Some(timeout_secs) = timeout_secs {
                kwargs.set_item("ws_timeout_secs", timeout_secs).unwrap();
            }

            let config = py
                .get_type::<HyperliquidDataClientConfig>()
                .call((), Some(&kwargs))
                .unwrap();
            let getter = config
                .getattr("ws_timeout_secs")
                .unwrap()
                .extract::<u64>()
                .unwrap();
            let native_config = config.extract::<HyperliquidDataClientConfig>().unwrap();

            assert_eq!(getter, expected);
            assert_eq!(native_config.ws_timeout_secs, expected);
        });
    }

    #[rstest]
    #[case::default(None)]
    #[case::enabled(Some(60))]
    fn test_python_scheduled_cancel(#[case] timeout_secs: Option<u64>) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            if let Some(timeout_secs) = timeout_secs {
                kwargs
                    .set_item("scheduled_cancel_timeout_secs", timeout_secs)
                    .unwrap();
            }

            let config = py
                .get_type::<HyperliquidExecutionClientConfig>()
                .call((), Some(&kwargs))
                .unwrap();
            let getter = config
                .getattr("scheduled_cancel_timeout_secs")
                .unwrap()
                .extract::<Option<u64>>()
                .unwrap();
            let rust_config = config
                .extract::<PyRef<HyperliquidExecutionClientConfig>>()
                .unwrap();

            assert_eq!(getter, timeout_secs);
            assert_eq!(rust_config.scheduled_cancel_timeout_secs, timeout_secs);
        });
    }

    #[rstest]
    #[case::unrestricted(None)]
    #[case::default_dex_only(Some(vec![]))]
    #[case::builder_dex(Some(vec!["xyz".to_string()]))]
    fn test_python_perp_dexes(#[case] perp_dexes: Option<Vec<String>>) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            if let Some(dexes) = &perp_dexes {
                kwargs.set_item("perp_dexes", dexes).unwrap();
            }

            let config = py
                .get_type::<HyperliquidExecutionClientConfig>()
                .call((), Some(&kwargs))
                .unwrap();
            let getter = config
                .getattr("perp_dexes")
                .unwrap()
                .extract::<Option<Vec<String>>>()
                .unwrap();
            let rust_config = config
                .extract::<PyRef<HyperliquidExecutionClientConfig>>()
                .unwrap();

            assert_eq!(getter, perp_dexes);
            assert_eq!(rust_config.perp_dexes, perp_dexes);
        });
    }
}
