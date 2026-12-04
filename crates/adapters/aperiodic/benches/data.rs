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

include!("../test_support/conversion.rs");

use std::{hint::black_box, sync::Arc, time::Duration};

use ::parquet::basic::{Compression, ZstdLevel};
use arrow::{
    array::{ArrayRef, Float32Array, Float64Array, Int32Array, TimestampMicrosecondArray},
    record_batch::RecordBatch,
};
use bytes::Bytes;
use common::{
    data_types::{AperiodicDataset, AperiodicRowSource},
    symbol::AperiodicInstrument,
};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use loaders::{HistoryRange, HistoryRows, Partition};
use messages::{Frame, RowIdentity, parse_row};
use nautilus_common::live::dst::time::Instant;
use nautilus_core::UnixNanos;
use rust_decimal::Decimal;
use serde_json::{Value, value::RawValue};

use crate::parquet::{RowFormat, decode};

const INSTRUMENT: AperiodicInstrument = AperiodicInstrument::BinanceBtcUsdt;
const MINUTE_US: i64 = 60_000_000;
const DAY_ROWS: usize = 1_440;

fn bench_inbound(c: &mut Criterion) {
    let fixtures: Vec<&RawValue> =
        serde_json::from_str(include_str!("../test_data/stream.json")).unwrap();
    let schema: Value =
        serde_json::from_str(include_str!("../test_data/parquet_schema.json")).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let receipt = "2026-08-03T00:00:00Z".parse().unwrap();

    for (dataset, index) in [(AperiodicDataset::Ohlcv, 4), (AperiodicDataset::Flow, 8)] {
        let fixture = fixtures[index].get();
        let mut group = c.benchmark_group(dataset.name());
        group.throughput(Throughput::Elements(1));
        let dataset_channel =
            common::series::AperiodicSeries::from_instrument(dataset, INSTRUMENT).channel();
        let dataset_channel = dataset_channel.as_str();
        group.bench_function("websocket_row", |b| {
            b.iter(|| {
                let frame: Frame<'_> = serde_json::from_str(black_box(fixture)).unwrap();
                let data = frame.data.unwrap();
                let identity: RowIdentity<'_> = serde_json::from_str(data.get()).unwrap();
                let series = identity.series(dataset_channel).unwrap().unwrap();
                black_box(
                    parse_row(&series, &identity, data, receipt, AperiodicRowSource::Live).unwrap(),
                );
            });
        });

        let date: jiff::civil::Date = "2026-08-02".parse().unwrap();
        let midnight: UnixNanos = "2026-08-02T00:00:00Z".parse().unwrap();
        let open_us = i64::try_from(midnight.as_u64() / 1_000).unwrap();
        let range = HistoryRange::new(midnight, receipt).unwrap();

        let partition = Partition {
            first: date,
            last: date,
        };

        let row = serde_json::from_str::<Value>(fixture).unwrap();
        let bytes = daily_file(&schema[dataset.name()], &row["data"], open_us);
        group.throughput(Throughput::Elements(DAY_ROWS as u64));
        group.bench_function("parquet_day", |b| {
            b.iter(|| {
                let mut rows = HistoryRows::new();
                let mut budget = DAY_ROWS;
                let deadline = Instant::now() + Duration::from_secs(5);
                runtime
                    .block_on(decode(
                        black_box(bytes.clone()),
                        match dataset {
                            AperiodicDataset::Ohlcv => RowFormat::Ohlcv(INSTRUMENT.instrument_id()),
                            AperiodicDataset::Flow => RowFormat::Flow(INSTRUMENT.instrument_id()),
                            _ => unreachable!(),
                        },
                        partition,
                        range,
                        deadline,
                        &mut budget,
                        &mut rows,
                    ))
                    .unwrap();

                assert_eq!(rows.len(), DAY_ROWS);
                black_box(rows);
            });
        });

        group.finish();
    }
}

fn daily_file(schema: &Value, row: &Value, open_us: i64) -> Bytes {
    let columns = schema.as_object().unwrap().iter().map(|(name, kind)| {
        let field = &row[name];

        let column: ArrayRef = match kind.as_str().unwrap() {
            "timestamp[us]" => {
                let opens: Vec<_> = (0..DAY_ROWS)
                    .map(|i| open_us + i64::try_from(i).unwrap() * MINUTE_US)
                    .collect();
                Arc::new(TimestampMicrosecondArray::from(opens))
            }
            "int32" => {
                let count = i32::try_from(field.as_i64().unwrap()).unwrap();
                let values = (0..DAY_ROWS)
                    .map(|i| count + i32::try_from(i % 17).unwrap())
                    .collect::<Vec<_>>();
                Arc::new(Int32Array::from(values))
            }
            "float32" => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "encode provider storage width"
                )]
                let value = field.as_f64().map(|value| value as f32);

                let values = (0..DAY_ROWS)
                    .map(|i| {
                        let minute = f32::from(u16::try_from(i).unwrap());
                        value.map(|value| value * (1.0 + minute / 144_000.0))
                    })
                    .collect::<Vec<_>>();

                Arc::new(Float32Array::from(values))
            }
            "float64" => {
                let value: Decimal = field.to_string().parse().unwrap();
                let tick = Decimal::new(1, 1);
                let values = (0..DAY_ROWS)
                    .map(|i| {
                        let offset = Decimal::from(u32::try_from(i % 100).unwrap()) * tick;
                        (value + offset).to_string().parse::<f64>().unwrap()
                    })
                    .collect::<Vec<_>>();

                Arc::new(Float64Array::from(values))
            }
            kind => panic!("Unknown Parquet fixture type {kind}"),
        };

        (name, column)
    });

    let batch = RecordBatch::try_from_iter(columns).unwrap();
    let properties = ::parquet::file::properties::WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .build();
    let mut writer =
        ::parquet::arrow::ArrowWriter::try_new(Vec::new(), batch.schema(), Some(properties))
            .unwrap();
    writer.write(&batch).unwrap();
    Bytes::from(writer.into_inner().unwrap())
}

criterion_group!(benches, bench_inbound);
criterion_main!(benches);
