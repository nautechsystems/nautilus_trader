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

//! Wire frames for the closed, arrival-clock market data stream.

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use jiff::civil::Date;
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_model::data::{CustomData, CustomDataTrait};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use serde_json::value::RawValue;

use crate::common::{
    data_types::{
        AperiodicAggregate, AperiodicDataset, AperiodicFlow, AperiodicOhlcv, AperiodicRowSource,
        AperiodicValue, interval_close, interval_open, utc_date,
    },
    fields::{FieldKind, SLIPPAGE_MEAN},
    series::{AperiodicChannel, AperiodicClock, AperiodicSeries, exchange_by_id},
    symbol::AperiodicInstrument,
};

pub(super) const INSTRUMENT: AperiodicInstrument = AperiodicInstrument::BinanceBtcUsdt;
pub(super) const MAX_CLOCK_SKEW: DurationNanos = DurationNanos::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Operation {
    Subscribe,
    Unsubscribe,
}

#[derive(Serialize)]
pub(super) struct Command<'a> {
    pub op: Operation,
    pub id: &'a str,
    pub channels: Vec<ChannelFilter<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum ChannelFilter<'a> {
    Name(String),
    Filter(Filter<'a>),
}

#[derive(Serialize)]
pub(super) struct Filter<'a> {
    dataset: &'static str,
    exchange: &'static str,
    interval: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbols: Option<[&'a str; 1]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<u64>,
}

impl<'a> Filter<'a> {
    pub(super) fn new(
        channel: AperiodicChannel,
        symbol: Option<&'a str>,
        since: Option<u64>,
    ) -> Self {
        Self {
            dataset: channel.dataset.name(),
            exchange: channel.exchange,
            interval: channel.interval.as_str(),
            symbols: symbol.map(|symbol| [symbol]),
            since,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Frame<'a> {
    pub op: Option<ServerOp>,
    pub id: Option<&'a str>,
    #[serde(default)]
    pub channels: Vec<&'a str>,
    pub channel: Option<&'a str>,
    #[serde(default, borrow)]
    pub rejected: Vec<Rejected<'a>>,
    #[serde(default)]
    pub snapshot: bool,
    #[serde(default)]
    pub replay: bool,
    pub data: Option<&'a RawValue>,
    pub code: Option<&'a str>,
    pub time: Option<u64>,
    #[serde(default)]
    pub delay_ms: BTreeMap<&'a str, u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ServerOp {
    Subscribed,
    Unsubscribed,
    Error,
    Heartbeat,
    Replayed,
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ReplayCoverage {
    pub from: Option<u64>,
    pub to: Option<u64>,
    pub bars: Option<u64>,
    pub rows: Option<u64>,
    #[serde(default)]
    pub missing: Vec<u64>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub unavailable: bool,
}

#[derive(Deserialize)]
pub(super) struct Rejected<'a> {
    pub channel: &'a str,
    pub code: Option<&'a str>,
}

#[derive(Deserialize)]
pub(super) struct RowIdentity<'a> {
    exchange: u16,
    #[serde(borrow)]
    symbol: Cow<'a, str>,
    interval: &'a str,
    timestamp_type: &'a str,
    time: i64,
    day: &'a str,
}

impl RowIdentity<'_> {
    pub(super) fn series(&self, channel: &str) -> anyhow::Result<Option<AperiodicSeries>> {
        let mut parts = channel.splitn(3, '.');

        let (Some(dataset), Some(exchange), Some(interval)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Ok(None);
        };

        let Some(wire_exchange) = exchange_by_id(self.exchange) else {
            return Ok(None);
        };

        if exchange != wire_exchange
            || interval != self.interval
            || self.timestamp_type != AperiodicClock::Arrival.as_str()
        {
            return Ok(None);
        }

        let series = AperiodicSeries::new(
            dataset.parse()?,
            exchange,
            &self.symbol,
            interval.parse()?,
            AperiodicClock::Arrival,
        )?;

        Ok(Some(series))
    }
}

pub(super) fn parse_row(
    series: &AperiodicSeries,
    identity: &RowIdentity<'_>,
    data: &RawValue,
    receipt: UnixNanos,
    source: AperiodicRowSource,
) -> anyhow::Result<(UnixNanos, CustomData)> {
    let open = interval_open(identity.time, series.interval)?;
    anyhow::ensure!(
        identity.day.parse::<Date>()? == utc_date(open),
        "Aperiodic row day disagrees with interval open"
    );
    let close = interval_close(open, series.interval)?;
    anyhow::ensure!(
        close.saturating_duration_since(receipt) <= MAX_CLOCK_SKEW,
        "Aperiodic interval close exceeds clock skew tolerance"
    );

    let row: Arc<dyn CustomDataTrait> = match (series.legacy_instrument(), series.dataset) {
        (Some(_), AperiodicDataset::Ohlcv) => Arc::new(
            serde_json::from_str::<OhlcvRow>(data.get())?.into_data(close, receipt, source),
        ),
        (Some(_), AperiodicDataset::Flow) => {
            Arc::new(serde_json::from_str::<FlowRow>(data.get())?.into_data(close, receipt, source))
        }
        _ => Arc::new(AperiodicAggregate {
            instrument_id: series.instrument_id(),
            fields: aggregate_fields(series, data)?,
            ts_open: open,
            ts_event: close,
            ts_init: receipt,
            source,
        }),
    };

    Ok((open, CustomData::new(row, series.data_type())))
}

fn aggregate_fields(
    series: &AperiodicSeries,
    data: &RawValue,
) -> anyhow::Result<BTreeMap<String, Option<AperiodicValue>>> {
    let dataset = series.dataset;
    let values = serde_json::from_str::<BTreeMap<&str, &RawValue>>(data.get())?;
    let mut fields = BTreeMap::new();

    for field in dataset.fields().iter().filter(|field| !field.archive_only) {
        if let Some(raw) = values.get(field.name) {
            let value = match aggregate_value(field.kind, raw) {
                Err(_)
                    if dataset == AperiodicDataset::Slippage
                        && field.name == SLIPPAGE_MEAN
                        && matches!(raw.get().as_bytes().first(), Some(b'-' | b'0'..=b'9')) =>
                {
                    log::warn!(
                        "Aperiodic field cannot be represented exactly as Decimal, treating as null \
                         (dataset={}, exchange={}, symbol={}, interval={}, field={})",
                        dataset.name(),
                        series.exchange,
                        series.symbol,
                        series.interval.as_str(),
                        field.name,
                    );
                    None
                }
                result => result?,
            };

            fields.insert(field.name.to_string(), value);
        }
    }

    if dataset == AperiodicDataset::OpenInterest
        && let Some(raw) = values.get("open_interest_contracts")
    {
        fields.insert(
            "open_interest_contracts".to_string(),
            aggregate_value(FieldKind::Decimal64, raw)?,
        );
    }

    anyhow::ensure!(!fields.is_empty(), "Empty Aperiodic aggregate row");
    Ok(fields)
}

fn aggregate_value(kind: FieldKind, raw: &RawValue) -> anyhow::Result<Option<AperiodicValue>> {
    if raw.get() == "null" {
        return Ok(None);
    }

    let value = match kind {
        FieldKind::Decimal32 | FieldKind::Decimal64 => {
            let value = serde_json::from_str::<ExactDecimal>(raw.get())?;
            AperiodicValue::Decimal(value.0)
        }
        FieldKind::Int32 | FieldKind::Int64 => {
            AperiodicValue::Integer(serde_json::from_str(raw.get())?)
        }
        FieldKind::Float32 | FieldKind::Float64 => {
            AperiodicValue::Float(serde_json::from_str(raw.get())?)
        }
    };

    Ok(Some(value))
}

#[derive(Deserialize)]
struct ExactDecimal(#[serde(deserialize_with = "decimal")] Decimal);

fn decimal<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
    let raw = <&RawValue>::deserialize(deserializer)?;
    let token = raw.get();
    let parsed = if let Some((coefficient, exponent)) = token.split_once(['e', 'E']) {
        scientific_decimal(coefficient, exponent)
    } else {
        let fixed = if token.contains('.') {
            token.trim_end_matches('0').trim_end_matches('.')
        } else {
            token
        };

        Decimal::from_str_exact(fixed).ok()
    };

    parsed.ok_or_else(|| D::Error::custom("invalid exact decimal number"))
}

fn scientific_decimal(coefficient: &str, exponent: &str) -> Option<Decimal> {
    let unsigned = coefficient.strip_prefix('-').unwrap_or(coefficient);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0').trim_end_matches('0');
    if significant.is_empty() {
        return Some(Decimal::ZERO);
    }

    let mantissa: i128 = significant.parse().ok()?;
    let trailing = digits.len() - digits.trim_end_matches('0').len();
    let scale = i64::try_from(fraction.len()).ok()?
        - i64::from(exponent.parse::<i32>().ok()?)
        - i64::try_from(trailing).ok()?;

    let mantissa = if scale < 0 {
        mantissa.checked_mul(10_i128.checked_pow(u32::try_from(-scale).ok()?)?)?
    } else {
        mantissa
    };

    let mantissa = if coefficient.starts_with('-') {
        -mantissa
    } else {
        mantissa
    };

    Decimal::try_from_i128_with_scale(mantissa, u32::try_from(scale.max(0)).ok()?).ok()
}

macro_rules! live_row {
    ($wire:ident, $data:ident { $($(#[$attr:meta])* $field:ident: $kind:ty),+ $(,)? }) => {
        #[derive(Deserialize)]
        struct $wire {
            $($(#[$attr])* $field: $kind),+
        }

        impl $wire {
            fn into_data(
                self,
                ts_event: UnixNanos,
                ts_init: UnixNanos,
                source: AperiodicRowSource,
            ) -> $data {
                $data {
                    instrument_id: INSTRUMENT.instrument_id(),
                    $($field: self.$field,)+
                    ts_event,
                    ts_init,
                    source,
                }
            }
        }
    };
}

live_row!(
    OhlcvRow,
    AperiodicOhlcv {
        #[serde(deserialize_with = "decimal")]
        open: Decimal,
        #[serde(deserialize_with = "decimal")]
        high: Decimal,
        #[serde(deserialize_with = "decimal")]
        low: Decimal,
        #[serde(deserialize_with = "decimal")]
        close: Decimal,
        #[serde(deserialize_with = "decimal")]
        volume: Decimal,
        #[serde(deserialize_with = "decimal")]
        volume_notional: Decimal,
    }
);

live_row!(FlowRow, AperiodicFlow {
    #[serde(deserialize_with = "decimal")]
    taker_buy_volume: Decimal,
    #[serde(deserialize_with = "decimal")]
    taker_sell_volume: Decimal,
    taker_buy_count: u32,
    taker_sell_count: u32,
    #[serde(deserialize_with = "decimal")]
    volume_delta: Decimal,
    #[serde(deserialize_with = "decimal")]
    volume_delta_notional: Decimal,
    flow_entropy: f64,
    flow_toxicity_score: Option<f64>,
    taker_buy_sell_ratio: f64,
    taker_buy_sell_count_ratio: f64,
    taker_buy_sell_percentage: f64,
    taker_buy_sell_count_percentage: f64,
    #[serde(deserialize_with = "decimal")]
    taker_buy_small_order_volume: Decimal,
    taker_buy_small_order_count: u32,
    #[serde(deserialize_with = "decimal")]
    taker_buy_medium_order_volume: Decimal,
    taker_buy_medium_order_count: u32,
    #[serde(deserialize_with = "decimal")]
    taker_buy_large_order_volume: Decimal,
    taker_buy_large_order_count: u32,
    #[serde(deserialize_with = "decimal")]
    taker_sell_small_order_volume: Decimal,
    taker_sell_small_order_count: u32,
    #[serde(deserialize_with = "decimal")]
    taker_sell_medium_order_volume: Decimal,
    taker_sell_medium_order_count: u32,
    #[serde(deserialize_with = "decimal")]
    taker_sell_large_order_volume: Decimal,
    taker_sell_large_order_count: u32,
    taker_buy_small_order_percentage: f64,
    taker_buy_medium_order_percentage: f64,
    taker_buy_large_order_percentage: f64,
    taker_sell_small_order_percentage: f64,
    taker_sell_medium_order_percentage: f64,
    taker_sell_large_order_percentage: f64,
    taker_buy_small_order_count_percentage: f64,
    taker_buy_medium_order_count_percentage: f64,
    taker_buy_large_order_count_percentage: f64,
    taker_sell_small_order_count_percentage: f64,
    taker_sell_medium_order_count_percentage: f64,
    taker_sell_large_order_count_percentage: f64,
});

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[derive(Deserialize)]
    struct ExactDecimal(#[serde(deserialize_with = "decimal")] Decimal);

    #[rstest]
    #[case::utf8("perpetual-\u{5e01}\u{5b89}\u{4eba}\u{751f}-USDT:USDT")]
    #[case::escaped(r"perpetual-\u5e01\u5b89\u4eba\u751f-USDT:USDT")]
    fn test_row_identity_decodes_atlas_symbol(#[case] wire_symbol: &str) {
        let frames: Vec<Frame<'_>> =
            serde_json::from_str(include_str!("../../test_data/stream.json")).unwrap();
        let frame = &frames[4];
        let row = frame
            .data
            .unwrap()
            .get()
            .replace("perpetual-BTC-USDT:USDT", wire_symbol);
        let identity: RowIdentity<'_> = serde_json::from_str(&row).unwrap();
        let series = identity.series(frame.channel.unwrap()).unwrap().unwrap();
        let expected = AperiodicSeries::new(
            AperiodicDataset::Ohlcv,
            "binance-futures",
            "perpetual-\u{5e01}\u{5b89}\u{4eba}\u{751f}-USDT:USDT",
            "1m".parse().unwrap(),
            AperiodicClock::Arrival,
        )
        .unwrap();

        assert_eq!(series, expected);
    }

    #[rstest]
    #[case::within_tolerance(5, true)]
    #[case::beyond_tolerance(6, false)]
    fn test_closed_row_clock_skew_keeps_receipt_time(
        #[case] skew_secs: u64,
        #[case] accepted: bool,
    ) {
        use nautilus_model::data::HasTsInit;

        let frames: Vec<Frame<'_>> =
            serde_json::from_str(include_str!("../../test_data/stream.json")).unwrap();
        let data = frames[4].data.unwrap();
        let close = UnixNanos::from(1_785_628_920_000_000_000);
        let receipt = close.saturating_sub(DurationNanos::from_secs(skew_secs));
        let identity: RowIdentity<'_> = serde_json::from_str(data.get()).unwrap();
        let series = AperiodicSeries::from_instrument(AperiodicDataset::Ohlcv, INSTRUMENT);
        let parsed =
            parse_row(&series, &identity, data, receipt, AperiodicRowSource::Live).map(Some);

        if accepted {
            let (_, row) = parsed.unwrap().unwrap();
            assert_eq!(row.data.ts_event(), close);
            assert_eq!(row.ts_init(), receipt);
        } else {
            assert_eq!(
                parsed.unwrap_err().to_string(),
                "Aperiodic interval close exceeds clock skew tolerance"
            );
        }
    }

    #[rstest]
    #[case::quoted_slippage_mean(
        AperiodicDataset::Slippage,
        SLIPPAGE_MEAN,
        r#""1e-29""#,
        "invalid exact decimal number"
    )]
    #[case::slippage_sibling_overflow(
        AperiodicDataset::Slippage,
        "slippage_bps_mean",
        "1e400",
        "number out of range"
    )]
    #[case::basis_precision(
        AperiodicDataset::Basis,
        "basis",
        "1e-29",
        "invalid exact decimal number"
    )]
    fn test_aggregate_fields_rejects_errors_outside_slippage_fallback(
        #[case] dataset: AperiodicDataset,
        #[case] field: &str,
        #[case] token: &str,
        #[case] expected_error: &str,
    ) {
        let series = AperiodicSeries::from_instrument(dataset, INSTRUMENT);
        let token: &RawValue = serde_json::from_str(token).unwrap();
        let fields = BTreeMap::from([(field, token)]);
        let data = serde_json::value::to_raw_value(&fields).unwrap();

        let e = aggregate_fields(&series, &data).unwrap_err();
        assert!(e.to_string().starts_with(expected_error), "{e}");
    }

    #[rstest]
    #[case("1.00000000000000000000000000000", Some("1"))]
    #[case("1.0e-28", Some("0.0000000000000000000000000001"))]
    #[case("0.1e29", Some("10000000000000000000000000000"))]
    #[case("-1.234E+2", Some("-123.4"))]
    #[case("1e-29", None)]
    #[case("8e28", None)]
    #[case(r#""1e2""#, None)]
    fn test_exact_decimal_token(#[case] token: &str, #[case] expected: Option<&str>) {
        let parsed = serde_json::from_str::<ExactDecimal>(token)
            .ok()
            .map(|value| value.0.to_string());
        assert_eq!(parsed.as_deref(), expected);
    }
}
