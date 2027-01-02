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

use std::{collections::HashMap, str::FromStr};

use nautilus_core::python::{IntoPyObjectNautilusExt, to_pyvalue_err};
use nautilus_model::{
    data::BarType,
    enums::{OrderSide, OrderType, TimeInForce},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::Instrument,
    orders::OrderAny,
    python::{
        instruments::{instrument_any_to_pyobject, pyobject_to_instrument_any},
        orders::pyobject_to_order_any,
    },
    types::{Price, Quantity},
};
use pyo3::{IntoPyObjectExt, prelude::*, types::PyList};
use rust_decimal::Decimal;
use serde_json::to_string;

use crate::{
    common::enums::HyperliquidEnvironment,
    http::{client::HyperliquidHttpClient, parse::HyperliquidMarketType},
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl HyperliquidHttpClient {
    /// Provides a high-level HTTP client for the [Hyperliquid](https://hyperliquid.xyz/) REST API.
    ///
    /// This domain client wraps `HyperliquidRawHttpClient` and provides methods that work
    /// with Nautilus domain types. It maintains an instrument cache and handles conversions
    /// between Hyperliquid API responses and Nautilus domain models.
    #[new]
    #[pyo3(signature = (private_key=None, vault_address=None, account_address=None, environment=HyperliquidEnvironment::Mainnet, timeout_secs=60, proxy_url=None, normalize_prices=true, include_builder_attribution=true))]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        private_key: Option<String>,
        vault_address: Option<String>,
        account_address: Option<&str>,
        environment: HyperliquidEnvironment,
        timeout_secs: u64,
        proxy_url: Option<String>,
        normalize_prices: bool,
        include_builder_attribution: bool,
    ) -> PyResult<Self> {
        let mut client = Self::with_credentials(
            private_key,
            vault_address,
            account_address,
            environment,
            timeout_secs,
            proxy_url,
        )
        .map_err(to_pyvalue_err)?;
        client.set_normalize_prices(normalize_prices);
        client.set_include_builder_attribution(include_builder_attribution);
        Ok(client)
    }

    /// Creates an authenticated client from environment variables for the specified network.
    ///
    /// # Errors
    ///
    /// Returns an error if required environment variables are not set.
    #[staticmethod]
    #[pyo3(name = "from_env", signature = (environment=HyperliquidEnvironment::Mainnet, include_builder_attribution=true))]
    fn py_from_env(
        environment: HyperliquidEnvironment,
        include_builder_attribution: bool,
    ) -> PyResult<Self> {
        let mut client = Self::from_env(environment).map_err(to_pyvalue_err)?;
        client.set_include_builder_attribution(include_builder_attribution);
        Ok(client)
    }

    /// Creates a new `HyperliquidHttpClient` configured with explicit credentials.
    ///
    /// # Errors
    ///
    /// Returns an error if the private key is invalid or cannot be parsed.
    #[staticmethod]
    #[pyo3(name = "from_credentials", signature = (private_key, vault_address=None, environment=HyperliquidEnvironment::Mainnet, timeout_secs=60, proxy_url=None, include_builder_attribution=true))]
    fn py_from_credentials(
        private_key: &str,
        vault_address: Option<&str>,
        environment: HyperliquidEnvironment,
        timeout_secs: u64,
        proxy_url: Option<String>,
        include_builder_attribution: bool,
    ) -> PyResult<Self> {
        let mut client = Self::from_credentials(
            private_key,
            vault_address,
            environment,
            timeout_secs,
            proxy_url,
        )
        .map_err(to_pyvalue_err)?;
        client.set_include_builder_attribution(include_builder_attribution);
        Ok(client)
    }

    /// Caches a single instrument.
    ///
    /// This is required for parsing orders, fills, and positions into reports.
    /// Any existing instrument with the same symbol will be replaced.
    ///
    /// The venue asset index is taken from the instrument's `info` map so an
    /// instrument arriving on the message bus becomes submittable without
    /// refetching venue metadata. An instrument without the key keeps its
    /// existing asset index, if any, because guessing one would route orders to
    /// the wrong asset.
    #[pyo3(name = "cache_instrument")]
    fn py_cache_instrument(&self, py: Python<'_>, instrument: Py<PyAny>) -> PyResult<()> {
        self.cache_instrument(&pyobject_to_instrument_any(py, instrument)?);
        Ok(())
    }

    /// Set the account ID for this client.
    ///
    /// This is required for generating reports with the correct account ID.
    #[pyo3(name = "set_account_id")]
    fn py_set_account_id(&mut self, account_id: &str) -> PyResult<()> {
        let account_id = AccountId::new_checked(account_id).map_err(to_pyvalue_err)?;
        self.set_account_id(account_id);
        Ok(())
    }

    /// Gets the user address derived from the private key (if client has credentials).
    ///
    /// # Errors
    ///
    /// Returns an error if the client has no signer configured.
    #[pyo3(name = "get_user_address")]
    fn py_get_user_address(&self) -> PyResult<String> {
        self.get_user_address().map_err(to_pyvalue_err)
    }

    /// Get mapping from spot fill coin identifiers to instrument symbols.
    ///
    /// Hyperliquid WebSocket fills for spot use `@{pair_index}` format (e.g., `@107`),
    /// while instruments are identified by full symbols (e.g., `HYPE-USDC-SPOT`).
    /// This mapping allows looking up the instrument from a spot fill.
    ///
    /// This method also caches the mapping internally for use by fill parsing methods.
    #[pyo3(name = "get_spot_fill_coin_mapping")]
    fn py_get_spot_fill_coin_mapping(&self) -> HashMap<String, String> {
        self.get_spot_fill_coin_mapping()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Gets spot metadata for internal use.
    #[pyo3(name = "get_spot_meta")]
    fn py_get_spot_meta<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let meta = client.get_spot_meta().await.map_err(to_pyvalue_err)?;
            to_string(&meta).map_err(to_pyvalue_err)
        })
    }

    #[pyo3(name = "get_perp_meta")]
    fn py_get_perp_meta<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let meta = client.load_perp_meta().await.map_err(to_pyvalue_err)?;
            to_string(&meta).map_err(to_pyvalue_err)
        })
    }

    /// Builds the `allDexsAssetCtxs` normalization map from dex name to ordered instrument IDs.
    ///
    /// The order of instrument IDs must match the venue universe ordering for each perp dex so
    /// incoming `ctxs` arrays can be normalized without leaking raw positional payloads.
    #[pyo3(name = "build_all_dex_asset_ctxs_instrument_ids")]
    fn py_build_all_dex_asset_ctxs_instrument_ids<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mapping = client
                .build_all_dex_asset_ctxs_instrument_ids()
                .await
                .map_err(to_pyvalue_err)?;
            Ok(mapping.into_iter().collect::<HashMap<_, _>>())
        })
    }

    #[pyo3(name = "load_instrument_definitions", signature = (include_spot=true, include_perps=true, include_perps_hip3=false, include_outcomes=false))]
    fn py_load_instrument_definitions<'py>(
        &self,
        py: Python<'py>,
        include_spot: bool,
        include_perps: bool,
        include_perps_hip3: bool,
        include_outcomes: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut defs = client
                .request_instrument_defs()
                .await
                .map_err(to_pyvalue_err)?;

            defs.retain(|def| match def.market_type {
                HyperliquidMarketType::Perp => {
                    if def.is_hip3 {
                        include_perps_hip3
                    } else {
                        include_perps
                    }
                }
                HyperliquidMarketType::Spot => include_spot,
                HyperliquidMarketType::Outcome => include_outcomes,
            });

            let mut instruments = client.convert_defs(defs);
            instruments.sort_by_key(|instrument| instrument.id());

            Python::attach(|py| {
                let mut py_instruments = Vec::with_capacity(instruments.len());
                for instrument in instruments {
                    py_instruments.push(instrument_any_to_pyobject(py, instrument)?);
                }

                let py_list = PyList::new(py, &py_instruments)?;
                Ok(py_list.into_any().unbind())
            })
        })
    }

    #[pyo3(name = "request_quotes", signature = (instrument_id, start=None, end=None, limit=None))]
    fn py_request_quotes<'py>(
        &self,
        py: Python<'py>,
        instrument_id: InstrumentId,
        start: Option<jiff::Timestamp>,
        end: Option<jiff::Timestamp>,
        limit: Option<u32>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = (instrument_id, start, end, limit);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            Err::<Vec<u8>, _>(to_pyvalue_err(anyhow::anyhow!(
                "Hyperliquid does not provide historical quotes via HTTP API"
            )))
        })
    }

    #[pyo3(name = "request_trades", signature = (instrument_id, start=None, end=None, limit=None))]
    fn py_request_trades<'py>(
        &self,
        py: Python<'py>,
        instrument_id: InstrumentId,
        start: Option<jiff::Timestamp>,
        end: Option<jiff::Timestamp>,
        limit: Option<u32>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = (instrument_id, start, end, limit);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            Err::<Vec<u8>, _>(to_pyvalue_err(anyhow::anyhow!(
                "Hyperliquid does not provide historical market trades via HTTP API"
            )))
        })
    }

    /// Requests the recent public trade snapshot for an instrument.
    ///
    /// Filters the bounded `recentTrades` snapshot to the inclusive request window
    /// and returns the trades in ascending event time. A positive `limit` keeps the
    /// newest matching trades. A zero or omitted `limit` keeps all matching trades.
    ///
    /// Returns no trades if `recentTrades` responds with HTTP 422.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument cannot be resolved.
    /// - A supplied bound cannot be expressed in unsigned 64-bit UNIX nanoseconds.
    /// - `recentTrades` fails with an error other than HTTP 422.
    #[pyo3(name = "request_public_trades", signature = (instrument_id, start=None, end=None, limit=None))]
    #[gen_stub(override_return_type(type_repr = "typing.Any", imports = ("typing",)))]
    fn py_request_public_trades<'py>(
        &self,
        py: Python<'py>,
        instrument_id: InstrumentId,
        start: Option<jiff::Timestamp>,
        end: Option<jiff::Timestamp>,
        limit: Option<u32>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let trades = client
                .request_public_trades(instrument_id, start, end, limit.map(|limit| limit as usize))
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_trades = trades
                    .into_iter()
                    .map(|trade| trade.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_trades)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Returns completed historical bars for an instrument.
    ///
    /// The inclusive bounds apply to the exact close (`ts_init`), one millisecond
    /// after Hyperliquid's inclusive candle end. The bar's `ts_event` labels the open.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in cache.
    /// - The aggregation source differs from `EXTERNAL` or the price type differs from `LAST`.
    /// - The bar interval is unsupported by Hyperliquid.
    /// - A supplied bound cannot be expressed in unsigned 64-bit UNIX nanoseconds.
    /// - The API request fails.
    /// - Parsing fails.
    ///
    /// # References
    ///
    /// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#candle-snapshot>
    #[pyo3(name = "request_bars", signature = (bar_type, start=None, end=None, limit=None))]
    fn py_request_bars<'py>(
        &self,
        py: Python<'py>,
        bar_type: BarType,
        start: Option<jiff::Timestamp>,
        end: Option<jiff::Timestamp>,
        limit: Option<u32>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let bars = client
                .request_bars(bar_type, start, end, limit)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_bars = bars
                    .into_iter()
                    .map(|bar| bar.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_bars)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Submits an order to the exchange.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, order validation fails, serialization fails,
    /// or the API returns an error.
    #[pyo3(name = "submit_order", signature = (
        instrument_id,
        client_order_id,
        order_side,
        order_type,
        quantity,
        time_in_force,
        price=None,
        trigger_price=None,
        post_only=false,
        reduce_only=false,
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_submit_order<'py>(
        &self,
        py: Python<'py>,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: TimeInForce,
        price: Option<Price>,
        trigger_price: Option<Price>,
        post_only: bool,
        reduce_only: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let report = client
                .submit_order(
                    instrument_id,
                    client_order_id,
                    order_side,
                    order_type,
                    quantity,
                    time_in_force,
                    price,
                    trigger_price,
                    post_only,
                    reduce_only,
                )
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| report.into_py_any(py))
        })
    }

    /// Cancel an order on the Hyperliquid exchange.
    ///
    /// Can cancel either by venue order ID or client order ID.
    /// At least one ID must be provided.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, no order ID is provided,
    /// or the API returns an error.
    #[pyo3(name = "cancel_order", signature = (
        instrument_id,
        client_order_id=None,
        venue_order_id=None,
    ))]
    fn py_cancel_order<'py>(
        &self,
        py: Python<'py>,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            client
                .cancel_order(instrument_id, client_order_id, venue_order_id)
                .await
                .map_err(to_pyvalue_err)?;
            Ok(())
        })
    }

    /// Modify an order on the Hyperliquid exchange.
    ///
    /// The HL modify API requires a full replacement order spec plus a venue
    /// order ID or cached CLOID target. The caller must provide all order fields.
    ///
    /// # Errors
    ///
    /// Returns an error if the asset index is not found, no safe modify target
    /// exists, the replacement order or venue order ID is invalid, or the API returns an error.
    #[pyo3(name = "modify_order")]
    #[expect(clippy::too_many_arguments)]
    fn py_modify_order<'py>(
        &self,
        py: Python<'py>,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        order_side: OrderSide,
        order_type: OrderType,
        price: Price,
        quantity: Quantity,
        trigger_price: Option<Price>,
        reduce_only: bool,
        post_only: bool,
        time_in_force: TimeInForce,
        client_order_id: Option<ClientOrderId>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            client
                .modify_order(
                    instrument_id,
                    venue_order_id,
                    order_side,
                    order_type,
                    price,
                    quantity,
                    trigger_price,
                    reduce_only,
                    post_only,
                    time_in_force,
                    client_order_id,
                )
                .await
                .map_err(to_pyvalue_err)?;
            Ok(())
        })
    }

    /// Submit multiple orders to the Hyperliquid exchange in a single request.
    ///
    /// # Errors
    ///
    /// Returns an error if any order cannot be validated or converted before sending, including
    /// orders with a display quantity, a post-only trigger limit, or a quote-denominated quantity.
    /// Only the execution client has the market data for quote-to-base conversion.
    /// Missing credentials, serialization failures, and API failures also return errors.
    #[pyo3(name = "submit_orders")]
    fn py_submit_orders<'py>(
        &self,
        py: Python<'py>,
        orders: Vec<Py<PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let order_anys: Vec<OrderAny> = Python::attach(|py| {
                orders
                    .into_iter()
                    .map(|order| pyobject_to_order_any(py, order))
                    .collect::<PyResult<Vec<_>>>()
                    .map_err(to_pyvalue_err)
            })?;

            let order_refs: Vec<&OrderAny> = order_anys.iter().collect();

            let reports = client
                .submit_orders(&order_refs)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_reports = reports
                    .into_iter()
                    .map(|report| report.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_reports)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Request order status reports for a user.
    ///
    /// Fetches frontend open orders from the default and all cached builder dexes when unfiltered,
    /// or from the dex selected by an instrument filter, then parses them into `OrderStatusReports`.
    /// This method requires instruments to be added to the client cache via `cache_instrument()`.
    ///
    /// For vault tokens (starting with "vntls:") that are not in the cache, synthetic instruments
    /// will be created automatically.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails, parsing fails, or a venue row cannot be resolved
    /// to an instrument or converted into a report (the snapshot is then incomplete and must not be
    /// treated as authoritative).
    #[pyo3(name = "request_order_status_reports")]
    fn py_request_order_status_reports<'py>(
        &self,
        py: Python<'py>,
        instrument_id: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        let instrument_id = instrument_id
            .map(InstrumentId::from_str)
            .transpose()
            .map_err(to_pyvalue_err)?;

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let reports = client
                .request_order_status_reports(&account_address, instrument_id)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_reports = reports
                    .into_iter()
                    .map(|report| report.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_reports)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Request a single order status report by venue order ID.
    ///
    /// Queries `info_frontend_open_orders` and filters for the given oid so the
    /// result includes trigger metadata (`trigger_px`, tpsl, `trailing_stop`, etc.).
    /// Falls back to `info_order_status` when the order is no longer open.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails, parsing fails, or the matched venue row cannot be
    /// resolved to an instrument or converted into a report. A genuinely absent order returns
    /// `Ok(None)`.
    #[pyo3(name = "request_order_status_report")]
    #[pyo3(signature = (venue_order_id=None, client_order_id=None))]
    fn py_request_order_status_report<'py>(
        &self,
        py: Python<'py>,
        venue_order_id: Option<&str>,
        client_order_id: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        let venue_order_id = venue_order_id
            .map(VenueOrderId::new_checked)
            .transpose()
            .map_err(to_pyvalue_err)?;
        let client_order_id = client_order_id
            .map(ClientOrderId::new_checked)
            .transpose()
            .map_err(to_pyvalue_err)?;

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            if venue_order_id.is_none() && client_order_id.is_none() {
                return Err(to_pyvalue_err(
                    "at least one of venue_order_id or client_order_id is required",
                ));
            }

            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;

            if let Some(coid) = client_order_id.as_ref()
                && let Some(report) = client
                    .request_order_status_report_by_client_order_id(&account_address, coid)
                    .await
                    .map_err(to_pyvalue_err)?
            {
                return Python::attach(|py| report.into_py_any(py));
            }

            let report = if let Some(vid) = venue_order_id.as_ref() {
                let oid: u64 = vid
                    .as_str()
                    .parse()
                    .map_err(|e| to_pyvalue_err(format!("invalid venue_order_id: {e}")))?;

                client
                    .request_order_status_report(&account_address, oid)
                    .await
                    .map_err(to_pyvalue_err)?
            } else {
                None
            };

            Python::attach(|py| match report {
                Some(report) => report.into_py_any(py),
                None => Ok(py.None()),
            })
        })
    }

    /// Request fill reports for a user.
    ///
    /// Fetches user fills via `info_user_fills` and parses them into `FillReports`.
    /// This method requires instruments to be added to the client cache via `cache_instrument()`.
    ///
    /// For vault tokens (starting with "vntls:") that are not in the cache, synthetic instruments
    /// will be created automatically.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails, parsing fails, or a venue row cannot be resolved
    /// to an instrument or converted into a report (the snapshot is then incomplete and must not be
    /// treated as authoritative).
    ///
    /// Returns an error if `account_id` is not set on the client.
    #[pyo3(name = "request_fill_reports")]
    fn py_request_fill_reports<'py>(
        &self,
        py: Python<'py>,
        instrument_id: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        let instrument_id = instrument_id
            .map(InstrumentId::from_str)
            .transpose()
            .map_err(to_pyvalue_err)?;

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let reports = client
                .request_fill_reports(&account_address, instrument_id)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_reports = reports
                    .into_iter()
                    .map(|report| report.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_reports)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Request position status reports for a user.
    ///
    /// Fetches clearinghouse state from the default and all cached builder dexes when unfiltered,
    /// plus spot clearinghouse state, then returns the union of perp asset positions (short/long
    /// with PnL) and spot holdings (long only). This method requires instruments to be added to the
    /// client cache via `cache_instrument()`.
    ///
    /// When `instrument_id` resolves to a specific product type, the opposite
    /// product's endpoint is skipped to avoid wasted round trips and make
    /// filtered queries independent of the unused endpoint's availability.
    /// HIP-4 outcomes live in `spotClearinghouseState`, so an outcome filter
    /// is routed like a spot filter (perp leg skipped).
    ///
    /// For vault tokens (starting with "vntls:") that are not in the cache,
    /// synthetic instruments will be created automatically.
    ///
    /// # Errors
    ///
    /// Returns an error if any clearinghouse request fails (when that product or dex is in scope),
    /// parsing fails, or a venue row cannot be resolved to an instrument or converted into a
    /// report (the snapshot is then incomplete and must not be treated as authoritative).
    ///
    /// Returns an error if `account_id` has not been set on the client.
    #[pyo3(name = "request_position_status_reports")]
    fn py_request_position_status_reports<'py>(
        &self,
        py: Python<'py>,
        instrument_id: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        let instrument_id = instrument_id
            .map(InstrumentId::from_str)
            .transpose()
            .map_err(to_pyvalue_err)?;

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let reports = client
                .request_position_status_reports(&account_address, instrument_id)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_reports = reports
                    .into_iter()
                    .map(|report| report.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_reports)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Request account state (balances and margins) for a user.
    ///
    /// Fetches perp and spot clearinghouse state and the account abstraction mode from
    /// Hyperliquid and merges them into a single `AccountState`. For unified and portfolio
    /// margin accounts, balances come from the spot state alone and spot USDC `hold` is the
    /// account-wide margin. Otherwise USDC comes from the perp margin summary only when that
    /// summary reflects non-zero collateral, margin used, or withdrawable balance; if the
    /// summary is absent or zeroed, spot USDC is used instead. Non-USDC tokens are always
    /// appended from the spot balances. Spot tokens the venue lists at zero are reported at
    /// zero, and USDC is reported at zero when there is no USDC balance, so a previous balance
    /// is cleared. On accounts without spot collateral this needs a perp summary in the response.
    ///
    /// # Errors
    ///
    /// Returns an error if `account_id` is not set, or if the perp clearinghouse, spot
    /// clearinghouse, or user abstraction request fails. Spot and abstraction failures are
    /// propagated so the caller sees real API errors instead of a silently truncated or
    /// misread snapshot.
    #[pyo3(name = "request_account_state")]
    fn py_request_account_state<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let account_state = client
                .request_account_state(&account_address)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| account_state.into_py_any(py))
        })
    }

    /// Request spot token balances for a user.
    ///
    /// Fetches `spotClearinghouseState` and returns one `AccountBalance` per
    /// non-zero token. USDC is included as a separate balance entry when present;
    /// callers that also report perp margin state must dedupe currencies before
    /// emitting an `AccountState`.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails or the response cannot be parsed.
    #[pyo3(name = "request_spot_balances")]
    fn py_request_spot_balances<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let balances = client
                .request_spot_balances(&account_address)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_balances = balances
                    .into_iter()
                    .map(|balance| balance.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_balances)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Request spot position status reports for a user.
    ///
    /// Each non-zero spot balance is reported as a Long position against its
    /// `{BASE}-{QUOTE}-SPOT` instrument. HIP-4 outcome side tokens arrive on
    /// this same endpoint with `coin` set to the `+<encoding>` token form;
    /// those balances are resolved against the matching Outcome instrument so
    /// outcome holdings surface as positions through the standard reconcile
    /// path.
    ///
    /// # Errors
    ///
    /// Returns an error if `account_id` has not been set, the API request fails,
    /// or a non-zero balance cannot be resolved to an instrument or converted
    /// into a report (the snapshot is then incomplete and must not be treated
    /// as authoritative).
    #[pyo3(name = "request_spot_position_status_reports")]
    fn py_request_spot_position_status_reports<'py>(
        &self,
        py: Python<'py>,
        instrument_id: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        let instrument_id = instrument_id
            .map(InstrumentId::from_str)
            .transpose()
            .map_err(to_pyvalue_err)?;

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let reports = client
                .request_spot_position_status_reports(&account_address, instrument_id)
                .await
                .map_err(to_pyvalue_err)?;

            Python::attach(|py| {
                let py_reports = reports
                    .into_iter()
                    .map(|report| report.into_py_any(py))
                    .collect::<PyResult<Vec<_>>>()?;
                let pylist = PyList::new(py, py_reports)?;
                Ok(pylist.into_py_any_unwrap(py))
            })
        })
    }

    /// Get spot clearinghouse state (per-token spot balances) for a user.
    #[pyo3(name = "info_spot_clearinghouse_state")]
    fn py_info_spot_clearinghouse_state<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let json = client
                .info_spot_clearinghouse_state(&account_address)
                .await
                .map_err(to_pyvalue_err)?;
            to_string(&json).map_err(to_pyvalue_err)
        })
    }

    /// Get user fee schedule and effective rates.
    #[pyo3(name = "info_user_fees")]
    fn py_info_user_fees<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let account_address = client.get_account_address().map_err(to_pyvalue_err)?;
            let json = client
                .info_user_fees(&account_address)
                .await
                .map_err(to_pyvalue_err)?;
            to_string(&json).map_err(to_pyvalue_err)
        })
    }

    /// Arms, replaces, or clears the account-wide scheduled cancellation of all open orders.
    ///
    /// `time` is a Unix timestamp in milliseconds, at least five seconds after the local
    /// clock when called. `None` clears the schedule. Allow extra time for rate limiting,
    /// network latency, and clock skew. The venue can still reject a delayed request.
    /// The schedule remains at the venue after disconnect or process exit; this method
    /// does not start a refresh loop or close positions.
    /// Convert Nautilus nanosecond timestamps to milliseconds before passing them here.
    /// The venue requires $1,000,000 trading volume and permits at most ten schedule triggers
    /// per day, resetting the trigger count at 00:00 UTC.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The timestamp is less than five seconds ahead of the local clock.
    /// - Credentials are missing or the request fails.
    /// - The venue rejects the action or returns an unexpected acknowledgement.
    #[pyo3(name = "schedule_cancel", signature = (time=None))]
    fn py_schedule_cancel<'py>(
        &self,
        py: Python<'py>,
        time: Option<u64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            client.schedule_cancel(time).await.map_err(to_pyvalue_err)?;
            Ok(Python::attach(|py| py.None()))
        })
    }

    /// Split an HIP-4 outcome's quote tokens into matched Yes and No side tokens.
    ///
    /// Submits a `userOutcome` exchange action with the `splitOutcome` operation:
    /// debits `amount` quote tokens and credits `amount` Yes plus `amount`
    /// No side tokens for the given `outcome` index. Ordinary directional
    /// buys and sells on outcome instruments go through the standard order path
    /// without calling this; the action is for dual-side market making and
    /// inventory creation.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the venue rejects the
    /// action, or the response cannot be parsed.
    #[pyo3(name = "submit_split_outcome")]
    fn py_submit_split_outcome<'py>(
        &self,
        py: Python<'py>,
        outcome: u32,
        amount: Decimal,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let response = client
                .submit_split_outcome(outcome, amount)
                .await
                .map_err(to_pyvalue_err)?;
            to_string(&response).map_err(to_pyvalue_err)
        })
    }

    /// Merge matched Yes + No side-token pairs of an HIP-4 outcome back into quote tokens.
    ///
    /// Submits a `userOutcome` action with the `mergeOutcome` operation. Pass
    /// `amount = None` to merge the maximum mergeable balance (venue-side
    /// `null`).
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the venue rejects the
    /// action, or the response cannot be parsed.
    #[pyo3(name = "submit_merge_outcome", signature = (outcome, amount=None))]
    fn py_submit_merge_outcome<'py>(
        &self,
        py: Python<'py>,
        outcome: u32,
        amount: Option<Decimal>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let response = client
                .submit_merge_outcome(outcome, amount)
                .await
                .map_err(to_pyvalue_err)?;
            to_string(&response).map_err(to_pyvalue_err)
        })
    }

    /// Merge `Yes` shares of every outcome in a multi-outcome question into quote tokens.
    ///
    /// Submits a `userOutcome` action with the `mergeQuestion` operation. Pass
    /// `amount = None` to merge the maximum balance.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the venue rejects the
    /// action, or the response cannot be parsed.
    #[pyo3(name = "submit_merge_question", signature = (question, amount=None))]
    fn py_submit_merge_question<'py>(
        &self,
        py: Python<'py>,
        question: u32,
        amount: Option<Decimal>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let response = client
                .submit_merge_question(question, amount)
                .await
                .map_err(to_pyvalue_err)?;
            to_string(&response).map_err(to_pyvalue_err)
        })
    }

    /// Swap `No` shares of one outcome into `Yes` shares of every other outcome.
    ///
    /// Submits a `userOutcome` action with the `negateOutcome` operation. Both
    /// outcomes must belong to the same multi-outcome `question`.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the venue rejects the
    /// action, or the response cannot be parsed.
    #[pyo3(name = "submit_negate_outcome")]
    fn py_submit_negate_outcome<'py>(
        &self,
        py: Python<'py>,
        question: u32,
        outcome: u32,
        amount: Decimal,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let response = client
                .submit_negate_outcome(question, outcome, amount)
                .await
                .map_err(to_pyvalue_err)?;
            to_string(&response).map_err(to_pyvalue_err)
        })
    }
}
