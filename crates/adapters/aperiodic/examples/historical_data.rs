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

//! Discovers and loads up to ten rows from an Aperiodic aggregate series.
//!
//! Set `APERIODIC_API_KEY` to a key with history access. Pass inclusive interval-close timestamps.

use std::num::NonZeroUsize;

use anyhow::Context;
use jiff::Timestamp;
use nautilus_aperiodic::{
    config::AperiodicDataClientConfig, loaders::AperiodicDataLoader, series::AperiodicSeries,
};
use nautilus_core::UnixNanos;

const ROW_LIMIT: NonZeroUsize = NonZeroUsize::new(10).unwrap();
const USAGE: &str = "Usage: historical_data <DATASET> [<EXCHANGE> <ATLAS_SYMBOL> <INTERVAL> <CLOCK>] <START_RFC3339> <END_RFC3339>";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();

    if matches!(args.as_slice(), [arg] if matches!(arg.as_str(), "-h" | "--help")) {
        println!("{USAGE}");
        return Ok(());
    }

    let (dataset, exchange, symbol, interval, clock, start, end) = match args.as_slice() {
        [dataset, start, end] => (
            dataset.as_str(),
            "binance-futures",
            "perpetual-BTC-USDT:USDT",
            "1m",
            "true",
            start.as_str(),
            end.as_str(),
        ),
        [dataset, exchange, symbol, interval, clock, start, end] => (
            dataset.as_str(),
            exchange.as_str(),
            symbol.as_str(),
            interval.as_str(),
            clock.as_str(),
            start.as_str(),
            end.as_str(),
        ),
        _ => anyhow::bail!(USAGE),
    };

    let series = AperiodicSeries::new(
        dataset.parse()?,
        exchange,
        symbol,
        interval.parse()?,
        clock.parse()?,
    )?;

    let start = parse_close(start).context("invalid start close")?;
    let end = parse_close(end).context("invalid end close")?;
    let loader = AperiodicDataLoader::new(&AperiodicDataClientConfig::default())?;
    let catalog = loader.catalog().await?;
    let symbols = loader.symbols(exchange).await?;
    println!(
        "Catalog datasets: {}",
        catalog["metrics"].as_array().map_or(0, Vec::len)
    );
    println!(
        "Symbols on {exchange}: {}",
        symbols["symbols"].as_array().map_or(0, Vec::len)
    );

    let rows = loader
        .request_series(&series, start, end, Some(ROW_LIMIT))
        .await?;
    println!(
        "Received {} {dataset} rows for {exchange}/{symbol}",
        rows.len()
    );

    for row in rows {
        println!("{} {:?}", row.data.ts_event(), row.data);
    }

    Ok(())
}

fn parse_close(value: &str) -> anyhow::Result<UnixNanos> {
    let timestamp: Timestamp = value.parse()?;
    let nanos = u64::try_from(timestamp.as_nanosecond())?;
    Ok(UnixNanos::from(nanos))
}
