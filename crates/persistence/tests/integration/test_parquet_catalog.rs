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

use std::{
    collections::HashMap,
    fmt::Display,
    fs,
    io::Write,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures::{StreamExt, TryStreamExt};
use indexmap::IndexMap;
use nautilus_common::{enums::Environment, live::get_runtime};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, CustomData, Data, DataBatch, DataType,
        FundingRateUpdate, HasTsInit, IndexPriceUpdate, MarkPriceUpdate, NautilusDataType,
        NautilusRecordType, OptionGreekValues, OptionGreeks, OrderBookDelta, OrderBookDeltas,
        OrderBookDepth, QuoteTick, TradeTick, is_monotonically_increasing_by_init,
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, BarAggregation, BookAction, CurrencyType,
        GreeksConvention, OrderSide, PriceType, RecordFlag,
    },
    events::AccountState,
    identifiers::{AccountId, InstrumentId, Symbol, TradeId},
    instruments::{
        CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny, NautilusInstrumentType,
        stubs::{audusd_sim, crypto_perpetual_ethusdt, equity_aapl},
    },
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use nautilus_persistence::{
    backend::parquet::{
        catalog::ParquetDataCatalog,
        delete::DeleteOperationKind,
        io::write_batches_to_object_store,
        paths::{make_object_store_path, timestamps_to_filename, urisafe_instrument_id},
    },
    catalog::{
        traits::{
            CatalogInstrumentQuery, CatalogQuery, CatalogReader, CatalogRecordQuery, CatalogWriter,
        },
        types::{CatalogAsOf, CatalogDataType},
    },
    test_data::{
        MacroYieldCurveData, RustTestBytesCustomData, RustTestCustomData,
        RustTestHashMapCustomData, RustTestParamsCustomData, RustTestPriceMapCustomData,
    },
};
use nautilus_serialization::{
    arrow::{
        DecodeTypedFromRecordBatch, EncodeToRecordBatch, KEY_PRICE_PRECISION, KEY_SIZE_PRECISION,
        display::instrument::encode_instruments, json_string_field, timestamp_array,
        timestamp_data_type,
    },
    ensure_custom_data_registered,
};
use nautilus_testkit::common::get_test_data_file_path;
use object_store::{
    ObjectStoreExt, local::LocalFileSystem, memory::InMemory, path::Path as ObjectPath,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::json;
use tempfile::TempDir;

const DEPTH10_LEN: usize = 10;

fn create_temp_catalog() -> (TempDir, ParquetDataCatalog) {
    let temp_dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();
    (temp_dir, catalog)
}

fn generic_record_batch() -> arrow::record_batch::RecordBatch {
    use arrow::{
        array::Int32Array,
        datatypes::{DataType as ArrowDataType, Field, Schema},
        record_batch::RecordBatch,
    };

    let schema = Arc::new(Schema::new(vec![
        Field::new("ts_init", timestamp_data_type(), false),
        Field::new("value", ArrowDataType::Int32, false),
    ]));

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(timestamp_array([10, 20, 30]).unwrap()),
            Arc::new(Int32Array::from(vec![1_i32, 2, 3])),
        ],
    )
    .unwrap()
}

fn generic_record_batch_i32_values(batch: &arrow::record_batch::RecordBatch) -> Vec<i32> {
    use arrow::array::Int32Array;

    batch
        .column_by_name("value")
        .unwrap()
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap()
        .values()
        .to_vec()
}

fn named_record_batch(names: [&str; 2]) -> arrow::record_batch::RecordBatch {
    use arrow::{
        array::StringViewArray,
        datatypes::{DataType as ArrowDataType, Field, Schema},
        record_batch::RecordBatch,
    };

    let schema = Arc::new(Schema::new(vec![
        Field::new("ts_init", timestamp_data_type(), false),
        Field::new("name", ArrowDataType::Utf8View, false),
    ]));

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(timestamp_array([10, 20]).unwrap()),
            Arc::new(StringViewArray::from(names.to_vec())),
        ],
    )
    .unwrap()
}

fn json_record_batch(column: &str, values: [&str; 2]) -> arrow::record_batch::RecordBatch {
    use arrow::{
        array::StringArray,
        datatypes::{DataType as ArrowDataType, Field, Schema},
        record_batch::RecordBatch,
    };

    // The `data_type` column holds JSON without the Arrow JSON extension
    let field = if column == "data_type" {
        Field::new(column, ArrowDataType::Utf8, false)
    } else {
        json_string_field(column, false)
    };
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts_init", timestamp_data_type(), false),
        field,
    ]));

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(timestamp_array([10, 20]).unwrap()),
            Arc::new(StringArray::from(values.to_vec())),
        ],
    )
    .unwrap()
}

fn write_named_records(
    catalog: &mut ParquetDataCatalog,
    names: [&str; 2],
    skip_disjoint_check: bool,
) -> anyhow::Result<()> {
    write_account_records(catalog, named_record_batch(names), skip_disjoint_check)
}

fn write_account_records(
    catalog: &mut ParquetDataCatalog,
    batch: arrow::record_batch::RecordBatch,
    skip_disjoint_check: bool,
) -> anyhow::Result<()> {
    let params = Params::new(
        [
            ("identifier".to_string(), json!("AUD/USD.SIM")),
            (
                "skip_disjoint_check".to_string(),
                json!(skip_disjoint_check),
            ),
        ]
        .into(),
    );
    CatalogWriter::write_records(
        catalog,
        NautilusRecordType::AccountState,
        &[batch],
        Some(params),
    )
}

fn stored_record_names(catalog: &mut ParquetDataCatalog) -> Vec<String> {
    stored_record_strings(catalog, "name")
}

fn stored_record_strings(catalog: &mut ParquetDataCatalog, column: &str) -> Vec<String> {
    use arrow::{array::StringArray, compute::cast, datatypes::DataType as ArrowDataType};

    CatalogReader::query_record_batches(
        catalog,
        &CatalogRecordQuery::new(NautilusRecordType::AccountState)
            .with_identifier(Some("AUD/USD.SIM".to_string())),
    )
    .unwrap()
    .iter()
    .flat_map(|batch| {
        let names = cast(batch.column_by_name(column).unwrap(), &ArrowDataType::Utf8).unwrap();
        let names = names.as_any().downcast_ref::<StringArray>().unwrap();
        names
            .iter()
            .map(|name| name.unwrap().to_string())
            .collect::<Vec<_>>()
    })
    .collect()
}

#[rstest]
fn write_records_skips_if_file_holds_same_rows(#[values(false, true)] skip_disjoint_check: bool) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    write_named_records(&mut catalog, ["a", "b"], false).unwrap();

    write_named_records(&mut catalog, ["a", "b"], skip_disjoint_check).unwrap();

    assert_eq!(stored_record_names(&mut catalog), ["a", "b"]);
}

#[rstest]
fn write_records_errors_if_file_exists_with_different_rows(
    #[values(false, true)] skip_disjoint_check: bool,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    write_named_records(&mut catalog, ["a", "b"], false).unwrap();

    let result = write_named_records(&mut catalog, ["a", "c"], skip_disjoint_check);
    let names = stored_record_names(&mut catalog);

    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("the file exists with different rows"),
        "{error}"
    );
    assert_eq!(names, ["a", "b"]);
}

#[rstest]
#[case::integers_past_u64(
    "payload",
    r#"{"id":18446744073709551616}"#,
    r#"{"id":18446744073709551617}"#
)]
#[case::nested_float_digits(
    "payload",
    r#"{"a":[{"price":0.1000000000000000000001}]}"#,
    r#"{"a":[{"price":0.1000000000000000000002}]}"#
)]
#[case::data_type_metadata(
    "data_type",
    r#"{"type_name":"Signal","metadata":{"id":18446744073709551616}}"#,
    r#"{"type_name":"Signal","metadata":{"id":18446744073709551617}}"#
)]
fn write_records_errors_if_json_numbers_differ(
    #[case] column: &str,
    #[case] stored: &str,
    #[case] written: &str,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let other = r#"{"type_name":"Signal","metadata":null}"#;
    write_account_records(
        &mut catalog,
        json_record_batch(column, [stored, other]),
        false,
    )
    .unwrap();

    let result = write_account_records(
        &mut catalog,
        json_record_batch(column, [written, other]),
        false,
    );
    let values = stored_record_strings(&mut catalog, column);

    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("the file exists with different rows"),
        "{error}"
    );
    assert_eq!(values, [stored, other]);
}

#[rstest]
#[case::nested_keys(
    "payload",
    r#"{"b":{"d":18446744073709551616,"c":[{"f":1e0,"e":"x"}]},"a":null}"#,
    r#"{ "a": null, "b": { "c": [ { "e": "\u0078", "f": 1e0 } ], "d": 18446744073709551616 } }"#
)]
#[case::data_type_keys(
    "data_type",
    r#"{"type_name":"Signal","metadata":{"b":2,"a":18446744073709551616}}"#,
    r#"{"topic":"Signal","metadata":{"a":18446744073709551616,"b":2},"type_name":"Signal"}"#
)]
fn write_records_skips_if_json_differs_only_in_layout(
    #[case] column: &str,
    #[case] stored: &str,
    #[case] written: &str,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let other = r#"{"type_name":"Signal","metadata":null}"#;
    write_account_records(
        &mut catalog,
        json_record_batch(column, [stored, other]),
        false,
    )
    .unwrap();

    write_account_records(
        &mut catalog,
        json_record_batch(column, [written, other]),
        false,
    )
    .unwrap();

    assert_eq!(stored_record_strings(&mut catalog, column), [stored, other]);
}

#[rstest]
fn write_records_errors_if_file_exists_with_another_column_type() {
    use arrow::{
        array::Int64Array,
        datatypes::{DataType as ArrowDataType, Field, Schema},
        record_batch::RecordBatch,
    };

    let (_temp_dir, mut catalog) = create_temp_catalog();
    write_named_records(&mut catalog, ["a", "b"], false).unwrap();
    let schema = Schema::new(vec![
        Field::new("ts_init", timestamp_data_type(), false),
        Field::new("name", ArrowDataType::Int64, false),
    ]);
    let batch = RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(timestamp_array([10, 20]).unwrap()),
            Arc::new(Int64Array::from(vec![1, 2])),
        ],
    )
    .unwrap();
    let params = Params::new([("identifier".to_string(), json!("AUD/USD.SIM"))].into());

    let result = CatalogWriter::write_records(
        &mut catalog,
        NautilusRecordType::AccountState,
        &[batch],
        Some(params),
    );
    let names = stored_record_names(&mut catalog);

    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("the file exists with different rows"),
        "{error}"
    );
    assert_eq!(names, ["a", "b"]);
}

/// Registers all test custom data types once so catalog decode can resolve them regardless of test order.
#[rstest]
fn write_records_trait_writes_parquet_record_batches() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let params = Params::new([("identifier".to_string(), json!("AUD/USD.SIM"))].into());

    CatalogWriter::write_records(
        &mut catalog,
        NautilusRecordType::AccountState,
        &[generic_record_batch()],
        Some(params),
    )
    .unwrap();

    let batches = CatalogReader::query_record_batches(
        &mut catalog,
        &CatalogRecordQuery::new(NautilusRecordType::AccountState)
            .with_identifier(Some("AUD/USD.SIM".to_string()))
            .with_range(Some(UnixNanos::from(15)), Some(UnixNanos::from(25))),
    )
    .unwrap();

    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].num_rows(), 1);
    assert_eq!(generic_record_batch_i32_values(&batches[0]), vec![2]);
}

fn ensure_test_custom_data_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        ensure_custom_data_registered::<MacroYieldCurveData>();
        ensure_custom_data_registered::<RustTestBytesCustomData>();
        ensure_custom_data_registered::<RustTestCustomData>();
        ensure_custom_data_registered::<RustTestHashMapCustomData>();
        ensure_custom_data_registered::<RustTestParamsCustomData>();
        ensure_custom_data_registered::<RustTestPriceMapCustomData>();
    });
}

/// Snapshots every file under a catalog directory as sorted (relative path, bytes) pairs.
fn snapshot_catalog_files(temp_dir: &TempDir) -> Vec<(String, Vec<u8>)> {
    fn visit(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, root, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((relative, fs::read(&path).unwrap()));
            }
        }
    }

    let mut snapshot = Vec::new();
    visit(temp_dir.path(), temp_dir.path(), &mut snapshot);
    snapshot
}

fn audusd_sim_id() -> InstrumentId {
    InstrumentId::from("AUD/USD.SIM")
}

fn spx_cboe_id() -> InstrumentId {
    InstrumentId::from("^SPX.CBOE")
}

fn ethusdt_binance_id() -> InstrumentId {
    InstrumentId::from("ETH/USDT.BINANCE")
}

fn create_order_book_delta(ts_init: u64) -> OrderBookDelta {
    OrderBookDelta::new(
        ethusdt_binance_id(),
        BookAction::Update,
        BookOrder::new(
            OrderSide::Sell,
            Price::new(10_000.12, 2),
            Quantity::new(0.123, 3),
            42,
        ),
        7,
        ts_init + 100,
        UnixNanos::from(ts_init - 1),
        UnixNanos::from(ts_init),
    )
}

fn create_order_book_depth(ts_init: u64) -> OrderBookDepth {
    create_order_book_depth_with_precision(ts_init, 2, 3)
}

fn create_order_book_depth_with_precision(
    ts_init: u64,
    price_precision: u8,
    size_precision: u8,
) -> OrderBookDepth {
    let mut bids: [BookOrder; DEPTH10_LEN] = [BookOrder::default(); DEPTH10_LEN];
    let mut asks: [BookOrder; DEPTH10_LEN] = [BookOrder::default(); DEPTH10_LEN];

    // Create bids
    let mut price = 99.00;
    let mut quantity = 100.0;
    let mut order_id = 1;

    #[expect(clippy::needless_range_loop)]
    for i in 0..DEPTH10_LEN {
        let order = BookOrder::new(
            OrderSide::Buy,
            Price::new(price, price_precision),
            Quantity::new(quantity, size_precision),
            order_id,
        );

        bids[i] = order;

        price -= 1.0;
        quantity += 100.0;
        order_id += 1;
    }

    // Create asks
    price = 100.00;
    quantity = 100.0;
    order_id = 11;

    #[expect(clippy::needless_range_loop)]
    for i in 0..DEPTH10_LEN {
        let order = BookOrder::new(
            OrderSide::Sell,
            Price::new(price, price_precision),
            Quantity::new(quantity, size_precision),
            order_id,
        );

        asks[i] = order;

        price += 1.0;
        quantity += 100.0;
        order_id += 1;
    }

    let bid_counts = [1_u32; DEPTH10_LEN];
    let ask_counts = [1_u32; DEPTH10_LEN];

    OrderBookDepth::new(
        ethusdt_binance_id(),
        bids,
        asks,
        bid_counts,
        ask_counts,
        6,
        ts_init + 200,
        UnixNanos::from(ts_init - 1),
        UnixNanos::from(ts_init),
    )
}

fn create_quote_tick(ts_init: u64) -> QuoteTick {
    QuoteTick::new(
        ethusdt_binance_id(),
        Price::new(1987.0, 1),
        Price::new(1988.0, 1),
        Quantity::new(100_000.0, 0),
        Quantity::new(100_000.0, 0),
        UnixNanos::from(0),
        UnixNanos::from(ts_init),
    )
}

fn create_quotes_for_instrument(instrument_id: &str, base_ts: u64, count: usize) -> Vec<QuoteTick> {
    let instrument_id = InstrumentId::from_str(instrument_id).unwrap();
    (0..count)
        .map(|i| {
            QuoteTick::new(
                instrument_id,
                Price::from("1.0001"),
                Price::from("1.0002"),
                Quantity::from("100"),
                Quantity::from("100"),
                UnixNanos::from(base_ts + i as u64 * 1000),
                UnixNanos::from(base_ts + i as u64 * 1000),
            )
        })
        .collect()
}

fn create_trade_tick(ts_init: u64) -> TradeTick {
    TradeTick::new(
        ethusdt_binance_id(),
        Price::new(1987.0, 1),
        Quantity::new(0.1, 1),
        AggressorSide::Buy,
        TradeId::from("123456"),
        UnixNanos::from(0),
        UnixNanos::from(ts_init),
    )
}

fn create_mark_price_update(ts_init: u64) -> MarkPriceUpdate {
    MarkPriceUpdate::new(
        ethusdt_binance_id(),
        Price::new(1000.00, 2),
        UnixNanos::from(0),
        UnixNanos::from(ts_init),
    )
}

fn create_index_price_update(ts_init: u64) -> IndexPriceUpdate {
    IndexPriceUpdate::new(
        ethusdt_binance_id(),
        Price::new(1000.00, 2),
        UnixNanos::from(0),
        UnixNanos::from(ts_init),
    )
}

fn create_funding_rate_update(ts_init: u64) -> FundingRateUpdate {
    FundingRateUpdate::new(
        ethusdt_binance_id(),
        Decimal::from_str("0.0001").unwrap(),
        Some(480),
        Some(UnixNanos::from(ts_init + 1)),
        UnixNanos::from(ts_init),
        UnixNanos::from(ts_init),
    )
}

fn create_option_greeks(ts_init: u64) -> OptionGreeks {
    OptionGreeks {
        instrument_id: ethusdt_binance_id(),
        convention: GreeksConvention::PriceAdjusted,
        greeks: OptionGreekValues {
            delta: 0.55,
            gamma: 0.012,
            vega: 3.4,
            theta: -1.2,
            rho: 0.01,
        },
        mark_iv: Some(0.64),
        bid_iv: None,
        ask_iv: Some(0.66),
        underlying_price: Some(100_000.0),
        open_interest: None,
        ts_event: UnixNanos::from(ts_init - 1),
        ts_init: UnixNanos::from(ts_init),
    }
}

fn create_bar(ts_init: u64) -> Bar {
    let bar_type = BarType::new(
        audusd_sim_id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::External,
    );

    Bar::new(
        bar_type,
        Price::new(1.00001, 5),
        Price::new(1.10000, 5),
        Price::new(1.00000, 5),
        Price::new(1.00000, 5),
        Quantity::new(100_000.0, 0),
        UnixNanos::from(0),
        UnixNanos::from(ts_init),
    )
}

fn create_index_bar(ts_init: u64) -> Bar {
    let bar_type = BarType::new(
        spx_cboe_id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::External,
    );

    Bar::new(
        bar_type,
        Price::new(1.00001, 5),
        Price::new(1.10000, 5),
        Price::new(1.00000, 5),
        Price::new(1.00000, 5),
        Quantity::new(0.0, 0),
        UnixNanos::from(0),
        UnixNanos::from(ts_init),
    )
}

#[rstest]
fn test_rust_write_2_bars_to_catalog() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let bars = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    let loaded = catalog
        .bars()
        .identifiers(vec!["AUD/USD.SIM".to_string()])
        .execute()
        .unwrap();

    assert_eq!(intervals, vec![(1, 2)]);
    assert_eq!(loaded, bars);
}

#[rstest]
fn test_rust_query_bars_inside_nautilus_runtime() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let bars = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let loaded = get_runtime().block_on(async {
        tokio::task::yield_now().await;
        catalog
            .bars()
            .identifiers(vec!["AUD/USD.SIM".to_string()])
            .execute()
            .unwrap()
    });

    assert_eq!(loaded, bars);
}

#[rstest]
fn test_rust_append_data_to_catalog() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(3)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(intervals, vec![(1, 2), (3, 3)]);
}

#[rstest]
fn test_rust_get_intervals_without_identifier_aggregates_across_partitions() {
    // Regression: `get_intervals(cls, None)` must union intervals across every
    // per-identifier subdirectory, not just the parent directory's top level.
    let (_temp_dir, catalog) = create_temp_catalog();

    let audusd = create_quotes_for_instrument("AUD/USD.SIM", 1_000, 2);
    let ethusdt = create_quotes_for_instrument("ETH/USDT.BINANCE", 5_000, 2);

    catalog.write_to_parquet(&audusd, None, None, None).unwrap();
    catalog
        .write_to_parquet(&ethusdt, None, None, None)
        .unwrap();

    let aud_intervals = catalog
        .get_intervals(&NautilusDataType::QuoteTick.into(), Some("AUD/USD.SIM"))
        .unwrap();
    let eth_intervals = catalog
        .get_intervals(
            &NautilusDataType::QuoteTick.into(),
            Some("ETH/USDT.BINANCE"),
        )
        .unwrap();
    let all_intervals = catalog
        .get_intervals(&NautilusDataType::QuoteTick.into(), None)
        .unwrap();

    assert_eq!(aud_intervals, vec![(1_000, 2_000)]);
    assert_eq!(eth_intervals, vec![(5_000, 6_000)]);
    assert_eq!(all_intervals, vec![(1_000, 2_000), (5_000, 6_000)]);
}

#[rstest]
fn test_rust_get_intervals_without_identifier_merges_overlapping_partitions() {
    // Regression: intervals must be merged into a disjoint sorted union so
    // `query_last_timestamp` returns the true max end, not just the end of the
    // last interval when sorted by start. One identifier straddles the other.
    let (_temp_dir, catalog) = create_temp_catalog();

    let audusd = create_quotes_for_instrument("AUD/USD.SIM", 1_000, 10);
    let ethusdt = create_quotes_for_instrument("ETH/USDT.BINANCE", 5_000, 2);

    catalog.write_to_parquet(&audusd, None, None, None).unwrap();
    catalog
        .write_to_parquet(&ethusdt, None, None, None)
        .unwrap();

    let all_intervals = catalog
        .get_intervals(&NautilusDataType::QuoteTick.into(), None)
        .unwrap();
    assert_eq!(all_intervals, vec![(1_000, 10_000)]);

    let last_ts = catalog
        .query_last_timestamp(&NautilusDataType::QuoteTick.into(), None)
        .unwrap();
    assert_eq!(last_ts, Some(10_000));
}

#[rstest]
fn test_rust_get_intervals_without_identifier_on_empty_directory() {
    // No data written: the type directory does not exist. `get_intervals(cls, None)`
    // must return an empty vec instead of erroring.
    let (_temp_dir, catalog) = create_temp_catalog();
    let intervals = catalog
        .get_intervals(&NautilusDataType::QuoteTick.into(), None)
        .unwrap();
    assert_eq!(intervals, Vec::<(u64, u64)>::new());
}

#[rstest]
fn test_rust_consolidate_catalog() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(3)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            None,
            None,
            None,
            None,
        )
        .unwrap();

    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(intervals, vec![(1, 3)]);
}

#[rstest]
#[case(1, 2)]
#[case(2, 1)]
fn test_rust_consolidate_depth_uses_populated_precision(
    #[case] empty_ts: u64,
    #[case] populated_ts: u64,
) {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let mut empty = create_order_book_depth(empty_ts);
    empty.bids.clear();
    empty.asks.clear();
    empty.bid_counts.clear();
    empty.ask_counts.clear();
    let populated = create_order_book_depth(populated_ts);

    catalog
        .write_to_parquet(&[empty], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(std::slice::from_ref(&populated), None, None, None)
        .unwrap();
    catalog
        .consolidate_data(
            &NautilusDataType::OrderBookDepth.into(),
            Some("ETH/USDT.BINANCE"),
            None,
            None,
            None,
            None,
        )
        .unwrap();

    let decoded = catalog
        .query::<OrderBookDepth>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .execute()
        .unwrap();
    let populated_decoded = decoded.iter().find(|depth| !depth.bids.is_empty()).unwrap();
    let files = catalog
        .query_files(
            &NautilusDataType::OrderBookDepth.into(),
            Some(vec!["ETH/USDT.BINANCE".to_string()]),
            None,
            None,
        )
        .unwrap();
    let file = fs::File::open(temp_dir.path().join(&files[0])).unwrap();
    let schema = ParquetRecordBatchReaderBuilder::try_new(file)
        .unwrap()
        .schema()
        .clone();

    assert_eq!(decoded.len(), 2);
    assert_eq!(files.len(), 1);
    assert_eq!(populated_decoded.bids[0].price.precision, 2);
    assert_eq!(populated_decoded.bids[0].size.precision, 3);
    assert_eq!(schema.metadata()[KEY_PRICE_PRECISION], "2");
    assert_eq!(schema.metadata()[KEY_SIZE_PRECISION], "3");
}

#[rstest]
fn test_rust_consolidate_depth_conflict_names_winning_precision_files() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let mut fallback = create_order_book_depth(1);
    fallback.bids.clear();
    fallback.asks.clear();
    fallback.bid_counts.clear();
    fallback.ask_counts.clear();

    for (depth, suffix) in [
        (fallback, "fallback"),
        (create_order_book_depth_with_precision(2, 2, 3), "p2"),
        (create_order_book_depth_with_precision(3, 4, 5), "p4"),
    ] {
        catalog
            .write_to_parquet(&[depth], None, None, None)
            .unwrap();

        let source = catalog
            .query_files(
                &NautilusDataType::OrderBookDepth.into(),
                Some(vec!["ETH/USDT.BINANCE".to_string()]),
                None,
                None,
            )
            .unwrap()
            .into_iter()
            .find(|path| {
                path.rsplit_once('/')
                    .map_or(path.as_str(), |(_, name)| name)
                    .trim_end_matches(".parquet")
                    .split('_')
                    .count()
                    == 2
            })
            .unwrap();

        let tagged = source.replace(".parquet", &format!("_{suffix}.parquet"));
        fs::rename(temp_dir.path().join(source), temp_dir.path().join(tagged)).unwrap();
    }

    let error = catalog
        .consolidate_data(
            &NautilusDataType::OrderBookDepth.into(),
            Some("ETH/USDT.BINANCE"),
            None,
            None,
            None,
            None,
        )
        .unwrap_err();

    let message = error.to_string();

    assert!(message.contains("_p2.parquet"));
    assert!(message.contains("_p4.parquet"));
    assert!(!message.contains("_fallback.parquet"));
}

#[rstest]
fn test_rust_consolidate_all_empty_depths() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let mut first = create_order_book_depth(1);
    let mut second = create_order_book_depth(2);
    for depth in [&mut first, &mut second] {
        depth.bids.clear();
        depth.asks.clear();
        depth.bid_counts.clear();
        depth.ask_counts.clear();
    }

    catalog
        .write_to_parquet(&[first], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&[second], None, None, None)
        .unwrap();
    catalog
        .consolidate_data(
            &NautilusDataType::OrderBookDepth.into(),
            Some("ETH/USDT.BINANCE"),
            None,
            None,
            None,
            None,
        )
        .unwrap();

    let decoded = catalog
        .query::<OrderBookDepth>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .execute()
        .unwrap();
    let files = catalog
        .query_files(
            &NautilusDataType::OrderBookDepth.into(),
            Some(vec!["ETH/USDT.BINANCE".to_string()]),
            None,
            None,
        )
        .unwrap();
    let file = fs::File::open(temp_dir.path().join(&files[0])).unwrap();
    let schema = ParquetRecordBatchReaderBuilder::try_new(file)
        .unwrap()
        .schema()
        .clone();

    assert_eq!(decoded.len(), 2);
    assert!(decoded.iter().all(|depth| {
        depth.bids.is_empty()
            && depth.asks.is_empty()
            && depth.bid_counts.is_empty()
            && depth.ask_counts.is_empty()
    }));
    assert_eq!(files.len(), 1);
    assert_eq!(schema.metadata()[KEY_PRICE_PRECISION], "0");
    assert_eq!(schema.metadata()[KEY_SIZE_PRECISION], "0");
}

#[rstest]
fn test_rust_consolidate_catalog_with_time_range() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(2)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bars3 = vec![create_bar(3)];
    catalog.write_to_parquet(&bars3, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(UnixNanos::from(1)),
            Some(UnixNanos::from(2)),
            None,
            None,
        )
        .unwrap();

    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(intervals, vec![(1, 2), (3, 3)]);
}

#[rstest]
fn test_rust_consolidate_with_deduplication() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Write bars [1, 2] and [2, 3] as separate files so ts=2 is duplicated
    let bars_a = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars_a, None, None, None).unwrap();

    let bars_b = vec![create_bar(2), create_bar(3)];
    catalog
        .write_to_parquet(&bars_b, None, None, Some(true))
        .unwrap();

    let bar_type = bars_a[0].bar_type.to_string();

    // Sanity check: two separate files exist
    let files_before = catalog
        .query_files(
            &NautilusDataType::Bar.into(),
            Some(vec!["AUD/USD.SIM".to_string()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(files_before.len(), 2);

    // Without deduplication the combined data has 4 rows (ts=2 appears twice)
    let raw = catalog
        .query::<Bar>()
        .identifiers(vec!["AUD/USD.SIM".to_string()])
        .execute()
        .unwrap();
    assert_eq!(raw.len(), 4);

    // Consolidate with deduplication enabled; disable disjoint check since
    // we intentionally wrote overlapping files to seed the duplicates
    catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(&bar_type),
            None,
            None,
            Some(false),
            Some(true),
        )
        .unwrap();

    // After consolidation there should be a single file
    let files_after = catalog
        .query_files(
            &NautilusDataType::Bar.into(),
            Some(vec!["AUD/USD.SIM".to_string()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(files_after.len(), 1);

    // The data should contain exactly 3 unique rows (duplicate ts=2 removed)
    let result = catalog
        .query::<Bar>()
        .identifiers(vec!["AUD/USD.SIM".to_string()])
        .execute()
        .unwrap();
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].bar_type, bars_a[0].bar_type);
}

#[rstest]
fn test_rust_consolidate_rejects_overlapping_files_by_default() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_bar(1), create_bar(2)], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&[create_bar(2), create_bar(3)], None, None, Some(true))
        .unwrap();
    let bar_type = create_bar(1).bar_type.to_string();

    let error = catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(&bar_type),
            None,
            None,
            None,
            None,
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Intervals are not disjoint before consolidating a directory"
    );
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
            .unwrap(),
        vec![(1, 2), (2, 3)]
    );
}

#[rstest]
fn test_rust_consolidate_overlapping_files_spans_min_start_to_max_end() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_bar(1), create_bar(10)], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&[create_bar(2), create_bar(3)], None, None, Some(true))
        .unwrap();
    let bar_type = create_bar(1).bar_type.to_string();

    let last_ts = catalog
        .query_last_timestamp(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(last_ts, Some(10));

    catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(&bar_type),
            None,
            None,
            Some(false),
            None,
        )
        .unwrap();

    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
            .unwrap(),
        vec![(1, 10)]
    );
}

#[rstest]
#[case::end_bound(&[&[1][..], &[2, 3], &[4, 6]], None, Some(5), vec![(1, 3), (4, 6)])]
#[case::start_bound(&[&[0, 2][..], &[3], &[4]], Some(1), None, vec![(0, 2), (3, 4)])]
fn test_rust_consolidate_only_merges_files_inside_the_range(
    #[case] files: &[&[u64]],
    #[case] start: Option<u64>,
    #[case] end: Option<u64>,
    #[case] expected: Vec<(u64, u64)>,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    for timestamps in files {
        let bars = timestamps
            .iter()
            .map(|&ts_init| create_bar(ts_init))
            .collect::<Vec<_>>();
        catalog.write_to_parquet(&bars, None, None, None).unwrap();
    }

    let bar_type = create_bar(1).bar_type.to_string();

    catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(&bar_type),
            start.map(UnixNanos::from),
            end.map(UnixNanos::from),
            None,
            None,
        )
        .unwrap();

    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
            .unwrap(),
        expected
    );
}

#[rstest]
fn test_rust_consolidate_index_with_deduplication() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Write bars [1, 2] and [2, 3] as separate files so ts=2 is duplicated
    let bars_a = vec![create_index_bar(1), create_index_bar(2)];
    catalog.write_to_parquet(&bars_a, None, None, None).unwrap();

    let bars_b = vec![create_index_bar(2), create_index_bar(3)];
    catalog
        .write_to_parquet(&bars_b, None, None, Some(true))
        .unwrap();

    let bar_type = bars_a[0].bar_type.to_string();

    // Sanity check: two separate files exist
    let files_before = catalog
        .query_files(
            &NautilusDataType::Bar.into(),
            Some(vec!["^SPX.CBOE".to_string()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(files_before.len(), 2);

    // Without deduplication the combined data has 4 rows (ts=2 appears twice)
    let raw = catalog
        .query::<Bar>()
        .identifiers(vec!["^SPX.CBOE".to_string()])
        .execute()
        .unwrap();
    assert_eq!(raw.len(), 4);

    // Consolidate with deduplication enabled; disable disjoint check since
    // we intentionally wrote overlapping files to seed the duplicates
    catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(&bar_type),
            None,
            None,
            Some(false),
            Some(true),
        )
        .unwrap();

    // After consolidation there should be a single file
    let files_after = catalog
        .query_files(
            &NautilusDataType::Bar.into(),
            Some(vec!["^SPX.CBOE".to_string()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(files_after.len(), 1);

    // The data should contain exactly 3 unique rows (duplicate ts=2 removed)
    let result = catalog
        .query::<Bar>()
        .identifiers(vec!["^SPX.CBOE".to_string()])
        .execute()
        .unwrap();
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].bar_type, bars_a[0].bar_type);
}

#[rstest]
#[rstest]
fn test_rust_get_missing_intervals() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(5), create_bar(6)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    let missing = catalog
        .get_missing_intervals_for_request(0, 10, &NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();

    assert_eq!(missing, vec![(0, 0), (3, 4), (7, 10)]);
}

#[rstest]
fn test_rust_reset_data_file_names() {
    let (_temp_dir, catalog) = create_temp_catalog();
    let bars = vec![create_bar(1), create_bar(2), create_bar(3)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();
    let bar_type = bars[0].bar_type.to_string();
    catalog
        .reset_data_file_names(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
            .unwrap(),
        vec![(1, 3)]
    );
}

#[rstest]
fn test_rust_extend_file_name() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Write data with a gap
    let bars1 = vec![create_bar(1)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(4)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    // Extend the first file to include the missing timestamp range
    catalog
        .extend_file_name(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            UnixNanos::from(2),
            UnixNanos::from(3),
        )
        .unwrap();

    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
        .unwrap();
    assert_eq!(intervals, vec![(1, 3), (4, 4)]);
}

#[rstest]
fn test_rust_extend_file_name_rejects_forward_overlap() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(10)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    let before = snapshot_catalog_files(&temp_dir);

    // Adjacent to the first file but overlapping the second: must fail before renaming
    let result = catalog.extend_file_name(
        &NautilusDataType::Bar.into(),
        Some(bar_type.as_str()),
        UnixNanos::from(2),
        UnixNanos::from(15),
    );
    let err = result.unwrap_err().to_string();
    assert!(err.contains("(1, 1)"), "missing original interval: {err}");
    assert!(err.contains("(1, 15)"), "missing proposed interval: {err}");
    assert!(err.contains("bars"), "missing directory: {err}");

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 1), (10, 10)],
    );

    // A failed extension must not poison later writes: reopen and append disjoint data
    let reopened = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();
    let bars3 = vec![create_bar(20)];
    reopened.write_to_parquet(&bars3, None, None, None).unwrap();
    assert_eq!(
        reopened
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 1), (10, 10), (20, 20)],
    );
}

#[rstest]
fn test_rust_extend_file_name_rejects_backward_overlap() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(5)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(10)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    let before = snapshot_catalog_files(&temp_dir);

    // Adjacent to the second file but overlapping the first: must fail before renaming
    let result = catalog.extend_file_name(
        &NautilusDataType::Bar.into(),
        Some(bar_type.as_str()),
        UnixNanos::from(5),
        UnixNanos::from(9),
    );
    let err = result.unwrap_err().to_string();
    assert!(err.contains("(10, 10)"), "missing original interval: {err}");
    assert!(err.contains("(5, 10)"), "missing proposed interval: {err}");

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(5, 5), (10, 10)],
    );
}

#[rstest]
fn test_rust_extend_file_name_rejects_shared_endpoint() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(10)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    let before = snapshot_catalog_files(&temp_dir);

    // Closed intervals sharing an endpoint overlap: (1, 10) touches (10, 10)
    let result = catalog.extend_file_name(
        &NautilusDataType::Bar.into(),
        Some(bar_type.as_str()),
        UnixNanos::from(2),
        UnixNanos::from(10),
    );
    let err = result.unwrap_err().to_string();
    assert!(err.contains("(1, 1)"), "missing original interval: {err}");
    assert!(err.contains("(1, 10)"), "missing proposed interval: {err}");

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 1), (10, 10)],
    );
}

#[rstest]
fn test_rust_extend_file_name_valid_backward_extension() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let bars = vec![create_bar(10)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    catalog
        .extend_file_name(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            UnixNanos::from(8),
            UnixNanos::from(9),
        )
        .unwrap();

    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(8, 10)],
    );
}

#[rstest]
fn test_rust_extend_file_name_rejects_reversed_bounds() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars = vec![create_bar(1)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    let before = snapshot_catalog_files(&temp_dir);

    let result = catalog.extend_file_name(
        &NautilusDataType::Bar.into(),
        Some(bar_type.as_str()),
        UnixNanos::from(10),
        UnixNanos::from(5),
    );
    let err = result.unwrap_err().to_string();
    assert!(err.contains("reversed"), "unexpected error: {err}");

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
fn test_rust_extend_file_name_rejects_overlapping_directory() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(10)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();

    // Simulate pre-existing filename damage: the first file claims (1, 15)
    let before_damage = snapshot_catalog_files(&temp_dir);
    let damaged_name = timestamps_to_filename(UnixNanos::from(1), UnixNanos::from(15));
    let old_path = temp_dir.path().join(&before_damage[0].0);
    let damaged_path = old_path.parent().unwrap().join(damaged_name);
    fs::rename(&old_path, &damaged_path).unwrap();

    let before = snapshot_catalog_files(&temp_dir);

    // No adjacent file, but the directory already overlaps: must fail without changes
    let result = catalog.extend_file_name(
        &NautilusDataType::Bar.into(),
        Some(bar_type.as_str()),
        UnixNanos::from(30),
        UnixNanos::from(40),
    );
    let err = result.unwrap_err().to_string();
    assert!(err.contains("not disjoint"), "unexpected error: {err}");

    assert_eq!(snapshot_catalog_files(&temp_dir), before);

    // An adjacent range reports the pre-existing overlap, not a would-create one
    let result = catalog.extend_file_name(
        &NautilusDataType::Bar.into(),
        Some(bar_type.as_str()),
        UnixNanos::from(11),
        UnixNanos::from(15),
    );
    let err = result.unwrap_err().to_string();
    assert!(err.contains("not disjoint"), "unexpected error: {err}");
    assert!(
        !err.contains("would create"),
        "misleading message for pre-existing overlap: {err}"
    );

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
fn test_rust_extend_file_name_timestamp_boundaries_are_noop() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars = vec![create_bar(100)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    let before = snapshot_catalog_files(&temp_dir);

    // Neither bound can be adjacent past the u64 edges: no match, no arithmetic panic
    catalog
        .extend_file_name(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            UnixNanos::from(0),
            UnixNanos::from(50),
        )
        .unwrap();
    catalog
        .extend_file_name(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            UnixNanos::from(150),
            UnixNanos::from(u64::MAX),
        )
        .unwrap();

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(100, 100)],
    );
}

#[rstest]
fn test_rust_extend_file_name_no_adjacent_file_is_noop() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars = vec![create_bar(1)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    let before = snapshot_catalog_files(&temp_dir);

    catalog
        .extend_file_name(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            UnixNanos::from(10),
            UnixNanos::from(20),
        )
        .unwrap();

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 1)],
    );
}

#[rstest]
fn test_rust_record_empty_coverage_validates_before_extending() {
    let (temp_dir, mut catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(10)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();

    CatalogWriter::record_empty_coverage(
        &mut catalog,
        NautilusDataType::Bar,
        Some(bar_type.as_str()),
        UnixNanos::from(2),
        UnixNanos::from(5),
    )
    .unwrap();
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 5), (10, 10)],
    );

    let before = snapshot_catalog_files(&temp_dir);
    let result = CatalogWriter::record_empty_coverage(
        &mut catalog,
        NautilusDataType::Bar,
        Some(bar_type.as_str()),
        UnixNanos::from(6),
        UnixNanos::from(15),
    );
    assert!(result.is_err());

    assert_eq!(snapshot_catalog_files(&temp_dir), before);
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 5), (10, 10)],
    );
}

#[rstest]
fn test_rust_extend_overlap_recovery_via_reset_file_names() {
    let (temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(10)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bar_type = bars1[0].bar_type.to_string();
    let before = snapshot_catalog_files(&temp_dir);
    assert_eq!(before.len(), 2);

    // Simulate filename-only damage: the first file claims (1, 15) while holding ts_init 1
    let damaged_name = timestamps_to_filename(UnixNanos::from(1), UnixNanos::from(15));
    let old_path = temp_dir.path().join(&before[0].0);
    let damaged_path = old_path.parent().unwrap().join(damaged_name);
    fs::rename(&old_path, &damaged_path).unwrap();
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 15), (10, 10)],
    );

    // Overlapping names block later writes
    let blocked = catalog.write_to_parquet(&[create_bar(20)], None, None, None);
    assert!(blocked.is_err());

    // Content ranges are disjoint, so resetting names repairs the directory
    catalog
        .reset_data_file_names(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 1), (10, 10)],
    );

    catalog
        .write_to_parquet(&[create_bar(20)], None, None, None)
        .unwrap();
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
            .unwrap(),
        vec![(1, 1), (10, 10), (20, 20)],
    );
}

#[rstest]
fn test_rust_reset_file_names_rejects_overlapping_content_without_renaming() {
    let (temp_dir, catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_bar(1), create_bar(3)], None, None, None)
        .unwrap();
    let bar_type = create_bar(1).bar_type.to_string();

    // A stale name lets a second file with the same content range be written beside it
    let first = snapshot_catalog_files(&temp_dir);
    let old_path = temp_dir.path().join(&first[0].0);
    let stale_name = timestamps_to_filename(UnixNanos::from(50), UnixNanos::from(50));
    fs::rename(&old_path, old_path.parent().unwrap().join(stale_name)).unwrap();
    catalog
        .write_to_parquet(
            &[create_bar(1), create_bar(2), create_bar(3)],
            None,
            None,
            None,
        )
        .unwrap();
    let before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .reset_data_file_names(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap_err()
        .to_string();

    assert_eq!(before.len(), 2);
    assert!(
        error.ends_with("content intervals are not disjoint: [(1, 3), (1, 3)]"),
        "{error}",
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
fn test_rust_reset_file_names_rejects_new_name_held_by_another_file() {
    let (temp_dir, catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_bar(1)], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&[create_bar(10)], None, None, None)
        .unwrap();
    let bar_type = create_bar(1).bar_type.to_string();

    // Swap the two names, so each file's new name is held by the other file
    let files = snapshot_catalog_files(&temp_dir);
    let first = temp_dir.path().join(&files[0].0);
    let second = temp_dir.path().join(&files[1].0);
    let swap = first.with_extension("swap");
    fs::rename(&first, &swap).unwrap();
    fs::rename(&second, &first).unwrap();
    fs::rename(&swap, &second).unwrap();
    let before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .reset_data_file_names(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap_err()
        .to_string();

    assert_eq!(before.len(), 2);
    assert!(
        error.ends_with(
            "is held by another file; rename that file to an unused interval name and retry"
        ),
        "{error}",
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
fn test_rust_write_quotes() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let quotes = vec![create_quote_tick(1), create_quote_tick(2)];
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    let loaded = catalog
        .quotes()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .execute()
        .unwrap();

    assert_eq!(loaded, quotes);
}

#[rstest]
fn test_rust_write_trades() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let trades = vec![create_trade_tick(1), create_trade_tick(2)];
    catalog.write_to_parquet(&trades, None, None, None).unwrap();

    let loaded = catalog
        .trades()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .execute()
        .unwrap();

    assert_eq!(loaded, trades);
}

// Non-ASCII ids are stored percent-encoded on disk; queries must resolve the on-disk name.
#[rstest]
fn test_query_round_trip_non_ascii_instrument_id() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let id = InstrumentId::from("CAFÉ.SIM");

    let trade = TradeTick::new(
        id,
        Price::new(1987.0, 1),
        Quantity::new(0.1, 1),
        AggressorSide::Buy,
        TradeId::from("123456"),
        UnixNanos::from(0),
        UnixNanos::from(1),
    );
    catalog
        .write_to_parquet(&[trade], None, None, None)
        .unwrap();

    let files = catalog
        .query_files(&NautilusDataType::TradeTick.into(), None, None, None)
        .unwrap();
    assert_eq!(files.len(), 1);

    let ids = Some(vec![id.to_string()]);

    // Both directory-based (optimize=true) and per-file (optimize=false) registration
    // must resolve the percent-encoded on-disk directory, with and without an id filter.
    for optimize in [true, false] {
        for identifiers in [None, ids.clone()] {
            let trades: Vec<TradeTick> = catalog
                .query()
                .maybe_identifiers(identifiers)
                .optimize_file_loading(optimize)
                .execute()
                .unwrap();
            assert_eq!(trades.len(), 1, "optimize={optimize}");
            assert_eq!(trades[0].instrument_id, id);
        }
    }
}

#[rstest]
#[case::hash("C# work")]
#[case::percent_escape("a%20b")]
#[cfg_attr(not(windows), case::question_mark("a?b"))]
fn test_query_round_trip_with_url_syntax_in_catalog_root(#[case] directory: &str) {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path().join(directory).join("catalog");
    fs::create_dir_all(&root).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&root).build().unwrap();
    let bars = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();
    let ids = Some(vec![bars[0].bar_type.to_string()]);
    for optimize in [true, false] {
        for identifiers in [None, ids.clone()] {
            let loaded: Vec<Bar> = catalog
                .query()
                .maybe_identifiers(identifiers)
                .optimize_file_loading(optimize)
                .execute()
                .unwrap();

            assert_eq!(loaded, bars, "optimize={optimize}");
        }
    }

    assert_eq!(
        catalog.reconstruct_full_uri("data/bars/file.parquet"),
        make_object_store_path(&root.to_string_lossy(), ["data/bars/file.parquet"]),
    );
}

// filter_files must match a non-ASCII id against the percent-encoded on-disk directory.
#[rstest]
fn test_filter_files_non_ascii_instrument_id() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let id = InstrumentId::from("CAFÉ.SIM");

    let trade = TradeTick::new(
        id,
        Price::new(1987.0, 1),
        Quantity::new(0.1, 1),
        AggressorSide::Buy,
        TradeId::from("123456"),
        UnixNanos::from(0),
        UnixNanos::from(1),
    );
    catalog
        .write_to_parquet(&[trade], None, None, None)
        .unwrap();

    let all_files = catalog
        .query_files(&NautilusDataType::TradeTick.into(), None, None, None)
        .unwrap();
    let filtered = catalog
        .filter_files(
            &NautilusDataType::TradeTick.into(),
            all_files,
            Some(vec![id.to_string()]),
            None,
            None,
        )
        .unwrap();

    assert_eq!(filtered.len(), 1);
}

// query_instruments_filtered must match a non-ASCII id against the percent-encoded directory.
#[rstest]
fn test_query_instruments_filtered_non_ascii_instrument_id() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let instrument_id = InstrumentId::from("CAFÉ.SIM");
    let currency_pair = CurrencyPair::build_checked(
        instrument_id,
        Symbol::from("CAFÉ"),
        Currency::from("AUD"),
        Currency::from("USD"),
        5,
        0,
        Price::new(0.00001, 5),
        Quantity::new(1.0, 0),
        None, // multiplier
        None, // lot_size
        None, // max_quantity
        None, // min_quantity
        None, // max_notional
        None, // min_notional
        None, // max_price
        None, // min_price
        None, // margin_init
        None, // margin_maint
        None, // tick_scheme
        None, // info
        UnixNanos::default(),
        UnixNanos::default(),
    )
    .unwrap();
    catalog
        .write_instruments(vec![InstrumentAny::CurrencyPair(currency_pair)])
        .unwrap();

    let ids = vec![instrument_id.to_string()];
    let read = catalog.query_instruments(Some(&ids)).unwrap();

    assert_eq!(read.len(), 1);
    assert_eq!(Instrument::id(&read[0]), instrument_id);
}

#[rstest]
fn test_instrument_catalog_reader_delegates_concrete_type_prefixes() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let currency_pair = InstrumentAny::CurrencyPair(audusd_sim());
    let crypto_perpetual = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let expected_ids = vec![
        currency_pair.id().to_string(),
        crypto_perpetual.id().to_string(),
    ];
    CatalogWriter::write_instruments(
        &mut catalog,
        &[currency_pair.clone(), crypto_perpetual.clone()],
    )
    .unwrap();

    let identifiers = CatalogReader::query_identifiers(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Instrument),
    )
    .unwrap();
    let metadata = CatalogReader::query_metadata(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Instrument),
    )
    .unwrap();
    let batches = CatalogReader::query_display_record_batches(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Instrument),
    )
    .unwrap();
    let last_ts =
        CatalogReader::query_last_timestamp(&mut catalog, NautilusDataType::Instrument, None)
            .unwrap();

    assert_eq!(identifiers, expected_ids);
    assert_eq!(metadata.len(), 2);
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].num_rows(), 2);
    assert_eq!(
        last_ts,
        Some(
            HasTsInit::ts_init(&currency_pair)
                .max(HasTsInit::ts_init(&crypto_perpetual))
                .as_u64()
        )
    );
}

// Bars match by partial (instrument-id) match against the percent-encoded bar-type
// directory; a non-ASCII id must still resolve through that branch.
#[rstest]
fn test_query_bars_non_ascii_instrument_id_partial_match() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let instrument_id = InstrumentId::from("CAFÉ.SIM");

    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::External,
    );

    let bar = Bar::new(
        bar_type,
        Price::new(1.00001, 5),
        Price::new(1.10000, 5),
        Price::new(1.00000, 5),
        Price::new(1.00000, 5),
        Quantity::new(100_000.0, 0),
        UnixNanos::from(0),
        UnixNanos::from(1),
    );
    catalog.write_to_parquet(&[bar], None, None, None).unwrap();

    // Querying by the bare instrument id only matches via the bars partial-match
    // branch, since the directory name is the full bar-type string.
    let ids = vec![instrument_id.to_string()];

    let all_files = catalog
        .query_files(&NautilusDataType::Bar.into(), None, None, None)
        .unwrap();
    let filtered = catalog
        .filter_files(
            &NautilusDataType::Bar.into(),
            all_files,
            Some(ids.clone()),
            None,
            None,
        )
        .unwrap();
    assert_eq!(filtered.len(), 1);

    for optimize in [true, false] {
        let bars: Vec<Bar> = catalog
            .query()
            .identifiers(ids.clone())
            .optimize_file_loading(optimize)
            .execute()
            .unwrap();
        assert_eq!(bars.len(), 1, "optimize={optimize}");
        assert_eq!(bars[0].bar_type.instrument_id(), instrument_id);
    }
}

#[rstest]
fn test_query_bar_identifiers_by_instrument_id_partial_match() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let bar = create_bar(1);
    let instrument_id = bar.bar_type.instrument_id().to_string();
    let bar_type = bar.bar_type.to_string();
    catalog.write_to_parquet(&[bar], None, None, None).unwrap();

    let identifiers = CatalogReader::query_identifiers(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Bar).with_identifiers(Some(vec![instrument_id])),
    )
    .unwrap();

    assert_eq!(identifiers, vec![bar_type.replace('/', "")]);
}

#[rstest]
fn test_query_identifiers_excludes_paths_without_matching_rows() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let audusd = create_quotes_for_instrument("AUD/USD.SIM", 1_000, 1);
    let ethusdt = create_quotes_for_instrument("ETH/USDT.BINANCE", 5_000, 1);
    catalog.write_to_parquet(&audusd, None, None, None).unwrap();
    catalog
        .write_to_parquet(&ethusdt, None, None, None)
        .unwrap();

    let identifiers = CatalogReader::query_identifiers(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::QuoteTick).with_where_clause(Some(
            "ts_init >= TIMESTAMP '1970-01-01 00:00:00.000003000'".to_string(),
        )),
    )
    .unwrap();

    assert_eq!(identifiers, vec!["ETHUSDT.BINANCE"]);
}

#[rstest]
fn test_rust_write_order_book_deltas() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let deltas = vec![create_order_book_delta(1), create_order_book_delta(2)];
    catalog.write_to_parquet(&deltas, None, None, None).unwrap();

    let loaded = catalog
        .query::<OrderBookDelta>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .execute()
        .unwrap();

    assert_eq!(loaded.len(), deltas.len());

    for (expected, actual) in deltas.iter().zip(&loaded) {
        assert_eq!(actual.instrument_id, expected.instrument_id);
        assert_eq!(actual.action, expected.action);
        assert_eq!(actual.flags, expected.flags);
        assert_eq!(actual.sequence, expected.sequence);
        assert_eq!(actual.ts_event, expected.ts_event);
        assert_eq!(actual.ts_init, expected.ts_init);
        assert_eq!(actual.order.side, expected.order.side);
        assert_eq!(actual.order.price, expected.order.price);
        assert_eq!(actual.order.size, expected.order.size);
        assert_eq!(actual.order.order_id, expected.order.order_id);
    }
}

#[rstest]
fn test_rust_write_order_book_depths() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let depths = vec![create_order_book_depth(1), create_order_book_depth(2)];
    catalog.write_to_parquet(&depths, None, None, None).unwrap();

    let loaded = catalog
        .query::<OrderBookDepth>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .execute()
        .unwrap();

    assert_eq!(loaded.len(), depths.len());

    for (expected, actual) in depths.iter().zip(&loaded) {
        assert_eq!(actual.instrument_id, expected.instrument_id);
        assert_eq!(actual.bid_counts, expected.bid_counts);
        assert_eq!(actual.ask_counts, expected.ask_counts);
        assert_eq!(actual.flags, expected.flags);
        assert_eq!(actual.sequence, expected.sequence);
        assert_eq!(actual.ts_event, expected.ts_event);
        assert_eq!(actual.ts_init, expected.ts_init);

        for (expected_order, actual_order) in expected
            .bids
            .iter()
            .zip(&actual.bids)
            .chain(expected.asks.iter().zip(&actual.asks))
        {
            assert_eq!(actual_order.side, expected_order.side);
            assert_eq!(actual_order.price, expected_order.price);
            assert_eq!(actual_order.size, expected_order.size);
            assert_ne!(expected_order.order_id, 0);
            assert_eq!(actual_order.order_id, expected_order.order_id);
        }
    }
}

#[rstest]
fn test_query_order_book_depth_fixture() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let source = get_test_data_file_path("nautilus/arrow/depths.parquet");
    let directory = temp_dir.path().join("data/order_book_depths/AAPL.XNAS");
    fs::create_dir_all(&directory).unwrap();
    let target = directory.join(
        nautilus_persistence::backend::parquet::paths::timestamps_to_filename(
            UnixNanos::from(200),
            UnixNanos::from(200),
        ),
    );
    fs::copy(source, target).unwrap();

    let depths = catalog
        .query::<OrderBookDepth>()
        .identifiers(vec!["AAPL.XNAS".to_string()])
        .execute()
        .unwrap();

    let expected = OrderBookDepth::new(
        InstrumentId::from("AAPL.XNAS"),
        [BookOrder::new(
            OrderSide::Buy,
            Price::new(1.2345, 4),
            Quantity::new(2.5, 1),
            0,
        )],
        [BookOrder::new(
            OrderSide::Sell,
            Price::new(1.2345, 4),
            Quantity::new(2.5, 1),
            0,
        )],
        [3],
        [3],
        32,
        7,
        UnixNanos::from(100),
        UnixNanos::from(200),
    );

    assert_eq!(depths, vec![expected]);
}

#[rstest]
fn test_rust_write_empty_order_book_depths() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let depth = OrderBookDepth::new(
        ethusdt_binance_id(),
        Vec::<BookOrder>::new(),
        Vec::<BookOrder>::new(),
        Vec::<u32>::new(),
        Vec::<u32>::new(),
        32,
        1,
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    catalog
        .write_to_parquet(std::slice::from_ref(&depth), None, None, None)
        .unwrap();
    let loaded = catalog
        .query::<OrderBookDepth>()
        .identifiers(vec![depth.instrument_id.to_string()])
        .execute()
        .unwrap();

    assert_eq!(loaded, vec![depth]);
}

#[rstest]
fn test_rust_write_and_read_account_state() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let info = Params::new(
        [
            ("total_wallet_balance".to_string(), json!("1000.00000001")),
            ("can_trade".to_string(), json!(true)),
        ]
        .into(),
    );
    let account_states = vec![
        AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Margin,
            vec![AccountBalance::new(
                Money::from("1000.00 USD"),
                Money::from("200.00 USD"),
                Money::from("800.00 USD"),
            )],
            vec![MarginBalance::new(
                Money::from("150.00 USD"),
                Money::from("75.00 USD"),
                Some(ethusdt_binance_id()),
            )],
            true,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            Some(Currency::USD()),
        )
        .with_info(Some(info)),
    ];
    let metadata = account_states[0].metadata();
    let batch = AccountState::encode_batch(&metadata, &account_states).unwrap();

    let params = Params::new([("identifier".to_string(), json!("SIM-001"))].into());
    CatalogWriter::write_records(
        &mut catalog,
        NautilusRecordType::AccountState,
        &[batch],
        Some(params),
    )
    .unwrap();

    let loaded: Vec<AccountState> = CatalogReader::query_record_batches(
        &mut catalog,
        &CatalogRecordQuery::new(NautilusRecordType::AccountState)
            .with_identifier(Some("SIM-001".to_string())),
    )
    .unwrap()
    .into_iter()
    .flat_map(|batch| {
        let schema = batch.schema();
        AccountState::decode_typed_batch(&schema.metadata().into(), batch).unwrap()
    })
    .collect();

    assert_eq!(
        serde_json::to_value(loaded).unwrap(),
        serde_json::to_value(account_states).unwrap(),
    );
}

#[rstest]
fn test_rust_write_mark_price_updates() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let mark_prices = vec![create_mark_price_update(1), create_mark_price_update(2)];
    catalog
        .write_to_parquet(&mark_prices, None, None, None)
        .unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::MarkPriceUpdate.into(),
            Some(vec!["ETH/USDT.BINANCE".to_string()]),
            None,
            None,
        )
        .unwrap();
    assert!(!files.is_empty());
}

#[rstest]
fn test_rust_write_index_price_updates() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let index_prices = vec![create_index_price_update(1), create_index_price_update(2)];
    catalog
        .write_to_parquet(&index_prices, None, None, None)
        .unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::IndexPriceUpdate.into(),
            Some(vec!["ETH/USDT.BINANCE".to_string()]),
            None,
            None,
        )
        .unwrap();
    assert!(!files.is_empty());
}

#[rstest]
fn test_rust_query_files() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(3), create_bar(4)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::Bar.into(),
            Some(vec!["AUD/USD.SIM".to_string()]),
            None,
            None,
        )
        .unwrap();

    assert_eq!(files.len(), 2);
}

#[rstest]
fn test_rust_query_files_with_multiple_files() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let bars1 = vec![create_bar(1), create_bar(2)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    let bars2 = vec![create_bar(3), create_bar(4)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    let bars3 = vec![create_bar(5), create_bar(6)];
    catalog.write_to_parquet(&bars3, None, None, None).unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::Bar.into(),
            Some(vec!["AUD/USD.SIM".to_string()]),
            None,
            None,
        )
        .unwrap();

    assert_eq!(files.len(), 3);
    assert_eq!(files, {
        let mut sorted = files.clone();
        sorted.sort();
        sorted
    });
}

#[rstest]
fn test_rust_get_intervals_empty() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some("AUD/USD.SIM"))
        .unwrap();

    assert!(intervals.is_empty());
}

#[rstest]
fn test_rust_get_intervals_for_bars_by_instrument_id_uses_matching_bar_types() {
    let (_temp_dir, catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_bar(1), create_bar(2)], None, None, None)
        .unwrap();

    let other_bar_type = BarType::new(
        ethusdt_binance_id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::External,
    );

    let other_bars = [5, 6].map(|ts_init| Bar {
        bar_type: other_bar_type,
        ..create_bar(ts_init)
    });

    catalog
        .write_to_parquet(&other_bars, None, None, None)
        .unwrap();

    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some("AUD/USD.SIM"))
        .unwrap();

    assert_eq!(intervals, vec![(1, 2)]);
}

#[rstest]
fn test_consolidate_data_by_period_basic() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data spanning multiple hours
    let bars = vec![
        create_bar(3_600_000_000_000), // 1 hour
        create_bar(3_601_000_000_000), // 1 hour + 1 second
        create_bar(7_200_000_000_000), // 2 hours
        create_bar(7_201_000_000_000), // 2 hours + 1 second
    ];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    // Consolidate by 1-hour periods
    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some("AUD/USD.SIM"),
            Some(3_600_000_000_000), // 1 hour in nanoseconds
            None,
            None,
            Some(true),
        )
        .unwrap();

    let bars = vec![
        create_bar(3_600_000_000_000), // 1 hour
        create_bar(3_601_000_000_000), // 1 hour + 1 second
        create_bar(7_200_000_000_000), // 2 hours
        create_bar(7_201_000_000_000), // 2 hours + 1 second
    ];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    // Consolidate by 1-hour periods
    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(3_600_000_000_000), // 1 hour in nanoseconds
            None,
            None,
            Some(true),
        )
        .unwrap();

    // Should have consolidated into period-based files
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();

    // The exact intervals depend on the implementation, but we should have fewer files
    assert!(!intervals.is_empty());
}

#[rstest]
fn test_consolidate_data_by_period_with_time_range() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data spanning multiple periods
    let bars = vec![
        create_bar(1000),
        create_bar(2000),
        create_bar(3000),
        create_bar(4000),
        create_bar(5000),
    ];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    // Consolidate only middle range
    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(86_400_000_000_000), // 1 day in nanoseconds
            Some(UnixNanos::from(2000)),
            Some(UnixNanos::from(4000)),
            Some(false),
        )
        .unwrap();

    // Operation should complete without error
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert!(!intervals.is_empty());
}

#[rstest]
fn test_consolidate_data_by_period_empty_data() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let bar_type = create_bar(1).bar_type.to_string();
    // Consolidate empty catalog
    let result = catalog.consolidate_data_by_period(
        &NautilusDataType::Bar.into(),
        Some(&bar_type),
        Some(86_400_000_000_000), // 1 day in nanoseconds
        None,
        None,
        Some(true),
    );

    // Should succeed with no data
    assert!(result.is_ok());
}

#[rstest]
fn test_consolidate_data_by_period_different_periods() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data spanning multiple minutes
    let bars = vec![
        create_bar(60_000_000_000),  // 1 minute
        create_bar(120_000_000_000), // 2 minutes
        create_bar(180_000_000_000), // 3 minutes
        create_bar(240_000_000_000), // 4 minutes
    ];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    // Test different period sizes
    let periods = vec![
        1_800_000_000_000,  // 30 minutes
        3_600_000_000_000,  // 1 hour
        86_400_000_000_000, // 1 day
    ];

    for period_nanos in periods {
        let result = catalog.consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(period_nanos),
            None,
            None,
            Some(true),
        );

        assert!(result.is_ok(), "Failed for period: {period_nanos}");
    }
}

#[rstest]
fn test_consolidate_data_by_period_ensure_contiguous_files_false() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create some test data
    let bars = vec![create_bar(1000), create_bar(2000), create_bar(3000)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    // Consolidate with ensure_contiguous_files=false
    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(86_400_000_000_000), // 1 day in nanoseconds
            None,
            None,
            Some(false), // Use actual data timestamps for file naming
        )
        .unwrap();

    // Operation should complete without error
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert!(!intervals.is_empty());
}

#[rstest]
fn test_consolidate_data_by_period_fragment_per_flush() {
    // Regression for #3857: fragment-per-flush catalogs (one bar per file, with the file
    // interval shaped as [ts, ts]) were split into single-file groups under the old
    // `prev_end + 1 == curr_start` rule, causing pairwise merging. Period-based grouping
    // collapses an hour's worth of single-bar files into one daily file.
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let hour_ns: u64 = 3_600_000_000_000;
    let mut last_bar_type: Option<String> = None;

    for i in 0..24 {
        let bar = create_bar(i * hour_ns + 1);
        last_bar_type = Some(bar.bar_type.to_string());
        catalog
            .write_to_parquet(&[bar], None, None, Some(true))
            .unwrap();
    }

    let bar_type = last_bar_type.unwrap();
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
            .unwrap()
            .len(),
        24
    );

    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(86_400_000_000_000),
            None,
            None,
            Some(false),
        )
        .unwrap();

    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(intervals.len(), 1);
}

#[rstest]
fn test_consolidate_catalog_by_period_basic() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data for multiple data types
    let bars = vec![create_bar(1000), create_bar(2000)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let quotes = vec![create_quote_tick(1000), create_quote_tick(2000)];
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // Consolidate entire catalog
    catalog
        .consolidate_catalog_by_period(
            Some(86_400_000_000_000), // 1 day in nanoseconds
            None,
            None,
            Some(true),
        )
        .unwrap();

    // Operation should complete without error
    let bar_type = bars[0].bar_type.to_string();
    let bar_intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    let quote_intervals = catalog
        .get_intervals(
            &NautilusDataType::QuoteTick.into(),
            Some("ETH/USDT.BINANCE"),
        )
        .unwrap();

    assert!(!bar_intervals.is_empty());
    assert!(!quote_intervals.is_empty());
}

#[rstest]
fn test_consolidate_catalog_by_period_merges_every_leaf_directory() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    for ts_init in [1000, 2000] {
        catalog
            .write_to_parquet(&[create_bar(ts_init)], None, None, None)
            .unwrap();
        catalog
            .write_to_parquet(&[create_quote_tick(ts_init)], None, None, None)
            .unwrap();
    }

    catalog
        .consolidate_catalog_by_period(Some(86_400_000_000_000), None, None, Some(false))
        .unwrap();

    let bar_files = catalog
        .query_files(&NautilusDataType::Bar.into(), None, None, None)
        .unwrap();
    let quote_files = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap();
    let bars = catalog.query::<Bar>().execute().unwrap();
    let quotes = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(bar_files.len(), 1);
    assert_eq!(quote_files.len(), 1);
    assert_eq!(bars, vec![create_bar(1000), create_bar(2000)]);
    assert_eq!(
        quotes,
        vec![create_quote_tick(1000), create_quote_tick(2000)]
    );
}

#[rstest]
fn test_consolidate_catalog_by_period_with_time_range() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data spanning multiple periods
    let bars = vec![create_bar(1000), create_bar(5000), create_bar(10000)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    // Consolidate catalog with time range
    catalog
        .consolidate_catalog_by_period(
            Some(86_400_000_000_000), // 1 day in nanoseconds
            Some(UnixNanos::from(2000)),
            Some(UnixNanos::from(8000)),
            Some(false),
        )
        .unwrap();

    // Operation should complete without error
    let bar_type = bars[0].bar_type.to_string();
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert!(!intervals.is_empty());
}

#[rstest]
fn test_consolidate_catalog_by_period_empty_catalog() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Consolidate empty catalog
    let result = catalog.consolidate_catalog_by_period(
        Some(86_400_000_000_000), // 1 day in nanoseconds
        None,
        None,
        Some(true),
    );

    // Should succeed with empty catalog
    assert!(result.is_ok());
}

#[rstest]
fn test_consolidate_catalog_by_period_default_parameters() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create some test data
    let bars = vec![create_bar(1000), create_bar(2000)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    // Consolidate with default parameters
    let result = catalog.consolidate_catalog_by_period(None, None, None, None);

    // Should use default 1-day period
    assert!(result.is_ok());
}

#[rstest]
fn test_consolidate_data_by_period_multiple_instruments() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create bars for AUD/USD
    let aud_bars = vec![create_bar(1000), create_bar(2000)];
    catalog
        .write_to_parquet(&aud_bars, None, None, None)
        .unwrap();

    // Create quotes for ETH/USDT
    let eth_quotes = vec![create_quote_tick(1000), create_quote_tick(2000)];
    catalog
        .write_to_parquet(&eth_quotes, None, None, None)
        .unwrap();

    let bar_type = aud_bars[0].bar_type.to_string();
    // Consolidate specific instrument only
    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(86_400_000_000_000), // 1 day in nanoseconds
            None,
            None,
            Some(true),
        )
        .unwrap();

    // Only AUD/USD bars should be affected
    let aud_intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    let eth_intervals = catalog
        .get_intervals(
            &NautilusDataType::QuoteTick.into(),
            Some("ETH/USDT.BINANCE"),
        )
        .unwrap();

    assert!(!aud_intervals.is_empty());
    assert!(!eth_intervals.is_empty());
}

#[rstest]
fn test_prepare_consolidation_queries_empty_intervals() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Test with empty intervals
    let intervals = vec![];
    let period_nanos = 86_400_000_000_000; // 1 day

    let queries = catalog
        .prepare_consolidation_queries("quotes", None, &intervals, period_nanos, None, None, true)
        .unwrap();

    // Should have no queries for empty intervals
    assert!(queries.is_empty());
}

#[rstest]
fn test_prepare_consolidation_queries_covers_every_period() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let queries = catalog
        .prepare_consolidation_queries("quotes", None, &[(0, 10_000)], 1, None, None, false)
        .unwrap();

    assert_eq!(queries.len(), 10_001);
    let last = queries.last().unwrap();
    assert_eq!((last.query_start, last.query_end), (10_000, 10_000));
}

#[rstest]
fn test_prepare_consolidation_queries_rejects_zero_period() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let error = catalog
        .prepare_consolidation_queries("quotes", None, &[(0, 10)], 0, None, None, false)
        .unwrap_err();

    assert_eq!(error.to_string(), "period_nanos must be positive");
}

#[rstest]
fn test_prepare_consolidation_queries_filtered_intervals() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Test with intervals that are filtered out by time range
    let intervals = vec![(1000, 2000), (3000, 4000)];
    let period_nanos = 86_400_000_000_000; // 1 day
    let start = Some(UnixNanos::from(5000)); // After all intervals
    let end = Some(UnixNanos::from(6000));

    let queries = catalog
        .prepare_consolidation_queries("quotes", None, &intervals, period_nanos, start, end, true)
        .unwrap();

    // Should have no queries since no intervals overlap with the time range
    assert!(queries.is_empty());
}

#[rstest]
fn test_generic_query_quotes() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    // Create test data
    let quotes = vec![create_quote_tick(1000), create_quote_tick(2000)];
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // query using generic typed data function
    let result = catalog
        .query::<QuoteTick>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .start(UnixNanos::from(500))
        .end(UnixNanos::from(2500))
        .optimize_file_loading(true)
        .execute()
        .unwrap();
    assert_eq!(result.len(), 2);

    // Verify the data is correct
    let q = &result[0];
    assert_eq!(q.instrument_id.to_string(), "ETH/USDT.BINANCE");
    assert_eq!(q.ts_init, UnixNanos::from(1000));
}

#[rstest]
fn test_generic_query_bars(
    #[values(AggregationSource::External, AggregationSource::Internal)] source: AggregationSource,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let mut bars = [create_bar(1000), create_bar(2000)];
    for bar in &mut bars {
        bar.bar_type = BarType::new(bar.bar_type.instrument_id(), bar.bar_type.spec(), source);
        bar.ts_event = UnixNanos::from(bar.ts_init.as_u64() - 100);
    }

    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    // query using generic typed data function
    let result = catalog
        .query::<Bar>()
        .identifiers(vec!["AUD/USD.SIM".to_string()])
        .start(UnixNanos::from(500))
        .end(UnixNanos::from(2500))
        .optimize_file_loading(true)
        .execute()
        .unwrap();
    assert_eq!(result, bars);
}

#[rstest]
fn test_write_data_enum_instrument_and_quote_round_trip() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let mut currency_pair = audusd_sim();
    currency_pair.ts_event = UnixNanos::from(1_499);
    currency_pair.ts_init = UnixNanos::from(1_500);
    let instrument = InstrumentAny::CurrencyPair(currency_pair);
    let quote = create_quote_tick(1_000);

    let data = [
        Data::Instrument(Box::new(instrument.clone())),
        Data::Quote(quote),
    ];

    catalog
        .write_data_enum(&data, Some(500.into()), Some(2_000.into()), None)
        .unwrap();

    let instruments = catalog.query_instruments(None).unwrap();
    let quotes = catalog.query::<QuoteTick>().execute().unwrap();
    let instrument_intervals = catalog
        .get_intervals(&NautilusInstrumentType::CurrencyPair.into(), None)
        .unwrap();

    assert_eq!(
        serde_json::to_value(instruments).unwrap(),
        serde_json::to_value([instrument]).unwrap()
    );
    assert_eq!(quotes, [quote]);
    assert_eq!(instrument_intervals, vec![(1_500, 1_500)]);
}

#[rstest]
fn test_write_data_enum_option_greeks_round_trip() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let greeks = vec![create_option_greeks(1000), create_option_greeks(2000)];
    let data: Vec<Data> = greeks.iter().copied().map(Data::OptionGreeks).collect();

    catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap();

    let result = catalog
        .query::<OptionGreeks>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .start(UnixNanos::from(500))
        .end(UnixNanos::from(2500))
        .execute()
        .unwrap();

    assert_eq!(result, greeks);
}

#[rstest]
fn test_write_data_enum_funding_rates_round_trip() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let funding_rates = vec![
        create_funding_rate_update(1000),
        create_funding_rate_update(2000),
    ];
    let data: Vec<Data> = funding_rates
        .iter()
        .copied()
        .map(Data::FundingRate)
        .collect();

    catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap();

    let result = catalog
        .funding_rates()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .start(UnixNanos::from(500))
        .end(UnixNanos::from(2500))
        .execute()
        .unwrap();

    assert_eq!(result, funding_rates);
}

#[rstest]
fn test_write_data_enum_groups_mixed_bar_types() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let audusd_bars = vec![create_bar(1_000), create_bar(2_000)];
    let index_bars = vec![create_index_bar(1_500)];
    let mut data: Vec<Data> = audusd_bars.iter().copied().map(Data::Bar).collect();
    data.extend(index_bars.iter().copied().map(Data::Bar));

    // Interleaved bar types in one write must be grouped, not written under the
    // first element's bar type
    catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap();

    let audusd_result = catalog
        .bars()
        .identifiers(vec![audusd_bars[0].bar_type.to_string()])
        .execute()
        .unwrap();
    let index_result = catalog
        .bars()
        .identifiers(vec![index_bars[0].bar_type.to_string()])
        .execute()
        .unwrap();

    assert_eq!(audusd_result, audusd_bars);
    assert_eq!(index_result, index_bars);
}

#[rstest]
fn test_parquet_preserves_last_mark_and_index_at_same_timestamp() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let input = [
        ("LAST", "1.00001"),
        ("MARK", "1.00002"),
        ("INDEX", "1.00003"),
    ]
    .map(|(source, close)| {
        let price = Price::from(close);

        Bar {
            bar_type: BarType::from(format!("AUD/USD.SIM-1-MINUTE-{source}-EXTERNAL").as_str()),
            open: price,
            high: price,
            low: price,
            close: price,
            ..create_bar(1_000)
        }
    });

    catalog
        .write_data_enum(&input.map(Data::Bar), None, None, Some(false))
        .unwrap();

    for bar in input {
        let result = catalog
            .bars()
            .identifiers(vec![bar.bar_type.to_string()])
            .execute()
            .unwrap();
        assert_eq!(result, vec![bar]);
    }
}

#[rstest]
fn test_write_to_parquet_rejects_mixed_bar_types() {
    let (_temp_dir, catalog) = create_temp_catalog();
    let mixed = vec![create_bar(1_000), create_index_bar(2_000)];

    let result = catalog.write_to_parquet(&mixed, None, None, Some(false));

    assert!(
        result.is_err(),
        "mixed bar types in a single write must error, was {result:?}"
    );
}

#[rstest]
fn test_generic_query_empty_result() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // query with no matching data
    let result = catalog
        .query::<QuoteTick>()
        .identifiers(vec!["NONEXISTENT".to_string()])
        .start(UnixNanos::from(500))
        .end(UnixNanos::from(2500))
        .optimize_file_loading(true)
        .execute()
        .unwrap();
    assert!(result.is_empty());
}

#[rstest]
fn test_generic_query_with_where_clause() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data
    let quotes = vec![create_quote_tick(1000), create_quote_tick(2000)];
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // query with WHERE clause
    let result = catalog
        .query::<QuoteTick>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .start(UnixNanos::from(500))
        .end(UnixNanos::from(2500))
        .where_clause("ts_init >= TIMESTAMP '1970-01-01 00:00:00.000001500'")
        .optimize_file_loading(true)
        .execute()
        .unwrap();

    // should only return the second quote
    assert_eq!(result.len(), 1);
}

#[rstest]
fn test_generic_consolidate_data_by_period_quotes() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create multiple small files with contiguous timestamps
    for i in 0..3 {
        let quotes = vec![create_quote_tick(1000 + i)];
        catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    }

    // Verify we have multiple files initially
    let initial_intervals = catalog
        .get_intervals(
            &NautilusDataType::QuoteTick.into(),
            Some("ETH/USDT.BINANCE"),
        )
        .unwrap();
    assert_eq!(initial_intervals.len(), 3);

    // consolidate using generic function
    catalog
        .consolidate_data_by_period_generic::<QuoteTick>(
            Some("ETH/USDT.BINANCE"),
            Some(86_400_000_000_000), // 1 day in nanoseconds
            None,
            None,
            Some(true),
        )
        .unwrap();

    // should have fewer files after consolidation
    let final_intervals = catalog
        .get_intervals(
            &NautilusDataType::QuoteTick.into(),
            Some("ETH/USDT.BINANCE"),
        )
        .unwrap();
    assert!(final_intervals.len() <= initial_intervals.len());
}

#[rstest]
fn test_generic_consolidate_data_by_period_bars() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create multiple small files with contiguous timestamps
    let mut bars_list = Vec::new();

    for i in 0..3 {
        let bars = vec![create_bar(1000 + i)];
        bars_list.push(bars[0]);
        catalog.write_to_parquet(&bars, None, None, None).unwrap();
    }

    let bar_type = bars_list[0].bar_type.to_string();
    // Verify we have multiple files initially
    let initial_intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
        .unwrap();
    assert_eq!(initial_intervals.len(), 3);

    // consolidate using generic function
    catalog
        .consolidate_data_by_period_generic::<Bar>(
            Some(bar_type.as_str()),
            Some(86_400_000_000_000), // 1 day in nanoseconds
            None,
            None,
            Some(true),
        )
        .unwrap();

    // should have fewer files after consolidation
    let final_intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert!(final_intervals.len() <= initial_intervals.len());
}

#[rstest]
fn test_generic_consolidate_data_by_period_keeps_skipped_target() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let period = 10;
    let file1_ts = [3, 6];
    let file2_ts = [12, 14];
    let file3_ts = [16];

    for timestamps in [&file1_ts[..], &file2_ts[..], &file3_ts[..]] {
        let bars: Vec<Bar> = timestamps.iter().copied().map(create_bar).collect();
        catalog
            .write_to_parquet(&bars, None, None, Some(true))
            .unwrap();
    }

    let bar_type = create_bar(file1_ts[0]).bar_type.to_string();
    catalog
        .consolidate_data_by_period_generic::<Bar>(
            Some(bar_type.as_str()),
            Some(period),
            None,
            None,
            Some(false),
        )
        .unwrap();

    let bars = catalog
        .query::<Bar>()
        .identifiers(vec![bar_type.clone()])
        .execute()
        .unwrap();
    let timestamps: Vec<u64> = bars.iter().map(|bar| bar.ts_init.as_u64()).collect();

    assert_eq!(
        timestamps,
        vec![
            file1_ts[0],
            file1_ts[1],
            file2_ts[0],
            file2_ts[1],
            file3_ts[0]
        ]
    );
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert!(intervals.contains(&(file1_ts[0], file1_ts[1])));
    assert!(intervals.contains(&(file2_ts[0], file3_ts[0])));
}

#[rstest]
fn test_generic_consolidate_data_by_period_empty_catalog() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // consolidate empty catalog
    let result = catalog.consolidate_data_by_period_generic::<QuoteTick>(
        Some("ETH/USDT.BINANCE"),
        Some(86_400_000_000_000), // 1 day in nanoseconds
        None,
        None,
        Some(true),
    );

    // should succeed with empty catalog
    assert!(result.is_ok());
}

#[rstest]
fn test_generic_consolidate_data_by_period_with_time_range() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data spanning multiple periods
    let quotes = vec![
        create_quote_tick(1000),
        create_quote_tick(5000),
        create_quote_tick(10000),
    ];

    for quote in quotes {
        catalog
            .write_to_parquet(&[quote], None, None, None)
            .unwrap();
    }

    // consolidate with time range
    catalog
        .consolidate_data_by_period_generic::<QuoteTick>(
            Some("ETH/USDT.BINANCE"),
            Some(86_400_000_000_000), // 1 day in nanoseconds
            Some(UnixNanos::from(2000)),
            Some(UnixNanos::from(8000)),
            Some(false),
        )
        .unwrap();

    // operation should complete without error
    let intervals = catalog
        .get_intervals(
            &NautilusDataType::QuoteTick.into(),
            Some("ETH/USDT.BINANCE"),
        )
        .unwrap();
    assert!(!intervals.is_empty());
}

#[rstest]
fn test_consolidation_workflow_end_to_end() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create multiple small files
    let mut bars_list = Vec::new();

    for i in 0..5 {
        let bars = vec![create_bar(1000 + i * 1000)];
        bars_list.push(bars[0]);
        catalog.write_to_parquet(&bars, None, None, None).unwrap();
    }

    let bar_type = bars_list[0].bar_type.to_string();
    // Verify we have multiple files initially
    let initial_intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(bar_type.as_str()))
        .unwrap();
    assert_eq!(initial_intervals.len(), 5);

    // consolidate all files
    catalog
        .consolidate_data(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            None,
            None,
            Some(false),
            None,
        )
        .unwrap();

    // should have fewer files after consolidation
    let final_intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert!(final_intervals.len() <= initial_intervals.len());
}

#[rstest]
fn test_consolidation_preserves_data_integrity() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data with contiguous timestamps
    let original_bars = vec![create_bar(1000), create_bar(1001), create_bar(1002)];

    // Write each bar separately to create multiple files
    for bar in &original_bars {
        catalog.write_to_parquet(&[*bar], None, None, None).unwrap();
    }

    let bar_type = original_bars[0].bar_type.to_string();
    // consolidate the data
    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Bar.into(),
            Some(bar_type.as_str()),
            Some(86_400_000_000_000), // 1 day in nanoseconds
            None,
            None,
            Some(true),
        )
        .unwrap();

    // data should still be accessible after consolidation
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();

    // Should have at least one interval covering our data
    assert!(!intervals.is_empty());

    // The consolidated interval should cover all our original timestamps
    let min_ts = intervals.iter().map(|(start, _)| *start).min().unwrap();
    let max_ts = intervals.iter().map(|(_, end)| *end).max().unwrap();

    assert!(min_ts <= 1000);
    assert!(max_ts >= 1002);
}

#[rstest]
fn test_check_ascending_timestamps_error() {
    let data = vec![create_quote_tick(2), create_quote_tick(1)];
    let result = ParquetDataCatalog::check_ascending_timestamps(&data, "dummy");
    assert!(result.is_err());
}

#[rstest]
fn test_to_object_path_trailing_slash() {
    // Create catalog with base path that contains a trailing slash
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("catalog");
    std::fs::create_dir_all(&base_dir).unwrap();

    let catalog = ParquetDataCatalog::builder()
        .uri(&base_dir)
        .build()
        .unwrap();

    // Build a sample path under the catalog base
    let sample_path = format!(
        "{}/data/quotes/XYZ/2021-01-01T00-00-00-000000000Z_2021-01-01T00-00-01-000000000Z.parquet",
        base_dir.to_string_lossy()
    );

    let object_path = catalog.to_object_path(&sample_path).unwrap();

    assert!(
        !object_path
            .as_ref()
            .starts_with(base_dir.to_string_lossy().as_ref())
    );
    assert_eq!(
        object_path.as_ref(),
        "data/quotes/XYZ/2021-01-01T00-00-00-000000000Z_2021-01-01T00-00-01-000000000Z.parquet"
    );

    let sibling_path = format!(
        "{}/data/quotes/file.parquet",
        base_dir.with_file_name("catalog2").display()
    );
    let sibling_object_path = catalog.to_object_path(&sibling_path).unwrap();
    let mut expected = sibling_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string();

    if cfg!(target_os = "windows") {
        expected = expected.replace(':', "%3A");
    }

    assert_eq!(sibling_object_path.as_ref(), expected);
    assert!(sibling_object_path.as_ref().contains("catalog2/data"));
}

#[cfg(feature = "cloud")]
#[rstest]
fn test_remote_to_object_path_preserves_base_path() {
    let catalog = ParquetDataCatalog::builder()
        .uri("s3://bucket/base/path")
        .build()
        .unwrap();

    let relative = catalog.to_object_path("data/quotes/file.parquet").unwrap();
    assert_eq!(relative.as_ref(), "base/path/data/quotes/file.parquet");

    let with_base = catalog
        .to_object_path("base/path/data/quotes/file.parquet")
        .unwrap();
    assert_eq!(with_base.as_ref(), "base/path/data/quotes/file.parquet");

    let full_uri = catalog
        .to_object_path("s3://bucket/base/path/data/quotes/file.parquet")
        .unwrap();
    assert_eq!(full_uri.as_ref(), "base/path/data/quotes/file.parquet");

    let parsed = catalog
        .to_object_path_parsed("data/quotes/file.parquet")
        .unwrap();
    assert_eq!(parsed.as_ref(), "base/path/data/quotes/file.parquet");

    let parsed_with_base = catalog
        .to_object_path_parsed("base/path/data/quotes/file.parquet")
        .unwrap();
    assert_eq!(
        parsed_with_base.as_ref(),
        "base/path/data/quotes/file.parquet"
    );

    let parsed_full_uri = catalog
        .to_object_path_parsed("s3://bucket/base/path/data/quotes/file.parquet")
        .unwrap();
    assert_eq!(
        parsed_full_uri.as_ref(),
        "base/path/data/quotes/file.parquet"
    );

    let parsed_encoded = catalog
        .to_object_path_parsed("base/path/data/%5E/file.parquet")
        .unwrap();
    assert_eq!(parsed_encoded.as_ref(), "base/path/data/%5E/file.parquet");
}

#[cfg(feature = "cloud")]
#[rstest]
fn test_remote_to_object_path_rejects_cross_store_uri() {
    let catalog = ParquetDataCatalog::builder()
        .uri("s3://bucket/base/path")
        .build()
        .unwrap();

    // Different bucket on the same scheme
    let cross_bucket = catalog.to_object_path("s3://other-bucket/data/quotes/file.parquet");
    let err = cross_bucket.unwrap_err().to_string();
    assert!(err.contains("Cross-store"), "unexpected error: {err}");
    assert!(err.contains("other-bucket"), "unexpected error: {err}");

    // Different scheme entirely
    let cross_scheme = catalog.to_object_path("gs://bucket/base/path/data/quotes/file.parquet");
    assert!(cross_scheme.is_err());

    // Cross-store error also surfaces through the parsed (no percent-encoding) variant
    let parsed_cross = catalog
        .to_object_path_parsed("https://elsewhere.example.com/file.parquet")
        .unwrap_err()
        .to_string();
    assert!(
        parsed_cross.contains("Cross-store"),
        "unexpected error: {parsed_cross}"
    );
}

#[cfg(feature = "cloud")]
#[rstest]
fn test_from_uri_rejects_base_path_that_paths_change() {
    let uri = "s3://test-bucket/préfix";

    let error = ParquetDataCatalog::builder()
        .uri(uri)
        .build()
        .err()
        .unwrap()
        .to_string();

    assert_eq!(
        error,
        format!(
            "Storage URI '{uri}' has a base path that URL parsing or object-store path encoding \
             changes; use a base path without spaces, non-ASCII, or reserved characters"
        )
    );
}

#[cfg(feature = "cloud")]
#[rstest]
fn test_is_remote_uri() {
    // Test S3 URIs
    let s3_catalog = ParquetDataCatalog::builder()
        .uri("s3://bucket/path")
        .build()
        .unwrap();
    assert!(s3_catalog.is_remote_uri());
}

#[rstest]
fn test_extract_data_cls_and_identifier_from_path_moved() {
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("catalog");
    std::fs::create_dir_all(&base_dir).unwrap();

    let catalog = ParquetDataCatalog::builder()
        .uri(&base_dir)
        .build()
        .unwrap();

    // Test path with instrument ID
    let path_with_id = format!("{}/data/quotes/BTCUSD", base_dir.to_string_lossy());
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(&path_with_id)
        .unwrap();
    assert_eq!(data_cls, Some("quotes".to_string()));
    assert_eq!(identifier, Some("BTCUSD".to_string()));

    // Test path without instrument ID
    let path_without_id = format!("{}/data/trades", base_dir.to_string_lossy());
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(&path_without_id)
        .unwrap();
    assert_eq!(data_cls, Some("trades".to_string()));
    assert_eq!(identifier, None);

    // Test custom data path with identifier
    let path_custom_with_id = format!(
        "{}/data/custom/RustTestCustomData/RUST.TEST",
        base_dir.to_string_lossy()
    );
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(&path_custom_with_id)
        .unwrap();
    assert_eq!(data_cls, Some("custom/RustTestCustomData".to_string()));
    assert_eq!(identifier, Some("RUST.TEST".to_string()));

    // Test custom data path with identifier subdirs
    let path_custom_subdirs = format!("{}/data/custom/MyType/foo/bar", base_dir.to_string_lossy());
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(&path_custom_subdirs)
        .unwrap();
    assert_eq!(data_cls, Some("custom/MyType".to_string()));
    assert_eq!(identifier, Some("foo/bar".to_string()));

    // Test custom data path without identifier
    let path_custom_no_id = format!("{}/data/custom/MyType", base_dir.to_string_lossy());
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(&path_custom_no_id)
        .unwrap();
    assert_eq!(data_cls, Some("custom/MyType".to_string()));
    assert_eq!(identifier, None);

    // Test legacy custom data directory without identifier
    let path_custom_no_id = format!("{}/data/custom_my_type", base_dir.to_string_lossy());
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(&path_custom_no_id)
        .unwrap();
    assert_eq!(data_cls, Some("custom_my_type".to_string()));
    assert_eq!(identifier, None);

    // Test invalid path
    let invalid_path = "/invalid/path";
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(invalid_path)
        .unwrap();
    assert_eq!(data_cls, None);
    assert_eq!(identifier, None);
}

#[rstest]
#[case::base_with_data_segment("data/catalog", "data/catalog/data/quotes/BTCUSD.SIM")]
#[case::nested_base("catalog", "catalog/data/quotes/BTCUSD.SIM")]
#[case::root_base("", "data/quotes/BTCUSD.SIM")]
fn test_extract_data_cls_and_identifier_from_path_strips_the_base_path(
    #[case] base_path: &str,
    #[case] directory: &str,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    catalog.base_path = base_path.to_string();
    catalog.original_uri = format!("s3://test-bucket/{base_path}");

    let parsed = catalog
        .extract_data_cls_and_identifier_from_path(directory)
        .unwrap();

    assert_eq!(
        parsed,
        (Some("quotes".to_string()), Some("BTCUSD.SIM".to_string()))
    );
}

#[rstest]
fn test_delete_catalog_range_on_remote_base_path_with_data_segment() {
    let (temporary, mut catalog) = create_temp_catalog();
    catalog.base_path = "data/catalog".to_string();
    catalog.original_uri = "s3://test-bucket/data/catalog".to_string();
    catalog.object_store = Arc::new(LocalFileSystem::new_with_prefix(temporary.path()).unwrap());
    let quotes = create_quotes_for_instrument("BTCUSD.SIM", 1_000, 2);
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    catalog.delete_catalog_range(None, None).unwrap();

    let remaining = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap();
    assert!(remaining.is_empty(), "files remained: {remaining:?}");
}

#[rstest]
fn test_delete_data_range_on_custom_type_path() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let instrument_id = InstrumentId::from("RUST.DELETE");
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

    for (value, ts) in [(1.0, 10_u64), (2.0, 20_u64), (3.0, 30_u64)] {
        let item = RustTestCustomData {
            instrument_id,
            value,
            flag: true,
            ts_event: UnixNanos::from(ts),
            ts_init: UnixNanos::from(ts),
        };

        catalog
            .write_custom_data_batch(
                vec![CustomData::new(Arc::new(item), data_type.clone())],
                None,
                None,
                Some(true),
            )
            .unwrap();
    }

    catalog
        .delete_data_range(
            &NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            },
            Some("RUST.DELETE"),
            Some(UnixNanos::from(15)),
            Some(UnixNanos::from(25)),
        )
        .unwrap();

    let rows = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&["RUST.DELETE".to_string()]),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    let values: Vec<f64> = rows
        .iter()
        .map(|row| {
            let Data::Custom(custom) = row else {
                panic!("Expected custom data");
            };

            custom
                .data
                .as_any()
                .downcast_ref::<RustTestCustomData>()
                .unwrap()
                .value
        })
        .collect();

    assert_eq!(values, vec![1.0, 3.0]);
}

/// Ensures custom data path built by `make_path_custom_data` (via custom module) matches
/// the format expected by `extract_data_cls_and_identifier_from_path`.
#[rstest]
fn test_make_path_custom_data_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("catalog");
    std::fs::create_dir_all(&base_dir).unwrap();

    let catalog = ParquetDataCatalog::builder()
        .uri(&base_dir)
        .build()
        .unwrap();

    let path_no_id = catalog.make_path_custom_data("MyCustomType", None).unwrap();
    assert!(path_no_id.contains("data/custom/MyCustomType"));
    let (data_cls, identifier) = catalog
        .extract_data_cls_and_identifier_from_path(&path_no_id)
        .unwrap();
    assert_eq!(data_cls.as_deref(), Some("custom/MyCustomType"));
    assert_eq!(identifier, None);

    let path_with_id = catalog
        .make_path_custom_data("RustTestCustomData", Some("RUST.TEST"))
        .unwrap();
    assert!(path_with_id.contains("data/custom/RustTestCustomData"));
    let (data_cls2, identifier2) = catalog
        .extract_data_cls_and_identifier_from_path(&path_with_id)
        .unwrap();
    assert_eq!(data_cls2.as_deref(), Some("custom/RustTestCustomData"));
    assert_eq!(identifier2.as_deref(), Some("RUST.TEST"));

    let path_with_slashes = catalog
        .make_path_custom_data("RustTestCustomData", Some("foo//bar"))
        .unwrap();
    assert!(path_with_slashes.contains("data/custom/RustTestCustomData/foobar"));
    let (data_cls3, identifier3) = catalog
        .extract_data_cls_and_identifier_from_path(&path_with_slashes)
        .unwrap();
    assert_eq!(data_cls3.as_deref(), Some("custom/RustTestCustomData"));
    assert_eq!(identifier3.as_deref(), Some("foobar"));
}

#[rstest]
fn test_group_contiguous_intervals_moved() {
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("catalog");
    std::fs::create_dir_all(&base_dir).unwrap();

    let catalog = ParquetDataCatalog::builder()
        .uri(&base_dir)
        .build()
        .unwrap();

    // Legacy chunked files: gap of 1ns, one group regardless of period
    let intervals = vec![(1, 5), (6, 10), (11, 15)];
    let groups = catalog.group_contiguous_intervals(&intervals, 1);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], intervals);

    // Non-contiguous intervals (gaps of 3 and 2) split under a tight period
    let intervals = vec![(1, 5), (8, 10), (12, 15)];
    let groups = catalog.group_contiguous_intervals(&intervals, 1);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0], vec![(1, 5)]);
    assert_eq!(groups[1], vec![(8, 10)]);
    assert_eq!(groups[2], vec![(12, 15)]);

    // Same intervals collapse into one group when the period tolerates the gaps
    let groups = catalog.group_contiguous_intervals(&intervals, 5);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], intervals);

    // Fragment-per-flush pattern (one bar per file, start == end): consecutive intervals
    // are separated by the bar interval (one hour), not by 1ns. The old contiguity rule
    // split these into single-file groups; the period-based rule collapses them under a
    // 1-day period.
    let hour: u64 = 3_600_000_000_000;
    let day: u64 = 86_400_000_000_000;
    let intervals = vec![(0, 0), (hour, hour), (2 * hour, 2 * hour)];
    let groups = catalog.group_contiguous_intervals(&intervals, day);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], intervals);

    // Same fragment-per-flush intervals split under a tight (sub-hour) period
    let groups = catalog.group_contiguous_intervals(&intervals, 60);
    assert_eq!(groups.len(), 3);

    // Empty intervals
    let intervals: Vec<(u64, u64)> = vec![];
    let groups = catalog.group_contiguous_intervals(&intervals, 1);
    assert_eq!(groups.len(), 0);

    // Single interval
    let intervals = vec![(1, 5)];
    let groups = catalog.group_contiguous_intervals(&intervals, 1);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], vec![(1, 5)]);

    // Boundary: gap exactly equal to period merges (comparison is strict `>`)
    let period: u64 = 1_000;
    let intervals = vec![(0, 0), (period, period)];
    let groups = catalog.group_contiguous_intervals(&intervals, period);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], intervals);

    // Boundary: one nanosecond past the period splits
    let intervals = vec![(0, 0), (period + 1, period + 1)];
    let groups = catalog.group_contiguous_intervals(&intervals, period);
    assert_eq!(groups.len(), 2);
}

#[rstest]
fn test_prepare_consolidation_queries_basic_moved() {
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("catalog");
    std::fs::create_dir_all(&base_dir).unwrap();

    let catalog = ParquetDataCatalog::builder()
        .uri(&base_dir)
        .build()
        .unwrap();

    // Test basic period consolidation
    let intervals = vec![(1000, 5000), (5001, 10000)];
    let period_nanos = 86_400_000_000_000; // 1 day

    let queries = catalog
        .prepare_consolidation_queries("quotes", None, &intervals, period_nanos, None, None, true)
        .unwrap();

    // Should have at least one query for the period
    assert!(!queries.is_empty());

    // All queries should have valid timestamps
    for query in &queries {
        assert!(query.query_start <= query.query_end);
    }
}

#[rstest]
#[expect(clippy::needless_collect)] // Collect needed for .len() and .iter().find()
fn test_prepare_consolidation_queries_with_splits_moved() {
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("catalog");
    std::fs::create_dir_all(&base_dir).unwrap();

    let catalog = ParquetDataCatalog::builder()
        .uri(&base_dir)
        .build()
        .unwrap();

    // Test with interval splitting
    // File: [1000, 5000], Request: start=2000, end=4000
    // Should result in split queries for [1000, 1999] and [4001, 5000], plus consolidation for [2000, 4000]
    let intervals = vec![(1000, 5000)];
    let period_nanos = 86_400_000_000_000; // 1 day
    let start = Some(UnixNanos::from(2000));
    let end = Some(UnixNanos::from(4000));

    let queries = catalog
        .prepare_consolidation_queries(
            "quotes",
            Some("EURUSD"),
            &intervals,
            period_nanos,
            start,
            end,
            false,
        )
        .unwrap();

    // Should have split queries and consolidation queries
    // Split queries are those that preserve data outside the consolidation range
    let split_queries: Vec<_> = queries
        .iter()
        .filter(|q| q.query_start == 1000 || q.query_start == 4001)
        .collect();
    let consolidation_queries: Vec<_> = queries
        .iter()
        .filter(|q| q.query_start != 1000 && q.query_start != 4001)
        .collect();

    assert_eq!(split_queries.len(), 2, "Should have 2 split queries");
    assert!(
        !consolidation_queries.is_empty(),
        "Should have consolidation queries"
    );

    // Verify split before query
    let split_before = split_queries.iter().find(|q| q.query_start == 1000);
    assert!(split_before.is_some(), "Should have split before query");
    let split_before = split_before.unwrap();
    assert_eq!(split_before.query_end, 1999);
    assert!(!split_before.use_period_boundaries);

    // Verify split after query
    let split_after = split_queries.iter().find(|q| q.query_start == 4001);
    assert!(split_after.is_some(), "Should have split after query");
    let split_after = split_after.unwrap();
    assert_eq!(split_after.query_end, 5000);
    assert!(!split_after.use_period_boundaries);
}

#[cfg(feature = "cloud")]
#[rstest]
fn test_is_remote_uri_extended_moved() {
    // Test GCS URIs
    let gcs_catalog = ParquetDataCatalog::builder()
        .uri("gs://bucket/path")
        .build()
        .unwrap();
    assert!(gcs_catalog.is_remote_uri());

    let gcs2_catalog = ParquetDataCatalog::builder()
        .uri("gcs://bucket/path")
        .build()
        .unwrap();
    assert!(gcs2_catalog.is_remote_uri());

    // Test Azure URIs
    let azure_test_options = Some(
        [("account_name".to_string(), "test".to_string())]
            .iter()
            .cloned()
            .collect(),
    );
    let azure_catalog = ParquetDataCatalog::builder()
        .uri("az://container/path")
        .maybe_storage_options(azure_test_options)
        .build()
        .unwrap();
    assert!(azure_catalog.is_remote_uri());

    let abfs_catalog = ParquetDataCatalog::builder()
        .uri("abfs://container@account.dfs.core.windows.net/path")
        .build()
        .unwrap();
    assert!(abfs_catalog.is_remote_uri());

    // Test HTTP URIs
    let http_catalog = ParquetDataCatalog::builder()
        .uri("http://example.com/path")
        .build()
        .unwrap();
    assert!(http_catalog.is_remote_uri());

    let https_catalog = ParquetDataCatalog::builder()
        .uri("https://example.com/path")
        .build()
        .unwrap();
    assert!(https_catalog.is_remote_uri());

    // Test local paths (should not be remote)
    let tmp = tempfile::tempdir().unwrap();
    let local_catalog = ParquetDataCatalog::builder()
        .uri(tmp.path())
        .build()
        .unwrap();
    assert!(!local_catalog.is_remote_uri());

    let tmp_file = tempfile::tempdir().unwrap();
    let file_uri = format!("file://{}", tmp_file.path().display());
    let file_catalog = ParquetDataCatalog::builder()
        .uri(&file_uri)
        .build()
        .unwrap();
    assert!(!file_catalog.is_remote_uri());
}

#[cfg(feature = "cloud")]
#[rstest]
fn test_reconstruct_full_uri_moved() {
    // Test S3 URI reconstruction
    let s3_catalog = ParquetDataCatalog::builder()
        .uri("s3://bucket/base/path")
        .build()
        .unwrap();
    let reconstructed = s3_catalog.reconstruct_full_uri("data/quotes/file.parquet");
    assert_eq!(
        reconstructed,
        "s3://bucket/base/path/data/quotes/file.parquet"
    );

    // Test GCS URI reconstruction
    let gcs_catalog = ParquetDataCatalog::builder()
        .uri("gs://bucket/base/path")
        .build()
        .unwrap();
    let reconstructed = gcs_catalog.reconstruct_full_uri("data/trades/file.parquet");
    assert_eq!(
        reconstructed,
        "gs://bucket/base/path/data/trades/file.parquet"
    );

    // Test Azure URI reconstruction
    let azure_test_options = Some(
        [("account_name".to_string(), "test".to_string())]
            .iter()
            .cloned()
            .collect(),
    );
    let azure_catalog = ParquetDataCatalog::builder()
        .uri("az://container/path")
        .maybe_storage_options(azure_test_options)
        .build()
        .unwrap();
    let reconstructed = azure_catalog.reconstruct_full_uri("data/bars/file.parquet");
    assert_eq!(reconstructed, "az://container/path/data/bars/file.parquet");

    // Test HTTP URI reconstruction
    let http_catalog = ParquetDataCatalog::builder()
        .uri("https://example.com:9000/base/path")
        .build()
        .unwrap();
    let reconstructed = http_catalog.reconstruct_full_uri("data/quotes/file.parquet");
    assert_eq!(
        reconstructed,
        "https://example.com:9000/base/path/data/quotes/file.parquet"
    );

    // Test ABFS URI reconstruction preserves the container in the authority
    let abfs_catalog = ParquetDataCatalog::builder()
        .uri("abfs://container@account.dfs.core.windows.net/base/path")
        .build()
        .unwrap();
    let reconstructed = abfs_catalog.reconstruct_full_uri("data/quotes/file.parquet");
    assert_eq!(
        reconstructed,
        "abfs://container@account.dfs.core.windows.net/base/path/data/quotes/file.parquet"
    );

    let reconstructed = s3_catalog.reconstruct_full_uri("data/%5E/file.parquet");
    assert_eq!(reconstructed, "s3://bucket/base/path/data/%5E/file.parquet");

    let full_uri = "s3://bucket/base/path/data/quotes/file.parquet";
    assert_eq!(
        s3_catalog.reconstruct_full_uri(full_uri),
        "s3://bucket/base/path/data/quotes/file.parquet"
    );

    // Test local path (should return full absolute path)
    let tmp = tempfile::tempdir().unwrap();
    let local_catalog = ParquetDataCatalog::builder()
        .uri(tmp.path())
        .build()
        .unwrap();
    let reconstructed = local_catalog.reconstruct_full_uri("data/quotes/file.parquet");
    let expected = format!("{}/data/quotes/file.parquet", tmp.path().display());
    assert_eq!(reconstructed, expected);
}

#[rstest]
fn test_delete_data_range_complete_file_deletion() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
    ];

    // Write data
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // Verify initial state
    let initial_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(initial_data.len(), 2);

    // delete all data
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(3_000_000_000)),
        )
        .unwrap();

    // verify deletion
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 0);
}

#[rstest]
fn test_delete_data_range_removes_replay_identity_suffix() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
    ];
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    let files = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap();
    assert_eq!(files.len(), 1);
    let path = std::path::PathBuf::from(&files[0]);

    let path = if path.is_absolute() {
        path
    } else {
        temp_dir.path().join(path)
    };

    let stem = path.file_stem().unwrap().to_str().unwrap();
    let suffixed = path.with_file_name(format!("{stem}_abcdef0123456789.parquet"));
    fs::rename(&path, &suffixed).unwrap();

    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            None,
            None,
        )
        .unwrap();

    let remaining = catalog.query::<QuoteTick>().execute().unwrap();
    assert!(remaining.is_empty());
    assert!(!suffixed.exists());
}

#[derive(Debug)]
struct FailingStore {
    inner: Arc<dyn object_store::ObjectStore>,
    failure: StoreFailure,
}

impl Display for FailingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reject-delete")
    }
}

#[async_trait::async_trait]
impl object_store::ObjectStore for FailingStore {
    async fn put_opts(
        &self,
        location: &object_store::path::Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        let publishing = location.as_ref().ends_with(".parquet");
        if publishing && matches!(self.failure, StoreFailure::PublishBefore) {
            return Err(object_store::Error::Generic {
                store: "fail-store",
                source: Box::new(std::io::Error::other("injected publish failure")),
            });
        }

        let result = self.inner.put_opts(location, payload, opts).await?;

        if publishing && matches!(self.failure, StoreFailure::PublishAfter) {
            return Err(object_store::Error::Generic {
                store: "fail-store",
                source: Box::new(std::io::Error::other("injected publish failure")),
            });
        }

        Ok(result)
    }

    async fn put_multipart_opts(
        &self,
        location: &object_store::path::Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &object_store::path::Path,
        mut options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        if let StoreFailure::ReadOutside(root) = &self.failure
            && !location.prefix_matches(root)
        {
            return Err(object_store::Error::Generic {
                store: "scoped-store",
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "outside catalog prefix",
                )),
            });
        }

        let versioned = matches!(self.failure, StoreFailure::VersionedDeleteAfter(_));
        if versioned {
            options.version = None;
        }

        let mut result = self.inner.get_opts(location, options).await?;
        if versioned {
            result.meta.version = Some("synthetic-version".to_string());
        }

        Ok(result)
    }

    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        let objects = self.inner.list(prefix);
        if matches!(self.failure, StoreFailure::ListReversed) {
            return Box::pin(futures::stream::once(objects.collect::<Vec<_>>()).flat_map(
                |mut objects| {
                    objects.reverse();
                    futures::stream::iter(objects)
                },
            ));
        }

        objects
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    fn delete_stream(
        &self,
        locations: futures::stream::BoxStream<
            'static,
            object_store::Result<object_store::path::Path>,
        >,
    ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>> {
        let inner = self.inner.clone();
        let failure = self.failure.clone();
        Box::pin(locations.then(move |item| {
            let inner = inner.clone();
            let failure = failure.clone();
            async move {
                let path = item?;

                let permitted = match failure {
                    StoreFailure::DeleteAfter(left) | StoreFailure::VersionedDeleteAfter(left) => {
                        left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                            left.checked_sub(1)
                        })
                        .is_ok()
                    }
                    StoreFailure::PublishBefore
                    | StoreFailure::PublishAfter
                    | StoreFailure::ReadOutside(_)
                    | StoreFailure::ListReversed => true,
                };

                if permitted {
                    inner.delete(&path).await?;
                    return Ok(path);
                }

                Err(object_store::Error::Generic {
                    store: "reject-delete",
                    source: Box::new(std::io::Error::other("injected delete failure")),
                })
            }
        }))
    }

    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        opts: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, opts).await
    }
}

#[derive(Clone, Debug)]
enum StoreFailure {
    DeleteAfter(Arc<AtomicUsize>),
    VersionedDeleteAfter(Arc<AtomicUsize>),
    PublishBefore,
    PublishAfter,
    ReadOutside(ObjectPath),
    ListReversed,
}

#[rstest]
fn test_delete_data_range_returns_error_when_file_cannot_be_removed() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_quote_tick(1_000_000_000)], None, None, None)
        .unwrap();
    let before = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(before.len(), 1);

    let inner = catalog.object_store.clone();

    catalog.object_store = Arc::new(FailingStore {
        inner: inner.clone(),
        failure: StoreFailure::DeleteAfter(Arc::new(AtomicUsize::new(0))),
    });

    let error = catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            None,
            None,
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("injected delete failure"),
        "{error}"
    );

    catalog.object_store = inner;
    let remaining = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining.len(), 1);
}

#[rstest]
fn test_record_empty_coverage_extends_replay_identity_file() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_quote_tick(1)], None, None, None)
        .unwrap();
    let files = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap();
    let path = std::path::PathBuf::from(&files[0]);

    let path = if path.is_absolute() {
        path
    } else {
        temp_dir.path().join(path)
    };

    let stem = path.file_stem().unwrap().to_str().unwrap();
    let suffixed = path.with_file_name(format!("{stem}_abcdef0123456789.parquet"));
    fs::rename(&path, &suffixed).unwrap();

    CatalogWriter::record_empty_coverage(
        &mut catalog,
        NautilusDataType::QuoteTick,
        Some("ETH/USDT.BINANCE"),
        UnixNanos::from(2),
        UnixNanos::from(5),
    )
    .unwrap();

    assert_eq!(
        catalog
            .get_intervals(
                &NautilusDataType::QuoteTick.into(),
                Some("ETH/USDT.BINANCE"),
            )
            .unwrap(),
        vec![(1, 5)],
    );
    assert!(!suffixed.exists());
}

#[rstest]
fn test_delete_data_range_without_identifier_removes_every_file() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let quotes = vec![create_quote_tick(1_000_000_000)];
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    catalog
        .delete_data_range(&NautilusDataType::QuoteTick, None, None, None)
        .unwrap();

    let remaining = catalog.query::<QuoteTick>().execute().unwrap();
    assert!(remaining.is_empty());
}

#[rstest]
fn test_delete_data_range_partial_file_overlap_start() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
        create_quote_tick(3_000_000_000),
    ];

    // Write data
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // delete first part of the data
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(1_500_000_000)),
        )
        .unwrap();

    // verify remaining data
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 2);
    assert_eq!(remaining_data[0].ts_init.as_u64(), 2_000_000_000);
    assert_eq!(remaining_data[1].ts_init.as_u64(), 3_000_000_000);
}

/// Splits of overlapping files that target the same file are written together, so neither split
/// is skipped as an existing file before its source is removed.
#[rstest]
fn test_delete_data_range_merges_splits_sharing_a_file() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(
            &[create_quote_tick(1), create_quote_tick(4)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(10)),
            Some(true),
        )
        .unwrap();
    catalog
        .write_to_parquet(
            &[create_quote_tick(2), create_quote_tick(5)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(20)),
            Some(true),
        )
        .unwrap();

    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(3)),
            Some(UnixNanos::from(3)),
        )
        .unwrap();
    let remaining = catalog.query::<QuoteTick>().execute().unwrap();

    assert_eq!(
        catalog_relative_paths(&temp_dir),
        vec![
            "data/quotes/ETHUSDT.BINANCE/\
             1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet"
                .to_string(),
            "data/quotes/ETHUSDT.BINANCE/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000010Z.parquet"
                .to_string(),
            "data/quotes/ETHUSDT.BINANCE/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000020Z.parquet"
                .to_string(),
        ]
    );
    assert_eq!(
        remaining,
        vec![
            create_quote_tick(1),
            create_quote_tick(2),
            create_quote_tick(4),
            create_quote_tick(5),
        ]
    );
}

fn create_quote_tick_for(
    instrument_id: InstrumentId,
    price_precision: u8,
    ts_init: u64,
) -> QuoteTick {
    QuoteTick::new(
        instrument_id,
        Price::new(1987.0, price_precision),
        Price::new(1988.0, price_precision),
        Quantity::new(100_000.0, 0),
        Quantity::new(100_000.0, 0),
        UnixNanos::from(0),
        UnixNanos::from(ts_init),
    )
}

fn write_quotes_over(catalog: &ParquetDataCatalog, quotes: &[QuoteTick], start: u64, end: u64) {
    catalog
        .write_to_parquet(
            quotes,
            Some(UnixNanos::from(start)),
            Some(UnixNanos::from(end)),
            Some(true),
        )
        .unwrap();
}

fn delete_quotes(
    catalog: &mut ParquetDataCatalog,
    identifier: Option<&str>,
    start: u64,
    end: u64,
) -> anyhow::Result<()> {
    catalog.delete_data_range(
        &NautilusDataType::QuoteTick,
        identifier,
        Some(UnixNanos::from(start)),
        Some(UnixNanos::from(end)),
    )
}

/// Without an identifier, splits of files in different directories with the same range keep their
/// own directories.
#[rstest]
fn test_delete_data_range_without_identifier_writes_splits_per_directory() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let eth = ethusdt_binance_id();
    let aud = audusd_sim_id();
    write_quotes_over(
        &catalog,
        &[
            create_quote_tick_for(eth, 1, 1),
            create_quote_tick_for(eth, 1, 4),
        ],
        0,
        10,
    );
    write_quotes_over(
        &catalog,
        &[
            create_quote_tick_for(aud, 1, 2),
            create_quote_tick_for(aud, 1, 5),
        ],
        0,
        10,
    );

    delete_quotes(&mut catalog, None, 3, 3).unwrap();
    let remaining = catalog.query::<QuoteTick>().execute().unwrap();

    assert_eq!(
        catalog_relative_paths(&temp_dir),
        vec![
            "data/quotes/AUDUSD.SIM/\
             1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet"
                .to_string(),
            "data/quotes/AUDUSD.SIM/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000010Z.parquet"
                .to_string(),
            "data/quotes/ETHUSDT.BINANCE/\
             1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet"
                .to_string(),
            "data/quotes/ETHUSDT.BINANCE/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000010Z.parquet"
                .to_string(),
        ]
    );
    assert_eq!(
        remaining,
        vec![
            create_quote_tick_for(eth, 1, 1),
            create_quote_tick_for(aud, 1, 2),
            create_quote_tick_for(eth, 1, 4),
            create_quote_tick_for(aud, 1, 5),
        ]
    );
}

/// An existing split target that lacks preserved rows would be skipped by the write while its
/// sources are removed, so the delete fails before it writes or removes any file.
#[rstest]
fn test_delete_data_range_rejects_split_target_missing_rows() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let eth = ethusdt_binance_id();
    write_quotes_over(
        &catalog,
        &[
            create_quote_tick_for(eth, 1, 1),
            create_quote_tick_for(eth, 1, 4),
        ],
        0,
        10,
    );
    write_quotes_over(&catalog, &[create_quote_tick_for(eth, 1, 2)], 0, 2);
    let files_before = snapshot_catalog_files(&temp_dir);

    let error = delete_quotes(&mut catalog, Some("ETH/USDT.BINANCE"), 3, 3).unwrap_err();

    assert_eq!(
        error.to_string(),
        "Cannot preserve the rows outside the deleted range: their target file \
         data/quotes/ETHUSDT.BINANCE/1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet \
         already exists without them"
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), files_before);
}

/// An existing split target that already holds the preserved rows, as after an interrupted delete,
/// is kept and the delete completes.
#[rstest]
fn test_delete_data_range_keeps_split_target_holding_rows() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let eth = ethusdt_binance_id();
    write_quotes_over(
        &catalog,
        &[
            create_quote_tick_for(eth, 1, 1),
            create_quote_tick_for(eth, 1, 4),
        ],
        0,
        10,
    );
    write_quotes_over(&catalog, &[create_quote_tick_for(eth, 1, 1)], 0, 2);

    delete_quotes(&mut catalog, Some("ETH/USDT.BINANCE"), 3, 3).unwrap();
    let remaining = catalog.query::<QuoteTick>().execute().unwrap();

    assert_eq!(
        catalog_relative_paths(&temp_dir),
        vec![
            "data/quotes/ETHUSDT.BINANCE/\
             1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet"
                .to_string(),
            "data/quotes/ETHUSDT.BINANCE/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000010Z.parquet"
                .to_string(),
        ]
    );
    assert_eq!(
        remaining,
        vec![
            create_quote_tick_for(eth, 1, 1),
            create_quote_tick_for(eth, 1, 4)
        ]
    );
}

/// Every split target is checked before any file is written, so a later target whose splits carry
/// different precisions leaves no file from an earlier target behind.
#[rstest]
fn test_delete_data_range_checks_every_split_before_writing() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let eth = ethusdt_binance_id();
    write_quotes_over(
        &catalog,
        &[
            create_quote_tick_for(eth, 1, 1),
            create_quote_tick_for(eth, 1, 8),
        ],
        0,
        10,
    );
    write_quotes_over(
        &catalog,
        &[
            create_quote_tick_for(eth, 2, 6),
            create_quote_tick_for(eth, 2, 9),
        ],
        5,
        10,
    );
    let files_before = snapshot_catalog_files(&temp_dir);

    let error = delete_quotes(&mut catalog, Some("ETH/USDT.BINANCE"), 7, 7).unwrap_err();

    assert!(
        error.to_string().starts_with(
            "Cannot write nautilus_model_data_quote_quote_tick data with mixed identities: \
                 element 1 has metadata"
        ),
        "{error}"
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), files_before);
}

/// Every period is checked before any is written, so a later period mixing precisions leaves the
/// earlier periods unconsolidated.
#[rstest]
fn test_consolidate_data_by_period_checks_every_period_before_writing() {
    let (temp_dir, mut catalog) = create_temp_catalog();
    let eth = ethusdt_binance_id();

    for (price_precision, ts_init) in [(1, 1), (1, 2), (1, 1_500_000_000), (2, 1_600_000_000)] {
        write_quotes_over(
            &catalog,
            &[create_quote_tick_for(eth, price_precision, ts_init)],
            ts_init,
            ts_init,
        );
    }
    let files_before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .consolidate_data_by_period(
            &CatalogDataType::Data(NautilusDataType::QuoteTick),
            Some("ETH/USDT.BINANCE"),
            Some(1_000_000_000),
            None,
            None,
            Some(false),
        )
        .unwrap_err();

    assert!(
        error.to_string().starts_with(
            "Cannot write nautilus_model_data_quote_quote_tick data with mixed identities: \
             element 1 has metadata"
        ),
        "{error}"
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), files_before);
}

#[rstest]
fn test_delete_data_range_partial_file_overlap_end() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
        create_quote_tick(3_000_000_000),
    ];

    // Write data
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // delete last part of the data
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(2_500_000_000)),
            Some(UnixNanos::from(4_000_000_000)),
        )
        .unwrap();

    // verify remaining data
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 2);
    assert_eq!(remaining_data[0].ts_init.as_u64(), 1_000_000_000);
    assert_eq!(remaining_data[1].ts_init.as_u64(), 2_000_000_000);
}

#[rstest]
fn test_delete_data_range_partial_file_overlap_middle() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
        create_quote_tick(3_000_000_000),
        create_quote_tick(4_000_000_000),
    ];

    // Write data
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // delete middle part of the data
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(1_500_000_000)),
            Some(UnixNanos::from(3_500_000_000)),
        )
        .unwrap();

    // verify remaining data
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 2);
    assert_eq!(remaining_data[0].ts_init.as_u64(), 1_000_000_000);
    assert_eq!(remaining_data[1].ts_init.as_u64(), 4_000_000_000);
}

#[rstest]
fn test_delete_data_range_no_data() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // delete from empty catalog - should not raise any errors
    let result = catalog.delete_data_range(
        &NautilusDataType::QuoteTick,
        Some("ETH/USDT.BINANCE"),
        Some(UnixNanos::from(1_000_000_000)),
        Some(UnixNanos::from(2_000_000_000)),
    );

    // should succeed
    assert!(result.is_ok());

    // Verify no data
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 0);
}

#[rstest]
fn test_delete_data_range_no_intersection() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data
    let quotes = vec![create_quote_tick(2_000_000_000)];

    // Write data
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // delete data outside existing range
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(3_000_000_000)),
            Some(UnixNanos::from(4_000_000_000)),
        )
        .unwrap();

    // verify all existing data remains
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 1);
    assert_eq!(remaining_data[0].ts_init.as_u64(), 2_000_000_000);
}

#[rstest]
fn test_delete_catalog_range_multiple_data_types() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data for multiple data types
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
    ];
    let bars = vec![create_bar(1_500_000_000), create_bar(2_500_000_000)];

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    // Verify initial state
    let initial_quotes = catalog.query::<QuoteTick>().execute().unwrap();
    let initial_bars = catalog.query::<Bar>().execute().unwrap();
    assert_eq!(initial_quotes.len(), 2);
    assert_eq!(initial_bars.len(), 2);

    // delete data across all data types in a specific range
    catalog
        .delete_catalog_range(
            Some(UnixNanos::from(1_200_000_000)),
            Some(UnixNanos::from(2_200_000_000)),
        )
        .unwrap();

    // verify deletion from both data types within the range
    let remaining_quotes = catalog.query::<QuoteTick>().execute().unwrap();
    let remaining_bars = catalog.query::<Bar>().execute().unwrap();

    // Should keep quotes outside the deletion range
    assert_eq!(remaining_quotes.len(), 1);
    assert_eq!(remaining_quotes[0].ts_init.as_u64(), 1_000_000_000);

    // Should keep bars outside the deletion range
    assert_eq!(remaining_bars.len(), 1);
    assert_eq!(remaining_bars[0].ts_init.as_u64(), 2_500_000_000);
}

#[rstest]
fn test_delete_catalog_range_complete_deletion() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create data for multiple data types
    let quotes = vec![create_quote_tick(1_000_000_000)];
    let bars = vec![create_bar(2_000_000_000)];

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    // Verify initial state
    assert_eq!(catalog.query::<QuoteTick>().execute().unwrap().len(), 1);
    assert_eq!(catalog.query::<Bar>().execute().unwrap().len(), 1);

    // delete all data
    catalog
        .delete_catalog_range(
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(3_000_000_000)),
        )
        .unwrap();

    // should have no data left
    assert_eq!(catalog.query::<QuoteTick>().execute().unwrap().len(), 0);
    assert_eq!(catalog.query::<Bar>().execute().unwrap().len(), 0);
}

#[rstest]
fn test_delete_catalog_range_empty_catalog() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // delete from empty catalog
    let result = catalog.delete_catalog_range(
        Some(UnixNanos::from(1_000_000_000)),
        Some(UnixNanos::from(2_000_000_000)),
    );

    // should not raise any errors
    assert!(result.is_ok());
    assert_eq!(catalog.query::<QuoteTick>().execute().unwrap().len(), 0);
    assert_eq!(catalog.query::<Bar>().execute().unwrap().len(), 0);
}

#[rstest]
fn test_delete_catalog_range_open_boundaries() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
        create_quote_tick(3_000_000_000),
    ];
    let bars = vec![
        create_bar(1_500_000_000),
        create_bar(2_500_000_000),
        create_bar(3_500_000_000),
    ];

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    // delete from beginning to middle (open start)
    catalog
        .delete_catalog_range(None, Some(UnixNanos::from(2_200_000_000)))
        .unwrap();

    // should keep data after end boundary
    let remaining_quotes = catalog.query::<QuoteTick>().execute().unwrap();
    let remaining_bars = catalog.query::<Bar>().execute().unwrap();

    assert_eq!(remaining_quotes.len(), 1);
    assert_eq!(remaining_quotes[0].ts_init.as_u64(), 3_000_000_000);
    assert_eq!(remaining_bars.len(), 2);
    assert!(
        remaining_bars
            .iter()
            .any(|b| b.ts_init.as_u64() == 2_500_000_000)
    );
    assert!(
        remaining_bars
            .iter()
            .any(|b| b.ts_init.as_u64() == 3_500_000_000)
    );
}

#[rstest]
fn test_prepare_delete_operations_basic() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Test basic delete operation preparation
    let intervals = vec![(1000, 5000), (6000, 10000)];

    let operations = catalog
        .prepare_delete_operations(
            "quotes",
            Some("ETH/USDT.BINANCE"),
            &intervals,
            Some(UnixNanos::from(2000)),
            Some(UnixNanos::from(8000)),
        )
        .unwrap();

    // Should have operations for handling the deletion
    assert!(!operations.is_empty());

    // Verify operation kinds are valid
    for operation in &operations {
        assert!(matches!(
            operation.kind,
            DeleteOperationKind::Remove
                | DeleteOperationKind::SplitBefore
                | DeleteOperationKind::SplitAfter
        ));
    }
}

#[rstest]
fn test_prepare_delete_operations_no_intersection() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Test with no intersection between intervals and deletion range
    let intervals = vec![(1000, 2000)];

    let operations = catalog
        .prepare_delete_operations(
            "quotes",
            Some("ETH/USDT.BINANCE"),
            &intervals,
            Some(UnixNanos::from(5000)),
            Some(UnixNanos::from(6000)),
        )
        .unwrap();

    // Should have no operations since no intersection
    assert!(operations.is_empty());
}

#[rstest]
fn test_delete_data_range_nanosecond_precision_boundaries() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data with precise nanosecond timestamps
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(1_000_000_001), // +1 nanosecond
        create_quote_tick(1_000_000_002), // +2 nanoseconds
        create_quote_tick(1_000_000_003), // +3 nanoseconds
    ];

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // delete exactly the middle two timestamps [1_000_000_001, 1_000_000_002]
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(1_000_000_001)),
            Some(UnixNanos::from(1_000_000_002)),
        )
        .unwrap();

    // should keep only first and last timestamps
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 2);
    assert_eq!(remaining_data[0].ts_init.as_u64(), 1_000_000_000);
    assert_eq!(remaining_data[1].ts_init.as_u64(), 1_000_000_003);
}

#[rstest]
fn test_delete_data_range_single_file_double_split() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Create test data in a single file that will need both split_before and split_after
    let quotes = vec![
        create_quote_tick(1_000_000_000),
        create_quote_tick(2_000_000_000),
        create_quote_tick(3_000_000_000),
        create_quote_tick(4_000_000_000),
        create_quote_tick(5_000_000_000),
    ];

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // delete middle range [2_500_000_000, 3_500_000_000]
    // This should create both split_before and split_after operations
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(2_500_000_000)),
            Some(UnixNanos::from(3_500_000_000)),
        )
        .unwrap();

    // should keep data before and after deletion range
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 4);

    let timestamps: Vec<u64> = remaining_data.iter().map(|q| q.ts_init.as_u64()).collect();
    assert_eq!(
        timestamps,
        vec![1_000_000_000, 2_000_000_000, 4_000_000_000, 5_000_000_000]
    );
}

#[rstest]
fn test_delete_data_range_saturating_arithmetic_edge_cases() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Test edge case with timestamp 0 and 1
    let quotes = vec![
        create_quote_tick(0),
        create_quote_tick(1),
        create_quote_tick(2),
    ];

    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    // delete range [0, 1] which tests saturating_sub(1) on timestamp 0
    catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(1)),
        )
        .unwrap();

    // should keep only timestamp 2
    let remaining_data = catalog.query::<QuoteTick>().execute().unwrap();
    assert_eq!(remaining_data.len(), 1);
    assert_eq!(remaining_data[0].ts_init.as_u64(), 2);
}

#[rstest]
fn test_make_local_path() {
    use std::path::PathBuf;

    use nautilus_persistence::backend::parquet::catalog::make_local_path;

    // Test basic path construction
    let path = make_local_path("/base", &["data", "quotes", "EURUSD"]);
    let expected = PathBuf::from("/base")
        .join("data")
        .join("quotes")
        .join("EURUSD");
    assert_eq!(path, expected);

    // Test empty base path
    let path = make_local_path("", &["data", "quotes"]);
    let expected = PathBuf::from("data").join("quotes");
    assert_eq!(path, expected);

    // Test single component
    let path = make_local_path("/base", &["data"]);
    let expected = PathBuf::from("/base").join("data");
    assert_eq!(path, expected);
}

#[rstest]
fn test_safe_directory_identifier() {
    use nautilus_persistence::backend::parquet::catalog::safe_directory_identifier;

    assert_eq!(safe_directory_identifier("foo//bar"), "foo/bar");
    assert_eq!(safe_directory_identifier("foo/bar"), "foo/bar");
    assert_eq!(safe_directory_identifier("foo/../bar"), "foo/bar");
    assert_eq!(safe_directory_identifier(""), "");
    assert_eq!(safe_directory_identifier("RUST.TEST"), "RUST.TEST");
}

#[rstest]
fn test_make_object_store_path() {
    use nautilus_persistence::backend::parquet::catalog::make_object_store_path;

    // Test basic path construction
    let path = make_object_store_path("base", ["data", "quotes", "EURUSD"]);
    assert_eq!(path, "base/data/quotes/EURUSD");

    // Test empty base path
    let path = make_object_store_path("", ["data", "quotes"]);
    assert_eq!(path, "data/quotes");

    // Test with trailing slashes in base
    let path = make_object_store_path("base/", ["data", "quotes"]);
    assert_eq!(path, "base/data/quotes");

    // Test with leading slashes in components
    let path = make_object_store_path("base", ["/data", "/quotes"]);
    assert_eq!(path, "base/data/quotes");

    // Test with backslashes (Windows-style)
    let path = make_object_store_path("base\\", ["data\\", "quotes"]);
    assert_eq!(path, "base/data/quotes");
}

#[rstest]
fn test_make_object_store_path_accepts_owned_components() {
    use nautilus_persistence::backend::parquet::catalog::make_object_store_path;

    // Test with owned strings
    let components = vec![
        "data".to_string(),
        "quotes".to_string(),
        "EURUSD".to_string(),
    ];
    let path = make_object_store_path("base", components);
    assert_eq!(path, "base/data/quotes/EURUSD");

    // Test empty base path
    let components = vec!["data".to_string(), "quotes".to_string()];
    let path = make_object_store_path("", components);
    assert_eq!(path, "data/quotes");
}

#[rstest]
fn test_local_to_object_store_path() {
    use std::path::PathBuf;

    use nautilus_persistence::backend::parquet::catalog::local_to_object_store_path;

    // Test Unix-style path
    let local_path = PathBuf::from("data").join("quotes").join("EURUSD");
    let object_path = local_to_object_store_path(&local_path);
    assert_eq!(object_path, "data/quotes/EURUSD");

    // Test with backslashes (simulating Windows)
    let path_str = "data\\quotes\\EURUSD";
    let local_path = PathBuf::from(path_str);
    let object_path = local_to_object_store_path(&local_path);
    // Should normalize backslashes to forward slashes
    assert!(object_path.contains('/') || !object_path.contains('\\'));
}

#[rstest]
fn test_extract_path_components() {
    use nautilus_persistence::backend::parquet::catalog::extract_path_components;

    // Test Unix-style path
    let components = extract_path_components("data/quotes/EURUSD");
    assert_eq!(components, vec!["data", "quotes", "EURUSD"]);

    // Test Windows-style path
    let components = extract_path_components("data\\quotes\\EURUSD");
    assert_eq!(components, vec!["data", "quotes", "EURUSD"]);

    // Test mixed separators
    let components = extract_path_components("data/quotes\\EURUSD");
    assert_eq!(components, vec!["data", "quotes", "EURUSD"]);

    // Test with leading/trailing separators
    let components = extract_path_components("/data/quotes/");
    assert_eq!(components, vec!["data", "quotes"]);

    // Test empty path
    let components = extract_path_components("");
    assert!(components.is_empty());
}

#[rstest]
fn test_extract_identifier_from_path() {
    use nautilus_persistence::backend::parquet::catalog::extract_identifier_from_path;

    // Test typical parquet file path
    let identifier = extract_identifier_from_path("data/quotes/EURUSD/file.parquet");
    assert_eq!(identifier, Some("EURUSD"));

    // Test bar file path
    let identifier =
        extract_identifier_from_path("data/bars/BTCUSD-1-MINUTE-LAST-EXTERNAL/file.parquet");
    assert_eq!(identifier, Some("BTCUSD-1-MINUTE-LAST-EXTERNAL"));

    // Test path with fewer components
    let identifier = extract_identifier_from_path("EURUSD/file.parquet");
    assert_eq!(identifier, Some("EURUSD"));

    // Test path with single component
    let identifier = extract_identifier_from_path("file.parquet");
    assert_eq!(identifier, None);

    // Test empty path
    let identifier = extract_identifier_from_path("");
    assert_eq!(identifier, None);
}

#[rstest]
fn test_make_sql_safe_identifier() {
    use nautilus_persistence::backend::parquet::catalog::make_sql_safe_identifier;

    // Test identifier with forward slash
    let safe_id = make_sql_safe_identifier("EUR/USD");
    assert_eq!(safe_id, "eurusd");

    // Test identifier with dots and hyphens
    let safe_id = make_sql_safe_identifier("BTC-USD.COINBASE");
    assert_eq!(safe_id, "btc_usd_coinbase");

    // Test complex bar type identifier
    let safe_id = make_sql_safe_identifier("BTCUSD-1-MINUTE-LAST-EXTERNAL");
    assert_eq!(safe_id, "btcusd_1_minute_last_external");

    // Test already safe identifier
    let safe_id = make_sql_safe_identifier("btcusd");
    assert_eq!(safe_id, "btcusd");

    // Test mixed case with special characters
    let safe_id = make_sql_safe_identifier("ETH/USDT.Binance-Spot");
    assert_eq!(safe_id, "ethusdt_binance_spot");

    // Test identifier with spaces (like option symbols)
    let safe_id = make_sql_safe_identifier("ESM4 P5230.XCME");
    assert_eq!(safe_id, "esm4_p5230_xcme");

    // Test identifier with ampersand
    let safe_id = make_sql_safe_identifier("M&M.NSE");
    assert_eq!(safe_id, "m_m_nse");
}

#[rstest]
fn test_extract_sql_safe_filename() {
    use nautilus_persistence::backend::parquet::catalog::extract_sql_safe_filename;

    // Test actual timestamp range filename format
    let filename = extract_sql_safe_filename(
        "data/quotes/EURUSD/2021-01-01T00-00-00-000000000Z_2021-01-02T00-00-00-000000000Z.parquet",
    );
    assert_eq!(
        filename,
        "2021_01_01t00_00_00_000000000z_2021_01_02t00_00_00_000000000z"
    );

    // Test bar filename with timestamp range
    let filename = extract_sql_safe_filename(
        "data/bars/BTCUSD/2021-01-01T00-00-00-000000000Z_2021-01-01T23-59-59-999999999Z.parquet",
    );
    assert_eq!(
        filename,
        "2021_01_01t00_00_00_000000000z_2021_01_01t23_59_59_999999999z"
    );

    // Test filename with various problematic characters
    let filename = extract_sql_safe_filename("path/to/data-file:with.dots.parquet");
    assert_eq!(filename, "data_file_with_dots");

    // Test simple filename
    let filename = extract_sql_safe_filename("simple_file.parquet");
    assert_eq!(filename, "simple_file");

    // Test filename without extension
    let filename = extract_sql_safe_filename("path/to/datafile");
    assert_eq!(filename, "datafile");

    // Test empty path
    let filename = extract_sql_safe_filename("");
    assert_eq!(filename, "unknown_file");

    // Test Windows-style path with backslashes
    let filename = extract_sql_safe_filename(
        r"data\quote_tick\EURUSD\2021-01-01T00-00-00-000000000Z_2021-01-02T00-00-00-000000000Z.parquet",
    );
    assert_eq!(
        filename,
        "2021_01_01t00_00_00_000000000z_2021_01_02t00_00_00_000000000z"
    );
}

#[rstest]
fn test_query_custom_data_dynamic_keeps_colliding_sql_identifiers() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let data = custom_bytes_for_colliding_identifiers();
    catalog
        .write_custom_data_batch(&data[..2], None, None, None)
        .unwrap();
    catalog
        .write_custom_data_batch(&data[2..], None, None, None)
        .unwrap();

    let loaded = catalog
        .query_custom_data_dynamic(
            "RustTestBytesCustomData",
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .unwrap();

    assert_eq!(loaded.len(), data.len());

    for identifier in ["A-B", "A_B"] {
        let actual: Vec<_> = loaded
            .iter()
            .filter(|row| matches!(row, Data::Custom(custom) if custom.data_type.identifier() == Some(identifier)))
            .cloned()
            .collect();
        let expected: Vec<_> = data
            .iter()
            .filter(|row| row.data_type.identifier() == Some(identifier))
            .cloned()
            .map(Data::Custom)
            .collect();
        assert_eq!(actual, expected);
    }
}

#[rstest]
fn test_consolidate_data_by_period_keeps_colliding_custom_identifiers() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let data = custom_bytes_for_colliding_identifiers();
    catalog
        .write_custom_data_batch(&data[..2], None, None, None)
        .unwrap();
    catalog
        .write_custom_data_batch(&data[2..], None, None, None)
        .unwrap();

    catalog
        .consolidate_data_by_period(
            &NautilusDataType::Custom {
                type_name: "RustTestBytesCustomData".to_string(),
            }
            .into(),
            None,
            Some(10),
            None,
            None,
            Some(true),
        )
        .unwrap();

    let loaded: Vec<_> = ["A-B", "A_B"]
        .into_iter()
        .map(|identifier| {
            catalog
                .query_custom_data_dynamic(
                    "RustTestBytesCustomData",
                    Some(&[identifier.to_string()]),
                    None,
                    None,
                    None,
                    None,
                    false,
                )
                .unwrap()
        })
        .collect();

    assert_eq!(
        loaded,
        vec![
            data[..2]
                .iter()
                .cloned()
                .map(Data::Custom)
                .collect::<Vec<_>>(),
            data[2..]
                .iter()
                .cloned()
                .map(Data::Custom)
                .collect::<Vec<_>>()
        ]
    );
}

fn custom_bytes_for_colliding_identifiers() -> [CustomData; 4] {
    [
        ("A-B", 1, 11),
        ("A-B", 4, 14),
        ("A_B", 1, 21),
        ("A_B", 4, 24),
    ]
    .map(|(identifier, timestamp, value)| {
        CustomData::new(
            Arc::new(RustTestBytesCustomData {
                value: vec![value],
                ts_event: UnixNanos::from(timestamp),
                ts_init: UnixNanos::from(timestamp),
            }),
            DataType::new(
                "RustTestBytesCustomData",
                None,
                Some(identifier.to_string()),
            ),
        )
    })
}

#[rstest]
fn test_rust_custom_data_binary_roundtrip() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let instrument_id = InstrumentId::from("RUST.TEST");

    let data_type = DataType::new(
        "RustTestBytesCustomData",
        None,
        Some(instrument_id.to_string()),
    );

    let original_data = [
        RustTestBytesCustomData {
            value: Vec::new(),
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        },
        RustTestBytesCustomData {
            value: vec![0x00, 0x7f, 0xff],
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(2),
        },
    ];

    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    let identifiers = [instrument_id.to_string()];
    let loaded = catalog
        .query_custom_data_dynamic(
            "RustTestBytesCustomData",
            Some(&identifiers),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(loaded.len(), original_data.len());

    for (expected, actual) in original_data.iter().zip(&loaded) {
        let Data::Custom(custom) = actual else {
            panic!("Expected custom data, was {actual:?}");
        };

        let actual = custom
            .data
            .as_any()
            .downcast_ref::<RustTestBytesCustomData>()
            .expect("Expected RustTestBytesCustomData");
        assert_eq!(actual, expected);
    }
}

#[rstest]
fn test_custom_data_query_fails_fast_on_legacy_schema_files() {
    use arrow::{
        array::{Float64Array, UInt64Array},
        datatypes::{DataType as ArrowDataType, Field, Schema},
        record_batch::RecordBatch,
    };
    use parquet::arrow::arrow_writer::ArrowWriter;

    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();

    // A genuine v1 file: UInt64 timestamps, no schema metadata
    let legacy_dir = temp_dir
        .path()
        .join("data/custom/RustTestCustomData/RUST.LEGACY");
    fs::create_dir_all(&legacy_dir).unwrap();

    let schema = Arc::new(Schema::new(vec![
        Field::new("value", ArrowDataType::Float64, false),
        Field::new("ts_event", ArrowDataType::UInt64, false),
        Field::new("ts_init", ArrowDataType::UInt64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Float64Array::from(vec![1.25])),
            Arc::new(UInt64Array::from(vec![11])),
            Arc::new(UInt64Array::from(vec![13])),
        ],
    )
    .unwrap();
    let file = legacy_dir.join("11-13-0.parquet");
    let mut writer = ArrowWriter::try_new(fs::File::create(&file).unwrap(), schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();

    let error = catalog
        .query_custom_data_dynamic("RustTestCustomData", None, None, None, None, None, true)
        .unwrap_err();
    assert!(error.to_string().contains("migrate-parquet"), "{error}",);
}

#[rstest]
fn test_custom_data_query_ignores_legacy_snake_case_layout() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    let instrument_id = InstrumentId::from("RUST.LEGACY");
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

    let item = RustTestCustomData {
        instrument_id,
        value: 1.25,
        flag: true,
        ts_event: UnixNanos::from(10),
        ts_init: UnixNanos::from(11),
    };

    catalog
        .write_custom_data_batch(
            vec![CustomData::new(Arc::new(item), data_type)],
            None,
            None,
            Some(false),
        )
        .unwrap();

    let canonical_dir = temp_dir
        .path()
        .join("data/custom/RustTestCustomData/RUST.LEGACY");
    let file_name = fs::read_dir(&canonical_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    let legacy_dir = temp_dir
        .path()
        .join("data/custom_rust_test_custom_data/RUST.LEGACY");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::rename(canonical_dir.join(&file_name), legacy_dir.join(&file_name)).unwrap();

    // Legacy layouts are read only by `migrate-parquet`
    let rows = catalog
        .query_custom_data_dynamic("RustTestCustomData", None, None, None, None, None, true)
        .unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            }
            .into(),
            None,
            None,
            None,
        )
        .unwrap();

    assert!(rows.is_empty());
    assert!(files.is_empty());
}

#[rstest]
fn test_rust_custom_data_roundtrip() {
    use std::sync::Arc;

    use nautilus_model::{
        data::{CustomData, Data, DataType},
        identifiers::InstrumentId,
    };

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let instrument_id = InstrumentId::from("RUST.TEST");
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

    let original_data = [
        RustTestCustomData {
            instrument_id,
            value: 1.23,
            flag: true,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        },
        RustTestCustomData {
            instrument_id,
            value: 4.56,
            flag: false,
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(2),
        },
    ];

    // Write as CustomData with identifier so path is custom/type/identifier
    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    // Read back via dynamic custom data query
    let ids = vec![instrument_id.to_string()];
    let loaded: Vec<Data> = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&ids),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(loaded.len(), original_data.len());

    for (expected, actual) in original_data.iter().zip(loaded.iter()) {
        if let Data::Custom(custom) = actual {
            assert_eq!(custom.data_type.type_name(), "RustTestCustomData");
            assert_eq!(
                custom.data_type.identifier(),
                Some(instrument_id.to_string().as_str())
            );
            let rust: &RustTestCustomData = custom
                .data
                .as_any()
                .downcast_ref::<RustTestCustomData>()
                .expect("Expected RustTestCustomData");
            assert_eq!(expected, rust);
        } else {
            panic!("Expected Data::Custom variant");
        }
    }
}

fn rust_test_custom_data_range(instrument_id: InstrumentId, ts_inits: &[u64]) -> Vec<CustomData> {
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));
    ts_inits
        .iter()
        .map(|&ts| {
            CustomData::new(
                Arc::new(RustTestCustomData {
                    instrument_id,
                    value: 1.0,
                    flag: true,
                    ts_event: UnixNanos::from(ts),
                    ts_init: UnixNanos::from(ts),
                }),
                data_type.clone(),
            )
        })
        .collect()
}

fn rust_test_custom_data_ts_inits(
    catalog: &mut ParquetDataCatalog,
    instrument_id: InstrumentId,
) -> Vec<u64> {
    let ids = vec![instrument_id.to_string()];
    catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&ids),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap()
        .iter()
        .map(|data| data.ts_init().as_u64())
        .collect()
}

#[rstest]
fn test_delete_data_range_preserves_custom_data_outside_range() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let instrument_id = InstrumentId::from("RUST.TEST");
    let ts_inits = (1..=10).collect::<Vec<_>>();
    catalog
        .write_custom_data_batch(
            rust_test_custom_data_range(instrument_id, &ts_inits),
            None,
            None,
            Some(false),
        )
        .unwrap();

    catalog
        .delete_data_range(
            &NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            },
            Some(&instrument_id.to_string()),
            Some(UnixNanos::from(4)),
            Some(UnixNanos::from(6)),
        )
        .unwrap();

    assert_eq!(
        rust_test_custom_data_ts_inits(&mut catalog, instrument_id),
        vec![1, 2, 3, 7, 8, 9, 10],
    );
}

#[rstest]
#[case::instrument("ETHUSDT.BINANCE", "1987.0", "1988.0", "100000")]
#[case::price_precision("ETH/USDT.BINANCE", "1987.00", "1988.00", "100000")]
#[case::size_precision("ETH/USDT.BINANCE", "1987.0", "1988.0", "100000.0")]
fn test_delete_data_range_rejects_split_target_with_different_metadata(
    #[case] instrument: &str,
    #[case] bid: &str,
    #[case] ask: &str,
    #[case] size: &str,
) {
    let (temp_dir, mut catalog) = create_temp_catalog();
    write_quotes_over(
        &catalog,
        &[create_quote_tick(1), create_quote_tick(4)],
        0,
        10,
    );
    let mut other = create_quote_tick(1);
    other.instrument_id = InstrumentId::from(instrument);
    other.bid_price = Price::from(bid);
    other.ask_price = Price::from(ask);
    other.bid_size = Quantity::from(size);
    other.ask_size = Quantity::from(size);
    write_quotes_over(&catalog, &[other], 0, 2);
    let before = snapshot_catalog_files(&temp_dir);
    let filename = timestamps_to_filename(UnixNanos::from(0), UnixNanos::from(2));
    let target = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap()
        .into_iter()
        .find(|path| path.ends_with(&filename))
        .unwrap();

    let error = catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(3)),
            Some(UnixNanos::from(3)),
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot preserve the rows outside the deleted range: their target file {target} already exists without them"
        )
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
#[case::instrument("ETHUSDT.BINANCE", 1, "100000")]
#[case::price_precision("ETH/USDT.BINANCE", 2, "100000")]
#[case::size_precision("ETH/USDT.BINANCE", 1, "100000.0")]
fn test_delete_data_range_rejects_mixed_sources_with_existing_target(
    #[case] instrument: &str,
    #[case] price_precision: u8,
    #[case] size: &str,
) {
    let (temp_dir, mut catalog) = create_temp_catalog();
    write_quotes_over(
        &catalog,
        &[create_quote_tick(1), create_quote_tick(4)],
        0,
        10,
    );
    let mut other = create_quote_tick_for(InstrumentId::from(instrument), price_precision, 2);
    other.bid_size = Quantity::from(size);
    other.ask_size = Quantity::from(size);
    let mut later = other;
    later.ts_init = UnixNanos::from(5);
    write_quotes_over(&catalog, &[other, later], 0, 20);
    write_quotes_over(
        &catalog,
        &[create_quote_tick(1), create_quote_tick(2)],
        0,
        2,
    );
    let before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .delete_data_range(
            &NautilusDataType::QuoteTick,
            Some("ETH/USDT.BINANCE"),
            Some(UnixNanos::from(3)),
            Some(UnixNanos::from(3)),
        )
        .unwrap_err();
    let message = error.to_string();

    assert_eq!(
        message.split(" has metadata ").next(),
        Some(
            "Cannot write nautilus_model_data_quote_quote_tick data with mixed identities: element 1"
        ),
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_delete_data_range_rejects_reversed_bounds(#[case] custom: bool) {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    let (data_type, identifier, data) = consolidation_case(custom);
    catalog
        .write_data_enum(&[data(3), data(5), data(9)], None, None, None)
        .unwrap();
    let before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .delete_data_range(
            &data_type,
            Some(identifier),
            Some(UnixNanos::from(7)),
            Some(UnixNanos::from(3)),
        )
        .unwrap_err();

    assert_eq!(error.to_string(), "deletion start must not exceed end");
    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
#[case::prefix(true)]
#[case::suffix(false)]
fn test_consolidate_data_by_period_keeps_unselected_sources(
    #[case] prefix: bool,
    #[values(false, true)] custom: bool,
) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let (data_type, identifier, data) = consolidation_case(custom);

    let (files, start, end, expected) = if prefix {
        (
            vec![(3, 12, vec![3, 7, 12]), (0, 4, vec![1, 4])],
            5,
            10,
            vec![1, 3, 4, 7, 12],
        )
    } else {
        (
            vec![(0, 100, vec![1, 55, 99]), (80, 200, vec![90, 200])],
            50,
            60,
            vec![1, 55, 90, 99, 200],
        )
    };

    for (start, end, timestamps) in files {
        let rows: Vec<_> = timestamps.into_iter().map(data).collect();
        catalog
            .write_data_enum(
                &rows,
                Some(UnixNanos::from(start)),
                Some(UnixNanos::from(end)),
                Some(true),
            )
            .unwrap();
    }

    catalog
        .consolidate_data_by_period(
            &data_type.clone().into(),
            Some(identifier),
            Some(10),
            Some(UnixNanos::from(start)),
            Some(UnixNanos::from(end)),
            Some(false),
        )
        .unwrap();
    let loaded = CatalogReader::query_batch(&mut catalog, &CatalogQuery::new(data_type))
        .unwrap()
        .to_data_vec_for_compat();

    assert_eq!(loaded, expected.into_iter().map(data).collect::<Vec<_>>());
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_consolidate_data_by_period_empty_prefix_keeps_requested_start(#[case] custom: bool) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let (data_type, identifier, data) = consolidation_case(custom);
    catalog
        .write_data_enum(
            &[data(8), data(18)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(30)),
            None,
        )
        .unwrap();

    catalog
        .consolidate_data_by_period(
            &data_type.clone().into(),
            Some(identifier),
            Some(10),
            Some(UnixNanos::from(7)),
            Some(UnixNanos::from(20)),
            Some(true),
        )
        .unwrap();
    let intervals = catalog
        .get_intervals(&data_type.clone().into(), Some(identifier))
        .unwrap();
    let loaded = CatalogReader::query_batch(&mut catalog, &CatalogQuery::new(data_type))
        .unwrap()
        .to_data_vec_for_compat();

    assert_eq!(loaded, [data(8), data(18)]);
    assert_eq!(intervals, [(7, 9), (10, 19)]);
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_consolidate_data_by_period_rejects_reversed_bounds(#[case] custom: bool) {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    let (data_type, identifier, data) = consolidation_case(custom);
    catalog
        .write_data_enum(&[data(3), data(9)], None, None, None)
        .unwrap();
    let before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .consolidate_data_by_period(
            &data_type.into(),
            Some(identifier),
            Some(10),
            Some(UnixNanos::from(8)),
            Some(UnixNanos::from(4)),
            Some(false),
        )
        .unwrap_err();

    assert_eq!(error.to_string(), "consolidation start must not exceed end");
    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_consolidate_data_by_period_preserves_rows_after_earlier_split(#[case] custom: bool) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let (data_type, identifier, data) = consolidation_case(custom);
    for (start, end, timestamps) in [
        (0, 7, [3, 7]),
        (1, 2, [1, 2]),
        (1, 9, [5, 9]),
        (10, 13, [10, 12]),
    ] {
        let rows = timestamps.map(data);
        catalog
            .write_data_enum(
                &rows,
                Some(UnixNanos::from(start)),
                Some(UnixNanos::from(end)),
                Some(true),
            )
            .unwrap();
    }

    catalog
        .consolidate_data_by_period(
            &CatalogDataType::Data(data_type.clone()),
            Some(identifier),
            Some(10),
            Some(UnixNanos::from(5)),
            None,
            Some(false),
        )
        .unwrap();

    let query = CatalogQuery::new(data_type);
    let loaded = CatalogReader::query_batch(&mut catalog, &query)
        .unwrap()
        .to_data_vec_for_compat();

    let expected = [1, 2, 3, 5, 7, 9, 10, 12].map(data);

    assert_eq!(loaded, expected);
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_consolidate_data_by_period_keeps_existing_period_between_rewrites(#[case] custom: bool) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let (data_type, identifier, data) = consolidation_case(custom);

    for (start, end) in [(0, 4), (5, 9), (10, 14), (15, 19), (20, 24), (25, 29)] {
        let rows = [data(start), data(end)];
        catalog
            .write_data_enum(
                &rows,
                Some(UnixNanos::from(start)),
                Some(UnixNanos::from(end)),
                Some(false),
            )
            .unwrap();
    }

    catalog
        .consolidate_data_by_period(
            &data_type.clone().into(),
            Some(identifier),
            Some(10),
            Some(UnixNanos::from(10)),
            Some(UnixNanos::from(19)),
            None,
        )
        .unwrap();
    catalog
        .consolidate_data_by_period(
            &data_type.clone().into(),
            Some(identifier),
            Some(10),
            None,
            None,
            None,
        )
        .unwrap();
    let intervals = catalog
        .get_intervals(&data_type.clone().into(), Some(identifier))
        .unwrap();
    let query = CatalogQuery::new(data_type);
    let loaded = CatalogReader::query_batch(&mut catalog, &query)
        .unwrap()
        .to_data_vec_for_compat();
    let expected = [0, 4, 5, 9, 10, 14, 15, 19, 20, 24, 25, 29].map(data);

    assert_eq!(loaded, expected);
    assert_eq!(intervals, vec![(0, 9), (10, 19), (20, 29)]);
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_consolidate_data_by_period_without_identifier_keeps_existing_target(
    #[case] custom: bool,
    #[values(false, true)] remote: bool,
) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog_on_store(remote);
    let (data_type, identifier, data) = consolidation_case(custom);
    let rows = [data(1), data(4)];
    catalog
        .write_data_enum(&rows, None, None, Some(false))
        .unwrap();

    catalog
        .consolidate_data_by_period(&data_type.clone().into(), None, Some(10), None, None, None)
        .unwrap();
    catalog
        .consolidate_data_by_period(&data_type.clone().into(), None, Some(10), None, None, None)
        .unwrap();
    let intervals = catalog
        .get_intervals(&data_type.clone().into(), Some(identifier))
        .unwrap();
    let query = CatalogQuery::new(data_type);
    let loaded = CatalogReader::query_batch(&mut catalog, &query)
        .unwrap()
        .to_data_vec_for_compat();

    assert_eq!(loaded, rows);
    assert_eq!(intervals, vec![(0, 4)]);
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_consolidate_data_by_period_rejects_existing_target_missing_rows(#[case] custom: bool) {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    let (data_type, identifier, data) = consolidation_case(custom);
    for (start, end, timestamps) in [(3, 6, vec![3, 6]), (4, 4, vec![4]), (11, 15, vec![12, 14])] {
        let rows = timestamps.into_iter().map(data).collect::<Vec<_>>();
        catalog
            .write_data_enum(
                &rows,
                Some(UnixNanos::from(start)),
                Some(UnixNanos::from(end)),
                Some(true),
            )
            .unwrap();
    }

    let before = snapshot_catalog_files(&temp_dir);
    let filename = timestamps_to_filename(UnixNanos::from(3), UnixNanos::from(6));
    let target = catalog
        .query_files(&data_type.clone().into(), None, None, None)
        .unwrap()
        .into_iter()
        .find(|path| path.ends_with(&filename))
        .unwrap();

    let error = catalog
        .consolidate_data_by_period(
            &data_type.into(),
            Some(identifier),
            Some(10),
            None,
            None,
            Some(false),
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot consolidate into existing target {target}: it does not hold every source row"
        )
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), before);
}

#[rstest]
#[case::quotes(false)]
#[case::custom(true)]
fn test_consolidate_data_by_period_preserves_nested_source_boundaries(#[case] custom: bool) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let (data_type, identifier, data) = consolidation_case(custom);
    for (start, end, timestamps) in [(0, 30, [1, 29]), (5, 10, [6, 9])] {
        let rows = timestamps.map(data);
        catalog
            .write_data_enum(
                &rows,
                Some(UnixNanos::from(start)),
                Some(UnixNanos::from(end)),
                Some(true),
            )
            .unwrap();
    }

    catalog
        .consolidate_data_by_period(
            &data_type.clone().into(),
            Some(identifier),
            Some(10),
            Some(UnixNanos::from(7)),
            Some(UnixNanos::from(8)),
            Some(false),
        )
        .unwrap();
    let intervals = catalog
        .get_intervals(&data_type.clone().into(), Some(identifier))
        .unwrap();
    let query = CatalogQuery::new(data_type);
    let loaded = CatalogReader::query_batch(&mut catalog, &query)
        .unwrap()
        .to_data_vec_for_compat();
    let expected = [1, 6, 9, 29].map(data);

    assert_eq!(loaded, expected);
    assert_eq!(intervals, vec![(1, 6), (9, 29)]);
}

#[rstest]
fn test_group_contiguous_intervals_keeps_nested_intervals_together() {
    let (_temp_dir, catalog) = create_temp_catalog();
    let intervals = vec![(0, 100), (5, 10), (20, 30)];

    let groups = catalog.group_contiguous_intervals(&intervals, 5);

    assert_eq!(groups, vec![intervals]);
}

fn consolidation_case(custom: bool) -> (NautilusDataType, &'static str, fn(u64) -> Data) {
    if custom {
        (
            NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            },
            "RUST.A",
            |ts| custom_with_source("a", ts),
        )
    } else {
        (NautilusDataType::QuoteTick, "ETH/USDT.BINANCE", |ts| {
            Data::Quote(create_quote_tick(ts))
        })
    }
}

#[rstest]
fn test_consolidate_data_by_period_keeps_custom_data() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let instrument_id = InstrumentId::from("RUST.TEST");

    for ts_inits in [[1, 2, 3, 4, 5], [6, 7, 8, 9, 10]] {
        catalog
            .write_custom_data_batch(
                rust_test_custom_data_range(instrument_id, &ts_inits),
                None,
                None,
                Some(false),
            )
            .unwrap();
    }

    catalog
        .consolidate_data_by_period(
            &CatalogDataType::Data(NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            }),
            Some(&instrument_id.to_string()),
            Some(1_000_000_000),
            None,
            None,
            Some(false),
        )
        .unwrap();

    assert_eq!(
        rust_test_custom_data_ts_inits(&mut catalog, instrument_id),
        (1..=10).collect::<Vec<_>>(),
    );
}

#[rstest]
fn test_rust_custom_data_remote_query_registers_object_store() {
    ensure_test_custom_data_registered();

    let temp_dir = TempDir::new().unwrap();
    let local_store = LocalFileSystem::new_with_prefix(temp_dir.path()).unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();
    catalog.base_path = "catalog".to_string();
    catalog.original_uri = "s3://test-bucket/catalog".to_string();
    catalog.object_store = Arc::new(local_store);

    let instrument_id = InstrumentId::from("RUST.REMOTE");
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

    let original_data = [
        RustTestCustomData {
            instrument_id,
            value: 10.0,
            flag: true,
            ts_event: UnixNanos::from(10),
            ts_init: UnixNanos::from(10),
        },
        RustTestCustomData {
            instrument_id,
            value: 20.0,
            flag: false,
            ts_event: UnixNanos::from(20),
            ts_init: UnixNanos::from(20),
        },
    ];

    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    let ids = vec![instrument_id.to_string()];

    let discovered_files = catalog
        .list_parquet_files_with_criteria(
            &NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            }
            .into(),
            Some(&ids),
            None,
            None,
        )
        .unwrap();

    let explicit_files: Vec<String> = discovered_files
        .iter()
        .map(|path| catalog.reconstruct_full_uri(path))
        .collect();

    let loaded_discovered = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&ids),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
    let loaded_explicit = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&ids),
            None,
            None,
            None,
            Some(explicit_files),
            false,
        )
        .unwrap();

    assert_eq!(discovered_files.len(), 1);
    assert!(discovered_files[0].starts_with("catalog/data/custom/RustTestCustomData/"));

    for loaded in [&loaded_discovered, &loaded_explicit] {
        assert_eq!(loaded.len(), original_data.len());

        for (expected, actual) in original_data.iter().zip(loaded.iter()) {
            if let Data::Custom(custom) = actual {
                assert_eq!(custom.data_type.type_name(), "RustTestCustomData");
                assert_eq!(
                    custom.data_type.identifier(),
                    Some(instrument_id.to_string()).as_deref(),
                );
                let rust_data: &RustTestCustomData = custom
                    .data
                    .as_any()
                    .downcast_ref::<RustTestCustomData>()
                    .expect("Expected RustTestCustomData");
                assert_eq!(expected, rust_data);
            } else {
                panic!("Expected custom data, was {actual:?}");
            }
        }
    }
}

#[rstest]
fn test_rust_custom_data_roundtrip_with_params_field() {
    use std::sync::Arc;

    use nautilus_model::data::{CustomData, Data, DataType};

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let data_type = DataType::new("RustTestParamsCustomData", None, None);

    let params_a = Params::new(
        [
            ("key".to_string(), json!("alpha")),
            ("count".to_string(), json!(1_u64)),
            ("enabled".to_string(), json!(true)),
        ]
        .into(),
    );

    let params_b = Params::new(
        [
            ("key".to_string(), json!("beta")),
            (
                "nested".to_string(),
                json!({"level": 2, "tags": ["x", "y"]}),
            ),
        ]
        .into(),
    );

    let original_data = [
        RustTestParamsCustomData {
            name: "first".to_string(),
            params: params_a,
            ts_event: UnixNanos::from(10),
            ts_init: UnixNanos::from(10),
        },
        RustTestParamsCustomData {
            name: "second".to_string(),
            params: params_b,
            ts_event: UnixNanos::from(20),
            ts_init: UnixNanos::from(20),
        },
    ];

    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    let loaded: Vec<Data> = catalog
        .query_custom_data_dynamic(
            "RustTestParamsCustomData",
            None,
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(loaded.len(), original_data.len());

    for (expected, actual) in original_data.iter().zip(loaded.iter()) {
        if let Data::Custom(custom) = actual {
            assert_eq!(custom.data_type.type_name(), "RustTestParamsCustomData");
            let rust: &RustTestParamsCustomData = custom
                .data
                .as_any()
                .downcast_ref::<RustTestParamsCustomData>()
                .expect("Expected RustTestParamsCustomData");
            assert_eq!(expected, rust);
        } else {
            panic!("Expected Data::Custom variant");
        }
    }
}

#[rstest]
fn test_query_custom_data_dynamic_with_explicit_files() {
    use std::sync::Arc;

    use nautilus_model::data::{CustomData, Data, DataType};

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let instrument_id = InstrumentId::from("RUST.EXPLICIT");
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

    let first = RustTestCustomData {
        instrument_id,
        value: 1.0,
        flag: true,
        ts_event: UnixNanos::from(1),
        ts_init: UnixNanos::from(1),
    };

    let second = RustTestCustomData {
        instrument_id,
        value: 2.0,
        flag: false,
        ts_event: UnixNanos::from(2),
        ts_init: UnixNanos::from(2),
    };

    let first_path = catalog
        .write_custom_data_batch(
            vec![CustomData::new(Arc::new(first), data_type.clone())],
            None,
            None,
            Some(false),
        )
        .unwrap();
    let second_path = catalog
        .write_custom_data_batch(
            vec![CustomData::new(Arc::new(second), data_type)],
            None,
            None,
            Some(false),
        )
        .unwrap();

    let loaded = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            None,
            None,
            None,
            None,
            Some(vec![
                first_path.to_string_lossy().to_string(),
                second_path.to_string_lossy().to_string(),
            ]),
            false,
        )
        .unwrap();

    assert_eq!(loaded.len(), 2);

    let values: Vec<f64> = loaded
        .iter()
        .map(|item| match item {
            Data::Custom(custom) => {
                custom
                    .data
                    .as_any()
                    .downcast_ref::<RustTestCustomData>()
                    .expect("Expected RustTestCustomData")
                    .value
            }
            other => panic!("Expected Data::Custom variant, was {other:?}"),
        })
        .collect();

    assert_eq!(values, vec![1.0, 2.0]);
}

#[rstest]
fn test_rust_custom_data_roundtrip_with_indexmap_price_field() {
    use std::sync::Arc;

    use indexmap::IndexMap;
    use nautilus_model::data::{CustomData, Data, DataType};

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let data_type = DataType::new("RustTestPriceMapCustomData", None, None);
    let audusd = InstrumentId::from("AUD/USD.SIM");
    let btcusdt = InstrumentId::from("BTCUSDT.BINANCE");

    let mut prices_a = IndexMap::new();
    prices_a.insert(audusd, Price::from("1.23456"));
    prices_a.insert(btcusdt, Price::from("65432.10"));

    let mut prices_b = IndexMap::new();
    prices_b.insert(btcusdt, Price::from("65433.20"));
    prices_b.insert(audusd, Price::from("1.23457"));

    let original_data = [
        RustTestPriceMapCustomData {
            name: "first".to_string(),
            prices: prices_a,
            ts_event: UnixNanos::from(10),
            ts_init: UnixNanos::from(10),
        },
        RustTestPriceMapCustomData {
            name: "second".to_string(),
            prices: prices_b,
            ts_event: UnixNanos::from(20),
            ts_init: UnixNanos::from(20),
        },
    ];

    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    let loaded: Vec<Data> = catalog
        .query_custom_data_dynamic(
            "RustTestPriceMapCustomData",
            None,
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(loaded.len(), original_data.len());

    for (expected, actual) in original_data.iter().zip(loaded.iter()) {
        if let Data::Custom(custom) = actual {
            assert_eq!(custom.data_type.type_name(), "RustTestPriceMapCustomData");
            let rust: &RustTestPriceMapCustomData = custom
                .data
                .as_any()
                .downcast_ref::<RustTestPriceMapCustomData>()
                .expect("Expected RustTestPriceMapCustomData");
            assert_eq!(expected, rust);
        } else {
            panic!("Expected Data::Custom variant");
        }
    }
}

#[rstest]
fn test_rust_custom_data_roundtrip_with_hashmap_price_field() {
    use std::sync::Arc;

    use nautilus_model::data::{CustomData, Data, DataType};

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let data_type = DataType::new("RustTestHashMapCustomData", None, None);

    let original_data = [
        RustTestHashMapCustomData {
            name: "first".to_string(),
            prices: HashMap::from([
                ("AUD/USD.SIM".to_string(), Price::from("1.23456")),
                ("BTCUSDT.BINANCE".to_string(), Price::from("65432.10")),
            ]),
            ts_event: UnixNanos::from(10),
            ts_init: UnixNanos::from(10),
        },
        RustTestHashMapCustomData {
            name: "second".to_string(),
            prices: HashMap::from([
                ("AUD/USD.SIM".to_string(), Price::from("1.23457")),
                ("BTCUSDT.BINANCE".to_string(), Price::from("65433.20")),
            ]),
            ts_event: UnixNanos::from(20),
            ts_init: UnixNanos::from(20),
        },
    ];

    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    let loaded: Vec<Data> = catalog
        .query_custom_data_dynamic(
            "RustTestHashMapCustomData",
            None,
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(loaded.len(), original_data.len());

    for (expected, actual) in original_data.iter().zip(loaded.iter()) {
        if let Data::Custom(custom) = actual {
            assert_eq!(custom.data_type.type_name(), "RustTestHashMapCustomData");
            let rust: &RustTestHashMapCustomData = custom
                .data
                .as_any()
                .downcast_ref::<RustTestHashMapCustomData>()
                .expect("Expected RustTestHashMapCustomData");
            assert_eq!(expected, rust);
        } else {
            panic!("Expected Data::Custom variant");
        }
    }
}

/// Regression: `write_data_enum` groups custom data by full `DataType`
/// (`type_name` + identifier + metadata).
/// Same `type_name` with different identifiers must produce separate batches and be readable back.
#[rstest]
fn test_write_data_enum_mixed_custom_data_identifiers() {
    use std::sync::Arc;

    use nautilus_model::{
        data::{CustomData, Data, DataType},
        identifiers::InstrumentId,
    };

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let id_a = InstrumentId::from("RUST.A");
    let id_b = InstrumentId::from("RUST.B");
    let data_type_a = DataType::new("RustTestCustomData", None, Some(id_a.to_string()));
    let data_type_b = DataType::new("RustTestCustomData", None, Some(id_b.to_string()));

    let custom_a = [
        RustTestCustomData {
            instrument_id: id_a,
            value: 1.0,
            flag: true,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        },
        RustTestCustomData {
            instrument_id: id_a,
            value: 2.0,
            flag: false,
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(2),
        },
    ];

    let custom_b = [RustTestCustomData {
        instrument_id: id_b,
        value: 10.0,
        flag: true,
        ts_event: UnixNanos::from(10),
        ts_init: UnixNanos::from(10),
    }];

    let data: Vec<Data> = custom_a
        .iter()
        .cloned()
        .map(|item| Data::Custom(CustomData::new(Arc::new(item), data_type_a.clone())))
        .chain(
            custom_b
                .iter()
                .cloned()
                .map(|item| Data::Custom(CustomData::new(Arc::new(item), data_type_b.clone()))),
        )
        .collect();

    catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap();

    let ids_a = vec![id_a.to_string()];
    let loaded_a: Vec<Data> = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&ids_a),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
    let ids_b = vec![id_b.to_string()];
    let loaded_b: Vec<Data> = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&ids_b),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(loaded_a.len(), 2, "identifier A should have 2 items");
    assert_eq!(loaded_b.len(), 1, "identifier B should have 1 item");
}

fn custom_with_source(source: &str, ts_init: u64) -> Data {
    custom_with_source_value(source, ts_init, ts_init as f64)
}

fn custom_with_source_value(source: &str, ts_init: u64, value: f64) -> Data {
    let instrument_id = InstrumentId::from("RUST.A");
    let metadata = Params::new([("source".to_string(), json!(source))].into());
    let data_type = DataType::new(
        "RustTestCustomData",
        Some(metadata),
        Some(instrument_id.to_string()),
    );
    let item = RustTestCustomData {
        instrument_id,
        value,
        flag: true,
        ts_event: UnixNanos::from(ts_init),
        ts_init: UnixNanos::from(ts_init),
    };
    Data::Custom(CustomData::new(Arc::new(item), data_type))
}

// Returns the `ts_init` and value bits of every `RUST.A` row, so NaN values compare equal.
fn rust_test_custom_data_values(catalog: &mut ParquetDataCatalog) -> Vec<(u64, u64)> {
    catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&["RUST.A".to_string()]),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap()
        .iter()
        .map(|data| {
            let Data::Custom(custom) = data else {
                panic!("expected custom data, was {data:?}");
            };
            let item = custom
                .data
                .as_any()
                .downcast_ref::<RustTestCustomData>()
                .unwrap();
            (item.ts_init.as_u64(), item.value.to_bits())
        })
        .collect()
}

fn catalog_relative_paths(temp_dir: &TempDir) -> Vec<String> {
    snapshot_catalog_files(temp_dir)
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

/// Groups that differ only by metadata name the same file when their ranges match, so the write
/// must fail before any file is written rather than skip the second group as an existing file.
#[rstest]
#[case::same_timestamps(
    vec![custom_with_source("a", 5), custom_with_source("b", 5)],
    None,
    None,
    "1970-01-01T00-00-00-000000005Z_1970-01-01T00-00-00-000000005Z.parquet"
)]
#[case::explicit_bounds(
    vec![custom_with_source("a", 1), custom_with_source("b", 10)],
    Some(UnixNanos::from(0)),
    Some(UnixNanos::from(20)),
    "1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000020Z.parquet"
)]
fn test_write_data_enum_rejects_custom_metadata_groups_sharing_a_file(
    #[case] data: Vec<Data>,
    #[case] start: Option<UnixNanos>,
    #[case] end: Option<UnixNanos>,
    #[case] filename: &str,
) {
    ensure_test_custom_data_registered();
    let (temp_dir, catalog) = create_temp_catalog();
    let directory = catalog
        .make_path_custom_data("RustTestCustomData", Some("RUST.A"))
        .unwrap();

    let error = catalog
        .write_data_enum(&data, start, end, Some(true))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot write custom data for RustTestCustomData with different metadata to the same \
             file {}: a file holds one data type",
            std::path::PathBuf::from(directory).join(filename).display(),
        )
    );
    assert_eq!(catalog_relative_paths(&temp_dir), Vec::<String>::new());
}

/// The collision check covers every custom type name and runs before any file is written, so the
/// files of a valid earlier type are not left on disk when a later type collides.
#[rstest]
fn test_write_data_enum_rejects_custom_collision_before_writing_other_custom_types() {
    ensure_test_custom_data_registered();
    let (temp_dir, catalog) = create_temp_catalog();
    let bytes = |identifier: &str, ts_init: u64| {
        let item = RustTestBytesCustomData {
            value: vec![1, 2],
            ts_event: UnixNanos::from(ts_init),
            ts_init: UnixNanos::from(ts_init),
        };
        Data::Custom(CustomData::new(
            Arc::new(item),
            DataType::new(
                "RustTestBytesCustomData",
                None,
                Some(identifier.to_string()),
            ),
        ))
    };
    let data = vec![
        bytes("X", 1),
        bytes("Y", 2),
        custom_with_source("a", 5),
        custom_with_source("b", 5),
    ];
    let directory = catalog
        .make_path_custom_data("RustTestCustomData", Some("RUST.A"))
        .unwrap();

    let error = catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot write custom data for RustTestCustomData with different metadata to the same \
             file {}: a file holds one data type",
            std::path::PathBuf::from(directory)
                .join("1970-01-01T00-00-00-000000005Z_1970-01-01T00-00-00-000000005Z.parquet")
                .display(),
        )
    );
    assert_eq!(catalog_relative_paths(&temp_dir), Vec::<String>::new());
}

#[rstest]
fn test_write_data_enum_rejects_overlapping_custom_metadata_groups() {
    ensure_test_custom_data_registered();
    let (temp_dir, catalog) = create_temp_catalog();
    let directory = catalog
        .make_path_custom_data("RustTestCustomData", Some("RUST.A"))
        .unwrap();
    let data = vec![
        custom_with_source("a", 1),
        custom_with_source("a", 3),
        custom_with_source("b", 2),
    ];

    let error = catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot write custom data for RustTestCustomData with different metadata over \
             overlapping intervals [(1, 3), (2, 2)] in {directory}"
        )
    );
    assert_eq!(catalog_relative_paths(&temp_dir), Vec::<String>::new());
}

#[rstest]
fn test_write_data_enum_writes_custom_metadata_groups_with_disjoint_ranges() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    let data = vec![custom_with_source("a", 1), custom_with_source("b", 10)];

    catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap();
    let loaded = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&["RUST.A".to_string()]),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(
        catalog_relative_paths(&temp_dir),
        vec![
            "data/custom/RustTestCustomData/RUST.A/\
             1970-01-01T00-00-00-000000001Z_1970-01-01T00-00-00-000000001Z.parquet"
                .to_string(),
            "data/custom/RustTestCustomData/RUST.A/\
             1970-01-01T00-00-00-000000010Z_1970-01-01T00-00-00-000000010Z.parquet"
                .to_string(),
        ]
    );
    assert_eq!(loaded, data);
}

/// Consolidation names one file per period, so metadata groups in that period would share it.
#[rstest]
fn test_consolidate_data_by_period_rejects_custom_metadata_groups_sharing_a_file() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    let data = vec![custom_with_source("a", 1), custom_with_source("b", 10)];
    catalog
        .write_data_enum(&data, None, None, Some(false))
        .unwrap();
    let directory = catalog
        .make_path_custom_data("RustTestCustomData", Some("RUST.A"))
        .unwrap();
    let files_before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .consolidate_data_by_period(
            &CatalogDataType::Data(NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            }),
            Some("RUST.A"),
            Some(1_000_000_000),
            None,
            None,
            Some(false),
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot write custom data for RustTestCustomData with different metadata to the same \
             file {}: a file holds one data type",
            std::path::PathBuf::from(directory)
                .join("1970-01-01T00-00-00-000000001Z_1970-01-01T00-00-00-000000010Z.parquet")
                .display(),
        )
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), files_before);
}

/// Every period is checked before any is written, so a collision in a later period leaves the
/// earlier periods unconsolidated.
#[rstest]
fn test_consolidate_data_by_period_checks_every_custom_period_before_writing() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    for data in [
        vec![custom_with_source("a", 1)],
        vec![custom_with_source("a", 2)],
        vec![custom_with_source("a", 1_500_000_000)],
        vec![custom_with_source("b", 1_600_000_000)],
    ] {
        catalog
            .write_data_enum(&data, None, None, Some(false))
            .unwrap();
    }
    let directory = catalog
        .make_path_custom_data("RustTestCustomData", Some("RUST.A"))
        .unwrap();
    let files_before = snapshot_catalog_files(&temp_dir);

    let error = catalog
        .consolidate_data_by_period(
            &CatalogDataType::Data(NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            }),
            Some("RUST.A"),
            Some(1_000_000_000),
            None,
            None,
            Some(false),
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot write custom data for RustTestCustomData with different metadata to the same \
             file {}: a file holds one data type",
            std::path::PathBuf::from(directory)
                .join("1970-01-01T00-00-01-500000000Z_1970-01-01T00-00-01-600000000Z.parquet")
                .display(),
        )
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), files_before);
}

// Writes two overlapping custom files whose split before a deletion at ts 3 both target [0, 2].
fn write_custom_files_with_shared_split(catalog: &ParquetDataCatalog, second_source: &str) {
    catalog
        .write_data_enum(
            &[custom_with_source("a", 1), custom_with_source("a", 4)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(10)),
            Some(true),
        )
        .unwrap();
    catalog
        .write_data_enum(
            &[
                custom_with_source(second_source, 2),
                custom_with_source(second_source, 5),
            ],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(20)),
            Some(true),
        )
        .unwrap();
}

fn delete_rust_test_custom_data_at_3(catalog: &mut ParquetDataCatalog) -> anyhow::Result<()> {
    catalog.delete_data_range(
        &NautilusDataType::Custom {
            type_name: "RustTestCustomData".to_string(),
        },
        Some("RUST.A"),
        Some(UnixNanos::from(3)),
        Some(UnixNanos::from(3)),
    )
}

/// Splits of overlapping files that target the same file are written together, so neither split
/// is skipped as an existing file before its source is removed.
#[rstest]
fn test_delete_data_range_merges_custom_splits_sharing_a_file() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    write_custom_files_with_shared_split(&catalog, "a");

    delete_rust_test_custom_data_at_3(&mut catalog).unwrap();
    let loaded = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&["RUST.A".to_string()]),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(
        catalog_relative_paths(&temp_dir),
        vec![
            "data/custom/RustTestCustomData/RUST.A/\
             1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet"
                .to_string(),
            "data/custom/RustTestCustomData/RUST.A/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000010Z.parquet"
                .to_string(),
            "data/custom/RustTestCustomData/RUST.A/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000020Z.parquet"
                .to_string(),
        ]
    );
    assert_eq!(
        loaded,
        vec![
            custom_with_source("a", 1),
            custom_with_source("a", 2),
            custom_with_source("a", 4),
            custom_with_source("a", 5),
        ]
    );
}

/// Splits with different metadata cannot share a file, so the delete fails before it writes or
/// removes any file.
#[rstest]
fn test_delete_data_range_rejects_custom_metadata_splits_sharing_a_file() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    write_custom_files_with_shared_split(&catalog, "b");
    let directory = catalog
        .make_path_custom_data("RustTestCustomData", Some("RUST.A"))
        .unwrap();
    let files_before = snapshot_catalog_files(&temp_dir);

    let error = delete_rust_test_custom_data_at_3(&mut catalog).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Cannot write custom data for RustTestCustomData with different metadata to the same \
             file {}: a file holds one data type",
            std::path::PathBuf::from(directory)
                .join("1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet")
                .display(),
        )
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), files_before);
}

/// Parquet float statistics skip NaN, so a column holding NaN and one other value has equal min
/// and max, and must still read back row by row rather than as that value.
#[rstest]
fn test_query_custom_data_keeps_nan_values() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_data_enum(
            &[
                custom_with_source_value("a", 1, f64::NAN),
                custom_with_source_value("a", 4, 44.0),
            ],
            None,
            None,
            Some(false),
        )
        .unwrap();

    let loaded = rust_test_custom_data_values(&mut catalog);

    assert_eq!(
        loaded,
        vec![(1, f64::NAN.to_bits()), (4, 44.0_f64.to_bits())]
    );
}

/// A rerun of an interrupted delete finds a split target that already holds the preserved rows,
/// including NaN values, which equal themselves in the stored encoding, so the delete completes.
#[rstest]
fn test_delete_data_range_keeps_custom_split_target_holding_nan_rows() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_data_enum(
            &[
                custom_with_source_value("a", 1, f64::NAN),
                custom_with_source_value("a", 4, 4.0),
            ],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(10)),
            Some(true),
        )
        .unwrap();
    catalog
        .write_data_enum(
            &[custom_with_source_value("a", 1, f64::NAN)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(2)),
            Some(true),
        )
        .unwrap();

    delete_rust_test_custom_data_at_3(&mut catalog).unwrap();
    let loaded = rust_test_custom_data_values(&mut catalog);

    assert_eq!(
        catalog_relative_paths(&temp_dir),
        vec![
            "data/custom/RustTestCustomData/RUST.A/\
             1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet"
                .to_string(),
            "data/custom/RustTestCustomData/RUST.A/\
             1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000010Z.parquet"
                .to_string(),
        ]
    );
    assert_eq!(
        loaded,
        vec![(1, f64::NAN.to_bits()), (4, 4.0_f64.to_bits())]
    );
}

fn hash_map_custom_data(ts_init: u64) -> Data {
    let item = RustTestHashMapCustomData {
        name: format!("row-{ts_init}"),
        prices: HashMap::from([
            ("AUD/USD.SIM".to_string(), Price::from("1.23456")),
            ("BTCUSDT.BINANCE".to_string(), Price::from("65432.10")),
            ("ETHUSDT.BINANCE".to_string(), Price::from("3456.78")),
        ]),
        ts_event: UnixNanos::from(ts_init),
        ts_init: UnixNanos::from(ts_init),
    };
    Data::Custom(CustomData::new(
        Arc::new(item),
        DataType::new("RustTestHashMapCustomData", None, None),
    ))
}

fn custom_with_two_metadata_keys(ts_init: u64) -> Data {
    let instrument_id = InstrumentId::from("RUST.A");
    let metadata = Params::new([("a".to_string(), json!(1)), ("b".to_string(), json!(2))].into());
    let item = RustTestCustomData {
        instrument_id,
        value: ts_init as f64,
        flag: true,
        ts_event: UnixNanos::from(ts_init),
        ts_init: UnixNanos::from(ts_init),
    };
    Data::Custom(CustomData::new(
        Arc::new(item),
        DataType::new(
            "RustTestCustomData",
            Some(metadata),
            Some(instrument_id.to_string()),
        ),
    ))
}

// Formats JSON with object keys in descending order at every level and spaces after
// separators, a form `serde_json` never writes.
fn json_out_of_order(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| b.0.cmp(a.0));
            let entries = entries
                .into_iter()
                .map(|(key, value)| format!("{}: {}", json!(key), json_out_of_order(value)))
                .collect::<Vec<_>>();
            format!("{{{}}}", entries.join(", "))
        }
        serde_json::Value::Array(values) => {
            let values = values.iter().map(json_out_of_order).collect::<Vec<_>>();
            format!("[{}]", values.join(", "))
        }
        value => value.to_string(),
    }
}

// Rewrites the JSON in `column` of every row of a Parquet file out of order, keeping the schema.
fn rewrite_json_column_out_of_order(path: &std::path::Path, column: &str) {
    let builder = ParquetRecordBatchReaderBuilder::try_new(fs::File::open(path).unwrap()).unwrap();
    let schema = builder.schema().clone();
    let index = schema.index_of(column).unwrap();
    let batches = builder
        .build()
        .unwrap()
        .map(|batch| {
            let batch = batch.unwrap();
            let values = batch
                .column(index)
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .unwrap()
                .iter()
                .map(|value| {
                    let value: serde_json::Value = serde_json::from_str(value.unwrap()).unwrap();
                    Some(json_out_of_order(&value))
                })
                .collect::<arrow::array::StringArray>();
            let mut columns = batch.columns().to_vec();
            columns[index] = Arc::new(values);
            arrow::record_batch::RecordBatch::try_new(schema.clone(), columns).unwrap()
        })
        .collect::<Vec<_>>();
    let mut writer =
        parquet::arrow::ArrowWriter::try_new(fs::File::create(path).unwrap(), schema, None)
            .unwrap();

    for batch in &batches {
        writer.write(batch).unwrap();
    }
    writer.close().unwrap();
}

/// A rerun of an interrupted delete finds a split target whose JSON values equal the preserved
/// ones but are stored with another key order, so the delete completes. Custom JSON-backed fields
/// and the `data_type` column, which holds the metadata, are both compared by value.
#[rstest]
#[case::json_field(
    hash_map_custom_data,
    "RustTestHashMapCustomData",
    None,
    "prices",
    "data/custom/RustTestHashMapCustomData"
)]
#[case::data_type_metadata(
    custom_with_two_metadata_keys,
    "RustTestCustomData",
    Some("RUST.A"),
    "data_type",
    "data/custom/RustTestCustomData/RUST.A"
)]
fn test_delete_data_range_keeps_custom_split_target_holding_equal_json_rows(
    #[case] data: fn(u64) -> Data,
    #[case] type_name: &str,
    #[case] identifier: Option<&str>,
    #[case] column: &str,
    #[case] directory: &str,
) {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_data_enum(
            &[data(1), data(4)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(10)),
            Some(true),
        )
        .unwrap();
    catalog
        .write_data_enum(
            &[data(1)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(2)),
            Some(true),
        )
        .unwrap();
    let target = format!(
        "{directory}/1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet"
    );
    rewrite_json_column_out_of_order(&temp_dir.path().join(&target), column);

    catalog
        .delete_data_range(
            &NautilusDataType::Custom {
                type_name: type_name.to_string(),
            },
            identifier,
            Some(UnixNanos::from(3)),
            Some(UnixNanos::from(3)),
        )
        .unwrap();
    let loaded = catalog
        .query_custom_data_dynamic(type_name, None, None, None, None, None, true)
        .unwrap();

    assert_eq!(
        catalog_relative_paths(&temp_dir),
        vec![
            target,
            format!(
                "{directory}/1970-01-01T00-00-00-000000004Z_1970-01-01T00-00-00-000000010Z.parquet"
            ),
        ]
    );
    assert_eq!(loaded, vec![data(1), data(4)]);
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(Params::default()))]
fn test_delete_data_range_keeps_custom_split_target_holding_empty_metadata(
    #[case] metadata: Option<Params>,
) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let data = |ts_init| {
        let Data::Custom(mut custom) = custom_with_source("a", ts_init) else {
            unreachable!()
        };

        custom.data_type = DataType::new(
            "RustTestCustomData",
            metadata.clone(),
            Some("RUST.A".to_string()),
        );
        Data::Custom(custom)
    };

    catalog
        .write_data_enum(
            &[data(1), data(4)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(10)),
            Some(true),
        )
        .unwrap();
    catalog
        .write_data_enum(
            &[data(1)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(2)),
            Some(true),
        )
        .unwrap();

    delete_rust_test_custom_data_at_3(&mut catalog).unwrap();
    let loaded = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&["RUST.A".to_string()]),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(loaded, vec![data(1), data(4)]);
}

/// An existing custom split target that lacks preserved rows fails the delete without changes.
#[rstest]
fn test_delete_data_range_rejects_custom_split_target_missing_rows() {
    ensure_test_custom_data_registered();
    let (temp_dir, mut catalog) = create_temp_catalog();
    catalog
        .write_data_enum(
            &[custom_with_source("a", 1), custom_with_source("a", 4)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(10)),
            Some(true),
        )
        .unwrap();
    catalog
        .write_data_enum(
            &[custom_with_source("a", 2)],
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(2)),
            Some(true),
        )
        .unwrap();
    let files_before = snapshot_catalog_files(&temp_dir);

    let error = delete_rust_test_custom_data_at_3(&mut catalog).unwrap_err();

    assert_eq!(
        error.to_string(),
        "Cannot preserve the rows outside the deleted range: their target file \
         data/custom/RustTestCustomData/RUST.A/\
         1970-01-01T00-00-00-000000000Z_1970-01-01T00-00-00-000000002Z.parquet \
         already exists without them"
    );
    assert_eq!(snapshot_catalog_files(&temp_dir), files_before);
}

#[rstest]
#[cfg(feature = "python")]
fn test_macro_yield_curve_data_roundtrip() {
    use std::sync::Arc;

    use nautilus_model::data::{CustomData, Data, DataType};

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let data_type = DataType::new("MacroYieldCurveData", None, None);

    let tenors = vec![0.25, 0.5, 1.0, 2.0, 5.0];
    let interest_rates = vec![0.025, 0.03, 0.035, 0.04, 0.045];

    let original_data = [
        MacroYieldCurveData {
            curve_name: "USD".to_string(),
            tenors,
            interest_rates,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        },
        MacroYieldCurveData {
            curve_name: "EUR".to_string(),
            tenors: vec![1.0, 2.0],
            interest_rates: vec![0.02, 0.025],
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(2),
        },
    ];

    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    let loaded: Vec<Data> = catalog
        .query_custom_data_dynamic("MacroYieldCurveData", None, None, None, None, None, true)
        .unwrap();

    assert_eq!(loaded.len(), original_data.len());

    for (expected, actual) in original_data.iter().zip(loaded.iter()) {
        if let Data::Custom(custom) = actual {
            assert_eq!(custom.data_type.type_name(), "MacroYieldCurveData");
            let macro_curve: &MacroYieldCurveData = custom
                .data
                .as_any()
                .downcast_ref::<MacroYieldCurveData>()
                .expect("Expected MacroYieldCurveData");
            assert_eq!(expected, macro_curve);
        } else {
            panic!("Expected Data::Custom variant");
        }
    }
}

#[rstest]
fn test_query_repeated_calls() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let quotes = vec![create_quote_tick(1000), create_quote_tick(2000)];
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    let result1 = catalog
        .query::<QuoteTick>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .optimize_file_loading(true)
        .execute()
        .unwrap();
    assert_eq!(result1.len(), 2);

    // This was returning empty before the fix
    let result2 = catalog
        .query::<QuoteTick>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .optimize_file_loading(true)
        .execute()
        .unwrap();
    assert_eq!(result2.len(), 2);

    let result3 = catalog
        .query::<QuoteTick>()
        .identifiers(vec!["ETH/USDT.BINANCE".to_string()])
        .optimize_file_loading(true)
        .execute()
        .unwrap();
    assert_eq!(result3.len(), 2);

    assert_eq!(result1[0].ts_init, result2[0].ts_init);
    assert_eq!(result1[1].ts_init, result2[1].ts_init);
    assert_eq!(result2[0].ts_init, result3[0].ts_init);
    assert_eq!(result2[1].ts_init, result3[1].ts_init);
}

#[rstest]
fn test_write_skips_if_file_exists() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Write initial data
    let bars1 = vec![create_bar(1), create_bar(2)];
    let path1 = catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    // Attempt to write same interval again (same timestamps)
    let bars2 = vec![create_bar(1), create_bar(2)];
    let path2 = catalog.write_to_parquet(&bars2, None, None, None).unwrap();

    // Should return the same path (file exists, write skipped)
    assert_eq!(path1, path2);

    // Verify only one file exists
    let bar_type = create_bar(1).bar_type.to_string();
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(intervals, vec![(1, 2)]);
}

fn create_bar_with_close(ts_init: u64, close: &str) -> Bar {
    Bar {
        close: Price::from(close),
        ..create_bar(ts_init)
    }
}

#[rstest]
fn test_write_skips_if_file_holds_same_rows_in_another_order() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let first = create_bar_with_close(1, "1.00000");
    let second = create_bar_with_close(1, "1.05000");
    let stored = vec![first, second, create_bar(2)];
    let path = catalog.write_to_parquet(&stored, None, None, None).unwrap();

    let repeated = catalog
        .write_to_parquet(&[second, first, create_bar(2)], None, None, None)
        .unwrap();
    let rows = catalog.query::<Bar>().execute();

    assert_eq!(repeated, path);
    assert_eq!(rows.unwrap(), stored);
}

#[rstest]
#[case::changed_row(&["1.00000", "1.05000"], &["1.00000", "1.06000"], false)]
#[case::changed_row_without_disjoint_check(&["1.00000", "1.05000"], &["1.00000", "1.06000"], true)]
#[case::fewer_rows(&["1.00000", "1.05000", "1.05000"], &["1.00000", "1.05000"], false)]
#[case::other_repeats(
    &["1.00000", "1.05000", "1.05000"],
    &["1.00000", "1.00000", "1.05000"],
    false
)]
fn test_write_errors_if_file_exists_with_different_rows(
    #[case] stored: &[&str],
    #[case] written: &[&str],
    #[case] skip_disjoint_check: bool,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let bars = |closes: &[&str]| {
        closes
            .iter()
            .map(|close| create_bar_with_close(1, close))
            .collect::<Vec<_>>()
    };
    catalog
        .write_to_parquet(&bars(stored), None, None, None)
        .unwrap();

    let result = catalog.write_to_parquet(&bars(written), None, None, Some(skip_disjoint_check));
    let rows = catalog.query::<Bar>().execute();

    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("the file exists with different rows"),
        "{error}"
    );
    assert_eq!(rows.unwrap(), bars(stored));
}

#[rstest]
fn test_write_instruments_compares_the_existing_file() {
    let (_temp_dir, catalog) = create_temp_catalog();
    let stored = audusd_sim();
    let mut changed = stored.clone();
    changed.price_precision = 4;
    changed.price_increment = Price::from("0.0001");
    let paths = catalog
        .write_instruments(vec![InstrumentAny::CurrencyPair(stored.clone())])
        .unwrap();

    let repeated = catalog
        .write_instruments(vec![InstrumentAny::CurrencyPair(stored)])
        .unwrap();
    let result = catalog.write_instruments(vec![InstrumentAny::CurrencyPair(changed)]);

    assert_eq!(repeated, paths);
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("the file exists with different rows"),
        "{error}"
    );
}

#[rstest]
fn test_write_custom_data_skips_if_file_holds_equal_maps() {
    ensure_test_custom_data_registered();
    let (_temp_dir, catalog) = create_temp_catalog();
    let data = || {
        let prices = (0..16)
            .map(|i| (format!("key-{i}"), Price::from("1.00000")))
            .collect();
        let item = RustTestHashMapCustomData {
            name: "maps".to_string(),
            prices,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        };
        vec![CustomData::new(
            Arc::new(item),
            DataType::new("RustTestHashMapCustomData", None, None),
        )]
    };
    let path = catalog
        .write_custom_data_batch(data(), None, None, None)
        .unwrap();

    let repeated = catalog
        .write_custom_data_batch(data(), None, None, None)
        .unwrap();

    assert_eq!(repeated, path);
}

#[rstest]
fn test_write_errors_on_overlapping_intervals() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Write initial data with interval (1, 5)
    let bars1 = vec![create_bar(1), create_bar(5)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    // Attempt to write overlapping interval (3, 7) - should fail
    let bars2 = vec![create_bar(3), create_bar(7)];
    let result = catalog.write_to_parquet(&bars2, None, None, None);

    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("non-disjoint intervals"));
}

#[rstest]
fn test_write_succeeds_with_disjoint_intervals() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Write first interval (1, 2)
    let bars1 = vec![create_bar(1), create_bar(2)];
    let bar_type = bars1[0].bar_type.to_string();
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    // Write non-overlapping interval (5, 6) - should succeed
    let bars2 = vec![create_bar(5), create_bar(6)];
    catalog.write_to_parquet(&bars2, None, None, None).unwrap();
    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();
    assert_eq!(intervals, vec![(1, 2), (5, 6)]);
}

#[rstest]
fn test_write_with_skip_disjoint_check() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Write initial data with interval (1, 5)
    let bars1 = vec![create_bar(1), create_bar(5)];
    catalog.write_to_parquet(&bars1, None, None, None).unwrap();

    // Write overlapping interval with skip_disjoint_check=true - should succeed
    let bars2 = vec![create_bar(3), create_bar(7)];
    let result = catalog.write_to_parquet(&bars2, None, None, Some(true));

    // Should succeed because we skipped the check
    assert!(result.is_ok());
}

#[rstest]
fn test_query_first_timestamp() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Write some bars
    let bars = vec![create_bar(1000), create_bar(2000), create_bar(3000)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    // Query first timestamp
    let first_ts = catalog
        .query_first_timestamp(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();

    assert!(first_ts.is_some());
    assert_eq!(first_ts.unwrap(), 1000);
}

#[rstest]
fn test_query_first_timestamp_empty() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let bar_type = create_bar(1).bar_type.to_string();
    // Query first timestamp when no data exists
    let first_ts = catalog
        .query_first_timestamp(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();

    assert!(first_ts.is_none());
}

#[rstest]
fn test_query_last_timestamp() {
    let (_temp_dir, catalog) = create_temp_catalog();

    // Write some bars
    let bars = vec![create_bar(1000), create_bar(2000), create_bar(3000)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();

    let bar_type = bars[0].bar_type.to_string();
    // Query last timestamp
    let last_ts = catalog
        .query_last_timestamp(&NautilusDataType::Bar.into(), Some(&bar_type))
        .unwrap();

    assert!(last_ts.is_some());
    assert_eq!(last_ts.unwrap(), 3000);
}

#[rstest]
fn test_list_data_types() {
    let (_temp_dir, catalog) = create_temp_catalog();

    let empty = catalog.list_data_types().unwrap();

    let bars = vec![create_bar(1000)];
    catalog.write_to_parquet(&bars, None, None, None).unwrap();
    let data_types = catalog.list_data_types().unwrap();

    assert_eq!(empty, Vec::<CatalogDataType>::new());
    assert_eq!(
        data_types,
        vec![CatalogDataType::from(NautilusDataType::Bar)]
    );
}

#[rstest]
fn test_list_data_types_expands_custom_types_and_skips_unknown_directories() {
    ensure_test_custom_data_registered();
    let (temp_dir, catalog) = create_temp_catalog();
    let instrument_id = InstrumentId::from("RUST.LIST");
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

    let item = RustTestCustomData {
        instrument_id,
        value: 1.25,
        flag: true,
        ts_event: UnixNanos::from(10),
        ts_init: UnixNanos::from(11),
    };

    catalog
        .write_to_parquet(&[create_bar(1000)], None, None, None)
        .unwrap();
    catalog
        .write_custom_data_batch(
            vec![CustomData::new(Arc::new(item), data_type)],
            None,
            None,
            Some(false),
        )
        .unwrap();
    fs::create_dir_all(temp_dir.path().join("data/not_a_type")).unwrap();

    let data_types = catalog.list_data_types().unwrap();

    assert_eq!(
        data_types,
        vec![
            CatalogDataType::from(NautilusDataType::Bar),
            CatalogDataType::from(NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            }),
        ]
    );
}

#[rstest]
fn test_list_data_types_maps_record_and_instrument_directories() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let account_states = vec![AccountState::new(
        AccountId::from("SIM-001"),
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("1000.00 USD"),
            Money::from("200.00 USD"),
            Money::from("800.00 USD"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::from(1),
        UnixNanos::from(2),
        Some(Currency::USD()),
    )];
    let batch = AccountState::encode_batch(&account_states[0].metadata(), &account_states).unwrap();
    let params = Params::new([("identifier".to_string(), json!("SIM-001"))].into());
    CatalogWriter::write_records(
        &mut catalog,
        NautilusRecordType::AccountState,
        &[batch],
        Some(params),
    )
    .unwrap();
    catalog
        .write_instruments(vec![InstrumentAny::CurrencyPair(audusd_sim())])
        .unwrap();

    let data_types = catalog.list_data_types().unwrap();

    assert_eq!(
        data_types,
        vec![
            CatalogDataType::Record(NautilusRecordType::AccountState),
            CatalogDataType::Instrument(NautilusInstrumentType::CurrencyPair),
        ]
    );
}

#[rstest]
fn test_list_backtest_runs() {
    let (temp_dir, catalog) = create_temp_catalog();

    // Initially should be empty
    let runs = catalog.list_backtest_runs().unwrap();
    assert!(runs.is_empty());

    // Create a backtest directory manually (simulating a backtest run)
    // Need to create a file inside so the directory is visible to object store listing
    let backtest_dir = temp_dir.path().join("backtest").join("test_run_123");
    fs::create_dir_all(&backtest_dir).unwrap();
    // Create a dummy file so the directory shows up in listing
    let dummy_file = backtest_dir.join("dummy.txt");
    let mut file = fs::File::create(&dummy_file).unwrap();
    file.write_all(b"test").unwrap();

    // A stray file beside the run directories is not a run
    fs::write(temp_dir.path().join("backtest").join("stray.txt"), b"test").unwrap();

    // Now should list the run
    let runs = catalog.list_backtest_runs().unwrap();
    assert_eq!(runs, vec!["test_run_123".to_string()]);
}

#[rstest]
fn test_list_live_runs() {
    let (temp_dir, catalog) = create_temp_catalog();

    // Initially should be empty
    let runs = catalog.list_live_runs().unwrap();
    assert!(runs.is_empty());

    // Create a live directory manually (simulating a live run)
    // Need to create a file inside so the directory is visible to object store listing
    let live_dir = temp_dir.path().join("live").join("test_live_456");
    fs::create_dir_all(&live_dir).unwrap();
    // Create a dummy file so the directory shows up in listing
    let dummy_file = live_dir.join("dummy.txt");
    let mut file = fs::File::create(&dummy_file).unwrap();
    file.write_all(b"test").unwrap();

    // Now should list the run
    let runs = catalog.list_live_runs().unwrap();
    assert!(runs.iter().any(|i: &String| i == "test_live_456"));
}

#[rstest]
fn test_list_backtest_runs_returns_listing_errors() {
    let (temp_dir, catalog) = create_temp_catalog();
    fs::write(temp_dir.path().join("backtest"), b"not a directory").unwrap();

    let error = catalog.list_backtest_runs().unwrap_err().to_string();

    assert!(error.starts_with("failed to list "), "{error}");
    assert!(error.ends_with("backtest"), "{error}");
}

#[rstest]
fn test_convert_stream_to_data_no_files() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    // Should return Ok(()) when no files are found (not an error)
    let result = catalog.convert_stream_to_data(
        "test_instance",
        &NautilusDataType::QuoteTick.into(),
        Environment::Backtest,
        None,
        false,
    );

    assert!(result.is_ok(), "Should return Ok when no files found");
}

#[rstest]
fn test_convert_stream_to_data_rejects_instrument_class() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let error = catalog
        .convert_stream_to_data(
            "test_instance",
            &NautilusInstrumentType::Equity.into(),
            Environment::Backtest,
            None,
            false,
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Streams stage instruments under the aggregate family, not Equity; \
         pass the Instrument data type",
        "Should name the aggregate family for class selectors",
    );
}

#[rstest]
#[cfg(feature = "defi")]
fn test_convert_stream_to_data_rejects_unsupported_family() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let error = catalog
        .convert_stream_to_data(
            "test_instance",
            &NautilusDataType::Defi.into(),
            Environment::Backtest,
            None,
            false,
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Streams do not support Defi",
        "Should reject families streams cannot stage",
    );
}

#[rstest]
fn test_convert_stream_to_data_writes_flat_stream_file() {
    use std::sync::Arc;

    use arrow::{
        array::{StringArray, UInt64Array},
        datatypes::{DataType, Field, Schema},
        ipc::writer::StreamWriter,
        record_batch::RecordBatch,
    };
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let (temp_dir, mut catalog) = create_temp_catalog();
    let feather_dir = temp_dir.path().join("backtest").join("test_instance_flat");
    fs::create_dir_all(&feather_dir).unwrap();

    let schema = Arc::new(Schema::new(vec![
        Field::new("ts_init", DataType::UInt64, false),
        Field::new("ts_event", DataType::UInt64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(UInt64Array::from(vec![200, 100])),
            Arc::new(UInt64Array::from(vec![20, 10])),
            Arc::new(StringArray::from(vec!["b", "a"])),
        ],
    )
    .unwrap();

    let feather_path = feather_dir.join("account_state_0.feather");
    let mut feather_file = fs::File::create(feather_path).unwrap();
    let mut writer = StreamWriter::try_new(&mut feather_file, &schema).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();

    catalog
        .convert_stream_to_data(
            "test_instance_flat",
            &NautilusRecordType::AccountState.into(),
            Environment::Backtest,
            None,
            false,
        )
        .unwrap();

    let files = catalog
        .query_files(&NautilusRecordType::AccountState.into(), None, None, None)
        .unwrap();
    assert_eq!(files.len(), 1);

    let parquet_path = std::path::PathBuf::from(&files[0]);

    let parquet_path = if parquet_path.is_absolute() {
        parquet_path
    } else {
        temp_dir.path().join(parquet_path)
    };

    let parquet_file = fs::File::open(parquet_path).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(parquet_file).unwrap();
    let mut reader = builder.build().unwrap();
    let parquet_batch = reader.next().unwrap().unwrap();

    let ts_init = parquet_batch
        .column(0)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .unwrap();
    let payload = parquet_batch
        .column(2)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(ts_init.value(0), 100);
    assert_eq!(ts_init.value(1), 200);
    assert_eq!(payload.value(0), "a");
    assert_eq!(payload.value(1), "b");
}

#[rstest]
fn test_convert_stream_to_data_keeps_flat_stream_file_with_identifiers() {
    use std::sync::Arc;

    use arrow::{
        array::{StringArray, UInt64Array},
        datatypes::{DataType, Field, Schema},
        ipc::writer::StreamWriter,
        record_batch::RecordBatch,
    };

    let (temp_dir, mut catalog) = create_temp_catalog();
    let feather_dir = temp_dir
        .path()
        .join("backtest")
        .join("test_instance_flat_filter");
    fs::create_dir_all(&feather_dir).unwrap();

    let schema = Arc::new(Schema::new(vec![
        Field::new("ts_init", DataType::UInt64, false),
        Field::new("ts_event", DataType::UInt64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(UInt64Array::from(vec![100])),
            Arc::new(UInt64Array::from(vec![100])),
            Arc::new(StringArray::from(vec!["account"])),
        ],
    )
    .unwrap();

    let feather_path = feather_dir.join("account_state_0.feather");
    let mut feather_file = fs::File::create(feather_path).unwrap();
    let mut writer = StreamWriter::try_new(&mut feather_file, &schema).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();

    let identifiers = vec!["AUD/USD.SIM".to_string()];
    catalog
        .convert_stream_to_data(
            "test_instance_flat_filter",
            &NautilusRecordType::AccountState.into(),
            Environment::Backtest,
            Some(&identifiers),
            false,
        )
        .unwrap();

    let files = catalog
        .query_files(&NautilusRecordType::AccountState.into(), None, None, None)
        .unwrap();
    assert_eq!(files.len(), 1);
}

#[rstest]
fn test_convert_stream_to_data_ignores_flat_stream_file_with_non_timestamp_suffix() {
    use std::sync::Arc;

    use arrow::{
        array::{StringArray, UInt64Array},
        datatypes::{DataType, Field, Schema},
        ipc::writer::StreamWriter,
        record_batch::RecordBatch,
    };
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let (temp_dir, mut catalog) = create_temp_catalog();
    let feather_dir = temp_dir
        .path()
        .join("backtest")
        .join("test_instance_flat_suffix");
    fs::create_dir_all(&feather_dir).unwrap();

    for (filename, ts_init, payload) in [
        ("account_state_0.feather", 100, "valid"),
        ("account_state_extra_0.feather", 200, "invalid"),
    ] {
        let schema = Arc::new(Schema::new(vec![
            Field::new("ts_init", DataType::UInt64, false),
            Field::new("ts_event", DataType::UInt64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt64Array::from(vec![ts_init])),
                Arc::new(UInt64Array::from(vec![ts_init])),
                Arc::new(StringArray::from(vec![payload])),
            ],
        )
        .unwrap();

        let feather_path = feather_dir.join(filename);
        let mut feather_file = fs::File::create(feather_path).unwrap();
        let mut writer = StreamWriter::try_new(&mut feather_file, &schema).unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
    }

    catalog
        .convert_stream_to_data(
            "test_instance_flat_suffix",
            &NautilusRecordType::AccountState.into(),
            Environment::Backtest,
            None,
            false,
        )
        .unwrap();

    let files = catalog
        .query_files(&NautilusRecordType::AccountState.into(), None, None, None)
        .unwrap();
    assert_eq!(files.len(), 1);

    let parquet_path = std::path::PathBuf::from(&files[0]);

    let parquet_path = if parquet_path.is_absolute() {
        parquet_path
    } else {
        temp_dir.path().join(parquet_path)
    };

    let parquet_file = fs::File::open(parquet_path).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(parquet_file).unwrap();
    let mut reader = builder.build().unwrap();
    let parquet_batch = reader.next().unwrap().unwrap();

    let ts_init = parquet_batch
        .column(0)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .unwrap();
    let payload = parquet_batch
        .column(2)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(ts_init.value(0), 100);
    assert_eq!(payload.value(0), "valid");
}

#[rstest]
fn test_convert_stream_to_data_writes_arrow_batches_without_deserializing() {
    use std::sync::Arc;

    use arrow::{
        array::{Array, StringArray, UInt64Array},
        datatypes::{DataType, Field, Schema},
        ipc::writer::StreamWriter,
        record_batch::RecordBatch,
    };
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let (temp_dir, mut catalog) = create_temp_catalog();
    let feather_dir = temp_dir
        .path()
        .join("backtest")
        .join("test_instance")
        .join("quotes")
        .join("AUDUSD.SIM");
    fs::create_dir_all(&feather_dir).unwrap();

    let mut metadata = HashMap::new();
    metadata.insert("instrument_id".to_string(), "AUD/USD.SIM".to_string());

    let schema = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("ts_init", DataType::UInt64, false),
            Field::new("ts_event", DataType::UInt64, false),
            Field::new("payload", DataType::Utf8, false),
        ],
        metadata,
    ));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(UInt64Array::from(vec![300, 100, 200])),
            Arc::new(UInt64Array::from(vec![30, 10, 20])),
            Arc::new(StringArray::from(vec!["c", "a", "b"])),
        ],
    )
    .unwrap();

    let feather_path = feather_dir.join("AUDUSD.SIM_0.feather");
    let mut feather_file = fs::File::create(feather_path).unwrap();
    let mut writer = StreamWriter::try_new(&mut feather_file, &schema).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();

    catalog
        .convert_stream_to_data(
            "test_instance",
            &NautilusDataType::QuoteTick.into(),
            Environment::Backtest,
            None,
            false,
        )
        .unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::QuoteTick.into(),
            Some(vec!["AUD/USD.SIM".to_string()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(files.len(), 1);

    let parquet_path = std::path::PathBuf::from(&files[0]);

    let parquet_path = if parquet_path.is_absolute() {
        parquet_path
    } else {
        temp_dir.path().join(parquet_path)
    };

    let parquet_file = fs::File::open(parquet_path).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(parquet_file).unwrap();
    let parquet_schema = builder.schema().clone();
    assert_eq!(
        parquet_schema.metadata().get("instrument_id"),
        Some(&"AUD/USD.SIM".to_string()),
    );

    let mut reader = builder.build().unwrap();
    let parquet_batch = reader.next().unwrap().unwrap();
    assert_eq!(parquet_batch.num_rows(), 3);
    assert_eq!(parquet_batch.num_columns(), 3);

    let ts_init = parquet_batch
        .column(0)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .unwrap();
    assert_eq!(ts_init.value(0), 100);
    assert_eq!(ts_init.value(1), 200);
    assert_eq!(ts_init.value(2), 300);

    let payload = parquet_batch
        .column(2)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(payload.value(0), "a");
    assert_eq!(payload.value(1), "b");
    assert_eq!(payload.value(2), "c");
}

#[rstest]
fn test_convert_stream_to_data_converts_bar_type_metadata_to_external() {
    use std::sync::Arc;

    use arrow::{
        array::{StringArray, UInt64Array},
        datatypes::{DataType, Field, Schema},
        ipc::writer::StreamWriter,
        record_batch::RecordBatch,
    };
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let (temp_dir, mut catalog) = create_temp_catalog();
    let bar_type_internal = BarType::new(
        audusd_sim_id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::Internal,
    )
    .to_string();
    let bar_type_external = BarType::new(
        audusd_sim_id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::External,
    )
    .to_string();
    let feather_dir = temp_dir
        .path()
        .join("backtest")
        .join("test_instance_bars")
        .join("bars")
        .join(bar_type_internal.replace('/', ""));
    fs::create_dir_all(&feather_dir).unwrap();

    let mut metadata = HashMap::new();
    metadata.insert("bar_type".to_string(), bar_type_internal);

    let schema = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("ts_init", DataType::UInt64, false),
            Field::new("ts_event", DataType::UInt64, false),
            Field::new("payload", DataType::Utf8, false),
        ],
        metadata,
    ));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(UInt64Array::from(vec![100])),
            Arc::new(UInt64Array::from(vec![100])),
            Arc::new(StringArray::from(vec!["bars"])),
        ],
    )
    .unwrap();

    let feather_path = feather_dir.join("bars_0.feather");
    let mut feather_file = fs::File::create(feather_path).unwrap();
    let mut writer = StreamWriter::try_new(&mut feather_file, &schema).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();

    catalog
        .convert_stream_to_data(
            "test_instance_bars",
            &NautilusDataType::Bar.into(),
            Environment::Backtest,
            None,
            false,
        )
        .unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::Bar.into(),
            Some(vec![bar_type_external.clone()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(files.len(), 1);

    let parquet_path = std::path::PathBuf::from(&files[0]);

    let parquet_path = if parquet_path.is_absolute() {
        parquet_path
    } else {
        temp_dir.path().join(parquet_path)
    };

    let parquet_file = fs::File::open(parquet_path).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(parquet_file).unwrap();
    assert_eq!(
        builder.schema().metadata().get("bar_type"),
        Some(&bar_type_external),
    );
}

#[rstest]
fn test_instrument_roundtrip_with_info_params() {
    // Roundtrip an instrument with info (Params) through the Rust catalog to ensure
    // Params serialization/deserialization is correct.
    let (_temp_dir, catalog) = create_temp_catalog();

    let info = Params::new(
        [
            ("venue_extra".to_string(), json!("custom_value")),
            ("count".to_string(), json!(42_u64)),
            ("enabled".to_string(), json!(true)),
        ]
        .into(),
    );

    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let currency_pair = CurrencyPair::build_checked(
        instrument_id,
        Symbol::from("AUD/USD"),
        Currency::from("AUD"),
        Currency::from("USD"),
        5,
        0,
        Price::new(0.00001, 5),
        Quantity::new(1.0, 0),
        None, // multiplier
        None, // lot_size
        None, // max_quantity
        None, // min_quantity
        None, // max_notional
        None, // min_notional
        None, // max_price
        None, // min_price
        Some(Decimal::from(3) / Decimal::from(100)),
        Some(Decimal::from(3) / Decimal::from(100)),
        None,
        Some(info.clone()),
        UnixNanos::default(),
        UnixNanos::default(),
    )
    .unwrap();

    let instrument_any = InstrumentAny::CurrencyPair(currency_pair);
    let id_str = Instrument::id(&instrument_any).to_string();

    catalog
        .write_instruments(vec![instrument_any.clone()])
        .unwrap();

    let ids = vec![id_str];
    let read = catalog.query_instruments(Some(&ids)).unwrap();

    assert_eq!(
        serde_json::to_value(&read).unwrap(),
        serde_json::to_value(vec![instrument_any]).unwrap()
    );
    assert_eq!(read.len(), 1, "Should read back exactly one instrument");

    let read_any = &read[0];

    let InstrumentAny::CurrencyPair(read_cp) = read_any else {
        panic!("Expected CurrencyPair");
    };

    assert_eq!(read_cp.id, instrument_id);
    assert_eq!(
        read_cp.info,
        Some(info),
        "info (Params) must roundtrip unchanged"
    );
}

#[rstest]
fn test_write_instruments_appends_time_series_versions_for_same_instrument() {
    let temp_dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let base = audusd_sim();
    let base_id = base.id;
    let base_info = base.info.clone().unwrap_or_default();

    let mut instrument_v1 = base.clone();
    let mut info_v1 = IndexMap::clone(&base_info);
    info_v1.insert("venue_extra".to_string(), json!("v1"));
    instrument_v1.info = Some(Params::new(info_v1));
    instrument_v1.ts_event = UnixNanos::from(1_000);
    instrument_v1.ts_init = UnixNanos::from(1_000);

    let mut instrument_v2 = base;
    let mut info_v2 = IndexMap::clone(&base_info);
    info_v2.insert("venue_extra".to_string(), json!("v2"));
    instrument_v2.info = Some(Params::new(info_v2));
    instrument_v2.ts_event = UnixNanos::from(2_000);
    instrument_v2.ts_init = UnixNanos::from(2_000);

    let instrument_v1 = InstrumentAny::CurrencyPair(instrument_v1);
    let instrument_v2 = InstrumentAny::CurrencyPair(instrument_v2);

    catalog.write_instruments(vec![instrument_v1]).unwrap();
    catalog.write_instruments(vec![instrument_v2]).unwrap();

    let id_str = base_id.to_string();
    let ids = vec![id_str.clone()];
    let read = catalog.query_instruments(Some(&ids)).unwrap();
    assert_eq!(read.len(), 2, "Should read back both instrument versions");
    assert_eq!(HasTsInit::ts_init(&read[0]), UnixNanos::from(1_000));
    assert_eq!(HasTsInit::ts_init(&read[1]), UnixNanos::from(2_000));

    let filtered = catalog
        .query_instruments_filtered(
            Some(&ids),
            Some(UnixNanos::from(1_500)),
            Some(UnixNanos::from(2_500)),
        )
        .unwrap();
    assert_eq!(filtered.len(), 1, "Should filter to the matching version");
    assert_eq!(HasTsInit::ts_init(&filtered[0]), UnixNanos::from(2_000));

    let intervals = catalog
        .get_intervals(&NautilusInstrumentType::CurrencyPair.into(), Some(&id_str))
        .unwrap();
    assert_eq!(intervals, vec![(1_000, 1_000), (2_000, 2_000)]);
}

#[rstest]
fn test_data_catalog_instruments_applies_where_clause() {
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let mut instrument_v1 = audusd_sim();
    let instrument_id = instrument_v1.id;
    instrument_v1.ts_event = UnixNanos::from(1_000);
    instrument_v1.ts_init = UnixNanos::from(1_000);

    let mut instrument_v2 = audusd_sim();
    instrument_v2.ts_event = UnixNanos::from(2_000);
    instrument_v2.ts_init = UnixNanos::from(2_000);

    catalog
        .write_instruments(vec![
            InstrumentAny::CurrencyPair(instrument_v1),
            InstrumentAny::CurrencyPair(instrument_v2),
        ])
        .unwrap();

    let ids = vec![instrument_id.to_string()];
    let loaded = CatalogReader::instruments(
        &mut catalog,
        &CatalogInstrumentQuery::new()
            .with_instrument_ids(Some(ids))
            .with_where_clause(Some(
                "ts_init = TIMESTAMP '1970-01-01 00:00:00.000002000'".to_string(),
            )),
    )
    .unwrap();

    assert_eq!(loaded.len(), 1);
    assert_eq!(Instrument::id(&loaded[0]), instrument_id);
    assert_eq!(HasTsInit::ts_init(&loaded[0]), UnixNanos::from(2_000));
}

#[rstest]
#[case::class_order(1_000, 2_000)]
#[case::reverse_class_order(2_000, 1_000)]
fn test_instrument_family_coverage_spans_every_class(
    #[case] currency_pair_ts: u64,
    #[case] equity_ts: u64,
) {
    let temp_dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let mut currency_pair = audusd_sim();
    currency_pair.ts_event = UnixNanos::from(currency_pair_ts);
    currency_pair.ts_init = UnixNanos::from(currency_pair_ts);
    let mut equity = equity_aapl();
    equity.ts_event = UnixNanos::from(equity_ts);
    equity.ts_init = UnixNanos::from(equity_ts);

    catalog
        .write_instruments(vec![
            InstrumentAny::CurrencyPair(currency_pair),
            InstrumentAny::Equity(equity),
        ])
        .unwrap();

    let aggregate = catalog
        .get_intervals(&NautilusDataType::Instrument.into(), None)
        .unwrap();
    assert_eq!(aggregate, vec![(1_000, 1_000), (2_000, 2_000)]);

    assert_eq!(
        catalog
            .get_intervals(&NautilusInstrumentType::CurrencyPair.into(), None)
            .unwrap(),
        vec![(currency_pair_ts, currency_pair_ts)]
    );
    assert_eq!(
        catalog
            .get_intervals(&NautilusInstrumentType::Equity.into(), None)
            .unwrap(),
        vec![(equity_ts, equity_ts)]
    );

    assert_eq!(
        catalog
            .query_first_timestamp(&NautilusDataType::Instrument.into(), None)
            .unwrap(),
        Some(1_000)
    );
    assert_eq!(
        catalog
            .query_last_timestamp(&NautilusDataType::Instrument.into(), None)
            .unwrap(),
        Some(2_000)
    );
    assert_eq!(
        catalog
            .get_missing_intervals_for_request(0, 3_000, &NautilusDataType::Instrument.into(), None)
            .unwrap(),
        vec![(0, 999), (1_001, 1_999), (2_001, 3_000)]
    );
}

#[rstest]
fn test_instrument_family_file_operations_span_every_class() {
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let currency_pair_id = audusd_sim().id.to_string();
    let equity_id = equity_aapl().id.to_string();

    for ts in [1_000_u64, 2_000] {
        let mut currency_pair = audusd_sim();
        currency_pair.ts_event = UnixNanos::from(ts);
        currency_pair.ts_init = UnixNanos::from(ts);
        let mut equity = equity_aapl();
        equity.ts_event = UnixNanos::from(ts);
        equity.ts_init = UnixNanos::from(ts);
        catalog
            .write_instruments(vec![InstrumentAny::CurrencyPair(currency_pair)])
            .unwrap();
        catalog
            .write_instruments(vec![InstrumentAny::Equity(equity)])
            .unwrap();
    }

    let files = catalog
        .query_files(&NautilusDataType::Instrument.into(), None, None, None)
        .unwrap();
    assert_eq!(files.len(), 4);

    let mut listed = catalog
        .list_instruments(&NautilusDataType::Instrument.into())
        .unwrap();
    listed.sort();
    let mut expected = vec![
        urisafe_instrument_id(&currency_pair_id),
        urisafe_instrument_id(&equity_id),
    ];
    expected.sort();
    assert_eq!(listed, expected);

    let metadata = CatalogReader::query_metadata(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Instrument),
    )
    .unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(metadata[0].first_ts_init, UnixNanos::from(1_000));
    assert_eq!(metadata[1].first_ts_init, UnixNanos::from(1_000));

    catalog
        .consolidate_data(
            &NautilusDataType::Instrument.into(),
            None,
            None,
            None,
            Some(false),
            None,
        )
        .unwrap();

    assert_eq!(
        catalog
            .query_files(
                &NautilusInstrumentType::CurrencyPair.into(),
                None,
                None,
                None
            )
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        catalog
            .query_files(&NautilusInstrumentType::Equity.into(), None, None, None)
            .unwrap()
            .len(),
        1
    );

    catalog
        .reset_data_file_names(&NautilusDataType::Instrument.into(), None)
        .unwrap();
    assert_eq!(
        catalog
            .get_intervals(&NautilusDataType::Instrument.into(), None)
            .unwrap(),
        vec![(1_000, 2_000)]
    );
}

#[rstest]
fn test_list_instruments_aggregate_reports_shared_identifier_once() {
    let temp_dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();
    let currency_pair = audusd_sim();
    let shared_id = currency_pair.id;
    let mut equity = equity_aapl();
    equity.id = shared_id;
    catalog
        .write_instruments(vec![
            InstrumentAny::CurrencyPair(currency_pair),
            InstrumentAny::Equity(equity),
        ])
        .unwrap();

    assert_eq!(
        catalog
            .list_instruments(&NautilusDataType::Instrument.into())
            .unwrap(),
        vec![urisafe_instrument_id(&shared_id.to_string())]
    );
}

#[rstest]
#[case::aggregate(CatalogDataType::Data(NautilusDataType::Instrument), "Instrument")]
#[case::class(CatalogDataType::Instrument(NautilusInstrumentType::Equity), "Equity")]
#[case::record(
    CatalogDataType::Record(NautilusRecordType::AccountState),
    "AccountState"
)]
fn test_consolidate_data_by_period_rejects_non_data_selectors(
    #[case] data_type: CatalogDataType,
    #[case] display: &str,
) {
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let error = catalog
        .consolidate_data_by_period(&data_type, None, None, None, None, None)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Period consolidation applies to data families only, not {display}; \
             use consolidate_data"
        )
    );
}

#[rstest]
#[case::both_adjacent(2_000, 3_000)]
#[case::later_class_adjacent(1_000, 1_000)]
fn test_extend_file_name_extends_every_class_holding_the_identifier(
    #[case] currency_pair_ts: u64,
    #[case] currency_pair_end: u64,
) {
    let temp_dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let mut currency_pair = audusd_sim();
    let shared_id = currency_pair.id;
    currency_pair.ts_event = UnixNanos::from(currency_pair_ts);
    currency_pair.ts_init = UnixNanos::from(currency_pair_ts);
    let mut equity = equity_aapl();
    equity.id = shared_id;
    equity.ts_event = UnixNanos::from(2_000);
    equity.ts_init = UnixNanos::from(2_000);
    let id_str = shared_id.to_string();
    catalog
        .write_instruments(vec![
            InstrumentAny::CurrencyPair(currency_pair),
            InstrumentAny::Equity(equity),
        ])
        .unwrap();

    catalog
        .extend_file_name(
            &NautilusDataType::Instrument.into(),
            Some(&id_str),
            UnixNanos::from(2_001),
            UnixNanos::from(3_000),
        )
        .unwrap();

    assert_eq!(
        catalog
            .get_intervals(&NautilusInstrumentType::CurrencyPair.into(), Some(&id_str))
            .unwrap(),
        vec![(currency_pair_ts, currency_pair_end)]
    );
    assert_eq!(
        catalog
            .get_intervals(&NautilusInstrumentType::Equity.into(), Some(&id_str))
            .unwrap(),
        vec![(2_000, 3_000)]
    );

    let error = catalog
        .extend_file_name(
            &NautilusDataType::Instrument.into(),
            Some("MISSING.SIM"),
            UnixNanos::from(1),
            UnixNanos::from(2),
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Cannot extend file name for Instrument: no instrument class holds MISSING.SIM; \
         name the class with a NautilusInstrumentType"
    );
}

#[rstest]
#[case::all(None, &[0, 1])]
#[case::currency_pair(Some(NautilusInstrumentType::CurrencyPair), &[0])]
#[case::equity(Some(NautilusInstrumentType::Equity), &[1])]
fn test_instrument_family_class_filter_applies_to_catalog_readers(
    #[case] instrument_type: Option<NautilusInstrumentType>,
    #[case] expected_indices: &[usize],
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let mut currency_pair = audusd_sim();
    currency_pair.ts_event = UnixNanos::from(1_000);
    currency_pair.ts_init = UnixNanos::from(1_000);
    let mut equity = equity_aapl();
    equity.ts_event = UnixNanos::from(2_000);
    equity.ts_init = UnixNanos::from(2_000);
    let instruments = vec![
        InstrumentAny::CurrencyPair(currency_pair),
        InstrumentAny::Equity(equity),
    ];
    catalog.write_instruments(instruments.clone()).unwrap();
    let expected = expected_indices
        .iter()
        .map(|&index| instruments[index].clone())
        .collect::<Vec<_>>();
    let mut expected_ids = expected
        .iter()
        .map(|instrument| instrument.id().to_string())
        .collect::<Vec<_>>();
    expected_ids.sort();
    let mut expected_metadata = Vec::new();

    for &index in expected_indices {
        let class = [
            NautilusInstrumentType::CurrencyPair,
            NautilusInstrumentType::Equity,
        ][index];
        expected_metadata.extend(
            catalog
                .query_metadata(&class.into(), None, None, None, None)
                .unwrap(),
        );
    }

    let query =
        CatalogQuery::new(NautilusDataType::Instrument).with_instrument_type(instrument_type);

    let loaded = CatalogReader::instruments(
        &mut catalog,
        &CatalogInstrumentQuery::new().with_instrument_type(instrument_type),
    )
    .unwrap();
    let batch = CatalogReader::query_batch(&mut catalog, &query).unwrap();
    let identifiers = CatalogReader::query_identifiers(&mut catalog, &query).unwrap();
    let display = CatalogReader::query_display_record_batches(&mut catalog, &query).unwrap();
    let metadata = CatalogReader::query_metadata(&mut catalog, &query).unwrap();

    assert_eq!(loaded, expected);
    assert_eq!(
        batch.to_data_vec_for_compat(),
        expected
            .iter()
            .cloned()
            .map(|instrument| Data::Instrument(Box::new(instrument)))
            .collect::<Vec<_>>()
    );
    assert_eq!(identifiers, expected_ids);
    assert_eq!(display, vec![encode_instruments(&expected).unwrap()]);
    assert_eq!(metadata, expected_metadata);
}

#[rstest]
fn test_query_metadata_honors_the_instrument_class_filter() {
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();
    let currency_pair = audusd_sim();
    let equity = equity_aapl();
    let equity_id = equity.id.to_string();
    catalog
        .write_instruments(vec![
            InstrumentAny::CurrencyPair(currency_pair),
            InstrumentAny::Equity(equity),
        ])
        .unwrap();

    let every_class = CatalogReader::query_metadata(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Instrument),
    )
    .unwrap();
    let equities = CatalogReader::query_metadata(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Instrument)
            .with_instrument_type(Some(NautilusInstrumentType::Equity)),
    )
    .unwrap();

    assert_eq!(every_class.len(), 2);
    assert_eq!(equities.len(), 1);
    assert_eq!(equities[0].metadata["instrument_id"], equity_id);
}

#[rstest]
fn test_write_instruments_groups_by_type_and_id_before_encoding() {
    let temp_dir = TempDir::new().unwrap();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    let currency_pair = audusd_sim();
    let shared_id = currency_pair.id;

    let mut equity = equity_aapl();
    equity.id = shared_id;
    equity.ts_event = UnixNanos::from(2_000);
    equity.ts_init = UnixNanos::from(2_000);

    let mut currency_pair = currency_pair;
    currency_pair.ts_event = UnixNanos::from(1_000);
    currency_pair.ts_init = UnixNanos::from(1_000);

    let written = catalog
        .write_instruments(vec![
            InstrumentAny::Equity(equity),
            InstrumentAny::CurrencyPair(currency_pair),
        ])
        .unwrap();

    assert_eq!(written.len(), 2);

    let id_str = shared_id.to_string();
    let currency_pair_intervals = catalog
        .get_intervals(&NautilusInstrumentType::CurrencyPair.into(), Some(&id_str))
        .unwrap();
    assert_eq!(currency_pair_intervals, vec![(1_000, 1_000)]);

    let equity_intervals = catalog
        .get_intervals(&NautilusInstrumentType::Equity.into(), Some(&id_str))
        .unwrap();
    assert_eq!(equity_intervals, vec![(2_000, 2_000)]);

    let ids = vec![id_str];
    let read = catalog.query_instruments(Some(&ids)).unwrap();
    assert_eq!(read.len(), 2);
    assert!(matches!(read[0], InstrumentAny::CurrencyPair(_)));
    assert!(matches!(read[1], InstrumentAny::Equity(_)));
    assert_eq!(HasTsInit::ts_init(&read[0]), UnixNanos::from(1_000));
    assert_eq!(HasTsInit::ts_init(&read[1]), UnixNanos::from(2_000));
}

// Regression: instrument decode must not fail on base currencies that are not
// pre-registered in CURRENCY_MAP (e.g. newly listed exchange assets). See issue #3898.
#[rstest]
fn test_instrument_roundtrip_with_unregistered_base_currency() {
    // Use a deliberately unusual code that is not pre-registered in CURRENCY_MAP,
    // and construct the Currency via `Currency::new` so the write path does not
    // register it in the global map. This mirrors the fresh-session read scenario
    // reported in issue #3898.
    let unknown_code = "XUNREG1";
    assert!(
        Currency::try_from_str(unknown_code).is_none(),
        "test precondition: '{unknown_code}' must not be pre-registered",
    );

    let base_currency = Currency::new(unknown_code, 8, 0, unknown_code, CurrencyType::Crypto);
    let quote_currency = Currency::from("USDT");

    let instrument_id = InstrumentId::from("XUNREG1USDT-PERP.BINANCE");
    let perp = CryptoPerpetual::build_checked(
        instrument_id,
        Symbol::from("XUNREG1USDT"),
        base_currency,
        quote_currency,
        quote_currency,
        false,
        4,
        0,
        Price::from("0.0001"),
        Quantity::from("1"),
        None,
        None,
        None,
        Some(Quantity::from("1")),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        UnixNanos::default(),
        UnixNanos::default(),
    )
    .unwrap();

    let (_temp_dir, catalog) = create_temp_catalog();
    catalog
        .write_instruments(vec![InstrumentAny::CryptoPerpetual(perp)])
        .unwrap();

    let ids = vec![instrument_id.to_string()];
    let read = catalog.query_instruments(Some(&ids)).unwrap();
    assert_eq!(read.len(), 1);

    let InstrumentAny::CryptoPerpetual(decoded) = &read[0] else {
        panic!("expected CryptoPerpetual");
    };

    assert_eq!(decoded.base_currency.code.as_str(), unknown_code);
    assert_eq!(decoded.base_currency.currency_type, CurrencyType::Crypto);
}

#[rstest]
fn typed_session_merges_identifiers_and_keeps_equal_timestamps_together() {
    let (_directory, mut catalog) = create_temp_catalog();
    let mut first = [10, 30, 30, 50].map(create_quote_tick).to_vec();
    first[2].bid_size = Quantity::from("111");
    first[2].ts_event = UnixNanos::from(29_u64);

    let second = [20_u64, 30, 40]
        .map(|ts| {
            QuoteTick::new(
                InstrumentId::from("GBP/USD.SIM"),
                Price::from("1.25001"),
                Price::from("1.25003"),
                Quantity::from("200"),
                Quantity::from("300"),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            )
        })
        .to_vec();

    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog.write_to_parquet(&second, None, None, None).unwrap();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick);
    let mut session = CatalogReader::query_batch_session(&mut catalog, &query, Some(2)).unwrap();
    let expected = [
        vec![first[0], second[0]],
        vec![first[1], first[2], second[1]],
        vec![second[2], first[3]],
    ];

    for rows in expected {
        let DataBatch::Quote(actual) = session.next_batch().unwrap().unwrap() else {
            panic!("expected quote batch");
        };

        assert_eq!(actual.as_ref(), rows.as_slice());
    }

    assert!(session.next_batch().unwrap().is_none());
}

#[rstest]
fn typed_session_preserves_exact_nanosecond_bounds_after_catalog_is_dropped() {
    let (_directory, mut catalog) = create_temp_catalog();
    let rows = [
        1_700_000_000_000_000_001,
        1_700_000_000_000_000_123,
        1_700_000_000_000_000_999,
    ]
    .map(create_quote_tick)
    .to_vec();
    catalog.write_to_parquet(&rows, None, None, None).unwrap();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick)
        .with_range(Some(rows[1].ts_init), Some(rows[1].ts_init));
    let mut session = CatalogReader::query_batch_session(&mut catalog, &query, Some(1)).unwrap();
    drop(catalog);

    let DataBatch::Quote(actual) = session.next_batch().unwrap().unwrap() else {
        panic!("expected quote batch");
    };

    assert_eq!(actual.as_ref(), &[rows[1]]);
    assert!(session.next_batch().unwrap().is_none());
}

#[rstest]
fn parquet_catalog_rejects_snapshot_queries() {
    let (_directory, mut catalog) = create_temp_catalog();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick).with_as_of(CatalogAsOf::Version(1));
    let error = CatalogReader::query_batch(&mut catalog, &query).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Parquet catalog does not support historical queries"
    );
}

fn snapshot_query() -> CatalogQuery {
    CatalogQuery::new(NautilusDataType::QuoteTick).with_as_of(CatalogAsOf::Version(1))
}

fn snapshot_record_query() -> CatalogRecordQuery {
    CatalogRecordQuery::new(NautilusRecordType::AccountState).with_as_of(CatalogAsOf::Version(1))
}

#[rstest]
#[case::batch_session(|catalog: &mut ParquetDataCatalog| {
    CatalogReader::query_batch_session(catalog, &snapshot_query(), None).err()
})]
#[case::identifiers(|catalog: &mut ParquetDataCatalog| {
    CatalogReader::query_identifiers(catalog, &snapshot_query()).err()
})]
#[case::display_batches(|catalog: &mut ParquetDataCatalog| {
    CatalogReader::query_display_record_batches(catalog, &snapshot_query()).err()
})]
#[case::metadata(|catalog: &mut ParquetDataCatalog| {
    CatalogReader::query_metadata(catalog, &snapshot_query()).err()
})]
#[case::record_batches(|catalog: &mut ParquetDataCatalog| {
    CatalogReader::query_record_batches(catalog, &snapshot_record_query()).err()
})]
#[case::record_display_batches(|catalog: &mut ParquetDataCatalog| {
    CatalogReader::query_record_display_batches(catalog, &snapshot_record_query()).err()
})]
fn parquet_catalog_rejects_snapshot_queries_on_every_reader(
    #[case] query: fn(&mut ParquetDataCatalog) -> Option<anyhow::Error>,
) {
    let (_directory, mut catalog) = create_temp_catalog();

    let error = query(&mut catalog).expect("snapshot query must fail");

    assert_eq!(
        error.to_string(),
        "Parquet catalog does not support historical queries"
    );
}

#[rstest]
fn typed_session_reports_decode_failure_instead_of_exhaustion() {
    let (directory, mut catalog) = create_temp_catalog();
    let quote = create_quote_tick(123);
    catalog
        .write_to_parquet(&[quote], None, None, None)
        .unwrap();
    let files = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap();
    let batch = QuoteTick::encode_batch(&HashMap::new(), &[quote]).unwrap();
    let file = fs::File::create(directory.path().join(&files[0])).unwrap();
    let mut writer = parquet::arrow::ArrowWriter::try_new(file, batch.schema(), None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick);
    let mut session = CatalogReader::query_batch_session(&mut catalog, &query, Some(1)).unwrap();

    let error = session.next_batch().unwrap_err();

    assert_eq!(error.to_string(), "Missing metadata key: `instrument_id`");
    assert!(session.next_batch().unwrap().is_none());
}

#[rstest]
fn test_decimal_price_where_clause_prunes_disjoint_files() {
    use parquet::file::{
        reader::{FileReader, SerializedFileReader},
        statistics::Statistics,
    };

    let (temp_dir, mut catalog) = create_temp_catalog();
    let instrument_id = "AUD/USD.SIM";

    let quote = |price: &str, ts: u64| {
        QuoteTick::new(
            InstrumentId::from(instrument_id),
            Price::from(price),
            Price::from(price),
            Quantity::from("1"),
            Quantity::from("1"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    catalog
        .write_to_parquet(&[quote("1", 1)], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&[quote("100", 2)], None, None, None)
        .unwrap();

    let files = catalog
        .query_files(
            &NautilusDataType::QuoteTick.into(),
            Some(vec![instrument_id.to_string()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(files.len(), 2);
    let mut bounds = Vec::new();

    for file in &files {
        let path = std::path::PathBuf::from(file);

        let path = if path.is_absolute() {
            path
        } else {
            temp_dir.path().join(path)
        };

        let reader = SerializedFileReader::new(fs::File::open(path).unwrap()).unwrap();
        let row_group = reader.metadata().row_group(0);
        let column = (0..row_group.num_columns())
            .map(|index| row_group.column(index))
            .find(|column| column.column_path().string() == "bid_price")
            .unwrap();

        let Some(Statistics::FixedLenByteArray(statistics)) = column.statistics() else {
            panic!("bid_price statistics are not decimal fixed-length values");
        };

        let min = i128::from_be_bytes(statistics.min_opt().unwrap().data().try_into().unwrap());
        let max = i128::from_be_bytes(statistics.max_opt().unwrap().data().try_into().unwrap());
        bounds.push((min, max));
    }

    bounds.sort_unstable();
    assert_eq!(
        bounds,
        vec![
            (10_000_000_000_000_000, 10_000_000_000_000_000),
            (1_000_000_000_000_000_000, 1_000_000_000_000_000_000),
        ]
    );

    let path = std::path::PathBuf::from(&files[0]);

    let path = if path.is_absolute() {
        path
    } else {
        temp_dir.path().join(path)
    };

    let directory = path.parent().unwrap().to_str().unwrap();

    let explain = get_runtime().block_on(async {
        let context = datafusion::prelude::SessionContext::new();
        context
            .register_parquet(
                "decimal_price_pruning",
                directory,
                datafusion::prelude::ParquetReadOptions::default(),
            )
            .await
            .unwrap();
        context
            .sql("EXPLAIN ANALYZE SELECT * FROM decimal_price_pruning WHERE bid_price > 50")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap()
    });

    let plan = explain
        .iter()
        .flat_map(|batch| {
            batch
                .column_by_name("plan")
                .unwrap()
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .unwrap()
                .iter()
                .flatten()
        })
        .collect::<Vec<_>>()
        .join("\n");

    let pruning = plan
        .split("row_groups_pruned_statistics=")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>();
    let total = pruning[0].parse::<usize>().unwrap();
    let matched = pruning[3].parse::<usize>().unwrap();
    assert_eq!(
        (total, matched),
        (2, 1),
        "decimal predicate did not prune exactly one disjoint row group:\n{plan}",
    );

    let data = catalog
        .query::<QuoteTick>()
        .identifiers(vec![instrument_id.to_string()])
        .where_clause("bid_price > 50")
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>))
        .unwrap()
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();

    assert_eq!(data, vec![Data::Quote(quote("100", 2))]);
}

#[rstest]
fn test_instrument_update_query_excludes_pre_start_snapshot() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let initial = crypto_perpetual_ethusdt();
    let instrument_id = initial.id;
    let mut updated = initial.clone();
    updated.ts_event = UnixNanos::from(10);
    updated.ts_init = UnixNanos::from(10);
    CatalogWriter::write_instruments(
        &mut catalog,
        &[
            InstrumentAny::CryptoPerpetual(initial),
            InstrumentAny::CryptoPerpetual(updated),
        ],
    )
    .unwrap();
    let params = Params::new([("only_last".to_string(), serde_json::Value::Bool(false))].into());

    let data: Vec<Data> = CatalogReader::query_batch(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Instrument)
            .with_identifiers(Some(vec![instrument_id.to_string()]))
            .with_range(Some(UnixNanos::from(5)), Some(UnixNanos::from(10)))
            .with_params(Some(params)),
    )
    .map(|batch| {
        batch
            .to_data_vec_for_compat()
            .into_iter()
            .map(Ok::<_, anyhow::Error>)
    })
    .unwrap()
    .collect::<anyhow::Result<_>>()
    .unwrap();

    assert_eq!(data.len(), 1);
    assert_eq!(data[0].ts_init(), UnixNanos::from(10));
}

#[rstest]
#[case::without_where_clause(None)]
#[case::with_where_clause(Some("1 = 1"))]
fn test_instrument_range_query_returns_latest_definition_before_start(
    #[case] where_clause: Option<&str>,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let mut first = crypto_perpetual_ethusdt();
    first.ts_event = UnixNanos::from(1);
    first.ts_init = UnixNanos::from(1);
    let mut second = first.clone();
    second.ts_event = UnixNanos::from(3);
    second.ts_init = UnixNanos::from(3);
    let mut after_end = first.clone();
    after_end.ts_event = UnixNanos::from(12);
    after_end.ts_init = UnixNanos::from(12);
    CatalogWriter::write_instruments(
        &mut catalog,
        &[
            InstrumentAny::CryptoPerpetual(first),
            InstrumentAny::CryptoPerpetual(second),
            InstrumentAny::CryptoPerpetual(after_end),
        ],
    )
    .unwrap();

    let instruments = CatalogReader::instruments(
        &mut catalog,
        &CatalogInstrumentQuery::new()
            .with_range(Some(UnixNanos::from(5)), Some(UnixNanos::from(10)))
            .with_where_clause(where_clause.map(str::to_string)),
    )
    .unwrap();

    let ts_inits = instruments
        .iter()
        .map(|instrument| HasTsInit::ts_init(instrument).as_u64())
        .collect::<Vec<_>>();
    assert_eq!(ts_inits, vec![3]);
}

#[rstest]
fn test_catalog_query_multiple_instruments_table_naming() {
    // Test that querying multiple instruments with different identifiers works correctly
    // This verifies the table naming fix for identifier-dependent table names

    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    // Create quote ticks for multiple instruments with different identifier patterns
    let eurusd_quotes = create_quotes_for_instrument("EUR/USD.SIM", 1000, 3);
    let btcusd_quotes = create_quotes_for_instrument("BTC-USD.COINBASE", 2000, 3);
    let ethusdt_quotes = create_quotes_for_instrument("ETH/USDT.BINANCE", 3000, 3);

    // Write data for all instruments
    catalog
        .write_to_parquet(&eurusd_quotes, None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&btcusd_quotes, None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&ethusdt_quotes, None, None, None)
        .unwrap();

    // Query all instruments simultaneously
    let instrument_ids = vec![
        "EUR/USD.SIM".to_string(),
        "BTC-USD.COINBASE".to_string(),
        "ETH/USDT.BINANCE".to_string(),
    ];

    let result = catalog
        .query::<QuoteTick>()
        .identifiers(instrument_ids)
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>));
    assert!(
        result.is_ok(),
        "Query should succeed with multiple instruments"
    );

    let query_result = result.unwrap();
    let data: Vec<Data> = query_result.collect::<anyhow::Result<_>>().unwrap();

    // Should get all 9 quotes (3 from each instrument)
    assert_eq!(data.len(), 9);

    // Verify we have data from all three instruments
    let mut instrument_counts = HashMap::new();

    for item in &data {
        if let Data::Quote(quote) = item {
            *instrument_counts
                .entry(quote.instrument_id.to_string())
                .or_insert(0) += 1;
        }
    }

    assert_eq!(instrument_counts.len(), 3);
    assert_eq!(instrument_counts.get("EUR/USD.SIM"), Some(&3));
    assert_eq!(instrument_counts.get("BTC-USD.COINBASE"), Some(&3));
    assert_eq!(instrument_counts.get("ETH/USDT.BINANCE"), Some(&3));

    // Verify data is properly ordered by timestamp
    assert!(is_monotonically_increasing_by_init(&data));
}

#[rstest]
fn test_query_directory_based_registration() {
    // Test that directory-based registration (optimize_file_loading=true) reads all files in directory
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    // Create multiple batches of quotes for the same instrument with disjoint timestamp ranges
    // Each batch needs non-overlapping timestamps to create separate files
    let instrument_id = "EUR/USD.SIM";
    let batch1 = create_quotes_for_instrument(instrument_id, 1000, 3);
    let batch2 = create_quotes_for_instrument(instrument_id, 10000, 3); // Large gap to ensure disjoint
    let batch3 = create_quotes_for_instrument(instrument_id, 20000, 3); // Large gap to ensure disjoint

    // Write each batch separately to create multiple files
    catalog.write_to_parquet(&batch1, None, None, None).unwrap();
    catalog.write_to_parquet(&batch2, None, None, None).unwrap();
    catalog.write_to_parquet(&batch3, None, None, None).unwrap();

    // Query with directory-based registration (default)
    let result = catalog
        .query::<QuoteTick>()
        .identifiers(vec![instrument_id.to_string()])
        .optimize_file_loading(true)
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>));

    assert!(
        result.is_ok(),
        "Query should succeed with directory-based registration"
    );

    let query_result = result.unwrap();
    let data: Vec<Data> = query_result.collect::<anyhow::Result<_>>().unwrap();

    // Should get all 9 quotes from all 3 files in the directory
    assert_eq!(data.len(), 9, "Should read all files in directory");

    // Verify data is properly ordered
    assert!(is_monotonically_increasing_by_init(&data));
}

#[rstest]
fn test_query_directory_based_registration_preserves_equal_timestamp_order() {
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    catalog
        .write_to_parquet(
            &create_quotes_for_instrument("ETH/USDT.BINANCE", 1000, 1),
            None,
            None,
            None,
        )
        .unwrap();
    catalog
        .write_to_parquet(
            &create_quotes_for_instrument("AUD/USD.SIM", 1000, 1),
            None,
            None,
            None,
        )
        .unwrap();

    let result = catalog
        .query::<QuoteTick>()
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>))
        .unwrap();

    let instrument_ids: Vec<String> = result
        .map(|data| match data.unwrap() {
            Data::Quote(quote) => quote.instrument_id.to_string(),
            _ => panic!("Invalid test"),
        })
        .collect();

    assert_eq!(instrument_ids, vec!["AUD/USD.SIM", "ETH/USDT.BINANCE"]);
}

#[rstest]
fn test_query_file_based_registration() {
    // Test that file-based registration (optimize_file_loading=false) only reads specified files
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    // Create multiple batches of quotes for the same instrument with disjoint timestamp ranges
    let instrument_id = "GBP/USD.SIM";
    let batch1 = create_quotes_for_instrument(instrument_id, 1000, 3);
    let batch2 = create_quotes_for_instrument(instrument_id, 10000, 3); // Large gap to ensure disjoint
    let batch3 = create_quotes_for_instrument(instrument_id, 20000, 3); // Large gap to ensure disjoint

    // Write each batch separately to create multiple files
    catalog.write_to_parquet(&batch1, None, None, None).unwrap();
    catalog.write_to_parquet(&batch2, None, None, None).unwrap();
    catalog.write_to_parquet(&batch3, None, None, None).unwrap();

    // Get all files for this instrument
    let all_files = catalog
        .query_files(
            &NautilusDataType::QuoteTick.into(),
            Some(vec![instrument_id.to_string()]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(all_files.len(), 3, "Should have 3 files");

    // Query with file-based registration, specifying only the first file
    let selected_files = vec![all_files[0].clone()];
    let result = catalog
        .query::<QuoteTick>()
        .identifiers(vec![instrument_id.to_string()])
        .files(selected_files)
        .optimize_file_loading(false)
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>));

    assert!(
        result.is_ok(),
        "Query should succeed with file-based registration"
    );

    let query_result = result.unwrap();
    let data: Vec<Data> = query_result.collect::<anyhow::Result<_>>().unwrap();

    // Should only get 3 quotes from the first file
    assert_eq!(data.len(), 3, "Should only read the specified file");
    assert!(is_monotonically_increasing_by_init(&data));
}

#[rstest]
fn test_query_directory_based_vs_file_based() {
    // Test that directory-based and file-based registration produce same results when all files are specified
    let temp_dir = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    // Create multiple batches of quotes with disjoint timestamp ranges
    let instrument_id = "AUD/USD.SIM";
    let batch1 = create_quotes_for_instrument(instrument_id, 1000, 2);
    let batch2 = create_quotes_for_instrument(instrument_id, 10000, 2); // Large gap to ensure disjoint

    catalog.write_to_parquet(&batch1, None, None, None).unwrap();
    catalog.write_to_parquet(&batch2, None, None, None).unwrap();

    // Get all files
    let all_files = catalog
        .query_files(
            &NautilusDataType::QuoteTick.into(),
            Some(vec![instrument_id.to_string()]),
            None,
            None,
        )
        .unwrap();

    // Query with directory-based registration
    let result_dir = catalog
        .query::<QuoteTick>()
        .identifiers(vec![instrument_id.to_string()])
        .optimize_file_loading(true)
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>));
    let data_dir: Vec<Data> = result_dir.unwrap().collect::<anyhow::Result<_>>().unwrap();

    // Query with file-based registration (all files)
    let result_file = catalog
        .query::<QuoteTick>()
        .identifiers(vec![instrument_id.to_string()])
        .files(all_files)
        .optimize_file_loading(false)
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>));
    let data_file: Vec<Data> = result_file.unwrap().collect::<anyhow::Result<_>>().unwrap();

    // Both should return the same data
    assert_eq!(data_dir.len(), data_file.len());
    assert_eq!(data_dir.len(), 4); // 2 + 2 quotes
    assert!(is_monotonically_increasing_by_init(&data_dir));
    assert!(is_monotonically_increasing_by_init(&data_file));
}

#[rstest]
#[case::directory_registration(true)]
#[case::file_registration(false)]
fn test_query_directory_with_files_at_different_precisions(#[case] optimize_file_loading: bool) {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let mixed = write_quotes_at_two_precisions(&catalog);
    let uniform = create_quotes_for_instrument("ETH/USDT.BINANCE", 1_001, 2);
    catalog
        .write_to_parquet(&uniform, None, None, None)
        .unwrap();

    let quotes = catalog
        .query::<QuoteTick>()
        .optimize_file_loading(optimize_file_loading)
        .execute()
        .unwrap();

    assert_eq!(
        quotes,
        vec![
            mixed[0], uniform[0], mixed[1], uniform[1], mixed[2], mixed[3]
        ]
    );
    assert_eq!(
        quote_precisions(&quotes),
        vec![(2, 2), (4, 4), (2, 2), (4, 4), (3, 3), (3, 3)]
    );
}

#[rstest]
fn test_query_directory_with_files_at_different_precisions_reads_only_listed_files() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let expected = write_quotes_at_two_precisions(&catalog);
    let files = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap();

    let quotes = catalog
        .query::<QuoteTick>()
        .files(vec![files[0].clone()])
        .execute()
        .unwrap();

    assert_eq!(quotes, expected[..2]);
    assert_eq!(quote_precisions(&quotes), vec![(2, 2), (2, 2)]);
}

#[rstest]
fn test_query_directory_registration_reads_unlisted_files() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let first = create_quotes_for_instrument("EUR/USD.SIM", 1_000, 2);
    let second = create_quotes_for_instrument("EUR/USD.SIM", 10_000, 2);
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog.write_to_parquet(&second, None, None, None).unwrap();
    let files = catalog
        .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
        .unwrap();

    let quotes = catalog
        .query::<QuoteTick>()
        .files(vec![files[0].clone()])
        .execute()
        .unwrap();

    assert_eq!(quotes, [first, second].concat());
}

#[rstest]
fn test_query_rejects_listed_file_without_directory() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let error = catalog
        .query::<QuoteTick>()
        .files(vec![String::new()])
        .optimize_file_loading(false)
        .execute()
        .unwrap_err();

    assert_eq!(error.to_string(), "Cannot extract directory from ''");
}

#[rstest]
fn test_query_batch_session_directory_with_files_at_different_precisions() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let mixed = write_quotes_at_two_precisions(&catalog);
    let uniform = create_quotes_for_instrument("ETH/USDT.BINANCE", 1_001, 2);
    catalog
        .write_to_parquet(&uniform, None, None, None)
        .unwrap();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick);
    let mut session = CatalogReader::query_batch_session(&mut catalog, &query, None).unwrap();
    let mut quotes = Vec::new();

    while let Some(batch) = session.next_batch().unwrap() {
        let DataBatch::Quote(rows) = batch else {
            panic!("expected quote batch");
        };
        quotes.extend_from_slice(rows.as_ref());
    }

    assert_eq!(
        quotes,
        vec![
            mixed[0], uniform[0], mixed[1], uniform[1], mixed[2], mixed[3]
        ]
    );
    assert_eq!(
        quote_precisions(&quotes),
        vec![(2, 2), (4, 4), (2, 2), (4, 4), (3, 3), (3, 3)]
    );
}

#[rstest]
fn test_query_record_batches_directory_with_files_at_different_precisions() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    write_quotes_at_two_precisions(&catalog);

    let batches = catalog
        .query_record_batches(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    let precisions_and_rows: Vec<_> = batches
        .iter()
        .map(|batch| {
            let precision = batch.schema().metadata()[KEY_PRICE_PRECISION].clone();
            (precision, batch.num_rows())
        })
        .collect();
    assert_eq!(
        precisions_and_rows,
        vec![("2".to_string(), 2), ("3".to_string(), 2)]
    );
}

#[rstest]
fn test_query_display_directory_with_files_at_different_precisions() {
    use arrow::array::Float64Array;

    let (_temp_dir, mut catalog) = create_temp_catalog();
    write_quotes_at_two_precisions(&catalog);

    let batches = catalog
        .query_display_record_batches(&NautilusDataType::QuoteTick, None, None, None, None, true)
        .unwrap();
    let mut bid_prices = Vec::new();

    for batch in batches {
        let prices = batch
            .column_by_name("bid_price")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        bid_prices.extend(prices.values().iter().copied());
    }

    assert_eq!(bid_prices, vec![1.10, 1.12, 1.101, 1.103]);
}

#[rstest]
fn test_query_identifiers_directory_with_files_at_different_precisions() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    write_quotes_at_two_precisions(&catalog);

    let identifiers = catalog
        .query_identifiers(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            Some("bid_price > 1.102"),
            true,
        )
        .unwrap();

    assert_eq!(identifiers, vec!["AUDUSD.SIM"]);
}

// Writes quotes for one instrument at price precision 2 and then 3, as two files in one directory
fn write_quotes_at_two_precisions(catalog: &ParquetDataCatalog) -> Vec<QuoteTick> {
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    let quote = |bid: &str, ask: &str, bid_size: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from(bid_size),
            Quantity::from("200"),
            UnixNanos::from(ts),
            UnixNanos::from(ts + 1),
        )
    };
    let quotes_2dp = vec![
        quote("1.10", "1.11", "100", 1_000),
        quote("1.12", "1.13", "101", 2_000),
    ];
    let quotes_3dp = vec![
        quote("1.101", "1.102", "102", 10_000),
        quote("1.103", "1.104", "103", 11_000),
    ];
    catalog
        .write_to_parquet(&quotes_2dp, None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&quotes_3dp, None, None, None)
        .unwrap();

    [quotes_2dp, quotes_3dp].concat()
}

fn quote_precisions(quotes: &[QuoteTick]) -> Vec<(u8, u8)> {
    quotes
        .iter()
        .map(|quote| (quote.bid_price.precision, quote.ask_price.precision))
        .collect()
}

#[rstest]
fn custom_catalog_rows_match_timestamp_aligned_batches(#[values(1, 2, 5)] chunk_size: usize) {
    ensure_test_custom_data_registered();
    let (_directory, mut catalog) = create_temp_catalog();
    let id = InstrumentId::from("CUSTOM.REPLAY");
    let ts = 1_700_000_000_000_000_123_u64;
    let data_type = DataType::new("RustTestCustomData", None, Some(id.to_string()));

    let rows = (0..4)
        .map(|index| {
            CustomData::new(
                Arc::new(RustTestCustomData::new(
                    id,
                    1.25 + index as f64,
                    index % 2 == 0,
                    (ts - 20 - index).into(),
                    (ts + index / 2).into(),
                )),
                data_type.clone(),
            )
        })
        .collect::<Vec<_>>();

    catalog
        .write_custom_data_batch(rows.clone(), None, None, Some(false))
        .unwrap();

    let query = CatalogQuery::new(NautilusDataType::Custom {
        type_name: "RustTestCustomData".to_string(),
    })
    .with_identifiers(Some(vec![id.to_string()]));

    let loaded = CatalogReader::query_batch(&mut catalog, &query)
        .unwrap()
        .to_data_vec_for_compat();
    let mut session =
        CatalogReader::query_batch_session(&mut catalog, &query, Some(chunk_size)).unwrap();
    let mut batched = Vec::new();
    while let Some(batch) = session.next_batch().unwrap() {
        batched.extend(batch.to_data_vec_for_compat());
    }

    let expected = rows
        .into_iter()
        .map(|row| serde_json::to_value(Data::Custom(row)).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        loaded
            .iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        batched
            .iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect::<Vec<_>>(),
        expected
    );
}

#[rstest]
fn test_data_catalog_query_custom_data_applies_where_clause() {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    let instrument_id = InstrumentId::from("RUST.WHERE");
    let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

    let original_data = [
        RustTestCustomData {
            instrument_id,
            value: 1.0,
            flag: false,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        },
        RustTestCustomData {
            instrument_id,
            value: 2.0,
            flag: true,
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(2),
        },
    ];

    let custom_data: Vec<CustomData> = original_data
        .iter()
        .cloned()
        .map(|item| CustomData::new(Arc::new(item), data_type.clone()))
        .collect();

    catalog
        .write_custom_data_batch(custom_data, None, None, Some(false))
        .unwrap();

    let loaded: Vec<Data> = CatalogReader::query_batch(
        &mut catalog,
        &CatalogQuery::new(NautilusDataType::Custom {
            type_name: "RustTestCustomData".to_string(),
        })
        .with_identifiers(Some(vec![instrument_id.to_string()]))
        .with_where_clause(Some("value = 2.0".to_string())),
    )
    .map(|batch| {
        batch
            .to_data_vec_for_compat()
            .into_iter()
            .map(Ok::<_, anyhow::Error>)
    })
    .unwrap()
    .collect::<anyhow::Result<_>>()
    .unwrap();

    assert_eq!(loaded.len(), 1);

    let Data::Custom(custom) = &loaded[0] else {
        panic!("Expected custom data, was {:?}", loaded[0]);
    };

    let actual = custom
        .data
        .as_any()
        .downcast_ref::<RustTestCustomData>()
        .expect("Expected RustTestCustomData");
    assert_eq!(actual, &original_data[1]);
}

#[rstest]
#[cfg(feature = "cloud")]
fn test_query_directory_based_registration_with_cloud_uri() {
    // Test that directory-based registration works with cloud storage URIs
    // This test verifies that the directory path handling works correctly for remote URIs
    // Note: This creates a catalog with a cloud URI but doesn't actually connect to cloud storage
    // It verifies that the URI reconstruction and directory path handling works correctly

    // Create a catalog with an S3 URI (won't actually connect, but tests the logic)
    let s3_catalog_result = ParquetDataCatalog::builder()
        .uri("s3://test-bucket/catalog")
        .build();

    // The catalog creation might fail if cloud features aren't properly configured,
    // but we can at least verify the URI detection works
    if let Ok(catalog) = s3_catalog_result {
        // Verify it's detected as a remote URI
        assert!(
            catalog.is_remote_uri(),
            "S3 URI should be detected as remote"
        );

        // Test that directory path reconstruction works for cloud URIs
        let test_directory = "data/quotes/EURUSD";
        let reconstructed = catalog.reconstruct_full_uri(test_directory);

        // For S3, the reconstructed URI should be: s3://test-bucket/data/quotes/EURUSD
        assert!(
            reconstructed.starts_with("s3://"),
            "Reconstructed URI should start with s3://"
        );
        assert!(
            reconstructed.contains("test-bucket"),
            "Reconstructed URI should contain bucket name"
        );
        assert!(
            reconstructed.contains("data/quotes/EURUSD"),
            "Reconstructed URI should contain the directory path"
        );
    }

    // Also test with a local path to ensure directory-based registration works there too
    let temp_dir = TempDir::new().unwrap();
    let mut local_catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    // Create multiple batches of quotes with disjoint timestamp ranges
    let instrument_id = "USD/JPY.SIM";
    let batch1 = create_quotes_for_instrument(instrument_id, 1000, 2);
    let batch2 = create_quotes_for_instrument(instrument_id, 10000, 2); // Large gap to ensure disjoint

    // Write each batch separately to create multiple files
    local_catalog
        .write_to_parquet(&batch1, None, None, None)
        .unwrap();
    local_catalog
        .write_to_parquet(&batch2, None, None, None)
        .unwrap();

    // Verify that directory-based registration works with local paths
    let result = local_catalog
        .query::<QuoteTick>()
        .identifiers(vec![instrument_id.to_string()])
        .optimize_file_loading(true)
        .execute()
        .map(|rows| rows.into_iter().map(Data::from).map(Ok::<_, anyhow::Error>));

    assert!(
        result.is_ok(),
        "Query should succeed with directory-based registration on local path"
    );

    let query_result = result.unwrap();
    let data: Vec<Data> = query_result.collect::<anyhow::Result<_>>().unwrap();

    // Should get all 4 quotes from both files in the directory
    assert_eq!(data.len(), 4, "Should read all files in directory");
    assert!(is_monotonically_increasing_by_init(&data));
}

#[rstest]
#[case::enum_writer(true)]
#[case::batch_writer(false)]
fn test_delta_batches_share_catalog_write_dispatch(#[case] enum_writer: bool) {
    let (_temp, mut catalog) = create_temp_catalog();
    let ids = [
        InstrumentId::from("ETH/USDT.BINANCE"),
        InstrumentId::from("BTC/USDT.BINANCE"),
    ];
    let mut expected = Vec::new();
    let mut batches = Vec::new();

    for (instrument_index, instrument_id) in ids.into_iter().enumerate() {
        let mut rows = Vec::new();

        for batch_index in 0..2 {
            let deltas = (0..2)
                .map(|row_index| {
                    let index = (instrument_index * 4 + batch_index * 2 + row_index) as u64;
                    let mut delta = create_order_book_delta(1000 + index);
                    delta.instrument_id = instrument_id;
                    delta.order.order_id = 101 + index;
                    delta.sequence = 201 + index;
                    delta.flags = RecordFlag::F_MBP as u8;
                    if row_index == 1 {
                        delta.flags |= RecordFlag::F_LAST as u8;
                    }

                    delta
                })
                .collect::<Vec<_>>();

            rows.extend_from_slice(&deltas);
            batches.push(OrderBookDeltas::new(instrument_id, deltas));
        }

        expected.push(rows);
    }

    if enum_writer {
        let data = batches
            .into_iter()
            .map(|batch| Data::BookDeltas(Box::new(batch)))
            .collect::<Vec<_>>();
        catalog.write_data_enum(&data, None, None, None).unwrap();
    } else {
        catalog
            .write_data_batch(&DataBatch::BookDeltas(batches.into()), None, None, None)
            .unwrap();
    }

    for (instrument_id, expected) in ids.into_iter().zip(expected) {
        let actual = catalog
            .query::<OrderBookDelta>()
            .identifiers(vec![instrument_id.to_string()])
            .execute()
            .unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
}

#[rstest]
#[case::data_prefix("data/catalog")]
#[case::bucket_root("")]
#[case::catalog_prefix("catalog")]
fn test_filtered_remote_instrument_query_retains_object_store(#[case] prefix: &str) {
    let (temporary, mut catalog) = create_temp_catalog();
    catalog.base_path = prefix.to_string();
    catalog.original_uri = format!("s3://test-bucket/{prefix}");
    catalog.object_store = Arc::new(LocalFileSystem::new_with_prefix(temporary.path()).unwrap());
    let expected = InstrumentAny::CurrencyPair(audusd_sim());
    let other = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    catalog
        .write_instruments(vec![other, expected.clone()])
        .unwrap();

    for _ in 0..2 {
        let actual = catalog
            .query_instruments_filtered_with_where(None, None, None, Some("quote_currency = 'USD'"))
            .unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(vec![expected.clone()]).unwrap()
        );
    }
}

#[rstest]
#[case::directories(true)]
#[case::files(false)]
fn test_display_queries_keep_colliding_sql_identifiers(#[case] optimize: bool) {
    use arrow::array::{Float64Array, StringArray};

    let (_temp, mut catalog) = create_temp_catalog();
    let mut first = create_quotes_for_instrument("FOO-BAR.SIM", 100, 1);
    let mut second = create_quotes_for_instrument("FOO_BAR.SIM", 100, 1);
    first[0].bid_price = Price::from("1.0003");
    second[0].bid_price = Price::from("1.0004");
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog.write_to_parquet(&second, None, None, None).unwrap();

    let batches = catalog
        .query_display_record_batches(
            &NautilusDataType::QuoteTick,
            None,
            None,
            None,
            None,
            optimize,
        )
        .unwrap();
    let mut actual = Vec::new();

    for batch in batches {
        let ids = batch
            .column_by_name("instrument_id")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let prices = batch
            .column_by_name("bid_price")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();

        for row in 0..batch.num_rows() {
            actual.push((ids.value(row).to_string(), prices.value(row)));
        }
    }

    actual.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(
        actual,
        vec![
            ("FOO-BAR.SIM".to_string(), 1.0003),
            ("FOO_BAR.SIM".to_string(), 1.0004)
        ]
    );
}

#[rstest]
#[case(true)]
#[case(false)]
fn test_record_queries_keep_colliding_sql_identifiers(#[case] optimize: bool) {
    use arrow::array::Decimal128Array;
    let (_temp, mut catalog) = create_temp_catalog();
    let mut first = create_quotes_for_instrument("FOO-BAR.SIM", 100, 1);
    let mut second = create_quotes_for_instrument("FOO_BAR.SIM", 100, 1);
    first[0].bid_price = Price::from("1.0003");
    second[0].bid_price = Price::from("1.0004");
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog.write_to_parquet(&second, None, None, None).unwrap();
    let batches = catalog
        .query_record_batches(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            None,
            optimize,
        )
        .unwrap();
    let mut prices = Vec::new();

    for batch in batches {
        let array = batch
            .column_by_name("bid_price")
            .unwrap()
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        prices.extend(array.values().iter().copied());
    }

    prices.sort_unstable();
    assert_eq!(prices, vec![10_003_000_000_000_000, 10_004_000_000_000_000]);
    let identifiers = catalog
        .query_identifiers(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            Some("bid_price > 1.00035"),
            optimize,
        )
        .unwrap();
    assert_eq!(identifiers, vec!["FOO_BAR.SIM"]);
    let metadata = catalog
        .query_metadata(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            Some("bid_price > 1.00035"),
        )
        .unwrap();
    assert_eq!(metadata.len(), 1);
    assert_eq!(
        metadata[0].metadata["instrument_id"],
        serde_json::json!("FOO_BAR.SIM")
    );
}

#[rstest]
fn test_find_leaf_data_directories_keeps_prefix_related_siblings() {
    let (_temp_dir, mut catalog) = create_temp_catalog();

    for instrument_id in ["BTCUSD.SIM", "BTCUSD.SIM2"] {
        let quotes = create_quotes_for_instrument(instrument_id, 1_000, 1);
        catalog.write_to_parquet(&quotes, None, None, None).unwrap();
    }

    let leaves = catalog.find_leaf_data_directories().unwrap();
    catalog.delete_catalog_range(None, None).unwrap();
    let remaining = catalog.query::<QuoteTick>().execute().unwrap();

    assert_eq!(
        leaves,
        vec!["data/quotes/BTCUSD.SIM", "data/quotes/BTCUSD.SIM2"]
    );
    assert_eq!(remaining, Vec::<QuoteTick>::new());
}

#[rstest]
#[case::identifier_prefix_of_another(&["RUST.A", "RUST.AB"], "RUST.A")]
#[case::identifier_with_slash(&["EUR/USD.SIM"], "EUR/USD.SIM")]
fn test_query_custom_data_dynamic_matches_identifier_directories_exactly(
    #[case] written: &[&str],
    #[case] queried: &str,
) {
    use nautilus_model::data::{CustomData, DataType};

    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog();

    for (index, identifier) in written.iter().enumerate() {
        let ts = UnixNanos::from(index as u64 + 1);

        let item = RustTestCustomData {
            instrument_id: InstrumentId::from(*identifier),
            value: 1.0,
            flag: true,
            ts_event: ts,
            ts_init: ts,
        };

        let data_type = DataType::new("RustTestCustomData", None, Some((*identifier).to_string()));
        catalog
            .write_custom_data_batch(
                vec![CustomData::new(Arc::new(item), data_type)],
                None,
                None,
                Some(false),
            )
            .unwrap();
    }

    let loaded = catalog
        .query_custom_data_dynamic(
            "RustTestCustomData",
            Some(&[queried.to_string()]),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    let identifiers = loaded
        .iter()
        .map(|data| match data {
            Data::Custom(custom) => custom.data_type.identifier().map(str::to_string),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(identifiers, vec![Some(queried.to_string())]);
}

#[rstest]
fn test_query_bars_with_mixed_bar_type_and_instrument_id_identifiers() {
    let (_temp_dir, mut catalog) = create_temp_catalog();
    let bar = create_bar(1);
    let index_bar = create_index_bar(2);
    catalog.write_to_parquet(&[bar], None, None, None).unwrap();
    catalog
        .write_to_parquet(&[index_bar], None, None, None)
        .unwrap();
    let identifiers = vec![
        bar.bar_type.to_string(),
        index_bar.bar_type.instrument_id().to_string(),
    ];

    let bars = catalog
        .query::<Bar>()
        .identifiers(identifiers.clone())
        .execute()
        .unwrap();
    let all_files = catalog
        .get_file_list_from_data_cls(&NautilusDataType::Bar.into())
        .unwrap();
    let filtered = catalog
        .filter_files(
            &NautilusDataType::Bar.into(),
            all_files,
            Some(identifiers),
            None,
            None,
        )
        .unwrap();

    assert_eq!(bars, vec![bar, index_bar]);
    assert_eq!(filtered.len(), 2);
}

#[rstest]
#[case::instrument_id("AUD/USD.SIM", 1)]
#[case::bar_type("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL", 1)]
#[case::partial_bar_type("AUD/USD.SIM-1-MINUTE", 0)]
fn test_filter_files_matches_query_files_for_bar_identifiers(
    #[case] identifier: &str,
    #[case] expected: usize,
) {
    let (_temp_dir, catalog) = create_temp_catalog();
    catalog
        .write_to_parquet(&[create_bar(1)], None, None, None)
        .unwrap();
    let identifiers = vec![identifier.to_string()];
    let all_files = catalog
        .get_file_list_from_data_cls(&NautilusDataType::Bar.into())
        .unwrap();

    let filtered = catalog
        .filter_files(
            &NautilusDataType::Bar.into(),
            all_files,
            Some(identifiers.clone()),
            None,
            None,
        )
        .unwrap();
    let queried = catalog
        .query_files(&NautilusDataType::Bar.into(), Some(identifiers), None, None)
        .unwrap();

    assert_eq!(filtered.len(), expected);
    assert_eq!(queried.len(), expected);
}

const NON_ASCII_IDENTIFIER: &str = "CAFÉ.SIM";

// In-memory stands in for S3, where deleting a missing key succeeds silently
fn create_temp_catalog_on_store(remote: bool) -> (TempDir, ParquetDataCatalog) {
    let (temp_dir, mut catalog) = create_temp_catalog();

    if remote {
        catalog.base_path = "catalog".to_string();
        catalog.original_uri = "s3://test-bucket/catalog".to_string();
        catalog.object_store = Arc::new(InMemory::new());
    }

    (temp_dir, catalog)
}

fn non_ascii_quote_keys(catalog: &ParquetDataCatalog) -> Vec<String> {
    let directory = catalog
        .make_path("quotes", Some(NON_ASCII_IDENTIFIER))
        .unwrap();
    let mut keys = catalog.list_parquet_files(&directory).unwrap();
    keys.sort();
    keys
}

fn non_ascii_quote_key(catalog: &ParquetDataCatalog, start: u64, end: u64) -> String {
    let directory = catalog
        .make_path("quotes", Some(NON_ASCII_IDENTIFIER))
        .unwrap();
    let filename = timestamps_to_filename(UnixNanos::from(start), UnixNanos::from(end));
    ObjectPath::from(format!("{directory}/{filename}")).to_string()
}

#[rstest]
fn test_consolidation_of_non_ascii_identifier_replaces_source_files(
    #[values(false, true)] remote: bool,
    #[values("data", "data_by_period", "catalog", "catalog_by_period")] operation: &str,
) {
    let (_temp_dir, mut catalog) = create_temp_catalog_on_store(remote);
    let first = create_quotes_for_instrument(NON_ASCII_IDENTIFIER, 1_000, 2);
    let second = create_quotes_for_instrument(NON_ASCII_IDENTIFIER, 5_000, 2);
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog.write_to_parquet(&second, None, None, None).unwrap();
    let data_type = CatalogDataType::from(NautilusDataType::QuoteTick);

    match operation {
        "data" => catalog.consolidate_data(
            &data_type,
            Some(NON_ASCII_IDENTIFIER),
            None,
            None,
            Some(false),
            None,
        ),
        "data_by_period" => catalog.consolidate_data_by_period(
            &data_type,
            Some(NON_ASCII_IDENTIFIER),
            Some(1_000_000),
            None,
            None,
            Some(false),
        ),
        "catalog" => catalog.consolidate_catalog(None, None, Some(false), None),
        "catalog_by_period" => {
            catalog.consolidate_catalog_by_period(Some(1_000_000), None, None, Some(false))
        }
        _ => unreachable!("unknown consolidation {operation}"),
    }
    .unwrap();

    let quotes: Vec<QuoteTick> = catalog.query().execute().unwrap();

    assert_eq!(
        non_ascii_quote_keys(&catalog),
        vec![non_ascii_quote_key(&catalog, 1_000, 6_000)]
    );
    assert_eq!(quotes, [first, second].concat());
}

#[rstest]
fn test_consolidate_data_by_period_keeps_non_ascii_custom_data(
    #[values(false, true)] remote: bool,
) {
    ensure_test_custom_data_registered();
    let (_temp_dir, mut catalog) = create_temp_catalog_on_store(remote);
    let instrument_id = InstrumentId::from(NON_ASCII_IDENTIFIER);

    for ts_inits in [[1, 2, 3, 4, 5], [6, 7, 8, 9, 10]] {
        catalog
            .write_custom_data_batch(
                rust_test_custom_data_range(instrument_id, &ts_inits),
                None,
                None,
                Some(false),
            )
            .unwrap();
    }

    catalog
        .consolidate_data_by_period(
            &CatalogDataType::Data(NautilusDataType::Custom {
                type_name: "RustTestCustomData".to_string(),
            }),
            Some(NON_ASCII_IDENTIFIER),
            Some(1_000_000_000),
            None,
            None,
            Some(false),
        )
        .unwrap();

    let directory = catalog
        .make_path_custom_data("RustTestCustomData", Some(NON_ASCII_IDENTIFIER))
        .unwrap();

    assert_eq!(catalog.list_parquet_files(&directory).unwrap().len(), 1);
    assert_eq!(
        rust_test_custom_data_ts_inits(&mut catalog, instrument_id),
        (1..=10).collect::<Vec<_>>(),
    );
}

#[rstest]
fn test_delete_catalog_range_of_non_ascii_identifier(#[values(false, true)] remote: bool) {
    let (_temp_dir, mut catalog) = create_temp_catalog_on_store(remote);
    let first = create_quotes_for_instrument(NON_ASCII_IDENTIFIER, 1_000, 2);
    let second = create_quotes_for_instrument(NON_ASCII_IDENTIFIER, 5_000, 2);
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog.write_to_parquet(&second, None, None, None).unwrap();

    catalog
        .delete_catalog_range(Some(UnixNanos::from(4_000)), None)
        .unwrap();

    let quotes: Vec<QuoteTick> = catalog.query().execute().unwrap();

    assert_eq!(
        non_ascii_quote_keys(&catalog),
        vec![non_ascii_quote_key(&catalog, 1_000, 2_000)]
    );
    assert_eq!(quotes, first);
}

#[rstest]
fn test_reset_file_names_of_non_ascii_identifier(
    #[values(false, true)] remote: bool,
    #[values(false, true)] whole_catalog: bool,
) {
    let (_temp_dir, catalog) = create_temp_catalog_on_store(remote);
    let quotes = create_quotes_for_instrument(NON_ASCII_IDENTIFIER, 1_000, 2);
    catalog
        .write_to_parquet(
            &quotes,
            Some(UnixNanos::from(500)),
            Some(UnixNanos::from(3_000)),
            None,
        )
        .unwrap();

    if whole_catalog {
        catalog.reset_all_file_names()
    } else {
        catalog.reset_data_file_names(
            &NautilusDataType::QuoteTick.into(),
            Some(NON_ASCII_IDENTIFIER),
        )
    }
    .unwrap();

    assert_eq!(
        non_ascii_quote_keys(&catalog),
        vec![non_ascii_quote_key(&catalog, 1_000, 2_000)]
    );
}

#[rstest]
fn test_get_intervals_of_non_ascii_identifier(#[values(false, true)] remote: bool) {
    let (_temp_dir, catalog) = create_temp_catalog_on_store(remote);
    let quotes = create_quotes_for_instrument(NON_ASCII_IDENTIFIER, 1_000, 2);
    catalog.write_to_parquet(&quotes, None, None, None).unwrap();

    let intervals = catalog
        .get_intervals(
            &NautilusDataType::QuoteTick.into(),
            Some(NON_ASCII_IDENTIFIER),
        )
        .unwrap();

    assert_eq!(intervals, vec![(1_000, 2_000)]);
}

// A bare instrument id reaches bar files only through the bar-type directory names
#[rstest]
fn test_get_intervals_of_non_ascii_bar_instrument_id(#[values(false, true)] remote: bool) {
    let (_temp_dir, catalog) = create_temp_catalog_on_store(remote);

    let bar_type = BarType::new(
        InstrumentId::from(NON_ASCII_IDENTIFIER),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::External,
    );

    let bar = Bar::new(
        bar_type,
        Price::new(1.00001, 5),
        Price::new(1.10000, 5),
        Price::new(1.00000, 5),
        Price::new(1.00000, 5),
        Quantity::new(100_000.0, 0),
        UnixNanos::from(1_000),
        UnixNanos::from(2_000),
    );
    catalog.write_to_parquet(&[bar], None, None, None).unwrap();

    let intervals = catalog
        .get_intervals(&NautilusDataType::Bar.into(), Some(NON_ASCII_IDENTIFIER))
        .unwrap();

    assert_eq!(intervals, vec![(2_000, 2_000)]);
}

#[rstest]
fn test_list_backtest_runs_decodes_encoded_run_name(#[values(false, true)] remote: bool) {
    let (_temp_dir, catalog) = create_temp_catalog_on_store(remote);
    let key = ObjectPath::from(make_object_store_path(
        &catalog.base_path,
        ["backtest", "run-é", "run.json"],
    ));
    get_runtime()
        .block_on(catalog.object_store.put(&key, b"{}".to_vec().into()))
        .unwrap();

    assert_eq!(
        catalog.list_backtest_runs().unwrap(),
        vec!["run-é".to_string()]
    );
}

// Identifier ranges overlap, so the disjointness check must be per directory
#[rstest]
fn test_reset_data_file_names_without_identifier_renames_nothing_on_refusal(
    #[values(false, true)] remote: bool,
) {
    let (_temp_dir, catalog) = create_temp_catalog_on_store(remote);
    let valid = create_quotes_for_instrument("AUD/USD.SIM", 1_000, 2);
    catalog
        .write_to_parquet(
            &valid,
            Some(UnixNanos::from(500)),
            Some(UnixNanos::from(3_000)),
            None,
        )
        .unwrap();

    for start in [1_000, 1_500] {
        let overlapping = create_quotes_for_instrument("EUR/USD.SIM", start, 2);
        catalog
            .write_to_parquet(&overlapping, None, None, Some(true))
            .unwrap();
    }

    let quotes_directory = catalog.make_path("quotes", None).unwrap();
    let overlapping_directory =
        ObjectPath::from(catalog.make_path("quotes", Some("EUR/USD.SIM")).unwrap());
    let mut before = catalog.list_parquet_files(&quotes_directory).unwrap();
    before.sort();

    let error = catalog
        .reset_data_file_names(&NautilusDataType::QuoteTick.into(), None)
        .unwrap_err()
        .to_string();

    let mut after = catalog.list_parquet_files(&quotes_directory).unwrap();
    after.sort();

    assert!(
        error.starts_with(&format!(
            "Cannot reset file names in directory '{overlapping_directory}': content intervals \
             are not disjoint"
        )),
        "{error}",
    );
    assert_eq!(before.len(), 3);
    assert_eq!(after, before);
}

#[rstest]
fn test_reset_data_file_names_without_identifier_keeps_identifier_directories(
    #[values(false, true)] remote: bool,
    #[values(1, 2)] identifier_count: usize,
) {
    let (_temp_dir, catalog) = create_temp_catalog_on_store(remote);
    let identifiers = &["AUD/USD.SIM", "EUR/USD.SIM"][..identifier_count];
    let mut expected = Vec::new();

    for (index, identifier) in identifiers.iter().enumerate() {
        let start = 1_000 + index as u64 * 500;
        let quotes = create_quotes_for_instrument(identifier, start, 2);
        catalog
            .write_to_parquet(
                &quotes,
                Some(UnixNanos::from(500)),
                Some(UnixNanos::from(3_000)),
                None,
            )
            .unwrap();

        let identifier_directory = catalog.make_path("quotes", Some(identifier)).unwrap();
        let filename =
            timestamps_to_filename(UnixNanos::from(start), UnixNanos::from(start + 1_000));
        expected.push(ObjectPath::from(format!("{identifier_directory}/{filename}")).to_string());
    }

    catalog
        .reset_data_file_names(&NautilusDataType::QuoteTick.into(), None)
        .unwrap();

    let quotes_directory = catalog.make_path("quotes", None).unwrap();
    let mut keys = catalog.list_parquet_files(&quotes_directory).unwrap();
    keys.sort();

    assert_eq!(keys, expected);
}

#[rstest]
#[case::data(false)]
#[case::catalog(true)]
fn test_raw_consolidation_rejects_coverage_gaps(#[case] whole_catalog: bool) {
    let (directory, mut catalog) = create_temp_catalog();
    let first = [1, 2].map(create_quote_tick);
    let second = [5, 6].map(create_quote_tick);
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog.write_to_parquet(&second, None, None, None).unwrap();
    let before = snapshot_catalog_files(&directory);
    let data_type = NautilusDataType::QuoteTick.into();
    let identifier = first[0].instrument_id.to_string();

    let error = if whole_catalog {
        catalog.consolidate_catalog(None, None, Some(true), None)
    } else {
        catalog.consolidate_data(&data_type, Some(&identifier), None, None, Some(true), None)
    }
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Intervals are not contiguous before consolidating a directory"
    );
    assert_eq!(snapshot_catalog_files(&directory), before);
    assert_eq!(
        catalog
            .get_missing_intervals_for_request(1, 6, &data_type, Some(&identifier))
            .unwrap(),
        vec![(3, 4)]
    );
}

#[rstest]
fn test_raw_consolidation_orders_overlaps_and_keeps_equal_timestamp_rows() {
    let (_directory, mut catalog) = create_temp_catalog();
    let first = [1, 3].map(create_quote_tick);
    let mut second = [2, 3, 4].map(create_quote_tick);
    second[1].bid_size = Quantity::from("123");
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog
        .write_to_parquet(&second, None, None, Some(true))
        .unwrap();
    let identifier = first[0].instrument_id.to_string();
    catalog
        .consolidate_data(
            &NautilusDataType::QuoteTick.into(),
            Some(&identifier),
            None,
            None,
            Some(false),
            None,
        )
        .unwrap();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick);
    let mut session = CatalogReader::query_batch_session(&mut catalog, &query, Some(2)).unwrap();
    let mut actual = Vec::new();

    while let Some(batch) = session.next_batch().unwrap() {
        let DataBatch::Quote(rows) = batch else {
            panic!("expected quote batch");
        };

        actual.extend_from_slice(rows.as_ref());
    }

    assert_eq!(
        actual,
        vec![first[0], second[0], first[1], second[1], second[2]]
    );
}

#[rstest]
#[case::root("")]
#[case::nested("archive")]
#[case::data_segment("data/archive")]
fn test_instrument_queries_strip_remote_catalog_prefix(#[case] prefix: &str) {
    let (_directory, mut catalog) = create_temp_catalog();
    catalog.base_path = prefix.to_string();
    catalog.original_uri = format!("s3://test-bucket/{prefix}");
    catalog.object_store = Arc::new(InMemory::new());
    let expected = InstrumentAny::Equity(equity_aapl());
    catalog.write_instruments(vec![expected.clone()]).unwrap();
    let actual = catalog.query_instruments(None).unwrap();

    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(vec![expected]).unwrap()
    );
}

#[rstest]
#[case::first_source(0)]
#[case::later_source(1)]
#[case::marker_cleanup(2)]
fn test_raw_consolidation_delete_failure_keeps_rows_and_retries(
    #[case] deletes_left: usize,
    #[values(false, true)] identical_rows: bool,
    #[values(false, true)] encoded_identifier: bool,
) {
    let (directory, mut catalog) = create_temp_catalog();

    let times = if identical_rows {
        [1, 2, 2, 3]
    } else {
        [1, 2, 3, 4]
    };

    let mut rows = times.map(create_quote_tick);
    if encoded_identifier {
        for row in &mut rows {
            row.instrument_id = InstrumentId::from(NON_ASCII_IDENTIFIER);
        }
    }

    catalog
        .write_to_parquet(&rows[..2], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&rows[2..], None, None, Some(true))
        .unwrap();
    let store = catalog.object_store.clone();

    catalog.object_store = Arc::new(FailingStore {
        inner: store.clone(),
        failure: StoreFailure::DeleteAfter(Arc::new(AtomicUsize::new(deletes_left))),
    });

    let data_type = NautilusDataType::QuoteTick.into();
    let identifier = rows[0].instrument_id.to_string();
    let error = catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, Some(false), None)
        .unwrap_err();
    let actual = catalog.query::<QuoteTick>().execute().unwrap();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick);
    let mut session = CatalogReader::query_batch_session(&mut catalog, &query, Some(1)).unwrap();
    let mut streamed = Vec::new();

    while let Some(batch) = session.next_batch().unwrap() {
        let DataBatch::Quote(batch) = batch else {
            panic!("expected quote batch");
        };

        streamed.extend_from_slice(batch.as_ref());
    }

    drop(session);
    catalog.object_store = store;
    catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, None, None)
        .unwrap();
    let retried = catalog.query::<QuoteTick>().execute().unwrap();
    let files = catalog
        .list_parquet_files(&catalog.make_path("quotes", Some(&identifier)).unwrap())
        .unwrap();

    assert!(error.to_string().contains("injected delete failure"));
    assert_eq!(actual, rows);
    assert_eq!(streamed, rows);
    assert_eq!(retried, rows);
    assert_eq!(files.len(), 1);
    assert!(
        !snapshot_catalog_files(&directory)
            .iter()
            .any(|(path, _)| path.ends_with(".consolidation.json"))
    );
}

#[rstest]
#[case::before(StoreFailure::PublishBefore)]
#[case::acknowledgement(StoreFailure::PublishAfter)]
fn test_raw_consolidation_publish_failure_preserves_rows(
    #[case] failure: StoreFailure,
    #[values(false, true)] target_is_input: bool,
) {
    let (_directory, mut catalog) = create_temp_catalog();
    let rows = [1, 2, 3, 4].map(create_quote_tick);

    if target_is_input {
        catalog
            .write_to_parquet(&[rows[0], rows[3]], None, None, None)
            .unwrap();
        catalog
            .write_to_parquet(&rows[1..3], None, None, Some(true))
            .unwrap();
    } else {
        catalog
            .write_to_parquet(&rows[..2], None, None, None)
            .unwrap();
        catalog
            .write_to_parquet(&rows[2..], None, None, None)
            .unwrap();
    }

    let store = catalog.object_store.clone();

    catalog.object_store = Arc::new(FailingStore {
        inner: store.clone(),
        failure,
    });

    let data_type = NautilusDataType::QuoteTick.into();
    let identifier = rows[0].instrument_id.to_string();
    let error = catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, Some(false), None)
        .unwrap_err();
    let actual = catalog.query::<QuoteTick>().execute().unwrap();
    catalog.object_store = store;
    catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, Some(false), None)
        .unwrap();
    let retried = catalog.query::<QuoteTick>().execute().unwrap();

    assert!(error.to_string().contains("injected publish failure"));
    assert_eq!(actual, rows);
    assert_eq!(retried, rows);
}

#[rstest]
fn test_raw_consolidation_retry_when_target_is_an_input() {
    let (_directory, mut catalog) = create_temp_catalog();
    let rows = [1, 2, 3, 4].map(create_quote_tick);
    catalog
        .write_to_parquet(&[rows[0], rows[3]], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&rows[1..3], None, None, Some(true))
        .unwrap();
    let store = catalog.object_store.clone();

    catalog.object_store = Arc::new(FailingStore {
        inner: store.clone(),
        failure: StoreFailure::DeleteAfter(Arc::new(AtomicUsize::new(0))),
    });

    let data_type = NautilusDataType::QuoteTick.into();
    let identifier = rows[0].instrument_id.to_string();
    let error = catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, Some(false), None)
        .unwrap_err();
    let actual = catalog.query::<QuoteTick>().execute().unwrap();
    catalog.object_store = store;
    catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, None, None)
        .unwrap();
    let retried = catalog.query::<QuoteTick>().execute().unwrap();

    assert!(error.to_string().contains("injected delete failure"));
    assert_eq!(actual, rows);
    assert_eq!(retried, rows);
}

#[rstest]
#[case::write("write")]
#[case::delete("delete")]
#[case::rename("rename")]
fn test_raw_consolidation_pending_cleanup_precedes_mutations(
    #[case] operation: &str,
    #[values(false, true)] remote: bool,
) {
    let (_directory, mut catalog) = create_temp_catalog_on_store(remote);
    let mut rows = [1, 2, 3, 4].map(create_quote_tick);
    for row in &mut rows {
        row.instrument_id = InstrumentId::from(NON_ASCII_IDENTIFIER);
    }

    catalog
        .write_to_parquet(&rows[..2], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&rows[2..], None, None, None)
        .unwrap();
    let store = catalog.object_store.clone();

    catalog.object_store = Arc::new(FailingStore {
        inner: store.clone(),
        failure: StoreFailure::DeleteAfter(Arc::new(AtomicUsize::new(0))),
    });

    let data_type = NautilusDataType::QuoteTick.into();
    let identifier = rows[0].instrument_id.to_string();
    let error = catalog
        .consolidate_data(&data_type, None, None, None, None, None)
        .unwrap_err();
    let visible = catalog
        .query::<QuoteTick>()
        .identifiers(vec![identifier.clone()])
        .execute()
        .unwrap();
    catalog.object_store = store;
    let mut added = create_quote_tick(10);
    added.instrument_id = rows[0].instrument_id;

    let expected = match operation {
        "write" => {
            catalog
                .write_to_parquet(&[added], None, None, None)
                .unwrap();
            [rows.to_vec(), vec![added]].concat()
        }
        "delete" => {
            catalog
                .delete_data_range(&NautilusDataType::QuoteTick, Some(&identifier), None, None)
                .unwrap();
            Vec::new()
        }
        "rename" => {
            catalog
                .extend_file_name(
                    &data_type,
                    Some(&identifier),
                    UnixNanos::from(5),
                    UnixNanos::from(6),
                )
                .unwrap();
            rows.to_vec()
        }
        _ => unreachable!(),
    };

    let actual = catalog.query::<QuoteTick>().execute().unwrap();

    let objects = catalog
        .execute_async(|| async {
            Ok(catalog
                .object_store
                .list(None)
                .try_collect::<Vec<_>>()
                .await?)
        })
        .unwrap();

    assert!(error.to_string().contains("injected delete failure"));
    assert_eq!(visible, rows);
    assert_eq!(actual, expected);
    assert!(
        !objects
            .iter()
            .any(|object| object.location.filename() == Some(".consolidation.json"))
    );
}

#[rstest]
fn test_raw_consolidation_recovery_preserves_replaced_source() {
    let (_directory, mut catalog) = create_temp_catalog();
    let rows = [1, 2, 3, 4].map(create_quote_tick);
    catalog
        .write_to_parquet(&rows[..2], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&rows[2..], None, None, None)
        .unwrap();
    let store = catalog.object_store.clone();
    let identifier = rows[0].instrument_id.to_string();
    let path = catalog.make_path("quotes", Some(&identifier)).unwrap();
    let mut sources = catalog.list_parquet_files(&path).unwrap();
    sources.sort();

    catalog.object_store = Arc::new(FailingStore {
        inner: store.clone(),
        failure: StoreFailure::DeleteAfter(Arc::new(AtomicUsize::new(0))),
    });

    let data_type = NautilusDataType::QuoteTick.into();
    let error = catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, None, None)
        .unwrap_err();
    let mut replaced = [rows[0], rows[1]];
    for row in &mut replaced {
        row.bid_size = Quantity::from("987");
    }

    let batches = catalog.data_to_record_batches(&replaced).unwrap();
    catalog
        .execute_async(|| async {
            write_batches_to_object_store(
                &batches,
                store.clone(),
                &ObjectPath::parse(&sources[0]).unwrap(),
                None,
                None,
                None,
            )
            .await
        })
        .unwrap();

    let mut before = catalog.query::<QuoteTick>().execute().unwrap();
    catalog.object_store = store;
    catalog
        .consolidate_data(&data_type, Some(&identifier), None, None, Some(false), None)
        .unwrap();
    let mut after = catalog.query::<QuoteTick>().execute().unwrap();
    let mut expected = [rows.to_vec(), replaced.to_vec()].concat();
    for values in [&mut expected, &mut before, &mut after] {
        values.sort_by_key(|row| (row.ts_init, row.bid_size.as_decimal()));
    }

    assert!(error.to_string().contains("injected delete failure"));
    assert_eq!(before, expected);
    assert_eq!(after, expected);
}

#[rstest]
#[case::prefix("catalog")]
#[case::data_prefix("data/catalog")]
fn test_raw_consolidation_respects_catalog_storage_prefix(#[case] prefix: &str) {
    let (_directory, mut catalog) = create_temp_catalog();
    catalog.base_path = prefix.to_string();
    catalog.original_uri = format!("s3://test-bucket/{prefix}");
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    catalog.object_store = store.clone();
    let rows = [1, 2, 3, 4].map(create_quote_tick);
    catalog
        .write_to_parquet(&rows[..2], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&rows[2..], None, None, None)
        .unwrap();

    catalog.object_store = Arc::new(FailingStore {
        inner: store,
        failure: StoreFailure::ReadOutside(ObjectPath::from(prefix)),
    });

    let before = catalog.query::<QuoteTick>().execute().unwrap();
    catalog
        .consolidate_data(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let after = catalog.query::<QuoteTick>().execute().unwrap();

    assert_eq!(before, rows);
    assert_eq!(after, rows);
}

#[rstest]
fn test_raw_consolidation_recovers_versioned_sources() {
    let (_directory, mut catalog) = create_temp_catalog();
    catalog.base_path = "catalog".to_string();
    catalog.original_uri = "s3://test-bucket/catalog".to_string();
    catalog.object_store = Arc::new(InMemory::new());
    let rows = [1, 2, 3, 4].map(create_quote_tick);
    catalog
        .write_to_parquet(&rows[..2], None, None, None)
        .unwrap();
    catalog
        .write_to_parquet(&rows[2..], None, None, None)
        .unwrap();
    let deletes_left = Arc::new(AtomicUsize::new(0));

    catalog.object_store = Arc::new(FailingStore {
        inner: catalog.object_store.clone(),
        failure: StoreFailure::VersionedDeleteAfter(deletes_left.clone()),
    });

    let data_type = NautilusDataType::QuoteTick.into();
    let error = catalog
        .consolidate_data(&data_type, None, None, None, None, None)
        .unwrap_err();
    let before = catalog.query::<QuoteTick>().execute().unwrap();
    deletes_left.store(usize::MAX, Ordering::SeqCst);
    catalog
        .consolidate_data(&data_type, None, None, None, None, None)
        .unwrap();
    let after = catalog.query::<QuoteTick>().execute().unwrap();
    let files = catalog
        .list_parquet_files(&catalog.make_path("quotes", None).unwrap())
        .unwrap();

    assert!(error.to_string().contains("injected delete failure"));
    assert_eq!(before, rows);
    assert_eq!(after, rows);
    assert_eq!(files.len(), 1);
}

#[rstest]
#[case::uri("uri")]
#[case::relative("relative")]
#[case::current("current")]
#[case::parent("parent")]
#[case::absolute("absolute")]
#[case::absolute_current("absolute_current")]
#[case::absolute_parent("absolute_parent")]
fn test_query_with_explicit_local_paths(
    #[case] form: &str,
    #[values(false, true)] optimize_file_loading: bool,
) {
    let directory = TempDir::new().unwrap();
    let root = directory.path().join("catalog space");
    fs::create_dir_all(&root).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&root).build().unwrap();
    let mut rows = [1, 2].map(create_quote_tick);
    for row in &mut rows {
        row.instrument_id = InstrumentId::from(NON_ASCII_IDENTIFIER);
    }

    catalog.write_to_parquet(&rows, None, None, None).unwrap();
    let files = catalog
        .list_parquet_files(&catalog.make_path("quotes", None).unwrap())
        .unwrap();

    let uris = files
        .iter()
        .map(|file| match form {
            "uri" => url::Url::from_file_path(root.join(file))
                .unwrap()
                .to_string(),
            "relative" => file.clone(),
            "current" => format!("./{file}"),
            "parent" => format!("../{file}"),
            "absolute" => root.join(file).to_string_lossy().to_string(),
            "absolute_current" => root.join(".").join(file).to_string_lossy().to_string(),
            "absolute_parent" => root
                .join("data")
                .join("..")
                .join(file)
                .to_string_lossy()
                .to_string(),
            _ => unreachable!("unexpected path form"),
        })
        .collect();

    let actual = catalog
        .query::<QuoteTick>()
        .files(uris)
        .optimize_file_loading(optimize_file_loading)
        .execute()
        .unwrap();

    assert_eq!(actual, rows);
}

#[rstest]
fn test_raw_consolidation_same_start_order(#[values(false, true)] reverse_listing: bool) {
    let (_directory, mut catalog) = create_temp_catalog_on_store(true);
    let mut first = [1, 3].map(create_quote_tick);
    let mut second = [1, 5].map(create_quote_tick);
    first[0].bid_size = Quantity::from("11");
    second[0].bid_size = Quantity::from("21");
    catalog.write_to_parquet(&first, None, None, None).unwrap();
    catalog
        .write_to_parquet(&second, None, None, Some(true))
        .unwrap();

    if reverse_listing {
        catalog.object_store = Arc::new(FailingStore {
            inner: catalog.object_store.clone(),
            failure: StoreFailure::ListReversed,
        });
    }

    catalog
        .consolidate_data(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            Some(false),
            None,
        )
        .unwrap();
    let query = CatalogQuery::new(NautilusDataType::QuoteTick);
    let mut session = CatalogReader::query_batch_session(&mut catalog, &query, Some(2)).unwrap();
    let mut actual = Vec::new();

    while let Some(batch) = session.next_batch().unwrap() {
        let DataBatch::Quote(rows) = batch else {
            panic!("expected quote batch");
        };

        actual.extend_from_slice(rows.as_ref());
    }

    assert_eq!(actual, vec![first[0], second[0], first[1], second[1]]);
}

#[rstest]
fn test_raw_consolidation_preserves_identifier_partitions(#[values(false, true)] remote: bool) {
    let (_directory, mut catalog) = create_temp_catalog_on_store(remote);
    let identifiers = ["ETH/USDT.BINANCE", NON_ASCII_IDENTIFIER];

    let expected = identifiers.map(|identifier| {
        [1, 2, 3, 4].map(|timestamp| {
            let mut row = create_quote_tick(timestamp);
            row.instrument_id = InstrumentId::from(identifier);
            row
        })
    });

    for rows in &expected {
        catalog
            .write_to_parquet(&rows[..2], None, None, None)
            .unwrap();
        catalog
            .write_to_parquet(&rows[2..], None, None, None)
            .unwrap();
    }

    catalog
        .consolidate_data(
            &NautilusDataType::QuoteTick.into(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let mut actual_files = catalog
        .list_parquet_files(&catalog.make_path("quotes", None).unwrap())
        .unwrap();
    let mut expected_files = Vec::new();
    let mut actual_rows = Vec::new();

    for identifier in identifiers {
        let directory = catalog.make_path("quotes", Some(identifier)).unwrap();
        let path = catalog
            .to_object_path(&directory)
            .unwrap()
            .join(timestamps_to_filename(
                UnixNanos::from(1),
                UnixNanos::from(4),
            ));
        expected_files.push(path.to_string());
        actual_rows.push(
            catalog
                .query::<QuoteTick>()
                .identifiers(vec![identifier.to_string()])
                .execute()
                .unwrap(),
        );
    }

    actual_files.sort();
    expected_files.sort();

    assert_eq!(actual_files, expected_files);
    assert_eq!(actual_rows, expected.map(Vec::from));
}

#[rstest]
fn test_colon_identifier_listing_get_intervals_and_consolidation() {
    let root = tempfile::tempdir().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(root.path())
        .build()
        .unwrap();
    let id = "io:ANTH-USD-PERP.HYPERLIQUID";

    let trades = [10_000_u64, 20_000].map(|ts| {
        TradeTick::new(
            InstrumentId::from(id),
            Price::from("12.34"),
            Quantity::from("5.67"),
            AggressorSide::Buy,
            TradeId::new(ts.to_string()),
            (ts - 1).into(),
            ts.into(),
        )
    });

    for trade in &trades {
        catalog
            .write_to_parquet(&[*trade], None, None, None)
            .unwrap();
    }

    let dt: CatalogDataType = NautilusDataType::TradeTick.into();
    let dir = catalog.make_path("trades", Some(id)).unwrap();

    let query_files = catalog
        .query_files(&dt, Some(vec![id.into()]), None, None)
        .unwrap();
    assert_eq!(query_files.len(), 2);

    let intervals = catalog.get_intervals(&dt, Some(id)).unwrap();
    assert_eq!(intervals, vec![(10_000, 10_000), (20_000, 20_000)]);

    let files = catalog.list_parquet_files(&dir).unwrap();
    assert_eq!(files.len(), 2);

    catalog
        .consolidate_data_by_period(&dt, Some(id), None, None, None, Some(false))
        .unwrap();

    let after_files = catalog
        .query_files(&dt, Some(vec![id.into()]), None, None)
        .unwrap();
    assert_eq!(after_files.len(), 1);

    let trades_after_first = catalog
        .trades()
        .identifiers(vec![id.into()])
        .execute()
        .unwrap();
    assert_eq!(trades_after_first, trades);

    // Repeating consolidation must preserve the merged file and both rows
    catalog
        .consolidate_data_by_period(&dt, Some(id), None, None, None, Some(false))
        .unwrap();

    let after_second_files = catalog
        .query_files(&dt, Some(vec![id.into()]), None, None)
        .unwrap();
    assert_eq!(after_second_files.len(), 1);

    let trades_after_second = catalog
        .trades()
        .identifiers(vec![id.into()])
        .execute()
        .unwrap();
    assert_eq!(trades_after_second, trades);
}
