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

//! [NautilusTrader](https://nautilustrader.io) adapter for the
//! [FinFeedAPI Prediction Markets API](https://www.finfeedapi.com/products/prediction-markets-api?ref=nautilus),
//! provided by API Bricks.
//!
//! This crate provides authenticated REST and WebSocket access, checked Polymarket and Kalshi
//! binary Yes/No instrument definitions, historical data requests, WebSocket quote and trade
//! streaming, and L2 book and closed-bar polling. Order execution is unsupported.
//! Importing the Python package neither reads credentials nor connects.
//!
//! [`http::client::FinFeedHttpClient`] returns typed provider results.
//! [`data::FinFeedDataClient`] uses explicit instrument selections, streams live quotes and trades
//! over per-venue FinFeed WebSocket connections, and shares a finite REST request allowance across
//! bootstrap, history, book/bar polling, and retries. Neither WebSocket streams nor polling
//! guarantee automatic backfill. Historical L2 market-by-price (MBP) replay requires a returned
//! snapshot seed and relies on source action and continuity assumptions. OHLCV `LAST` does not
//! establish trade-only prices, and no authoritative settlement event is inferred.
//!
//! [`loaders::FinFeedDataLoader`] retrieves historical data with retained instrument definitions.
//! Optional Python bindings expose provider identity, configuration, factories, the standalone data
//! loader, and read-only REST access with typed queries and results.
//!
//! The official FinFeedAPI API reference can be found at
//! <https://www.finfeedapi.com/products/prediction-markets-api/docs?ref=nautilus>.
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
//! Feature flags control code inclusion for Rust builds and Python bindings:
//!
//! - `extension-module`: Builds as a Python extension module.
//! - `fuzz`: Enables the REST decoder and domain conversion libFuzzer target.
//! - `high-precision` (default): Enables
//!   [high-precision mode](https://nautilustrader.io/docs/nightly/getting_started/installation/#precision-mode)
//!   to use 128-bit value types.
//! - `python`: Enables Python bindings for identity, configuration, factories, the standalone data
//!   loader, and read-only REST access with typed queries and results through [PyO3](https://pyo3.rs).
//! - `simulation`: Routes time, HTTP, and WebSocket transport through deterministic simulation with
//!   `cfg(madsim)`. Simulated transport supports plaintext local peers; HTTPS/WSS and explicit proxies
//!   require native tests.
//!
//! # Integrator Attribution
//!
//! FinFeed REST requests and WebSocket upgrades send `X-Referrer: nautilus` for API Bricks usage
//! attribution. The fixed header contains no credential or account data.
//!
//! See [attribution details](https://nautilustrader.io/docs/nightly/integrations/finfeed/#integrator-attribution).
//!
//! # Documentation
//!
//! - [Integration guide](https://nautilustrader.io/docs/nightly/integrations/finfeed/)
//! - [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/finfeed/examples)
//! - [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/finfeed)

#![warn(rustc::all)]
#![deny(unsafe_code)]
#![deny(nonstandard_style)]
#![deny(missing_debug_implementations)]
#![deny(clippy::missing_errors_doc)]
#![deny(clippy::missing_panics_doc)]
#![deny(rustdoc::broken_intra_doc_links)]

pub mod common;
pub mod config;
pub mod data;
pub mod factories;
pub mod http;
pub mod instruments;
pub mod loaders;
pub mod websocket;

mod book;
mod history;
mod parse;

#[cfg(feature = "python")]
pub mod python;
