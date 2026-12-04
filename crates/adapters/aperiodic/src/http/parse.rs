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

//! Conversion from Binance USD-M exchange information to native instruments.

use anyhow::Context;
use nautilus_core::{Params, UnixNanos};
use nautilus_model::{
    identifiers::Symbol,
    instruments::{CryptoPerpetual, InstrumentAny},
    types::{Currency, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use serde::Deserialize;

use super::models::{
    BinanceExchangeInfo, BinanceSymbolFilter, BinanceTradingStatus, BinanceUsdSymbol,
};
use crate::common::symbol::AperiodicInstrument;

const BINANCE_BTCUSDT: &str = "BTCUSDT";

pub(crate) fn parse_definition(
    info: &BinanceExchangeInfo,
    now: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    let mut matching = info.symbols.iter().filter(|symbol| {
        symbol.get("symbol").and_then(serde_json::Value::as_str) == Some(BINANCE_BTCUSDT)
    });

    let Some(symbol) = matching.next() else {
        anyhow::bail!("Binance USD-M exchangeInfo has no {BINANCE_BTCUSDT} definition");
    };

    anyhow::ensure!(
        matching.next().is_none(),
        "Binance USD-M exchangeInfo has multiple {BINANCE_BTCUSDT} definitions",
    );

    let symbol = BinanceUsdSymbol::deserialize(symbol)
        .context("Invalid Binance USD-M BTCUSDT definition")?;
    parse_binance_symbol(&symbol, now)
}

fn parse_binance_symbol(
    symbol: &BinanceUsdSymbol,
    now: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    anyhow::ensure!(
        symbol.pair == BINANCE_BTCUSDT
            && symbol.contract_type == "PERPETUAL"
            && symbol.underlying_type == "COIN"
            && symbol.base_asset == "BTC"
            && symbol.quote_asset == "USDT"
            && symbol.margin_asset == "USDT",
        "Unexpected Binance USD-M contract for {BINANCE_BTCUSDT}",
    );
    anyhow::ensure!(
        symbol.status == BinanceTradingStatus::Trading,
        "Binance USD-M {BINANCE_BTCUSDT} is not trading",
    );

    let (tick_size, min_price, max_price) = price_filter(&symbol.filters)?;
    let (step_size, min_quantity, max_quantity) = lot_size_filter(&symbol.filters)?;
    let quote_currency = Currency::USDT();
    let min_notional = minimum_notional(&symbol.filters, quote_currency)?;

    let info = Params::new(
        [(
            "contract_type".to_owned(),
            serde_json::Value::from(symbol.contract_type.as_str()),
        )]
        .into(),
    );

    let instrument_id = AperiodicInstrument::BinanceBtcUsdt.instrument_id();
    let instrument = CryptoPerpetual::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::new(BINANCE_BTCUSDT))
        .base_currency(Currency::BTC())
        .quote_currency(quote_currency)
        .settlement_currency(quote_currency)
        .is_inverse(false)
        .price_precision(tick_size.precision)
        .size_precision(step_size.precision)
        .price_increment(tick_size)
        .size_increment(step_size)
        .lot_size(step_size)
        .min_quantity(min_quantity)
        .max_quantity(max_quantity)
        .min_price(min_price)
        .max_price(max_price)
        .min_notional(min_notional)
        .margin_init(Decimal::ONE)
        .margin_maint(Decimal::new(1, 1))
        .info(info)
        .ts_event(now)
        .ts_init(now)
        .build()?;

    Ok(InstrumentAny::CryptoPerpetual(instrument))
}

fn price_filter(filters: &[BinanceSymbolFilter]) -> anyhow::Result<(Price, Price, Price)> {
    let (tick, min, max) = filters
        .iter()
        .find_map(|filter| match filter {
            BinanceSymbolFilter::PriceFilter {
                tick_size,
                min_price,
                max_price,
            } => Some((tick_size, min_price, max_price)),
            _ => None,
        })
        .context("Missing Binance USD-M PRICE_FILTER for BTCUSDT")?;

    let tick = tick
        .parse::<Price>()
        .map_err(|e| anyhow::anyhow!("Invalid price_increment for BTCUSDT: {e}"))?;
    let (min, max) = min
        .parse::<Price>()
        .ok()
        .zip(max.parse::<Price>().ok())
        .filter(|(min, max)| min.is_positive() && min <= max)
        .context("Missing or invalid Binance USD-M price bounds for BTCUSDT")?;

    Ok((tick, min, max))
}

fn lot_size_filter(
    filters: &[BinanceSymbolFilter],
) -> anyhow::Result<(Quantity, Quantity, Quantity)> {
    let (step, min, max) = filters
        .iter()
        .find_map(|filter| match filter {
            BinanceSymbolFilter::LotSize {
                step_size,
                min_qty,
                max_qty,
            } => Some((step_size, min_qty, max_qty)),
            _ => None,
        })
        .context("Missing Binance USD-M LOT_SIZE for BTCUSDT")?;

    let step = step
        .parse::<Quantity>()
        .map_err(|e| anyhow::anyhow!("Invalid size_increment for BTCUSDT: {e}"))?;
    let (min, max) = min
        .parse::<Quantity>()
        .ok()
        .zip(max.parse::<Quantity>().ok())
        .filter(|(min, max)| min.is_positive() && min <= max)
        .context("Missing or invalid Binance USD-M quantity bounds for BTCUSDT")?;

    Ok((step, min, max))
}

fn minimum_notional(filters: &[BinanceSymbolFilter], currency: Currency) -> anyhow::Result<Money> {
    let raw = filters
        .iter()
        .find_map(|filter| match filter {
            BinanceSymbolFilter::MinNotional { notional } => Some(notional),
            _ => None,
        })
        .context("Missing or invalid Binance USD-M minimum notional for BTCUSDT")?;

    let invalid = || anyhow::anyhow!("Invalid Binance Futures minimum notional: {raw}");
    let amount = Decimal::from_str_exact(raw).map_err(|_| invalid())?;
    let money = Money::from_decimal(amount, currency).map_err(|_| invalid())?;
    anyhow::ensure!(
        money.is_positive() && money.as_decimal() == amount,
        invalid()
    );
    Ok(money)
}
