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

#![no_main]

include!("../../test_support/conversion.rs");

use common::{
    data_types::{AperiodicDataset, AperiodicFlow, AperiodicOhlcv, AperiodicRowSource},
    symbol::AperiodicInstrument,
};
use messages::{Frame, RowIdentity, parse_row};
use nautilus_core::{UnixNanos, datetime::NANOSECONDS_IN_MINUTE};
use nautilus_live::fuzz::fuzz_target;
use nautilus_model::data::{CustomData, HasTsInit};
use serde_json::{Value, json};

fuzz_target!(|bytes: &[u8]| {
    let receipt = UnixNanos::from(1_785_628_930_000_000_000);
    let (input, expected) = structured_json(bytes);
    let first = decode_json(&input, receipt);
    assert_eq!(first, decode_json(&input, receipt));
    assert_eq!(outcome(&first), expected);
    if let Ok(Some((dataset, open, row))) = first {
        assert_eq!(
            row.data_type,
            dataset.data_type(AperiodicInstrument::BinanceBtcUsdt)
        );
        assert!(open.as_u64().is_multiple_of(NANOSECONDS_IN_MINUTE));
        assert_eq!(
            row.data.ts_event().as_u64(),
            open.as_u64() + NANOSECONDS_IN_MINUTE
        );
        assert_eq!(row.ts_init(), receipt);
        assert!(row.data.ts_event().as_u64() <= receipt.as_u64() + 5_000_000_000);
        let payload = match dataset {
            AperiodicDataset::Ohlcv => {
                serde_json::to_value(row.data.as_any().downcast_ref::<AperiodicOhlcv>().unwrap())
            }
            AperiodicDataset::Flow => {
                serde_json::to_value(row.data.as_any().downcast_ref::<AperiodicFlow>().unwrap())
            }
            _ => unreachable!("fixture uses the original candle and flow datasets"),
        }
        .unwrap();
        assert_eq!(payload["instrument_id"], "BTCUSDT-PERP.BINANCE");
        assert!(
            payload
                .as_object()
                .unwrap()
                .iter()
                .all(|(key, value)| key == "flow_toxicity_score" || !value.is_null())
        );
    }
});

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Accepted,
    Ignored,
    Rejected,
}

fn structured_json(bytes: &[u8]) -> (Vec<u8>, Outcome) {
    let control = bytes.first().copied().unwrap_or_default();
    let (dataset, index) = if control & 1 == 0 {
        (AperiodicDataset::Ohlcv, 4)
    } else {
        (AperiodicDataset::Flow, 8)
    };

    let mut frames: Vec<Value> =
        serde_json::from_str(include_str!("../../test_data/stream.json")).unwrap();
    let mut frame = frames.swap_remove(index);
    let data = frame["data"].as_object_mut().unwrap();
    let variant = bytes.get(1).copied().unwrap_or_default();

    let expected = match (control >> 1) % 8 {
        0 => Outcome::Accepted,
        1 => {
            let time = [-1, 1, i64::MAX][usize::from(variant % 3)];
            data.insert("time".to_string(), json!(time));
            Outcome::Rejected
        }
        2 => {
            data.insert("day".to_string(), json!("1970-01-01"));
            Outcome::Rejected
        }
        3 => {
            data.insert("exchange".to_string(), json!(u16::MAX));
            Outcome::Ignored
        }
        4 => {
            data.remove(if dataset == AperiodicDataset::Ohlcv {
                "close"
            } else {
                "taker_buy_count"
            });

            Outcome::Rejected
        }
        5 => {
            let number = [0.0, 0.001, 101.25, 999_999.5][usize::from(variant % 4)];
            data.insert(
                if dataset == AperiodicDataset::Ohlcv {
                    "open"
                } else {
                    "flow_entropy"
                }
                .to_string(),
                json!(number),
            );

            Outcome::Accepted
        }
        6 => {
            data.insert("symbol".to_string(), json!("perpetual-ETH-USDT:USDT"));
            Outcome::Ignored
        }
        _ => {
            data.clear();
            Outcome::Rejected
        }
    };

    (serde_json::to_vec(&frame).unwrap(), expected)
}

fn decode_json(
    bytes: &[u8],
    receipt: UnixNanos,
) -> Result<Option<(AperiodicDataset, UnixNanos, CustomData)>, String> {
    let frame: Frame<'_> = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;

    let (Some(channel), Some(data)) = (frame.channel, frame.data) else {
        return Ok(None);
    };

    let identity: RowIdentity<'_> = serde_json::from_str(data.get()).map_err(|e| e.to_string())?;

    let Some(series) = identity.series(channel).map_err(|e| e.to_string())? else {
        return Ok(None);
    };

    if series.legacy_instrument().is_none() {
        return Ok(None);
    }

    let (open, row) = parse_row(&series, &identity, data, receipt, AperiodicRowSource::Live)
        .map_err(|e| e.to_string())?;
    Ok(Some((series.dataset, open, row)))
}

fn outcome(result: &Result<Option<(AperiodicDataset, UnixNanos, CustomData)>, String>) -> Outcome {
    match result {
        Ok(Some(_)) => Outcome::Accepted,
        Ok(None) => Outcome::Ignored,
        Err(_) => Outcome::Rejected,
    }
}
