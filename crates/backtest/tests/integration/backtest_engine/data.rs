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

use std::{cell::RefCell, rc::Rc};

use jiff::civil::{Time, Weekday};
use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
    modules::{CfdSwapModule, FXRolloverInterestModule, SimulationModuleHandle},
};
use nautilus_common::component::Component;
use nautilus_core::{UnixNanos, datetime::get_timezone};
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::{Data, DataBatch, QuoteTick, stubs::stub_custom_data},
    enums::{AccountType, BookType, OmsType},
    identifiers::{AccountId, ClientId, InstrumentId, Venue},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    types::{Money, Price, Quantity},
};
use rstest::rstest;

use super::*;

#[cfg(feature = "defi")]
mod defi {
    use std::{cell::RefCell, fmt::Debug, rc::Rc, sync::Arc};

    use nautilus_backtest::{config::BacktestEngineConfig, engine::BacktestEngine};
    use nautilus_common::{
        actor::{DataActor, DataActorCore, data_actor::DataActorConfig},
        nautilus_actor,
    };
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        defi::{
            AmmType, Block, Blockchain, Chain, DefiData, Dex, DexType, Pool, PoolIdentifier,
            PoolLiquidityUpdate, PoolLiquidityUpdateType, Token,
            data::block::BlockPosition,
            pool_analysis::{
                PoolSnapshot,
                snapshot::{PoolAnalytics, PoolState},
            },
            validation::validate_address,
        },
        identifiers::{ActorId, ClientId, InstrumentId},
    };
    use rstest::rstest;
    use ruint::aliases::U256;
    use ustr::Ustr;

    struct DefiBlockActor {
        core: DataActorCore,
        chain: Blockchain,
        received_blocks: Rc<RefCell<Vec<u64>>>,
    }

    impl DefiBlockActor {
        fn new(chain: Blockchain, received_blocks: Rc<RefCell<Vec<u64>>>) -> Self {
            let config = DataActorConfig {
                actor_id: Some(ActorId::from("DEFI-BLOCK-ACTOR-001")),
                ..Default::default()
            };

            Self {
                core: DataActorCore::new(config),
                chain,
                received_blocks,
            }
        }
    }

    nautilus_actor!(DefiBlockActor);

    impl Debug for DefiBlockActor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct(stringify!(DefiBlockActor)).finish()
        }
    }

    impl DataActor for DefiBlockActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_blocks(self.chain, None, None);
            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn on_block(&mut self, block: &Block) -> anyhow::Result<()> {
            self.received_blocks.borrow_mut().push(block.number);
            Ok(())
        }
    }

    struct DefiPoolActor {
        core: DataActorCore,
        instrument_id: InstrumentId,
    }

    impl DefiPoolActor {
        fn new(instrument_id: InstrumentId) -> Self {
            let config = DataActorConfig {
                actor_id: Some(ActorId::from("DEFI-POOL-ACTOR-001")),
                ..Default::default()
            };

            Self {
                core: DataActorCore::new(config),
                instrument_id,
            }
        }
    }

    nautilus_actor!(DefiPoolActor);

    impl Debug for DefiPoolActor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct(stringify!(DefiPoolActor)).finish()
        }
    }

    impl DataActor for DefiPoolActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_pool(self.instrument_id, None, None);
            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[rstest]
    fn test_run_routes_defi_blocks_to_actor_subscription() {
        let config = BacktestEngineConfig {
            bypass_logging: true,
            run_analysis: false,
            ..Default::default()
        };

        let mut engine = BacktestEngine::new(config).unwrap();
        let received_blocks = Rc::new(RefCell::new(Vec::new()));
        let actor = DefiBlockActor::new(Blockchain::Ethereum, Rc::clone(&received_blocks));
        engine.add_actor(actor).unwrap();

        let block_1 = Block::new(
            "0x1".to_string(),
            "0x0".to_string(),
            1,
            Ustr::from("miner"),
            30_000_000,
            21_000,
            UnixNanos::from(10),
            Some(Blockchain::Ethereum),
        );

        let block_2 = Block::new(
            "0x2".to_string(),
            "0x1".to_string(),
            2,
            Ustr::from("miner"),
            30_000_000,
            21_000,
            UnixNanos::from(20),
            Some(Blockchain::Ethereum),
        );

        engine
            .add_defi_data(
                vec![DefiData::Block(block_2), DefiData::Block(block_1)],
                None,
                true,
            )
            .unwrap();

        assert!(
            engine
                .kernel()
                .data_engine
                .borrow()
                .registered_clients()
                .contains(&ClientId::from("BACKTEST"))
        );

        engine.run(None, None, None, false).unwrap();

        assert_eq!(*received_blocks.borrow(), vec![1, 2]);
        assert_eq!(engine.kernel().data_engine.borrow().data_count(), 2);
    }

    #[rstest]
    fn test_run_replays_defi_pool_snapshot_and_events_into_profiler_state() {
        let config = BacktestEngineConfig {
            bypass_logging: true,
            run_analysis: false,
            ..Default::default()
        };

        let mut engine = BacktestEngine::new(config).unwrap();
        let pool = defi_pool();
        let instrument_id = pool.instrument_id;
        let snapshot = defi_pool_snapshot(instrument_id, 5, 0, 0);
        let mint = defi_liquidity_update(&pool, PoolLiquidityUpdateType::Mint, 6, 0, 0, 1_000);
        let owner = mint.owner;
        let burn = defi_liquidity_update(&pool, PoolLiquidityUpdateType::Burn, 6, 1, 0, 400);

        engine.add_actor(DefiPoolActor::new(instrument_id)).unwrap();
        engine
            .add_defi_data(
                vec![
                    DefiData::Block(defi_block(4, 1)),
                    DefiData::PoolLiquidityUpdate(burn),
                    DefiData::PoolSnapshot(snapshot),
                    DefiData::PoolLiquidityUpdate(mint),
                    DefiData::Pool(pool),
                ],
                None,
                true,
            )
            .unwrap();

        engine.run(None, None, None, false).unwrap();

        let cache = engine.kernel().cache.borrow();
        let profiler = cache
            .pool_profiler(&instrument_id)
            .expect("Pool profiler should be cached");
        let position = profiler
            .get_position(&owner, -10, 10)
            .expect("Position should be cached");

        assert!(profiler.is_initialized);
        assert_eq!(profiler.analytics.total_mints, 1);
        assert_eq!(profiler.analytics.total_burns, 1);
        assert_eq!(profiler.get_active_liquidity(), 600);
        assert_eq!(profiler.get_total_liquidity_from_active_positions(), 600);
        assert_eq!(position.liquidity, 600);
        assert_eq!(
            profiler.last_processed_event.as_ref().map(|pos| (
                pos.number,
                pos.transaction_index,
                pos.log_index
            )),
            Some((6, 1, 0))
        );
        assert_eq!(engine.iteration(), 5);
    }

    fn defi_pool() -> Pool {
        let chain = Arc::new(Chain::new(Blockchain::Base, 8453));

        let dex = Arc::new(Dex::new(
            (*chain).clone(),
            DexType::UniswapV3,
            "0x0000000000000000000000000000000000000fac",
            1,
            AmmType::CLAMM,
            "PoolCreated",
            "Swap",
            "Mint",
            "Burn",
            "Collect",
        ));

        let token0 = Token::new(
            Arc::clone(&chain),
            validate_address("0x0000000000000000000000000000000000000001").unwrap(),
            "USD Coin".to_string(),
            "USDC".to_string(),
            6,
        );

        let token1 = Token::new(
            Arc::clone(&chain),
            validate_address("0x0000000000000000000000000000000000000002").unwrap(),
            "Wrapped Ether".to_string(),
            "WETH".to_string(),
            18,
        );

        let pool_address = validate_address("0x0000000000000000000000000000000000000003").unwrap();

        Pool::new(
            chain,
            dex,
            pool_address,
            PoolIdentifier::from_address(pool_address),
            1,
            token0,
            token1,
            Some(500),
            Some(10),
            UnixNanos::from(2),
        )
    }

    fn defi_block(number: u64, timestamp: u64) -> Block {
        Block::new(
            format!("0x{number:064x}"),
            "0x0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            number,
            Ustr::from("miner"),
            30_000_000,
            21_000,
            UnixNanos::from(timestamp),
            Some(Blockchain::Base),
        )
    }

    fn defi_pool_snapshot(
        instrument_id: InstrumentId,
        block: u64,
        transaction_index: u32,
        log_index: u32,
    ) -> PoolSnapshot {
        PoolSnapshot::new(
            instrument_id,
            PoolState::default(),
            Vec::new(),
            Vec::new(),
            PoolAnalytics::default(),
            defi_block_position(block, transaction_index, log_index),
            UnixNanos::from(20),
            UnixNanos::from(20),
        )
    }

    fn defi_liquidity_update(
        pool: &Pool,
        kind: PoolLiquidityUpdateType,
        block: u64,
        transaction_index: u32,
        log_index: u32,
        liquidity: u128,
    ) -> PoolLiquidityUpdate {
        PoolLiquidityUpdate::new(
            pool.chain.clone(),
            pool.dex.clone(),
            pool.instrument_id,
            pool.pool_identifier,
            kind,
            block,
            defi_transaction_hash(block, transaction_index, log_index),
            transaction_index,
            log_index,
            None,
            validate_address("0x0000000000000000000000000000000000000004").unwrap(),
            liquidity,
            U256::ZERO,
            U256::ZERO,
            -10,
            10,
            UnixNanos::from(30),
            UnixNanos::from(30),
        )
    }

    fn defi_block_position(block: u64, transaction_index: u32, log_index: u32) -> BlockPosition {
        BlockPosition::new(
            block,
            defi_transaction_hash(block, transaction_index, log_index),
            transaction_index,
            log_index,
        )
    }

    fn defi_transaction_hash(block: u64, transaction_index: u32, log_index: u32) -> String {
        format!(
            "0x{block:016x}{transaction_index:08x}{log_index:08x}{:032x}",
            0
        )
    }
}

#[rstest]
fn test_add_custom_data_bypasses_market_setup_and_replays_in_order(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let config = BacktestEngineConfig {
        bypass_logging: true,
        run_analysis: false,
        ..Default::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();
    let first = stub_custom_data(2, 2, None, None);
    let second = stub_custom_data(1, 1, None, None);
    let unscoped_data_type = first.data_type.clone();
    // DataType identifiers scope catalog paths, not messaging topics.
    let instrument_id = crypto_perpetual_ethusdt.id();
    let third = stub_custom_data(4, 4, None, Some(instrument_id.to_string()));
    let fourth = stub_custom_data(3, 3, None, Some(instrument_id.to_string()));
    let received = Rc::new(RefCell::new(Vec::new()));

    engine
        .add_actor(CustomDataRecorder::new(
            unscoped_data_type,
            Rc::clone(&received),
        ))
        .unwrap();
    engine
        .add_data(
            vec![Data::Custom(first), Data::Custom(second)],
            None,
            true,
            true,
        )
        .unwrap();
    engine
        .add_data(
            vec![Data::Custom(third), Data::Custom(fourth)],
            None,
            true,
            true,
        )
        .unwrap();

    assert!(
        engine
            .kernel()
            .data_engine
            .borrow()
            .registered_clients()
            .is_empty()
    );

    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let data_count_before_run = engine.kernel().data_engine.borrow().data_count();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(*received.borrow(), vec![1, 2, 3, 4]);
    assert_eq!(engine.get_result().iterations, 4);
    assert_eq!(
        engine.kernel().data_engine.borrow().data_count(),
        data_count_before_run + 4
    );
    engine.dispose();
}

#[rstest]
fn test_run_with_empty_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let result = engine.run(None, None, None, false);
    assert!(result.is_ok());

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 0);
    assert_eq!(bt_result.total_orders, 0);
}

#[rstest]
fn test_run_with_empty_data_and_new_york_cfd_swap_rollover() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .modules(vec![SimulationModuleHandle::new(
            CfdSwapModule::new_with_time_zone(
                vec![],
                Time::constant(17, 0, 0, 0),
                Weekday::Wednesday,
                get_timezone("America/New_York").unwrap(),
            ),
        )])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    engine.run(None, None, None, false).unwrap();
}

#[rstest]
fn test_run_with_empty_data_and_fx_rollover() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .modules(vec![SimulationModuleHandle::new(
            FXRolloverInterestModule::new(vec![]),
        )])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    engine.run(None, None, None, false).unwrap();
}

#[rstest]
fn test_run_with_empty_data_does_not_advance_recurring_timer() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let fired = Rc::new(Cell::new(0));
    engine
        .add_actor(RecurringTimerShutdownActor::new(Rc::clone(&fired)))
        .unwrap();

    let start = UnixNanos::from(10_000_000_000_u64);
    engine.run(Some(start), None, None, false).unwrap();

    assert_eq!(fired.get(), 0);
    assert_eq!(engine.kernel().clock.borrow().timestamp_ns(), start);
}

#[rstest]
fn test_add_data_reregisters_deregistered_venue_on_next_batch() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let first = InstrumentId::from("A.FIRST");
    let second = InstrumentId::from("B.SECOND");
    let first_client = ClientId::from("FIRST");
    let second_client = ClientId::from("SECOND");
    let data = vec![
        quote(first, "11.00", "11.10", 1),
        quote(second, "20.00", "20.10", 2),
    ];
    engine.add_data(data, None, false, true).unwrap();
    engine
        .kernel()
        .data_engine
        .borrow_mut()
        .deregister_client(&second_client);

    let data = vec![quote(second, "21.00", "21.10", 3)];
    engine.add_data(data, None, false, true).unwrap();

    let clients = engine.kernel().data_engine.borrow().registered_clients();
    assert_eq!(clients, [first_client, second_client]);
}

#[rstest]
fn test_add_existing_clients_while_data_engine_is_borrowed() {
    let mut engine = create_engine();
    let client_id = ClientId::from("CUSTOM");
    let venue = Venue::from("BINANCE");
    engine.add_data_client_if_not_exists(client_id);
    engine.add_market_data_client_if_not_exists(venue);
    let data_engine = engine.kernel().data_engine.clone();
    let borrowed = data_engine.borrow();

    engine.add_data_client_if_not_exists(client_id);
    engine.add_market_data_client_if_not_exists(venue);

    assert_eq!(
        borrowed.registered_clients(),
        [client_id, ClientId::from("BINANCE")]
    );
}

#[rstest]
fn test_add_market_data_client_accepts_account_issuer() {
    let mut engine = create_engine();
    let venue = AccountId::new("OTC:TEST-001").get_issuer();

    engine.add_market_data_client_if_not_exists(venue);

    let clients = engine.kernel().data_engine.borrow().registered_clients();
    assert_eq!(clients, [ClientId::from("OTC:TEST")]);
}

#[rstest]
fn test_add_data_rejects_empty(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let err = engine.add_data(vec![], None, true, true).unwrap_err();
    assert!(err.to_string().contains("data was empty"), "got: {err}");
}

#[rstest]
fn test_add_data_rejects_unknown_instrument(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument_id = crypto_perpetual_ethusdt.id();
    // Note: instrument intentionally NOT added to engine.

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1)];
    let err = engine.add_data(quotes, None, true, true).unwrap_err();
    assert!(
        err.to_string().contains("not found in the cache"),
        "got: {err}"
    );
}

#[rstest]
fn test_run_rejects_unsorted_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, false).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(err.to_string().contains("not sorted"), "got: {err}");
}

#[rstest]
fn test_run_rejects_depth_book_without_book_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Build an engine with a venue requesting L2 depth, then add only quote
    // ticks (non-book data) for an instrument. `run` must refuse to start.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, true).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(
        err.to_string().contains("No order book data found"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_rejects_bar_internal_aggregation(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let bars = vec![bar_with_aggregation(
        instrument_id,
        AggregationSource::Internal,
        1_000_000_000,
    )];
    let err = engine.add_data(bars, None, true, true).unwrap_err();
    assert!(
        err.to_string()
            .contains("aggregation_source must be External"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_batch_rejects_empty(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let err = engine
        .add_data_batch(DataBatch::from(Vec::<QuoteTick>::new()), None, true, true)
        .unwrap_err();
    assert!(err.to_string().contains("data was empty"), "got: {err}");
}

#[rstest]
fn test_add_data_batch_rejects_unknown_instrument(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument_id = crypto_perpetual_ethusdt.id();
    // Note: instrument intentionally NOT added to engine.

    let quotes = DataBatch::from(vec![quote_tick(instrument_id, "1000.00", "1000.10", 1)]);
    let err = engine.add_data_batch(quotes, None, true, true).unwrap_err();
    assert!(
        err.to_string().contains("not found in the cache"),
        "got: {err}"
    );
}

#[rstest]
fn test_add_data_batch_rejects_bar_internal_aggregation(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let bar = Bar::try_from(bar_with_aggregation(
        instrument_id,
        AggregationSource::Internal,
        1_000_000_000,
    ))
    .unwrap();
    let err = engine
        .add_data_batch(DataBatch::from(vec![bar]), None, true, true)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("aggregation_source must be External"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_batch_sort_flag_matches_add_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = DataBatch::from(vec![quote_tick(
        instrument_id,
        "1000.00",
        "1000.10",
        1_000_000_000,
    )]);
    engine.add_data_batch(quotes, None, true, false).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(err.to_string().contains("not sorted"), "got: {err}");
}

#[rstest]
fn test_add_data_batch_orders_items_and_merges_with_legacy_stream(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let typed = DataBatch::from(vec![
        quote_tick(instrument_id, "1002.00", "1002.10", 3_000_000_000),
        quote_tick(instrument_id, "1000.00", "1000.10", 1_000_000_000),
    ]);
    let legacy = vec![
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
    ];
    engine.add_data_batch(typed, None, true, true).unwrap();
    engine.add_data(legacy, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let result = engine.get_result();
    let replayed: Vec<u64> = engine
        .kernel()
        .cache
        .borrow()
        .quotes(&instrument_id)
        .unwrap()
        .iter()
        .rev()
        .map(|quote| quote.ts_init.as_u64())
        .collect();
    assert_eq!(result.iterations, 4);
    assert_eq!(result.backtest_start, Some(UnixNanos::from(1_000_000_000)));
    assert_eq!(
        replayed,
        vec![1_000_000_000, 2_000_000_000, 3_000_000_000, 4_000_000_000]
    );
}

#[rstest]
fn test_run_with_depth_venue_and_typed_book_batch_succeeds(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Typed twin of test_run_with_depth_venue_and_book_data_succeeds: the L2
    // requirement is satisfied only if book-data tracking covers typed batches.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let deltas = DataBatch::from(vec![
        OrderBookDelta::try_from(bid_delta(instrument_id, "1000.00", 1, 1_000_000_000)).unwrap(),
        OrderBookDelta::try_from(bid_delta(instrument_id, "1000.50", 2, 2_000_000_000)).unwrap(),
    ]);
    engine.add_data_batch(deltas, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();
    assert_eq!(engine.get_result().iterations, 2);
}

#[rstest]
fn test_run_with_depth_venue_and_book_data_succeeds(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Mirror of test_run_rejects_depth_book_without_book_data with deltas added
    // so the venue's L2 book requirement is satisfied. Catches an inverted
    // depth-vs-data check that the negative test alone would not detect.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let data = vec![
        quote(instrument_id, "999.90", "1000.10", 900_000_000),
        bid_delta(instrument_id, "1000.00", 1, 1_000_000_000),
        bid_delta(instrument_id, "1000.50", 2, 2_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();
    assert_eq!(engine.get_result().iterations, 3);
}

#[rstest]
fn test_run_depth_check_fires_on_validate_false_path(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // The depth-vs-data check at run time must fire even when add_data is
    // called with validate=false (e.g. the catalog-loading path in node.rs).
    // This locks in the round-1 fix that hoisted has_data/has_book_data
    // bookkeeping out of the validate branch.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, false, true).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(
        err.to_string().contains("No order book data found"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_tracks_global_ts_bounds_when_unsorted(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Two add_data calls with sort=false where neither first nor last element
    // is the global min/max. The engine must still pick the correct global
    // start/end as defaults so run() processes the full range.
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let batch1 = vec![
        quote(instrument_id, "1000.00", "1000.10", 300),
        quote(instrument_id, "1000.50", "1000.60", 100),
        quote(instrument_id, "1001.00", "1001.10", 200),
    ];
    engine.add_data(batch1, None, true, false).unwrap();

    let batch2 = vec![
        quote(instrument_id, "1002.00", "1002.10", 400),
        quote(instrument_id, "1003.00", "1003.10", 50),
    ];
    engine.add_data(batch2, None, true, false).unwrap();

    engine.sort_data();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(engine.backtest_start(), Some(UnixNanos::from(50)));
    assert_eq!(engine.backtest_end(), Some(UnixNanos::from(400)));
}

#[rstest]
fn test_sort_data_unblocks_run_after_unsorted_add(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, false).unwrap();

    // sort_data flips the sorted flag so run no longer rejects.
    engine.sort_data();
    engine.run(None, None, None, false).unwrap();
}

#[rstest]
fn test_clear_data_resets_sorted_flag(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Pollute sorted=false, then clear, then add a sorted batch and run.
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)],
            None,
            true,
            false,
        )
        .unwrap();
    engine.clear_data();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)],
            None,
            true,
            true,
        )
        .unwrap();

    engine.run(None, None, None, false).unwrap();
}

#[rstest]
fn test_run_processes_quotes(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1000.50", "1000.60", 2_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    assert_eq!(engine.iteration(), 0);

    let result = engine.run(None, None, None, false);
    assert!(result.is_ok());

    let bt_result = engine.get_result();
    assert_eq!(engine.iteration(), 3);
    assert_eq!(bt_result.iterations, 3);

    // Lifecycle getters must populate after a successful run + end.
    assert!(engine.run_id().is_some());
    let bt_start = engine.backtest_start().expect("backtest_start populated");
    let bt_end = engine.backtest_end().expect("backtest_end populated");
    assert!(bt_end >= bt_start);
}

#[rstest]
fn test_clear_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.clear_data();

    engine.run(None, None, None, false).unwrap();
    let result = engine.get_result();
    assert_eq!(result.iterations, 0);
}

#[rstest]
#[case::both_bounds(Some(1_000_000_000), Some(2_000_000_000), 2)]
#[case::start_only(Some(2_000_000_000), None, 3)]
#[case::end_only(None, Some(2_000_000_000), 3)]
fn test_run_with_time_bounds(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] start_offset: Option<u64>,
    #[case] end_offset: Option<u64>,
    #[case] expected_iterations: usize,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let base: u64 = 1_000_000_000_000_000_000;

    let quotes = (0..5_u64)
        .map(|i| {
            let bid = format!("{:.2}", 1000.0 + i as f64);
            let ask = format!("{:.2}", 1000.1 + i as f64);
            quote(instrument_id, &bid, &ask, base + i * 1_000_000_000)
        })
        .collect();

    engine.add_data(quotes, None, true, true).unwrap();

    engine
        .run(
            start_offset.map(|offset| (base + offset).into()),
            end_offset.map(|offset| (base + offset).into()),
            None,
            false,
        )
        .unwrap();

    assert_eq!(engine.get_result().iterations, expected_iterations);
}

const SKIPPED_PRECISION_MISMATCH: &str = "execution.skipped_precision_mismatch";
const REPEATED_END_MARKER: &str = "Calling end after streaming shutdown";

fn engine_with_perpetual(instrument: CryptoPerpetual) -> BacktestEngine {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(instrument))
        .unwrap();
    engine
}

fn skipped_precision_mismatch(engine: &BacktestEngine) -> Option<String> {
    engine
        .get_result()
        .summary
        .get(SKIPPED_PRECISION_MISMATCH)
        .cloned()
}

fn assert_canonical_omits_skipped_precision_mismatch(engine: &BacktestEngine) {
    let canonical = engine.get_canonical_result().unwrap();
    assert!(
        canonical.as_value()["summary"]
            .get(SKIPPED_PRECISION_MISMATCH)
            .is_none()
    );
}

#[rstest]
fn test_skipped_precision_mismatch_counts_each_event(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let id = crypto_perpetual_ethusdt.id;
    let mut engine = engine_with_perpetual(crypto_perpetual_ethusdt.clone());

    let mut updated = crypto_perpetual_ethusdt;
    updated.price_precision = 1;
    updated.price_increment = Price::from("0.1");
    updated.ts_event = 6.into();
    updated.ts_init = 6.into();

    let bar = |bar_type: &str, volume: &str, ts: u64| {
        let price = Price::from("1000.00");
        Data::Bar(Bar::new(
            BarType::from(bar_type),
            price,
            price,
            price,
            price,
            Quantity::from(volume),
            ts.into(),
            ts.into(),
        ))
    };

    let data = vec![
        bar("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL", "10.0", 1),
        quote_with_size(id, "1000.0", "1001.0", "1.0", 2),
        trade(id, "1000.00", "1.0", 3),
        // The fourth consecutive rejection is skipped without a warning
        quote(id, "1000.0", "1001.0", 4),
        bar("ETHUSDT-PERP.BINANCE-1-MINUTE-MARK-EXTERNAL", "10.000", 5),
        InstrumentAny::CryptoPerpetual(updated).into(),
        quote(id, "1000.0", "1001.0", 7),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("4"));
    assert_canonical_omits_skipped_precision_mismatch(&engine);
}

#[rstest]
#[case::matching_size("1.000", None)]
#[case::mismatched_size("1.0", Some("1"))]
fn test_skipped_precision_mismatch_for_stale_trade(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] size: &str,
    #[case] expected: Option<&str>,
) {
    let id = crypto_perpetual_ethusdt.id;
    let mut engine = engine_with_perpetual(crypto_perpetual_ethusdt);

    // The trade arrives after a newer quote, so only a precision rejection counts
    let late_trade = TradeTick::new(
        id,
        Price::from("1000.00"),
        Quantity::from(size),
        AggressorSide::NoAggressor,
        TradeId::from("T-001"),
        1.into(),
        3.into(),
    );

    let data = vec![quote(id, "1000.00", "1001.00", 2), Data::Trade(late_trade)];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), expected);
}

#[rstest]
fn test_skipped_precision_mismatch_post_run_warning() {
    // The logger is process-wide, so the runs log in an isolated child process
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "backtest_engine::data::skipped_precision_mismatch_warning_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (before_end, after_end) = stdout.split_once(REPEATED_END_MARKER).unwrap();
    let warnings: Vec<&str> = before_end
        .lines()
        .filter(|line| line.contains(SKIPPED_PRECISION_MISMATCH))
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings.iter().all(|line| line.contains("[WARN]")));
    assert!(warnings[0].contains("Skipped 4 market data events"));
    assert!(warnings[1].contains("Skipped 1 market data events"));
    assert!(!after_end.contains(SKIPPED_PRECISION_MISMATCH));
}

#[rstest]
#[ignore = "runs only in an isolated child process"]
fn skipped_precision_mismatch_warning_child(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let id = crypto_perpetual_ethusdt.id;
    let mut engine = engine_with_perpetual(crypto_perpetual_ethusdt);
    // The valid quote ends the consecutive streak, the warning still reports the total
    let mut data: Vec<Data> = (1..=4)
        .map(|ts| quote(id, "1000.0", "1001.0", ts))
        .collect();
    data.push(quote(id, "1000.00", "1001.00", 5));
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("4"));

    // Ending again after a streaming shutdown repeats neither the count nor the warning
    engine.reset().unwrap();
    engine.clear_data();
    engine.add_strategy(ShutdownOnTick::new(id, 2)).unwrap();
    let data = vec![
        quote(id, "1000.0", "1001.0", 1),
        quote(id, "1000.00", "1001.00", 2),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    assert!(engine.run_finished().is_some());
    engine.clear_data();
    log::info!("{REPEATED_END_MARKER}");
    engine.end().unwrap();
    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("1"));
    assert_canonical_omits_skipped_precision_mismatch(&engine);
}

#[rstest]
fn test_skipped_precision_mismatch_across_venues_and_batches(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let venue = Venue::from("OKX");
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    let other_venue = perpetual_with_venue(&crypto_perpetual_ethusdt, venue);
    let mut other_symbol = crypto_perpetual_ethusdt.clone();
    other_symbol.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let ids = [crypto_perpetual_ethusdt.id, other_symbol.id, other_venue.id];

    for instrument in [crypto_perpetual_ethusdt, other_symbol, other_venue] {
        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
    }

    let first = vec![
        quote(ids[0], "1000.0", "1001.0", 1),
        quote(ids[1], "1000.0", "1001.0", 2),
    ];
    engine.add_data(first, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    engine.clear_data();
    let second = vec![
        quote(ids[2], "1000.0", "1001.0", 3),
        quote(ids[0], "1000.00", "1001.00", 4),
    ];
    engine.add_data(second, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("3"));
}

#[rstest]
fn test_streaming_mode_processes_data_in_batches(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine.add_strategy(EmptyStrategy::new()).unwrap();

    // Batch 1: first 3 quotes
    let batch1 = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    engine.add_data(batch1, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap(); // streaming=true

    let result1 = engine.get_result();
    assert_eq!(result1.iterations, 3);

    // Batch 2: next 2 quotes, clear old data first
    engine.clear_data();
    let batch2 = vec![
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
        quote(instrument_id, "1004.00", "1004.10", 5_000_000_000),
    ];
    engine.add_data(batch2, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap(); // streaming=false, finalizes

    let result2 = engine.get_result();
    assert_eq!(result2.iterations, 5); // Total across both batches
}

#[rstest]
fn test_streaming_resumes_after_batch_before_start(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine.add_strategy(EmptyStrategy::new()).unwrap();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1)],
            None,
            true,
            true,
        )
        .unwrap();

    let start = Some(UnixNanos::from(10));
    let end = Some(UnixNanos::from(40));
    engine.run(start, end, None, true).unwrap();
    let run_id = engine.run_id().unwrap();
    assert_eq!(engine.get_result().iterations, 0);
    assert!(engine.kernel().trader.borrow().is_running());

    engine.clear_data();
    engine
        .add_data(
            vec![
                quote(instrument_id, "1001.00", "1001.10", 20),
                quote(instrument_id, "1002.00", "1002.10", 30),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(start, end, None, true).unwrap();

    assert_eq!(engine.get_result().iterations, 2);
    assert_eq!(engine.run_id(), Some(run_id));
    assert!(engine.kernel().trader.borrow().is_running());

    engine.end().unwrap();
    assert_eq!(engine.run_id(), Some(run_id));
    assert!(!engine.kernel().trader.borrow().is_running());
}

#[rstest]
fn test_streaming_windows_retain_first_item_past_end() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let first = stub_custom_data(1, 1, None, None);
    let data_type = first.data_type.clone();
    let received = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_actor(CustomDataRecorder::new(data_type, Rc::clone(&received)))
        .unwrap();
    engine
        .add_data(
            vec![
                Data::Custom(first),
                Data::Custom(stub_custom_data(2, 2, None, None)),
                Data::Custom(stub_custom_data(3, 3, None, None)),
            ],
            None,
            true,
            true,
        )
        .unwrap();

    engine
        .run(None, Some(UnixNanos::from(2)), None, true)
        .unwrap();
    assert_eq!(*received.borrow(), vec![1, 2]);

    engine
        .run(None, Some(UnixNanos::from(3)), None, true)
        .unwrap();
    assert_eq!(*received.borrow(), vec![1, 2, 3]);
}

#[rstest]
fn test_multiple_add_data_batches_merged(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Add data in two separate batches (the P1 fix scenario)
    let batch1 = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    let batch2 = vec![
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
    ];
    engine.add_data(batch1, None, true, true).unwrap();
    engine.add_data(batch2, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.iterations, 4,
        "All 4 quotes from both batches should be processed"
    );
}

#[rstest]
fn test_multi_venue_data_routing(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let config = BacktestEngineConfig::default();
    let mut engine = BacktestEngine::new(config).unwrap();

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("BINANCE"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("BYBIT"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let eth = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let eth_id = eth.id();
    engine.add_instrument(&eth).unwrap();

    let btc = InstrumentAny::CryptoPerpetual(nautilus_model::instruments::stubs::btcusd_bybit());
    let btc_id = btc.id();
    engine.add_instrument(&btc).unwrap();

    // Interleave quotes from both venues (respecting instrument precision)
    // ETHUSDT-PERP.BINANCE: price_prec=2, size_prec=3
    // BTCUSD.BYBIT: price_prec=1, size_prec=0
    let quotes = vec![
        quote(eth_id, "1000.00", "1000.10", 1_000_000_000),
        quote_with_size(btc_id, "50000.5", "50001.0", "1", 2_000_000_000),
        quote(eth_id, "1001.00", "1001.10", 3_000_000_000),
        quote_with_size(btc_id, "50100.5", "50101.0", "1", 4_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.iterations, 4,
        "All quotes from both venues should be processed"
    );
}

#[rstest]
fn test_strategy_receives_only_subscribed_quotes(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Use EMA cross with fast periods so it triggers quickly
    engine
        .add_strategy(EmaCross::new(instrument_id, Quantity::from("0.100"), 3, 5))
        .unwrap();

    // 10 quotes ramping up then 10 down - with 3/5 periods, should trigger quickly
    let mut quotes = Vec::new();
    let base_ts: u64 = 1_000_000_000;
    let interval: u64 = 1_000_000_000;

    // Ramp up
    for i in 0..10_u64 {
        let mid = 1000.0 + (i as f64 * 10.0);
        quotes.push(quote(
            instrument_id,
            &format!("{:.2}", mid - 0.05),
            &format!("{:.2}", mid + 0.05),
            base_ts + i * interval,
        ));
    }

    // Ramp down
    for i in 0..10_u64 {
        let mid = 1090.0 - (i as f64 * 10.0);
        quotes.push(quote(
            instrument_id,
            &format!("{:.2}", mid - 0.05),
            &format!("{:.2}", mid + 0.05),
            base_ts + (10 + i) * interval,
        ));
    }

    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 20);
    assert!(
        bt_result.total_orders >= 1,
        "Expected at least 1 order from EMA crossover, was {}",
        bt_result.total_orders
    );
}

#[rstest]
fn test_ema_cross_with_batched_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(EmaCross::new(instrument_id, Quantity::from("0.100"), 3, 5))
        .unwrap();

    let base_ts: u64 = 1_000_000_000;
    let interval: u64 = 1_000_000_000;

    // Add flat data in one batch
    let flat: Vec<Data> = (0..10_u64)
        .map(|i| quote(instrument_id, "1000.00", "1000.10", base_ts + i * interval))
        .collect();
    engine.add_data(flat, None, true, true).unwrap();

    // Add ramp-up in a separate batch
    let ramp_up: Vec<Data> = (0..15_u64)
        .map(|i| {
            let mid = 1000.0 + (i as f64 * 10.0);
            quote(
                instrument_id,
                &format!("{:.2}", mid - 0.05),
                &format!("{:.2}", mid + 0.05),
                base_ts + (10 + i) * interval,
            )
        })
        .collect();

    engine.add_data(ramp_up, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 25);
    assert!(
        bt_result.total_orders >= 1,
        "Expected at least 1 order from batched data crossover, was {}",
        bt_result.total_orders
    );
}
