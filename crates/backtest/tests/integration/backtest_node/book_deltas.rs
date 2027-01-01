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

use std::{cell::RefCell, fmt::Debug, rc::Rc};

use nautilus_backtest::{
    config::{BacktestDataConfig, BacktestRunConfig},
    node::BacktestNode,
    result::BacktestResult,
};
use nautilus_common::{actor::DataActor, component::Component};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{
        Data, IndexPriceUpdate, MarkPriceUpdate, NautilusDataType, OptionGreekValues, OptionGreeks,
        OrderBookDelta, OrderBookDeltas,
        stubs::{
            quote_ethusdt_binance, stub_bar, stub_delta, stub_depth10, stub_instrument_close,
            stub_instrument_status, stub_trade_ethusdt_buy,
        },
    },
    enums::{BookAction, GreeksConvention, OrderSide, RecordFlag},
    identifiers::{InstrumentId, StrategyId},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    types::{Price, Quantity},
};
use nautilus_persistence::{
    backend::parquet::catalog::ParquetDataCatalog,
    catalog::{
        traits::{CatalogReader, CatalogWriter},
        types::CatalogQuery,
    },
    config::DataCatalogConfig,
};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::rstest;
use rust_decimal::Decimal;
use tempfile::TempDir;

use super::*;

struct BookDeltasRecorder {
    core: StrategyCore,
    instrument_id: InstrumentId,
    received: Rc<RefCell<Vec<OrderBookDeltas>>>,
    bid_price: Option<Price>,
}

impl BookDeltasRecorder {
    fn new(
        instrument_id: InstrumentId,
        received: Rc<RefCell<Vec<OrderBookDeltas>>>,
        bid_price: Option<Price>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("BOOK-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        Self {
            core: StrategyCore::new(config),
            instrument_id,
            received,
            bid_price,
        }
    }
}

nautilus_strategy!(BookDeltasRecorder);

impl Debug for BookDeltasRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BookDeltasRecorder)).finish()
    }
}

impl DataActor for BookDeltasRecorder {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_book_deltas(
            self.instrument_id,
            BookType::L2_MBP,
            None,
            None,
            false,
            None,
        );
        Ok(())
    }

    fn on_book_deltas(&mut self, deltas: &OrderBookDeltas) -> anyhow::Result<()> {
        self.received.borrow_mut().push(deltas.clone());

        if let Some(price) = self.bid_price.take() {
            let instrument_id = self.instrument_id;
            let order = self
                .order()
                .limit()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .price(price)
                .call();
            self.submit_order(order, None, None, None)?;
        }

        Ok(())
    }
}

// Writes each slice of deltas to its own catalog file
fn create_catalog_with_deltas(
    instrument: &InstrumentAny,
    files: &[&[OrderBookDelta]],
) -> (TempDir, String) {
    let temp_dir = TempDir::new().unwrap();
    let catalog_path = temp_dir.path().to_str().unwrap().to_string();
    let catalog = ParquetDataCatalog::builder()
        .uri(temp_dir.path())
        .build()
        .unwrap();

    catalog.write_instruments(vec![instrument.clone()]).unwrap();

    for deltas in files {
        catalog.write_to_parquet(deltas, None, None, None).unwrap();
    }

    (temp_dir, catalog_path)
}

fn deltas_run_config(data: BacktestDataConfig, chunk_size: Option<usize>) -> BacktestRunConfig {
    BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data])
        .maybe_chunk_size(chunk_size)
        .raise_exception(true)
        .build()
        .unwrap()
}

fn run_with_book_deltas_recorder(
    config: BacktestRunConfig,
    instrument_id: InstrumentId,
    bid_price: Option<Price>,
) -> (anyhow::Result<Vec<BacktestResult>>, Vec<OrderBookDeltas>) {
    let config_id = config.id().to_string();
    let received = Rc::new(RefCell::new(Vec::new()));
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    node.get_engine_mut(&config_id)
        .unwrap()
        .add_strategy(BookDeltasRecorder::new(
            instrument_id,
            Rc::clone(&received),
            bid_price,
        ))
        .unwrap();

    let results = node.run();
    let received = received.borrow().clone();
    (results, received)
}

type BookDeltasCallback = (Vec<OrderBookDelta>, u8, u64, UnixNanos, UnixNanos);

// Lists every field because `OrderBookDeltas` equality compares only instrument and sequence
fn book_deltas_callbacks(received: &[OrderBookDeltas]) -> Vec<BookDeltasCallback> {
    received
        .iter()
        .map(|deltas| {
            (
                deltas.deltas.clone(),
                deltas.flags,
                deltas.sequence,
                deltas.ts_event,
                deltas.ts_init,
            )
        })
        .collect()
}

// Expects each group to carry the metadata of its closing delta
fn expected_book_deltas_callbacks(groups: &[Vec<OrderBookDelta>]) -> Vec<BookDeltasCallback> {
    groups
        .iter()
        .map(|group| {
            let last = group.last().unwrap();

            (
                group.clone(),
                last.flags,
                last.sequence,
                last.ts_event,
                last.ts_init,
            )
        })
        .collect()
}

// Writes a complete event at 1s followed by a delta at 2s that no `F_LAST` delta closes
fn unterminated_book_data(instrument: &InstrumentAny) -> (TempDir, BacktestDataConfig) {
    let instrument_id = instrument.id();

    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            RecordFlag::F_LAST as u8,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            0,
            2,
            2_000_000_000,
        ),
    ];

    let (temp_dir, catalog_path) = create_catalog_with_deltas(instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .build()
        .unwrap();
    (temp_dir, data)
}

fn unterminated_book_data_error(instrument_id: InstrumentId) -> String {
    format!(
        "Order book deltas end without an `F_LAST` delta for {instrument_id} \
         (1 pending, ts_init 2000000000 to 2000000000); \
         set `batch_deltas` to false to replay individual deltas"
    )
}

#[rstest]
#[case::batched_oneshot(true, None)]
#[case::batched_streaming_single(true, Some(1))]
#[case::batched_streaming_pairs(true, Some(2))]
#[case::individual_oneshot(false, None)]
#[case::individual_streaming(false, Some(1))]
fn test_run_replays_book_deltas_per_batching_setting(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] batch_deltas: bool,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;

    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Update,
            OrderSide::Buy,
            "1000.00",
            0,
            3,
            2_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "999.90",
            last,
            4,
            2_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.20",
            last,
            5,
            2_000_000_000,
        ),
    ];

    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(batch_deltas)
        .build()
        .unwrap();

    let (results, received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    // The two events sharing a timestamp stay separate when batched
    let groups: Vec<Vec<OrderBookDelta>> = if batch_deltas {
        vec![
            deltas[0..2].to_vec(),
            deltas[2..4].to_vec(),
            deltas[4..].to_vec(),
        ]
    } else {
        deltas.iter().map(|delta| vec![*delta]).collect()
    };

    assert_eq!(results.unwrap()[0].iterations, groups.len());
    assert_eq!(
        book_deltas_callbacks(&received),
        expected_book_deltas_callbacks(&groups)
    );
}

#[rstest]
#[case::inferred_from_book(None, &[(2_500, "0.05")])]
#[case::definition_before_book(Some(1_250), &[(2_000, "0.05"), (2_500, "0.05")])]
fn test_catalog_versioned_instruments_with_book_replay(
    instrument_versions: [InstrumentAny; 2],
    #[values(None, Some(1))] chunk_size: Option<usize>,
    #[case] start: Option<u64>,
    #[case] expected: &[(u64, &str)],
) {
    let [instrument, updated] = instrument_versions;
    let instrument_id = instrument.id();

    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_250,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            RecordFlag::F_LAST as u8,
            2,
            2_500,
        ),
    ];

    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    ParquetDataCatalog::builder()
        .uri(&catalog_path)
        .build()
        .unwrap()
        .write_instruments(vec![updated])
        .unwrap();
    let mut data = vec![catalog_data_config(
        &catalog_path,
        instrument_id,
        NautilusDataType::OrderBookDelta,
        None,
    )];

    if start.is_some() {
        data.push(catalog_data_config(
            &catalog_path,
            instrument_id,
            NautilusDataType::Instrument,
            None,
        ));
    }

    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(data)
        .maybe_chunk_size(chunk_size)
        .maybe_start(start.map(UnixNanos::from))
        .raise_exception(true)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();
    node.build().unwrap();
    let engine = node.get_engine_mut(&config_id).unwrap();
    let observed = observe_price_increments(engine, instrument_id);

    let results = node.run().unwrap();

    assert_eq!(
        results[0].backtest_start,
        Some(start.unwrap_or(2_500).into())
    );
    assert_eq!(
        observed.borrow().as_slice(),
        expected
            .iter()
            .map(|&(ts, increment)| (ts, Price::from(increment)))
            .collect::<Vec<_>>(),
    );
}

#[rstest]
#[case::file_tables_oneshot(false, None)]
#[case::file_tables_streaming(false, Some(1))]
#[case::directory_tables_oneshot(true, None)]
#[case::directory_tables_streaming(true, Some(1))]
fn test_run_batches_book_deltas_spanning_catalog_files(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] optimize_file_loading: bool,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let opening = book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Buy,
        "1000.00",
        0,
        1,
        1_000_000_000,
    );
    let closing = book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Sell,
        "1000.10",
        RecordFlag::F_LAST as u8,
        2,
        2_000_000_000,
    );
    let (_temp_dir, catalog_path) =
        create_catalog_with_deltas(&instrument, &[&[opening], &[closing]]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .optimize_file_loading(optimize_file_loading)
        .build()
        .unwrap();

    let (results, received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    assert_eq!(results.unwrap()[0].iterations, 1);
    assert_eq!(
        book_deltas_callbacks(&received),
        expected_book_deltas_callbacks(&[vec![opening, closing]])
    );
}

#[rstest]
#[case::oneshot(None)]
#[case::streaming(Some(1))]
fn test_run_rejects_book_deltas_left_without_f_last(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let (_temp_dir, data) = unterminated_book_data(&instrument);

    let (results, _received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    assert_eq!(
        results.unwrap_err().to_string(),
        unterminated_book_data_error(instrument_id)
    );
}

#[rstest]
#[case::raised(true)]
#[case::suppressed(false)]
fn test_run_streaming_ends_engine_when_a_later_chunk_fails_to_load(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] raise_exception: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();

    // The first event replays in its own chunk before the unterminated tail fails the query
    let (_temp_dir, data) = unterminated_book_data(&instrument);
    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data])
        .chunk_size(1)
        .raise_exception(raise_exception)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    let outcome = node
        .run()
        .map(|results| results.len())
        .map_err(|e| e.to_string());

    // A suppressed failure omits the result, and a raised one surfaces the load error
    let engine = node.get_engine(&config_id).unwrap();

    let expected_outcome = if raise_exception {
        Err(unterminated_book_data_error(instrument_id))
    } else {
        Ok(0)
    };

    assert_eq!(outcome, expected_outcome);
    assert_eq!(engine.iteration(), 1);
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert!(engine.get_result().run_finished.is_some());
}

#[rstest]
fn test_run_streaming_leaves_engine_unstarted_when_the_first_chunk_fails_to_load(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();

    // The unterminated tail fails the query while the first chunk is still filling
    let (_temp_dir, data) = unterminated_book_data(&instrument);
    let config = BacktestRunConfig::builder()
        .venues(vec![l2_venue_config()])
        .data(vec![data])
        .chunk_size(10)
        .raise_exception(true)
        .build()
        .unwrap();
    let config_id = config.id().to_string();
    let mut node = BacktestNode::new(vec![config]).unwrap();

    let result = node.run();

    let engine = node.get_engine(&config_id).unwrap();
    assert_eq!(
        result.unwrap_err().to_string(),
        unterminated_book_data_error(instrument_id)
    );
    assert_eq!(engine.iteration(), 0);
    assert!(engine.get_result().run_started.is_none());
    assert!(engine.get_result().run_finished.is_none());
}

#[rstest]
#[case::oneshot(None)]
#[case::streaming(Some(1))]
fn test_run_replays_deltas_without_f_last_when_unbatched(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] chunk_size: Option<usize>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();

    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            0,
            2,
            2_000_000_000,
        ),
    ];

    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(false)
        .build()
        .unwrap();

    let (results, received) =
        run_with_book_deltas_recorder(deltas_run_config(data, chunk_size), instrument_id, None);

    assert_eq!(results.unwrap()[0].iterations, 2);
    assert_eq!(
        book_deltas_callbacks(&received),
        expected_book_deltas_callbacks(&[vec![deltas[0]], vec![deltas[1]]])
    );
}

#[rstest]
#[case::batched(true, 0)]
#[case::individual(false, 1)]
fn test_run_batched_book_deltas_skip_intermediate_book_states(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] batch_deltas: bool,
    #[case] expected_positions: usize,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;

    // The second event briefly crosses the resting bid with an ask it removes in the same event
    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "999.90",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "999.95",
            0,
            3,
            2_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Delete,
            OrderSide::Sell,
            "999.95",
            last,
            4,
            2_000_000_000,
        ),
    ];

    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let data = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(batch_deltas)
        .build()
        .unwrap();

    let (results, _received) = run_with_book_deltas_recorder(
        deltas_run_config(data, None),
        instrument_id,
        Some(Price::from("1000.00")),
    );

    let results = results.unwrap();
    assert_eq!(results[0].total_orders, 1);
    assert_eq!(results[0].total_positions, expected_positions);
}

#[rstest]
fn test_load_data_config_batches_book_deltas(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;

    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.20",
            last,
            3,
            2_000_000_000,
        ),
    ];

    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .build()
        .unwrap();

    let data = BacktestNode::load_data_config(&config, None, None).unwrap();

    let batches: Vec<OrderBookDeltas> = data
        .into_iter()
        .map(|item| match item {
            Data::BookDeltas(deltas) => *deltas,
            other => panic!("expected `OrderBookDeltas`, was {other:?}"),
        })
        .collect();

    assert!(config.batch_deltas());
    assert_eq!(
        book_deltas_callbacks(&batches),
        expected_book_deltas_callbacks(&[deltas[0..2].to_vec(), deltas[2..].to_vec()])
    );
}

#[rstest]
fn test_load_data_config_returns_individual_book_deltas_when_unbatched(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let last = RecordFlag::F_LAST as u8;

    let deltas = [
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Buy,
            "1000.00",
            0,
            1,
            1_000_000_000,
        ),
        book_delta(
            instrument_id,
            BookAction::Add,
            OrderSide::Sell,
            "1000.10",
            last,
            2,
            1_000_000_000,
        ),
    ];

    let (_temp_dir, catalog_path) = create_catalog_with_deltas(&instrument, &[&deltas]);
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::OrderBookDelta)
        .catalog(DataCatalogConfig::new(catalog_path, None, None))
        .instrument_id(instrument_id)
        .batch_deltas(false)
        .build()
        .unwrap();

    let data = BacktestNode::load_data_config(&config, None, None).unwrap();

    let rows: Vec<OrderBookDelta> = data
        .into_iter()
        .map(|item| match item {
            Data::BookDelta(delta) => delta,
            other => panic!("expected `OrderBookDelta`, was {other:?}"),
        })
        .collect();

    assert_eq!(rows, deltas.to_vec());
}

#[rstest]
#[case::quotes(Data::Quote(quote_ethusdt_binance()))]
#[case::trades(Data::Trade(stub_trade_ethusdt_buy()))]
#[case::bars(Data::Bar(stub_bar()))]
#[case::deltas(Data::BookDelta(stub_delta()))]
#[case::depths(Data::BookDepth(Box::new(stub_depth10())))]
#[case::mark(Data::MarkPrice(MarkPriceUpdate::new(InstrumentId::from("ETHUSDT-PERP.BINANCE"), Price::from("1.23456"), 0.into(), 0.into())))]
#[case::index(Data::IndexPrice(IndexPriceUpdate::new(InstrumentId::from("ETHUSDT-PERP.BINANCE"), Price::from("2.34567"), 0.into(), 0.into())))]
#[case::funding(Data::FundingRate(FundingRateUpdate::new(InstrumentId::from("ETHUSDT-PERP.BINANCE"), Decimal::new(12345, 8), Some(480), Some(100.into()), 0.into(), 0.into())))]
#[case::greeks(Data::OptionGreeks(OptionGreeks {
    instrument_id: InstrumentId::from("OPTION.BINANCE"), convention: GreeksConvention::BlackScholes,
    greeks: OptionGreekValues { delta: 0.51, gamma: 0.012, vega: 1.25, theta: -0.75, rho: 0.03 },
    mark_iv: Some(0.63), bid_iv: Some(0.62), ask_iv: Some(0.64), underlying_price: Some(1234.5),
    open_interest: Some(789.0), ts_event: 0.into(), ts_init: 0.into(),
}))]
#[case::status(Data::InstrumentStatus(stub_instrument_status()))]
#[case::close(Data::InstrumentClose(stub_instrument_close()))]
#[case::instrument(Data::Instrument(Box::new(InstrumentAny::CryptoPerpetual(
    crypto_perpetual_ethusdt()
))))]
fn test_catalog_replay_rows_match_timestamp_aligned_batches(
    #[case] sample: Data,
    #[values(1, 2, 5)] chunk_size: usize,
) {
    let temp = TempDir::new().unwrap();
    let mut catalog = ParquetDataCatalog::builder()
        .uri(temp.path())
        .build()
        .unwrap();
    let data_type = NautilusDataType::from_data(&sample);
    let ts = 1_700_000_000_000_000_123_u64;

    let rows = (0..4)
        .map(|index| {
            let mut value = serde_json::to_value(&sample).unwrap();
            let payload = match &sample {
                Data::Instrument(_) => value["data"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap(),
                _ => &mut value,
            };

            payload["ts_event"] = serde_json::json!(ts - 20 - index);
            payload["ts_init"] = serde_json::json!(ts + index / 2);

            if matches!(sample, Data::BookDelta(_)) {
                payload["flags"] = serde_json::json!(RecordFlag::F_LAST as u8);
            }

            if matches!(sample, Data::BookDepth(_)) {
                value["type"] = serde_json::json!("OrderBookDepth");
            }

            serde_json::from_value::<Data>(value).unwrap()
        })
        .collect::<Vec<_>>();

    CatalogWriter::write_data(&mut catalog, &rows, None, None, None).unwrap();

    let bar_types = match &sample {
        Data::Bar(bar) => Some(vec![bar.bar_type.to_string()]),
        _ => None,
    };

    let config = BacktestDataConfig::builder()
        .data_type(data_type.clone())
        .instrument_id(sample.instrument_id())
        .maybe_bar_types(bar_types)
        .catalog(DataCatalogConfig::new(
            temp.path().to_string_lossy().to_string(),
            None,
            None,
        ))
        .batch_deltas(false)
        .build()
        .unwrap();
    let loaded = BacktestNode::load_data_config(&config, None, None).unwrap();
    let mut session = catalog
        .query_batch_session(&CatalogQuery::new(data_type), Some(chunk_size))
        .unwrap();
    let mut batched = Vec::new();
    while let Some(batch) = session.next_batch().unwrap() {
        batched.extend(batch.to_data_vec_for_compat());
    }

    let expected = rows
        .iter()
        .map(|row| serde_json::to_value(row).unwrap())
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
