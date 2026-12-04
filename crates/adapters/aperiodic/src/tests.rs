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

use std::collections::BTreeMap;

use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json, value::RawValue};

const OPEN_MS: u64 = 1_785_628_800_000;
const OPEN_US: u64 = OPEN_MS * 1_000;
const MINUTE_US: u64 = 60_000_000;
const STREAM_FRAMES: &str = include_str!("../test_data/stream.json");

#[rstest]
fn test_rest_listing_partition_identity() {
    let listing: Value =
        serde_json::from_str(include_str!("../test_data/rest_listing.json")).unwrap();

    assert_eq!(
        listing,
        json!({
            "files": [
                {"year": 2026, "month": 7, "url": "https://example.invalid/2026-07.parquet"},
                {"year": 2026, "month": 8, "day": 1, "url": "https://example.invalid/2026-08-01.parquet"},
            ],
            "expires_at": "2026-08-02T10:00:00.000Z",
        }),
    );
}

#[rstest]
fn test_stream_control_frames() {
    let frames: Vec<Value> = serde_json::from_str(STREAM_FRAMES).unwrap();
    let channels = ["ohlcv.binance-futures.1m", "flow.binance-futures.1m"];

    assert_eq!(
        frames[0],
        json!({"op": "subscribed", "id": "contract-replay", "channels": channels, "rejected": []}),
    );
    assert_eq!(
        frames[9],
        json!({"op": "heartbeat", "time": OPEN_MS + 121_000})
    );
    assert_eq!(
        frames[10],
        json!({"op": "unsubscribed", "id": "contract-stop", "channels": channels, "rejected": []}),
    );
}

#[rstest]
#[case("ohlcv")]
#[case("flow")]
fn test_stream_row_and_replay_units(#[case] dataset: &str) {
    let channel = format!("{dataset}.binance-futures.1m");
    let channel_token = serde_json::to_string(&channel).unwrap();
    let frames = stream_frames();

    let channel_frames: Vec<_> = frames
        .iter()
        .filter(|frame| {
            frame
                .get("channel")
                .is_some_and(|value| value.get() == channel_token)
        })
        .collect();

    let [snapshot, replay, replayed, live]: [_; 4] = channel_frames.try_into().unwrap();
    let snapshot_row = row_tokens(snapshot["data"]);
    let [replay_row]: [&RawValue; 1] = serde_json::from_str(replay["data"].get()).unwrap();
    let replay_row = row_tokens(replay_row);
    let live_row = row_tokens(live["data"]);
    let replayed = serde_json::to_value(replayed).unwrap();
    let fields: Value =
        serde_json::from_str(include_str!("../test_data/parquet_schema.json")).unwrap();
    let fields = fields[dataset].as_object().unwrap();

    assert_eq!(snapshot["snapshot"].get(), "true");
    assert_eq!(replay["replay"].get(), "true");
    assert_eq!(replay["time"].get(), OPEN_MS.to_string());
    assert_eq!(replay_row, snapshot_row);
    assert_eq!(
        replayed,
        json!({
            "op": "replayed",
            "id": "contract-replay",
            "channel": channel,
            "from": OPEN_MS,
            "to": OPEN_MS,
            "bars": 1,
            "rows": 1,
            "missing": [],
            "truncated": false,
        }),
    );

    for (row, open_us) in [(snapshot_row, OPEN_US), (live_row, OPEN_US + MINUTE_US)] {
        assert_eq!(row.len(), fields.len() + 5);
        assert!(fields.keys().all(|name| row.contains_key(name.as_str())));
        assert_eq!(row["time"], open_us.to_string());
        assert_eq!(row["exchange"], "11");
        assert_eq!(row["symbol"], r#""perpetual-BTC-USDT:USDT""#);
        assert_eq!(row["interval"], r#""1m""#);
        assert_eq!(row["timestamp_type"], r#""true""#);
        assert_eq!(row["day"], r#""2026-08-02""#);
    }
}

#[rstest]
#[case("ohlcv", 7)]
#[case("flow", 37)]
fn test_parquet_column_types(#[case] dataset: &str, #[case] columns: usize) {
    let schema: Value =
        serde_json::from_str(include_str!("../test_data/parquet_schema.json")).unwrap();
    let fields = schema[dataset].as_object().unwrap();

    assert_eq!(fields.len(), columns);

    for (name, field_type) in fields {
        let expected = match name.as_str() {
            "time" => "timestamp[us]",
            "open" | "high" | "low" | "close" => "float64",
            name if name.ends_with("_count") => "int32",
            _ => "float32",
        };

        assert_eq!(field_type, expected, "{name}");
    }
}

#[rstest]
fn test_stream_preserves_null_toxicity_and_quote_notional() {
    let frames = stream_frames();
    let [candles, flow, live_flow] = [1, 5, 8].map(|index| row_tokens(frames[index]["data"]));

    let [buy, sell, notional, delta] = [
        flow["taker_buy_volume"],
        flow["taker_sell_volume"],
        candles["volume_notional"],
        flow["volume_delta_notional"],
    ]
    .map(|value| Decimal::from_str_exact(value).unwrap());

    assert_eq!(candles["time"], flow["time"]);
    assert_eq!(flow["flow_toxicity_score"], "null");
    assert_eq!(live_flow["flow_toxicity_score"], "-0.625");
    assert_eq!(buy + sell, notional);
    assert_eq!(buy - sell, delta);
}

#[rstest]
#[case("101.10000000000000000001")]
#[case("0.100000001490116119384765625")]
#[case("0.0000000000000000000000000001")]
#[case("79228162514264337593543950335")]
fn test_exact_synthetic_json_decimal(#[case] token: &str) {
    let raw: &RawValue = serde_json::from_str(token).unwrap();
    let value = Decimal::from_str_exact(raw.get()).unwrap();

    assert_eq!(value.to_string(), token);
}

#[rstest]
#[case("null")]
#[case(r#""101.1""#)]
#[case("true")]
#[case("0.00000000000000000000000000001")]
#[case("79228162514264337593543950336")]
fn test_invalid_or_unrepresentable_synthetic_json_decimal(#[case] token: &str) {
    let raw: &RawValue = serde_json::from_str(token).unwrap();

    assert!(Decimal::from_str_exact(raw.get()).is_err(), "{token}");
}

#[rstest]
fn test_float32_preserves_the_stored_qty() {
    let grid_values = ["40000.003", "40000.004", "40000.005"];
    let stored = grid_values.map(|qty| qty.parse::<f32>().unwrap().to_bits());

    assert_eq!(stored, [40_000.004_f32.to_bits(); 3]);
    assert_eq!(
        Decimal::from_f32_retain(f32::from_bits(stored[0]))
            .unwrap()
            .to_string(),
        "40000.00390625",
    );
    assert_eq!(
        Decimal::from_f32_retain(0.1_f32).unwrap().to_string(),
        "0.100000001490116119384765625",
    );
}

#[rstest]
fn test_float32_size_increment_exceeds_exact_decimal_scale() {
    let stored = 0.001_f32;
    let exact = "0.001000000047497451305389404296875";
    let rounded = Decimal::from_f32_retain(stored).unwrap();
    let round_trip = rounded.to_string().parse::<f32>().unwrap();

    assert_eq!(
        Decimal::from_str_exact(exact),
        Err(rust_decimal::Error::Underflow)
    );
    assert_eq!(round_trip.to_bits(), stored.to_bits());
}

#[rstest]
#[case(f32::NAN)]
#[case(f32::INFINITY)]
#[case(f32::MAX)]
fn test_non_finite_or_unrepresentable_float32(#[case] stored: f32) {
    assert_eq!(Decimal::from_f32_retain(stored), None);
}

fn stream_frames() -> Vec<BTreeMap<&'static str, &'static RawValue>> {
    serde_json::from_str(STREAM_FRAMES).unwrap()
}

fn row_tokens(row: &RawValue) -> BTreeMap<&str, &str> {
    let fields: BTreeMap<&str, &RawValue> = serde_json::from_str(row.get()).unwrap();

    fields
        .into_iter()
        .map(|(name, value)| (name, value.get()))
        .collect()
}
