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

//! Bounded Parquet decoding for Aperiodic aggregate history.

use std::{
    collections::btree_map::Entry,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use arrow::{
    array::{
        Array, Float32Array, Float64Array, Int32Array, PrimitiveArray, TimestampMicrosecondArray,
    },
    datatypes::{
        ArrowPrimitiveType, Float32Type, Float64Type, Int32Type, Int64Type, Schema,
        TimestampMicrosecondType,
    },
    record_batch::RecordBatch,
};
use bytes::Bytes;
use nautilus_common::live::dst::{task, time::Instant};
use nautilus_core::UnixNanos;
use nautilus_model::{data::CustomDataTrait, identifiers::InstrumentId};
use parquet::{
    arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder},
    file::metadata::{ColumnChunkMetaData, ParquetMetaData},
};
use rust_decimal::Decimal;

use crate::{
    common::{
        data_types::{
            AperiodicAggregate, AperiodicFlow, AperiodicOhlcv, AperiodicRowSource, AperiodicValue,
            interval_close, interval_open, utc_date,
        },
        fields::{Field, FieldKind},
        series::{AperiodicInterval, AperiodicSeries},
    },
    loaders::{HistoryRange, HistoryRows, Partition},
};

const BATCH_ROWS: usize = 1024;
const MAX_FILE_ROWS: usize = 31 * 24 * 60 * 4;
const MAX_LEGACY_FILE_ROWS: usize = 2 * 31 * 24 * 60;
const MAX_FILE_DECODE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) enum RowFormat<'a> {
    Ohlcv(InstrumentId),
    Flow(InstrumentId),
    Aggregate {
        series: &'a AperiodicSeries,
        archive_only: bool,
    },
}

pub(crate) async fn decode(
    bytes: Bytes,
    format: RowFormat<'_>,
    partition: Partition,
    range: HistoryRange,
    deadline: Instant,
    decode_rows_left: &mut usize,
    rows: &mut HistoryRows,
) -> anyhow::Result<()> {
    let file_bytes = u64::try_from(bytes.len())?;

    let (mut reader, expected_rows) = catch_decoder_panic(|| {
        let options = ArrowReaderOptions::new().with_skip_arrow_metadata(true);
        let builder = ParquetRecordBatchReaderBuilder::try_new_with_options(bytes, options)
            .map_err(|_| anyhow::anyhow!("Unreadable Aperiodic Parquet metadata"))?;

        let rows_left = match format {
            RowFormat::Ohlcv(_) | RowFormat::Flow(_) => {
                (*decode_rows_left).min(MAX_LEGACY_FILE_ROWS)
            }
            RowFormat::Aggregate { .. } => *decode_rows_left,
        };

        let expected_rows = validate_metadata(builder.metadata(), rows_left, file_bytes)?;
        check_field::<TimestampMicrosecondType>(builder.schema(), "time")?;
        match format {
            RowFormat::Ohlcv(_) => CandleColumns::check_schema(builder.schema())?,
            RowFormat::Flow(_) => FlowColumns::check_schema(builder.schema())?,
            RowFormat::Aggregate { series, .. } => {
                check_aggregate_schema(series, builder.schema())?;
            }
        }

        let reader = builder
            .with_batch_size(BATCH_ROWS)
            .build()
            .map_err(|_| anyhow::anyhow!("Cannot build Aperiodic Parquet reader"))?;
        Ok::<_, anyhow::Error>((reader, expected_rows))
    })??;

    *decode_rows_left -= expected_rows;
    let mut decoded = 0;

    while let Some(batch) = catch_decoder_panic(|| reader.next())? {
        let batch = batch.map_err(|_| anyhow::anyhow!("Unreadable Aperiodic Parquet batch"))?;
        decoded += batch.num_rows();
        anyhow::ensure!(
            decoded <= expected_rows,
            "Unexpected Aperiodic Parquet row count"
        );

        read_batch(&batch, format, partition, range, rows)?;

        anyhow::ensure!(
            Instant::now() < deadline,
            "Aperiodic history deadline elapsed"
        );
        task::yield_now().await;
    }

    anyhow::ensure!(
        decoded == expected_rows,
        "Incomplete Aperiodic Parquet file"
    );
    Ok(())
}

fn read_batch(
    batch: &RecordBatch,
    format: RowFormat<'_>,
    partition: Partition,
    range: HistoryRange,
    rows: &mut HistoryRows,
) -> anyhow::Result<()> {
    let legacy_interval = AperiodicInterval::Minute1;

    match format {
        RowFormat::Ohlcv(instrument_id) => {
            let columns = CandleColumns::new(batch)?;
            decode_batch(
                batch,
                legacy_interval,
                partition,
                range,
                rows,
                |index, _, close| Ok(Arc::new(columns.row(index, instrument_id, close)?)),
            )
        }
        RowFormat::Flow(instrument_id) => {
            let columns = FlowColumns::new(batch)?;
            decode_batch(
                batch,
                legacy_interval,
                partition,
                range,
                rows,
                |index, _, close| Ok(Arc::new(columns.row(index, instrument_id, close)?)),
            )
        }
        RowFormat::Aggregate {
            series,
            archive_only,
        } => read_aggregate_batch(batch, series, archive_only, partition, range, rows),
    }
}

fn read_aggregate_batch(
    batch: &RecordBatch,
    series: &AperiodicSeries,
    archive_only: bool,
    partition: Partition,
    range: HistoryRange,
    rows: &mut HistoryRows,
) -> anyhow::Result<()> {
    let instrument_id = series.instrument_id();

    let columns = series
        .dataset
        .fields()
        .iter()
        .filter(|field| field.archive_only == archive_only)
        .map(|field| {
            let index = batch.schema_ref().index_of(field.name)?;
            Ok((field, batch.column(index).as_ref()))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    decode_batch(
        batch,
        series.interval,
        partition,
        range,
        rows,
        |index, open, close| {
            let fields = columns
                .iter()
                .map(|(field, column)| {
                    Ok((
                        field.name.to_string(),
                        aggregate_value(field, *column, index)?,
                    ))
                })
                .collect::<anyhow::Result<_>>()?;

            Ok(Arc::new(AperiodicAggregate {
                instrument_id,
                fields,
                ts_open: open,
                ts_event: close,
                ts_init: close,
                source: AperiodicRowSource::History,
            }))
        },
    )
}

fn check_aggregate_schema(series: &AperiodicSeries, schema: &Schema) -> anyhow::Result<()> {
    let fields = series.dataset.fields();
    anyhow::ensure!(
        schema.fields().len() == fields.len() + 1,
        "Unexpected Aperiodic Parquet columns"
    );

    for field in fields {
        match field.kind {
            FieldKind::Float32 | FieldKind::Decimal32 => {
                check_field::<Float32Type>(schema, field.name)?;
            }
            FieldKind::Float64 | FieldKind::Decimal64 => {
                check_field::<Float64Type>(schema, field.name)?;
            }
            FieldKind::Int32 => check_field::<Int32Type>(schema, field.name)?,
            FieldKind::Int64 => check_field::<Int64Type>(schema, field.name)?,
        }
    }

    Ok(())
}

fn aggregate_value(
    field: &Field,
    column: &dyn Array,
    index: usize,
) -> anyhow::Result<Option<AperiodicValue>> {
    if column.is_null(index) {
        return Ok(None);
    }

    let name = field.name;
    macro_rules! typed {
        ($kind:ty) => {
            column
                .as_any()
                .downcast_ref::<PrimitiveArray<$kind>>()
                .ok_or_else(|| anyhow::anyhow!("Invalid Aperiodic column {name}"))?
        };
    }

    let value = match field.kind {
        FieldKind::Int32 => AperiodicValue::Integer(i64::from(typed!(Int32Type).value(index))),
        FieldKind::Int64 => AperiodicValue::Integer(typed!(Int64Type).value(index)),
        FieldKind::Float32 => AperiodicValue::Float(metric(typed!(Float32Type), index, name)?),
        FieldKind::Float64 => {
            let value = typed!(Float64Type).value(index);
            anyhow::ensure!(value.is_finite(), "Non-finite Aperiodic metric in {name}");
            AperiodicValue::Float(value)
        }
        FieldKind::Decimal32 => AperiodicValue::Decimal(amount(typed!(Float32Type), index, name)?),
        FieldKind::Decimal64 => AperiodicValue::Decimal(price(typed!(Float64Type), index, name)?),
    };

    Ok(Some(value))
}

fn catch_decoder_panic<T>(read: impl FnOnce() -> T) -> anyhow::Result<T> {
    catch_unwind(AssertUnwindSafe(read))
        .map_err(|_| anyhow::anyhow!("Aperiodic Parquet decoder panicked"))
}

fn validate_metadata(
    metadata: &ParquetMetaData,
    decode_rows_left: usize,
    file_bytes: u64,
) -> anyhow::Result<usize> {
    let expected_rows = usize::try_from(metadata.file_metadata().num_rows())?;
    anyhow::ensure!(
        expected_rows <= MAX_FILE_ROWS.min(decode_rows_left),
        "Aperiodic Parquet row limit exceeded",
    );

    let mut rows = 0_usize;
    let mut bytes = 0_u64;

    for group in metadata.row_groups() {
        let group_rows = usize::try_from(group.num_rows())?;
        rows = rows.saturating_add(group_rows);
        anyhow::ensure!(
            rows <= expected_rows,
            "Invalid Aperiodic Parquet row groups"
        );

        for column in group.columns() {
            anyhow::ensure!(
                column.num_values() == group.num_rows(),
                "Invalid Aperiodic Parquet column size"
            );
            validate_column_range(column, file_bytes)?;
            bytes = bytes.saturating_add(u64::try_from(column.uncompressed_size())?);
            anyhow::ensure!(
                bytes <= MAX_FILE_DECODE_BYTES,
                "Aperiodic Parquet decode byte limit exceeded"
            );
        }
    }

    anyhow::ensure!(
        rows == expected_rows,
        "Invalid Aperiodic Parquet row groups"
    );
    Ok(expected_rows)
}

fn validate_column_range(column: &ColumnChunkMetaData, file_bytes: u64) -> anyhow::Result<()> {
    let start = u64::try_from(
        column
            .dictionary_page_offset()
            .unwrap_or_else(|| column.data_page_offset()),
    )
    .map_err(|_| anyhow::anyhow!("Invalid Aperiodic Parquet column range"))?;
    let length = u64::try_from(column.compressed_size())
        .map_err(|_| anyhow::anyhow!("Invalid Aperiodic Parquet column range"))?;
    anyhow::ensure!(
        start
            .checked_add(length)
            .is_some_and(|end| end <= file_bytes),
        "Invalid Aperiodic Parquet column range"
    );
    Ok(())
}

fn decode_batch(
    batch: &RecordBatch,
    interval: AperiodicInterval,
    partition: Partition,
    range: HistoryRange,
    rows: &mut HistoryRows,
    row_at: impl Fn(usize, UnixNanos, UnixNanos) -> anyhow::Result<Arc<dyn CustomDataTrait>>,
) -> anyhow::Result<()> {
    let time: &TimestampMicrosecondArray = column(batch, "time")?;
    for index in 0..batch.num_rows() {
        let open = partition_interval_open(required(time, index, "time")?, interval, partition)?;
        let close = interval_close(open, interval)?;
        if close < range.start || close > range.end {
            continue;
        }

        let row = row_at(index, open, close)?;
        match rows.entry(close) {
            Entry::Vacant(entry) => {
                entry.insert(row);
            }
            Entry::Occupied(entry) => {
                anyhow::ensure!(
                    entry.get().eq_arc(row.as_ref()),
                    "Conflicting Aperiodic history rows at {close}",
                );
            }
        }
    }

    Ok(())
}

fn partition_interval_open(
    open_micros: i64,
    interval: AperiodicInterval,
    partition: Partition,
) -> anyhow::Result<UnixNanos> {
    let open = interval_open(open_micros, interval)?;

    let date = utc_date(open);
    anyhow::ensure!(
        date >= partition.first && date <= partition.last,
        "Aperiodic interval open is outside its partition",
    );
    Ok(open)
}

macro_rules! columns {
    ($columns:ident, $row:ident { $($field:ident: $kind:ty => $convert:ident),+ $(,)? }) => {
        struct $columns<'a> {
            $($field: &'a PrimitiveArray<$kind>),+
        }

        impl<'a> $columns<'a> {
            fn check_schema(schema: &Schema) -> anyhow::Result<()> {
                const EXPECTED_FIELDS: &[&str] = &["time", $(stringify!($field)),+];
                $(check_field::<$kind>(schema, stringify!($field))?;)+
                anyhow::ensure!(
                    schema.fields().len() == EXPECTED_FIELDS.len(),
                    "Unexpected Aperiodic Parquet columns",
                );
                Ok(())
            }

            fn new(batch: &'a RecordBatch) -> anyhow::Result<Self> {
                Ok(Self { $($field: column(batch, stringify!($field))?),+ })
            }

            fn row(
                &self,
                index: usize,
                instrument_id: InstrumentId,
                close: UnixNanos,
            ) -> anyhow::Result<$row> {
                Ok($row {
                    instrument_id,
                    $($field: $convert(self.$field, index, stringify!($field))?,)+
                    ts_event: close,
                    ts_init: close,
                    source: AperiodicRowSource::History,
                })
            }
        }
    }
}

columns!(CandleColumns, AperiodicOhlcv {
    open: Float64Type => price,
    high: Float64Type => price,
    low: Float64Type => price,
    close: Float64Type => price,
    volume: Float32Type => amount,
    volume_notional: Float32Type => amount,
});

columns!(FlowColumns, AperiodicFlow {
    taker_buy_volume: Float32Type => amount,
    taker_sell_volume: Float32Type => amount,
    taker_buy_count: Int32Type => count,
    taker_sell_count: Int32Type => count,
    volume_delta: Float32Type => amount,
    volume_delta_notional: Float32Type => amount,
    flow_entropy: Float32Type => metric,
    flow_toxicity_score: Float32Type => metric_optional,
    taker_buy_sell_ratio: Float32Type => metric,
    taker_buy_sell_count_ratio: Float32Type => metric,
    taker_buy_sell_percentage: Float32Type => metric,
    taker_buy_sell_count_percentage: Float32Type => metric,
    taker_buy_small_order_volume: Float32Type => amount,
    taker_buy_small_order_count: Int32Type => count,
    taker_buy_medium_order_volume: Float32Type => amount,
    taker_buy_medium_order_count: Int32Type => count,
    taker_buy_large_order_volume: Float32Type => amount,
    taker_buy_large_order_count: Int32Type => count,
    taker_sell_small_order_volume: Float32Type => amount,
    taker_sell_small_order_count: Int32Type => count,
    taker_sell_medium_order_volume: Float32Type => amount,
    taker_sell_medium_order_count: Int32Type => count,
    taker_sell_large_order_volume: Float32Type => amount,
    taker_sell_large_order_count: Int32Type => count,
    taker_buy_small_order_percentage: Float32Type => metric,
    taker_buy_medium_order_percentage: Float32Type => metric,
    taker_buy_large_order_percentage: Float32Type => metric,
    taker_sell_small_order_percentage: Float32Type => metric,
    taker_sell_medium_order_percentage: Float32Type => metric,
    taker_sell_large_order_percentage: Float32Type => metric,
    taker_buy_small_order_count_percentage: Float32Type => metric,
    taker_buy_medium_order_count_percentage: Float32Type => metric,
    taker_buy_large_order_count_percentage: Float32Type => metric,
    taker_sell_small_order_count_percentage: Float32Type => metric,
    taker_sell_medium_order_count_percentage: Float32Type => metric,
    taker_sell_large_order_count_percentage: Float32Type => metric,
});

fn check_field<T: ArrowPrimitiveType>(schema: &Schema, field: &'static str) -> anyhow::Result<()> {
    anyhow::ensure!(
        schema
            .field_with_name(field)
            .is_ok_and(|f| f.data_type() == &T::DATA_TYPE),
        "Invalid or missing Aperiodic Parquet field {field}",
    );
    Ok(())
}

fn column<'a, T: ArrowPrimitiveType>(
    batch: &'a RecordBatch,
    name: &'static str,
) -> anyhow::Result<&'a PrimitiveArray<T>> {
    batch
        .column_by_name(name)
        .and_then(|array| array.as_any().downcast_ref())
        .ok_or_else(|| anyhow::anyhow!("Invalid or missing Aperiodic Parquet field {name}"))
}

fn required<T: ArrowPrimitiveType>(
    column: &PrimitiveArray<T>,
    index: usize,
    name: &'static str,
) -> anyhow::Result<T::Native> {
    anyhow::ensure!(
        column.is_valid(index),
        "Null Aperiodic Parquet field {name}"
    );
    Ok(column.value(index))
}

fn price(column: &Float64Array, index: usize, name: &'static str) -> anyhow::Result<Decimal> {
    let stored = required(column, index, name)?;
    Decimal::from_str_exact(&stored.to_string())
        .map_err(|_| anyhow::anyhow!("Invalid Aperiodic price in {name}"))
}

fn amount(column: &Float32Array, index: usize, name: &'static str) -> anyhow::Result<Decimal> {
    let stored = required(column, index, name)?;
    Decimal::from_f32_retain(stored)
        .filter(|decimal| {
            decimal
                .to_string()
                .parse::<f32>()
                .is_ok_and(|value| value == stored)
        })
        .ok_or_else(|| anyhow::anyhow!("Unrepresentable Aperiodic amount in {name}"))
}

fn count(column: &Int32Array, index: usize, name: &'static str) -> anyhow::Result<u32> {
    u32::try_from(required(column, index, name)?)
        .map_err(|_| anyhow::anyhow!("Negative Aperiodic trade count in {name}"))
}

fn metric(column: &Float32Array, index: usize, name: &'static str) -> anyhow::Result<f64> {
    let stored = required(column, index, name)?;
    anyhow::ensure!(stored.is_finite(), "Non-finite Aperiodic metric in {name}");
    Ok(f64::from(stored))
}

fn metric_optional(
    column: &Float32Array,
    index: usize,
    name: &'static str,
) -> anyhow::Result<Option<f64>> {
    column
        .is_valid(index)
        .then(|| metric(column, index, name))
        .transpose()
}

#[cfg(test)]
mod tests {
    use arrow::{
        array::ArrayRef,
        datatypes::{DataType, Field as ArrowField, TimeUnit},
    };
    use jiff::{Timestamp, civil::Date};
    use nautilus_common::live::dst::time::Duration;
    use parquet::arrow::ArrowWriter;
    use rstest::rstest;
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::common::{data_types::AperiodicDataset, series::AperiodicClock};

    const SCHEMA: &str = include_str!("../test_data/parquet_schema.json");
    const OPEN: i64 = 1_785_542_340_000_000;

    #[rstest]
    fn test_parquet_schemas_match_provider() {
        let datasets: Map<String, Value> = serde_json::from_str(SCHEMA).unwrap();
        assert_eq!(datasets.len(), 21);

        for (name, columns) in datasets {
            let series = AperiodicSeries::new(
                name.parse().unwrap(),
                "binance-futures",
                "perpetual-NVDA-USDT:USDT",
                AperiodicInterval::Hour1,
                AperiodicClock::Exchange,
            )
            .unwrap();

            let fields = columns
                .as_object()
                .unwrap()
                .iter()
                .map(|(name, dtype)| {
                    let dtype = match dtype.as_str().unwrap() {
                        "timestamp[us]" => DataType::Timestamp(TimeUnit::Microsecond, None),
                        "float32" => DataType::Float32,
                        "float64" => DataType::Float64,
                        "int32" => DataType::Int32,
                        "int64" => DataType::Int64,
                        other => panic!("Unknown provider column type {other}"),
                    };

                    ArrowField::new(name, dtype, true)
                })
                .collect::<Vec<_>>();

            let schema = Schema::new(fields);

            check_field::<TimestampMicrosecondType>(&schema, "time").unwrap();
            check_aggregate_schema(&series, &schema).unwrap_or_else(|e| panic!("{name}: {e}"));
            match series.dataset {
                AperiodicDataset::Ohlcv => CandleColumns::check_schema(&schema).unwrap(),
                AperiodicDataset::Flow => FlowColumns::check_schema(&schema).unwrap(),
                _ => {}
            }
        }
    }

    #[cfg(panic = "unwind")]
    #[rstest]
    fn test_decoder_panic_becomes_redacted_error() {
        let error = catch_decoder_panic(|| panic!("synthetic decoder detail")).unwrap_err();

        assert_eq!(error.to_string(), "Aperiodic Parquet decoder panicked");
    }

    #[rstest]
    fn test_decode_byte_budget_sums_column_sizes() {
        let batch = candle_batch(vec![101.1]);
        let mut writer = ArrowWriter::try_new(Vec::new(), batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        let metadata = writer.close().unwrap();
        let mut groups = metadata.row_groups().to_vec();
        let first_column = &mut groups[0].columns_mut()[0];
        *first_column = first_column
            .clone()
            .into_builder()
            .set_total_uncompressed_size(32 * 1024 * 1024)
            .build()
            .unwrap();
        let metadata = metadata.into_builder().set_row_groups(groups).build();
        let error = validate_metadata(&metadata, 1, u64::MAX).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Aperiodic Parquet decode byte limit exceeded",
        );
    }

    #[rstest]
    #[case(-1, 1, 64)]
    #[case(0, -1, 64)]
    #[case(63, 2, 64)]
    fn test_metadata_rejects_invalid_column_range(
        #[case] offset: i64,
        #[case] length: i64,
        #[case] file_bytes: u64,
    ) {
        let batch = candle_batch(vec![101.1]);
        let mut writer = ArrowWriter::try_new(Vec::new(), batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        let metadata = writer.close().unwrap();
        let mut groups = metadata.row_groups().to_vec();
        let first_column = &mut groups[0].columns_mut()[0];
        *first_column = first_column
            .clone()
            .into_builder()
            .set_data_page_offset(offset)
            .set_dictionary_page_offset(None)
            .set_total_compressed_size(length)
            .build()
            .unwrap();
        let metadata = metadata.into_builder().set_row_groups(groups).build();

        let error = validate_metadata(&metadata, 1, file_bytes).unwrap_err();

        assert_eq!(error.to_string(), "Invalid Aperiodic Parquet column range");
    }

    #[rstest]
    #[case(40_000.004, "40000.00390625")]
    #[case(1_000_000.06, "1000000.0625")]
    #[case(-0.1, "-0.100000001490116119384765625")]
    fn test_amount_retains_stored_float32_values(#[case] input: f32, #[case] exact: &str) {
        let values = Float32Array::from(vec![input]);
        assert_eq!(
            amount(&values, 0, "volume").unwrap(),
            Decimal::from_str_exact(exact).unwrap()
        );
    }

    #[rstest]
    fn test_amount_rounds_to_decimal_precision_and_round_trips() {
        let stored = 0.001_f32;
        let values = Float32Array::from(vec![stored]);
        let decimal = amount(&values, 0, "volume").unwrap();

        assert_eq!(decimal.scale(), 28);
        assert_eq!(
            decimal.to_string().parse::<f32>().unwrap().to_bits(),
            stored.to_bits()
        );
        assert_ne!(decimal, Decimal::from_str_exact("0.001").unwrap());
    }

    #[rstest]
    #[case(None, "Null Aperiodic Parquet field volume")]
    #[case(Some(f32::NAN), "Unrepresentable Aperiodic amount in volume")]
    #[case(Some(f32::INFINITY), "Unrepresentable Aperiodic amount in volume")]
    #[case(Some(f32::MAX), "Unrepresentable Aperiodic amount in volume")]
    #[case(Some(f32::MIN_POSITIVE), "Unrepresentable Aperiodic amount in volume")]
    fn test_amount_rejects_invalid_values(#[case] input: Option<f32>, #[case] message: &str) {
        let values = Float32Array::from(vec![input]);
        assert_eq!(
            amount(&values, 0, "volume").unwrap_err().to_string(),
            message
        );
    }

    #[rstest]
    #[case(None)]
    #[case(Some(0.0))]
    #[case(Some(-0.125))]
    fn test_flow_maps_every_field_and_keeps_nullable_score(#[case] score: Option<f32>) {
        let schema: Value = serde_json::from_str(SCHEMA).unwrap();
        let mut expected = Map::new();
        let mut fields: Vec<(&str, ArrayRef)> = Vec::new();

        for (index, (name, kind)) in schema["flow"].as_object().unwrap().iter().enumerate() {
            let value = i32::try_from(index + 1).unwrap();
            let float = f32::from(i16::try_from(value).unwrap());

            let (array, field): (ArrayRef, Value) = match kind.as_str().unwrap() {
                "timestamp[us]" => {
                    fields.push((name, Arc::new(TimestampMicrosecondArray::from(vec![OPEN]))));
                    continue;
                }
                "int32" => (Arc::new(Int32Array::from(vec![value])), json!(value)),
                "float32" if name == "flow_toxicity_score" => {
                    (Arc::new(Float32Array::from(vec![score])), json!(score))
                }
                "float32" if name.contains("volume") => (
                    Arc::new(Float32Array::from(vec![float])),
                    json!(value.to_string()),
                ),
                "float32" => (Arc::new(Float32Array::from(vec![float])), json!(float)),
                kind => panic!("unknown flow field type {kind}"),
            };

            fields.push((name, array));
            expected.insert(name.clone(), field);
        }

        let batch = RecordBatch::try_from_iter(fields).unwrap();
        let columns = FlowColumns::new(&batch).unwrap();
        let instrument = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let close = "2026-08-01T00:00:00Z".parse::<UnixNanos>().unwrap();
        expected.extend([
            ("instrument_id".into(), json!("BTCUSDT-PERP.BINANCE")),
            ("ts_event".into(), json!(close)),
            ("ts_init".into(), json!(close)),
            ("source".into(), json!("history")),
        ]);

        FlowColumns::check_schema(&batch.schema()).unwrap();
        let row = columns.row(0, instrument, close).unwrap();

        assert_eq!(serde_json::to_value(row).unwrap(), Value::Object(expected));
    }

    #[rstest]
    #[case::identical(101.1, None)]
    #[case::different(102.1, Some("Conflicting Aperiodic history rows"))]
    fn test_overlapping_rows(#[case] second_price: f64, #[case] error: Option<&str>) {
        let first = candle_batch(vec![101.1]);
        let second = candle_batch(vec![second_price]);
        let mut rows = HistoryRows::new();
        let (partition, range, instrument) = july_window();

        for (batch, expected_error) in [(&first, None), (&second, error)] {
            let columns = CandleColumns::new(batch).unwrap();
            let result = decode_batch(
                batch,
                AperiodicInterval::Minute1,
                partition,
                range,
                &mut rows,
                |index, _, close| Ok(Arc::new(columns.row(index, instrument, close)?)),
            );

            if let Some(expected) = expected_error {
                assert!(result.unwrap_err().to_string().contains(expected));
            } else {
                result.unwrap();
            }
        }

        assert_eq!(rows.keys().copied().collect::<Vec<_>>(), vec![range.end]);
    }

    #[rstest]
    #[case(-1, "Aperiodic interval open is out of range")]
    #[case(OPEN + 1, "Unaligned Aperiodic interval open")]
    #[case(OPEN + 60_000_000, "Aperiodic interval open is outside its partition")]
    fn test_interval_open_validation(#[case] open: i64, #[case] reason: &str) {
        let (partition, _, _) = july_window();
        assert_eq!(
            partition_interval_open(open, AperiodicInterval::Minute1, partition)
                .unwrap_err()
                .to_string(),
            reason
        );
    }

    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn test_decode_budget_counts_physical_rows() {
        let batch = candle_batch(vec![101.1, 101.1]);
        let mut writer = ArrowWriter::try_new(Vec::new(), batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        let bytes = Bytes::from(writer.into_inner().unwrap());
        let (partition, range, instrument) = july_window();
        let mut output = HistoryRows::new();
        let mut remaining = 1;

        let error = decode(
            bytes,
            RowFormat::Ohlcv(instrument),
            partition,
            range,
            Instant::now() + Duration::from_secs(1),
            &mut remaining,
            &mut output,
        )
        .await
        .unwrap_err();

        assert_eq!(error.to_string(), "Aperiodic Parquet row limit exceeded");
        assert!(output.is_empty());
        assert_eq!(remaining, 1);
    }

    fn candle_batch(prices: Vec<f64>) -> RecordBatch {
        let count = prices.len();
        RecordBatch::try_from_iter([
            (
                "time",
                Arc::new(TimestampMicrosecondArray::from(vec![OPEN; count])) as ArrayRef,
            ),
            ("open", Arc::new(Float64Array::from(prices)) as ArrayRef),
            (
                "high",
                Arc::new(Float64Array::from(vec![104.1; count])) as ArrayRef,
            ),
            (
                "low",
                Arc::new(Float64Array::from(vec![100.1; count])) as ArrayRef,
            ),
            (
                "close",
                Arc::new(Float64Array::from(vec![102.1; count])) as ArrayRef,
            ),
            (
                "volume",
                Arc::new(Float32Array::from(vec![0.001; count])) as ArrayRef,
            ),
            (
                "volume_notional",
                Arc::new(Float32Array::from(vec![100.1; count])) as ArrayRef,
            ),
        ])
        .unwrap()
    }

    fn july_window() -> (Partition, HistoryRange, InstrumentId) {
        let first = Date::new(2026, 7, 1).unwrap();

        let partition = Partition {
            first,
            last: first.last_of_month(),
        };

        let close = "2026-08-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let close = UnixNanos::from(close);
        let range = HistoryRange::new(close, close).unwrap();
        (partition, range, InstrumentId::from("BTCUSDT-PERP.BINANCE"))
    }
}
