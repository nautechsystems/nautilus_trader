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
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use arrow::{
    array::{Decimal128Array, FixedSizeBinaryArray, StringArray, UInt64Array},
    compute::cast,
    datatypes::{DataType, Field, Schema, TimeUnit},
    record_batch::RecordBatch,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_model::{
    data::{
        Bar, Data, InstrumentClose, NautilusDataType, NautilusRecordType, OrderBookDepth,
        QuoteTick, TradeTick, stubs::quote_ethusdt_binance,
    },
    enums::{AvgPxReconciliation, InstrumentCloseType, LiquiditySide, OrderSide, PositionSide},
    events::AccountState,
    identifiers::{AccountId, ClientId, InstrumentId, TradeId, Venue, VenueOrderId},
    instruments::{
        CurrencyPair, InstrumentAny, NautilusInstrumentType, stubs::crypto_perpetual_ethusdt,
    },
    reports::{ExecutionMassStatus, FillReport, PositionStatusReport, mass_status::OptionDelivery},
    types::{Money, Price, Quantity},
};
use nautilus_persistence::{
    backend::parquet::{
        catalog::ParquetDataCatalog,
        migration::{ParquetMigrationConfig, migrate_parquet_catalog},
    },
    catalog::{
        traits::{CatalogReader, CatalogWriter},
        types::{CatalogDataType, CatalogQuery},
    },
    test_data::RustTestCustomData,
};
use nautilus_serialization::{
    arrow::{
        ArrowSchemaProvider, DecodeTypedFromRecordBatch, EncodeToRecordBatch, StringColumnRef,
        U64ColumnRef, record_batch_with_u64_timestamps,
    },
    ensure_custom_data_registered,
};
use object_store::{local::LocalFileSystem, memory::InMemory};
use parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tempfile::TempDir;

#[rstest]
#[case("64-bit")]
#[case("128-bit")]
fn migration_preserves_released_quotes_and_instruments(#[case] precision: &str) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test_data/nautilus/catalog_1_231_0")
        .join(precision);
    let original = catalog_files(&source);
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("destination");
    let expected: Value =
        serde_json::from_slice(&fs::read(source.join("expected.json")).unwrap()).unwrap();
    let quotes: Vec<QuoteTick> = serde_json::from_value(expected["quotes"].clone()).unwrap();
    let instrument = InstrumentAny::CurrencyPair(
        serde_json::from_value::<CurrencyPair>(expected["instrument"].clone()).unwrap(),
    );

    let dry_run = migrate_parquet_catalog(config(&source, &target, true)).unwrap();
    assert_eq!(dry_run.migrated_files, 0);
    assert!(!target.exists());
    let report = migrate_parquet_catalog(config(&source, &target, false)).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    let actual = catalog.query::<QuoteTick>().execute().unwrap();
    let instruments = catalog.query_instruments(None).unwrap();
    let intervals = catalog
        .get_intervals(&NautilusDataType::QuoteTick.into(), Some("AUD/USD.SIM"))
        .unwrap();

    let custom = catalog
        .query_record_batches(
            &NautilusDataType::Custom {
                type_name: "BinanceFuturesMarkPriceUpdate".into(),
            }
            .into(),
            Some("AUD/USD.SIM".to_string()),
            None,
            None,
            None,
            true,
        )
        .unwrap();

    assert_eq!(custom.len(), 1);
    assert_eq!(custom[0].num_rows(), 1);

    for field in [
        "instrument_id",
        "mark",
        "index",
        "estimated_settle",
        "funding_rate",
    ] {
        let values =
            StringColumnRef::try_from_array(custom[0].column_by_name(field).unwrap().as_ref())
                .unwrap();
        assert_eq!(values.value(0), expected["custom"][field].as_str().unwrap());
    }

    for field in ["next_funding_ns", "ts_event", "ts_init"] {
        let values =
            U64ColumnRef::try_from_array(custom[0].column_by_name(field).unwrap().as_ref())
                .unwrap();
        assert_eq!(values.value(0), expected["custom"][field].as_u64());
    }

    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(&quotes).unwrap()
    );
    assert_eq!(
        serde_json::to_value(instruments).unwrap(),
        serde_json::to_value(vec![instrument]).unwrap()
    );
    assert_eq!(
        intervals,
        vec![(1_700_000_000_000_000_023, 1_700_000_000_000_000_126)]
    );
    assert_eq!(report.migrated_rows, 4);
    assert_eq!(report.migrated_files, 3);
    assert_eq!(catalog_files(&source), original);

    for chunk_size in [1, 2] {
        let mut session = catalog
            .query_batch_session(
                &CatalogQuery::new(NautilusDataType::QuoteTick),
                Some(chunk_size),
            )
            .unwrap();
        let mut replay = Vec::new();
        while let Some(batch) = session.next_batch().unwrap() {
            replay.extend(batch.to_data_vec_for_compat());
        }

        let expected = quotes.iter().copied().map(Data::Quote).collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_value(replay).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
}

#[rstest]
fn migration_partial_failure_preserves_sources_and_requires_empty_retry() {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("destination");
    let mut quotes = Vec::new();

    for (identifier, invalid) in [("AAA.SIM", false), ("ZZZ.SIM", true)] {
        let mut quote = quote_ethusdt_binance();
        quote.instrument_id = InstrumentId::from(identifier);
        quotes.push(quote);
        let metadata = QuoteTick::chunk_metadata(&[quote]);
        let batch = QuoteTick::encode_batch(&metadata, &[quote]).unwrap();
        let mut columns = batch.columns().to_vec();
        if invalid {
            let index = batch.schema().index_of("bid_size").unwrap();

            columns[index] = Arc::new(
                Decimal128Array::from(vec![-10_000_000_000_000_000_i128])
                    .with_precision_and_scale(38, 16)
                    .unwrap(),
            );
        }

        let batch = RecordBatch::try_new(batch.schema(), columns).unwrap();
        let path = source
            .join("data/quotes")
            .join(identifier)
            .join("quotes.parquet");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut writer =
            ArrowWriter::try_new(fs::File::create(path).unwrap(), batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
    }

    let original = catalog_files(&source);
    migrate_parquet_catalog(config(&source, &target, true)).unwrap();
    let failure = migrate_parquet_catalog(config(&source, &target, false)).unwrap_err();
    let partial = catalog_files(&target);
    let retry = migrate_parquet_catalog(config(&source, &target, false)).unwrap_err();
    assert!(format!("{failure:#}").contains("bid_size"), "{failure:#}");
    assert_eq!(partial.len(), 1);
    assert!(partial[0].0.starts_with("data/quotes/AAA.SIM"));
    assert!(retry.to_string().contains("empty"), "{retry}");
    assert_eq!(catalog_files(&target), partial);
    assert_eq!(catalog_files(&source), original);

    let repaired = quotes[1];
    let batch = QuoteTick::encode_batch(&repaired.metadata(), &[repaired]).unwrap();
    let path = source.join("data/quotes/ZZZ.SIM/quotes.parquet");
    let mut writer =
        ArrowWriter::try_new(fs::File::create(path).unwrap(), batch.schema(), None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let repaired_source = catalog_files(&source);
    let fresh = temporary.path().join("recovered");

    let report = migrate_parquet_catalog(config(&source, &fresh, false)).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&fresh).build().unwrap();
    let actual = catalog.query::<QuoteTick>().execute().unwrap();

    assert_eq!(report.migrated_files, 2);
    assert_eq!(report.migrated_rows, 2);
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(quotes).unwrap()
    );
    assert_eq!(catalog_files(&source), repaired_source);
    assert_eq!(catalog_files(&target), partial);
}

#[rstest]
fn migration_rejects_source_rows_outside_declared_coverage() {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("destination");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test_data/nautilus/catalog_1_231_0/128-bit/data/quote_tick/AUDUSD.SIM")
        .join("2023-11-14T22-13-20-000000023Z_2023-11-14T22-13-20-000000126Z.parquet");
    let path = source
        .join("data/quote_tick/AUDUSD.SIM")
        .join("2023-11-14T22-13-20-000000124Z_2023-11-14T22-13-20-000000124Z.parquet");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(fixture, &path).unwrap();
    let original = catalog_files(&source);
    migrate_parquet_catalog(config(&source, &target, true)).unwrap();

    let error = migrate_parquet_catalog(config(&source, &target, false)).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("source coverage does not contain its rows"),
        "{error}"
    );
    assert_eq!(catalog_files(&target), Vec::new());
    assert_eq!(catalog_files(&source), original);
}

#[rstest]
#[case("typed")]
#[case("pages")]
#[case("records")]
#[case("instruments")]
#[case("instruments_sql")]
#[case("custom")]
fn runtime_queries_reject_legacy_catalogs(
    #[case] query: &str,
    #[values(None, Some("false"))] predicate: Option<&str>,
) {
    ensure_custom_data_registered::<RustTestCustomData>();
    let temporary = TempDir::new().unwrap();

    for (relative, bytes) in catalog_files(&fixture_path()) {
        let relative = if let Ok(suffix) = relative.strip_prefix("data/instruments") {
            Path::new("data/currency_pair").join(suffix)
        } else {
            relative
        };

        let target = temporary.path().join(relative);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, bytes).unwrap();
    }

    let mut catalog = ParquetDataCatalog::builder()
        .uri(temporary.path())
        .build()
        .unwrap();

    let result = match query {
        "typed" => catalog
            .query::<QuoteTick>()
            .maybe_where_clause(predicate)
            .execute()
            .map(|_| ()),
        "pages" => {
            let query = CatalogQuery::new(NautilusDataType::QuoteTick)
                .with_where_clause(predicate.map(String::from));
            CatalogReader::query_batch_session(&mut catalog, &query, None).map(|_| ())
        }
        "records" => catalog
            .query_record_batches(
                &NautilusRecordType::AccountState.into(),
                None,
                None,
                None,
                predicate,
                true,
            )
            .map(|_| ()),
        "instruments" => catalog.query_instruments(None).map(|_| ()),
        "instruments_sql" => catalog
            .query_instruments_filtered_with_where(
                None,
                None,
                None,
                Some(predicate.unwrap_or("true")),
            )
            .map(|_| ()),
        "custom" => catalog
            .query_custom_data_dynamic(
                "RustTestCustomData",
                None,
                None,
                None,
                predicate,
                None,
                true,
            )
            .map(|_| ()),
        _ => unreachable!(),
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        "Legacy catalog schema is not supported by runtime queries; run `nautilus catalog migrate-parquet` to migrate to a separate destination before reading"
    );
}

#[rstest]
fn runtime_queries_and_migration_accept_non_instrument_class_metadata() {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("destination");
    let file = source.join("data/quotes/ETHUSDT-PERP.BINANCE/quote.parquet");
    fs::create_dir_all(file.parent().unwrap()).unwrap();

    let quote = quote_ethusdt_binance();
    let mut metadata = QuoteTick::chunk_metadata(&[quote]);
    metadata.insert("class".to_string(), "QuoteTick".to_string());
    let batch = QuoteTick::encode_batch(&metadata, &[quote]).unwrap();
    let mut writer =
        ArrowWriter::try_new(fs::File::create(&file).unwrap(), batch.schema(), None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let original = catalog_files(&source);
    let mut catalog = ParquetDataCatalog::builder().uri(&source).build().unwrap();

    let quotes = catalog.query::<QuoteTick>().execute().unwrap();
    let report = migrate_parquet_catalog(config(&source, &target, false)).unwrap();
    let mut destination = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    let migrated = destination.query::<QuoteTick>().execute().unwrap();

    assert_eq!(report.migrated_files, 1);
    assert_eq!(report.migrated_rows, 1);
    assert_eq!(report.skipped_files, 0);
    assert_eq!(
        serde_json::to_value(&quotes).unwrap(),
        serde_json::to_value([quote]).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&migrated).unwrap(),
        serde_json::to_value([quote]).unwrap()
    );
    assert_eq!(catalog_files(&source), original);
}

#[rstest]
fn migration_converts_class_instruments(
    #[values(false, true)] utc_timestamps: bool,
    #[values(false, true)] fee_columns: bool,
    #[values(false, true)] dictionary_strings: bool,
) {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("destination");
    let file = source.join("data/crypto_perpetual/ETHUSDT-PERP.BINANCE/instrument.parquet");
    fs::create_dir_all(file.parent().unwrap()).unwrap();

    let mut instrument = crypto_perpetual_ethusdt();
    instrument.ts_event = 1_700_000_000_000_000_123.into();
    instrument.ts_init = 1_700_000_000_000_000_126.into();
    let instruments = vec![InstrumentAny::CryptoPerpetual(instrument)];
    let metadata = InstrumentAny::chunk_metadata(&instruments);
    let batch = InstrumentAny::encode_batch(&metadata, &instruments).unwrap();

    let batch = if utc_timestamps {
        batch
    } else {
        record_batch_with_u64_timestamps(&batch).unwrap()
    };

    let mut metadata = batch.schema().metadata().clone();
    let type_name = metadata.remove("type_name").unwrap();
    metadata.insert("class".to_string(), type_name);
    let mut fields = batch.schema().fields().to_vec();
    let mut columns = batch.columns().to_vec();

    if fee_columns {
        let offset = batch.schema().index_of("margin_maint").unwrap() + 1;

        for (index, (name, value)) in [("maker_fee", "0.0002"), ("taker_fee", "0.0004")]
            .into_iter()
            .enumerate()
        {
            fields.insert(
                offset + index,
                Arc::new(Field::new(name, DataType::Utf8, false)),
            );
            columns.insert(offset + index, Arc::new(StringArray::from(vec![value])));
        }
    }

    if dictionary_strings {
        for (field, column) in fields.iter_mut().zip(&mut columns) {
            if field.data_type() == &DataType::Utf8 {
                let dictionary =
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
                *column = cast(column, &dictionary).unwrap();
                *field = Arc::new(field.as_ref().clone().with_data_type(dictionary));
            }
        }
    }

    let schema = Arc::new(Schema::new_with_metadata(fields, metadata));
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns).unwrap();
    let mut writer = ArrowWriter::try_new(fs::File::create(&file).unwrap(), schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let original = catalog_files(&source);

    let dry_run = migrate_parquet_catalog(config(&source, &target, true)).unwrap();
    assert_eq!(dry_run.migrated_files, 0);
    assert!(!target.exists());

    let report = migrate_parquet_catalog(config(&source, &target, false)).unwrap();
    let destination = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    let migrated = destination.query_instruments(None).unwrap();
    let destination_files = catalog_files(&target);
    let schema = ParquetRecordBatchReaderBuilder::try_new(
        fs::File::open(target.join(&destination_files[0].0)).unwrap(),
    )
    .unwrap()
    .schema()
    .clone();
    let mut source_catalog = ParquetDataCatalog::builder().uri(&source).build().unwrap();
    let runtime_error = source_catalog.query_instruments(None).unwrap_err();
    let filtered_error = source_catalog
        .query_instruments_filtered_with_where(None, None, None, Some("false"))
        .unwrap_err();

    assert_eq!(report.migrated_files, 1);
    assert_eq!(report.migrated_rows, 1);
    assert_eq!(report.skipped_files, 0);
    assert_eq!(
        schema.as_ref(),
        &InstrumentAny::get_schema(Some(InstrumentAny::chunk_metadata(&instruments)))
    );
    assert_eq!(
        serde_json::to_value(&migrated).unwrap(),
        serde_json::to_value(&instruments).unwrap()
    );
    assert_eq!(catalog_files(&source), original);
    let expected_error = "Legacy catalog schema is not supported by runtime queries; run `nautilus catalog migrate-parquet` to migrate to a separate destination before reading";
    assert_eq!(runtime_error.to_string(), expected_error);
    assert_eq!(filtered_error.to_string(), expected_error);
}

#[rstest]
fn develop_catalog_migrates_to_final_arrow_without_changing_source() {
    ensure_custom_data_registered::<RustTestCustomData>();
    let source = fixture_path();
    let original = catalog_files(&source);
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("migrated");
    let report = migrate_parquet_catalog(config(&source, &target, false)).unwrap();
    assert_eq!(report.migrated_files, 7);
    assert_eq!(report.migrated_rows, 8);
    assert_eq!(report.skipped_files, 0);
    assert_eq!(catalog_files(&source), original);

    let expected: Value =
        serde_json::from_slice(&fs::read(source.join("expected.json")).unwrap()).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    macro_rules! check_rows {
        ($ty:ty, $key:literal, $many:expr) => {{
            let actual = catalog.query::<$ty>().execute().unwrap();
            let expected_rows = if $many {
                expected[$key].clone()
            } else {
                Value::Array(vec![expected[$key].clone()])
            };
            let expected_rows: Vec<$ty> = serde_json::from_value(expected_rows).unwrap();
            assert_eq!(actual, expected_rows);
        }};
    }
    check_rows!(QuoteTick, "quotes", true);
    check_rows!(TradeTick, "trade", false);
    check_rows!(Bar, "bar", false);
    let mut expected_depth: OrderBookDepth =
        serde_json::from_value(expected["depth"].clone()).unwrap();
    // Develop's fixed-depth Arrow schema omits order IDs and decodes them as zero.
    for order in expected_depth
        .bids
        .iter_mut()
        .chain(expected_depth.asks.iter_mut())
    {
        order.order_id = 0;
    }

    let depths = catalog.query::<OrderBookDepth>().execute().unwrap();
    assert_eq!(depths, vec![expected_depth]);
    let instruments = catalog.query_instruments(None).unwrap();
    assert_eq!(
        serde_json::to_value(&instruments).unwrap(),
        Value::Array(vec![expected["instrument"].clone()])
    );
    let batches = catalog
        .query_record_batches(
            &NautilusRecordType::AccountState.into(),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

    let accounts = batches
        .into_iter()
        .flat_map(|batch| {
            let schema = batch.schema();
            AccountState::decode_typed_batch(&schema.metadata().into(), batch).unwrap()
        })
        .collect::<Vec<_>>();

    assert_eq!(
        serde_json::to_value(accounts).unwrap(),
        Value::Array(vec![expected["account_state"].clone()])
    );
    let custom = catalog
        .query_custom_data_dynamic("RustTestCustomData", None, None, None, None, None, true)
        .unwrap();
    assert_eq!(custom.len(), 1);

    let Data::Custom(custom) = &custom[0] else {
        panic!("Expected custom data");
    };

    let custom = custom
        .data
        .as_any()
        .downcast_ref::<RustTestCustomData>()
        .unwrap();
    assert_eq!(serde_json::to_value(custom).unwrap(), expected["custom"]);

    assert!(target.join("data/custom/RustTestCustomData").is_dir());
    assert!(
        target
            .join("data/bars/AUDUSD.SIM-1-MINUTE-BID-EXTERNAL")
            .is_dir()
    );
    assert!(target.join("data/quotes/AUDUSD.SIM").is_dir());

    for (relative, _) in catalog_files(&target) {
        if relative
            .extension()
            .is_none_or(|extension| extension != "parquet")
        {
            continue;
        }

        let reader = ParquetRecordBatchReaderBuilder::try_new(
            fs::File::open(target.join(&relative)).unwrap(),
        )
        .unwrap();
        let schema = reader.schema();
        assert!(schema.index_of("_nautilus_cluster_key").is_err());

        for name in ["ts_event", "ts_init"] {
            assert_eq!(
                schema.field_with_name(name).unwrap().data_type(),
                &DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
                "{}: {name}",
                relative.display()
            );
        }

        if relative.starts_with("data/account_state") {
            for name in ["balances", "margins", "info"] {
                assert_eq!(
                    schema
                        .field_with_name(name)
                        .unwrap()
                        .metadata()
                        .get("ARROW:extension:name")
                        .map(String::as_str),
                    Some("arrow.json")
                );
            }
        }

        if relative.starts_with("data/quotes") {
            for name in ["bid_price", "ask_price", "bid_size", "ask_size"] {
                assert_eq!(
                    schema.field_with_name(name).unwrap().data_type(),
                    &DataType::Decimal128(38, 16)
                );
            }
        }

        if relative.starts_with("data/trades") {
            assert_eq!(
                schema
                    .field_with_name("aggressor_side")
                    .unwrap()
                    .data_type(),
                &DataType::Dictionary(Box::new(DataType::Int8), Box::new(DataType::Utf8))
            );
        }

        if relative.starts_with("data/order_book_depths") {
            for name in ["bids", "asks"] {
                assert!(matches!(
                    schema.field_with_name(name).unwrap().data_type(),
                    DataType::List(_)
                ));
            }
        }
    }
}

#[rstest]
#[case::hash("C# work")]
#[case::percent_escape("a%20b")]
#[cfg_attr(not(windows), case::question_mark("a?b"))]
fn migration_into_target_with_url_syntax_in_path(#[case] directory: &str) {
    ensure_custom_data_registered::<RustTestCustomData>();
    let temporary = TempDir::new().unwrap();
    let source = fixture_path();
    let target = temporary.path().join(directory).join("migrated");
    let expected: Value =
        serde_json::from_slice(&fs::read(source.join("expected.json")).unwrap()).unwrap();
    let bar: Bar = serde_json::from_value(expected["bar"].clone()).unwrap();

    let report = migrate_parquet_catalog(config(&source, &target, false)).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    let bars = catalog.query::<Bar>().execute().unwrap();
    let mut destinations = fs::read_dir(temporary.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    destinations.sort();

    assert_eq!(report.migrated_files, 7);
    assert_eq!(bars, vec![bar]);
    assert_eq!(destinations, vec![std::ffi::OsString::from(directory)]);
}

#[rstest]
fn migrated_catalog_consolidates_with_fresh_writes() {
    ensure_custom_data_registered::<RustTestCustomData>();
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("migrated");
    migrate_parquet_catalog(config(&fixture_path(), &target, false)).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    let fresh_offset_ns = 86_400_000_000_000;

    macro_rules! write_later_copy {
        ($ty:ty) => {{
            let migrated = catalog.query::<$ty>().execute().unwrap();
            let fresh = migrated
                .iter()
                .cloned()
                .map(|mut value| {
                    value.ts_event = (value.ts_event.as_u64() + fresh_offset_ns).into();
                    value.ts_init = (value.ts_init.as_u64() + fresh_offset_ns).into();
                    value
                })
                .collect::<Vec<_>>();
            catalog.write_to_parquet(&fresh, None, None, None).unwrap();
            [migrated, fresh].concat()
        }};
    }
    let quotes = write_later_copy!(QuoteTick);
    let trades = write_later_copy!(TradeTick);
    let bars = write_later_copy!(Bar);
    let depths = write_later_copy!(OrderBookDepth);

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    macro_rules! query {
        ($ty:ty) => {
            catalog.query::<$ty>().execute().unwrap()
        };
    }
    assert_eq!(query!(QuoteTick), quotes);
    assert_eq!(query!(TradeTick), trades);
    assert_eq!(query!(Bar), bars);
    assert_eq!(query!(OrderBookDepth), depths);

    for directory in [
        "data/quotes/AUDUSD.SIM",
        "data/trades/ETHUSDT-PERP.BINANCE",
        "data/bars/AUDUSD.SIM-1-MINUTE-BID-EXTERNAL",
        "data/order_book_depths/AAPL.XNAS",
    ] {
        let files = fs::read_dir(target.join(directory)).unwrap().count();
        assert_eq!(files, 1, "{directory}");
    }
}

#[rstest]
fn runtime_queries_read_records_with_and_without_optional_columns() {
    let source = TempDir::new().unwrap();
    let reports = write_fill_reports(source.path(), &["avg_px", "is_settlement"]);
    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();

    assert_eq!(
        query_records::<FillReport>(&mut catalog, NautilusRecordType::FillReport, None),
        reports
    );
}

#[rstest]
fn runtime_queries_read_mass_statuses_with_and_without_evidence_columns() {
    let source = TempDir::new().unwrap();
    let expected = write_mass_statuses(source.path());
    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();

    assert_eq!(
        query_records::<ExecutionMassStatus>(
            &mut catalog,
            NautilusRecordType::ExecutionMassStatus,
            None
        ),
        expected
    );
}

#[rstest]
fn migration_marks_mass_statuses_without_evidence_columns_incomplete() {
    let source = TempDir::new().unwrap();
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("destination");
    let expected = write_mass_statuses(source.path());

    let report = migrate_parquet_catalog(config(source.path(), &target, false)).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let mut query = |where_clause| {
        query_records::<ExecutionMassStatus>(
            &mut catalog,
            NautilusRecordType::ExecutionMassStatus,
            where_clause,
        )
    };

    assert_eq!(report.migrated_files, 2);
    assert_eq!(query(None), expected);
    assert_eq!(query(Some("reports_complete = false")), expected);
    assert_eq!(query(Some("lookback_start IS NULL")), expected[..1]);
}

#[rstest]
fn migration_adds_optional_columns_missing_from_older_records() {
    let source = TempDir::new().unwrap();
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("destination");
    let reports = write_fill_reports(source.path(), &["avg_px", "is_settlement"]);

    let report = migrate_parquet_catalog(config(source.path(), &target, false)).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let mut query = |where_clause| {
        query_records::<FillReport>(&mut catalog, NautilusRecordType::FillReport, where_clause)
    };

    assert_eq!(report.migrated_files, 2);
    assert_eq!(query(None), reports);
    assert_eq!(query(Some("is_settlement = false")), reports[..1]);
}

#[rstest]
fn migration_accepts_records_written_back_from_a_query() {
    let source = TempDir::new().unwrap();
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("destination");
    let expected = fill_report();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::FillReport;
    write_queried_record(&mut catalog, record_type, &expected);

    let report = migrate_parquet_catalog(config(source.path(), &target, false)).unwrap();
    let mut catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();

    assert_eq!(report.migrated_files, 1);
    assert_eq!(
        query_records::<FillReport>(&mut catalog, record_type, None),
        vec![expected]
    );
}

#[rstest]
fn migration_rejects_records_missing_a_column_the_decoder_requires() {
    let source = TempDir::new().unwrap();
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("destination");
    write_fill_reports(
        source.path(),
        &["venue_position_id", "avg_px", "is_settlement"],
    );

    let error = migrate_parquet_catalog(config(source.path(), &target, false)).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("does not match the registered Arrow schema"),
        "{error}"
    );
    assert!(!target.exists());
}

#[rstest]
fn migration_rejects_records_missing_a_column_before_a_present_one() {
    let source = TempDir::new().unwrap();
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("destination");

    let report = PositionStatusReport::new(
        AccountId::from("SIM-001"),
        InstrumentId::from("AUD/USD.SIM"),
        PositionSide::Long,
        Quantity::from("100"),
        UnixNanos::from(1),
        UnixNanos::from(2),
        None,
        None,
        None,
    );

    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    write_record(
        &mut catalog,
        NautilusRecordType::PositionStatusReport,
        &report,
        &["avg_px_open_reconciliation", "liquidation_price"],
    );

    let error = migrate_parquet_catalog(config(source.path(), &target, false)).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("does not match the registered Arrow schema"),
        "{error}"
    );
    assert!(!target.exists());
}

#[rstest]
#[case::older_first(2, 4)]
#[case::current_first(4, 2)]
fn consolidation_adds_optional_columns_missing_from_older_records(
    #[case] older_ts_init: u64,
    #[case] current_ts_init: u64,
) {
    let source = TempDir::new().unwrap();

    let older = FillReport {
        ts_init: UnixNanos::from(older_ts_init),
        ..fill_report()
    };

    let current = FillReport {
        ts_init: UnixNanos::from(current_ts_init),
        ..settlement_fill_report()
    };

    let mut expected = vec![older.clone(), current.clone()];
    expected.sort_by_key(|report| report.ts_init);

    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::FillReport;
    write_record(
        &mut catalog,
        record_type,
        &older,
        &["avg_px", "is_settlement"],
    );
    write_record(&mut catalog, record_type, &current, &[]);

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let files = catalog.list_parquet_files("data/fill_report").unwrap();
    let mut query =
        |where_clause| query_records::<FillReport>(&mut catalog, record_type, where_clause);

    assert_eq!(files.len(), 1);
    assert_eq!(query(None), expected);
    assert_eq!(query(Some("is_settlement = false")), vec![older]);
}

#[rstest]
fn consolidation_merges_records_written_back_from_a_query() {
    let source = TempDir::new().unwrap();
    let expected = [fill_report(), settlement_fill_report()];
    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::FillReport;
    write_queried_record(&mut catalog, record_type, &expected[0]);
    write_record(&mut catalog, record_type, &expected[1], &[]);

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let files = catalog.list_parquet_files("data/fill_report").unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(
        query_records::<FillReport>(&mut catalog, record_type, None),
        expected
    );
}

#[rstest]
fn consolidation_marks_mass_statuses_without_evidence_columns_incomplete() {
    let source = TempDir::new().unwrap();
    let expected = write_mass_statuses(source.path());
    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let files = catalog
        .list_parquet_files("data/execution_mass_status")
        .unwrap();

    let mut query = |where_clause| {
        query_records::<ExecutionMassStatus>(
            &mut catalog,
            NautilusRecordType::ExecutionMassStatus,
            where_clause,
        )
    };

    assert_eq!(files.len(), 1);
    assert_eq!(query(None), expected);
    assert_eq!(query(Some("reports_complete = false")), expected);
    assert_eq!(query(Some("lookback_start IS NULL")), expected[..1]);
}

#[rstest]
fn consolidation_extends_older_records_under_a_storage_prefix() {
    let temporary = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temporary.path())
        .build()
        .unwrap();
    catalog.base_path = "data/catalog".to_string();
    catalog.original_uri = "s3://test-bucket/data/catalog".to_string();
    catalog.object_store = Arc::new(InMemory::new());
    let record_type = NautilusRecordType::FillReport;
    let reports = [fill_report(), settlement_fill_report()];
    write_record(
        &mut catalog,
        record_type,
        &reports[0],
        &["avg_px", "is_settlement"],
    );
    write_record(&mut catalog, record_type, &reports[1], &[]);

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let directory = catalog.make_path("fill_report", None).unwrap();
    let files = catalog.list_parquet_files(&directory).unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(
        query_records::<FillReport>(&mut catalog, record_type, None),
        reports
    );
}

#[rstest]
fn consolidation_merges_records_with_different_older_columns() {
    let source = TempDir::new().unwrap();

    let first = PositionStatusReport::new(
        AccountId::from("SIM-001"),
        InstrumentId::from("AUD/USD.SIM"),
        PositionSide::Long,
        Quantity::from("100"),
        UnixNanos::from(1),
        UnixNanos::from(2),
        None,
        None,
        Some(Decimal::new(12_345, 4)),
    );

    let second = PositionStatusReport {
        report_id: UUID4::new(),
        avg_px_open_reconciliation: AvgPxReconciliation::OpeningOnly,
        avg_px_open_precision: Some(4),
        ts_init: UnixNanos::from(4),
        ..first
    };

    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::PositionStatusReport;
    write_record(
        &mut catalog,
        record_type,
        &first,
        &[
            "avg_px_open_reconciliation",
            "avg_px_open_precision",
            "liquidation_price",
        ],
    );
    write_record(&mut catalog, record_type, &second, &["liquidation_price"]);

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let files = catalog
        .list_parquet_files("data/position_status_report")
        .unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(
        query_records::<PositionStatusReport>(&mut catalog, record_type, None),
        vec![first, second]
    );
}

#[rstest]
fn consolidation_extends_older_batches_that_mix_instruments() {
    let source = TempDir::new().unwrap();

    let older = [
        fill_report(),
        FillReport {
            instrument_id: InstrumentId::from("EUR/USD.SIM"),
            ts_init: UnixNanos::from(3),
            ..fill_report()
        },
    ];

    let current = settlement_fill_report();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::FillReport;
    write_records(
        &mut catalog,
        record_type,
        &older,
        &["avg_px", "is_settlement"],
    );
    write_record(&mut catalog, record_type, &current, &[]);

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let files = catalog.list_parquet_files("data/fill_report").unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(
        query_records::<FillReport>(&mut catalog, record_type, None),
        [older.as_slice(), &[current]].concat()
    );
}

#[rstest]
fn consolidation_keeps_older_columns_that_every_file_shares() {
    let source = TempDir::new().unwrap();
    let first = fill_report();

    let second = FillReport {
        ts_init: UnixNanos::from(4),
        ..first
    };

    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::FillReport;
    let omitted = ["avg_px", "is_settlement"];
    write_record(&mut catalog, record_type, &first, &omitted);
    write_record(&mut catalog, record_type, &second, &omitted);

    catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap();

    let files = catalog_files(source.path());
    let file = fs::File::open(source.path().join(&files[0].0)).unwrap();
    let schema = ParquetRecordBatchReaderBuilder::try_new(file)
        .unwrap()
        .schema()
        .clone();

    assert_eq!(files.len(), 1);
    assert_eq!(schema.fields().last().unwrap().name(), "venue_position_id");
    assert_eq!(
        query_records::<FillReport>(&mut catalog, record_type, None),
        vec![first, second]
    );
}

#[rstest]
#[case::required_column(&["venue_position_id", "avg_px", "is_settlement"], &[])]
#[case::gap(&["avg_px"], &[])]
#[case::gap_after_older(&["avg_px", "is_settlement"], &["avg_px"])]
fn consolidation_rejects_records_with_unreadable_columns(
    #[case] first_omitted: &[&str],
    #[case] second_omitted: &[&str],
) {
    let source = TempDir::new().unwrap();
    let first = fill_report();

    let second = FillReport {
        ts_init: UnixNanos::from(4),
        ..first
    };

    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::FillReport;
    write_record(&mut catalog, record_type, &first, first_omitted);
    write_record(&mut catalog, record_type, &second, second_omitted);
    let before = catalog_files(source.path());

    let error = catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap_err();

    assert!(
        error.to_string().ends_with("field schemas differ"),
        "{error}"
    );
    assert_eq!(catalog_files(source.path()), before);
}

#[rstest]
fn consolidation_rejects_older_rows_that_do_not_decode() {
    let source = TempDir::new().unwrap();
    let older = fill_report();
    let batch = FillReport::encode_batch(&older.metadata(), &[older]).unwrap();
    let mut columns = batch.columns().to_vec();
    columns[batch.schema().index_of("commission").unwrap()] =
        Arc::new(StringArray::from(vec!["1.25 ZZZ"]));
    let batch = RecordBatch::try_new(batch.schema(), columns).unwrap();

    let mut catalog = ParquetDataCatalog::builder()
        .uri(source.path())
        .build()
        .unwrap();
    let record_type = NautilusRecordType::FillReport;
    write_batch(
        &mut catalog,
        record_type,
        &batch,
        &["avg_px", "is_settlement"],
    );
    write_record(&mut catalog, record_type, &settlement_fill_report(), &[]);
    let before = catalog_files(source.path());

    let error = catalog
        .consolidate_catalog(None, None, Some(false), None)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "failed to re-encode Parquet consolidation batch"
    );
    assert!(
        error
            .root_cause()
            .to_string()
            .contains("Unknown currency: ZZZ"),
        "{error:#}"
    );
    assert_eq!(catalog_files(source.path()), before);
}

// Writes one report without the `omitted` columns and a later one with every column
fn write_fill_reports(root: &Path, omitted: &[&str]) -> Vec<FillReport> {
    let older = fill_report();
    let later = settlement_fill_report();
    let mut catalog = ParquetDataCatalog::builder().uri(root).build().unwrap();
    let record_type = NautilusRecordType::FillReport;
    write_record(&mut catalog, record_type, &older, omitted);
    write_record(&mut catalog, record_type, &later, &[]);

    vec![older, later]
}

// Writes one report without the evidence columns and a later one with them, and returns the values
// that a reader must produce
fn write_mass_statuses(root: &Path) -> Vec<ExecutionMassStatus> {
    let mut older = ExecutionMassStatus::new(
        ClientId::from("CLIENT-001"),
        AccountId::from("SIM-001"),
        Venue::from("SIM"),
        UnixNanos::from(5),
        None,
    );

    older.add_fill_reports(vec![fill_report()]);

    let mut later = older.clone();
    later.report_id = UUID4::new();
    later.ts_init = UnixNanos::from(6);
    later.add_fill_reports(vec![FillReport {
        trade_id: TradeId::from("T-SETTLEMENT"),
        last_qty: Quantity::from("75"),
        last_px: Price::from("0.25000"),
        commission: Money::from("0.50 USD"),
        is_settlement: true,
        ..fill_report()
    }]);
    later.set_option_deliveries(vec![OptionDelivery {
        close: InstrumentClose::new(
            InstrumentId::from("AUDUSD-C.SIM"),
            Price::from("0.0215"),
            InstrumentCloseType::ContractExpired,
            UnixNanos::from(3),
            UnixNanos::from(4),
        ),
        signed_qty: Decimal::new(-15, 1),
    }]);
    later.set_report_window(Some(UnixNanos::from(1)), false);

    let mut catalog = ParquetDataCatalog::builder().uri(root).build().unwrap();
    let record_type = NautilusRecordType::ExecutionMassStatus;
    write_record(
        &mut catalog,
        record_type,
        &older,
        &[
            "lookback_start",
            "reports_complete",
            "option_deliveries",
            "position_settlements",
        ],
    );
    write_record(&mut catalog, record_type, &later, &[]);

    older.set_report_window(None, false);
    vec![older, later]
}

fn fill_report() -> FillReport {
    FillReport::new(
        AccountId::from("SIM-001"),
        InstrumentId::from("AUD/USD.SIM"),
        VenueOrderId::from("V-1"),
        TradeId::from("T-1"),
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("0.80000"),
        Money::from("1.25 USD"),
        LiquiditySide::Taker,
        None,
        None,
        UnixNanos::from(1),
        UnixNanos::from(2),
        None,
    )
}

fn settlement_fill_report() -> FillReport {
    FillReport {
        trade_id: TradeId::from("T-2"),
        avg_px: Some(Decimal::new(80_125, 5)),
        is_settlement: true,
        report_id: UUID4::new(),
        ts_event: UnixNanos::from(3),
        ts_init: UnixNanos::from(4),
        ..fill_report()
    }
}

// Writes `record` to a separate catalog, then writes the batch that a query returns to `catalog`
fn write_queried_record<T: EncodeToRecordBatch>(
    catalog: &mut ParquetDataCatalog,
    record_type: NautilusRecordType,
    record: &T,
) {
    let directory = TempDir::new().unwrap();
    let mut source = ParquetDataCatalog::builder()
        .uri(directory.path())
        .build()
        .unwrap();
    write_record(&mut source, record_type, record, &[]);

    let batches = source
        .query_record_batches(&record_type.into(), None, None, None, None, true)
        .unwrap();
    write_batch(catalog, record_type, &batches[0], &[]);
}

fn write_record<T: EncodeToRecordBatch>(
    catalog: &mut ParquetDataCatalog,
    record_type: NautilusRecordType,
    record: &T,
    omitted: &[&str],
) {
    write_records(catalog, record_type, std::slice::from_ref(record), omitted);
}

fn write_records<T: EncodeToRecordBatch>(
    catalog: &mut ParquetDataCatalog,
    record_type: NautilusRecordType,
    records: &[T],
    omitted: &[&str],
) {
    let batch = T::encode_batch(&T::chunk_metadata(records), records).unwrap();
    write_batch(catalog, record_type, &batch, omitted);
}

fn write_batch(
    catalog: &mut ParquetDataCatalog,
    record_type: NautilusRecordType,
    batch: &RecordBatch,
    omitted: &[&str],
) {
    let columns: Vec<_> = (0..batch.num_columns())
        .filter(|&index| !omitted.contains(&batch.schema().field(index).name().as_str()))
        .collect();
    let batch = batch.project(&columns).unwrap();
    let params = Params::new([("identifier".to_string(), json!("AUD/USD.SIM"))].into());
    CatalogWriter::write_records(catalog, record_type, &[batch], Some(params)).unwrap();
}

fn query_records<T: DecodeTypedFromRecordBatch>(
    catalog: &mut ParquetDataCatalog,
    record_type: NautilusRecordType,
    where_clause: Option<&str>,
) -> Vec<T> {
    catalog
        .query_record_batches(&record_type.into(), None, None, None, where_clause, true)
        .unwrap()
        .into_iter()
        .flat_map(|batch| {
            let schema = batch.schema();
            T::decode_typed_batch(&schema.metadata().into(), batch).unwrap()
        })
        .collect()
}

#[rstest]
fn migration_dry_run_does_not_create_destination() {
    let temporary = TempDir::new().unwrap();
    let target = temporary.path().join("absent");
    let report = migrate_parquet_catalog(config(&fixture_path(), &target, true)).unwrap();
    assert_eq!(report.migrated_files, 0);
    assert!(!target.exists());
}

#[rstest]
fn migration_rejects_nonempty_destination() {
    let temporary = TempDir::new().unwrap();
    let marker = temporary.path().join("keep.txt");
    fs::write(&marker, b"unchanged").unwrap();
    assert!(migrate_parquet_catalog(config(&fixture_path(), temporary.path(), false)).is_err());
    assert_eq!(fs::read(marker).unwrap(), b"unchanged");
}

#[rstest]
#[case::canonical("quotes", "quotes", NautilusDataType::QuoteTick.into())]
#[case::legacy_quote("quote_tick", "quotes", NautilusDataType::QuoteTick.into())]
#[case::legacy_depth(
    "order_book_depth10",
    "order_book_depths",
    NautilusDataType::OrderBookDepth.into()
)]
#[case::instrument(
    "currency_pair",
    "currency_pair",
    NautilusInstrumentType::CurrencyPair.into()
)]
#[case::legacy_custom(
    "custom_Feed",
    "custom/Feed",
    NautilusDataType::Custom { type_name: "Feed".to_string() }.into()
)]
fn migration_preserves_empty_coverage_files(
    #[case] source_type: &str,
    #[case] target_type: &str,
    #[case] data_type: CatalogDataType,
) {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("target");
    let relative = format!(
        "data/{source_type}/AUDUSD.SIM/2023-11-14T22-13-20-000000123Z_2023-11-14T22-13-20-000000126Z.parquet"
    );
    let expected_relative = format!(
        "data/{target_type}/AUDUSD.SIM/2023-11-14T22-13-20-000000123Z_2023-11-14T22-13-20-000000126Z.parquet"
    );
    let marker = source.join(&relative);
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, []).unwrap();
    let report = migrate_parquet_catalog(config(&source, &target, false)).unwrap();
    assert_eq!(report.migrated_files, 1);
    assert_eq!(report.migrated_rows, 0);
    assert_eq!(fs::read(&marker).unwrap(), Vec::<u8>::new());
    assert_eq!(
        fs::read(target.join(expected_relative)).unwrap(),
        Vec::<u8>::new()
    );
    let catalog = ParquetDataCatalog::builder().uri(&target).build().unwrap();
    assert_eq!(
        catalog
            .get_intervals(&data_type, Some("AUDUSD.SIM"))
            .unwrap(),
        vec![(1_700_000_000_000_000_123, 1_700_000_000_000_000_126)]
    );
}

#[rstest]
fn migration_rejects_overlapping_locations() {
    let source = fixture_path();
    for target in [
        source.clone(),
        source.join("nested"),
        source.parent().unwrap().to_path_buf(),
    ] {
        let error = migrate_parquet_catalog(config(&source, &target, false)).unwrap_err();
        assert!(error.to_string().contains("non-overlapping"), "{error}");
    }
}

#[rstest]
fn migration_infers_legacy_custom_type_name_without_metadata() {
    use arrow::array::Float64Array;

    ensure_custom_data_registered::<RustTestCustomData>();
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("destination");
    let file = source.join("data/custom_rust_test_custom_data/RUST.TEST/value.parquet");
    fs::create_dir_all(file.parent().unwrap()).unwrap();

    let schema = Arc::new(Schema::new(vec![
        Field::new("value", DataType::Float64, false),
        Field::new("ts_event", DataType::UInt64, false),
        Field::new("ts_init", DataType::UInt64, false),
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
    let mut writer = ArrowWriter::try_new(fs::File::create(&file).unwrap(), schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();

    let report = migrate_parquet_catalog(config(&source, &target, false)).unwrap();
    assert_eq!(report.migrated_files, 1);
    assert_eq!(report.migrated_rows, 1);

    let migrated_dir = target.join("data/custom/RustTestCustomData/RUST.TEST");
    assert!(migrated_dir.is_dir());
    let migrated_file = fs::read_dir(&migrated_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let reader =
        ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&migrated_file).unwrap()).unwrap();
    let migrated_schema = reader.schema();
    assert_eq!(
        migrated_schema
            .metadata()
            .get("type_name")
            .map(String::as_str),
        Some("RustTestCustomData"),
    );
    assert_eq!(
        migrated_schema
            .field_with_name("ts_init")
            .unwrap()
            .data_type(),
        &DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
    );
}

#[rstest]
fn migration_rejects_opaque_fixed_columns_before_writing() {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("destination");
    let file = source.join("data/custom/OpaqueValue/TEST/value.parquet");
    fs::create_dir_all(file.parent().unwrap()).unwrap();

    let schema = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("value", DataType::FixedSizeBinary(16), false),
            Field::new("ts_event", DataType::UInt64, false),
            Field::new("ts_init", DataType::UInt64, false),
        ],
        HashMap::from([("type_name".to_string(), "OpaqueValue".to_string())]),
    ));
    let value = [17_u8; 16];
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(FixedSizeBinaryArray::try_from_iter([value.as_slice()].into_iter()).unwrap()),
            Arc::new(UInt64Array::from(vec![11])),
            Arc::new(UInt64Array::from(vec![13])),
        ],
    )
    .unwrap();
    let mut writer = ArrowWriter::try_new(fs::File::create(&file).unwrap(), schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let original = fs::read(&file).unwrap();
    let error = migrate_parquet_catalog(config(&source, &target, false)).unwrap_err();
    assert!(
        error.to_string().contains("No final-format transcoder"),
        "{error}"
    );
    assert!(!target.exists());
    assert_eq!(fs::read(file).unwrap(), original);
}

#[rstest]
#[case::with_type_name(true)]
#[case::inferred_type_name(false)]
fn migration_rejects_custom_int64_timestamps_before_writing(#[case] with_metadata: bool) {
    use arrow::array::{Float64Array, Int64Array};

    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let target = temporary.path().join("destination");

    let file = if with_metadata {
        source.join("data/custom/OpaqueInt64/TEST/value.parquet")
    } else {
        source.join("data/custom_opaque_int64/TEST/value.parquet")
    };

    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let fields = vec![
        Field::new("value", DataType::Float64, false),
        Field::new("ts_event", DataType::Int64, false),
        Field::new("ts_init", DataType::Int64, false),
    ];

    let schema = if with_metadata {
        Arc::new(Schema::new_with_metadata(
            fields,
            HashMap::from([("type_name".to_string(), "OpaqueInt64".to_string())]),
        ))
    } else {
        Arc::new(Schema::new(fields))
    };

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Float64Array::from(vec![1.25])),
            Arc::new(Int64Array::from(vec![11])),
            Arc::new(Int64Array::from(vec![13])),
        ],
    )
    .unwrap();
    let mut writer = ArrowWriter::try_new(fs::File::create(&file).unwrap(), schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let original = fs::read(&file).unwrap();
    let error = migrate_parquet_catalog(config(&source, &target, false)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("non-UInt64 timestamps with no transcoder"),
        "{error}"
    );

    if !with_metadata {
        assert!(
            error.to_string().contains("missing type_name metadata"),
            "{error}"
        );
    }

    assert!(!target.exists());
    assert_eq!(fs::read(file).unwrap(), original);
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_data/nautilus/catalog_develop/128-bit")
}

fn config(source: &Path, target: &Path, dry_run: bool) -> ParquetMigrationConfig {
    ParquetMigrationConfig {
        source_uri: source.to_str().unwrap().to_string(),
        target_uri: target.to_str().unwrap().to_string(),
        source_options: Vec::new(),
        target_options: Vec::new(),
        dry_run,
    }
}

fn catalog_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(root: &Path, path: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, files);
            } else {
                files.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                ));
            }
        }
    }
    let mut files = Vec::new();
    visit(root, root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[rstest]
#[case::bucket_root("")]
#[case::catalog_prefix("catalog")]
fn remote_migration_preserves_encoded_object_paths(#[case] prefix: &str) {
    let storage = TempDir::new().unwrap();
    let destination = TempDir::new().unwrap();
    let fixture = catalog_files(&fixture_path())
        .into_iter()
        .find(|(path, _)| path.to_string_lossy().contains("data/quotes/"))
        .unwrap();
    let filename = fixture.0.file_name().unwrap();
    let relative = Path::new(prefix)
        .join("data/quotes/AUD%2FUSD.SIM")
        .join(filename);
    let source_file = storage.path().join(&relative);
    fs::create_dir_all(source_file.parent().unwrap()).unwrap();
    fs::write(&source_file, &fixture.1).unwrap();
    let mut source = ParquetDataCatalog::builder()
        .uri(storage.path())
        .build()
        .unwrap();
    source.base_path = prefix.to_string();
    source.original_uri = format!("s3://test-bucket/{prefix}");
    source.object_store = Arc::new(LocalFileSystem::new_with_prefix(storage.path()).unwrap());
    let mut target = ParquetDataCatalog::builder()
        .uri(destination.path())
        .build()
        .unwrap();

    let report = target.migrate_from_legacy_parquet_catalog(&source).unwrap();
    let actual = target.query::<QuoteTick>().execute().unwrap();
    let expected: Value =
        serde_json::from_slice(&fs::read(fixture_path().join("expected.json")).unwrap()).unwrap();
    let expected: Vec<QuoteTick> = serde_json::from_value(expected["quotes"].clone()).unwrap();
    assert_eq!(report.migrated_files, 1);
    assert_eq!(report.migrated_rows, 2);
    assert_eq!(actual, expected);
    assert_eq!(fs::read(source_file).unwrap(), fixture.1);
}
