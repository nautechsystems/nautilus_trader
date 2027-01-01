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

//! Manual verification script for dYdX HTTP private endpoints (account data).
//!
//! Tests subaccount queries including balance, open orders, and fill history.
//! Requires a wallet address but no API key authentication (dYdX v4 uses blockchain addresses).
//!
//! Usage:
//! ```bash
//! # Test against testnet (default)
//! DYDX_TESTNET_PRIVATE_KEY="your hex private key" cargo run --bin dydx-http-private --features examples -p nautilus-dydx
//!
//! # Test against mainnet
//! DYDX_PRIVATE_KEY="your hex private key" \
//! DYDX_HTTP_URL=https://indexer.dydx.trade \
//! cargo run --bin dydx-http-private --features examples -p nautilus-dydx -- --mainnet
//!
//! # With custom subaccount and market filter
//! DYDX_PRIVATE_KEY="your hex private key" cargo run --bin dydx-http-private --features examples -p nautilus-dydx -- \
//!   --subaccount 1 \
//!   --market BTC-USD
//! ```

use std::env;

use nautilus_dydx::{
    common::{
        consts::DYDX_TESTNET_HTTP_URL,
        credential::{credential_env_vars, resolve_wallet_address},
        enums::DydxNetwork,
    },
    execution::wallet::Wallet,
    http::client::DydxHttpClient,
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

    let market_filter = args
        .iter()
        .position(|a| a == "--market")
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str());

    let network = if is_mainnet {
        DydxNetwork::Mainnet
    } else {
        DydxNetwork::Testnet
    };
    let (pk_var, _) = credential_env_vars(network);
    let private_key =
        env::var(pk_var).map_err(|_| format!("{pk_var} environment variable not set"))?;

    // Allow overriding wallet address (for permissioned key setups)
    let wallet_address_override = resolve_wallet_address(None, network);

    let http_url = if is_mainnet {
        env::var("DYDX_HTTP_URL").unwrap_or_else(|_| "https://indexer.dydx.trade".to_string())
    } else {
        env::var("DYDX_HTTP_URL").unwrap_or_else(|_| DYDX_TESTNET_HTTP_URL.to_string())
    };

    log::info!("Connecting to dYdX HTTP API: {http_url}");
    log::info!(
        "Environment: {}",
        if is_mainnet { "MAINNET" } else { "TESTNET" }
    );
    log::info!("Subaccount: {subaccount_number}");

    if let Some(market) = market_filter {
        log::info!("Market filter: {market}");
    }
    log::info!("");

    let wallet = Wallet::from_private_key(&private_key)?;
    let account = wallet.account_offline()?;
    let derived_address = account.address.clone();

    // Use override address if provided (for API/permissioned key setups)
    let wallet_address = wallet_address_override.unwrap_or_else(|| derived_address.clone());

    log::info!("Derived address (from private key): {derived_address}");
    if wallet_address == derived_address {
        log::info!("Wallet address: {wallet_address}");
    } else {
        log::info!("Using override address (DYDX_WALLET_ADDRESS): {wallet_address}");
    }
    log::info!("");

    let client = DydxHttpClient::new(Some(http_url), 30, None, network, None)?;

    log::info!("Fetching subaccount info...");
    let start = std::time::Instant::now();
    let subaccount = client
        .raw_client()
        .get_subaccount(&wallet_address, subaccount_number)
        .await?;
    let elapsed = start.elapsed();

    log::info!(
        "SUCCESS: Fetched subaccount data in {:.2}s",
        elapsed.as_secs_f64()
    );
    log::info!(
        "   Subaccount: {}/{}",
        subaccount.subaccount.address,
        subaccount.subaccount.subaccount_number
    );
    log::info!("   Equity: {}", subaccount.subaccount.equity);
    log::info!(
        "   Free collateral: {}",
        subaccount.subaccount.free_collateral
    );

    if subaccount.subaccount.open_perpetual_positions.is_empty() {
        log::info!("   Open positions: 0");
    } else {
        log::info!(
            "   Open positions: {}",
            subaccount.subaccount.open_perpetual_positions.len()
        );

        for pos in subaccount
            .subaccount
            .open_perpetual_positions
            .values()
            .take(5)
        {
            log::info!(
                "     - {}: size={}, entry_price={}, unrealized_pnl={}",
                pos.market,
                pos.size,
                pos.entry_price,
                pos.unrealized_pnl
            );
        }
    }
    log::info!("");

    log::info!("Fetching open orders...");
    let start = std::time::Instant::now();
    let orders = client
        .raw_client()
        .get_orders(&wallet_address, subaccount_number, market_filter, None)
        .await?;
    let elapsed = start.elapsed();

    log::info!(
        "SUCCESS: Fetched {} open orders in {:.2}s",
        orders.len(),
        elapsed.as_secs_f64()
    );

    if !orders.is_empty() {
        log::info!("   Sample orders:");
        for order in orders.iter().take(5) {
            log::info!(
                "   - {}: {} {} @ {} ({})",
                order.id,
                order.side,
                order.size,
                order.price,
                order.status
            );
        }

        if orders.len() > 5 {
            log::info!("   ... and {} more", orders.len() - 5);
        }
    }
    log::info!("");

    log::info!("Fetching recent fills...");
    let start = std::time::Instant::now();
    let fills = client
        .raw_client()
        .get_fills(&wallet_address, subaccount_number, market_filter, Some(100))
        .await?;
    let elapsed = start.elapsed();

    log::info!(
        "SUCCESS: Fetched {} fills in {:.2}s",
        fills.fills.len(),
        elapsed.as_secs_f64()
    );

    if !fills.fills.is_empty() {
        log::info!("   Recent fills:");
        for fill in fills.fills.iter().take(5) {
            log::info!(
                "   - {}: {} {} @ {} (fee: {})",
                fill.market_type,
                fill.side,
                fill.size,
                fill.price,
                fill.fee
            );
        }

        if fills.fills.len() > 5 {
            log::info!("   ... and {} more", fills.fills.len() - 5);
        }
    }
    log::info!("");

    log::info!("ALL TESTS COMPLETED SUCCESSFULLY");
    log::info!("");
    log::info!("Summary:");
    log::info!(
        "  [PASS] get_subaccount: Equity={}, Positions={}",
        subaccount.subaccount.equity,
        subaccount.subaccount.open_perpetual_positions.len()
    );
    log::info!("  [PASS] get_orders: {} open orders", orders.len());
    log::info!("  [PASS] get_fills: {} fills fetched", fills.fills.len());

    Ok(())
}
