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

//! Example binary demonstrating Deribit WebSocket data streaming.
//!
//! This example connects to the Deribit WebSocket API and subscribes to trade data.
//! Supports both aggregated (100ms) and raw data streams.
//!
//! # Environment Variables
//!
//! For raw streams (required):
//! - `DERIBIT_TESTNET_API_KEY`: Your Deribit testnet API key
//! - `DERIBIT_TESTNET_API_SECRET`: Your Deribit testnet API secret
//!
//! For mainnet raw streams:
//! - `DERIBIT_API_KEY`: Your Deribit mainnet API key
//! - `DERIBIT_API_SECRET`: Your Deribit mainnet API secret
//!
//! # Usage
//!
//! ```bash
//! # Aggregated 100ms streams (no auth required)
//! cargo run -p nautilus-deribit --bin deribit-ws-data --features examples
//!
//! # Raw streams (requires auth)
//! cargo run -p nautilus-deribit --bin deribit-ws-data --features examples -- --raw --testnet
//! ```

use std::env;

use futures_util::StreamExt;
use nautilus_deribit::{
    common::enums::DeribitEnvironment,
    http::{client::DeribitHttpClient, models::DeribitCurrency},
    websocket::{
        auth::DERIBIT_DATA_SESSION_NAME, client::DeribitWebSocketClient,
        enums::DeribitUpdateInterval,
    },
};
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, any::InstrumentAny},
};
use tokio::{pin, signal};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    nautilus_common::logging::ensure_logging_initialized();

    let args: Vec<String> = env::args().collect();
    let environment = if args.iter().any(|a| a == "--testnet") {
        DeribitEnvironment::Testnet
    } else {
        DeribitEnvironment::Mainnet
    };

    let use_raw = args.iter().any(|a| a == "--raw");
    let instrument_override = args
        .iter()
        .position(|a| a == "--instrument")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let duration_secs = args
        .iter()
        .position(|a| a == "--duration")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok());

    log::info!(
        "Starting Deribit WebSocket data example ({environment}, {})",
        if use_raw { "raw" } else { "100ms" }
    );

    // Fetch instruments via HTTP to get proper instrument metadata
    let http_client = DeribitHttpClient::new(
        None,        // base_url
        environment, // environment
        10,          // timeout_secs
        3,           // max_retries
        1000,        // retry_delay_ms
        10_000,      // retry_delay_max_ms
        None,        // proxy_url
    )?;

    // Resolve target instrument early so we can fetch it explicitly if it's
    // outside the default BTC preload set (e.g., an ETH instrument, or a future
    // combo not returned by the unfiltered BTC query on some venues).
    let target_instrument_id = instrument_override.as_deref().map_or_else(
        || InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
        |s| {
            let with_venue = if s.contains('.') {
                s.to_string()
            } else {
                format!("{s}.DERIBIT")
            };

            InstrumentId::from(with_venue.as_str())
        },
    );

    log::info!("Fetching BTC instruments from Deribit...");
    let mut instruments = http_client
        .request_instruments(DeribitCurrency::BTC, None)
        .await?;

    let (future_combos, option_combos) =
        instruments
            .iter()
            .fold((0_usize, 0_usize), |(f, o), inst| match inst {
                InstrumentAny::CryptoFuturesSpread(_) => (f + 1, o),
                InstrumentAny::CryptoOptionSpread(_) => (f, o + 1),
                _ => (f, o),
            });

    log::info!(
        "Fetched {} BTC instruments ({} future combos, {} option combos)",
        instruments.len(),
        future_combos,
        option_combos,
    );

    if !instruments.iter().any(|i| i.id() == target_instrument_id) {
        log::info!(
            "Target instrument {target_instrument_id} not in default preload; fetching directly..."
        );
        let extra = http_client.request_instrument(target_instrument_id).await?;
        instruments.push(extra);
    }

    // Create WebSocket client based on whether raw streams are requested
    let mut ws_client = if use_raw {
        log::info!("Creating authenticated client for raw streams");
        DeribitWebSocketClient::with_credentials(environment, None, None, None, None)?
    } else {
        log::info!("Creating public client for 100ms streams");
        DeribitWebSocketClient::new_public(environment, None)?
    };

    ws_client.cache_instruments(&instruments);
    log::info!("Connecting to Deribit WebSocket...");
    ws_client.connect().await?;
    log::info!("Connected to Deribit WebSocket");

    // Authenticate if using raw streams
    if use_raw {
        log::info!("Authenticating WebSocket connection for raw streams...");
        ws_client
            .authenticate_session(DERIBIT_DATA_SESSION_NAME)
            .await?;
        log::info!("Authentication successful");
    }

    // Set interval based on mode
    let interval = if use_raw {
        Some(DeribitUpdateInterval::Raw)
    } else {
        None // Uses default 100ms
    };

    let instrument_id = target_instrument_id;
    log::info!(
        "Subscribing to trades for {instrument_id} (interval: {})",
        interval.map_or("100ms", |i| i.as_str())
    );
    ws_client.subscribe_trades(instrument_id, interval).await?;

    // Optional: Subscribe to other data types
    // ws_client.subscribe_book(instrument_id, interval).await?;
    // ws_client.subscribe_ticker(instrument_id, interval).await?;
    // ws_client.subscribe_quotes(instrument_id).await?;

    // Create a future that completes on CTRL+C
    let sigint = signal::ctrl_c();
    pin!(sigint);

    let stream = ws_client.stream()?;
    tokio::pin!(stream);

    log::info!("Listening for market data... Press Ctrl+C to exit");

    let timeout: futures_util::future::BoxFuture<'_, ()> = match duration_secs {
        Some(secs) => Box::pin(tokio::time::sleep(tokio::time::Duration::from_secs(secs))),
        None => Box::pin(std::future::pending::<()>()),
    };

    pin!(timeout);

    loop {
        tokio::select! {
            Some(msg) = stream.next() => {
                log::info!("{msg:?}");
            }
            _ = &mut sigint => {
                log::info!("Received SIGINT, closing connection...");
                ws_client.close().await?;
                break;
            }
            () = &mut timeout => {
                log::info!("Duration elapsed, closing connection...");
                ws_client.close().await?;
                break;
            }
            else => break,
        }
    }

    log::info!("Deribit WebSocket example finished");
    Ok(())
}
