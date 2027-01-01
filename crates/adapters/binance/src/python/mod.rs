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

//! Python bindings for the Binance adapter.

pub mod config;
pub mod enums;
pub mod factories;
pub mod types;

mod data;
mod instruments;

#[cfg(feature = "arrow")]
pub mod arrow;

use nautilus_common::factories::{ClientConfig, DataClientFactory, ExecutionClientFactory};
use nautilus_core::{
    python::{to_pyruntime_err, to_pyvalue_err},
    register_pyo3_constants,
};
use nautilus_model::data::ensure_rust_extractor_registered;
use nautilus_system::get_global_pyo3_registry;
use pyo3::prelude::*;

use crate::{
    common::{
        bar::BinanceBar,
        consts::{
            BINANCE, BINANCE_CLIENT_ID, BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            BINANCE_NAUTILUS_SPOT_BROKER_ID, BINANCE_VENUE,
        },
        encoder::decode_broker_id,
        enums::{BinanceEnvironment, BinanceMarginType, BinancePositionSide, BinanceProductType},
    },
    config::{
        BinanceDataClientConfig, BinanceExecutionClientConfig, BinanceInstrumentProviderConfig,
        BinanceSpotMarketDataMode,
    },
    data_types::{
        BinanceFuturesLiquidation, BinanceFuturesMarkPriceUpdate, BinanceFuturesOpenInterest,
        BinanceFuturesOpenInterestHist, BinanceFuturesOpenInterestHistPoint, BinanceFuturesTicker,
        BinanceSpotTicker, register_binance_custom_data,
    },
    factories::{BinanceDataClientFactory, BinanceExecutionClientFactory},
};

#[expect(clippy::needless_pass_by_value)]
fn extract_binance_data_factory(
    py: Python<'_>,
    factory: Py<PyAny>,
) -> PyResult<Box<dyn DataClientFactory>> {
    match factory.extract::<BinanceDataClientFactory>(py) {
        Ok(f) => Ok(Box::new(f)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract BinanceDataClientFactory: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_binance_exec_factory(
    py: Python<'_>,
    factory: Py<PyAny>,
) -> PyResult<Box<dyn ExecutionClientFactory>> {
    match factory.extract::<BinanceExecutionClientFactory>(py) {
        Ok(f) => Ok(Box::new(f)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract BinanceExecutionClientFactory: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_binance_data_config(
    py: Python<'_>,
    config: Py<PyAny>,
) -> PyResult<Box<dyn ClientConfig>> {
    match config.extract::<BinanceDataClientConfig>(py) {
        Ok(c) => Ok(Box::new(c)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract BinanceDataClientConfig: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_binance_exec_config(
    py: Python<'_>,
    config: Py<PyAny>,
) -> PyResult<Box<dyn ClientConfig>> {
    match config.extract::<BinanceExecutionClientConfig>(py) {
        Ok(c) => Ok(Box::new(c)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract BinanceExecutionClientConfig: {e}"
        ))),
    }
}

/// Decodes a Binance Spot encoded `clientOrderId` back to the original value.
///
/// Binance Spot orders placed through the Rust execution client have their
/// `ClientOrderId` encoded with an integration prefix for Link and Trade
/// attribution. This function reverses that encoding.
///
/// Strings without the integration prefix are returned unchanged.
#[pyo3_stub_gen::derive::gen_stub_pyfunction(module = "nautilus_trader.adapters.binance")]
#[pyfunction]
#[pyo3(name = "decode_binance_spot_client_order_id")]
fn py_decode_binance_spot_client_order_id(encoded: &str) -> String {
    decode_broker_id(encoded, BINANCE_NAUTILUS_SPOT_BROKER_ID)
}

/// Decodes a Binance Futures encoded `clientOrderId` back to the original value.
///
/// Binance Futures orders placed through the Rust execution client have their
/// `ClientOrderId` encoded with an integration prefix for Link and Trade
/// attribution. This function reverses that encoding.
///
/// Strings without the integration prefix are returned unchanged.
#[pyo3_stub_gen::derive::gen_stub_pyfunction(module = "nautilus_trader.adapters.binance")]
#[pyfunction]
#[pyo3(name = "decode_binance_futures_client_order_id")]
fn py_decode_binance_futures_client_order_id(encoded: &str) -> String {
    decode_broker_id(encoded, BINANCE_NAUTILUS_FUTURES_BROKER_ID)
}

/// Registers Binance custom data codecs and Python extractors.
///
/// Safe to call multiple times (idempotent).
///
/// # Errors
///
/// Returns an error if registering any Python extractor fails.
pub fn register_custom_data() -> PyResult<()> {
    register_binance_custom_data();
    ensure_rust_extractor_registered::<BinanceBar>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<BinanceFuturesLiquidation>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<BinanceFuturesTicker>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<BinanceSpotTicker>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<BinanceFuturesMarkPriceUpdate>()
        .map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<BinanceFuturesOpenInterest>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<BinanceFuturesOpenInterestHist>()
        .map_err(to_pyruntime_err)?;
    Ok(())
}

/// Binance adapter Python module.
///
/// Exposed through `nautilus_trader.adapters.binance`.
///
/// # Errors
///
/// Returns an error if module initialization fails.
#[pymodule]
pub fn binance(_py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    register_pyo3_constants!(
        "nautilus_trader.adapters.binance",
        m,
        BINANCE,
        BINANCE_CLIENT_ID = *BINANCE_CLIENT_ID,
        BINANCE_VENUE = *BINANCE_VENUE,
    );
    m.add_class::<BinanceProductType>()?;
    m.add_class::<BinanceEnvironment>()?;
    m.add_class::<BinanceMarginType>()?;
    m.add_class::<BinancePositionSide>()?;
    m.add_class::<BinanceBar>()?;
    m.add_class::<BinanceFuturesLiquidation>()?;
    m.add_class::<BinanceFuturesTicker>()?;
    m.add_class::<BinanceSpotTicker>()?;
    m.add_class::<BinanceFuturesMarkPriceUpdate>()?;
    m.add_class::<BinanceFuturesOpenInterest>()?;
    m.add_class::<BinanceFuturesOpenInterestHistPoint>()?;
    m.add_class::<BinanceFuturesOpenInterestHist>()?;

    #[cfg(feature = "arrow")]
    {
        m.add_function(wrap_pyfunction!(arrow::get_binance_arrow_schema_map, m)?)?;
        m.add_function(wrap_pyfunction!(
            arrow::py_binance_bar_to_arrow_record_batch_bytes,
            m
        )?)?;
        m.add_function(wrap_pyfunction!(
            arrow::py_binance_bar_from_arrow_record_batch_bytes,
            m
        )?)?;
    }

    m.add_class::<BinanceDataClientConfig>()?;
    m.add_class::<BinanceDataClientFactory>()?;
    m.add_class::<BinanceExecutionClientConfig>()?;
    m.add_class::<BinanceExecutionClientFactory>()?;
    m.add_class::<BinanceInstrumentProviderConfig>()?;
    m.add_class::<BinanceSpotMarketDataMode>()?;
    m.add_function(wrap_pyfunction!(py_decode_binance_spot_client_order_id, m)?)?;
    m.add_function(wrap_pyfunction!(
        py_decode_binance_futures_client_order_id,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        instruments::py_load_binance_instruments,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        data::py_load_binance_order_book_deltas,
        m
    )?)?;

    register_custom_data()?;

    let registry = get_global_pyo3_registry();

    if let Err(e) =
        registry.register_factory_extractor(BINANCE.to_string(), extract_binance_data_factory)
    {
        return Err(to_pyruntime_err(format!(
            "Failed to register Binance data factory extractor: {e}"
        )));
    }

    if let Err(e) =
        registry.register_exec_factory_extractor(BINANCE.to_string(), extract_binance_exec_factory)
    {
        return Err(to_pyruntime_err(format!(
            "Failed to register Binance exec factory extractor: {e}"
        )));
    }

    if let Err(e) = registry.register_config_extractor(
        "BinanceDataClientConfig".to_string(),
        extract_binance_data_config,
    ) {
        return Err(to_pyruntime_err(format!(
            "Failed to register Binance data config extractor: {e}"
        )));
    }

    if let Err(e) = registry.register_config_extractor(
        "BinanceExecutionClientConfig".to_string(),
        extract_binance_exec_config,
    ) {
        return Err(to_pyruntime_err(format!(
            "Failed to register Binance exec config extractor: {e}"
        )));
    }

    Ok(())
}
