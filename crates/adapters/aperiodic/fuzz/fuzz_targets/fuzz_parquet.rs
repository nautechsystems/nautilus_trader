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

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use arrow::{
    array::{ArrayRef, Float32Array, Float64Array, TimestampMicrosecondArray},
    record_batch::RecordBatch,
};
use bytes::Bytes;
use common::{data_types::AperiodicDataset, symbol::AperiodicInstrument};
use loaders::{HistoryRange, HistoryRows, Partition};
use nautilus_common::live::dst::time::Instant;
use nautilus_core::{UnixNanos, datetime::NANOSECONDS_IN_MINUTE};
use nautilus_live::fuzz::fuzz_target;
use serde_json::Value;

use crate::parquet::{RowFormat, decode};

const OPEN_US: i64 = 1_785_542_400_000_000;
const MINUTE_US: i64 = 60_000_000;
const DAY_US: i64 = 1_440 * MINUTE_US;
const ROW_BUDGET: usize = 2;
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
});

fuzz_target!(|data: &[u8]| {
    if let Some(input) = CandleInput::from_bytes(data) {
        let bytes = input.parquet();
        let result = convert(bytes.clone(), AperiodicDataset::Ohlcv);
        assert_eq!(result, convert(bytes, AperiodicDataset::Ohlcv));
        input.check(result);
    }
});

#[allow(
    clippy::panic_in_result_fn,
    reason = "fuzz assertions define crash invariants"
)]
fn convert(bytes: Bytes, dataset: AperiodicDataset) -> Result<Vec<(UnixNanos, Value)>, String> {
    let date = "2026-08-01".parse().unwrap();

    let partition = Partition {
        first: date,
        last: date,
    };

    let start = "2026-08-01T00:00:00Z".parse().unwrap();
    let end = "2026-08-02T00:00:00Z".parse().unwrap();
    let range = HistoryRange::new(start, end).unwrap();
    let mut rows_left = ROW_BUDGET;
    let mut rows = HistoryRows::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let instrument_id = AperiodicInstrument::BinanceBtcUsdt.instrument_id();
    let result = RUNTIME.block_on(decode(
        bytes,
        match dataset {
            AperiodicDataset::Ohlcv => RowFormat::Ohlcv(instrument_id),
            AperiodicDataset::Flow => RowFormat::Flow(instrument_id),
            _ => unreachable!(),
        },
        partition,
        range,
        deadline,
        &mut rows_left,
        &mut rows,
    ));

    assert!(rows_left <= ROW_BUDGET);
    assert!(rows.len() <= ROW_BUDGET - rows_left);
    result.map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(close, payload)| {
            assert_eq!(payload.ts_event(), close);
            assert_eq!(payload.ts_init(), close);
            assert!(close.as_u64().is_multiple_of(NANOSECONDS_IN_MINUTE));
            assert!(close > start && close <= end);
            let payload: Value = serde_json::from_str(&payload.to_json().unwrap()).unwrap();
            assert_eq!(payload["instrument_id"], "BTCUSDT-PERP.BINANCE");
            assert!(
                payload
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(key, value)| key == "flow_toxicity_score" || !value.is_null())
            );
            (close, payload)
        })
        .collect())
}

struct CandleInput {
    open: i64,
    price: f64,
    volume: f32,
    count: usize,
    require_success: bool,
}

impl CandleInput {
    fn from_bytes(data: &[u8]) -> Option<Self> {
        let (&control, data) = data.split_first()?;
        if control & 0x80 != 0 {
            return Some(Self {
                open: OPEN_US,
                price: 101.25,
                volume: 9.25,
                count: 1,
                require_success: true,
            });
        }

        let open = match control & 3 {
            0 => OPEN_US,
            1 => OPEN_US + 1,
            2 => -1,
            _ => i64::from_le_bytes(data.get(..8)?.try_into().ok()?),
        };

        Some(Self {
            open,
            price: f64::from_le_bytes(data.get(8..16)?.try_into().ok()?),
            volume: f32::from_le_bytes(data.get(16..20)?.try_into().ok()?),
            count: usize::from((control >> 2) % 4),
            require_success: false,
        })
    }

    fn check(&self, result: Result<Vec<(UnixNanos, Value)>, String>) {
        if self.require_success {
            assert!(result.is_ok(), "Representable Parquet row must decode");
        }

        if self.count == 0 {
            assert!(result.unwrap().is_empty());
        } else if self.count > ROW_BUDGET {
            assert_eq!(result.unwrap_err(), "Aperiodic Parquet row limit exceeded");
        } else if !(OPEN_US..OPEN_US + DAY_US).contains(&self.open)
            || self.open % MINUTE_US != 0
            || !self.price.is_finite()
            || !self.volume.is_finite()
        {
            assert!(result.is_err());
        } else if let Ok(rows) = result {
            let [(close, payload)] = rows.as_slice() else {
                panic!("Expected one unique minute");
            };

            assert_eq!(
                close.as_u64(),
                u64::try_from(self.open + MINUTE_US).unwrap() * 1_000
            );
            let price = payload["open"].as_str().unwrap().parse::<f64>().unwrap();
            let volume = payload["volume"].as_str().unwrap().parse::<f32>().unwrap();
            assert_eq!(price, self.price);
            assert_eq!(volume, self.volume);
        }
    }

    fn parquet(&self) -> Bytes {
        let n = self.count;

        let columns = [
            (
                "time",
                Arc::new(TimestampMicrosecondArray::from(vec![self.open; n])) as ArrayRef,
            ),
            (
                "open",
                Arc::new(Float64Array::from(vec![self.price; n])) as ArrayRef,
            ),
            (
                "high",
                Arc::new(Float64Array::from(vec![104.0; n])) as ArrayRef,
            ),
            (
                "low",
                Arc::new(Float64Array::from(vec![99.0; n])) as ArrayRef,
            ),
            (
                "close",
                Arc::new(Float64Array::from(vec![102.0; n])) as ArrayRef,
            ),
            (
                "volume",
                Arc::new(Float32Array::from(vec![self.volume; n])) as ArrayRef,
            ),
            (
                "volume_notional",
                Arc::new(Float32Array::from(vec![100.0; n])) as ArrayRef,
            ),
        ];

        let batch = RecordBatch::try_from_iter(columns).unwrap();
        let mut writer =
            ::parquet::arrow::ArrowWriter::try_new(Vec::new(), batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        Bytes::from(writer.into_inner().unwrap())
    }
}
