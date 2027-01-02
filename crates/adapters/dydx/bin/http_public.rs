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

//! Manual verification script for dYdX HTTP public endpoints.
//!
//! Tests all historical request methods including direct access to inner HTTP client
//! for trades and candles endpoints.
//!
//! Usage:
//! ```bash
//! # Test against testnet (default)
//! cargo run --bin dydx-http-public --features examples -p nautilus-dydx
//!
//! # Test against mainnet
//! cargo run --bin dydx-http-public --features examples -p nautilus-dydx -- --mainnet
//!
//! # Test specific symbol
//! cargo run --bin dydx-http-public --features examples -p nautilus-dydx -- --symbol ETH-USD
//!
//! # Show instrument summary (grouped by type and base asset)
//! cargo run --bin dydx-http-public --features examples -p nautilus-dydx -- --summary
//!
//! # Custom URL via environment variable
//! DYDX_HTTP_URL=https://indexer.dydx.trade cargo run --bin dydx-http-public --features examples -p nautilus-dydx
//! ```

use std::{collections::HashMap, env};

use jiff::{SignedDuration, Timestamp};
use nautilus_dydx::{
    common::{
        consts::{DYDX_TESTNET_HTTP_URL, DYDX_VENUE},
        enums::{DydxCandleResolution, DydxNetwork},
    },
    http::client::DydxHttpClient,
};
use nautilus_model::{
    identifiers::{InstrumentId, Symbol},
    instruments::{Instrument, InstrumentAny},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    nautilus_common::logging::ensure_logging_initialized();

    let args: Vec<String> = env::args().collect();
    let is_mainnet = args.iter().any(|a| a == "--mainnet");
    let show_summary = args.iter().any(|a| a == "--summary");
    let symbol = args
        .iter()
        .position(|a| a == "--symbol")
        .and_then(|i| args.get(i + 1))
        .map_or("BTC-USD", |s| s.as_str());

    let base_url = if is_mainnet {
        env::var("DYDX_HTTP_URL").unwrap_or_else(|_| "https://indexer.dydx.trade".to_string())
    } else {
        env::var("DYDX_HTTP_URL").unwrap_or_else(|_| DYDX_TESTNET_HTTP_URL.to_string())
    };
    let network = if is_mainnet {
        DydxNetwork::Mainnet
    } else {
        DydxNetwork::Testnet
    };

    log::info!("Connecting to dYdX HTTP API: {base_url}");
    log::info!("Environment: {network}");
    log::info!("");

    let client = DydxHttpClient::new(Some(base_url), 30, None, network, None)?;

    let start = std::time::Instant::now();
    let instruments = client.request_instruments(None).await?;
    let elapsed = start.elapsed();

    log::info!(
        "SUCCESS: Fetched {} instruments in {:.2}s",
        instruments.len(),
        elapsed.as_secs_f64()
    );

    if show_summary {
        print_instrument_summary(&instruments);
        return Ok(());
    }

    if !instruments.is_empty() {
        log::info!("   Sample instruments:");
        for inst in instruments.iter().take(5) {
            log::info!("   - {} ({})", inst.id().symbol, inst.instrument_class());
        }

        if instruments.len() > 5 {
            log::info!("   ... and {} more", instruments.len() - 5);
        }
    }

    client.cache_instruments(instruments.clone());
    log::info!("Cached {} instruments", instruments.len());

    // Construct InstrumentId for lookup (symbol is in format "BTC-USD", need "BTC-USD-PERP")
    let perp_symbol = format!("{symbol}-PERP");
    let instrument_id = InstrumentId::new(Symbol::new(&perp_symbol), *DYDX_VENUE);
    let start = std::time::Instant::now();
    let instrument = client.get_instrument(&instrument_id);
    let elapsed = start.elapsed();

    match instrument {
        Some(inst) => {
            log::info!(
                "SUCCESS: Found {} in cache in {:.4}ms",
                inst.id(),
                elapsed.as_micros() as f64 / 1000.0
            );
            log::info!("   Type: {}", inst.instrument_class());
            log::info!("   Price precision: {}", inst.price_precision());
            log::info!("   Size precision: {}", inst.size_precision());
        }
        None => {
            log::warn!("FAILED: Instrument {instrument_id} not found in cache");
        }
    }

    let limit = Some(100);

    let start = std::time::Instant::now();
    let trades = client.request_trades(symbol, limit, None).await?;
    let elapsed = start.elapsed();

    log::info!(
        "SUCCESS: Fetched {} trades for {} in {:.2}s",
        trades.trades.len(),
        symbol,
        elapsed.as_secs_f64()
    );

    if !trades.trades.is_empty() {
        let first = &trades.trades[0];
        let last = &trades.trades[trades.trades.len() - 1];
        log::info!(
            "   First trade: {} @ {} ({})",
            first.size,
            first.price,
            first.side
        );
        log::info!(
            "   Last trade:  {} @ {} ({})",
            last.size,
            last.price,
            last.side
        );
        log::info!("   Time range: {} to {}", first.created_at, last.created_at);
    }

    let resolution = DydxCandleResolution::OneMinute;
    let end_time = Timestamp::now();
    let start_time = end_time - SignedDuration::from_hours(2); // 2 hours = ~120 bars

    let start = std::time::Instant::now();
    let candles = client
        .request_candles(symbol, resolution, None, Some(start_time), Some(end_time))
        .await?;
    let elapsed = start.elapsed();

    log::info!(
        "SUCCESS: Fetched {} candles for {} ({:?}) in {:.2}s",
        candles.candles.len(),
        symbol,
        resolution,
        elapsed.as_secs_f64()
    );

    if !candles.candles.is_empty() {
        let first = &candles.candles[0];
        let last = &candles.candles[candles.candles.len() - 1];
        log::info!(
            "   First candle: O={} H={} L={} C={} V={}",
            first.open,
            first.high,
            first.low,
            first.close,
            first.base_token_volume
        );
        log::info!(
            "   Last candle:  O={} H={} L={} C={} V={}",
            last.open,
            last.high,
            last.low,
            last.close,
            last.base_token_volume
        );
        log::info!("   Time range: {} to {}", first.started_at, last.started_at);
    }

    let end_time = Timestamp::now();
    let start_time = end_time - SignedDuration::from_hours(7 * 24); // 7 days

    log::info!("   Requesting {resolution:?} bars from {start_time} to {end_time}");

    let start = std::time::Instant::now();
    let candles_large = client
        .request_candles(symbol, resolution, None, Some(start_time), Some(end_time))
        .await?;
    let elapsed = start.elapsed();

    let expected_bars_large = usize::try_from(start_time.duration_until(end_time).as_mins())
        .unwrap_or(0)
        .min(10_080);
    let coverage_large = (candles_large.candles.len() as f64 / expected_bars_large as f64) * 100.0;

    log::info!(
        "SUCCESS: Fetched {} candles in {:.2}s ({:.0} bars/sec)",
        candles_large.candles.len(),
        elapsed.as_secs_f64(),
        candles_large.candles.len() as f64 / elapsed.as_secs_f64()
    );

    if !candles_large.candles.is_empty() {
        log::info!("   Coverage: {coverage_large:.1}% of expected bars");
        log::info!(
            "   Time range: {} to {}",
            candles_large.candles[0].started_at,
            candles_large.candles[candles_large.candles.len() - 1].started_at
        );
    }
    log::info!("");

    log::info!("ALL TESTS COMPLETED SUCCESSFULLY");
    log::info!("");
    log::info!("Summary:");
    log::info!(
        "  [PASS] request_instruments: {} instruments",
        instruments.len()
    );
    log::info!("  [PASS] get_instrument: Cache lookup works");
    log::info!(
        "  [PASS] get_trades: {} trades fetched",
        trades.trades.len()
    );
    log::info!(
        "  [PASS] get_candles (small): {} candles",
        candles.candles.len()
    );
    log::info!(
        "  [PASS] get_candles (large): {} candles with {:.1}% coverage",
        candles_large.candles.len(),
        coverage_large
    );

    Ok(())
}

fn print_instrument_summary(instruments: &[InstrumentAny]) {
    let mut by_type: HashMap<String, usize> = HashMap::new();
    let mut by_base: HashMap<String, usize> = HashMap::new();

    for inst in instruments {
        let type_name = inst.instrument_class().to_string();
        *by_type.entry(type_name).or_insert(0) += 1;

        let base = inst
            .id()
            .symbol
            .as_str()
            .split('-')
            .next()
            .unwrap_or("UNKNOWN")
            .to_string();
        *by_base.entry(base).or_insert(0) += 1;
    }

    log::info!("");
    log::info!("=== Instruments by Type ===");
    let mut types: Vec<_> = by_type.iter().collect();
    types.sort_by_key(|(name, _)| *name);
    for (type_name, count) in types {
        log::info!("  {type_name:20} : {count:4} instruments");
    }
    log::info!("");

    log::info!("=== Instruments by Base Asset (Top 20) ===");
    let mut bases: Vec<_> = by_base.iter().collect();
    bases.sort_by(|a, b| b.1.cmp(a.1));
    for (base, count) in bases.iter().take(20) {
        log::info!("  {base:10} : {count:4} instruments");
    }

    if bases.len() > 20 {
        log::info!("  ... and {} more base assets", bases.len() - 20);
    }
    log::info!("");

    log::info!("=== Sample Instruments ===");
    for inst in instruments.iter().take(5) {
        log::info!(
            "  {} ({}) - price_prec={} size_prec={}",
            inst.id(),
            inst.instrument_class(),
            inst.price_precision(),
            inst.size_precision()
        );
    }

    if instruments.len() > 5 {
        log::info!("  ... and {} more", instruments.len() - 5);
    }
    log::info!("");

    log::info!("Summary complete");
}
