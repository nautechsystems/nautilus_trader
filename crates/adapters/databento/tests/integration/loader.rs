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
    ffi::c_char,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

use databento::dbn::{
    self, InstrumentDefMsg,
    decode::{DbnMetadata, DecodeRecord, dbn::Decoder},
    encode::{DbnEncodable, EncodeRecord},
};
use nautilus_core::UnixNanos;
use nautilus_databento::loader::DatabentoDataLoader;
use nautilus_model::{
    data::{Bar, BarType, TradeTick},
    enums::{AggressorSide, BookAction},
    identifiers::{InstrumentId, Symbol, TradeId, Venue, futures::FuturesYearDigits},
    instruments::Instrument,
    types::{Price, Quantity},
};
use rstest::{fixture, rstest};
use tempfile::NamedTempFile;
use ustr::Ustr;

use crate::common::{publishers_path, test_data_path, write_dbn_records};

fn mbo_record(action: c_char, flags: u8, sequence: u32) -> dbn::MboMsg {
    let ts_event = 1_609_160_400_000_000_000;

    dbn::MboMsg {
        hd: dbn::RecordHeader::new::<dbn::MboMsg>(dbn::rtype::MBO, 1, 1, ts_event),
        order_id: 42,
        price: 4_800_250_000_000,
        size: 2,
        flags: dbn::FlagSet::new(flags),
        channel_id: 1,
        action,
        side: b'A' as c_char,
        ts_recv: ts_event,
        ts_in_delta: 0,
        sequence,
    }
}

fn write_mbo_records(records: &[dbn::MboMsg]) -> NamedTempFile {
    let metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Mbo))
        .start(0)
        .stype_in(Some(dbn::SType::InstrumentId))
        .stype_out(dbn::SType::InstrumentId)
        .build();
    write_dbn_records(&metadata, records)
}

#[fixture]
fn loader() -> DatabentoDataLoader {
    let mut loader = DatabentoDataLoader::new(Some(publishers_path())).unwrap();
    // ES futures test data uses precision 2 (USD cents)
    loader.set_price_precision(Symbol::from("ESM4"), 2);
    loader
}

#[fixture]
fn loader_without_seed() -> DatabentoDataLoader {
    DatabentoDataLoader::new(Some(publishers_path())).unwrap()
}

#[rstest]
fn test_set_dataset_venue_mapping(mut loader: DatabentoDataLoader) {
    let dataset = Ustr::from("EQUS.PLUS");
    let venue = Venue::from("XNAS");
    loader.set_dataset_for_venue(dataset, venue);

    let result = loader.get_dataset_for_venue(&venue).unwrap();
    assert_eq!(*result, dataset);
}

#[rstest]
fn test_default_venue_dataset_mappings(loader: DatabentoDataLoader) {
    let xcme = Venue::XCME();
    let result = loader.get_dataset_for_venue(&xcme).unwrap();
    assert_eq!(*result, Ustr::from("GLBX.MDP3"));

    let xcbo = Venue::from("XCBO");
    let result = loader.get_dataset_for_venue(&xcbo).unwrap();
    assert_eq!(*result, Ustr::from("OPRA.PILLAR"));

    let equs = Venue::from("EQUS");
    let result = loader.get_dataset_for_venue(&equs).unwrap();
    assert_eq!(*result, Ustr::from("EQUS.MINI"));
}

#[rstest]
fn test_load_instruments_populates_price_precisions_cache(
    mut loader_without_seed: DatabentoDataLoader,
) {
    let path = test_data_path().join("test_data.definition.equity.dbn.zst");
    let preexisting = Symbol::from("ESM4");
    loader_without_seed.set_price_precision(preexisting, 2);

    let instruments = loader_without_seed
        .load_instruments(&path, false, false, None)
        .unwrap();

    assert_eq!(instruments.len(), 2);
    assert_eq!(
        loader_without_seed.get_price_precisions().get(&preexisting),
        Some(&2),
        "pre-existing cached precision should survive loading unrelated definitions",
    );

    for instrument in &instruments {
        let symbol = instrument.id().symbol;
        assert_eq!(
            loader_without_seed.get_price_precisions().get(&symbol),
            Some(&instrument.price_precision()),
            "cache missing or mismatched entry for {symbol}",
        );
    }
}

#[rstest]
fn test_read_records_errors_when_precision_unresolvable(loader_without_seed: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.mbo.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let result = loader_without_seed.load_order_book_deltas(&path, Some(instrument_id), None);

    let err = result.expect_err("expected precision-resolution error");
    let err_msg = format!("{err}");
    assert!(
        err_msg.contains("Could not resolve `price_precision`"),
        "unexpected error message: {err_msg}",
    );
    assert!(
        err_msg.contains("ESM4.GLBX"),
        "error should name the instrument: {err_msg}",
    );
}

#[rstest]
fn test_set_price_precision_unblocks_reads(mut loader_without_seed: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.mbo.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    assert!(
        loader_without_seed
            .load_order_book_deltas(&path, Some(instrument_id), None)
            .is_err()
    );

    loader_without_seed.set_price_precision(Symbol::from("ESM4"), 2);

    let deltas = loader_without_seed
        .load_order_book_deltas(&path, Some(instrument_id), None)
        .unwrap();
    assert_eq!(deltas.len(), 2);
}

#[rstest]
fn test_explicit_price_precision_overrides_cache(mut loader_without_seed: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.mbp-1.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    loader_without_seed.set_price_precision(Symbol::from("ESM4"), 5);

    let explicit = loader_without_seed
        .load_quotes(&path, Some(instrument_id), Some(2))
        .unwrap();
    let cached = loader_without_seed
        .load_quotes(&path, Some(instrument_id), None)
        .unwrap();

    assert_eq!(explicit[0].bid_price.precision, 2);
    assert_eq!(explicit[0].bid_price, Price::from("3720.25"));
    assert_eq!(cached[0].bid_price.precision, 5);
    assert_eq!(cached[0].bid_price, Price::from("3720.25000"));
}

#[rstest]
fn test_load_order_book_deltas(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.mbo.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let deltas = loader
        .load_order_book_deltas(&path, Some(instrument_id), None)
        .unwrap();

    assert_eq!(deltas.len(), 2);
}

#[rstest]
fn test_read_order_book_deltas_streams_without_collecting(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.mbo.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let count = loader
        .read_order_book_deltas(&path, Some(instrument_id), None)
        .unwrap()
        .map(|result| result.map(|_| 1_usize))
        .sum::<anyhow::Result<usize>>()
        .unwrap();

    assert_eq!(count, 2);
}

#[rstest]
#[case::standalone(false)]
#[case::legacy_inline(true)]
fn test_load_order_book_deltas_preserves_event_boundary(
    loader: DatabentoDataLoader,
    #[case] inline_last: bool,
) {
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let last = dbn::flags::LAST;
    let mut records = vec![mbo_record(
        b'C' as c_char,
        if inline_last { last } else { 0 },
        1,
    )];

    if !inline_last {
        records.push(mbo_record(b'N' as c_char, last, 2));
    }

    let file = write_mbo_records(&records);

    let deltas = loader
        .load_order_book_deltas(file.path(), Some(instrument_id), Some(2))
        .unwrap();

    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].instrument_id, instrument_id);
    assert_eq!(deltas[0].action, BookAction::Delete);
    assert_eq!(deltas[0].order.order_id, 42);
    assert_eq!(deltas[0].flags, last);
    assert_eq!(deltas[0].sequence, 1);
}

#[rstest]
fn test_load_order_book_deltas_splits_iceberg_refill(loader: DatabentoDataLoader) {
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let last = dbn::flags::LAST;
    let records = vec![
        mbo_record(b'A' as c_char, last, 1),
        mbo_record(b'F' as c_char, 0, 2),
        mbo_record(b'M' as c_char, 0, 3),
        mbo_record(b'N' as c_char, last, 4),
    ];
    let file = write_mbo_records(&records);

    let deltas = loader
        .load_order_book_deltas(file.path(), Some(instrument_id), Some(2))
        .unwrap();

    let summary: Vec<_> = deltas.iter().map(|d| (d.action, d.flags)).collect();

    assert_eq!(
        summary,
        vec![
            (BookAction::Add, last),
            (BookAction::Delete, 0),
            (BookAction::Add, last)
        ]
    );
}

#[rstest]
fn test_read_order_book_deltas_drains_before_terminal_error(loader: DatabentoDataLoader) {
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let file = write_mbo_records(&[mbo_record(b'C' as c_char, 0, 1)]);
    OpenOptions::new()
        .append(true)
        .open(file.path())
        .unwrap()
        .write_all(&[0; 8])
        .unwrap();
    let mut deltas = loader
        .read_order_book_deltas(file.path(), Some(instrument_id), Some(2))
        .unwrap();

    let delta = deltas.next().unwrap().unwrap();
    let error = deltas
        .next()
        .unwrap()
        .expect_err("expected trailing decode error");
    let end = deltas.next();

    assert_eq!(delta.instrument_id, instrument_id);
    assert_eq!(delta.order.order_id, 42);
    assert_eq!(delta.flags, 0);
    assert!(format!("{error}").contains("Stream advance error"));
    assert!(end.is_none());
}

#[rstest]
fn test_load_order_book_depth(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.mbp-10.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let depths = loader
        .load_order_book_depth(&path, Some(instrument_id), None)
        .unwrap();

    assert_eq!(depths.len(), 2);
}

#[rstest]
fn test_load_quotes(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.mbp-1.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let quotes = loader
        .load_quotes(&path, Some(instrument_id), None)
        .unwrap();

    assert_eq!(quotes.len(), 2);
}

#[rstest]
#[case(test_data_path().join("test_data.bbo-1s.dbn.zst"))]
#[case(test_data_path().join("test_data.bbo-1m.dbn.zst"))]
fn test_load_bbo_quotes(loader: DatabentoDataLoader, #[case] path: PathBuf) {
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let quotes = loader
        .load_bbo_quotes(&path, Some(instrument_id), None)
        .unwrap();

    assert_eq!(quotes.len(), 4);
}

#[rstest]
fn test_load_cmbp_quotes(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.cmbp-1.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let quotes = loader
        .load_cmbp_quotes(&path, Some(instrument_id), None)
        .unwrap();

    assert_eq!(quotes.len(), 2);

    let first_quote = &quotes[0];
    assert_eq!(first_quote.instrument_id, instrument_id);
    assert_eq!(first_quote.bid_price, Price::from("3720.25"));
    assert_eq!(first_quote.ask_price, Price::from("3720.50"));
    assert_eq!(first_quote.bid_size, Quantity::from(24));
    assert_eq!(first_quote.ask_size, Quantity::from(11));
    assert_eq!(first_quote.ts_event, 1_609_160_400_006_136_329);
    assert_eq!(first_quote.ts_init, 1_609_160_400_006_136_329);
}

#[rstest]
fn test_load_cbbo_quotes(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.cbbo-1s.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let quotes = loader
        .load_cbbo_quotes(&path, Some(instrument_id), None)
        .unwrap();

    assert_eq!(quotes.len(), 2);

    let first_quote = &quotes[0];
    assert_eq!(first_quote.instrument_id, instrument_id);
    assert_eq!(first_quote.bid_price, Price::from("3720.25"));
    assert_eq!(first_quote.ask_price, Price::from("3720.50"));
    assert_eq!(first_quote.bid_size, Quantity::from(24));
    assert_eq!(first_quote.ask_size, Quantity::from(11));
    assert_eq!(first_quote.ts_event, 1_609_160_400_006_136_329);
    assert_eq!(first_quote.ts_init, 1_609_160_400_006_136_329);
}

#[rstest]
#[case(1, "ESH1.GLBX")]
#[case(2, "ESH21.GLBX")]
fn test_load_cbbo_quotes_resolves_instrument_id(
    loader: DatabentoDataLoader,
    #[case] digits: u8,
    #[case] expected: InstrumentId,
) {
    let loader = loader.with_futures_year_digits(digits.try_into().unwrap());
    let path = test_data_path().join("test_data.cbbo-1s.dbn.zst");
    let quotes = loader.load_cbbo_quotes(&path, None, Some(2)).unwrap();

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0].instrument_id, expected);
    assert_eq!(quotes[1].instrument_id, expected);
    assert_eq!(quotes[0].bid_price, Price::from("3720.25"));
    assert_eq!(quotes[0].ask_price, Price::from("3720.50"));
    assert_eq!(quotes[0].bid_size, Quantity::from(24));
    assert_eq!(quotes[0].ask_size, Quantity::from(11));
    assert_eq!(quotes[0].ts_event, 1_609_160_400_006_136_329);
    assert_eq!(quotes[0].ts_init, 1_609_160_400_006_136_329);
}

#[rstest]
fn test_load_tcbbo_trades_rejects_cbbo_fixture(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.cbbo-1s.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let result = loader.load_tcbbo_trades(&path, Some(instrument_id), None);

    assert!(result.is_err());
}

#[rstest]
#[case::tbbo("test_data.tbbo.dbn.zst", DatabentoDataLoader::load_tbbo_trades)]
#[case::trades("test_data.trades.dbn.zst", DatabentoDataLoader::load_trades)]
fn test_load_trades(
    loader: DatabentoDataLoader,
    #[case] filename: &str,
    #[case] load: impl FnOnce(
        &DatabentoDataLoader,
        &Path,
        Option<InstrumentId>,
        Option<u8>,
    ) -> anyhow::Result<Vec<TradeTick>>,
) {
    let path = test_data_path().join(filename);
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let trades = load(&loader, &path, Some(instrument_id), None).unwrap();
    let price = Price::from("3720.25");

    let expected = [
        (5, "1170380", 1_609_160_400_099_150_057),
        (21, "1170414", 1_609_160_400_108_142_648),
    ]
    .map(|(size, trade_id, timestamp)| {
        let size = Quantity::from(size);
        let trade_id = TradeId::new(trade_id);
        let timestamp = UnixNanos::from(timestamp);

        TradeTick::new(
            instrument_id,
            price,
            size,
            AggressorSide::Sell,
            trade_id,
            timestamp,
            timestamp,
        )
    });

    assert_eq!(trades, expected);

    for trade in &trades {
        assert_eq!(trade.price.precision, 2);
        assert_eq!(trade.size.precision, 0);
    }
}

#[rstest]
#[case::hour(
    "test_data.ohlcv-1h.dbn.zst",
    "ESM4.GLBX-1-HOUR-LAST-EXTERNAL",
    [
        (["372025.00", "372350.00", "372025.00", "372225.00"], 9_385, 1_609_164_000_000_000_000),
        (["372225.00", "372450.00", "371600.00", "371950.00"], 112_698, 1_609_167_600_000_000_000),
    ],
)]
#[case::minute(
    "test_data.ohlcv-1m.dbn.zst",
    "ESM4.GLBX-1-MINUTE-LAST-EXTERNAL",
    [
        (["372025.00", "372150.00", "372025.00", "372100.00"], 353, 1_609_160_460_000_000_000),
        (["372100.00", "372150.00", "372100.00", "372150.00"], 152, 1_609_160_520_000_000_000),
    ],
)]
#[case::second(
    "test_data.ohlcv-1s.dbn.zst",
    "ESM4.GLBX-1-SECOND-LAST-EXTERNAL",
    [
        (["372025.00", "372050.00", "372025.00", "372050.00"], 57, 1_609_160_401_000_000_000),
        (["372050.00", "372050.00", "372050.00", "372050.00"], 13, 1_609_160_402_000_000_000),
    ],
)]
fn test_load_bars(
    loader: DatabentoDataLoader,
    #[case] filename: &str,
    #[case] bar_type: &str,
    #[case] records: [([&str; 4], u64, u64); 2],
) {
    let path = test_data_path().join(filename);
    let bar_type = BarType::from(bar_type);
    let instrument_id = bar_type.instrument_id();
    let bars = loader
        .load_bars(&path, Some(instrument_id), None, None)
        .unwrap();

    let expected = records.map(|(ohlc, volume, timestamp)| {
        let [open, high, low, close] = ohlc.map(Price::from);
        let volume = Quantity::from(volume);
        let timestamp = UnixNanos::from(timestamp);

        Bar::new(
            bar_type, open, high, low, close, volume, timestamp, timestamp,
        )
    });

    assert_eq!(bars, expected);

    for bar in &bars {
        let precisions = [
            bar.open.precision,
            bar.high.precision,
            bar.low.precision,
            bar.close.precision,
        ];

        assert_eq!(precisions, [2; 4]);
        assert_eq!(bar.volume.precision, 0);
    }
}

#[rstest]
fn test_load_bars_empty_daily_file(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.ohlcv-1d.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let bars = loader
        .load_bars(&path, Some(instrument_id), None, None)
        .unwrap();

    assert!(bars.is_empty());
}

#[rstest]
fn test_load_bars_timestamp_on_close(loader: DatabentoDataLoader) {
    const ONE_SECOND_NS: u64 = 1_000_000_000;

    let path = test_data_path().join("test_data.ohlcv-1s.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let bars_close = loader
        .load_bars(&path, Some(instrument_id), None, Some(true))
        .unwrap();
    let bars_open = loader
        .load_bars(&path, Some(instrument_id), None, Some(false))
        .unwrap();

    assert_eq!(bars_close.len(), 2);
    assert_eq!(bars_open.len(), 2);

    for (bar_close, bar_open) in bars_close.iter().zip(&bars_open) {
        assert_eq!(bar_close.open, bar_open.open);
        assert_eq!(bar_close.high, bar_open.high);
        assert_eq!(bar_close.low, bar_open.low);
        assert_eq!(bar_close.close, bar_open.close);
        assert_eq!(bar_close.volume, bar_open.volume);
        assert_eq!(bar_close.ts_event, bar_close.ts_init);
        assert_eq!(bar_open.ts_init, bar_close.ts_init);
        assert_eq!(
            bar_open.ts_event.as_u64() + ONE_SECOND_NS,
            bar_close.ts_event.as_u64()
        );
    }
}

#[rstest]
fn test_load_status_records(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.status.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let statuses = loader
        .load_status_records::<dbn::StatusMsg>(&path, Some(instrument_id))
        .unwrap()
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();

    assert_eq!(statuses.len(), 4);

    let first = &statuses[0];
    assert_eq!(first.instrument_id, instrument_id);
    assert_eq!(first.ts_event.as_u64(), 1_609_110_000_000_000_000);
    assert_eq!(first.ts_init.as_u64(), 1_609_113_600_000_000_000);
}

#[rstest]
fn test_read_imbalance_records(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.imbalance.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let imbalances = loader
        .read_imbalance_records::<dbn::ImbalanceMsg>(&path, Some(instrument_id), None)
        .unwrap()
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();

    assert_eq!(imbalances.len(), 2);

    let first = &imbalances[0];
    assert_eq!(first.instrument_id, instrument_id);
    assert_eq!(first.ref_price, Price::from("229.43"));
    assert_eq!(first.total_imbalance_qty, Quantity::from(2000));
    assert!(first.ts_event.as_u64() > 0);
    assert!(first.ts_recv.as_u64() > 0);
    assert!(first.ts_init.as_u64() > 0);
}

#[rstest]
fn test_read_statistics_records(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.statistics.dbn.zst");
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let statistics = loader
        .read_statistics_records::<dbn::StatMsg>(&path, Some(instrument_id), None)
        .unwrap()
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();

    assert_eq!(statistics.len(), 2);

    let first = &statistics[0];
    assert_eq!(first.instrument_id, instrument_id);
    assert_eq!(first.price, Some(Price::from("100.00")));
    assert_eq!(first.sequence, 2);
    assert!(first.ts_event.as_u64() > 0);
    assert!(first.ts_recv.as_u64() > 0);
    assert!(first.ts_init.as_u64() > 0);
}

#[rstest]
#[case("futures_contract", "ESU6", "ESU26.GLBX")]
#[case("futures_spread", "ESU6-ESM7", "ESU26-ESM27.GLBX")]
fn test_loader_defaults_to_two_digit_years(
    #[case] fixture: &str,
    #[case] raw: &str,
    #[case] expected: InstrumentId,
) {
    let path = test_data_path().join(format!("test_data.definition.{fixture}.dbn.zst"));
    let mut loader = DatabentoDataLoader::new(Some(publishers_path())).unwrap();
    let mut legacy = DatabentoDataLoader::new(Some(publishers_path()))
        .unwrap()
        .with_futures_year_digits(FuturesYearDigits::One);

    let instruments = loader.load_instruments(&path, false, false, None).unwrap();
    let legacy_instruments = legacy.load_instruments(&path, false, false, None).unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(legacy_instruments.len(), 1);
    assert_eq!(instruments[0].id(), expected);
    assert_eq!(instruments[0].raw_symbol(), Symbol::from(raw));
    assert_eq!(
        legacy_instruments[0].id(),
        InstrumentId::new(Symbol::from(raw), Venue::from("GLBX"))
    );
    assert_eq!(legacy_instruments[0].raw_symbol(), Symbol::from(raw));
}

#[rstest]
fn test_strict_loader_skips_glbx_definition_without_multiplier(
    mut loader_without_seed: DatabentoDataLoader,
) {
    let path = test_data_path().join("test_data.definition.futures_contract.dbn.zst");
    let mut decoder = Decoder::from_zstd_file(path).unwrap();
    let metadata = decoder.metadata().clone();
    let definition = decoder
        .decode_record::<InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();
    let mut missing_multiplier = definition.clone();
    missing_multiplier.unit_of_measure_qty = dbn::UNDEF_PRICE;
    missing_multiplier.exchange.fill(0);
    let replay = write_dbn_records(&metadata, &[missing_multiplier, definition]);

    let instruments = loader_without_seed
        .load_instruments(replay.path(), true, false, None)
        .unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(instruments[0].id(), InstrumentId::from("ESU26.XCME"));
    assert_eq!(instruments[0].multiplier(), Quantity::from(50));
}

#[rstest]
#[case(true, "BRK B.XNAS")]
#[case(false, "BRK.B.XNAS")]
fn test_loader_share_class_keeps_native_raw_symbol(
    #[case] share_class_space: bool,
    #[case] expected: InstrumentId,
) {
    let path = test_data_path().join("test_data.definition.equity.dbn.zst");
    let mut decoder = Decoder::from_zstd_file(&path).unwrap();
    let metadata = decoder.metadata().clone();
    let mut definition = decoder
        .decode_record::<dbn::InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();
    definition.raw_symbol = dbn::record::str_to_c_chars("BRK.B").unwrap();
    let replay = write_dbn_records(&metadata, &[definition]);
    let mut loader = DatabentoDataLoader::new(Some(publishers_path()))
        .unwrap()
        .with_share_class_space(share_class_space);

    let instruments = loader
        .load_instruments(replay.path(), false, false, None)
        .unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(instruments[0].id(), expected);
    assert_eq!(instruments[0].raw_symbol(), Symbol::from("BRK.B"));
}

#[rstest]
#[case("futures_contract", "ESU6", "ESU26.GLBX", "ESU36.GLBX")]
#[case("futures_spread", "ESU6-ESM7", "ESU26-ESM27.GLBX", "ESU36-ESM37.GLBX")]
fn test_loader_definition_year_is_scoped_to_record_date(
    mut loader_without_seed: DatabentoDataLoader,
    #[case] fixture: &str,
    #[case] raw: &str,
    #[case] expected: InstrumentId,
    #[case] inferred: InstrumentId,
) {
    let path = test_data_path().join(format!("test_data.definition.{fixture}.dbn.zst"));
    let mut decoder = Decoder::from_zstd_file(&path).unwrap();
    let metadata_source = decoder.metadata().clone();
    let mut definition = decoder
        .decode_record::<dbn::InstrumentDefMsg>()
        .unwrap()
        .unwrap()
        .clone();
    definition.ts_recv = "2028-01-01T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_nanosecond() as u64;
    let def_file = write_dbn_records(&metadata_source, &[definition.clone()]);

    let replayed = loader_without_seed
        .load_instruments(def_file.path(), false, false, None)
        .unwrap();
    assert_eq!(replayed[0].id(), expected);

    let mut day_one = dbn::BboMsg::default_for_schema(dbn::Schema::Bbo1S);
    day_one.hd.publisher_id = definition.hd.publisher_id;
    day_one.hd.instrument_id = definition.hd.instrument_id;
    day_one.hd.ts_event = definition.ts_recv;
    day_one.ts_recv = definition.ts_recv;
    day_one.levels[0].bid_px = 5_000_000_000_000;
    day_one.levels[0].ask_px = 5_000_250_000_000;
    day_one.levels[0].bid_sz = 10;
    day_one.levels[0].ask_sz = 12;

    let mut day_two = day_one.clone();
    day_two.hd.ts_event += 86_400_000_000_000;
    day_two.ts_recv += 86_400_000_000_000;

    let bbo_metadata = dbn::Metadata::builder()
        .dataset("GLBX.MDP3")
        .schema(Some(dbn::Schema::Bbo1S))
        .start(day_one.ts_recv)
        .stype_in(Some(dbn::SType::RawSymbol))
        .stype_out(dbn::SType::InstrumentId)
        .mappings(vec![dbn::SymbolMapping {
            raw_symbol: raw.to_string(),
            intervals: vec![dbn::MappingInterval {
                start_date: time::macros::date!(2028 - 01 - 01),
                end_date: time::macros::date!(2028 - 01 - 03),
                symbol: day_one.hd.instrument_id.to_string(),
            }],
        }])
        .build();
    let bbo_file = write_dbn_records(&bbo_metadata, &[day_one, day_two]);

    let quotes = loader_without_seed
        .load_bbo_quotes(bbo_file.path(), None, Some(2))
        .unwrap();

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0].instrument_id, expected);
    assert_eq!(quotes[1].instrument_id, inferred);
}

#[rstest]
fn test_loader_reads_records_with_ts_out(mut loader: DatabentoDataLoader) {
    fn rewrite_with_ts_out<T>(fixture: &str) -> NamedTempFile
    where
        T: dbn::v3::HasRType + dbn::RecordMut + Clone,
        dbn::WithTsOut<T>: DbnEncodable,
    {
        let path = test_data_path().join(fixture);
        let decoder = Decoder::from_zstd_file(path).unwrap();
        let mut metadata = decoder.metadata().clone();
        metadata.ts_out = true;
        let records = decoder.decode_records::<T>().unwrap();
        let mut replay = NamedTempFile::new().unwrap();
        let mut encoder = dbn::encode::dbn::Encoder::with_zstd(&mut replay, &metadata).unwrap();
        for record in records {
            encoder
                .encode_record(&dbn::WithTsOut::new(record, 1_609_160_400_000_000_001))
                .unwrap();
        }

        encoder.flush().unwrap();
        drop(encoder);
        replay
    }

    let instrument_id = Some(InstrumentId::from("ESM4.GLBX"));
    let definitions = "test_data.definition.equity.dbn.zst";
    let mbo = "test_data.mbo.dbn.zst";
    let trades = "test_data.trades.dbn.zst";
    let status = "test_data.status.dbn.zst";
    let imbalance = "test_data.imbalance.dbn.zst";
    let statistics = "test_data.statistics.dbn.zst";
    let options = "test_data.definition.option.dbn.zst";

    let mut load = |paths: [&Path; 7]| {
        let instruments = loader
            .load_instruments(paths[0], false, false, None)
            .unwrap();
        let deltas = loader
            .load_order_book_deltas(paths[1], instrument_id, None)
            .unwrap();
        let trades = loader.load_trades(paths[2], instrument_id, None).unwrap();
        let statuses = loader
            .load_status_records::<dbn::StatusMsg>(paths[3], instrument_id)
            .unwrap()
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();
        let imbalances = loader
            .read_imbalance_records::<dbn::ImbalanceMsg>(paths[4], instrument_id, None)
            .unwrap()
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();
        let statistics = loader
            .read_statistics_records::<dbn::StatMsg>(paths[5], instrument_id, None)
            .unwrap()
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();
        let options = loader
            .load_instruments(paths[6], false, false, None)
            .unwrap();

        (
            instruments,
            deltas,
            trades,
            statuses,
            imbalances,
            statistics,
            options,
        )
    };

    let replays = [
        rewrite_with_ts_out::<InstrumentDefMsg>(definitions),
        rewrite_with_ts_out::<dbn::MboMsg>(mbo),
        rewrite_with_ts_out::<dbn::TradeMsg>(trades),
        rewrite_with_ts_out::<dbn::StatusMsg>(status),
        rewrite_with_ts_out::<dbn::ImbalanceMsg>(imbalance),
        rewrite_with_ts_out::<dbn::StatMsg>(statistics),
        rewrite_with_ts_out::<InstrumentDefMsg>(options),
    ];

    let actual = load(std::array::from_fn(|i| replays[i].path()));
    let originals = [
        definitions,
        mbo,
        trades,
        status,
        imbalance,
        statistics,
        options,
    ]
    .map(|fixture| test_data_path().join(fixture));
    let expected = load(std::array::from_fn(|i| originals[i].as_path()));

    assert!(!expected.0.is_empty());
    assert!(!expected.1.is_empty());
    assert!(!expected.2.is_empty());
    assert!(!expected.3.is_empty());
    assert!(!expected.4.is_empty());
    assert!(!expected.5.is_empty());
    assert!(!expected.6.is_empty());
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
}

#[rstest]
fn test_read_records_ends_after_record_type_mismatch(loader: DatabentoDataLoader) {
    let path = test_data_path().join("test_data.trades.dbn.zst");
    let decoder = Decoder::from_zstd_file(path).unwrap();
    let metadata = decoder.metadata().clone();
    let trades = decoder.decode_records::<dbn::TradeMsg>().unwrap();
    let mut file = NamedTempFile::new().unwrap();
    let mut encoder = dbn::encode::dbn::Encoder::with_zstd(&mut file, &metadata).unwrap();
    encoder
        .encode_record(&mbo_record(b'C' as c_char, 0, 1))
        .unwrap();
    encoder.encode_record(&trades[0]).unwrap();
    encoder.flush().unwrap();
    drop(encoder);

    let mut records = loader
        .read_records::<dbn::TradeMsg>(
            file.path(),
            Some(InstrumentId::from("ESM4.GLBX")),
            None,
            true,
            None,
        )
        .unwrap();
    let error = records.next().unwrap().unwrap_err();

    assert!(error.to_string().contains("incorrect rtype"), "{error}");
    assert!(records.next().is_none());
}
