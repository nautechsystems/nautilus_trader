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

//! Manual verification script for dYdX WebSocket private channels (subaccount updates).
//!
//! Subscribes to subaccount order, fill, and position updates via WebSocket.
//! dYdX v4 uses wallet-based subscriptions (no API key signing required for WS).
//!
//! Usage:
//! ```bash
//! # Test against testnet (default)
//! DYDX_TESTNET_PRIVATE_KEY="your hex private key" cargo run --bin dydx-ws-exec --features examples -p nautilus-dydx
//!
//! # Test against mainnet
//! DYDX_PRIVATE_KEY="your hex private key" \
//! DYDX_WS_URL=wss://indexer.dydx.trade/v4/ws \
//! DYDX_HTTP_URL=https://indexer.dydx.trade \
//! cargo run --bin dydx-ws-exec --features examples -p nautilus-dydx -- --mainnet
//!
//! # With custom subaccount
//! DYDX_PRIVATE_KEY="your hex private key" cargo run --bin dydx-ws-exec --features examples -p nautilus-dydx -- --subaccount 1
//! ```

use std::{env, time::Duration};

use nautilus_dydx::{
    common::{
        consts::{DYDX_TESTNET_HTTP_URL, DYDX_TESTNET_WS_URL},
        credential::credential_env_vars,
        enums::DydxNetwork,
    },
    execution::wallet::Wallet,
    http::client::DydxHttpClient,
    websocket::{DydxWsOutputMessage, client::DydxWebSocketClient},
};

const DEFAULT_SUBACCOUNT: u32 = 0;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    nautilus_common::logging::ensure_logging_initialized();

    let args: Vec<String> = env::args().collect();
    let is_mainnet = args.iter().any(|a| a == "--mainnet");
    let subaccount_number = args
        .iter()
        .position(|a| a == "--subaccount")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(DEFAULT_SUBACCOUNT);

    let network = if is_mainnet {
        DydxNetwork::Mainnet
    } else {
        DydxNetwork::Testnet
    };
    let (pk_var, _) = credential_env_vars(network);
    let private_key =
        env::var(pk_var).map_err(|_| format!("{pk_var} environment variable not set"))?;

    let ws_url = if is_mainnet {
        env::var("DYDX_WS_URL").unwrap_or_else(|_| "wss://indexer.dydx.trade/v4/ws".to_string())
    } else {
        env::var("DYDX_WS_URL").unwrap_or_else(|_| DYDX_TESTNET_WS_URL.to_string())
    };

    let http_url = if is_mainnet {
        env::var("DYDX_HTTP_URL").unwrap_or_else(|_| "https://indexer.dydx.trade".to_string())
    } else {
        env::var("DYDX_HTTP_URL").unwrap_or_else(|_| DYDX_TESTNET_HTTP_URL.to_string())
    };

    log::info!("Connecting to dYdX WebSocket API: {ws_url}");
    log::info!(
        "Environment: {}",
        if is_mainnet { "MAINNET" } else { "TESTNET" }
    );
    log::info!("Subaccount: {subaccount_number}");
    log::info!("");

    let wallet = Wallet::from_private_key(&private_key)?;
    let account = wallet.account_offline()?;
    let wallet_address = account.address.clone();
    log::info!("Wallet address: {wallet_address}");
    log::info!("");

    let http_client = DydxHttpClient::new(Some(http_url.clone()), 30, None, network, None)?;

    log::info!("Fetching instruments from HTTP API...");
    let instruments = http_client.request_instruments(None).await?;
    log::info!("Fetched {} instruments", instruments.len());

    let mut ws_client = DydxWebSocketClient::new_public(ws_url, Some(30), None);
    ws_client.cache_instruments(instruments);
    ws_client.connect().await?;

    tokio::time::sleep(Duration::from_millis(500)).await;

    log::info!("Subscribing to subaccount: {wallet_address}/{subaccount_number}");
    ws_client
        .subscribe_subaccount(&wallet_address, subaccount_number)
        .await?;

    let Some(mut rx) = ws_client.take_receiver() else {
        log::warn!("No inbound WebSocket receiver available; exiting");
        return Ok(());
    };

    let sigint = tokio::signal::ctrl_c();
    tokio::pin!(sigint);

    let mut event_count = 0;
    log::info!("Listening for subaccount updates (press Ctrl+C to stop)...");
    log::info!("");

    loop {
        tokio::select! {
            maybe_event = rx.recv() => {
                match maybe_event {
                    Some(event) => {
                        event_count += 1;
                        log::debug!("[Event #{event_count}] {event:?}");

                        match event {
                            DydxWsOutputMessage::SubaccountSubscribed(_) => {
                                log::info!("[Event #{event_count}] Subaccount subscribed");
                            }
                            DydxWsOutputMessage::SubaccountsChannelData(ref data) => {
                                let orders = data.contents.orders.as_ref().map_or(0, |o| o.len());
                                let fills = data.contents.fills.as_ref().map_or(0, |f| f.len());
                                log::info!("[Event #{event_count}] Channel data: {orders} order(s), {fills} fill(s)");
                            }
                            _ => {}
                        }
                    }
                    None => {
                        log::info!("WebSocket message stream closed");
                        break;
                    }
                }
            }
            _ = &mut sigint => {
                log::info!("Received SIGINT, closing connection...");
                ws_client.disconnect().await?;
                break;
            }
            else => break,
        }
    }

    log::info!("");
    log::info!("WebSocket execution test completed");
    log::info!("Total events received: {event_count}");

    Ok(())
}
