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

//! [NautilusTrader](https://nautilustrader.io) adapter for the
//! [Aperiodic market data API](https://aperiodic.io/api-docs?ref=nautilus).
//!
//! The adapter provides authenticated REST discovery and typed aggregate history, with closed
//! arrival-clock subscriptions over WebSocket. The provider venues are Binance USD-M, OKX
//! perpetuals, and Hyperliquid perpetuals.
//!
//! [`factories::AperiodicDataClientFactory`] creates the live node's [`data::AperiodicDataClient`].
//! [`loaders::AperiodicDataLoader`] retrieves standalone history over inclusive interval-close
//! bounds at most 31 days apart. Use [`series::AperiodicSeries::data_type`] to identify a series
//! on both paths. Live `ts_init` records receipt time. Historical `ts_init` models interval-close
//! availability. Aperiodic can publish the original Binance BTCUSDT instrument definition.
//!
//! [`config::AperiodicDataClientConfig`] controls credentials and endpoints. The client and loader
//! read `APERIODIC_API_KEY` at construction if the config omits the key. Importing the Python
//! package requires neither credentials nor a network connection.
//! Set `publish_instrument` to `false` when a Binance client publishes the definition in the same
//! node. Address Aperiodic custom data by its client ID and keep native bar subscriptions on Binance.
//!
//! # NautilusTrader
//!
//! [NautilusTrader](https://nautilustrader.io) is an open-source, production-grade, Rust-native trading engine
//! with a deterministic, event-driven architecture for multi-asset, multi-venue systems.
//!
//! The system spans research, simulation, and live execution, providing research-to-live semantic parity.
//!
//! # Feature Flags
//!
//! Feature flags control code inclusion for Rust builds and Python bindings.
//!
//! - `examples`: Enables the live-node data tester.
//! - `extension-module`: Builds as a Python extension module.
//! - `fuzz`: Enables the structured JSON and Parquet fuzz targets.
//! - `high-precision`: Enables
//!   [high-precision mode](https://nautilustrader.io/docs/nightly/getting_started/installation/#precision-mode)
//!   to use 128-bit Nautilus price, quantity, and money types.
//! - `python`: Enables Python bindings for configuration, the live-node factory, the standalone
//!   history loader, the dataset selector, and typed payloads through [PyO3](https://pyo3.rs).
//! - `simulation`: Routes time, HTTP, and WebSocket transport through deterministic simulation
//!   with `cfg(madsim)`.
//!
//! # Documentation
//!
//! - [Integration guide](https://nautilustrader.io/docs/nightly/integrations/aperiodic/)
//! - [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/aperiodic/examples)
//! - [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/aperiodic)
//! - [Aggregate wire evidence](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/aperiodic/test_data/README.md)

#![warn(rustc::all)]
#![deny(unsafe_code)]
#![deny(nonstandard_style)]
#![deny(missing_debug_implementations)]
#![deny(clippy::missing_errors_doc)]
#![deny(clippy::missing_panics_doc)]
#![deny(rustdoc::broken_intra_doc_links)]

pub mod config;
pub mod data;
pub mod factories;
pub mod loaders;

mod common;
mod http;
mod parquet;
mod websocket;

#[cfg(feature = "python")]
pub mod python;

#[cfg(test)]
mod tests;

pub use common::{data_types, series, symbol as instruments};
