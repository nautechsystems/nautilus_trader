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

//! Python bindings for Interactive Brokers configuration types.

use std::str::FromStr;

use nautilus_common::python::config_error_to_pyvalue_err;
use nautilus_core::{python::to_pyvalue_err, string::secret::SecretString};
use nautilus_model::{
    identifiers::{InstrumentId, futures::FuturesYearDigits},
    types::Currency,
};
use pyo3::prelude::*;

use crate::{
    common::{
        consts::{DEFAULT_CLIENT_ID, DEFAULT_HOST, DEFAULT_PORT},
        contracts::parse_configured_contract_from_json,
        enums::IbSecurityType,
    },
    config::{
        DockerizedIBGatewayConfig, InteractiveBrokersDataClientConfig,
        InteractiveBrokersExecutionClientConfig, InteractiveBrokersInstrumentProviderConfig,
        MarketDataType, SymbologyMethod, TradingMode,
    },
    python::conversion::py_list_to_json_values,
};

fn validate_order_id_client_slot(client_id: i32) -> PyResult<()> {
    if client_id.unsigned_abs().is_multiple_of(1000) {
        return Err(to_pyvalue_err(format!(
            "`client_id` must not be a multiple of 1000 for the Rust/PyO3 IB execution client because order ID partitioning uses client_id % 1000; got {client_id}"
        )));
    }

    Ok(())
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl InteractiveBrokersDataClientConfig {
    /// Creates a new `InteractiveBrokersDataClientConfig` instance.
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    #[pyo3(signature = (host=None, port=None, client_id=None, use_regular_trading_hours=None, market_data_type=None, ignore_quote_tick_size_updates=None, connection_timeout=None, request_timeout=None, handle_revised_bars=None, batch_quotes=None, instrument_provider=None, dockerized_gateway=None, all_last_trades=None, subscription_idle_timeout_secs=None, max_reconnect_attempts=None, book_snapshot_timeout_secs=None))]
    #[allow(clippy::too_many_arguments)]
    fn py_new(
        host: Option<String>,
        port: Option<u16>,
        client_id: Option<i32>,
        use_regular_trading_hours: Option<bool>,
        market_data_type: Option<MarketDataType>,
        ignore_quote_tick_size_updates: Option<bool>,
        connection_timeout: Option<u64>,
        request_timeout: Option<u64>,
        handle_revised_bars: Option<bool>,
        batch_quotes: Option<bool>,
        instrument_provider: Option<InteractiveBrokersInstrumentProviderConfig>,
        dockerized_gateway: Option<&DockerizedIBGatewayConfig>,
        all_last_trades: Option<bool>,
        subscription_idle_timeout_secs: Option<u64>,
        max_reconnect_attempts: Option<u32>,
        book_snapshot_timeout_secs: Option<u64>,
    ) -> PyResult<Self> {
        if dockerized_gateway.is_some() {
            return Err(to_pyvalue_err(
                "`dockerized_gateway` is not wired into the Rust/PyO3 IB data client; start `DockerizedIBGateway` separately and pass `host`/`port`",
            ));
        }

        let host = host.unwrap_or_else(|| DEFAULT_HOST.to_string());
        let port = port.unwrap_or(DEFAULT_PORT);
        let client_id = client_id.unwrap_or(DEFAULT_CLIENT_ID);
        let request_timeout = request_timeout.unwrap_or_else(|| Self::default().request_timeout);

        let config = Self {
            host,
            port,
            client_id,
            use_regular_trading_hours: use_regular_trading_hours.unwrap_or(true),
            market_data_type: market_data_type.unwrap_or_default(),
            ignore_quote_tick_size_updates: ignore_quote_tick_size_updates.unwrap_or(false),
            connection_timeout: connection_timeout.unwrap_or(300),
            request_timeout,
            handle_revised_bars: handle_revised_bars.unwrap_or(false),
            batch_quotes: batch_quotes.unwrap_or(true),
            all_last_trades: all_last_trades.unwrap_or_else(|| Self::default().all_last_trades),
            subscription_idle_timeout_secs,
            book_snapshot_timeout_secs: book_snapshot_timeout_secs
                .unwrap_or_else(|| Self::default().book_snapshot_timeout_secs),
            max_reconnect_attempts,
            instrument_provider: instrument_provider.unwrap_or_default(),
        };

        config.validate().map_err(to_pyvalue_err)?;
        Ok(config)
    }

    /// Returns the host.
    #[getter]
    fn host(&self) -> &str {
        &self.host
    }

    /// Returns the port.
    #[getter]
    fn port(&self) -> u16 {
        self.port
    }

    /// Returns the client ID.
    #[getter]
    fn client_id(&self) -> i32 {
        self.client_id
    }

    /// Returns whether to use regular trading hours only.
    #[getter]
    fn use_regular_trading_hours(&self) -> bool {
        self.use_regular_trading_hours
    }

    /// Returns the market data type.
    #[getter]
    fn market_data_type(&self) -> MarketDataType {
        self.market_data_type
    }

    /// Returns whether to ignore quote tick size updates.
    #[getter]
    fn ignore_quote_tick_size_updates(&self) -> bool {
        self.ignore_quote_tick_size_updates
    }

    /// Returns the connection timeout in seconds.
    #[getter]
    fn connection_timeout(&self) -> u64 {
        self.connection_timeout
    }

    /// Returns the request timeout in seconds.
    #[getter]
    fn request_timeout(&self) -> u64 {
        self.request_timeout
    }

    /// Returns whether to handle revised bars.
    #[getter]
    fn handle_revised_bars(&self) -> bool {
        self.handle_revised_bars
    }

    /// Returns whether to use batch quotes.
    #[getter]
    fn batch_quotes(&self) -> bool {
        self.batch_quotes
    }

    /// Returns whether tick-by-tick subscriptions include special-condition trades.
    #[getter]
    fn all_last_trades(&self) -> bool {
        self.all_last_trades
    }

    /// Returns the optional subscription idle interval in seconds.
    #[getter]
    fn subscription_idle_timeout_secs(&self) -> Option<u64> {
        self.subscription_idle_timeout_secs
    }

    /// Returns the wait for the first market depth row in seconds.
    #[getter]
    fn book_snapshot_timeout_secs(&self) -> u64 {
        self.book_snapshot_timeout_secs
    }

    /// Returns the optional bound on ibapi's automatic reconnect attempts.
    #[getter]
    fn max_reconnect_attempts(&self) -> Option<u32> {
        self.max_reconnect_attempts
    }

    /// Returns the instrument provider configuration.
    #[getter]
    fn instrument_provider(&self) -> InteractiveBrokersInstrumentProviderConfig {
        self.instrument_provider.clone()
    }

    /// Sets the instrument provider configuration.
    #[setter]
    fn set_instrument_provider(
        &mut self,
        instrument_provider: InteractiveBrokersInstrumentProviderConfig,
    ) {
        self.instrument_provider = instrument_provider;
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl InteractiveBrokersExecutionClientConfig {
    /// Creates a new `InteractiveBrokersExecutionClientConfig` instance.
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    #[pyo3(signature = (host=None, port=None, client_id=None, account_id=None, connection_timeout=None, request_timeout=None, fetch_all_open_orders=None, instrument_provider=None, dockerized_gateway=None, base_currency=None, max_reconnect_attempts=None))]
    #[allow(clippy::too_many_arguments)]
    fn py_new(
        host: Option<String>,
        port: Option<u16>,
        client_id: Option<i32>,
        account_id: Option<String>,
        connection_timeout: Option<u64>,
        request_timeout: Option<u64>,
        fetch_all_open_orders: Option<bool>,
        instrument_provider: Option<InteractiveBrokersInstrumentProviderConfig>,
        dockerized_gateway: Option<&DockerizedIBGatewayConfig>,
        base_currency: Option<Currency>,
        max_reconnect_attempts: Option<u32>,
    ) -> PyResult<Self> {
        if dockerized_gateway.is_some() {
            return Err(to_pyvalue_err(
                "`dockerized_gateway` is not wired into the Rust/PyO3 IB execution client; start `DockerizedIBGateway` separately and pass `host`/`port`",
            ));
        }

        let host = host.unwrap_or_else(|| DEFAULT_HOST.to_string());
        let port = port.unwrap_or(DEFAULT_PORT);
        let client_id = client_id.unwrap_or(DEFAULT_CLIENT_ID);
        validate_order_id_client_slot(client_id)?;
        let request_timeout = request_timeout.unwrap_or(60);

        let config = Self {
            host,
            port,
            client_id,
            account_id,
            base_currency,
            connection_timeout: connection_timeout.unwrap_or(300),
            request_timeout,
            fetch_all_open_orders: fetch_all_open_orders.unwrap_or(false),
            max_reconnect_attempts,
            instrument_provider: instrument_provider.unwrap_or_default(),
        };

        config.validate().map_err(config_error_to_pyvalue_err)?;
        Ok(config)
    }

    /// Returns the host.
    #[getter]
    fn host(&self) -> &str {
        &self.host
    }

    /// Returns the port.
    #[getter]
    fn port(&self) -> u16 {
        self.port
    }

    /// Returns the client ID.
    #[getter]
    fn client_id(&self) -> i32 {
        self.client_id
    }

    /// Returns the raw IB account code.
    #[getter]
    fn account_id(&self) -> Option<String> {
        self.account_id.clone()
    }

    /// Returns the account base currency.
    #[getter]
    fn base_currency(&self) -> Option<Currency> {
        self.base_currency
    }

    /// Returns the connection timeout in seconds.
    #[getter]
    fn connection_timeout(&self) -> u64 {
        self.connection_timeout
    }

    /// Returns the request timeout in seconds.
    #[getter]
    fn request_timeout(&self) -> u64 {
        self.request_timeout
    }

    /// Returns whether to fetch all open orders.
    #[getter]
    fn fetch_all_open_orders(&self) -> bool {
        self.fetch_all_open_orders
    }

    /// Returns the optional bound on ibapi's automatic reconnect attempts.
    #[getter]
    fn max_reconnect_attempts(&self) -> Option<u32> {
        self.max_reconnect_attempts
    }

    /// Returns the instrument provider configuration.
    #[getter]
    fn instrument_provider(&self) -> InteractiveBrokersInstrumentProviderConfig {
        self.instrument_provider.clone()
    }

    /// Sets the instrument provider configuration.
    #[setter]
    fn set_instrument_provider(
        &mut self,
        instrument_provider: InteractiveBrokersInstrumentProviderConfig,
    ) {
        self.instrument_provider = instrument_provider;
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl InteractiveBrokersInstrumentProviderConfig {
    /// Creates a new `InteractiveBrokersInstrumentProviderConfig` instance.
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    #[pyo3(signature = (symbology_method=None, load_ids=None, load_contracts=None, min_expiry_days=None, max_expiry_days=None, build_options_chain=None, build_futures_chain=None, cache_validity_days=None, convert_exchange_to_mic_venue=None, symbol_to_mic_venue=None, filter_sec_types=None, filter_callable=None, cache_path=None, futures_year_digits=None, share_class_space=None))]
    #[allow(clippy::too_many_arguments)]
    fn py_new(
        py: Python<'_>,
        symbology_method: Option<SymbologyMethod>,
        load_ids: Option<std::collections::HashSet<InstrumentId>>,
        load_contracts: Option<Py<pyo3::types::PyList>>,
        min_expiry_days: Option<u32>,
        max_expiry_days: Option<u32>,
        build_options_chain: Option<bool>,
        build_futures_chain: Option<bool>,
        cache_validity_days: Option<u32>,
        convert_exchange_to_mic_venue: Option<bool>,
        symbol_to_mic_venue: Option<std::collections::HashMap<String, String>>,
        filter_sec_types: Option<std::collections::HashSet<String>>,
        filter_callable: Option<String>,
        cache_path: Option<String>,
        futures_year_digits: Option<u8>,
        share_class_space: Option<bool>,
    ) -> PyResult<Self> {
        let futures_year_digits = futures_year_digits
            .map(FuturesYearDigits::try_from)
            .transpose()
            .map_err(to_pyvalue_err)?
            .unwrap_or_default();

        let config = Self {
            symbology_method: symbology_method.unwrap_or_default(),
            load_ids: load_ids.unwrap_or_default(),
            load_contracts: if let Some(c) = load_contracts {
                py_list_to_json_values(c.bind(py))?
                    .iter()
                    .enumerate()
                    .map(|(index, value)| {
                        parse_configured_contract_from_json(value).map_err(|e| {
                            to_pyvalue_err(format!(
                                "Invalid load_contracts entry at index {index}: {e}"
                            ))
                        })
                    })
                    .collect::<PyResult<Vec<_>>>()?
            } else {
                Vec::new()
            },
            min_expiry_days,
            max_expiry_days,
            build_options_chain,
            build_futures_chain,
            cache_validity_days,
            convert_exchange_to_mic_venue: convert_exchange_to_mic_venue.unwrap_or(true),
            symbol_to_mic_venue: symbol_to_mic_venue.unwrap_or_default(),
            filter_sec_types: filter_sec_types
                .unwrap_or_default()
                .into_iter()
                .map(|value| IbSecurityType::from_str(&value).map_err(to_pyvalue_err))
                .collect::<PyResult<_>>()?,
            filter_callable,
            cache_path,
            futures_year_digits,
            share_class_space: share_class_space.unwrap_or(true),
        };

        config.validate().map_err(config_error_to_pyvalue_err)?;
        Ok(config)
    }

    #[getter]
    fn futures_year_digits(&self) -> u8 {
        self.futures_year_digits.into()
    }

    /// Returns whether simplified stock IDs keep IB's share-class space.
    #[getter]
    fn share_class_space(&self) -> bool {
        self.share_class_space
    }

    /// Returns the symbology method.
    #[getter]
    fn symbology_method(&self) -> SymbologyMethod {
        self.symbology_method
    }

    /// Returns the instrument IDs to load on startup.
    #[getter]
    fn load_ids(&self) -> std::collections::HashSet<InstrumentId> {
        self.load_ids.clone()
    }

    /// Returns the IB contracts to load on startup.
    #[getter]
    fn load_contracts(&self, py: Python<'_>) -> PyResult<Py<pyo3::types::PyList>> {
        let json_mod = py.import("json")?;
        let list = pyo3::types::PyList::empty(py);

        for contract in &self.load_contracts {
            let json_str = contract.to_json_value().to_string();
            let dict = json_mod.call_method1("loads", (json_str,))?;
            list.append(dict)?;
        }

        Ok(list.unbind())
    }

    /// Returns the minimum expiry days.
    #[getter]
    fn min_expiry_days(&self) -> Option<u32> {
        self.min_expiry_days
    }

    /// Returns the maximum expiry days.
    #[getter]
    fn max_expiry_days(&self) -> Option<u32> {
        self.max_expiry_days
    }

    /// Returns whether to build full options chain.
    #[getter]
    fn build_options_chain(&self) -> Option<bool> {
        self.build_options_chain
    }

    /// Returns whether to build full futures chain.
    #[getter]
    fn build_futures_chain(&self) -> Option<bool> {
        self.build_futures_chain
    }

    /// Returns the cache validity in days.
    #[getter]
    fn cache_validity_days(&self) -> Option<u32> {
        self.cache_validity_days
    }

    /// Returns whether to convert IB exchanges to MIC venues.
    #[getter]
    fn convert_exchange_to_mic_venue(&self) -> bool {
        self.convert_exchange_to_mic_venue
    }

    /// Returns the symbol to MIC venue mapping.
    #[getter]
    fn symbol_to_mic_venue(&self) -> std::collections::HashMap<String, String> {
        self.symbol_to_mic_venue.clone()
    }

    /// Returns the filter security types.
    #[getter]
    fn filter_sec_types(&self) -> Vec<String> {
        self.filter_sec_types
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// Returns the custom instrument filter callable path.
    #[getter]
    fn filter_callable(&self) -> Option<String> {
        self.filter_callable.clone()
    }

    /// Returns the cache path for persistent instrument caching.
    #[getter]
    fn cache_path(&self) -> Option<String> {
        self.cache_path.clone()
    }

    /// Sets the cache path for persistent instrument caching.
    #[setter]
    fn set_cache_path(&mut self, cache_path: Option<String>) {
        self.cache_path = cache_path;
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl DockerizedIBGatewayConfig {
    /// Creates a new `DockerizedIBGatewayConfig` instance.
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    #[pyo3(signature = (username=None, password=None, trading_mode=None, read_only_api=None, timeout=None, container_image=None, vnc_port=None))]
    fn py_new(
        username: Option<String>,
        password: Option<String>,
        trading_mode: Option<TradingMode>,
        read_only_api: Option<bool>,
        timeout: Option<u64>,
        container_image: Option<String>,
        vnc_port: Option<u16>,
    ) -> Self {
        Self {
            username: username.map(SecretString::from),
            password: password.map(SecretString::from),
            trading_mode: trading_mode.unwrap_or_default(),
            read_only_api: read_only_api.unwrap_or(true),
            timeout: timeout.unwrap_or(300),
            container_image: container_image
                .unwrap_or_else(|| "ghcr.io/gnzsnz/ib-gateway:stable".to_string()),
            vnc_port,
        }
    }

    /// Returns the username.
    #[getter]
    fn username(&self) -> Option<&str> {
        self.username.as_ref().map(SecretString::expose_secret)
    }

    #[getter]
    const fn has_password(&self) -> bool {
        self.password.is_some()
    }

    /// Returns the trading mode.
    #[getter]
    fn trading_mode(&self) -> TradingMode {
        self.trading_mode
    }

    /// Returns whether read-only API is enabled.
    #[getter]
    fn read_only_api(&self) -> bool {
        self.read_only_api
    }

    /// Returns the timeout in seconds.
    #[getter]
    fn timeout(&self) -> u64 {
        self.timeout
    }

    /// Returns the container image.
    #[getter]
    fn container_image(&self) -> &str {
        &self.container_image
    }

    /// Returns the VNC port.
    #[getter]
    fn vnc_port(&self) -> Option<u16> {
        self.vnc_port
    }
}

#[cfg(test)]
mod tests {
    use pyo3::{prelude::*, types::PyDict};
    use rstest::rstest;

    use super::InteractiveBrokersInstrumentProviderConfig;

    #[rstest]
    #[case(None, 2)]
    #[case(Some(1), 1)]
    #[case(Some(2), 2)]
    fn test_python_futures_year_digits(#[case] configured: Option<u8>, #[case] expected: u8) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            if let Some(digits) = configured {
                kwargs.set_item("futures_year_digits", digits).unwrap();
            }

            let config = py
                .get_type::<InteractiveBrokersInstrumentProviderConfig>()
                .call((), Some(&kwargs))
                .unwrap();
            assert_eq!(
                config
                    .getattr("futures_year_digits")
                    .unwrap()
                    .extract::<u8>()
                    .unwrap(),
                expected
            );
        });
    }

    #[rstest]
    #[case(0)]
    #[case(3)]
    #[case(4)]
    #[case(u8::MAX)]
    fn test_python_rejects_invalid_futures_year_digits(#[case] digits: u8) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            kwargs.set_item("futures_year_digits", digits).unwrap();
            let error = py
                .get_type::<InteractiveBrokersInstrumentProviderConfig>()
                .call((), Some(&kwargs))
                .unwrap_err();
            assert!(error.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            assert_eq!(
                error.value(py).to_string(),
                "`futures_year_digits` must be either 1 or 2"
            );
        });
    }

    #[rstest]
    #[case(None, true)]
    #[case(Some(true), true)]
    #[case(Some(false), false)]
    fn test_python_convert_exchange_to_mic_venue(
        #[case] configured: Option<bool>,
        #[case] expected: bool,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            if let Some(convert) = configured {
                kwargs
                    .set_item("convert_exchange_to_mic_venue", convert)
                    .unwrap();
            }

            let config = py
                .get_type::<InteractiveBrokersInstrumentProviderConfig>()
                .call((), Some(&kwargs))
                .unwrap();
            assert_eq!(
                config
                    .getattr("convert_exchange_to_mic_venue")
                    .unwrap()
                    .extract::<bool>()
                    .unwrap(),
                expected
            );
        });
    }

    #[rstest]
    #[case(None, true)]
    #[case(Some(true), true)]
    #[case(Some(false), false)]
    fn test_python_share_class_space(#[case] configured: Option<bool>, #[case] expected: bool) {
        Python::initialize();
        Python::attach(|py| {
            let kwargs = PyDict::new(py);
            if let Some(share_class_space) = configured {
                kwargs
                    .set_item("share_class_space", share_class_space)
                    .unwrap();
            }

            let config = py
                .get_type::<InteractiveBrokersInstrumentProviderConfig>()
                .call((), Some(&kwargs))
                .unwrap();
            assert_eq!(
                config
                    .getattr("share_class_space")
                    .unwrap()
                    .extract::<bool>()
                    .unwrap(),
                expected
            );
        });
    }
}
