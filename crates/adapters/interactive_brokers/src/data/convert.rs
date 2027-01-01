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

//! Conversion utilities for Interactive Brokers data types.

use std::{str::FromStr, sync::Arc, time::Duration};

use anyhow::Context;
use futures_util::StreamExt;
use ibapi::{
    Client, Error,
    contracts::{Contract, SecurityType},
    market_data::{
        TradingHours,
        historical::{
            BarSize as HistoricalBarSize, BarTimestamp, Duration as IBDuration,
            HistoricalDataBuilder, HistoricalDataFrame, HistoricalTickRows,
            HistoricalTicksBetweenBuilder, TickBidAsk, TickLast, TicksBetweenError, ToDuration,
            WhatToShow as HistoricalWhatToShow,
        },
        realtime::WhatToShow as RealtimeWhatToShow,
    },
    subscriptions::{Subscription, SubscriptionItem},
};
use jiff::{
    RoundMode, SignedDuration, Timestamp, TimestampRound, Unit,
    civil::{Date, Weekday},
    tz::{Offset, TimeZone},
};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, CustomData, DataType},
    enums::{AssetClass, BarAggregation, PriceType},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity, fixed::FIXED_PRECISION},
};
use rust_decimal::{Decimal, RoundingStrategy};
use time::OffsetDateTime;

use crate::{common::enums::IbHistoricalWhatToShow, data_types::InteractiveBrokersVolatilityBar};

/// Converts the prices IB reports for an instrument into the instrument's prices.
///
/// IB reports a magnified contract's prices in a sub-unit of its currency (CBOT grains in cents,
/// LSE stocks in pence), so these are divided by the contract's price magnifier. IB also reports
/// an FX pair's prices in steps finer than the pair's price increment, its order tick, so these
/// are rounded to the increment: a bid down, an ask up, and any other price to the nearest, ties to
/// the even multiple. A quote then never locks or crosses unless IB's did, and an ask is never
/// below IB's ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IbPriceConverter {
    precision: u8,
    increment: Option<Price>,
    magnifier: i32,
}

impl IbPriceConverter {
    /// Creates a converter that applies the precision only, with no magnifier and no rounding to
    /// an increment.
    #[must_use]
    pub const fn new(precision: u8) -> Self {
        Self {
            precision,
            increment: None,
            magnifier: 1,
        }
    }

    /// Returns the converter with the contract's price magnifier, where a value below 1 means 1.
    #[must_use]
    pub const fn with_price_magnifier(mut self, magnifier: i32) -> Self {
        self.magnifier = if magnifier < 1 { 1 } else { magnifier };
        self
    }

    /// Creates the converter for `instrument` and its contract's `price_magnifier`, rounding to
    /// the price increment for FX pairs.
    #[must_use]
    pub fn for_instrument(instrument: &InstrumentAny, price_magnifier: i32) -> Self {
        let increment = match instrument {
            InstrumentAny::CurrencyPair(pair) if pair.asset_class() == AssetClass::FX => {
                Some(pair.price_increment())
            }
            _ => None,
        };

        Self {
            precision: instrument.price_precision(),
            increment,
            magnifier: 1,
        }
        .with_price_magnifier(price_magnifier)
    }

    /// Returns the price precision.
    #[must_use]
    pub const fn precision(&self) -> u8 {
        self.precision
    }

    /// Converts a price reported by IB into the instrument's price, rounding to the nearest
    /// multiple of the price increment, ties to the even multiple.
    ///
    /// Use this for a trade, midpoint, last, or index price. A quote's bid and ask use
    /// [`Self::bid_price`] and [`Self::ask_price`].
    ///
    /// # Errors
    ///
    /// Returns an error if the price is not finite or cannot be represented at the converter's
    /// precision.
    pub fn price(&self, ib_price: f64) -> anyhow::Result<Price> {
        self.convert(ib_price, RoundingStrategy::MidpointNearestEven)
    }

    /// Converts a bid price reported by IB, rounding down to a multiple of the price increment.
    ///
    /// A published bid is never above IB's bid.
    ///
    /// # Errors
    ///
    /// Returns an error if the price is not finite or cannot be represented at the converter's
    /// precision.
    pub fn bid_price(&self, ib_price: f64) -> anyhow::Result<Price> {
        self.convert(ib_price, RoundingStrategy::ToNegativeInfinity)
    }

    /// Converts an ask price reported by IB, rounding up to a multiple of the price increment.
    ///
    /// A published ask is never below IB's ask, so a limit order priced at it can fill, and the
    /// published bid stays below the published ask whenever IB's does.
    ///
    /// # Errors
    ///
    /// Returns an error if the price is not finite or cannot be represented at the converter's
    /// precision.
    pub fn ask_price(&self, ib_price: f64) -> anyhow::Result<Price> {
        self.convert(ib_price, RoundingStrategy::ToPositiveInfinity)
    }

    /// Converts a price of a bar of `price_type`: a bid bar rounds down, an ask bar rounds up,
    /// and any other bar to the nearest multiple of the price increment.
    ///
    /// # Errors
    ///
    /// Returns an error if the price is not finite or cannot be represented at the converter's
    /// precision.
    pub fn bar_price(&self, price_type: PriceType, ib_price: f64) -> anyhow::Result<Price> {
        match price_type {
            PriceType::Bid => self.bid_price(ib_price),
            PriceType::Ask => self.ask_price(ib_price),
            _ => self.price(ib_price),
        }
    }

    /// Converts `ib_price` once, in `Decimal`, so that a midpoint is rounded a single time.
    ///
    /// With no increment and no magnifier the price is built as is. Otherwise the shortest
    /// round-trip decimal form of the `f64` is divided by the magnifier and rounded to the
    /// increment with `strategy`, or to the precision when there is no increment.
    fn convert(&self, ib_price: f64, strategy: RoundingStrategy) -> anyhow::Result<Price> {
        if self.increment.is_none() && self.magnifier == 1 {
            return Price::new_checked(ib_price, self.precision)
                .map_err(|e| anyhow::anyhow!("invalid price={ib_price}: {e}"));
        }

        if !ib_price.is_finite() {
            anyhow::bail!("invalid price={ib_price}: not finite");
        }

        let overflow = || anyhow::anyhow!("invalid price={ib_price}: out of range");
        let value = Decimal::from_str(&ib_price.to_string())
            .map_err(|e| anyhow::anyhow!("invalid price={ib_price}: {e}"))?
            .checked_div(Decimal::from(self.magnifier))
            .ok_or_else(overflow)?;

        let value = match self.increment {
            Some(increment) if increment.raw() > 0 => {
                let step = increment.as_decimal();
                value
                    .checked_div(step)
                    .ok_or_else(overflow)?
                    .round_dp_with_strategy(0, strategy)
                    .checked_mul(step)
                    .ok_or_else(overflow)?
            }
            _ => value,
        };

        Price::from_decimal_dp(value, self.precision)
            .map_err(|e| anyhow::anyhow!("invalid price={ib_price}: {e}"))
    }
}

/// Convert Nautilus `BarType` to IB `HistoricalBarSize`.
///
/// # Errors
///
/// Returns an error if IB does not support the bar's price type or aggregation and step.
pub fn bar_type_to_ib_bar_size(bar_type: &BarType) -> anyhow::Result<HistoricalBarSize> {
    ensure_supported_bar_price_type(bar_type)?;

    let spec = bar_type.spec();
    let aggregation = spec.aggregation;
    let step = spec.step.get();

    let bar_size = match (aggregation, step) {
        // Seconds
        (BarAggregation::Second, 1) => HistoricalBarSize::Sec,
        (BarAggregation::Second, 5) => HistoricalBarSize::Sec5,
        (BarAggregation::Second, 10) => HistoricalBarSize::Sec10,
        (BarAggregation::Second, 15) => HistoricalBarSize::Sec15,
        (BarAggregation::Second, 30) => HistoricalBarSize::Sec30,
        // Minutes
        (BarAggregation::Minute, 1) => HistoricalBarSize::Min,
        (BarAggregation::Minute, 2) => HistoricalBarSize::Min2,
        (BarAggregation::Minute, 3) => HistoricalBarSize::Min3,
        (BarAggregation::Minute, 4) => HistoricalBarSize::Min4,
        (BarAggregation::Minute, 5) => HistoricalBarSize::Min5,
        (BarAggregation::Minute, 10) => HistoricalBarSize::Min10,
        (BarAggregation::Minute, 15) => HistoricalBarSize::Min15,
        (BarAggregation::Minute, 20) => HistoricalBarSize::Min20,
        (BarAggregation::Minute, 30) => HistoricalBarSize::Min30,
        // Hours
        (BarAggregation::Hour, 1) => HistoricalBarSize::Hour,
        (BarAggregation::Hour, 2) => HistoricalBarSize::Hour2,
        (BarAggregation::Hour, 3) => HistoricalBarSize::Hour3,
        (BarAggregation::Hour, 4) => HistoricalBarSize::Hour4,
        (BarAggregation::Hour, 8) => HistoricalBarSize::Hour8,
        // Days
        (BarAggregation::Day, 1) => HistoricalBarSize::Day,
        // Weeks
        (BarAggregation::Week, 1) => HistoricalBarSize::Week,
        // Months
        (BarAggregation::Month, 1) => HistoricalBarSize::Month,
        _ => {
            anyhow::bail!("Unsupported bar aggregation/step combination: {aggregation:?}/{step}",);
        }
    };

    Ok(bar_size)
}

pub(crate) fn ensure_supported_bar_price_type(bar_type: &BarType) -> anyhow::Result<()> {
    let price_type = bar_type.spec().price_type;
    anyhow::ensure!(
        ib_serves_historical_price_type(price_type),
        "Interactive Brokers does not provide {price_type} bars: {bar_type}",
    );
    Ok(())
}

/// Convert Nautilus `PriceType` to IB `WhatToShow`.
#[must_use]
pub fn price_type_to_ib_what_to_show(price_type: PriceType) -> HistoricalWhatToShow {
    match price_type {
        PriceType::Last => HistoricalWhatToShow::Trades,
        PriceType::Bid => HistoricalWhatToShow::Bid,
        PriceType::Ask => HistoricalWhatToShow::Ask,
        PriceType::Mid => HistoricalWhatToShow::MidPoint,
        _ => HistoricalWhatToShow::Trades, // Default to trades
    }
}

/// Returns whether IB serves historical bars of `price_type` itself, rather than the trade prices
/// [`price_type_to_ib_what_to_show`] falls back to for any other price type, such as mark prices.
#[must_use]
pub(crate) fn ib_serves_historical_price_type(price_type: PriceType) -> bool {
    matches!(
        price_type,
        PriceType::Last | PriceType::Bid | PriceType::Ask | PriceType::Mid
    )
}

/// Convert Nautilus `PriceType` to IB `WhatToShow` for historical bars of `security_type`, or
/// `None` when IB serves no trade prices for it (see [`HistoricalWhatToShow::trades_for`]).
#[must_use]
pub fn price_type_to_ib_what_to_show_for_security(
    price_type: PriceType,
    security_type: &SecurityType,
) -> Option<HistoricalWhatToShow> {
    match price_type_to_ib_what_to_show(price_type) {
        HistoricalWhatToShow::Trades => HistoricalWhatToShow::trades_for(security_type),
        what_to_show => Some(what_to_show),
    }
}

pub(crate) fn bar_request_what_to_show(
    bar_type: BarType,
    security_type: &SecurityType,
    selector: Option<IbHistoricalWhatToShow>,
) -> anyhow::Result<HistoricalWhatToShow> {
    let price_type = bar_type.spec().price_type;

    if let Some(selector) = selector {
        let required_price_type = match selector {
            IbHistoricalWhatToShow::Bid => PriceType::Bid,
            IbHistoricalWhatToShow::Ask => PriceType::Ask,
            IbHistoricalWhatToShow::Midpoint => PriceType::Mid,
            IbHistoricalWhatToShow::Trades
            | IbHistoricalWhatToShow::HistoricalVolatility
            | IbHistoricalWhatToShow::OptionImpliedVolatility => PriceType::Last,
            IbHistoricalWhatToShow::BidAsk | IbHistoricalWhatToShow::Schedule => {
                anyhow::bail!("{selector} does not return a single OHLC series")
            }
            IbHistoricalWhatToShow::AdjustedLast => {
                anyhow::bail!("{selector} requires an IB request without an explicit end time")
            }
            IbHistoricalWhatToShow::FeeRate => {
                anyhow::bail!("{selector} is unsupported for historical bars")
            }
        };
        anyhow::ensure!(
            price_type == required_price_type && !bar_type.is_internally_aggregated(),
            "{selector} requires an EXTERNAL {required_price_type} bar type: {bar_type}",
        );

        if selector != IbHistoricalWhatToShow::Trades {
            return Ok(selector.ibapi_what_to_show());
        }
    }

    price_type_to_ib_what_to_show_for_security(price_type, security_type).with_context(|| {
        format!("Interactive Brokers serves no trade prices for {security_type:?} instruments: {bar_type}")
    })
}

/// Convert Nautilus `PriceType` to IB `WhatToShow` for keepUpToDate bar streams of
/// `security_type`, or `None` when IB serves no trade prices for it (see
/// [`HistoricalWhatToShow::trades_for_updates`]).
#[must_use]
pub fn price_type_to_ib_streamed_what_to_show_for_security(
    price_type: PriceType,
    security_type: &SecurityType,
) -> Option<HistoricalWhatToShow> {
    match price_type_to_ib_what_to_show(price_type) {
        HistoricalWhatToShow::Trades => HistoricalWhatToShow::trades_for_updates(security_type),
        what_to_show => Some(what_to_show),
    }
}

/// Whether IB serves historical trade ticks for `security_type`: wherever it serves trade
/// prices (see [`HistoricalWhatToShow::trades_for`]) except crypto, whose `TRADES` ticks it
/// refuses with error 10299.
#[must_use]
pub fn ib_serves_historical_trade_ticks(security_type: &SecurityType) -> bool {
    HistoricalWhatToShow::trades_for(security_type).is_some()
        && !matches!(security_type, SecurityType::Crypto)
}

/// Convert Nautilus `PriceType` to IB `WhatToShow` for real-time (5-second) bars.
///
/// Unmapped price types default to [`RealtimeWhatToShow::Trades`].
#[must_use]
pub fn price_type_to_ib_realtime_what_to_show(price_type: PriceType) -> RealtimeWhatToShow {
    match price_type {
        PriceType::Last => RealtimeWhatToShow::Trades,
        PriceType::Bid => RealtimeWhatToShow::Bid,
        PriceType::Ask => RealtimeWhatToShow::Ask,
        PriceType::Mid => RealtimeWhatToShow::MidPoint,
        _ => RealtimeWhatToShow::Trades, // Default to trades
    }
}

/// Convert Nautilus `PriceType` to IB `WhatToShow` for real-time (5-second) bars of
/// `security_type`, or `None` when IB serves no trade prices for it (see
/// [`RealtimeWhatToShow::trades_for`]).
#[must_use]
pub fn price_type_to_ib_realtime_what_to_show_for_security(
    price_type: PriceType,
    security_type: &SecurityType,
) -> Option<RealtimeWhatToShow> {
    match price_type_to_ib_realtime_what_to_show(price_type) {
        RealtimeWhatToShow::Trades => RealtimeWhatToShow::trades_for(security_type),
        what_to_show => Some(what_to_show),
    }
}

/// Corrects bar prices that are inconsistent with each other, using the close price.
fn validate_bar_prices(open: &mut f64, high: &mut f64, low: &mut f64, close: &f64) {
    if *high < *low || *high < *open || *high < *close || *low > *open || *low > *close {
        log::warn!(
            "Invalid bar prices detected: O:{open}, H:{high}, L:{low}, C:{close}. Correcting using close price"
        );
        *open = *close;
        *high = *close;
        *low = *close;
    }
}

/// Convert IB Bar to Nautilus Bar.
///
/// `ts_event` and `ts_init` are set to the bar close ([`bar_close_from_open`]).
///
/// # Errors
///
/// Returns an error if conversion fails.
pub fn ib_bar_to_nautilus_bar(
    ib_bar: &ibapi::market_data::historical::Bar,
    bar_type: BarType,
    prices: IbPriceConverter,
    size_precision: u8,
) -> anyhow::Result<Bar> {
    let ts_event = bar_close_from_open(
        ib_bar_timestamp_to_unix_nanos(&ib_bar.date),
        &bar_type.spec(),
    );
    let ts_init = ts_event;

    let mut open = ib_bar.open;
    let mut high = ib_bar.high;
    let mut low = ib_bar.low;
    let close = ib_bar.close;
    validate_bar_prices(&mut open, &mut high, &mut low, &close);

    let price_type = bar_type.spec().price_type;
    let open_price = prices.bar_price(price_type, open)?;
    let high_price = prices.bar_price(price_type, high)?;
    let low_price = prices.bar_price(price_type, low)?;
    let close_price = prices.bar_price(price_type, close)?;

    // IB sends no volume for MIDPOINT, BID and ASK bars
    let volume = match ib_bar.volume {
        Some(volume) => Quantity::new_checked(volume, size_precision)
            .map_err(|e| anyhow::anyhow!("invalid bar volume={volume}: {e}"))?,
        None => Quantity::zero(size_precision),
    };
    Ok(Bar::new(
        bar_type,
        open_price,
        high_price,
        low_price,
        close_price,
        volume,
        ts_event,
        ts_init,
    ))
}

pub(crate) fn historical_bar_to_nautilus_bar(
    ib_bar: &ibapi::market_data::historical::Bar,
    bar_type: BarType,
    prices: IbPriceConverter,
    size_precision: u8,
    what_to_show: HistoricalWhatToShow,
) -> anyhow::Result<Bar> {
    if is_volatility_what_to_show(what_to_show) {
        let rate_bar = ibapi::market_data::historical::Bar {
            volume: None,
            ..*ib_bar
        };
        ib_bar_to_nautilus_bar(
            &rate_bar,
            bar_type,
            IbPriceConverter::new(FIXED_PRECISION),
            size_precision,
        )
    } else {
        ib_bar_to_nautilus_bar(ib_bar, bar_type, prices, size_precision)
    }
}

/// Returns whether IB serves volatility ratios rather than prices for `what_to_show`.
pub(crate) fn is_volatility_what_to_show(what_to_show: HistoricalWhatToShow) -> bool {
    matches!(
        what_to_show,
        HistoricalWhatToShow::HistoricalVolatility | HistoricalWhatToShow::OptionImpliedVolatility
    )
}

/// Converts bars of volatility ratios, as [`historical_bar_to_nautilus_bar`] returns them for
/// `what_to_show`, into custom data of `data_type` that no consumer of ordinary bars receives.
pub(crate) fn volatility_bars(
    bars: &[Bar],
    what_to_show: HistoricalWhatToShow,
    data_type: &DataType,
) -> Vec<CustomData> {
    bars.iter()
        .map(|bar| {
            let volatility_bar = Arc::new(InteractiveBrokersVolatilityBar {
                bar_type: bar.bar_type,
                what_to_show: what_to_show.to_string(),
                open: bar.open.as_f64(),
                high: bar.high.as_f64(),
                low: bar.low.as_f64(),
                close: bar.close.as_f64(),
                ts_event: bar.ts_event,
                ts_init: bar.ts_init,
            });
            CustomData::new(volatility_bar, data_type.clone())
        })
        .collect()
}

/// Compute a bar's close timestamp from its open timestamp and [`BarSpecification`].
///
/// An intraday bar closes at the next multiple of its size counted from the Unix epoch. IB
/// stamps the partial bar after a session open with the open time and ends it on that UTC
/// grid for every intraday size, whatever the exchange time zone: live on paper TWS, the
/// first bars after the 14:30 UTC opens of AAPL RTH and ZC, the 22:15 UTC EUR/USD reopen,
/// and the 03:45 UTC NSE open (UTC+5:30) were followed by bars stamped at the next UTC
/// multiple for 30-minute to 8-hour sizes. Every IB intraday size divides a day.
///
/// Daily bars close one nanosecond before the next day. Weekly/monthly bars are returned
/// unchanged (IB stamps these at the period end).
#[must_use]
pub fn bar_close_from_open(open: UnixNanos, spec: &BarSpecification) -> UnixNanos {
    let is_day = match spec.aggregation {
        BarAggregation::Second | BarAggregation::Minute | BarAggregation::Hour => false,
        BarAggregation::Day => true,
        _ => return open,
    };

    let Ok(duration) = DurationNanos::try_from(spec.timedelta()) else {
        return open;
    };

    if is_day {
        return open
            .saturating_add(duration)
            .saturating_sub(DurationNanos::new(1));
    }

    let step = duration.as_u64();
    if step == 0 {
        return open;
    }

    UnixNanos::from(
        (open.as_u64() / step)
            .saturating_add(1)
            .saturating_mul(step),
    )
}

/// Convert IB historical bar timestamp to `UnixNanos`.
#[must_use]
pub fn ib_bar_timestamp_to_unix_nanos(dt: &BarTimestamp) -> UnixNanos {
    match dt {
        BarTimestamp::Date(date) => ib_timestamp_to_unix_nanos(&date.midnight().assume_utc()),
        BarTimestamp::DateTime(dt) => ib_timestamp_to_unix_nanos(dt),
    }
}

/// Convert IB timestamp (`OffsetDateTime`) to `UnixNanos`.
#[must_use]
pub fn ib_timestamp_to_unix_nanos(dt: &OffsetDateTime) -> UnixNanos {
    let timestamp = dt.unix_timestamp_nanos();
    UnixNanos::from(timestamp as u64)
}

/// Converts an IB historical timestamp into the Nautilus timestamp range.
pub(crate) fn historical_timestamp_to_unix_nanos(
    timestamp: BarTimestamp,
) -> anyhow::Result<UnixNanos> {
    let dt = match timestamp {
        BarTimestamp::Date(date) => date.midnight().assume_utc(),
        BarTimestamp::DateTime(dt) => {
            anyhow::ensure!(
                dt != OffsetDateTime::UNIX_EPOCH,
                "Missing or invalid IB historical timestamp"
            );
            dt
        }
    };
    u64::try_from(dt.unix_timestamp_nanos())
        .map(UnixNanos::from)
        .map_err(|_| anyhow::anyhow!("IB historical timestamp {dt} is out of range"))
}

pub(crate) fn historical_tick_timestamp(
    timestamp: OffsetDateTime,
    previous: &mut Option<UnixNanos>,
) -> anyhow::Result<UnixNanos> {
    let current = historical_timestamp_to_unix_nanos(timestamp.into())?;
    anyhow::ensure!(
        previous.is_none_or(|previous| previous <= current),
        "IB historical ticks are out of timestamp order"
    );
    *previous = Some(current);
    Ok(current)
}

/// Convert `Timestamp` to `OffsetDateTime`.
pub fn jiff_to_ib_datetime(dt: &Timestamp) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(dt.as_nanosecond())
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
}

/// Builds a request that pages backward through the ticks in `[start, end]`, keeping the latest
/// `limit` of them when given, or through the latest `limit` ticks at or before `end` without a
/// start. Without a start or a limit, paging goes back to the earliest tick IB serves.
///
/// The pager excludes its upper bound. Moving it one nanosecond past the requested end keeps
/// the tick at an exact second.
pub(crate) fn page_historical_ticks<'a>(
    client: &'a Client,
    contract: &'a Contract,
    start: Option<Timestamp>,
    end: Timestamp,
    limit: Option<usize>,
) -> HistoricalTicksBetweenBuilder<'a, Client> {
    let end = start.map_or(end, |start| end.max(start));
    let end = end
        .checked_add(SignedDuration::from_nanos(1))
        .unwrap_or(Timestamp::MAX);
    let end = jiff_to_ib_datetime(&end);

    match start {
        Some(start) => {
            let paged = client
                .historical_ticks(contract)
                .between(jiff_to_ib_datetime(&start), end);

            match limit {
                Some(limit) => paged.limit(limit),
                None => paged,
            }
        }
        None => client
            .historical_ticks(contract)
            .latest(limit.unwrap_or(usize::MAX), end),
    }
}

pub(crate) fn retain_interrupted_bid_ask_ticks(
    error: &mut TicksBetweenError<TickBidAsk>,
    start: Option<Timestamp>,
    end: Timestamp,
    limit: Option<usize>,
) -> Option<&mut Vec<TickBidAsk>> {
    retain_tick_error(
        error,
        start,
        end,
        limit,
        |tick| tick.time,
        |rows| match rows {
            HistoricalTickRows::BidAsk(ticks) => Some(ticks),
            _ => None,
        },
    )
}

pub(crate) fn retain_interrupted_trade_ticks(
    error: &mut TicksBetweenError<TickLast>,
    start: Option<Timestamp>,
    end: Timestamp,
    limit: Option<usize>,
) -> Option<&mut Vec<TickLast>> {
    retain_tick_error(
        error,
        start,
        end,
        limit,
        |tick| tick.time,
        |rows| match rows {
            HistoricalTickRows::Trades(ticks) => Some(ticks),
            _ => None,
        },
    )
}

fn retain_tick_error<T>(
    result: &mut TicksBetweenError<T>,
    start: Option<Timestamp>,
    end: Timestamp,
    limit: Option<usize>,
    timestamp: impl Fn(&T) -> OffsetDateTime,
    rows: impl FnOnce(&mut HistoricalTickRows) -> Option<&mut Vec<T>>,
) -> Option<&mut Vec<T>> {
    let mut interrupted = match &mut result.error {
        Error::TicksInterrupted(partial) => rows(&mut partial.ticks),
        _ => None,
    };

    if let Some(ticks) = interrupted.as_mut() {
        let start = start.as_ref().map(jiff_to_ib_datetime);
        let end = jiff_to_ib_datetime(&end);
        ticks.retain(|tick| {
            let time = timestamp(tick);
            start.is_none_or(|start| time >= start)
                && time <= end
                && result.from.is_none_or(|from| time < from)
        });
    }

    if let Some(limit) = limit {
        result
            .ticks
            .drain(..result.ticks.len().saturating_sub(limit));
        if let Some(ticks) = interrupted.as_mut() {
            let remaining = limit - result.ticks.len();
            ticks.drain(..ticks.len().saturating_sub(remaining));
        }
    }
    interrupted
}

/// Retain historical ticks within the inclusive requested range.
pub(crate) fn retain_historical_ticks_in_range<T>(
    ticks: &mut Vec<T>,
    start_nanos: Option<UnixNanos>,
    end_nanos: Option<UnixNanos>,
    ts_event: impl Fn(&T) -> UnixNanos,
) {
    ticks.retain(|tick| historical_tick_in_range(ts_event(tick), start_nanos, end_nanos));
}

/// Returns whether a historical tick is inside the inclusive requested range.
pub(crate) fn historical_tick_in_range(
    ts_event: UnixNanos,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> bool {
    start.is_none_or(|start| ts_event >= start) && end.is_none_or(|end| ts_event <= end)
}

/// The time range of an IB historical bars request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BarRequestRange {
    /// The bars closing in `[start, end]`, or from `start` on when the end is `None`.
    Between(Timestamp, Option<Timestamp>),
    /// The bars over a duration ending at an end time, or at the current time when `None`.
    Ending(Option<Timestamp>, IBDuration),
}

impl BarRequestRange {
    pub(crate) fn validate_duration(self, spec: &BarSpecification) -> anyhow::Result<()> {
        if let (Self::Ending(_, duration), Some(max_span)) = (self, max_request_span(spec)) {
            let duration = duration.to_string();
            if let Some((count, unit)) = duration.split_once(' ')
                && let Ok(count) = count.parse::<i64>()
                && (count > max_span.as_secs()
                    || count > 0 && matches!(unit, "D" | "W" | "M" | "Y"))
            {
                let max_seconds = max_span.as_secs();
                anyhow::bail!(
                    "One-second historical bars support a duration of at most {max_seconds} S. \
                     For continuous futures, a start/end range must start within {max_seconds} S of the current time. \
                     For longer requests on other contracts, use a start/end range"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn requests(self, spec: &BarSpecification, continuous: bool) -> Vec<BarRequest> {
        match self {
            Self::Between(start, end) => {
                let (from, to) = between_bounds(start, end, spec);
                if continuous {
                    (from < to)
                        .then_some(BarRequest::Continuous(from, to))
                        .into_iter()
                        .collect()
                } else {
                    between_requests(from, to, max_request_span(spec))
                }
            }
            Self::Ending(end, duration) => vec![BarRequest::Ending(end, duration)],
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_bars<'a>(
        self,
        client: &Client,
        mut request: impl FnMut() -> HistoricalDataBuilder<'a, Client>,
        bar_type: BarType,
        prices: IbPriceConverter,
        size_precision: u8,
        what_to_show: HistoricalWhatToShow,
        requested_at: UnixNanos,
        trading_hours: TradingHours,
        security_type: Option<&SecurityType>,
        us_listing: bool,
        continuous: bool,
        timeout: Duration,
    ) -> anyhow::Result<Vec<Bar>> {
        self.validate_duration(&bar_type.spec())?;
        let requests = self.requests(&bar_type.spec(), continuous);
        let mut bars = Vec::new();
        let mut no_data = None;
        let mut has_reply = false;

        for (index, page) in requests.iter().enumerate() {
            if index > 0 {
                tokio::time::sleep(BAR_PAGE_INTERVAL).await;
            }
            let download = page.download(client, &mut request, timeout).await;
            match download.end {
                Ok(_) => has_reply = true,
                Err(Error::Notice(notice)) if requests.len() > 1 && is_empty_bar_page(&notice) => {
                    no_data.get_or_insert(notice);
                    continue;
                }
                Err(e) => return Err(e.into()),
            }

            for raw in &download.bars {
                if page.keeps(raw)? {
                    let bar = historical_bar_to_nautilus_bar(
                        raw,
                        bar_type,
                        prices,
                        size_precision,
                        what_to_show,
                    )?;

                    if self.contains_bar(
                        &bar,
                        requested_at,
                        trading_hours,
                        security_type,
                        us_listing,
                    ) {
                        bars.push(bar);
                    }
                }
            }
        }

        if !has_reply && let Some(notice) = no_data {
            return Err(Error::Notice(notice).into());
        }
        Ok(bars)
    }

    /// Keeps a weekly or monthly bar only once its UTC period is complete at the request time and
    /// the window end, as IB builds the bar of a period from the part before them. The period is
    /// complete when it has ended, or, outside crypto, when only Saturdays and Sundays remain. A
    /// window end includes its last second. The request time counts from an hour earlier, as US
    /// extended hours run to 01:00 UTC in winter. A window end of a US stock request with extended
    /// hours completes a day only from 20:00 New York time, where that day's session ends. IB dates
    /// those bars by session, so their timestamps still use the requested bounds.
    pub(crate) fn contains_bar(
        self,
        bar: &Bar,
        requested_at: UnixNanos,
        trading_hours: TradingHours,
        security_type: Option<&SecurityType>,
        us_listing: bool,
    ) -> bool {
        if !self.contains(bar.ts_event, requested_at) {
            return false;
        }
        let aggregation = bar.bar_type.spec().aggregation;
        if !matches!(aggregation, BarAggregation::Week | BarAggregation::Month) {
            return true;
        }

        let requested_at = Timestamp::from(requested_at);
        let requested_at = requested_at
            .checked_sub(SignedDuration::from_hours(1))
            .unwrap_or(requested_at);
        let requested_date = Offset::UTC.to_datetime(requested_at).date();
        // The first day whose data the request may lack
        let data_end = match self {
            Self::Between(_, Some(end)) | Self::Ending(Some(end), _) => {
                let end = end.checked_add(SignedDuration::from_secs(1)).unwrap_or(end);
                let end_date = if trading_hours == TradingHours::Extended
                    && security_type == Some(&SecurityType::Stock)
                    && us_listing
                {
                    let new_york = TimeZone::get("America/New_York")
                        .expect("the bundled time zone database has New York");
                    // Four hours ahead, the New York clock reaches midnight at 20:00
                    end.to_zoned(new_york)
                        .datetime()
                        .saturating_add(SignedDuration::from_hours(4))
                        .date()
                } else {
                    Offset::UTC.to_datetime(end).date()
                };
                requested_date.min(end_date)
            }
            Self::Between(_, None) | Self::Ending(None, _) => requested_date,
        };
        let date = Offset::UTC
            .to_datetime(Timestamp::from(bar.ts_event))
            .date();
        let in_bar_period = |day: Date| {
            if aggregation == BarAggregation::Week {
                let bar_week = date.iso_week_date();
                let week = day.iso_week_date();
                (week.year(), week.week()) <= (bar_week.year(), bar_week.week())
            } else {
                day.first_of_month() <= date.first_of_month()
            }
        };
        let trades_weekends = security_type == Some(&SecurityType::Crypto);
        let mut remaining = data_end;

        while in_bar_period(remaining) {
            if trades_weekends
                || !matches!(remaining.weekday(), Weekday::Saturday | Weekday::Sunday)
            {
                return false;
            }
            let Ok(next) = remaining.tomorrow() else {
                break;
            };
            remaining = next;
        }
        true
    }

    /// Returns whether this range, requested at `requested_at`, keeps a bar closing at
    /// `ts_event`.
    ///
    /// IB also returns the bar still open at the request time, so a bar closing after
    /// `requested_at` is dropped. A duration range keeps every other bar IB returns.
    #[must_use]
    pub(crate) fn contains(self, ts_event: UnixNanos, requested_at: UnixNanos) -> bool {
        if ts_event > requested_at {
            return false;
        }

        match self {
            Self::Between(start, end) => {
                let ts_event = Timestamp::from(ts_event);
                ts_event >= start && end.is_none_or(|end| ts_event <= end)
            }
            Self::Ending(..) => true,
        }
    }
}

/// One IB historical bars request of a [`BarRequestRange`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BarRequest {
    /// The bars IB stamps in `[from, to)`, fetched as [`HistoricalDataBuilder::between`] fetches
    /// them, while preserving the bounds IB returns.
    Between(Timestamp, Timestamp),
    Continuous(Timestamp, Timestamp),
    /// The bars over a duration ending at an end time, or at the current time when `None`.
    Ending(Option<Timestamp>, IBDuration),
}

impl BarRequest {
    pub(crate) async fn download<'a>(
        self,
        client: &Client,
        mut request: impl FnMut() -> HistoricalDataBuilder<'a, Client>,
        timeout: Duration,
    ) -> BarPage {
        let mut deadline = None;
        let mut reconnect_deadline = None;

        loop {
            let (sent_tx, mut sent_rx) = tokio::sync::oneshot::channel();
            let mut sent = Some(sent_tx);
            let request = request().on_sent(move |_| {
                if let Some(sent) = sent.take() {
                    let _ = sent.send(tokio::time::Instant::now());
                }
            });
            let opened = match deadline {
                Some(expires) => tokio::time::timeout_at(expires, self.subscribe(request))
                    .await
                    .unwrap_or(Err(Error::Timeout)),
                None => self.subscribe(request).await,
            };

            if let Ok(sent_at) = sent_rx.try_recv() {
                deadline.get_or_insert(sent_at + timeout);
            }
            let expires = deadline.unwrap_or_else(|| {
                *reconnect_deadline.get_or_insert_with(|| tokio::time::Instant::now() + timeout)
            });
            let (bars, end) = match opened {
                Ok(subscription) => read_bar_page(subscription, expires).await,
                Err(e) => (None, Err(e)),
            };

            // Once a page has started, return its rows with any failure. Resend only when the
            // transport drops before the first frame.
            if bars.is_some() || !end.as_ref().is_err_and(|e| e.is_connection_lost()) {
                return BarPage {
                    bars: bars.unwrap_or_default(),
                    end,
                };
            }

            match tokio::time::timeout_at(expires, client.wait_connected()).await {
                Ok(Ok(())) if tokio::time::Instant::now() < expires => {}
                Ok(Err(e)) => {
                    return BarPage {
                        bars: Vec::new(),
                        end: Err(e),
                    };
                }
                _ => {
                    return BarPage {
                        bars: Vec::new(),
                        end: Err(Error::Timeout),
                    };
                }
            }
        }
    }

    async fn subscribe(
        self,
        request: HistoricalDataBuilder<'_, Client>,
    ) -> Result<Subscription<HistoricalDataFrame>, Error> {
        match self {
            Self::Between(from, to) => {
                request
                    .duration(covering_duration(to.duration_since(from)))
                    .ending(jiff_to_ib_datetime(&to))
                    .subscribe()
                    .await
            }
            Self::Continuous(from, to) => {
                request
                    .between(jiff_to_ib_datetime(&from), jiff_to_ib_datetime(&to))
                    .subscribe()
                    .await
            }
            Self::Ending(Some(end), duration) => {
                request
                    .duration(duration)
                    .ending(jiff_to_ib_datetime(&end))
                    .subscribe()
                    .await
            }
            Self::Ending(None, duration) => request.duration(duration).subscribe().await,
        }
    }

    /// Returns whether this request keeps `bar`: a `between` request keeps the bars IB stamps in
    /// `[from, to)`, and a duration request every bar. A missing or invalid timestamp fails the
    /// row before either request filters it.
    pub(crate) fn keeps(self, bar: &ibapi::market_data::historical::Bar) -> anyhow::Result<bool> {
        let stamp = Timestamp::from(historical_timestamp_to_unix_nanos(bar.date)?);
        Ok(match self {
            Self::Between(from, to) | Self::Continuous(from, to) => from <= stamp && stamp < to,
            Self::Ending(..) => true,
        })
    }
}

pub(crate) const BAR_PAGE_INTERVAL: Duration = Duration::from_millis(500);

type BarBounds = (OffsetDateTime, OffsetDateTime);

pub(crate) struct BarPage {
    pub(crate) bars: Vec<ibapi::market_data::historical::Bar>,
    pub(crate) end: Result<BarBounds, Error>,
}

pub(crate) fn is_empty_bar_page(notice: &ibapi::notices::Notice) -> bool {
    let message = notice
        .message
        .strip_prefix("Historical Market Data Service error message:")
        .unwrap_or(&notice.message)
        .trim();
    notice.code == 162 && message.split(':').next() == Some("HMDS query returned no data")
}

async fn read_bar_page(
    mut subscription: Subscription<HistoricalDataFrame>,
    deadline: tokio::time::Instant,
) -> (
    Option<Vec<ibapi::market_data::historical::Bar>>,
    Result<BarBounds, Error>,
) {
    let mut bars = None;
    let end = loop {
        if tokio::time::Instant::now() >= deadline {
            break Err(Error::Timeout);
        }

        match tokio::time::timeout_at(deadline, subscription.next()).await {
            Ok(Some(Ok(SubscriptionItem::Data(HistoricalDataFrame::Bars(rows)))))
                if bars.is_none() =>
            {
                bars = Some(rows);
            }
            Ok(Some(Ok(SubscriptionItem::Data(HistoricalDataFrame::End { start, end }))))
                if bars.is_some() =>
            {
                break Ok((start, end));
            }
            Ok(Some(Ok(SubscriptionItem::Notice(_)))) => {}
            Ok(Some(Ok(SubscriptionItem::Gap(gap)))) => break Err(Error::Gap(gap)),
            Ok(Some(Ok(_))) => {
                break Err(Error::UnexpectedResponse(
                    "Invalid historical bar page".into(),
                ));
            }
            Ok(Some(Err(e))) => break Err(e),
            Ok(None) => break Err(Error::UnexpectedEndOfStream),
            Err(_) => break Err(Error::Timeout),
        }
    };
    (bars, end)
}

/// Returns the IB duration covering a wall-clock `span` that ends at a request's end, as ibapi
/// computes it for `between`: whole seconds up to a day, then whole sessions plus one for a range
/// that starts partway through a session, then calendar years.
///
/// IB counts seconds in trading time and sessions back from the session holding the end, and
/// trading time never exceeds wall-clock time, so the duration fetches at least the span.
fn covering_duration(span: SignedDuration) -> IBDuration {
    const SECONDS_PER_DAY: u64 = 86_400;
    const MAX_DAYS: u64 = 365;

    let to_i32 = |value: u64| i32::try_from(value).unwrap_or(i32::MAX);
    let seconds = span.as_secs().unsigned_abs() + u64::from(span.subsec_nanos() != 0);

    if seconds <= SECONDS_PER_DAY {
        return IBDuration::seconds(to_i32(seconds));
    }

    let days = seconds.div_ceil(SECONDS_PER_DAY) + 1;
    if days <= MAX_DAYS {
        return IBDuration::days(to_i32(days));
    }

    IBDuration::years(to_i32(seconds.div_ceil(MAX_DAYS * SECONDS_PER_DAY)))
}

/// The longest span IB serves in one request for one-second bars.
const MAX_ONE_SECOND_BARS_SPAN: SignedDuration = SignedDuration::from_secs(2000);

/// Returns the longest span IB serves in one request for bars of `spec`, or `None` when the
/// adapter applies no cap.
fn max_request_span(spec: &BarSpecification) -> Option<SignedDuration> {
    (spec.aggregation == BarAggregation::Second && spec.step.get() == 1)
        .then_some(MAX_ONE_SECOND_BARS_SPAN)
}

/// The shortest span of a request: the shortest duration in IB's step-size table, for bars from one
/// second to one minute. IB refuses `29 S` of one-second bars.
const MIN_REQUEST_SPAN: SignedDuration = SignedDuration::from_secs(60);

/// Returns the `between` requests for the bars IB stamps in `[from, to)`, latest first.
///
/// A range holding no bar, with `to` at or before `from`, needs no request. A range shorter than
/// [`MIN_REQUEST_SPAN`] starts earlier, and [`BarRequestRange::contains`] drops the bars this adds.
/// A range longer than `max_span` is split into the fewest requests within it, of equal
/// whole-second spans with the latest taking any extra seconds, so none falls below the minimum.
fn between_requests(
    from: Timestamp,
    to: Timestamp,
    max_span: Option<SignedDuration>,
) -> Vec<BarRequest> {
    if to <= from {
        return Vec::new();
    }

    let from = from.min(to - MIN_REQUEST_SPAN);

    let Some(max_span) = max_span else {
        return vec![BarRequest::Between(from, to)];
    };
    debug_assert_eq!(
        to.duration_since(from).subsec_nanos(),
        0,
        "Invariant: one-second request bounds are whole seconds"
    );

    let max_seconds = max_span.as_secs();
    let mut remaining = (to.duration_since(from).as_secs() + max_seconds - 1) / max_seconds;
    let mut requests = Vec::new();
    let mut upper = to;

    while remaining > 0 {
        let seconds = upper.duration_since(from).as_secs();
        let lower = upper - SignedDuration::from_secs((seconds + remaining - 1) / remaining);
        requests.push(BarRequest::Between(lower, upper));
        upper = lower;
        remaining -= 1;
    }

    requests
}

/// Returns the bounds of the `between` requests for the bars of `spec` closing in `[start, end]`,
/// with an absent `end` read as the current time.
///
/// `between` keeps the bars IB stamps in `[from, to)`. IB stamps intraday and daily bars at their
/// open (a daily bar at midnight UTC) and weekly and monthly bars at their period end, so `from` is
/// one bar before `start`, to keep the bar opening before `start`, and `to` is just past `end`, to
/// keep a bar stamped at `end`. [`BarRequestRange::contains`] then keeps the bars closing in range.
///
/// ibapi rounds a fractional span up a second and IB reads the end time to the second, so the
/// bounds are whole seconds: `from` rounded up and, for intraday bars, which close on whole
/// seconds, `to` is `end` rounded down. For calendar bars the exclusive upper bound is the first
/// whole second after `end`, so IB can report it in `HistoricalDataEnd`. For intraday bars
/// `to` is also capped at the current time, as IB answers a request lying wholly after it with no
/// data. A range holding no bar then has `to` at or before `from`.
#[must_use]
fn between_bounds(
    start: Timestamp,
    end: Option<Timestamp>,
    spec: &BarSpecification,
) -> (Timestamp, Timestamp) {
    let now = Timestamp::now();
    let end = end.unwrap_or(now);
    let from = round_to_second(start - spec.timedelta(), RoundMode::Ceil);

    let to = match spec.aggregation {
        BarAggregation::Second | BarAggregation::Minute | BarAggregation::Hour => {
            round_to_second(end.min(now), RoundMode::Floor)
        }
        _ => round_to_second(end, RoundMode::Floor) + SignedDuration::from_secs(1),
    };

    (from, to)
}

/// Returns `timestamp` rounded to a whole second by `mode`.
fn round_to_second(timestamp: Timestamp, mode: RoundMode) -> Timestamp {
    timestamp
        .round(TimestampRound::new().smallest(Unit::Second).mode(mode))
        .expect("a request bound rounds to a second within range")
}

/// Returns the time range of an IB historical bars request, or `None` when it holds no time. An
/// absent `end` is the current time.
///
/// A request with a start fetches the bars closing in `[start, end]` through a `between` request
/// (see [`BarRequestRange::requests`]): IB counts durations in trading time, so durations ending at
/// calendar-time offsets leave gaps between them. Equal bounds fetch the bar closing then.
///
/// Continuous futures reject an explicit end date with IB error 10339. For a `between` request,
/// ibapi requests bars from `start` to the current time and drops bars after `end`. A duration
/// request ends at the current time and logs a warning if the requested end is in the past.
#[must_use]
pub(crate) fn bar_request_range(
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    duration: Option<IBDuration>,
    is_continuous_future: bool,
) -> Option<BarRequestRange> {
    if duration.is_none()
        && let Some(start) = start
    {
        return (start <= end.unwrap_or_else(Timestamp::now))
            .then_some(BarRequestRange::Between(start, end));
    }

    let duration = duration.unwrap_or_else(|| 1.days());

    if is_continuous_future {
        // Treat end dates within the last second as current for the warning
        if end.is_some_and(|end| end < Timestamp::now() - SignedDuration::from_secs(1)) {
            log::warn!(
                "Continuous futures cannot use an explicit end_date_time (IB error 10339); \
                 the duration request ends at the current time, so the returned bars may not \
                 cover the requested range"
            );
        }

        return Some(BarRequestRange::Ending(None, duration));
    }

    let end = end.unwrap_or_else(Timestamp::now);
    Some(BarRequestRange::Ending(Some(end), duration))
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use nautilus_core::time::AtomicTime;
    use nautilus_model::{
        data::{BarSpecification, BarType},
        enums::{AggregationSource, BarAggregation, PriceType},
        identifiers::{InstrumentId, Symbol, Venue},
        instruments::Equity,
        types::Currency,
    };
    use rstest::rstest;
    use time::macros::datetime;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::stubs::{
        IbExchange, accept_fake_tws, currency_pair, frame_message_id, historical_batch_frames,
        proto_varint_value, read_ib_frame, with_ib_replay,
    };

    fn create_test_instrument_id() -> InstrumentId {
        InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"))
    }

    #[rstest]
    #[case::monday(
        BarAggregation::Week,
        "2026-11-23T21:20:00Z",
        "2026-11-23T21:20:00Z",
        "2026-11-23T00:00:00Z",
        false
    )]
    #[case::saturday_in_same_week(
        BarAggregation::Week,
        "2026-11-21T12:00:00Z",
        "2026-11-21T12:00:00Z",
        "2026-11-20T00:00:00Z",
        true
    )]
    #[case::saturday_a_month_later(
        BarAggregation::Week,
        "2026-11-21T12:00:00Z",
        "2026-12-21T12:00:00Z",
        "2026-11-20T00:00:00Z",
        true
    )]
    #[case::month_end_on_saturday(
        BarAggregation::Month,
        "2026-10-31T12:00:00Z",
        "2026-10-31T12:00:00Z",
        "2026-10-30T00:00:00Z",
        true
    )]
    #[case::after_month_end(
        BarAggregation::Month,
        "2026-10-31T12:00:00Z",
        "2026-11-01T00:00:00Z",
        "2026-10-30T00:00:00Z",
        true
    )]
    #[case::weekly_boundary(
        BarAggregation::Week,
        "2026-11-21T12:00:00Z",
        "2026-11-23T00:00:00Z",
        "2026-11-20T00:00:00Z",
        true
    )]
    #[case::saturday_before_winter_close(
        BarAggregation::Week,
        "2026-11-21T00:30:00Z",
        "2026-11-21T00:30:00Z",
        "2026-11-20T00:00:00Z",
        false
    )]
    #[case::saturday_at_winter_close(
        BarAggregation::Week,
        "2026-11-21T01:00:00Z",
        "2026-11-21T01:00:00Z",
        "2026-11-20T00:00:00Z",
        true
    )]
    #[case::saturday_in_summer_before_0100(
        BarAggregation::Week,
        "2026-10-24T00:59:59Z",
        "2026-10-24T00:59:59Z",
        "2026-10-23T00:00:00Z",
        false
    )]
    #[case::saturday_in_summer_at_0100(
        BarAggregation::Week,
        "2026-10-24T01:00:00Z",
        "2026-10-24T01:00:00Z",
        "2026-10-23T00:00:00Z",
        true
    )]
    #[case::month_before_last_session_close(
        BarAggregation::Month,
        "2026-12-01T00:59:59Z",
        "2026-12-01T00:59:59Z",
        "2026-11-30T00:00:00Z",
        false
    )]
    #[case::month_at_last_session_close(
        BarAggregation::Month,
        "2026-12-01T01:00:00Z",
        "2026-12-01T01:00:00Z",
        "2026-11-30T00:00:00Z",
        true
    )]
    #[case::week_end_mid_week(
        BarAggregation::Week,
        "2026-11-18T12:00:00Z",
        "2026-12-21T12:00:00Z",
        "2026-11-17T00:00:00Z",
        false
    )]
    #[case::week_end_on_next_monday(
        BarAggregation::Week,
        "2026-11-23T00:00:00Z",
        "2026-12-21T12:00:00Z",
        "2026-11-20T00:00:00Z",
        true
    )]
    #[case::month_end_mid_month(
        BarAggregation::Month,
        "2026-11-14T12:00:00Z",
        "2026-12-21T12:00:00Z",
        "2026-11-13T00:00:00Z",
        false
    )]
    #[case::month_end_on_next_first(
        BarAggregation::Month,
        "2026-11-01T00:00:00Z",
        "2026-12-21T12:00:00Z",
        "2026-10-30T00:00:00Z",
        true
    )]
    #[case::week_end_on_friday_evening(
        BarAggregation::Week,
        "2026-11-20T22:00:00Z",
        "2026-12-21T12:00:00Z",
        "2026-11-20T00:00:00Z",
        false
    )]
    #[case::week_end_in_last_second_of_friday(
        BarAggregation::Week,
        "2026-11-20T23:59:59Z",
        "2026-12-21T12:00:00Z",
        "2026-11-20T00:00:00Z",
        true
    )]
    #[case::month_end_in_last_second(
        BarAggregation::Month,
        "2026-11-30T23:59:59Z",
        "2026-12-21T12:00:00Z",
        "2026-11-30T00:00:00Z",
        true
    )]
    #[case::month_end_a_second_early(
        BarAggregation::Month,
        "2026-11-30T23:59:58Z",
        "2026-12-21T12:00:00Z",
        "2026-11-30T00:00:00Z",
        false
    )]
    #[case::month_requested_in_last_second(
        BarAggregation::Month,
        "2026-11-30T23:59:59Z",
        "2026-11-30T23:59:59Z",
        "2026-11-30T00:00:00Z",
        false
    )]
    fn test_regression_calendar_bar_uses_request_clock(
        #[case] aggregation: BarAggregation,
        #[case] end: &str,
        #[case] now: &str,
        #[case] stamp: &str,
        #[case] expected: bool,
    ) {
        let now = UnixNanos::from(timestamp(now));
        let clock = AtomicTime::new(false, now);
        let end = timestamp(end);
        let start = timestamp("2026-10-01T00:00:00Z");
        let bar_type = BarType::new(
            create_test_instrument_id(),
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::External,
        );
        let ts_event = UnixNanos::from(timestamp(stamp));
        let price = Price::from("200.00");
        let bar = Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(1),
            ts_event,
            now,
        );

        let between = BarRequestRange::Between(start, Some(end));
        let ending = BarRequestRange::Ending(Some(end), IBDuration::months(3));
        let security_type = Some(&SecurityType::Stock);
        assert_eq!(
            between.contains_bar(
                &bar,
                clock.get_time_ns(),
                TradingHours::Regular,
                security_type,
                true
            ),
            expected
        );
        assert_eq!(
            ending.contains_bar(
                &bar,
                clock.get_time_ns(),
                TradingHours::Regular,
                security_type,
                true
            ),
            expected
        );
    }

    // US extended hours end at 20:00 New York time: Saturday 01:00 UTC in winter, 00:00 in summer
    #[rstest]
    #[case::winter_friday_evening(
        BarAggregation::Week,
        "2026-03-06T23:59:59Z",
        "2026-03-06T00:00:00Z",
        true,
        false
    )]
    #[case::winter_inside_session(
        BarAggregation::Week,
        "2026-03-07T00:30:00Z",
        "2026-03-06T00:00:00Z",
        true,
        false
    )]
    #[case::winter_last_second_of_session(
        BarAggregation::Week,
        "2026-03-07T00:59:59Z",
        "2026-03-06T00:00:00Z",
        true,
        true
    )]
    #[case::after_spring_change(
        BarAggregation::Week,
        "2026-03-14T00:30:00Z",
        "2026-03-13T00:00:00Z",
        true,
        true
    )]
    #[case::summer_last_second_of_session(
        BarAggregation::Week,
        "2026-10-30T23:59:59Z",
        "2026-10-30T00:00:00Z",
        true,
        true
    )]
    #[case::summer_a_second_early(
        BarAggregation::Week,
        "2026-10-30T23:59:58Z",
        "2026-10-30T00:00:00Z",
        false,
        false
    )]
    #[case::after_autumn_change(
        BarAggregation::Week,
        "2026-11-07T00:30:00Z",
        "2026-11-06T00:00:00Z",
        true,
        false
    )]
    #[case::winter_month_end(
        BarAggregation::Month,
        "2026-11-30T23:59:59Z",
        "2026-11-30T00:00:00Z",
        true,
        false
    )]
    #[case::winter_month_end_of_session(
        BarAggregation::Month,
        "2026-12-01T00:59:59Z",
        "2026-11-30T00:00:00Z",
        true,
        true
    )]
    #[case::summer_month_end(
        BarAggregation::Month,
        "2026-09-30T23:59:59Z",
        "2026-09-30T00:00:00Z",
        true,
        true
    )]
    fn test_calendar_bar_end_inside_extended_session(
        #[case] aggregation: BarAggregation,
        #[case] end: &str,
        #[case] stamp: &str,
        #[case] complete_by_utc_date: bool,
        #[case] complete_after_session: bool,
        #[values(TradingHours::Regular, TradingHours::Extended)] trading_hours: TradingHours,
        #[values(SecurityType::Stock, SecurityType::Future)] security_type: SecurityType,
        #[values(true, false)] us_listing: bool,
    ) {
        let now = UnixNanos::from(timestamp("2026-12-21T12:00:00Z"));
        let bar_type = BarType::new(
            create_test_instrument_id(),
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::External,
        );
        let price = Price::from("200.00");
        let bar = Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(1),
            UnixNanos::from(timestamp(stamp)),
            now,
        );
        let range =
            BarRequestRange::Between(timestamp("2026-01-01T00:00:00Z"), Some(timestamp(end)));
        // Only a US stock has a US extended session to wait for
        let expected = if trading_hours == TradingHours::Extended
            && security_type == SecurityType::Stock
            && us_listing
        {
            complete_after_session
        } else {
            complete_by_utc_date
        };

        assert_eq!(
            range.contains_bar(&bar, now, trading_hours, Some(&security_type), us_listing),
            expected
        );
    }

    // Crypto trades on weekends, so only the end of the period completes its bar
    #[rstest]
    #[case::saturday(
        BarAggregation::Week,
        "2026-11-21T12:00:00Z",
        "2026-11-20T00:00:00Z",
        false
    )]
    #[case::last_second_of_sunday(
        BarAggregation::Week,
        "2026-11-22T23:59:59Z",
        "2026-11-20T00:00:00Z",
        true
    )]
    #[case::last_saturday_of_month(
        BarAggregation::Month,
        "2026-10-31T12:00:00Z",
        "2026-10-30T00:00:00Z",
        false
    )]
    #[case::last_second_of_month(
        BarAggregation::Month,
        "2026-10-31T23:59:59Z",
        "2026-10-30T00:00:00Z",
        true
    )]
    fn test_calendar_bar_completion_of_crypto(
        #[case] aggregation: BarAggregation,
        #[case] end: &str,
        #[case] stamp: &str,
        #[case] expected: bool,
    ) {
        let now = UnixNanos::from(timestamp("2026-12-21T12:00:00Z"));
        let bar_type = BarType::new(
            create_test_instrument_id(),
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::External,
        );
        let price = Price::from("200.00");
        let bar = Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(1),
            UnixNanos::from(timestamp(stamp)),
            now,
        );
        let range =
            BarRequestRange::Between(timestamp("2026-10-01T00:00:00Z"), Some(timestamp(end)));

        assert_eq!(
            range.contains_bar(
                &bar,
                now,
                TradingHours::Regular,
                Some(&SecurityType::Crypto),
                false
            ),
            expected
        );
    }

    #[rstest]
    fn test_bar_type_to_ib_bar_size_seconds() {
        let instrument_id = create_test_instrument_id();

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Second, PriceType::Last),
            AggregationSource::External,
        );
        let result = bar_type_to_ib_bar_size(&bar_type);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), HistoricalBarSize::Sec);

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(5, BarAggregation::Second, PriceType::Last),
            AggregationSource::External,
        );
        let result = bar_type_to_ib_bar_size(&bar_type);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), HistoricalBarSize::Sec5);
    }

    #[rstest]
    #[case::ten_seconds(10, BarAggregation::Second, HistoricalBarSize::Sec10)]
    #[case::four_minutes(4, BarAggregation::Minute, HistoricalBarSize::Min4)]
    fn test_bar_type_to_ib_bar_size_maps_every_ib_size(
        #[case] step: usize,
        #[case] aggregation: BarAggregation,
        #[case] expected: HistoricalBarSize,
    ) {
        let bar_type = BarType::new(
            create_test_instrument_id(),
            BarSpecification::new(step, aggregation, PriceType::Last),
            AggregationSource::External,
        );

        assert_eq!(bar_type_to_ib_bar_size(&bar_type).unwrap(), expected);
    }

    #[rstest]
    fn test_bar_type_to_ib_bar_size_minutes() {
        let instrument_id = create_test_instrument_id();

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );
        let result = bar_type_to_ib_bar_size(&bar_type);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), HistoricalBarSize::Min);

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(15, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );
        let result = bar_type_to_ib_bar_size(&bar_type);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), HistoricalBarSize::Min15);
    }

    #[rstest]
    fn test_bar_type_to_ib_bar_size_hours() {
        let instrument_id = create_test_instrument_id();

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Hour, PriceType::Last),
            AggregationSource::External,
        );
        let result = bar_type_to_ib_bar_size(&bar_type);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), HistoricalBarSize::Hour);
    }

    #[rstest]
    fn test_bar_type_to_ib_bar_size_days() {
        let instrument_id = create_test_instrument_id();

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Day, PriceType::Last),
            AggregationSource::External,
        );
        let result = bar_type_to_ib_bar_size(&bar_type);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), HistoricalBarSize::Day);
    }

    #[rstest]
    fn test_bar_type_to_ib_bar_size_unsupported() {
        let instrument_id = create_test_instrument_id();

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(12, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );
        let result = bar_type_to_ib_bar_size(&bar_type);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_price_type_to_ib_what_to_show() {
        assert_eq!(
            price_type_to_ib_what_to_show(PriceType::Last),
            HistoricalWhatToShow::Trades
        );
        assert_eq!(
            price_type_to_ib_what_to_show(PriceType::Bid),
            HistoricalWhatToShow::Bid
        );
        assert_eq!(
            price_type_to_ib_what_to_show(PriceType::Ask),
            HistoricalWhatToShow::Ask
        );
        assert_eq!(
            price_type_to_ib_what_to_show(PriceType::Mid),
            HistoricalWhatToShow::MidPoint
        );
    }

    #[rstest]
    #[case::hour(3_600, 0, "3600 S")]
    #[case::fraction_of_a_second(59, 1, "60 S")]
    #[case::day(86_400, 0, "86400 S")]
    #[case::over_a_day(86_401, 0, "3 D")]
    #[case::year_of_sessions(364 * 86_400, 0, "365 D")]
    #[case::over_a_year_of_sessions(365 * 86_400, 0, "1 Y")]
    fn test_covering_duration(#[case] seconds: i64, #[case] nanos: i32, #[case] expected: &str) {
        assert_eq!(
            covering_duration(SignedDuration::new(seconds, nanos)).to_string(),
            expected
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_between_request_preserves_the_window_from_ib() {
        let mut exchanges: Vec<IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/historical_bar_responses.json"
        ))
        .unwrap();
        exchanges.truncate(2); // Start API and the first historical page
        let data = with_ib_replay(exchanges, async |ib| {
            let contract = ibapi::contracts::Contract::stock("AAPL").build();
            let request = BarRequest::Between(
                timestamp("2026-09-24T12:22:00Z"),
                timestamp("2026-09-24T12:40:00Z"),
            );
            request
                .download(
                    &ib,
                    || ib.historical_data(&contract, HistoricalBarSize::Sec),
                    Duration::from_secs(5),
                )
                .await
                .end
                .unwrap()
        })
        .await;

        // IB reported an earlier start than the requested bound
        assert_eq!(data.0, datetime!(2026-09-24 12:20 UTC));
        assert_eq!(data.1, datetime!(2026-09-24 12:40 UTC));
    }

    #[rstest]
    #[case::week(BarAggregation::Week, IBDuration::months(3), &[20_261_120, 20_261_123],
        &[datetime!(2026-11-20 0:00 UTC)], 1, None)]
    #[case::month(BarAggregation::Month, IBDuration::months(3), &[20_261_030, 20_261_123],
        &[datetime!(2026-10-30 0:00 UTC)], 1, None)]
    #[case::limit(BarAggregation::Second, IBDuration::seconds(2000), &[], &[], 1, None)]
    #[case::over_limit(BarAggregation::Second, IBDuration::seconds(2001), &[], &[], 0,
        Some("One-second historical bars support a duration of at most 2000 S. For continuous futures, a start/end range must start within 2000 S of the current time. For longer requests on other contracts, use a start/end range"))]
    #[tokio::test]
    async fn test_regression_historical_bar_duration_request(
        #[case] aggregation: BarAggregation,
        #[case] duration: IBDuration,
        #[case] rows: &[i64],
        #[case] expected_closes: &[OffsetDateTime],
        #[case] expected_requests: usize,
        #[case] expected_error: Option<&str>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let rows: Vec<_> = rows.iter().map(|date| (*date, 200.0)).collect();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let mut requests = 0;

            while let Some(frame) = read_ib_frame(&mut socket).await {
                if frame_message_id(&frame) == 220 {
                    requests += 1;
                    let request_id = proto_varint_value(&frame[5..]);
                    for reply in historical_batch_frames(request_id, &rows) {
                        socket.write_all(&reply).await.unwrap();
                    }
                }
            }
            requests
        });

        let client = Client::connect(&address.to_string(), 7).await.unwrap();
        let contract = Contract::stock("AAPL").build();
        let bar_type = BarType::new(
            create_test_instrument_id(),
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::External,
        );
        let bar_size = bar_type_to_ib_bar_size(&bar_type).unwrap();
        let end = timestamp("2026-11-23T21:20:00Z");
        let result = BarRequestRange::Ending(Some(end), duration)
            .download_bars(
                &client,
                || client.historical_data(&contract, bar_size),
                bar_type,
                IbPriceConverter::new(2),
                0,
                HistoricalWhatToShow::Trades,
                UnixNanos::from(end),
                TradingHours::Regular,
                Some(&SecurityType::Stock),
                true,
                false,
                Duration::from_secs(5),
            )
            .await;
        client.disconnect().await;
        let requests = server.await.unwrap();

        if let Some(message) = expected_error {
            assert_eq!(requests, expected_requests);
            assert_eq!(result.unwrap_err().to_string(), message);
        } else {
            let closes: Vec<_> = result
                .unwrap()
                .into_iter()
                .map(|bar| bar.ts_event)
                .collect();
            let expected: Vec<_> = expected_closes
                .iter()
                .map(ib_timestamp_to_unix_nanos)
                .collect();
            assert_eq!(closes, expected);
            assert_eq!(requests, expected_requests);
        }
    }

    #[rstest]
    #[case::from("2026-10-07T10:00:00Z", true)]
    #[case::inside("2026-10-07T10:59:00Z", true)]
    #[case::to("2026-10-07T11:00:00Z", false)]
    #[case::before("2026-10-07T09:59:00Z", false)]
    fn test_bar_request_keeps_bars_stamped_in_its_bounds(
        #[case] stamp: &str,
        #[case] expected: bool,
    ) {
        let request = BarRequest::Between(
            timestamp("2026-10-07T10:00:00Z"),
            timestamp("2026-10-07T11:00:00Z"),
        );
        let bar = ibapi::market_data::historical::Bar {
            date: BarTimestamp::DateTime(jiff_to_ib_datetime(&timestamp(stamp))),
            open: 1.0,
            high: 1.0,
            low: 1.0,
            close: 1.0,
            volume: Some(1.0),
            wap: Some(1.0),
            count: Some(1),
        };

        assert_eq!(request.keeps(&bar).unwrap(), expected);
        assert!(
            BarRequest::Ending(None, IBDuration::days(1))
                .keeps(&bar)
                .unwrap()
        );
    }

    #[rstest]
    #[case(PriceType::Last, true)]
    #[case(PriceType::Bid, true)]
    #[case(PriceType::Ask, true)]
    #[case(PriceType::Mid, true)]
    #[case(PriceType::Mark, false)]
    fn test_ib_serves_historical_price_type(#[case] price_type: PriceType, #[case] expected: bool) {
        assert_eq!(ib_serves_historical_price_type(price_type), expected);
    }

    #[rstest]
    #[case::crypto_trades(
        PriceType::Last,
        SecurityType::Crypto,
        Some(HistoricalWhatToShow::AggTrades)
    )]
    #[case::crypto_mid(
        PriceType::Mid,
        SecurityType::Crypto,
        Some(HistoricalWhatToShow::MidPoint)
    )]
    #[case::stock_trades(
        PriceType::Last,
        SecurityType::Stock,
        Some(HistoricalWhatToShow::Trades)
    )]
    #[case::forex_trades(PriceType::Last, SecurityType::ForexPair, None)]
    #[case::forex_bid(
        PriceType::Bid,
        SecurityType::ForexPair,
        Some(HistoricalWhatToShow::Bid)
    )]
    #[case::cfd_trades(PriceType::Last, SecurityType::CFD, None)]
    fn test_price_type_to_ib_what_to_show_for_security(
        #[case] price_type: PriceType,
        #[case] security_type: SecurityType,
        #[case] expected: Option<HistoricalWhatToShow>,
    ) {
        assert_eq!(
            price_type_to_ib_what_to_show_for_security(price_type, &security_type),
            expected
        );
    }

    #[rstest]
    #[case::crypto_trades(
        PriceType::Last,
        SecurityType::Crypto,
        Some(HistoricalWhatToShow::Trades)
    )]
    #[case::crypto_mid(
        PriceType::Mid,
        SecurityType::Crypto,
        Some(HistoricalWhatToShow::MidPoint)
    )]
    #[case::stock_trades(
        PriceType::Last,
        SecurityType::Stock,
        Some(HistoricalWhatToShow::Trades)
    )]
    #[case::forex_trades(PriceType::Last, SecurityType::ForexPair, None)]
    fn test_price_type_to_ib_streamed_what_to_show_for_security(
        #[case] price_type: PriceType,
        #[case] security_type: SecurityType,
        #[case] expected: Option<HistoricalWhatToShow>,
    ) {
        assert_eq!(
            price_type_to_ib_streamed_what_to_show_for_security(price_type, &security_type),
            expected
        );
    }

    #[rstest]
    #[case::crypto(SecurityType::Crypto, false)]
    #[case::forex(SecurityType::ForexPair, false)]
    #[case::stock(SecurityType::Stock, true)]
    #[case::future(SecurityType::Future, true)]
    fn test_ib_serves_historical_trade_ticks(
        #[case] security_type: SecurityType,
        #[case] expected: bool,
    ) {
        assert_eq!(ib_serves_historical_trade_ticks(&security_type), expected);
    }

    #[rstest]
    fn test_aggtrades_wire_string() {
        // The vendored ibapi patch must serialize AggTrades as the exact IB wire
        // token "AGGTRADES" on BOTH the historical and realtime enums.
        assert_eq!(HistoricalWhatToShow::AggTrades.to_string(), "AGGTRADES");
        assert_eq!(RealtimeWhatToShow::AggTrades.to_string(), "AGGTRADES");
    }

    #[rstest]
    #[case::last(PriceType::Last, RealtimeWhatToShow::Trades)]
    #[case::bid(PriceType::Bid, RealtimeWhatToShow::Bid)]
    #[case::ask(PriceType::Ask, RealtimeWhatToShow::Ask)]
    #[case::mid(PriceType::Mid, RealtimeWhatToShow::MidPoint)]
    fn test_price_type_to_ib_realtime_what_to_show(
        #[case] price_type: PriceType,
        #[case] expected: RealtimeWhatToShow,
    ) {
        assert_eq!(price_type_to_ib_realtime_what_to_show(price_type), expected);
    }

    #[rstest]
    #[case::crypto_trades(
        PriceType::Last,
        SecurityType::Crypto,
        Some(RealtimeWhatToShow::AggTrades)
    )]
    #[case::crypto_mid(
        PriceType::Mid,
        SecurityType::Crypto,
        Some(RealtimeWhatToShow::MidPoint)
    )]
    #[case::future_trades(
        PriceType::Last,
        SecurityType::Future,
        Some(RealtimeWhatToShow::Trades)
    )]
    #[case::commodity_trades(PriceType::Last, SecurityType::Commodity, None)]
    #[case::commodity_ask(PriceType::Ask, SecurityType::Commodity, Some(RealtimeWhatToShow::Ask))]
    fn test_price_type_to_ib_realtime_what_to_show_for_security(
        #[case] price_type: PriceType,
        #[case] security_type: SecurityType,
        #[case] expected: Option<RealtimeWhatToShow>,
    ) {
        assert_eq!(
            price_type_to_ib_realtime_what_to_show_for_security(price_type, &security_type),
            expected
        );
    }

    #[rstest]
    fn test_ib_bar_to_nautilus_bar() {
        let ib_bar = ibapi::market_data::historical::Bar {
            date: datetime!(2024-01-01 10:00:00 UTC).into(),
            open: 150.0,
            high: 151.0,
            low: 149.0,
            close: 150.5,
            volume: Some(1000.0),
            wap: Some(150.25),
            count: Some(100),
        };

        let instrument_id = create_test_instrument_id();

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );
        let result = ib_bar_to_nautilus_bar(&ib_bar, bar_type, IbPriceConverter::new(2), 0);
        assert!(result.is_ok());
        let bar = result.unwrap();
        assert_eq!(bar.open.as_f64(), 150.0);
        assert_eq!(bar.high.as_f64(), 151.0);
        assert_eq!(bar.low.as_f64(), 149.0);
        assert_eq!(bar.close.as_f64(), 150.5);
        assert_eq!(bar.volume.as_f64(), 1000.0);
        let close = ib_timestamp_to_unix_nanos(&datetime!(2024-01-01 10:01:00 UTC));
        assert_eq!(bar.ts_event.as_u64(), close.as_u64());
        assert_eq!(bar.ts_init.as_u64(), close.as_u64());
    }

    #[rstest]
    fn test_ib_bar_to_nautilus_bar_without_volume() {
        let ib_bar = ibapi::market_data::historical::Bar {
            date: datetime!(2024-01-01 10:00:00 UTC).into(),
            open: 150.0,
            high: 151.0,
            low: 149.0,
            close: 150.5,
            volume: None,
            wap: None,
            count: None,
        };

        let instrument_id = create_test_instrument_id();

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
            AggregationSource::External,
        );
        let result = ib_bar_to_nautilus_bar(&ib_bar, bar_type, IbPriceConverter::new(2), 0);
        assert!(result.is_ok());
        let bar = result.unwrap();
        assert_eq!(bar.volume.as_f64(), 0.0);
    }

    #[rstest]
    fn test_bar_close_from_open_intraday() {
        let open = ib_timestamp_to_unix_nanos(&datetime!(2024-01-01 10:00:00 UTC));

        let spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        assert_eq!(
            bar_close_from_open(open, &spec).as_u64(),
            ib_timestamp_to_unix_nanos(&datetime!(2024-01-01 10:00:01 UTC)).as_u64(),
        );

        let spec = BarSpecification::new(5, BarAggregation::Second, PriceType::Last);
        assert_eq!(
            bar_close_from_open(open, &spec).as_u64(),
            ib_timestamp_to_unix_nanos(&datetime!(2024-01-01 10:00:05 UTC)).as_u64(),
        );

        let spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);
        assert_eq!(
            bar_close_from_open(open, &spec).as_u64(),
            ib_timestamp_to_unix_nanos(&datetime!(2024-01-01 10:01:00 UTC)).as_u64(),
        );

        let spec = BarSpecification::new(1, BarAggregation::Hour, PriceType::Last);
        assert_eq!(
            bar_close_from_open(open, &spec).as_u64(),
            ib_timestamp_to_unix_nanos(&datetime!(2024-01-01 11:00:00 UTC)).as_u64(),
        );
    }

    // Stamps of the first bar after a session open and of the bar after it, from paper TWS
    #[rstest]
    #[case::aapl_rth_1h(1, BarAggregation::Hour, datetime!(2026-11-23 14:30:00 UTC), datetime!(2026-11-23 15:00:00 UTC))]
    #[case::aapl_rth_2h(2, BarAggregation::Hour, datetime!(2026-11-23 14:30:00 UTC), datetime!(2026-11-23 16:00:00 UTC))]
    #[case::aapl_rth_3h(3, BarAggregation::Hour, datetime!(2026-11-23 14:30:00 UTC), datetime!(2026-11-23 15:00:00 UTC))]
    #[case::aapl_rth_4h(4, BarAggregation::Hour, datetime!(2026-11-23 14:30:00 UTC), datetime!(2026-11-23 16:00:00 UTC))]
    #[case::aapl_rth_8h(8, BarAggregation::Hour, datetime!(2026-11-23 14:30:00 UTC), datetime!(2026-11-23 16:00:00 UTC))]
    #[case::eurusd_reopen_20m(20, BarAggregation::Minute, datetime!(2026-11-23 22:15:00 UTC), datetime!(2026-11-23 22:20:00 UTC))]
    #[case::eurusd_reopen_30m(30, BarAggregation::Minute, datetime!(2026-11-23 22:15:00 UTC), datetime!(2026-11-23 22:30:00 UTC))]
    #[case::eurusd_reopen_1h(1, BarAggregation::Hour, datetime!(2026-11-19 22:15:00 UTC), datetime!(2026-11-19 23:00:00 UTC))]
    #[case::eurusd_reopen_3h(3, BarAggregation::Hour, datetime!(2026-11-19 22:15:00 UTC), datetime!(2026-11-20 00:00:00 UTC))]
    #[case::eurusd_reopen_8h(8, BarAggregation::Hour, datetime!(2026-11-19 22:15:00 UTC), datetime!(2026-11-20 00:00:00 UTC))]
    #[case::zc_day_session_4h(4, BarAggregation::Hour, datetime!(2026-11-23 14:30:00 UTC), datetime!(2026-11-23 16:00:00 UTC))]
    #[case::nse_open_1h(1, BarAggregation::Hour, datetime!(2026-11-23 03:45:00 UTC), datetime!(2026-11-23 04:00:00 UTC))]
    #[case::nse_open_4h(4, BarAggregation::Hour, datetime!(2026-11-23 03:45:00 UTC), datetime!(2026-11-23 04:00:00 UTC))]
    fn test_bar_close_from_open_session_open(
        #[case] step: usize,
        #[case] aggregation: BarAggregation,
        #[case] open: OffsetDateTime,
        #[case] expected: OffsetDateTime,
    ) {
        let spec = BarSpecification::new(step, aggregation, PriceType::Last);

        assert_eq!(
            bar_close_from_open(ib_timestamp_to_unix_nanos(&open), &spec),
            ib_timestamp_to_unix_nanos(&expected),
        );
    }

    #[rstest]
    fn test_bar_close_from_open_day() {
        let open = ib_timestamp_to_unix_nanos(&datetime!(2024-01-01 00:00:00 UTC));
        let spec = BarSpecification::new(1, BarAggregation::Day, PriceType::Last);
        assert_eq!(
            bar_close_from_open(open, &spec).as_u64(),
            open.as_u64() + 86_400_000_000_000 - 1,
        );
    }

    #[rstest]
    fn test_bar_close_from_open_week_month() {
        let open = ib_timestamp_to_unix_nanos(&datetime!(2024-01-13 00:00:00 UTC));

        let spec = BarSpecification::new(1, BarAggregation::Week, PriceType::Last);
        assert_eq!(bar_close_from_open(open, &spec).as_u64(), open.as_u64());

        let spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
        assert_eq!(bar_close_from_open(open, &spec).as_u64(), open.as_u64());
    }

    #[rstest]
    fn test_ib_timestamp_to_unix_nanos() {
        let dt = datetime!(2024-01-01 10:00:00 UTC);
        let result = ib_timestamp_to_unix_nanos(&dt);
        assert!(result.as_i64() > 0);
    }

    #[rstest]
    fn test_jiff_to_ib_datetime() {
        let utc_dt = "2024-01-01T10:00:00Z".parse::<Timestamp>().unwrap();
        let result = jiff_to_ib_datetime(&utc_dt);
        assert_eq!(result.year(), 2024);
        assert_eq!(result.month(), time::Month::January);
        assert_eq!(result.day(), 1);
    }

    fn timestamp(value: &str) -> Timestamp {
        value.parse().unwrap()
    }

    #[rstest]
    #[case::start_spans_sessions(
        Some(timestamp("2026-10-05T00:00:00Z")),
        None,
        false,
        Some(BarRequestRange::Between(
            timestamp("2026-10-05T00:00:00Z"),
            Some(timestamp("2026-10-07T18:00:00Z")),
        ))
    )]
    #[case::no_start(
        None,
        None,
        false,
        Some(BarRequestRange::Ending(
            Some(timestamp("2026-10-07T18:00:00Z")),
            IBDuration::days(1),
        ))
    )]
    #[case::duration(
        None,
        Some(IBDuration::weeks(2)),
        false,
        Some(BarRequestRange::Ending(
            Some(timestamp("2026-10-07T18:00:00Z")),
            IBDuration::weeks(2),
        ))
    )]
    #[case::start_at_end(
        Some(timestamp("2026-10-07T18:00:00Z")),
        None,
        false,
        Some(BarRequestRange::Between(
            timestamp("2026-10-07T18:00:00Z"),
            Some(timestamp("2026-10-07T18:00:00Z")),
        ))
    )]
    #[case::start_after_end(Some(timestamp("2026-10-08T00:00:00Z")), None, false, None)]
    #[case::continuous_future_start(
        Some(timestamp("2025-07-03T10:00:00Z")),
        None,
        true,
        Some(BarRequestRange::Between(
            timestamp("2025-07-03T10:00:00Z"),
            Some(timestamp("2026-10-07T18:00:00Z")),
        ))
    )]
    #[case::continuous_future_no_start(
        None,
        None,
        true,
        Some(BarRequestRange::Ending(None, IBDuration::days(1)))
    )]
    #[case::continuous_future_start_after_end(
        Some(timestamp("2026-10-08T00:00:00Z")),
        None,
        true,
        None
    )]
    fn test_bar_request_range(
        #[case] start: Option<Timestamp>,
        #[case] duration: Option<IBDuration>,
        #[case] is_continuous_future: bool,
        #[case] expected: Option<BarRequestRange>,
    ) {
        let end = timestamp("2026-10-07T18:00:00Z");

        let range = bar_request_range(start, Some(end), duration, is_continuous_future);

        assert_eq!(range, expected);
    }

    #[rstest]
    #[case::start_before_now(
        timestamp("2026-10-05T00:00:00Z"),
        Some(BarRequestRange::Between(timestamp("2026-10-05T00:00:00Z"), None))
    )]
    #[case::start_after_now(timestamp("2999-01-01T00:00:00Z"), None)]
    fn test_bar_request_range_without_end(
        #[case] start: Timestamp,
        #[case] expected: Option<BarRequestRange>,
    ) {
        let range = bar_request_range(Some(start), None, None, false);

        assert_eq!(range, expected);
    }

    #[rstest]
    #[case::before_start(Some(2_000), 1_000 - 1, false)]
    #[case::start(Some(2_000), 1_000, true)]
    #[case::end(Some(2_000), 2_000, true)]
    #[case::after_end(Some(2_000), 2_000 + 1, false)]
    #[case::no_end_before_start(None, 1_000 - 1, false)]
    #[case::no_end(None, 3_000, true)]
    #[case::no_end_closing_after_request(None, 3_000 + 1, false)]
    #[case::end_after_request_closing_after_request(Some(5_000), 3_000 + 1, false)]
    fn test_bar_request_range_between_contains_closes_in_inclusive_range(
        #[case] end: Option<i128>,
        #[case] ts_event: u64,
        #[case] expected: bool,
    ) {
        let range = BarRequestRange::Between(
            Timestamp::from_nanosecond(1_000).unwrap(),
            end.map(|end| Timestamp::from_nanosecond(end).unwrap()),
        );

        assert_eq!(
            range.contains(UnixNanos::from(ts_event), UnixNanos::from(3_000)),
            expected
        );
    }

    #[rstest]
    #[case::minute(BarAggregation::Minute, "2026-10-05T09:59:00Z", "2026-10-07T18:00:00Z")]
    #[case::day(BarAggregation::Day, "2026-10-04T10:00:00Z", "2026-10-07T18:00:01Z")]
    #[case::week(BarAggregation::Week, "2026-09-28T10:00:00Z", "2026-10-07T18:00:01Z")]
    fn test_between_bounds_by_aggregation(
        #[case] aggregation: BarAggregation,
        #[case] from: &str,
        #[case] to: &str,
    ) {
        let spec = BarSpecification::new(1, aggregation, PriceType::Last);
        let start = timestamp("2026-10-05T10:00:00Z");
        for end in ["2026-10-07T18:00:00Z", "2026-10-07T18:00:00.123456789Z"] {
            let bounds = between_bounds(start, Some(timestamp(end)), &spec);
            assert_eq!(bounds, (timestamp(from), timestamp(to)));
        }
    }

    /// IB answers a request lying wholly after the current time with no data, so the request for
    /// intraday bars ends by the current time.
    #[rstest]
    fn test_between_bounds_end_by_now() {
        let spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let now = Timestamp::now();

        let (from, to) = between_bounds(
            now - SignedDuration::from_secs(3000),
            Some(now + SignedDuration::from_secs(3000)),
            &spec,
        );

        let latest = Timestamp::now();
        assert!(from < to && to <= latest, "{from:?} {to:?}");
    }

    /// A range of one-second bars within one second holds no bar, so its bounds hold no time and
    /// it needs no request rather than one IB refuses.
    #[rstest]
    fn test_between_bounds_of_range_holding_no_bar_hold_no_time() {
        let spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);

        let bounds = between_bounds(
            timestamp("2026-10-07T10:00:00.2Z"),
            Some(timestamp("2026-10-07T10:00:00.7Z")),
            &spec,
        );

        assert_eq!(
            bounds,
            (
                timestamp("2026-10-07T10:00:00Z"),
                timestamp("2026-10-07T10:00:00Z")
            )
        );
    }

    #[rstest]
    fn test_bar_request_range_ending_contains_bars_closed_by_request() {
        let range = BarRequestRange::Ending(None, IBDuration::days(1));

        assert!(range.contains(UnixNanos::from(1), UnixNanos::from(2)));
        assert!(range.contains(UnixNanos::from(2), UnixNanos::from(2)));
        assert!(!range.contains(UnixNanos::from(3), UnixNanos::from(2)));
    }

    fn create_equity() -> InstrumentAny {
        let equity = Equity::builder()
            .instrument_id(create_test_instrument_id())
            .raw_symbol(Symbol::from("AAPL"))
            .currency(Currency::from("USD"))
            .price_precision(2)
            .price_increment(Price::from("0.05"))
            .lot_size(Quantity::from("1"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        InstrumentAny::from(equity)
    }

    #[rstest]
    #[case(1.12097, "1.12095")]
    #[case(1.12098, "1.12100")]
    #[case(1.12100, "1.12100")]
    #[case(1.12095, "1.12095")]
    #[case(-1.12097, "-1.12095")]
    fn test_price_converter_rounds_fx_pair_to_increment(
        #[case] ib_price: f64,
        #[case] expected: &str,
    ) {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        let price = prices.price(ib_price).unwrap();

        assert_eq!(price, Price::from(expected));
        assert_eq!(price.precision, 5);
    }

    #[rstest]
    #[case(1e25)]
    #[case(-1e25)]
    #[case(7.9e28)]
    #[case(1e300)]
    fn test_price_converter_returns_error_for_out_of_range_price(#[case] ib_price: f64) {
        let fx = IbPriceConverter::for_instrument(&currency_pair("EUR", "USD", 5, "0.00005"), 1);
        let magnified = IbPriceConverter::new(4).with_price_magnifier(100);

        assert!(fx.price(ib_price).is_err());
        assert!(fx.bid_price(ib_price).is_err());
        assert!(fx.ask_price(ib_price).is_err());
        assert!(magnified.price(ib_price).is_err());
    }

    #[rstest]
    fn test_price_converter_rounds_jpy_pair_to_increment() {
        let instrument = currency_pair("USD", "JPY", 3, "0.005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(prices.price(151.234).unwrap(), Price::from("151.235"));
        assert_eq!(prices.price(151.232).unwrap(), Price::from("151.230"));
    }

    #[rstest]
    #[case(1.000025, "1.00000")]
    #[case(1.000075, "1.00010")]
    #[case(1.000125, "1.00010")]
    #[case(1.000026, "1.00005")]
    #[case(1.120025, "1.12000")]
    #[case(1.120175, "1.12020")]
    fn test_price_converter_ties_go_to_even_multiple(
        #[case] ib_price: f64,
        #[case] expected: &str,
    ) {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        let price = prices.price(ib_price).unwrap();

        assert_eq!(price, Price::from(expected));
        assert_eq!(price.precision, 5);
    }

    #[rstest]
    #[case(151.0025, "151.000")]
    #[case(151.0075, "151.010")]
    #[case(151.0125, "151.010")]
    fn test_price_converter_ties_go_to_even_multiple_for_jpy_pair(
        #[case] ib_price: f64,
        #[case] expected: &str,
    ) {
        let instrument = currency_pair("USD", "JPY", 3, "0.005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(prices.price(ib_price).unwrap(), Price::from(expected));
    }

    #[rstest]
    fn test_price_converter_rounds_every_fx_midpoint_like_exact_ties_to_even() {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        // IB prices in steps of 0.000005 around 1.12, half of the 0.00005 increment
        for n in 223_850_i64..=224_150 {
            let micros = n * 5;
            let ib_price: f64 = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
                .parse()
                .unwrap();

            // The expectation is in integers: n steps of 5 micros against a step of 10 micros
            let (quotient, remainder) = (n / 10, n % 10);
            let steps = match remainder.cmp(&5) {
                Ordering::Less => quotient,
                Ordering::Greater => quotient + 1,
                Ordering::Equal => quotient + quotient % 2,
            };
            let hundred_thousandths = steps * 5;
            let expected = Price::from(
                format!(
                    "{}.{:05}",
                    hundred_thousandths / 100_000,
                    hundred_thousandths % 100_000
                )
                .as_str(),
            );

            assert_eq!(
                prices.price(ib_price).unwrap(),
                expected,
                "ib_price={ib_price}"
            );
        }
    }

    #[rstest]
    fn test_price_converter_does_not_round_crypto_pair() {
        let instrument = currency_pair("BTC", "USD", 2, "0.05");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(prices.price(100.03).unwrap(), Price::from("100.03"));
    }

    #[rstest]
    fn test_price_converter_does_not_round_equity() {
        let instrument = create_equity();
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(prices.precision(), 2);
        assert_eq!(prices.price(100.03).unwrap(), Price::from("100.03"));
    }

    #[rstest]
    fn test_price_converter_new_applies_precision_only() {
        let prices = IbPriceConverter::new(5);

        assert_eq!(prices.precision(), 5);
        assert_eq!(prices.price(1.12097).unwrap(), Price::from("1.12097"));
    }

    #[rstest]
    fn test_price_converter_rejects_non_finite_price() {
        let prices = IbPriceConverter::new(2);

        assert!(prices.price(f64::NAN).is_err());
    }

    #[rstest]
    fn test_ib_bar_to_nautilus_bar_rounds_fx_prices_to_increment() {
        let ib_bar = ibapi::market_data::historical::Bar {
            date: datetime!(2024-01-01 10:00:00 UTC).into(),
            open: 1.12097,
            high: 1.12103,
            low: 1.12091,
            close: 1.12098,
            volume: Some(0.0),
            wap: Some(0.0),
            count: Some(0),
        };
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
            AggregationSource::External,
        );

        let bar = ib_bar_to_nautilus_bar(
            &ib_bar,
            bar_type,
            IbPriceConverter::for_instrument(&instrument, 1),
            0,
        )
        .unwrap();

        assert_eq!(bar.open, Price::from("1.12095"));
        assert_eq!(bar.high, Price::from("1.12105"));
        assert_eq!(bar.low, Price::from("1.12090"));
        assert_eq!(bar.close, Price::from("1.12100"));
    }

    #[rstest]
    #[case(1.12098, "1.12095", "1.12100")]
    #[case(1.12099, "1.12095", "1.12100")]
    #[case(1.12097, "1.12095", "1.12100")]
    #[case(1.12095, "1.12095", "1.12095")]
    #[case(-1.12097, "-1.12100", "-1.12095")]
    fn test_price_converter_rounds_bid_down_and_ask_up(
        #[case] ib_price: f64,
        #[case] bid: &str,
        #[case] ask: &str,
    ) {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(prices.bid_price(ib_price).unwrap(), Price::from(bid));
        assert_eq!(prices.ask_price(ib_price).unwrap(), Price::from(ask));
    }

    #[rstest]
    fn test_price_converter_rounds_bid_down_and_ask_up_for_jpy_pair() {
        let instrument = currency_pair("USD", "JPY", 3, "0.005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(prices.bid_price(151.0049).unwrap(), Price::from("151.000"));
        assert_eq!(prices.ask_price(151.0001).unwrap(), Price::from("151.005"));
    }

    #[rstest]
    #[case(PriceType::Bid, "1.12095")]
    #[case(PriceType::Ask, "1.12100")]
    #[case(PriceType::Mid, "1.12095")]
    #[case(PriceType::Last, "1.12095")]
    fn test_price_converter_bar_price_follows_price_type(
        #[case] price_type: PriceType,
        #[case] expected: &str,
    ) {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(
            prices.bar_price(price_type, 1.12097).unwrap(),
            Price::from(expected)
        );
    }

    #[rstest]
    fn test_price_converter_bid_and_ask_do_not_round_equity() {
        let instrument = create_equity();
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        assert_eq!(prices.bid_price(100.03).unwrap(), Price::from("100.03"));
        assert_eq!(prices.ask_price(100.03).unwrap(), Price::from("100.03"));
    }

    #[rstest]
    #[case(PriceType::Bid, "1.12095", "1.12105", "1.12090", "1.12095")]
    #[case(PriceType::Ask, "1.12100", "1.12110", "1.12095", "1.12100")]
    fn test_ib_bar_to_nautilus_bar_rounds_fx_bid_and_ask_bars(
        #[case] price_type: PriceType,
        #[case] open: &str,
        #[case] high: &str,
        #[case] low: &str,
        #[case] close: &str,
    ) {
        let ib_bar = ibapi::market_data::historical::Bar {
            date: datetime!(2024-01-01 10:00:00 UTC).into(),
            open: 1.12097,
            high: 1.12109,
            low: 1.12091,
            close: 1.12096,
            volume: Some(0.0),
            wap: Some(0.0),
            count: Some(0),
        };
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Minute, price_type),
            AggregationSource::External,
        );

        let bar = ib_bar_to_nautilus_bar(
            &ib_bar,
            bar_type,
            IbPriceConverter::for_instrument(&instrument, 1),
            0,
        )
        .unwrap();

        assert_eq!(bar.open, Price::from(open));
        assert_eq!(bar.high, Price::from(high));
        assert_eq!(bar.low, Price::from(low));
        assert_eq!(bar.close, Price::from(close));
        assert!(bar.high >= bar.low);
    }

    #[rstest]
    #[case(425.25, "4.2525")]
    #[case(486.25, "4.8625")]
    #[case(-100.0, "-1.0000")]
    fn test_price_converter_divides_by_price_magnifier(
        #[case] ib_price: f64,
        #[case] expected: &str,
    ) {
        let prices = IbPriceConverter::new(4).with_price_magnifier(100);

        assert_eq!(prices.price(ib_price).unwrap(), Price::from(expected));
    }

    #[rstest]
    fn test_price_converter_converts_magnified_quarter_cent_steps_exactly() {
        let prices = IbPriceConverter::new(4).with_price_magnifier(100);

        // A quarter-cent step of 0.25 cents is 0.0025 in the contract's currency
        for n in 0_i64..=2000 {
            let ib_price = n as f64 * 0.25;
            let ten_thousandths = n * 25;
            let expected = Price::from(
                format!(
                    "{}.{:04}",
                    ten_thousandths / 10_000,
                    ten_thousandths % 10_000
                )
                .as_str(),
            );

            assert_eq!(
                prices.price(ib_price).unwrap(),
                expected,
                "ib_price={ib_price}"
            );
        }
    }

    #[rstest]
    #[case(0)]
    #[case(-5)]
    #[case(1)]
    fn test_price_converter_treats_magnifier_below_one_as_one(#[case] magnifier: i32) {
        let prices = IbPriceConverter::new(2).with_price_magnifier(magnifier);

        assert_eq!(prices.price(150.25).unwrap(), Price::from("150.25"));
    }

    #[rstest]
    fn test_price_converter_divides_before_rounding_fx_to_increment() {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 100);

        assert_eq!(prices.price(112.097).unwrap(), Price::from("1.12095"));
    }

    #[rstest]
    fn test_ib_bar_to_nautilus_bar_divides_magnified_prices() {
        let ib_bar = ibapi::market_data::historical::Bar {
            date: datetime!(2024-01-01 10:00:00 UTC).into(),
            open: 425.25,
            high: 430.0,
            low: 424.5,
            close: 428.5,
            volume: Some(10.0),
            wap: Some(0.0),
            count: Some(1),
        };
        let bar_type = BarType::new(
            create_test_instrument_id(),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );

        let bar = ib_bar_to_nautilus_bar(
            &ib_bar,
            bar_type,
            IbPriceConverter::new(4).with_price_magnifier(100),
            0,
        )
        .unwrap();

        assert_eq!(bar.open, Price::from("4.2525"));
        assert_eq!(bar.high, Price::from("4.3000"));
        assert_eq!(bar.low, Price::from("4.2450"));
        assert_eq!(bar.close, Price::from("4.2850"));
    }
}
