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

#[cfg(test)]
#[cfg(feature = "redis")]
#[cfg(target_os = "linux")] // Databases only tested and supported on Linux
mod serial_tests {
    use std::{
        cell::RefCell,
        ops::ControlFlow,
        rc::Rc,
        str::FromStr,
        sync::{
            Arc, OnceLock,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::AHashMap;
    use bytes::Bytes;
    use futures::StreamExt;
    use nautilus_common::{
        cache::{Cache, CacheConfig, database::CacheDatabaseAdapter},
        clients::ExecutionClient,
        clock::VirtualClock,
        enums::SerializationEncoding,
        live::{get_runtime, runner::replace_exec_event_sender},
        messages::{ExecutionEvent, execution::SubmitOrder},
        msgbus::{self, switchboard::get_instrument_status_topic},
        testing::wait_until_async,
    };
    use nautilus_core::{Params, UUID4, UnixNanos, datetime::NANOSECONDS_IN_MINUTE};
    use nautilus_execution::{
        client::core::ExecutionClientCore,
        engine::{ExecutionEngine, config::ExecutionEngineConfig},
        models::fee::{FeeModelAny, MakerTakerFeeModel},
    };
    use nautilus_infrastructure::redis::{
        cache::{RedisCacheConfig, RedisCacheDatabase, RedisCacheDatabaseAdapter},
        create_redis_connection,
        queries::DatabaseQueries,
    };
    use nautilus_live::{
        config::{LiveExecutionEngineConfig, LiveNodeConfig},
        node::{LiveNode, NodeState},
    };
    use nautilus_model::{
        accounts::{Account, AccountAny},
        data::{
            Bar, BarType, DataType, InstrumentClose, InstrumentStatus, QuoteTick, TradeTick,
            greeks::{GreeksData, YieldCurve},
            stubs::{ensure_stub_custom_data_registered, stub_custom_data, stub_instrument_close},
        },
        enums::{
            AccountType, AggressorSide, ContingencyType, CurrencyType, InstrumentCloseType,
            LiquiditySide, MarketStatusAction, OrderSide, OrderStatus, OrderType, TimeInForce,
            TrailingOffsetType, TriggerType,
        },
        events::{
            AccountState, OrderEventAny, OrderFilled, OrderSnapshot,
            account::{
                state::BALANCES_SNAPSHOT_COMPLETE_INFO_KEY,
                stubs::{
                    cash_account_state_multi, cash_account_state_multi_changed_btc,
                    wallet_account_state, wallet_account_state_changed,
                },
            },
            order::spec::{OrderFillVoidedSpec, OrderFilledSpec, OrderInitializedSpec},
            position::snapshot::PositionSnapshot,
        },
        identifiers::{
            AccountId, ActorId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId,
            Symbol, TradeId, TraderId, VenueOrderId,
        },
        instruments::{
            CryptoPerpetual, Instrument, InstrumentAny, SyntheticInstrument,
            stubs::{binary_option, crypto_perpetual_ethusdt, currency_pair_btcusdt},
        },
        orders::{Order, OrderAny, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
    };
    use nautilus_sandbox::{SandboxExecutionClient, SandboxExecutionClientConfig};
    use redis::AsyncCommands;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };

    use crate::{
        order_list_restart::check_order_lists_restored_with_unused_ids,
        position_archive_restart::check_archived_cycles_survive_restarts,
        position_flip::populate_flip_cache,
        position_reopen::{ReplayMode, check_netting_position_reopen},
    };

    fn redis_test_mutex() -> &'static tokio::sync::Mutex<()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    fn redis_cache_config() -> RedisCacheConfig {
        RedisCacheConfig {
            host: Some("localhost".to_string()),
            port: Some(
                std::env::var("NAUTILUS_TEST_REDIS_PORT")
                    .map_or(6379, |value| value.parse().unwrap()),
            ),
            connection_timeout: 1,
            number_of_retries: 0,
            ..Default::default()
        }
    }

    #[rstest]
    #[case::empty(None)]
    #[case::currency(Some(("currencies:USD", "RPUSH", "missing value")))]
    #[case::invalid_currency_code(Some(("currencies:", "SET", "Invalid currency key")))]
    #[case::instrument(Some(("instruments:BTCUSDT.BINANCE", "RPUSH", "WRONGTYPE")))]
    #[case::synthetic(Some(("synthetics:desk:Spread.SYNTH", "RPUSH", "WRONGTYPE")))]
    #[case::account(Some(("accounts:desk:BINANCE-001", "SET", "WRONGTYPE")))]
    #[case::order(Some(("orders:desk:O-1", "SET", "WRONGTYPE")))]
    #[case::position(Some(("positions:desk:P-1", "SET", "WRONGTYPE")))]
    #[case::invalid_id(Some(("orders:", "SET", "Invalid order key")))]
    #[case::empty_payload(Some(("synthetics:desk:Spread.SYNTH", "SET", "missing record")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_redis_startup_cache_read(#[case] bad_record: Option<(&str, &str, &str)>) {
        let _guard = redis_test_mutex().lock().await;
        let mut writer = get_redis_cache_adapter().await.unwrap();
        let mut con = writer.database.con.clone();
        let control_key = "recovery-control";
        let control_value = Bytes::from_static(b"readable general entry");

        let bad_record = bad_record.map(|(key, command, expected)| {
            (
                format!("{}:{key}", writer.database.trader_key),
                command,
                expected,
            )
        });

        if let Some((key, command, _)) = &bad_record {
            writer
                .add(control_key.to_string(), control_value.clone())
                .unwrap();
            redis::cmd(command)
                .arg(key)
                .arg("")
                .query_async::<()>(&mut con)
                .await
                .unwrap();
        }

        writer.close().unwrap();
        let reader = connect_redis_cache_adapter().await.unwrap();

        let expected_general = bad_record.as_ref().map_or_else(AHashMap::new, |_| {
            AHashMap::from([(control_key.to_string(), control_value)])
        });

        assert_eq!(reader.load().unwrap(), expected_general);

        let config = LiveNodeConfig {
            trader_id: TraderId::from("test-trader"),
            timeout_connection: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            delay_post_stop: Duration::ZERO,
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("RedisRecoveryNode".to_string(), Some(config)).unwrap();
        node.set_cache_database(Box::new(reader)).unwrap();
        let result = node.start().await;

        if let Some((key, _, expected)) = bad_record {
            con.del::<_, ()>(&key).await.unwrap();
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), "Failed to load persistent cache");
            assert_eq!(node.state(), NodeState::Idle);
            let chain = format!("{error:#}");
            assert!(chain.contains(&key) && chain.contains(expected), "{chain}");
        } else {
            result.unwrap();
            assert_eq!(node.state(), NodeState::Running);
            node.stop().await.unwrap();
        }

        node.dispose();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_redis_startup_rejects_foreign_position_replay_trader() {
        let _guard = redis_test_mutex().lock().await;
        let mut writer = get_redis_cache_adapter().await.unwrap();
        let trader_id = TraderId::new("test-trader");
        let foreign_trader = TraderId::new("OTHER-001");
        let position_id = PositionId::new("P-1");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let fill = OrderFilledSpec::builder()
            .trader_id(trader_id)
            .position_id(position_id)
            .instrument_id(instrument.id())
            .last_qty(Quantity::from("1.0"))
            .last_px(Price::from("2000.0"))
            .currency(instrument.quote_currency())
            .build();
        let position = Position::new(&instrument, fill);
        let mut snapshot = PositionSnapshot::from_replay_state(&position, None);
        snapshot.replay_state.as_mut().unwrap()["trader_id"] =
            serde_json::to_value(foreign_trader).unwrap();

        writer.add_instrument(&instrument).unwrap();
        writer.add_position(&position).unwrap();
        writer.add_position_snapshot(&snapshot).unwrap();
        writer.close().unwrap();

        let reader = connect_redis_cache_adapter().await.unwrap();

        let config = LiveNodeConfig {
            trader_id,
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("RedisRecoveryNode".to_string(), Some(config)).unwrap();
        node.set_cache_database(Box::new(reader)).unwrap();
        let result = node.start().await;
        let state = node.state();
        node.dispose();

        let error = result.unwrap_err();
        assert_eq!(error.to_string(), "Failed to load persistent cache");
        assert_eq!(state, NodeState::Idle);
        assert_eq!(
            error.root_cause().to_string(),
            format!(
                "Position replay state for {trader_id}/{position_id} contains {foreign_trader}/{position_id}"
            ),
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_delimiter_bearing_keys_round_trip_through_redis_bulk_recovery() {
        let _guard = redis_test_mutex().lock().await;
        let mut writer = get_redis_cache_adapter().await.unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut account_state = cash_account_state_multi();
        account_state.account_id = AccountId::new("desk:BINANCE-001");
        let account = AccountAny::from(account_state);
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.0"))
            .client_order_id(ClientOrderId::new("desk:O-1"))
            .build();
        let position_id = PositionId::new("desk:P-1");

        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("T-1")),
            Some(position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };

        let position = Position::new(&instrument, fill);
        let mut synthetic = SyntheticInstrument::default();
        synthetic.id = InstrumentId::from("desk:Spread.SYNTH");

        writer.add_instrument(&instrument).unwrap();
        writer.add_synthetic(&synthetic).unwrap();
        writer.add_account(&account).unwrap();
        writer.add_order(&order, None).unwrap();
        writer.add_position(&position).unwrap();
        writer.close().unwrap();

        let mut reader = connect_redis_cache_adapter().await.unwrap();
        let cache = reader.load_all().await.unwrap();
        let loaded_instrument = reader.load_instrument_sync(&instrument.id()).unwrap();
        let trader_key = &reader.database.trader_key;
        let order_key = format!("{trader_key}:orders:{}", order.client_order_id());
        let wrong_id = ClientOrderId::new("desk:O-2");
        let wrong_key = format!("{trader_key}:orders:{wrong_id}");
        let mut con = reader.database.con.clone();
        con.rename::<_, _, ()>(&order_key, &wrong_key)
            .await
            .unwrap();
        let single_mismatch = reader.load_order(&wrong_id).await.unwrap_err();
        let bulk_mismatch = reader.load_orders().await.unwrap_err();
        con.del::<_, ()>(&wrong_key).await.unwrap();
        reader.close().unwrap();

        let expected_error = format!(
            "Redis cache key '{wrong_key}' does not match the record ID '{}'",
            order.client_order_id(),
        );
        assert_eq!(single_mismatch.root_cause().to_string(), expected_error);
        assert_eq!(bulk_mismatch.root_cause().to_string(), expected_error);
        assert_eq!(
            serde_json::to_value(loaded_instrument.unwrap()).unwrap(),
            serde_json::to_value(&instrument).unwrap(),
        );
        assert_eq!(cache.synthetics.len(), 1);
        assert_eq!(cache.accounts.len(), 1);
        assert_eq!(cache.orders.len(), 1);
        assert_eq!(cache.positions.len(), 1);

        for (restored, expected) in [
            (
                serde_json::to_value(&cache.synthetics[&synthetic.id]).unwrap(),
                serde_json::to_value(&synthetic).unwrap(),
            ),
            (
                serde_json::to_value(&cache.accounts[&account.id()]).unwrap(),
                serde_json::to_value(&account).unwrap(),
            ),
            (
                serde_json::to_value(&cache.orders[&order.client_order_id()]).unwrap(),
                serde_json::to_value(&order).unwrap(),
            ),
            (
                serde_json::to_value(&cache.positions[&position_id]).unwrap(),
                serde_json::to_value(&position).unwrap(),
            ),
        ] {
            assert_eq!(restored, expected);
        }
    }

    #[rstest]
    #[case::assigned(None, true, false)]
    #[case::configured(Some("1498.00"), true, false)]
    #[case::configured_without_repricing(Some("1498.00"), false, false)]
    #[case::inactive(Some("1600.00"), false, false)]
    #[case::quote_first(Some("1498.00"), true, true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_sandbox_trailing_stop_recovery(
        #[values(OrderType::TrailingStopMarket, OrderType::TrailingStopLimit)]
        order_type: OrderType,
        #[case] activation_price: Option<&str>,
        #[case] reprice: bool,
        #[case] quote_first: bool,
        #[values(SerializationEncoding::Json, SerializationEncoding::MsgPack)]
        encoding: SerializationEncoding,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("TRAIL-{}", UUID4::new()));
        let instance_id = UUID4::new();

        let config = CacheConfig {
            encoding,
            ..Default::default()
        };

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let bar_type = BarType::from(format!("{}-1-MINUTE-LAST-EXTERNAL", instrument.id()));

        let bar = |price: &str, sequence: u64| {
            let price = Price::from(price);
            let ts = UnixNanos::from(sequence * NANOSECONDS_IN_MINUTE);

            Bar::new(
                bar_type,
                price,
                price,
                price,
                price,
                Quantity::from("10.000"),
                ts,
                ts,
            )
        };

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .trader_id(trader_id)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.000"))
            .trigger_type(TriggerType::LastPrice)
            .trigger_price(Price::from("1490.00"))
            .trailing_offset(Decimal::from(10))
            .trailing_offset_type(TrailingOffsetType::Price);

        if let Some(price) = activation_price {
            builder.activation_price(Price::from(price));
        }

        if order_type == OrderType::TrailingStopLimit {
            builder
                .price(Price::from("1470.00"))
                .limit_offset(Decimal::from(30));
        }

        let order = builder.build();
        let client_order_id = order.client_order_id();
        let active = activation_price != Some("1600.00");

        let bars = [
            bar("1495.00", 1),
            bar("1500.00", 2),
            bar(if reprice { "1520.00" } else { "1500.00" }, 3),
        ];

        let gap_price = if reprice { "1495.00" } else { "1485.00" };
        let gap = bar(gap_price, 4);

        let update = |client: &SandboxExecutionClient| {
            if quote_first {
                let ts = UnixNanos::from(5 * NANOSECONDS_IN_MINUTE);

                let quote = QuoteTick::new(
                    instrument.id(),
                    gap.close,
                    gap.close,
                    gap.volume,
                    gap.volume,
                    ts,
                    ts,
                );

                client.process_quote_tick(&quote).unwrap();
            } else {
                client.process_bar(&gap).unwrap();
            }
        };

        let process_zero_volume_gap = |client: &SandboxExecutionClient, cache, events: &mut _| {
            if quote_first {
                let zero = Quantity::from("0.000");
                client
                    .process_bar(&Bar {
                        volume: zero,
                        ..gap
                    })
                    .unwrap();

                assert!(apply_sandbox_order_events(cache, events).is_empty());
            }
        };

        let (mut uninterrupted, control_cache, mut control_events) =
            sandbox_trailing_stop(Cache::default(), &instrument, &order, bars);
        let control = control_cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        process_zero_volume_gap(&uninterrupted, &control_cache, &mut control_events);
        update(&uninterrupted);
        let control_fills = apply_sandbox_order_events(&control_cache, &mut control_events);
        uninterrupted.stop().unwrap();

        let database =
            RedisCacheDatabase::new(trader_id, instance_id, config.clone(), redis_cache_config())
                .await
                .unwrap();
        let adapter = RedisCacheDatabaseAdapter { database };
        let persisted = Cache::new(Some(config.clone()), Some(Box::new(adapter)));
        let (mut writing, writing_cache, mut writing_events) =
            sandbox_trailing_stop(persisted, &instrument, &order, bars);
        process_zero_volume_gap(&writing, &writing_cache, &mut writing_events);
        writing.stop().unwrap();
        let written = writing_cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        writing_cache.borrow_mut().dispose();

        let database =
            RedisCacheDatabase::new(trader_id, instance_id, config.clone(), redis_cache_config())
                .await
                .unwrap();
        let adapter = RedisCacheDatabaseAdapter { database };
        let mut reloaded = Cache::new(Some(config), Some(Box::new(adapter)));
        reloaded.reload().await.unwrap();
        reloaded.build_index();
        let recovered = reloaded.order_owned(&client_order_id).unwrap();

        let (mut resumed, resumed_cache, mut resumed_events) =
            start_sandbox_trailing_stop(reloaded, &instrument, trader_id, false);
        update(&resumed);
        let resumed_fills = apply_sandbox_order_events(&resumed_cache, &mut resumed_events);
        let resumed_status = resumed_cache
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .status();
        resumed.stop().unwrap();
        resumed_cache.borrow_mut().dispose();

        let expected_activation = Some(Price::from(activation_price.unwrap_or("1500.00")));
        let expected_trigger = Some(Price::from(if reprice { "1510.00" } else { "1490.00" }));
        let expected_limit = (order_type == OrderType::TrailingStopLimit)
            .then(|| Price::from(if reprice { "1490.00" } else { "1470.00" }));
        assert_eq!(trailing_stop_is_activated(&control), active);
        assert_eq!(control.activation_price(), expected_activation);
        assert_eq!(control.trigger_price(), expected_trigger);
        assert_eq!(control.price(), expected_limit);
        assert_eq!(trailing_stop_is_activated(&recovered), active);
        assert_eq!(recovered.activation_price(), expected_activation);
        assert_eq!(recovered.trigger_price(), expected_trigger);
        assert_eq!(recovered.price(), expected_limit);
        assert_eq!(
            written
                .events()
                .iter()
                .any(|event| matches!(event, OrderEventAny::Updated(_))),
            reprice,
        );
        assert_eq!(recovered.events(), written.events());

        if active {
            assert_eq!(
                control_fills,
                vec![(Price::from(gap_price), Quantity::from("1.000"))]
            );
            assert_eq!(resumed_status, OrderStatus::Filled);
        } else {
            assert!(control_fills.is_empty());
            assert_eq!(resumed_status, OrderStatus::Accepted);
        }

        assert_eq!(resumed_fills, control_fills);
    }

    type SandboxRecoveryRun = (
        SandboxExecutionClient,
        Rc<RefCell<Cache>>,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    );

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LastPriceRecovery {
        QuoteOnly,
        LastBeforeSubmit,
        LastAfterSubmit,
        Reopened,
        InlineOto,
    }

    #[rstest]
    fn test_sandbox_zero_volume_bar_keeps_newer_last() {
        let trader_id = TraderId::from("BAR-LAST-001");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .trader_id(trader_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.000"))
            .trigger_type(TriggerType::LastOrBidAsk)
            .trigger_price(Price::from("1490.00"))
            .trailing_offset(Decimal::from(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        let mut cache = Cache::default();
        cache.add_instrument(instrument.clone()).unwrap();
        cache.add_order(order.clone(), None, None, false).unwrap();
        let (mut client, cache, mut events) =
            start_sandbox_trailing_stop(cache, &instrument, trader_id, true);

        let trade = TradeTick::new(
            instrument_id,
            Price::from("1480.00"),
            Quantity::from("10.000"),
            AggressorSide::Sell,
            TradeId::from("OLDER-TRADE"),
            1.into(),
            1.into(),
        );

        cache.borrow_mut().add_trade(trade).unwrap();

        let price = Price::from("1500.00");

        let bar = Bar::new(
            BarType::from(format!("{instrument_id}-1-MINUTE-LAST-EXTERNAL")),
            price,
            price,
            price,
            price,
            Quantity::from("0.000"),
            NANOSECONDS_IN_MINUTE.into(),
            NANOSECONDS_IN_MINUTE.into(),
        );

        client.process_bar(&bar).unwrap();

        let command =
            SubmitOrder::from_order(&order, trader_id, None, None, UUID4::new(), 0.into());
        client.submit_order(command).unwrap();

        let ts = UnixNanos::from(2 * NANOSECONDS_IN_MINUTE);

        let quote = QuoteTick::new(
            instrument_id,
            Price::from("1485.00"),
            Price::from("1486.00"),
            trade.size,
            trade.size,
            ts,
            ts,
        );

        client.process_quote_tick(&quote).unwrap();

        assert!(apply_sandbox_order_events(&cache, &mut events).is_empty());
        let cached = cache
            .borrow()
            .order_owned(&order.client_order_id())
            .unwrap();
        assert_eq!(cached.status(), OrderStatus::Accepted);
        assert_eq!(cached.activation_price(), Some(price));
        assert_eq!(cached.trigger_price(), Some(Price::from("1490.00")));
        client.stop().unwrap();
    }

    #[rstest]
    #[case::quote_only(LastPriceRecovery::QuoteOnly)]
    #[case::last_before_submit(LastPriceRecovery::LastBeforeSubmit)]
    #[case::last_after_submit(LastPriceRecovery::LastAfterSubmit)]
    #[case::last_stale_after_reopen(LastPriceRecovery::Reopened)]
    #[case::inline_oto(LastPriceRecovery::InlineOto)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_sandbox_last_or_bid_ask_recovery(
        #[values(
            OrderType::StopMarket,
            OrderType::TrailingStopMarket,
            OrderType::TrailingStopLimit
        )]
        order_type: OrderType,
        #[case] recovery: LastPriceRecovery,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let reopened = recovery == LastPriceRecovery::Reopened;
        let inline_oto = recovery == LastPriceRecovery::InlineOto;
        let liquidity_consumption = recovery == LastPriceRecovery::LastBeforeSubmit;
        let trader_id = TraderId::from(format!("LAST-{}", UUID4::new()));
        let instance_id = UUID4::new();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .trader_id(trader_id)
            .instrument_id(instrument_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.000"))
            .trigger_type(TriggerType::LastOrBidAsk)
            .trigger_price(Price::from("1490.00"))
            .trailing_offset(Decimal::from(10))
            .trailing_offset_type(TrailingOffsetType::Price);

        if order_type == OrderType::TrailingStopLimit {
            builder
                .price(Price::from("1470.00"))
                .limit_offset(Decimal::from(30));
        }

        let parent_id = ClientOrderId::from("O-OTO-LAST-PRICE-PARENT");
        if inline_oto {
            builder.parent_order_id(parent_id);
        }

        let order = builder.build();
        let client_order_id = order.client_order_id();
        let size = Quantity::from("10.000");

        let quote = |bid: &str, ask: &str, minute: u64| {
            let ts = UnixNanos::from(minute * NANOSECONDS_IN_MINUTE);

            QuoteTick::new(
                instrument_id,
                Price::from(bid),
                Price::from(ask),
                size,
                size,
                ts,
                ts,
            )
        };

        let bar_type = BarType::from(format!("{instrument_id}-1-MINUTE-LAST-EXTERNAL"));

        let bar = |open: &str, low: &str, close: &str, minute: u64| {
            let ts = UnixNanos::from(minute * NANOSECONDS_IN_MINUTE);
            let open = Price::from(open);

            Bar::new(
                bar_type,
                open,
                open,
                Price::from(low),
                Price::from(close),
                size,
                ts,
                ts,
            )
        };

        let submit = |mut cache: Cache| {
            cache.add_instrument(instrument.clone()).unwrap();
            cache.add_order(order.clone(), None, None, false).unwrap();
            let (client, cache, mut events) =
                start_sandbox_trailing_stop(cache, &instrument, trader_id, liquidity_consumption);
            client
                .process_quote_tick(&quote("1500.00", "1501.00", 1))
                .unwrap();

            if liquidity_consumption || inline_oto {
                client
                    .process_bar(&bar("1501.00", "1495.00", "1500.00", 2))
                    .unwrap();
            }

            if inline_oto {
                let parent = OrderTestBuilder::new(OrderType::Limit)
                    .trader_id(trader_id)
                    .instrument_id(instrument_id)
                    .client_order_id(parent_id)
                    .quantity(Quantity::from("1.000"))
                    .price(Price::from("1498.00"))
                    .contingency_type(ContingencyType::Oto)
                    .linked_order_ids(vec![client_order_id])
                    .build();
                cache
                    .borrow_mut()
                    .add_order(parent.clone(), None, None, false)
                    .unwrap();
                let command =
                    SubmitOrder::from_order(&parent, trader_id, None, None, UUID4::new(), 0.into());
                client.submit_order(command).unwrap();
            }

            let command =
                SubmitOrder::from_order(&order, trader_id, None, None, UUID4::new(), 0.into());
            client.submit_order(command).unwrap();
            assert!(apply_sandbox_order_events(&cache, &mut events).is_empty());

            let first_quote = if inline_oto {
                quote("1497.00", "1498.00", 3)
            } else {
                quote("1500.00", "1501.00", 3)
            };

            client.process_quote_tick(&first_quote).unwrap();
            if recovery == LastPriceRecovery::LastAfterSubmit {
                client
                    .process_bar(&bar("1501.00", "1495.00", "1500.00", 4))
                    .unwrap();
            }

            if reopened {
                let status = |action| {
                    let status = InstrumentStatus::new(
                        instrument_id,
                        action,
                        0.into(),
                        0.into(),
                        None,
                        None,
                        None,
                        None,
                        None,
                    );

                    msgbus::publish_any(get_instrument_status_topic(instrument_id), &status);
                };

                status(MarketStatusAction::Halt);
                client
                    .process_bar(&bar("1520.00", "1520.00", "1520.00", 4))
                    .unwrap();
                status(MarketStatusAction::Trading);
            }

            let fills = apply_sandbox_order_events(&cache, &mut events);

            if inline_oto {
                assert_eq!(
                    fills,
                    vec![(Price::from("1498.00"), Quantity::from("1.000"))]
                );
            } else {
                assert!(fills.is_empty());
            }

            assert_eq!(
                cache.borrow().order(&client_order_id).unwrap().status(),
                OrderStatus::Accepted
            );
            (client, cache, events)
        };

        let finish = |(mut client, cache, mut events): SandboxRecoveryRun| {
            let first_quote = if reopened {
                quote("1505.00", "1506.00", 5)
            } else {
                quote("1485.00", "1486.00", 5)
            };

            client.process_quote_tick(&first_quote).unwrap();
            let quote_fills = apply_sandbox_order_events(&cache, &mut events);
            let quote_trigger = cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .trigger_price();
            client
                .process_bar(&bar("1480.00", "1480.00", "1480.00", 6))
                .unwrap();
            let bar_fills = apply_sandbox_order_events(&cache, &mut events);
            client.stop().unwrap();
            cache.borrow_mut().dispose();
            (quote_fills, bar_fills, quote_trigger)
        };

        let database = RedisCacheDatabase::new(
            trader_id,
            instance_id,
            CacheConfig::default(),
            redis_cache_config(),
        )
        .await
        .unwrap();
        let backing = RedisCacheDatabaseAdapter { database };
        let (mut client, cache, _) = submit(Cache::new(None, Some(Box::new(backing))));
        client.stop().unwrap();
        cache.borrow_mut().dispose();

        let database = RedisCacheDatabase::new(
            trader_id,
            instance_id,
            CacheConfig::default(),
            redis_cache_config(),
        )
        .await
        .unwrap();
        let backing = RedisCacheDatabaseAdapter { database };
        let mut restored = Cache::new(None, Some(Box::new(backing)));
        restored.reload().await.unwrap();
        restored.build_index();

        let control = finish(submit(Cache::default()));
        let mut resumed =
            start_sandbox_trailing_stop(restored, &instrument, trader_id, liquidity_consumption);

        {
            let mut cache = resumed.1.borrow_mut();
            cache.add_quote(quote("1520.00", "1521.00", 1)).unwrap();

            let trade_price = if recovery == LastPriceRecovery::QuoteOnly {
                "1500.00"
            } else {
                "1480.00"
            };

            let ts = UnixNanos::from(NANOSECONDS_IN_MINUTE);
            cache
                .add_trade(TradeTick::new(
                    instrument_id,
                    Price::from(trade_price),
                    size,
                    AggressorSide::Sell,
                    TradeId::from("CACHED-MARKET-TRADE"),
                    ts,
                    ts,
                ))
                .unwrap();
        }

        assert_eq!(
            submit_sandbox_market_order(&mut resumed, trader_id, instrument_id, "O-BEFORE-LIVE"),
            (OrderStatus::Rejected, vec![]),
        );

        if recovery == LastPriceRecovery::LastAfterSubmit {
            resumed
                .0
                .process_quote_tick(&quote("1500.00", "1501.00", 4))
                .unwrap();
            assert!(apply_sandbox_order_events(&resumed.1, &mut resumed.2).is_empty());
            resumed
                .1
                .borrow_mut()
                .add_quote(quote("1500.00", "1502.00", 4))
                .unwrap();
            assert_eq!(
                submit_sandbox_market_order(&mut resumed, trader_id, instrument_id, "O-AFTER-LIVE"),
                (
                    OrderStatus::Filled,
                    vec![(Price::from("1502.00"), Quantity::from("1.000"))]
                ),
            );
        }

        let resumed = finish(resumed);

        let expected_counts = if recovery == LastPriceRecovery::QuoteOnly {
            (1, 0)
        } else {
            (0, 1)
        };

        assert_eq!((control.0.len(), control.1.len()), expected_counts);

        if reopened && order_type != OrderType::StopMarket {
            assert_eq!(control.2, Some(Price::from("1495.00")));
        }

        assert_eq!(resumed, control);
    }

    fn submit_sandbox_market_order(
        (client, cache, events): &mut SandboxRecoveryRun,
        trader_id: TraderId,
        instrument_id: InstrumentId,
        client_order_id: &str,
    ) -> (OrderStatus, Vec<(Price, Quantity)>) {
        let market = OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from(client_order_id))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .build();

        cache
            .borrow_mut()
            .add_order(market.clone(), None, None, false)
            .unwrap();
        let command =
            SubmitOrder::from_order(&market, trader_id, None, None, UUID4::new(), 0.into());
        client.submit_order(command).unwrap();
        let fills = apply_sandbox_order_events(cache, events);
        let status = cache
            .borrow()
            .order(&market.client_order_id())
            .unwrap()
            .status();
        (status, fills)
    }

    fn sandbox_trailing_stop(
        mut cache: Cache,
        instrument: &InstrumentAny,
        order: &OrderAny,
        [initial, activation, later]: [Bar; 3],
    ) -> SandboxRecoveryRun {
        cache.add_instrument(instrument.clone()).unwrap();
        cache.add_order(order.clone(), None, None, false).unwrap();
        let (client, cache, mut events) =
            start_sandbox_trailing_stop(cache, instrument, order.trader_id(), false);
        client.process_bar(&initial).unwrap();
        let command = SubmitOrder::from_order(
            order,
            order.trader_id(),
            None,
            None,
            UUID4::new(),
            initial.ts_init,
        );
        client.submit_order(command).unwrap();
        assert!(apply_sandbox_order_events(&cache, &mut events).is_empty());

        for bar in [activation, later] {
            client.process_bar(&bar).unwrap();
            assert!(apply_sandbox_order_events(&cache, &mut events).is_empty());
        }

        (client, cache, events)
    }

    fn start_sandbox_trailing_stop(
        cache: Cache,
        instrument: &InstrumentAny,
        trader_id: TraderId,
        liquidity_consumption: bool,
    ) -> SandboxRecoveryRun {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(cache));
        let config = SandboxExecutionClientConfig::builder()
            .venue(instrument.id().venue)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
            .liquidity_consumption(liquidity_consumption)
            .build();

        let core = ExecutionClientCore::new(
            trader_id,
            ClientId::new("SANDBOX"),
            config.venue,
            config.oms_type,
            config.account_id,
            config.account_type,
            config.base_currency,
            Rc::clone(&cache),
        );

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(tx);
        let mut client =
            SandboxExecutionClient::new(core, config, clock, Rc::clone(&cache)).unwrap();
        client.start().unwrap();
        (client, cache, rx)
    }

    fn apply_sandbox_order_events(
        cache: &RefCell<Cache>,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> Vec<(Price, Quantity)> {
        let mut fills = Vec::new();

        while let Ok(event) = events.try_recv() {
            let ExecutionEvent::Order(event) = event else {
                continue;
            };

            if !cache
                .borrow()
                .order(&event.client_order_id())
                .unwrap()
                .events()
                .contains(&&event)
            {
                cache.borrow_mut().update_order(&event).unwrap();
            }

            if let OrderEventAny::Filled(fill) = event {
                fills.push((fill.last_px, fill.last_qty));
            }
        }

        fills
    }

    fn trailing_stop_is_activated(order: &OrderAny) -> bool {
        match order {
            OrderAny::TrailingStopMarket(order) => order.is_activated,
            OrderAny::TrailingStopLimit(order) => order.is_activated,
            _ => unreachable!("expected a trailing stop order"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_trailing_stop_activation_is_cleared_on_order_reset_and_purge() {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("TRAIL-{}", UUID4::new()));
        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            CacheConfig::default(),
            redis_cache_config(),
        )
        .await
        .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let instrument = crypto_perpetual_ethusdt();
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .trader_id(trader_id)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.000"))
            .trigger_price(Price::from("1490.00"))
            .trailing_offset(Decimal::from(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();
        let client_order_id = order.client_order_id();
        let activation_price = Price::from("1500.00");
        adapter.add_order(&order, None).unwrap();
        adapter
            .store_trailing_stop_activation(client_order_id, order.init_id(), activation_price)
            .unwrap();

        wait_until_async(
            || async {
                adapter
                    .load_order(&client_order_id)
                    .await
                    .unwrap()
                    .is_some_and(|loaded| loaded.activation_price() == Some(activation_price))
            },
            Duration::from_secs(5),
        )
        .await;

        let trader_key = adapter.database.get_trader_key();
        let activation_key = format!("{trader_key}:order_activations");
        let order_key = format!("{trader_key}:orders:{client_order_id}");
        let mut conn = adapter.database.con.clone();

        adapter.add_order(&order, None).unwrap();
        wait_until_async(
            || async {
                let loaded = adapter.load_order(&client_order_id).await.unwrap().unwrap();
                !trailing_stop_is_activated(&loaded) && loaded.activation_price().is_none()
            },
            Duration::from_secs(5),
        )
        .await;

        adapter
            .store_trailing_stop_activation(client_order_id, order.init_id(), activation_price)
            .unwrap();
        adapter.delete_order(&client_order_id).unwrap();
        adapter.close().unwrap();

        assert!(
            adapter
                .load_order(&client_order_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !conn
                .hexists::<_, _, bool>(activation_key, order_key)
                .await
                .unwrap()
        );
    }

    #[rstest]
    #[case(SerializationEncoding::Json)]
    #[case(SerializationEncoding::MsgPack)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_cython_v1_cache_records_load_without_rewriting(
        #[case] encoding: SerializationEncoding,
        #[values(false, true)] no_expiry: bool,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let mut fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/redis_cache_v1.json")).unwrap();

        if no_expiry {
            fixture["order_initialized"]["time_in_force"] = "GTC".into();
            fixture["order_initialized"]["options"]["expire_time_ns"] = 0.into();
        }

        let config = CacheConfig {
            encoding,
            ..Default::default()
        };

        let trader_id = TraderId::from(format!("V1-{}", UUID4::new()));
        let instance_id = UUID4::new();
        let database =
            RedisCacheDatabase::new(trader_id, instance_id, config.clone(), redis_cache_config())
                .await
                .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };

        let encode = |value: &serde_json::Value| match encoding {
            SerializationEncoding::Json => serde_json::to_vec(value).unwrap(),
            SerializationEncoding::MsgPack => rmp_serde::to_vec_named(value).unwrap(),
            SerializationEncoding::Sbe => unreachable!(),
        };

        for (code, value) in fixture["currencies"].as_object().unwrap() {
            adapter
                .database
                .insert(
                    format!("currencies:{code}"),
                    Some(vec![Bytes::from(encode(value))]),
                )
                .unwrap();
        }

        for (key, field) in [
            ("instruments:BTCUSDT.BINANCE", "instrument"),
            ("orders:O-V1-001", "order_initialized"),
            ("accounts:BINANCE-001", "account_state"),
            ("orders:O-V1-001", "order_submitted"),
            ("orders:O-V1-001", "order_accepted"),
            ("orders:O-V1-001", "order_filled"),
            ("positions:P-V1", "order_filled"),
        ] {
            adapter
                .database
                .insert(key.into(), Some(vec![Bytes::from(encode(&fixture[field]))]))
                .unwrap();
        }

        let actor = AHashMap::from([
            ("opaque".to_string(), Bytes::from_static(&[0, 127, 255])),
            ("text".to_string(), Bytes::from_static(b"state")),
        ]);
        let strategy = AHashMap::from([
            ("opaque".to_string(), Bytes::from_static(&[1, 2, 3])),
            ("text".to_string(), Bytes::from_static(b"strategy")),
        ]);

        for (key, field, state) in [
            ("actors:ACTOR-V1:state", "actor_state", &actor),
            ("strategies:STRATEGY-V1:state", "strategy_state", &strategy),
        ] {
            let payload = match encoding {
                SerializationEncoding::Json => encode(&fixture[field]),
                SerializationEncoding::MsgPack => rmp_serde::to_vec_named(state).unwrap(),
                SerializationEncoding::Sbe => unreachable!(),
            };

            adapter
                .database
                .insert(key.into(), Some(vec![Bytes::from(payload)]))
                .unwrap();
        }

        adapter.close().unwrap();
        adapter.database =
            RedisCacheDatabase::new(trader_id, instance_id, config, redis_cache_config())
                .await
                .unwrap();
        let restored_account = adapter
            .load_account(&AccountId::from("BINANCE-001"))
            .await
            .unwrap()
            .unwrap();
        let loaded = adapter.load_all().await.unwrap();
        let restored_actor = adapter.load_actor(&ActorId::from("ACTOR-V1")).unwrap();
        let restored_strategy = adapter
            .load_strategy(&StrategyId::from("STRATEGY-V1"))
            .unwrap();
        let mut instrument = currency_pair_btcusdt();
        instrument.ts_event = UnixNanos::from(123);
        instrument.ts_init = UnixNanos::from(456);

        let expected_init = OrderInitializedSpec::builder()
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-V1-001"))
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Limit)
            .quantity(Quantity::from("1.234567"))
            .time_in_force(if no_expiry {
                TimeInForce::Gtc
            } else {
                TimeInForce::Gtd
            })
            .post_only(true)
            .price(Price::from("12345.67"))
            .maybe_expire_time(
                (!no_expiry).then_some(UnixNanos::from(1_234_567_890_123_456_789_u64)),
            )
            .display_qty(Quantity::from("0.123456"))
            .event_id(UUID4::from_str("11111111-1111-4111-8111-111111111111").unwrap())
            .ts_event(UnixNanos::from(100))
            .ts_init(UnixNanos::from(100))
            .build();

        let account_id = AccountId::from("BINANCE-001");
        let venue_order_id = VenueOrderId::from("VENUE-V1");
        let mut expected_order = OrderAny::try_from(expected_init.clone()).unwrap();

        let OrderEventAny::Submitted(mut submitted) =
            TestOrderEventStubs::submitted(&expected_order, account_id)
        else {
            unreachable!()
        };

        submitted.event_id = UUID4::from_str("55555555-5555-4555-8555-555555555555").unwrap();
        submitted.ts_event = UnixNanos::from(110);
        submitted.ts_init = UnixNanos::from(111);
        expected_order
            .apply(OrderEventAny::Submitted(submitted))
            .unwrap();

        let OrderEventAny::Accepted(mut accepted) =
            TestOrderEventStubs::accepted(&expected_order, account_id, venue_order_id)
        else {
            unreachable!()
        };

        accepted.event_id = UUID4::from_str("66666666-6666-4666-8666-666666666666").unwrap();
        accepted.ts_event = UnixNanos::from(120);
        accepted.ts_init = UnixNanos::from(121);
        expected_order
            .apply(OrderEventAny::Accepted(accepted))
            .unwrap();
        let fill = OrderFilledSpec::builder()
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-V1-001"))
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .trade_id(TradeId::from("TRADE-V1"))
            .position_id(PositionId::from("P-V1"))
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Limit)
            .last_qty(Quantity::from("0.234567"))
            .last_px(Price::from("12345.67"))
            .currency(Currency::USDT())
            .commission(Money::from("0.12345678 USDT"))
            .liquidity_side(LiquiditySide::Maker)
            .event_id(UUID4::from_str("44444444-4444-4444-8444-444444444444").unwrap())
            .ts_event(UnixNanos::from(300))
            .ts_init(UnixNanos::from(301))
            .build();
        let expected_instrument = InstrumentAny::CurrencyPair(instrument.clone());
        let expected_position = Position::new_checked(&expected_instrument, fill.clone()).unwrap();
        expected_order.apply(OrderEventAny::Filled(fill)).unwrap();
        let expected_account = AccountAny::from(AccountState::new(
            AccountId::from("BINANCE-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("12345.67890123 USDT"),
                Money::from("123.45678901 USDT"),
                Money::from("12222.22211222 USDT"),
            )],
            vec![],
            true,
            UUID4::from_str("22222222-2222-4222-8222-222222222222").unwrap(),
            UnixNanos::from(200),
            UnixNanos::from(201),
            None,
        ));
        let mut connection = adapter.database.con.clone();
        let original: Vec<u8> = connection
            .get(format!(
                "{}:instruments:BTCUSDT.BINANCE",
                adapter.database.trader_key
            ))
            .await
            .unwrap();

        assert_eq!(loaded.currencies.len(), 2);

        for (code, name) in [("BTC", "Bitcoin"), ("USDT", "Tether")] {
            let currency = loaded.currencies.get(&ustr::Ustr::from(code)).unwrap();
            assert_eq!(
                (
                    currency.code.as_str(),
                    currency.precision,
                    currency.iso4217,
                    currency.name.as_str(),
                    currency.currency_type
                ),
                (code, 8, 0, name, CurrencyType::Crypto)
            );
        }

        assert_eq!(loaded.instruments.len(), 1);
        assert_eq!(
            serde_json::to_value(&loaded.instruments[&instrument.id]).unwrap(),
            serde_json::to_value(InstrumentAny::CurrencyPair(instrument)).unwrap()
        );
        assert_eq!(loaded.orders.len(), 1);
        assert_eq!(
            serde_json::to_value(&loaded.orders[&ClientOrderId::from("O-V1-001")]).unwrap(),
            serde_json::to_value(&expected_order).unwrap()
        );
        assert_eq!(loaded.positions.len(), 1);
        assert_eq!(
            serde_json::to_value(&loaded.positions[&PositionId::from("P-V1")]).unwrap(),
            serde_json::to_value(expected_position).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&restored_account).unwrap(),
            serde_json::to_value(&expected_account).unwrap()
        );
        assert_eq!(loaded.accounts.len(), 1);
        assert_eq!(
            serde_json::to_value(&loaded.accounts[&expected_account.id()]).unwrap(),
            serde_json::to_value(expected_account).unwrap()
        );
        assert_eq!(restored_actor, actor);
        assert_eq!(restored_strategy, strategy);
        assert_eq!(original, encode(&fixture["instrument"]));

        let canceled =
            TestOrderEventStubs::canceled(&expected_order, account_id, Some(venue_order_id));
        adapter.update_order(&canceled).unwrap();
        adapter.close().unwrap();
        expected_order.apply(canceled).unwrap();
        let restored_order = adapter
            .load_order(&ClientOrderId::from("O-V1-001"))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            serde_json::to_value(restored_order).unwrap(),
            serde_json::to_value(expected_order).unwrap()
        );
        clear_test_trader(&adapter).await;
    }

    #[rstest]
    #[case(SerializationEncoding::Json)]
    #[case(SerializationEncoding::MsgPack)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_cache_timestamp_format_round_trip(
        #[case] encoding: SerializationEncoding,
        #[values(false, true)] iso8601: bool,
    ) {
        let _guard = redis_test_mutex().lock().await;

        let config = CacheConfig {
            encoding,
            timestamps_as_iso8601: iso8601,
            ..Default::default()
        };

        let database = RedisCacheDatabase::new(
            TraderId::from(format!("FORMAT-{}", UUID4::new())),
            UUID4::new(),
            config,
            redis_cache_config(),
        )
        .await
        .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let mut event = cash_account_state_multi();
        event.ts_event = UnixNanos::from(123);
        event.ts_init = UnixNanos::from(456);
        let account = AccountAny::from(event);
        adapter.add_account(&account).unwrap();
        adapter.close().unwrap();

        let key = format!("{}:accounts:{}", adapter.database.trader_key, account.id());
        let mut connection = adapter.database.con.clone();
        let payloads: Vec<Bytes> = connection.lrange(key, 0, -1).await.unwrap();
        let value: serde_json::Value = match encoding {
            SerializationEncoding::Json => serde_json::from_slice(&payloads[0]).unwrap(),
            SerializationEncoding::MsgPack => rmp_serde::from_slice(&payloads[0]).unwrap(),
            SerializationEncoding::Sbe => unreachable!(),
        };

        let restored = adapter.load_account(&account.id()).await.unwrap().unwrap();

        assert_eq!(payloads.len(), 1);

        if iso8601 {
            assert_eq!(value["ts_event"], "1970-01-01T00:00:00.000000123Z");
            assert_eq!(value["ts_init"], "1970-01-01T00:00:00.000000456Z");
        } else {
            assert_eq!(value["ts_event"], "123");
            assert_eq!(value["ts_init"], "456");
        }

        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            serde_json::to_value(account).unwrap()
        );
        clear_test_trader(&adapter).await;
    }

    #[rstest]
    #[case::currencies(0)]
    #[case::general(1)]
    #[case::all(2)]
    #[case::custom(3)]
    #[case::closes(4)]
    #[case::instrument(5)]
    #[case::instrument_sync(6)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_typed_loads_honor_bulk_read_batch_size(
        #[case] load: u8,
        #[values(1, 2)] batch_size: usize,
    ) {
        let _guard = redis_test_mutex().lock().await;
        ensure_stub_custom_data_registered();

        let config = CacheConfig {
            bulk_read_batch_size: Some(batch_size),
            ..Default::default()
        };

        let database = RedisCacheDatabase::new(
            TraderId::from(format!("BATCH-{}", UUID4::new())),
            UUID4::new(),
            config,
            redis_cache_config(),
        )
        .await
        .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let currencies = [Currency::BTC(), Currency::USDT(), Currency::GBP()];
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let general = AHashMap::from([
            ("a".to_string(), Bytes::from_static(b"first")),
            ("b".to_string(), Bytes::from_static(b"second")),
            ("c".to_string(), Bytes::from_static(b"third")),
        ]);
        let custom = vec![
            stub_custom_data(2000, 41, None, None),
            stub_custom_data(2001, 42, None, None),
            stub_custom_data(2002, 43, None, None),
        ];

        let closes = [
            ("BTCUSDT.BINANCE", "100.50", 100_u64, 101_u64),
            ("ETHUSDT.BINANCE", "200.75", 200, 201),
            ("SOLUSDT.BINANCE", "300.25", 300, 301),
        ]
        .map(|(instrument_id, price, ts_event, ts_init)| {
            let mut close = stub_instrument_close();
            close.instrument_id = InstrumentId::from(instrument_id);
            close.close_price = Price::from(price);
            close.ts_event = UnixNanos::from(ts_event);
            close.ts_init = UnixNanos::from(ts_init);
            close
        });

        for currency in currencies {
            adapter.add_currency(&currency).unwrap();
        }

        adapter.add_instrument(&instrument).unwrap();
        for (key, value) in &general {
            adapter.add(key.clone(), value.clone()).unwrap();
        }

        for data in &custom {
            adapter.add_custom_data(data).unwrap();
        }

        for close in &closes {
            adapter.add_instrument_close(close).unwrap();
        }

        adapter.close().unwrap();

        let (url, _) = nautilus_infrastructure::redis::get_redis_url(&redis_cache_config());
        let client = redis::Client::open(url).unwrap();
        let monitor = client.get_async_monitor().await.unwrap();
        let expected_currencies =
            AHashMap::from(currencies.map(|currency| (currency.code, currency)));
        let expected_closes = AHashMap::from(closes.map(|close| (close.instrument_id, close)));

        match load {
            0 => assert_eq!(
                adapter.load_currencies().await.unwrap(),
                expected_currencies
            ),
            1 => assert_eq!(adapter.load().unwrap(), general),
            2 => {
                let loaded = adapter.load_all().await.unwrap();
                assert_eq!(loaded.currencies, expected_currencies);
                assert_eq!(loaded.instrument_closes, expected_closes);
            }
            3 => assert_eq!(
                adapter.load_custom_data(&custom[0].data_type).unwrap(),
                custom
            ),
            4 => assert_eq!(
                adapter.load_instrument_closes().await.unwrap(),
                expected_closes
            ),
            5 | 6 => {
                let restored = if load == 5 {
                    adapter.load_instrument(&instrument.id()).await.unwrap()
                } else {
                    adapter.load_instrument_sync(&instrument.id()).unwrap()
                }
                .unwrap();

                assert_eq!(
                    serde_json::to_value(restored).unwrap(),
                    serde_json::to_value(&instrument).unwrap()
                );
            }
            _ => unreachable!(),
        }

        let sizes = bulk_read_command_sizes(monitor, &adapter).await;

        let mut expected_sizes = if batch_size == 1 {
            vec![1, 1, 1]
        } else {
            vec![2, 1]
        };

        if load == 2 {
            expected_sizes.extend_from_within(..);
        }

        assert_eq!(sizes, expected_sizes);
        clear_test_trader(&adapter).await;
    }

    async fn bulk_read_command_sizes(
        monitor: redis::aio::Monitor,
        adapter: &RedisCacheDatabaseAdapter,
    ) -> Vec<usize> {
        let marker = UUID4::new().to_string();
        let mut connection = adapter.database.con.clone();
        let _: String = redis::cmd("ECHO")
            .arg(&marker)
            .query_async(&mut connection)
            .await
            .unwrap();
        let mut stream = monitor.into_on_message::<String>();
        let mut sizes = Vec::new();
        let prefix = format!("{}:", adapter.database.trader_key);
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(command) = stream.next().await {
                if command.contains(&marker) {
                    break;
                }

                if command.contains("\"MGET\"") {
                    let size = command
                        .split('"')
                        .filter(|part| part.starts_with(&prefix))
                        .count();

                    if size != 0 {
                        sizes.push(size);
                    }
                }
            }
        })
        .await
        .unwrap();

        sizes
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_database_purge_removes_replay_snapshots_and_preserves_retained_positions(
        #[values(false, true)] timer: bool,
        #[values(false, true)] purge_from_database: bool,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter().await.unwrap();
        let mut cache = Cache::new(None, Some(Box::new(adapter)));
        let trader_id = TraderId::from("test-trader");
        let (_, source_id, destination_id) = populate_flip_cache(&mut cache, trader_id, "", false);
        let source = cache.position(&source_id).unwrap().cloned();
        let destination = cache.position(&destination_id).unwrap().cloned();
        let anchor = cache.snapshot_position_encoded(&source).unwrap();
        let opening_order = cache
            .order(&ClientOrderId::from("O-PERSISTED-OPEN"))
            .unwrap()
            .cloned();
        cache.dispose();

        let mut adapter = connect_redis_cache_adapter().await.unwrap();
        adapter
            .add_position_snapshot(&PositionSnapshot::from_replay_state(&source, None))
            .unwrap();
        adapter.snapshot_order_state(&opening_order).unwrap();
        adapter.close().unwrap();
        let adapter = connect_redis_cache_adapter().await.unwrap();
        let loaded = adapter.load_position(&source_id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(&source).unwrap()
        );
        let mut cache = Cache::new(None, Some(Box::new(adapter)));
        cache.cache_all().await.unwrap();
        cache.build_index();
        if timer {
            let cache = Rc::new(RefCell::new(cache));
            let clock = Rc::new(RefCell::new(VirtualClock::new()));

            let config = ExecutionEngineConfig {
                purge_closed_orders_interval_mins: Some(1),
                purge_closed_orders_buffer_mins: Some(0),
                purge_closed_positions_interval_mins: Some(1),
                purge_closed_positions_buffer_mins: Some(0),
                purge_from_database,
                ..Default::default()
            };

            let engine_clock = Rc::clone(&clock);
            let mut engine = ExecutionEngine::new(engine_clock, Rc::clone(&cache), Some(config));
            engine.start_purge_timers();
            let events = clock
                .borrow_mut()
                .advance_time(UnixNanos::from(NANOSECONDS_IN_MINUTE + 1), true);
            let handlers = clock.borrow().match_handlers(events);

            for handler in handlers {
                handler.callback.call(handler.event);
            }

            assert!(!cache.borrow().position_exists(&source_id));
            assert!(
                !cache
                    .borrow()
                    .order_exists(&opening_order.client_order_id())
            );
            engine.stop_purge_timers();
            cache.borrow_mut().dispose();
        } else {
            cache
                .purge_position(source_id, purge_from_database)
                .unwrap();
            cache
                .purge_order(opening_order.client_order_id(), purge_from_database)
                .unwrap();
            assert!(!cache.position_exists(&source_id));
            assert!(!cache.order_exists(&opening_order.client_order_id()));
            cache.dispose();
        }

        let mut adapter = connect_redis_cache_adapter().await.unwrap();
        assert_eq!(
            adapter.load_position(&source_id).await.unwrap().is_none(),
            purge_from_database
        );
        assert_eq!(
            adapter
                .load_order(&ClientOrderId::from("O-PERSISTED-OPEN"))
                .await
                .unwrap()
                .is_none(),
            purge_from_database
        );
        assert_eq!(
            adapter.load_positions().await.unwrap().len(),
            if purge_from_database { 1 } else { 2 }
        );
        let retained = adapter
            .load_position(&destination_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(retained).unwrap(),
            serde_json::to_value(destination).unwrap()
        );
        assert_eq!(
            adapter
                .load_index_order_position()
                .unwrap()
                .values()
                .any(|id| *id == source_id),
            !purge_from_database
        );
        let mut connection = adapter.database.con.clone();
        let snapshot_key = format!(
            "{}:snapshots:orders:O-PERSISTED-OPEN",
            adapter.database.trader_key
        );
        assert_eq!(
            connection.exists::<_, bool>(snapshot_key).await.unwrap(),
            !purge_from_database
        );
        let general = adapter.load().unwrap();
        assert_eq!(general.get(&anchor.blob_ref), Some(&anchor.blob));
        adapter.close().unwrap();
    }

    async fn get_redis_cache_adapter()
    -> Result<RedisCacheDatabaseAdapter, Box<dyn std::error::Error>> {
        let mut adapter = connect_redis_cache_adapter().await?;

        // Clean the database at the start of each test
        adapter.database.flushdb().await;

        Ok(adapter)
    }

    // Connects an adapter without flushing; reconnecting under the same trader
    // key sees data written by a previous adapter (restart simulation).
    async fn connect_redis_cache_adapter()
    -> Result<RedisCacheDatabaseAdapter, Box<dyn std::error::Error>> {
        let trader_id = TraderId::from("test-trader");
        let instance_id = UUID4::new();

        let config = CacheConfig::default();
        let database =
            RedisCacheDatabase::new(trader_id, instance_id, config, redis_cache_config())
                .await
                .map_err(|e| {
                    std::io::Error::other(format!(
                        "A running Redis service is required for this test: {e}"
                    ))
                })?;

        let adapter = RedisCacheDatabaseAdapter { database };

        Ok(adapter)
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_virtual_hedging_flip_survives_cache_restart(
        #[values("none", "source", "destination")] reopen: &str,
        #[values(false, true)] void_fill: bool,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("flip-{}", UUID4::new()));
        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            CacheConfig::default(),
            redis_cache_config(),
        )
        .await
        .unwrap();
        let trader_key = database.trader_key.clone();
        let mut conn = database.con.clone();
        let mut cache = Cache::default();
        cache.set_database(Box::new(RedisCacheDatabaseAdapter { database }));
        let (order_id, source_id, destination_id) =
            populate_flip_cache(&mut cache, trader_id, reopen, void_fill);
        let expected_order =
            serde_json::to_value(cache.order(&order_id).unwrap().cloned()).unwrap();
        let expected_source =
            serde_json::to_value(cache.position(&source_id).unwrap().cloned()).unwrap();
        let expected_destination =
            serde_json::to_value(cache.position(&destination_id).unwrap().cloned()).unwrap();
        cache.dispose();

        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            CacheConfig::default(),
            redis_cache_config(),
        )
        .await
        .unwrap();
        cache.set_database(Box::new(RedisCacheDatabaseAdapter { database }));
        cache.cache_all().await.unwrap();
        cache.build_index();
        assert_eq!(
            serde_json::to_value(cache.position(&source_id).unwrap().cloned()).unwrap(),
            expected_source,
        );
        assert_eq!(
            serde_json::to_value(cache.position(&destination_id).unwrap().cloned()).unwrap(),
            expected_destination,
        );
        let route = cache.hedging_flip_position_ids(order_id);

        let expected_id = if void_fill { source_id } else { destination_id };
        if reopen == "destination" && void_fill {
            assert!(route.is_err());
            assert_eq!(cache.position_id(&order_id), None);
        } else {
            assert_eq!(route.unwrap().unwrap()[1], expected_id);
            assert_eq!(cache.position_id(&order_id), Some(&expected_id));
        }

        assert_eq!(
            serde_json::to_value(cache.order(&order_id).unwrap().cloned()).unwrap(),
            expected_order
        );
        cache.dispose();
        let keys: Vec<String> = conn.keys(format!("{trader_key}:*")).await.unwrap();
        let _: usize = conn.del(keys).await.unwrap();
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_order_lists_survive_cache_restart(
        #[values(SerializationEncoding::Json, SerializationEncoding::MsgPack)]
        encoding: SerializationEncoding,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("lists-{}", UUID4::new()));

        let config = CacheConfig {
            encoding,
            ..Default::default()
        };

        let database_config = redis_cache_config();
        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            config.clone(),
            database_config.clone(),
        )
        .await
        .unwrap();
        let trader_key = database.trader_key.clone();
        let mut conn = database.con.clone();
        let adapter = Box::new(RedisCacheDatabaseAdapter { database });
        let mut restarted = Box::pin(check_order_lists_restored_with_unused_ids(
            adapter,
            &database_config,
            config,
            trader_id,
        ))
        .await;
        restarted.close().unwrap();

        let keys: Vec<String> = conn.keys(format!("{trader_key}:*")).await.unwrap();
        let _: usize = conn.del(keys).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_archived_position_cycles_survive_restarts() {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("archive-{}", UUID4::new()));
        let config = CacheConfig::default();
        let database_config = redis_cache_config();
        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            config.clone(),
            database_config.clone(),
        )
        .await
        .unwrap();
        let trader_key = database.trader_key.clone();
        let mut conn = database.con.clone();
        let adapter = Box::new(RedisCacheDatabaseAdapter { database });
        let mut restarted = Box::pin(check_archived_cycles_survive_restarts(
            adapter,
            &database_config,
            config,
            trader_id,
        ))
        .await;
        restarted.close().unwrap();

        let keys: Vec<String> = conn.keys(format!("{trader_key}:*")).await.unwrap();
        let _: usize = conn.del(keys).await.unwrap();
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_netting_position_reopen_survives_cache_restart(
        #[values(SerializationEncoding::Json, SerializationEncoding::MsgPack)]
        encoding: SerializationEncoding,
        #[values(ReplayMode::Fresh, ReplayMode::Carry, ReplayMode::Corrected)] mode: ReplayMode,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("reopen-{}", UUID4::new()));

        let config = CacheConfig {
            encoding,
            ..Default::default()
        };

        let database_config = redis_cache_config();
        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            config.clone(),
            database_config.clone(),
        )
        .await
        .unwrap();
        let trader_key = database.trader_key.clone();
        let mut conn = database.con.clone();
        let adapter = Box::new(RedisCacheDatabaseAdapter { database });
        let mut restarted =
            check_netting_position_reopen(adapter, &database_config, config, trader_id, mode).await;
        restarted.close().unwrap();

        let snapshot_keys: Vec<String> = conn
            .keys(format!("{trader_key}:snapshots:positions:*"))
            .await
            .unwrap();

        let [snapshot_key] = snapshot_keys.as_slice() else {
            panic!("Expected exactly one position snapshot list");
        };

        let snapshot_count: usize = conn.llen(snapshot_key).await.unwrap();
        let keys: Vec<String> = conn.keys(format!("{trader_key}:*")).await.unwrap();
        let _: usize = conn.del(keys).await.unwrap();

        assert_eq!(
            snapshot_count,
            if mode == ReplayMode::Fresh { 2 } else { 3 },
        );
    }

    #[tokio::test]
    async fn test_delete_order() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = crypto_perpetual_ethusdt();
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();

        let client_order_id = order.client_order_id();
        let expected_key = format!("{}:orders:{}", adapter.database.trader_key, client_order_id);

        // Set up test data in Redis to verify deletion
        let mut conn = adapter.database.con.clone();
        let _: () = conn.set(&expected_key, "test_data").await.unwrap();

        // Wait for Redis set operation to complete
        let conn_clone = conn.clone();
        let expected_key_clone = expected_key.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let expected_key = expected_key_clone.clone();
                async move {
                    let exists: bool = conn.exists(&expected_key).await.unwrap();
                    exists
                }
            },
            Duration::from_secs(2),
        )
        .await;

        let exists_before: bool = conn.exists(&expected_key).await.unwrap();
        assert!(exists_before);

        adapter.delete_order(&client_order_id).unwrap();

        // Wait until the order is deleted
        let conn_clone = conn.clone();
        let expected_key_clone = expected_key.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let expected_key = expected_key_clone.clone();
                async move {
                    let exists: bool = conn.exists(&expected_key).await.unwrap();
                    !exists
                }
            },
            Duration::from_secs(2),
        )
        .await;

        let exists_after: bool = conn.exists(&expected_key).await.unwrap();
        assert!(!exists_after);

        // Final cleanup
        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test]
    async fn test_delete_position() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let position_id = PositionId::new("P-123456");
        let expected_key = format!("{}:positions:{}", adapter.database.trader_key, position_id);

        // Set up test data in Redis to verify deletion
        let mut conn = adapter.database.con.clone();
        let _: () = conn.set(&expected_key, "test_data").await.unwrap();

        // Wait for Redis set operation to complete
        let conn_clone = conn.clone();
        let expected_key_clone = expected_key.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let expected_key = expected_key_clone.clone();
                async move {
                    let exists: bool = conn.exists(&expected_key).await.unwrap();
                    exists
                }
            },
            Duration::from_secs(2),
        )
        .await;

        let exists_before: bool = conn.exists(&expected_key).await.unwrap();
        assert!(exists_before);

        adapter.delete_position(&position_id).unwrap();

        // Wait until the position is deleted
        let conn_clone = conn.clone();
        let expected_key_clone = expected_key.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let expected_key = expected_key_clone.clone();
                async move {
                    let exists: bool = conn.exists(&expected_key).await.unwrap();
                    !exists
                }
            },
            Duration::from_secs(2),
        )
        .await;

        let exists_after: bool = conn.exists(&expected_key).await.unwrap();
        assert!(!exists_after);

        // Final cleanup
        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test]
    async fn test_flush_database() {
        let _guard = redis_test_mutex().lock().await;
        let mut adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let mut con = adapter.database.con.clone();
        let key = format!("outside-trader:{}", UUID4::new());
        con.set::<_, _, ()>(&key, "persisted").await.unwrap();

        adapter.flush().unwrap();

        assert_eq!(con.get::<_, Option<String>>(&key).await.unwrap(), None);
        adapter.close().unwrap();
    }

    #[rstest]
    #[case::explicit(false)]
    #[case::startup(true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_redis_flush_reports_command_rejection(#[case] startup: bool) {
        let _guard = redis_test_mutex().lock().await;
        let mut con = create_redis_connection("cache-flush-test", &redis_cache_config())
            .await
            .unwrap();
        let username = format!("flush-test-{}", UUID4::new());
        let password = UUID4::new().to_string();
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg("on")
            .arg(format!(">{password}"))
            .arg("+info")
            .exec_async(&mut con)
            .await
            .unwrap();

        let trader_id = TraderId::from("test-trader");

        let cache_config = CacheConfig {
            flush_on_start: true,
            ..Default::default()
        };

        let redis_config = RedisCacheConfig {
            username: Some(username.clone()),
            password: Some(password),
            ..redis_cache_config()
        };

        let outcome: anyhow::Result<_> = async {
            let database = RedisCacheDatabase::new(
                trader_id,
                UUID4::new(),
                cache_config.clone(),
                redis_config,
            )
            .await?;

            let mut adapter = RedisCacheDatabaseAdapter { database };

            if startup {
                let config = LiveNodeConfig {
                    trader_id,
                    cache: Some(cache_config),
                    timeout_connection: Duration::ZERO,
                    timeout_disconnection: Duration::ZERO,
                    delay_post_stop: Duration::ZERO,
                    exec_engine: LiveExecutionEngineConfig {
                        reconciliation: false,
                        ..Default::default()
                    },
                    ..Default::default()
                };

                let mut node = LiveNode::build("RedisFlushNode".to_string(), Some(config))?;
                node.set_cache_database(Box::new(adapter))?;
                let result = node.start().await;
                let state = node.state();
                let stop = if result.is_ok() {
                    node.stop().await
                } else {
                    Ok(())
                };

                node.dispose();
                stop?;
                Ok((result, Some(state)))
            } else {
                let result = adapter.flush();
                adapter.close()?;
                Ok((result, None))
            }
        }
        .await;

        let removed = redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&username)
            .query_async::<usize>(&mut con)
            .await
            .unwrap();

        assert_eq!(removed, 1);
        let (result, state) = outcome.unwrap();
        let error = result.expect_err("FLUSHDB rejection must reach the caller");
        let redis_error = error.downcast_ref::<redis::RedisError>().unwrap();
        assert_eq!(redis_error.code(), Some("NOPERM"));

        if startup {
            assert_eq!(error.to_string(), "Failed to flush persistent cache");
            assert_eq!(state, Some(NodeState::Idle));
        }
    }

    #[tokio::test]
    async fn test_delete_operations_are_idempotent() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let order_id = ClientOrderId::new("O-IDEMPOTENT-TEST");
        let position_id = PositionId::new("P-IDEMPOTENT-TEST");

        for _ in 0..3 {
            adapter.delete_order(&order_id).unwrap();
            adapter.delete_position(&position_id).unwrap();
        }

        // Final cleanup
        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[rstest]
    #[case(SerializationEncoding::Json)]
    #[case(SerializationEncoding::MsgPack)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_writes_skip_repeat_and_purge_legacy_duplicates(
        #[case] encoding: SerializationEncoding,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("ACCOUNTS-{}", UUID4::new()));
        let mut adapter = connect_account_event_test(trader_id, encoding).await;
        let initial = cash_account_state_multi();
        let mut next = cash_account_state_multi_changed_btc();
        next.event_id = UUID4::new();
        let account_id = initial.account_id;
        let key = format!("{}:accounts:{account_id}", adapter.database.trader_key);
        let mut connection = adapter.database.con.clone();
        let encode =
            |event: &AccountState| DatabaseQueries::serialize_payload(encoding, event).unwrap();
        let _: usize = connection
            .rpush(
                &key,
                &[encode(&initial), encode(&initial), encode(&next)][..],
            )
            .await
            .unwrap();

        let loaded = adapter.load_account(&account_id).await.unwrap().unwrap();
        let mut account = AccountAny::from_events(&[initial.clone(), next.clone()]).unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(&account).unwrap()
        );

        adapter.update_account(&account).unwrap();
        let mut last = next.clone();
        last.event_id = UUID4::new();
        account.apply(last.clone()).unwrap();
        adapter.update_account(&account).unwrap();
        let mut repeat = last.clone();
        repeat.ts_init = UnixNanos::from(1);
        adapter.add_account(&AccountAny::from(repeat)).unwrap();
        adapter.update_account(&account).unwrap();
        adapter.close().unwrap();

        let payloads: Vec<Bytes> = connection.lrange(&key, 0, -1).await.unwrap();
        let expected = [&initial, &initial, &next, &last]
            .into_iter()
            .map(|event| encode(event).into())
            .collect::<Vec<Bytes>>();
        assert_eq!(payloads, expected);

        let mut restarted = connect_account_event_test(trader_id, encoding).await;
        restarted
            .purge_account_events(&account_id, &[], UnixNanos::from(1), 1)
            .unwrap();
        restarted.close().unwrap();
        let payloads: Vec<Bytes> = connection.lrange(&key, 0, -1).await.unwrap();
        assert_eq!(
            payloads,
            vec![
                expected[0].clone(),
                expected[2].clone(),
                expected[3].clone()
            ]
        );

        connection
            .rpush::<_, _, ()>(&key, encode(&initial))
            .await
            .unwrap();
        let mut restarted = connect_account_event_test(trader_id, encoding).await;
        let now = UnixNanos::from(u64::MAX);
        restarted
            .purge_account_events(&account_id, &[], now, 0)
            .unwrap();
        restarted.close().unwrap();
        account.purge_account_events(now, 0);

        let loaded = restarted.load_account(&account_id).await.unwrap().unwrap();
        let payloads = restarted
            .database
            .read(&format!("accounts:{account_id}"))
            .await
            .unwrap();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1], expected[3]);
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(&account).unwrap(),
        );
        clear_test_trader(&restarted).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_purge_preserves_margin_snapshot_replay() {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("ACCOUNT-MARGINS-{}", UUID4::new()));
        let encoding = SerializationEncoding::Json;
        let mut adapter = connect_account_event_test(trader_id, encoding).await;
        let margin = MarginBalance::new(Money::from("1 BTC"), Money::from("0.5 BTC"), None);
        let mut initial = cash_account_state_multi();
        initial.account_type = AccountType::Margin;
        initial.ts_event = UnixNanos::from(1);
        initial.margins = vec![margin];
        let mut snapshot = initial.clone();
        snapshot.event_id = UUID4::new();
        snapshot.ts_event = UnixNanos::from(2);
        snapshot.balances.clear();
        snapshot.margins.clear();
        snapshot.info = Some(Params::new(
            [(
                BALANCES_SNAPSHOT_COMPLETE_INFO_KEY.to_string(),
                serde_json::Value::Bool(true),
            )]
            .into_iter()
            .collect(),
        ));

        let account_id = initial.account_id;
        let key = format!("accounts:{account_id}");
        let physical_key = format!("{}:{key}", adapter.database.trader_key);
        let [initial, snapshot] = [initial, snapshot]
            .map(|event| DatabaseQueries::serialize_payload(encoding, &event).unwrap());
        let mut connection = adapter.database.con.clone();
        connection
            .rpush::<_, _, ()>(&physical_key, &[&initial, &snapshot, &snapshot])
            .await
            .unwrap();

        adapter
            .purge_account_events(&account_id, &[], UnixNanos::from(1), 1)
            .unwrap();
        adapter.close().unwrap();

        let loaded = adapter.load_account(&account_id).await.unwrap().unwrap();

        let AccountAny::Margin(loaded) = loaded else {
            panic!("Expected a margin account");
        };

        assert_eq!(loaded.account_margins.get(&Currency::BTC()), Some(&margin));
        let rows = adapter.database.read(&key).await.unwrap();
        assert_eq!(rows, vec![Bytes::from(initial), Bytes::from(snapshot)]);

        let retained = loaded.last_event().unwrap();

        let expected_balances = [Currency::BTC(), Currency::ETH()].map(|currency| {
            let zero = Money::zero(currency);
            AccountBalance::new(zero, zero, zero)
        });

        assert_eq!(retained.balances, expected_balances);

        let mut adapter = connect_account_event_test(trader_id, encoding).await;
        adapter
            .purge_account_events(&account_id, &[], UnixNanos::from(1), 0)
            .unwrap();
        adapter.close().unwrap();

        let loaded = adapter.load_account(&account_id).await.unwrap().unwrap();

        let AccountAny::Margin(loaded) = loaded else {
            panic!("Expected a margin account");
        };

        assert_eq!(loaded.account_margins.get(&Currency::BTC()), Some(&margin));
        assert_eq!(loaded.event_count(), 1);
        assert_eq!(
            serde_json::to_value(loaded.last_event().unwrap()).unwrap(),
            serde_json::to_value(retained).unwrap(),
        );
        clear_test_trader(&adapter).await;
    }

    #[rstest]
    #[case(SerializationEncoding::Json)]
    #[case(SerializationEncoding::MsgPack)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_purge_preserves_incremental_replay(
        #[case] encoding: SerializationEncoding,
        #[values(AccountType::Cash, AccountType::Margin, AccountType::Wallet)]
        account_type: AccountType,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("ACCOUNTS-{}", UUID4::new()));
        let adapter = connect_account_event_test(trader_id, encoding).await;
        let mut initial = cash_account_state_multi();
        initial.account_type = account_type;
        let mut update = cash_account_state_multi_changed_btc();
        update
            .balances
            .retain(|balance| balance.currency == Currency::BTC());
        update.account_type = account_type;
        if account_type == AccountType::Margin {
            initial.margins = vec![MarginBalance::new(
                Money::from("1 BTC"),
                Money::from("0.5 BTC"),
                None,
            )];
            update.balances.clear();
        } else if account_type == AccountType::Wallet {
            let currency = Currency::new(
                "REDISWALLET",
                9,
                0,
                "Redis test token",
                CurrencyType::Crypto,
            );

            let total = Money::from_decimal_native(Decimal::new(123_456_789, 9), currency).unwrap();
            initial
                .balances
                .push(AccountBalance::new(total, Money::zero(currency), total));
        }

        update.event_id = UUID4::new();
        update.ts_event = UnixNanos::from(10);
        update.ts_init = UnixNanos::from(11);
        let initial_account = AccountAny::from(initial.clone());
        let mut account = initial_account.clone();
        adapter.add_account(&account).unwrap();
        account.apply(update).unwrap();
        let update = account.last_event().unwrap();
        adapter.update_account(&account).unwrap();
        adapter.update_account(&account).unwrap();

        let other_trader_id = TraderId::from(format!("ACCOUNTS-{}", UUID4::new()));
        let mut other_trader = connect_account_event_test(other_trader_id, encoding).await;
        other_trader
            .add_account(&AccountAny::from(initial.clone()))
            .unwrap();
        other_trader.close().unwrap();
        let mut other_account = initial;
        other_account.account_id = AccountId::from("desk:OTHER-001");
        adapter
            .add_account(&AccountAny::from(other_account.clone()))
            .unwrap();

        let mut cache = Cache::default();
        cache.add_account(account.clone()).unwrap();
        cache.set_database(Box::new(adapter));

        cache
            .purge_account_events(UnixNanos::from(u64::MAX), 0, false)
            .unwrap();
        cache
            .purge_account_events(UnixNanos::from(u64::MAX), 0, true)
            .unwrap();
        let expected = cache.account(&account.id()).unwrap().clone();
        cache.dispose();

        let mut restarted = connect_account_event_test(trader_id, encoding).await;
        let key = format!("accounts:{}", account.id());
        let mut connection = restarted.database.con.clone();
        let physical_key = format!("{}:{key}", restarted.database.trader_key);
        let namespace = format!("{}:*", restarted.database.trader_key);
        let mut keys: Vec<String> = connection.keys(namespace).await.unwrap();
        keys.sort_unstable();

        let mut expected_keys = vec![
            physical_key.clone(),
            format!(
                "{}:accounts:{}",
                restarted.database.trader_key, other_account.account_id
            ),
        ];
        expected_keys.extend(
            other_account
                .currencies()
                .map(|currency| format!("{}:currencies:{currency}", restarted.database.trader_key)),
        );

        expected_keys.sort_unstable();
        expected_keys.dedup();
        assert_eq!(keys, expected_keys);
        let stored: Vec<Bytes> = connection.lrange(&physical_key, 0, -1).await.unwrap();
        assert_eq!(stored.len(), 2);
        let payloads = restarted.database.read(&key).await.unwrap();
        assert_eq!(payloads, stored);
        assert!(payloads[0].starts_with(b"\x00nautilus-account-checkpoint-v1\x00"));
        assert_eq!(
            payloads[1],
            Bytes::from(DatabaseQueries::serialize_payload(encoding, &update).unwrap()),
        );
        let mut loaded = restarted
            .load_account(&account.id())
            .await
            .unwrap()
            .unwrap();

        if account_type == AccountType::Wallet {
            assert_eq!(Currency::try_from_str("REDISWALLET"), None);
        }

        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(
            restarted
                .load_account(&other_account.account_id)
                .await
                .unwrap()
                .unwrap()
                .events(),
            vec![other_account],
        );
        assert_eq!(
            other_trader
                .load_account(&account.id())
                .await
                .unwrap()
                .unwrap()
                .events(),
            vec![account.events()[0].clone()],
        );

        let mut next = update;
        next.event_id = UUID4::new();
        next.ts_event = initial_account.last_event().unwrap().ts_event;
        next.ts_init = UnixNanos::from(13);
        loaded.apply(next.clone()).unwrap();
        restarted.update_account(&loaded).unwrap();
        restarted.close().unwrap();
        let mut restarted = connect_account_event_test(trader_id, encoding).await;
        let after_append = restarted
            .load_account(&account.id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(after_append).unwrap(),
            serde_json::to_value(&loaded).unwrap()
        );

        restarted.close().unwrap();
        let mut recreated = connect_account_event_test(trader_id, encoding).await;
        let new_account = initial_account;
        recreated.database.delete(key, None).unwrap();
        recreated.add_account(&new_account).unwrap();
        recreated.close().unwrap();
        let loaded = recreated
            .load_account(&account.id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(new_account).unwrap()
        );
        clear_test_trader(&recreated).await;
        clear_test_trader(&other_trader).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_purge_keeps_newer_events_in_append_order() {
        let _guard = redis_test_mutex().lock().await;
        let encoding = SerializationEncoding::Json;
        let trader_id = TraderId::from(format!("ACCOUNTS-{}", UUID4::new()));
        let mut adapter = connect_account_event_test(trader_id, encoding).await;
        let mut first = cash_account_state_multi();
        first.ts_event = UnixNanos::from(10_000_000_000);
        first.ts_init = first.ts_event;
        let mut account = AccountAny::from(first.clone());
        adapter.add_account(&account).unwrap();

        let mut retained = Vec::new();

        for (ts_event, ts_init) in [
            (19_000_000_000, 20_000_000_000),
            (11_000_000_000, 21_000_000_000),
        ] {
            let mut state = cash_account_state_multi_changed_btc();
            state.event_id = UUID4::new();
            state.ts_event = UnixNanos::from(ts_event);
            state.ts_init = UnixNanos::from(ts_init);
            account.apply(state.clone()).unwrap();
            adapter.update_account(&account).unwrap();
            retained.push(state);
        }

        let mut delayed = first.clone();
        delayed.event_id = UUID4::new();
        delayed.ts_event = UnixNanos::from(1);
        delayed.ts_init = UnixNanos::from(22_000_000_000);
        account.apply(delayed).unwrap();
        adapter.update_account(&account).unwrap();
        adapter.close().unwrap();

        let backing = connect_account_event_test(trader_id, encoding).await;
        let mut cache = Cache::new(None, Some(Box::new(backing)));
        cache.cache_accounts().await.unwrap();
        cache
            .purge_account_events(UnixNanos::from(20_000_000_000), 10, true)
            .unwrap();
        cache.dispose();

        let mut restarted = connect_account_event_test(trader_id, encoding).await;
        let payloads = restarted
            .database
            .read(&format!("accounts:{}", account.id()))
            .await
            .unwrap();
        let expected_payloads: Vec<_> = retained
            .iter()
            .map(|event| Bytes::from(DatabaseQueries::serialize_payload(encoding, event).unwrap()))
            .collect();
        assert_eq!(payloads.len(), expected_payloads.len() + 1);
        assert_eq!(&payloads[1..], expected_payloads);
        let loaded = restarted
            .load_account(&account.id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.balances(), account.balances());
        restarted.close().unwrap();
        clear_test_trader(&restarted).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_persistence_without_scripting_permissions() {
        let _guard = redis_test_mutex().lock().await;
        let mut con = create_redis_connection("account-acl-test", &redis_cache_config())
            .await
            .unwrap();
        let username = format!("account-acl-test-{}", UUID4::new());
        let password = UUID4::new().to_string();
        let trader_id = TraderId::from(format!("ACL-{}", UUID4::new()));
        let trader_key = format!("trader-{trader_id}");
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg("on")
            .arg(format!(">{password}"))
            .arg(format!("~{trader_key}:*"))
            .arg(&[
                "+info", "+lrange", "+rpush", "+rpushx", "+set", "+del", "+multi", "+exec",
            ])
            .exec_async(&mut con)
            .await
            .unwrap();

        let config = RedisCacheConfig {
            username: Some(username.clone()),
            password: Some(password),
            ..redis_cache_config()
        };

        let database =
            RedisCacheDatabase::new(trader_id, UUID4::new(), CacheConfig::default(), config)
                .await
                .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let initial = cash_account_state_multi();
        let mut next = cash_account_state_multi_changed_btc();
        next.event_id = UUID4::new();
        let mut account = AccountAny::from(initial);
        adapter.add_account(&account).unwrap();
        account.apply(next.clone()).unwrap();
        adapter.update_account(&account).unwrap();
        adapter.update_account(&account).unwrap();
        adapter
            .purge_account_events(&account.id(), &[], UnixNanos::from(u64::MAX), 0)
            .unwrap();
        adapter.close().unwrap();
        let restored = adapter.load_account(&account.id()).await.unwrap().unwrap();

        let removed: usize = redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&username)
            .query_async(&mut con)
            .await
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(restored.balances(), account.balances());
        assert_eq!(restored.events(), vec![next]);
        let keys: Vec<String> = con.keys(format!("{trader_key}:*")).await.unwrap();
        con.del::<_, ()>(keys).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_update_does_not_create_missing_list() {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("ACCOUNT-MISSING-{}", UUID4::new()));
        let mut adapter = connect_account_event_test(trader_id, SerializationEncoding::Json).await;
        let account = AccountAny::from(cash_account_state_multi());

        adapter.update_account(&account).unwrap();
        adapter.close().unwrap();

        let loaded = adapter.load_account(&account.id()).await.unwrap();
        assert!(loaded.is_none());
        clear_test_trader(&adapter).await;
    }

    #[rstest]
    #[case::ordinary("REDISACCT", false)]
    #[case::delayed("REDISACCT2", true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_purge_resolves_unregistered_persisted_currency(
        #[case] code: &str,
        #[case] delay: bool,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("ACCOUNT-CURRENCY-{}", UUID4::new()));
        let mut adapter = connect_account_event_test(trader_id, SerializationEncoding::Json).await;

        let currency = Currency::new(code, 6, 0, "Test account currency", CurrencyType::Crypto);

        adapter.add_currency(&Currency::BTC()).unwrap();
        adapter.add_currency(&currency).unwrap();
        let mut first = cash_account_state_multi();
        let mut next = first.clone();
        next.event_id = UUID4::new();
        for (state, value) in [(&mut first, 61), (&mut next, 53)] {
            let total = Money::from_decimal_native(Decimal::new(value, 0), currency).unwrap();
            state.balances = vec![AccountBalance::new(total, Money::zero(currency), total)];
        }

        let mut account = AccountAny::from(first);
        adapter.add_account(&account).unwrap();
        account.apply(next.clone()).unwrap();
        adapter.update_account(&account).unwrap();
        adapter.close().unwrap();
        assert_eq!(Currency::try_from_str(code), None);

        let redis_config = if delay {
            redis_with_delayed_commands(&[b"SCAN\r\n", b"MGET\r\n"], Duration::from_secs(3))
                .await
                .1
        } else {
            redis_cache_config()
        };

        let config = CacheConfig {
            bulk_read_batch_size: Some(1),
            ..Default::default()
        };

        let database = RedisCacheDatabase::new(trader_id, UUID4::new(), config, redis_config)
            .await
            .unwrap();
        let mut compactor = RedisCacheDatabaseAdapter { database };

        let now = UnixNanos::from(u64::MAX);
        compactor
            .purge_account_events(&account.id(), &[], now, 0)
            .unwrap();

        let close = get_runtime().spawn(async move { compactor.close() });
        tokio::time::timeout(Duration::from_secs(20), close)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        account.purge_account_events(now, 0);

        let key = format!("accounts:{}", account.id());
        let rows = adapter.database.read(&key).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with(b"\x00nautilus-account-checkpoint-v1\x00"));
        let retained: AccountState =
            DatabaseQueries::deserialize_payload(SerializationEncoding::Json, &rows[1]).unwrap();
        assert_eq!(retained.event_id, next.event_id);

        let loaded = adapter.load_all().await.unwrap();
        assert_eq!(
            serde_json::to_value(&loaded.accounts[&account.id()]).unwrap(),
            serde_json::to_value(&account).unwrap(),
        );
        clear_test_trader(&adapter).await;
    }

    async fn connect_account_event_test(
        trader_id: TraderId,
        encoding: SerializationEncoding,
    ) -> RedisCacheDatabaseAdapter {
        let config = CacheConfig {
            encoding,
            buffer_interval_ms: Some(10),
            timestamps_as_iso8601: true,
            ..Default::default()
        };

        let database =
            RedisCacheDatabase::new(trader_id, UUID4::new(), config, redis_cache_config())
                .await
                .unwrap();
        RedisCacheDatabaseAdapter { database }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "integration test verifies order deletion across every Redis index"
    )]
    #[tokio::test]
    async fn test_delete_order_cleans_up_indexes() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = crypto_perpetual_ethusdt();
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();

        let client_order_id = order.client_order_id();
        let order_id_str = client_order_id.to_string();
        let trader_key = &adapter.database.trader_key;

        // Set up test data in Redis indexes to verify deletion
        let mut conn = adapter.database.con.clone();

        // Add to various indexes
        let index_keys = [
            format!("{trader_key}:index:order_ids"),
            format!("{trader_key}:index:orders"),
            format!("{trader_key}:index:orders_open"),
            format!("{trader_key}:index:orders_closed"),
            format!("{trader_key}:index:orders_emulated"),
            format!("{trader_key}:index:orders_inflight"),
        ];

        // Add to set-based indexes
        for index_key in &index_keys {
            let _: () = conn.sadd(index_key, &order_id_str).await.unwrap();
        }

        // Add to hash-based indexes
        let hash_keys = [
            format!("{trader_key}:index:order_position"),
            format!("{trader_key}:index:order_client"),
        ];

        for hash_key in &hash_keys {
            let _: () = conn
                .hset(hash_key, &order_id_str, "test_value")
                .await
                .unwrap();
        }

        // Wait for all Redis set/hash operations to complete
        let conn_clone = conn.clone();
        let index_keys_clone = index_keys.clone();
        let hash_keys_clone = hash_keys.clone();
        let order_id_str_clone = order_id_str.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let index_keys = index_keys_clone.clone();
                let hash_keys = hash_keys_clone.clone();
                let order_id_str = order_id_str_clone.clone();
                async move {
                    // Check all set-based indexes
                    for index_key in &index_keys {
                        let exists: bool = conn.sismember(index_key, &order_id_str).await.unwrap();
                        if !exists {
                            return false;
                        }
                    }
                    // Check all hash-based indexes
                    for hash_key in &hash_keys {
                        let exists: bool = conn.hexists(hash_key, &order_id_str).await.unwrap();
                        if !exists {
                            return false;
                        }
                    }
                    true
                }
            },
            Duration::from_secs(2),
        )
        .await;

        // Verify indexes contain the order ID before deletion
        for index_key in &index_keys {
            let exists: bool = conn.sismember(index_key, &order_id_str).await.unwrap();
            assert!(exists, "Order ID should exist in index {index_key}");
        }

        for hash_key in &hash_keys {
            let exists: bool = conn.hexists(hash_key, &order_id_str).await.unwrap();
            assert!(exists, "Order ID should exist in hash {hash_key}");
        }

        // Delete the order
        adapter.delete_order(&client_order_id).unwrap();

        // Wait until all indexes no longer contain the order ID
        let conn_clone = conn.clone();
        let index_keys_clone = index_keys.clone();
        let hash_keys_clone = hash_keys.clone();
        let order_id_str_clone = order_id_str.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let index_keys = index_keys_clone.clone();
                let hash_keys = hash_keys_clone.clone();
                let order_id_str = order_id_str_clone.clone();
                async move {
                    // Check all set-based indexes
                    for index_key in &index_keys {
                        let exists: bool = conn.sismember(index_key, &order_id_str).await.unwrap();
                        if exists {
                            return false;
                        }
                    }
                    // Check all hash-based indexes
                    for hash_key in &hash_keys {
                        let exists: bool = conn.hexists(hash_key, &order_id_str).await.unwrap();
                        if exists {
                            return false;
                        }
                    }
                    true
                }
            },
            Duration::from_secs(2),
        )
        .await;

        // Verify final state
        for index_key in &index_keys {
            let exists: bool = conn.sismember(index_key, &order_id_str).await.unwrap();
            assert!(!exists, "Order ID should be removed from index {index_key}");
        }

        for hash_key in &hash_keys {
            let exists: bool = conn.hexists(hash_key, &order_id_str).await.unwrap();
            assert!(!exists, "Order ID should be removed from hash {hash_key}");
        }

        // Final cleanup
        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test]
    async fn test_delete_position_cleans_up_indexes() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let position_id = PositionId::new("P-INDEX-TEST");
        let position_id_str = position_id.to_string();
        let trader_key = &adapter.database.trader_key;

        // Set up test data in Redis indexes to verify deletion
        let mut conn = adapter.database.con.clone();

        // Add to position indexes
        let index_keys = [
            format!("{trader_key}:index:positions"),
            format!("{trader_key}:index:positions_open"),
            format!("{trader_key}:index:positions_closed"),
        ];

        for index_key in &index_keys {
            let _: () = conn.sadd(index_key, &position_id_str).await.unwrap();
        }

        // Wait for all Redis set operations to complete
        let conn_clone = conn.clone();
        let index_keys_clone = index_keys.clone();
        let position_id_str_clone = position_id_str.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let index_keys = index_keys_clone.clone();
                let position_id_str = position_id_str_clone.clone();
                async move {
                    for index_key in &index_keys {
                        let exists: bool =
                            conn.sismember(index_key, &position_id_str).await.unwrap();

                        if !exists {
                            return false;
                        }
                    }
                    true
                }
            },
            Duration::from_secs(2),
        )
        .await;

        // Verify indexes contain the position ID before deletion
        for index_key in &index_keys {
            let exists: bool = conn.sismember(index_key, &position_id_str).await.unwrap();
            assert!(exists, "Position ID should exist in index {index_key}");
        }

        // Delete the position
        adapter.delete_position(&position_id).unwrap();

        // Wait until all indexes no longer contain the position ID
        let conn_clone = conn.clone();
        let index_keys_clone = index_keys.clone();
        let position_id_str_clone = position_id_str.clone();
        wait_until_async(
            move || {
                let mut conn = conn_clone.clone();
                let index_keys = index_keys_clone.clone();
                let position_id_str = position_id_str_clone.clone();
                async move {
                    for index_key in &index_keys {
                        let exists: bool =
                            conn.sismember(index_key, &position_id_str).await.unwrap();

                        if exists {
                            return false;
                        }
                    }
                    true
                }
            },
            Duration::from_secs(2),
        )
        .await;

        // Verify final state
        for index_key in &index_keys {
            let exists: bool = conn.sismember(index_key, &position_id_str).await.unwrap();
            assert!(
                !exists,
                "Position ID should be removed from index {index_key}"
            );
        }

        // Final cleanup
        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test]
    async fn test_debug_real_index_deletion() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = crypto_perpetual_ethusdt();
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();

        let client_order_id = order.client_order_id();
        let order_id_str = client_order_id.to_string();
        let trader_key = &adapter.database.trader_key;

        let mut conn = adapter.database.con.clone();

        // Set up test data exactly like real usage - just one index to test
        let test_index_key = format!("{trader_key}:index:orders");
        let _: () = conn.sadd(&test_index_key, &order_id_str).await.unwrap();

        println!("=== BEFORE DELETION ===");
        println!("Order ID: {order_id_str}");
        println!("Test index key: {test_index_key}");

        // Verify setup
        let exists_before: bool = conn
            .sismember(&test_index_key, &order_id_str)
            .await
            .unwrap();
        println!("Order ID exists in index before deletion: {exists_before}");
        assert!(exists_before);

        // Check all keys that match our pattern
        let all_keys: Vec<String> = conn.keys(format!("{trader_key}:*")).await.unwrap();
        println!("All Redis keys before deletion: {all_keys:?}");

        // Delete the order
        println!("\n=== DELETING ORDER ===");
        adapter.delete_order(&client_order_id).unwrap();

        // Wait for deletion to be processed
        wait_until_async(
            || {
                let mut conn = conn.clone();
                let test_index_key = test_index_key.clone();
                let order_id_str = order_id_str.clone();
                async move {
                    let exists: bool = conn
                        .sismember(&test_index_key, &order_id_str)
                        .await
                        .unwrap_or(true);
                    !exists
                }
            },
            Duration::from_secs(2),
        )
        .await;

        println!("\n=== AFTER DELETION ===");
        let exists_after: bool = conn
            .sismember(&test_index_key, &order_id_str)
            .await
            .unwrap();
        println!("Order ID exists in index after deletion: {exists_after}");

        // Check all keys again
        let all_keys_after: Vec<String> = conn.keys(format!("{trader_key}:*")).await.unwrap();
        println!("All Redis keys after deletion: {all_keys_after:?}");

        // Check what's actually in the index now
        let index_members: Vec<String> = conn.smembers(&test_index_key).await.unwrap();
        println!("Index members after deletion: {index_members:?}");

        // This will fail if index cleanup isn't working
        assert!(!exists_after, "Order ID should be removed from index");

        // Final cleanup
        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    /// Tests that the buffer flushes on a timer even when no new messages arrive.
    /// This verifies the fix for issue #3426 where blocking on channel receive
    /// prevented time-based buffer flushing during idle periods.
    #[tokio::test]
    async fn test_buffer_flushes_on_interval_when_idle() {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from("test-trader");
        let instance_id = UUID4::new();

        let config = CacheConfig {
            buffer_interval_ms: Some(50),
            ..Default::default()
        };

        let mut database =
            RedisCacheDatabase::new(trader_id, instance_id, config, redis_cache_config())
                .await
                .expect("Failed to create database");
        database.flushdb().await;

        let trader_key = database.trader_key.clone();
        let test_key = "general:test_key";

        let expected_key = format!("{trader_key}:{test_key}");

        database
            .insert(test_key.to_string(), Some(vec![Bytes::from("test_data")]))
            .unwrap();

        // Buffer should flush on timer even with no further messages
        let conn = database.con.clone();
        let expected_key_clone = expected_key.clone();
        wait_until_async(
            move || {
                let mut conn = conn.clone();
                let expected_key = expected_key_clone.clone();
                async move { conn.exists(&expected_key).await.unwrap_or(false) }
            },
            Duration::from_secs(2),
        )
        .await;

        let mut conn = database.con.clone();
        let exists: bool = conn.exists(&expected_key).await.unwrap();

        assert!(
            exists,
            "Data should be flushed to Redis after buffer interval even when idle"
        );
    }

    /// Tests that with `buffer_interval_ms = 0`, data is flushed immediately
    /// without waiting for a timer.
    #[tokio::test]
    async fn test_buffer_flushes_immediately_with_zero_interval() {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from("test-trader");
        let instance_id = UUID4::new();

        let config = CacheConfig {
            buffer_interval_ms: Some(0),
            ..Default::default()
        };

        let mut database =
            RedisCacheDatabase::new(trader_id, instance_id, config, redis_cache_config())
                .await
                .expect("Failed to create database");
        database.flushdb().await;

        let trader_key = database.trader_key.clone();
        let test_key = "general:immediate_test";

        let expected_key = format!("{trader_key}:{test_key}");

        database
            .insert(test_key.to_string(), Some(vec![Bytes::from("test_data")]))
            .unwrap();

        // Brief delay for async task processing
        let conn = database.con.clone();
        let expected_key_clone = expected_key.clone();
        wait_until_async(
            move || {
                let mut conn = conn.clone();
                let expected_key = expected_key_clone.clone();
                async move { conn.exists(&expected_key).await.unwrap_or(false) }
            },
            Duration::from_secs(2),
        )
        .await;

        let mut conn = database.con.clone();
        let exists: bool = conn.exists(&expected_key).await.unwrap();

        assert!(
            exists,
            "Data should be flushed immediately with zero buffer interval"
        );
    }

    #[tokio::test]
    async fn test_buffer_drains_on_close() {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("CLOSE-{}", UUID4::new()));
        let instance_id = UUID4::new();

        let config = CacheConfig {
            buffer_interval_ms: Some(60_000),
            ..Default::default()
        };

        let database =
            RedisCacheDatabase::new(trader_id, instance_id, config, redis_cache_config())
                .await
                .expect("Failed to create database");
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let test_key = "general:close_test";
        let redis_key = format!("{}:{test_key}", adapter.database.trader_key);
        let payload = Bytes::from_static(b"test_data");

        adapter
            .database
            .insert(test_key.to_string(), Some(vec![payload.clone()]))
            .unwrap();

        let mut conn = adapter.database.con.clone();
        let before: Option<Vec<u8>> = conn.get(&redis_key).await.unwrap();

        let close = get_runtime().spawn(async move {
            adapter.close().unwrap();
            adapter.close().unwrap();
            adapter
        });

        let mut adapter = tokio::time::timeout(Duration::from_secs(10), close)
            .await
            .unwrap()
            .unwrap();
        let after = adapter.database.read(test_key).await.unwrap();
        let removed: usize = conn.del(&redis_key).await.unwrap();

        assert_eq!(before, None);
        assert_eq!(after, vec![payload]);
        assert_eq!(removed, 1);
    }

    #[rstest]
    #[case::healthy(false)]
    #[case::partial_transaction(true)]
    #[tokio::test]
    async fn test_close_drains_while_redis_writes_make_progress(#[case] partial: bool) {
        let _guard = redis_test_mutex().lock().await;
        let id = UUID4::new();
        let trader_id = TraderId::from(format!("CLOSE-{id}"));
        let (mut admin, config) =
            redis_with_delayed_commands(&[b"EXEC\r\n"], Duration::from_secs(2)).await;

        let database = RedisCacheDatabase::new(trader_id, id, CacheConfig::default(), config)
            .await
            .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let trader_key = adapter.database.trader_key.clone();
        let source_key = format!("{trader_key}:index:positions_replay_source");

        if partial {
            admin
                .set::<_, _, ()>(&source_key, "not a hash")
                .await
                .unwrap();
        }

        let positions = ["P-1", "P-2", "P-3"];
        let payloads =
            positions.map(|id| Bytes::from(format!(r#"{{"replay_state":{{"id":"{id}"}}}}"#)));
        for (id, payload) in positions.iter().zip(&payloads) {
            adapter
                .database
                .insert(
                    format!("snapshots:positions:{id}"),
                    Some(vec![payload.clone()]),
                )
                .unwrap();
        }

        let close = get_runtime().spawn(async move { adapter.close() });
        let outcome = tokio::time::timeout(Duration::from_secs(15), close)
            .await
            .unwrap()
            .unwrap();
        let keys = positions.map(|id| format!("{trader_key}:snapshots:positions:{id}"));
        let mut snapshots = Vec::new();

        for key in &keys {
            let stored: Vec<Bytes> = admin.lrange(key, 0, -1).await.unwrap();
            snapshots.push(stored);
        }

        let _: () = admin.del((&keys, &source_key)).await.unwrap();

        if partial {
            let error = outcome.unwrap_err();
            assert_eq!(
                error.to_string(),
                "Redis cache writer failed to persist pending writes"
            );
            let error = error.downcast::<redis::RedisError>().unwrap();
            assert_eq!(error.code(), Some("WRONGTYPE"));
        } else {
            outcome.unwrap();
        }

        assert_eq!(snapshots, payloads.map(|payload| vec![payload]));
    }

    #[tokio::test]
    async fn test_close_drains_after_a_slow_redis_read_for_an_account_write() {
        let _guard = redis_test_mutex().lock().await;
        let id = UUID4::new();
        let trader_id = TraderId::from(format!("CLOSE-{id}"));
        let (mut admin, config) =
            redis_with_delayed_commands(&[b"LRANGE\r\n", b"RPUSH\r\n"], Duration::from_secs(3))
                .await;

        let cache_config = CacheConfig {
            timestamps_as_iso8601: true,
            ..Default::default()
        };

        let database = RedisCacheDatabase::new(trader_id, id, cache_config, config)
            .await
            .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let event = cash_account_state_multi();
        let trader_key = adapter.database.trader_key.clone();
        let key = format!("{trader_key}:accounts:{}", event.account_id);
        let payload =
            DatabaseQueries::serialize_payload(SerializationEncoding::Json, &event).unwrap();
        adapter.add_account(&AccountAny::from(event)).unwrap();
        let close = get_runtime().spawn(async move { adapter.close() });
        let outcome = tokio::time::timeout(Duration::from_secs(15), close)
            .await
            .unwrap()
            .unwrap();
        let stored: Vec<Bytes> = admin.lrange(&key, 0, -1).await.unwrap();

        outcome.unwrap();
        let keys: Vec<String> = admin.keys(format!("{trader_key}:*")).await.unwrap();
        let _: () = admin.del(keys).await.unwrap();
        assert_eq!(stored, [Bytes::from(payload)]);
    }

    async fn redis_with_delayed_commands(
        commands: &'static [&'static [u8]],
        delay: Duration,
    ) -> (redis::aio::ConnectionManager, RedisCacheConfig) {
        redis_proxy(move |line| ControlFlow::Continue(commands.contains(&line).then_some(delay)))
            .await
    }

    /// Proxies Redis and drops the connection at each of the first `count` request lines that
    /// contain `needle`, counting the connections dropped.
    async fn redis_dropping_connections_at(
        needle: String,
        count: usize,
    ) -> (
        redis::aio::ConnectionManager,
        RedisCacheConfig,
        Arc<AtomicUsize>,
    ) {
        let dropped = Arc::new(AtomicUsize::new(0));
        let (admin, config) = redis_proxy({
            let dropped = Arc::clone(&dropped);
            move |line| {
                let matches = line
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes());

                if matches && dropped.load(Ordering::SeqCst) < count {
                    dropped.fetch_add(1, Ordering::SeqCst);
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(None)
                }
            }
        })
        .await;

        // The default retries let the connection recover
        let config = RedisCacheConfig {
            number_of_retries: RedisCacheConfig::default().number_of_retries,
            ..config
        };

        (admin, config, dropped)
    }

    /// Proxies Redis, passing each request line to `on_line`, which can delay it or drop its
    /// connection.
    async fn redis_proxy(
        on_line: impl Fn(&[u8]) -> ControlFlow<(), Option<Duration>> + Send + Sync + 'static,
    ) -> (redis::aio::ConnectionManager, RedisCacheConfig) {
        let on_line = Arc::new(on_line);
        let config = redis_cache_config();
        let admin = create_redis_connection("cache-proxy-test", &config)
            .await
            .unwrap();
        let port = config.port.unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let (request, mut client) = client.into_split();
                let (mut response, mut server) = server.into_split();
                let on_line = Arc::clone(&on_line);

                tokio::spawn(async move {
                    let forward_requests = async {
                        let mut request = BufReader::new(request);
                        let mut line = Vec::new();
                        while request.read_until(b'\n', &mut line).await? != 0 {
                            match on_line(&line) {
                                ControlFlow::Break(()) => break,
                                ControlFlow::Continue(None) => {}
                                ControlFlow::Continue(Some(delay)) => {
                                    tokio::time::sleep(delay).await;
                                }
                            }

                            server.write_all(&line).await?;
                            line.clear();
                        }

                        Ok::<_, std::io::Error>(())
                    };

                    tokio::select! {
                        _ = tokio::io::copy(&mut response, &mut client) => {}
                        _ = forward_requests => {}
                    }
                });
            }
        });

        let config = RedisCacheConfig {
            host: Some("127.0.0.1".to_string()),
            port: Some(proxy_port),
            ..config
        };

        (admin, config)
    }

    #[rstest]
    #[case::command_error(false)]
    #[case::exec_rejected(true)]
    #[tokio::test]
    async fn test_close_reports_failed_final_redis_batch(#[case] deny_exec: bool) {
        let _guard = redis_test_mutex().lock().await;
        let id = UUID4::new();
        let trader_id = TraderId::from(format!("CLOSE-{id}"));
        let username = format!("cache-close-{id}");
        let password = UUID4::new().to_string();
        let redis_config = redis_cache_config();
        let mut admin = create_redis_connection("cache-close-error-test", &redis_config)
            .await
            .unwrap();

        let exec_permission = if deny_exec { "-exec" } else { "+exec" };
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg(&["on", "+info", "+multi", "+rpush", exec_permission])
            .arg(format!(">{password}"))
            .arg(format!("~trader-{trader_id}:*"))
            .exec_async(&mut admin)
            .await
            .unwrap();

        let redis_config = RedisCacheConfig {
            username: Some(username.clone()),
            password: Some(password),
            ..redis_config
        };

        let config = CacheConfig {
            buffer_interval_ms: Some(60_000),
            ..Default::default()
        };

        let database = RedisCacheDatabase::new(trader_id, id, config, redis_config)
            .await
            .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let key = format!("{}:orders:close-test", adapter.database.trader_key);
        let value = "not an order list";
        let _: () = admin.set(&key, value).await.unwrap();
        adapter
            .database
            .insert(
                "orders:close-test".to_string(),
                Some(vec![Bytes::from_static(b"event")]),
            )
            .unwrap();

        let outcome = adapter.close();
        let stored: String = admin.get(&key).await.unwrap();
        let _: () = admin.del(&key).await.unwrap();
        redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&username)
            .exec_async(&mut admin)
            .await
            .unwrap();

        let error = outcome.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Redis cache writer failed to persist pending writes"
        );
        let redis_error = error.downcast::<redis::RedisError>().unwrap();

        if deny_exec {
            assert!(
                matches!(redis_error.code(), Some("EXECABORT" | "NOPERM")),
                "Expected Redis EXEC rejection, was {redis_error}"
            );
            let detail = redis_error.detail().unwrap();
            assert!(detail.contains("no permissions"), "{redis_error}");
            assert!(detail.contains("'exec' command"), "{redis_error}");
        } else {
            assert_eq!(redis_error.code(), Some("WRONGTYPE"), "{redis_error}");
        }

        assert_eq!(stored, value);
        adapter.close().unwrap();
    }

    #[tokio::test]
    async fn test_close_times_out_while_redis_writer_reconnects() {
        let _guard = redis_test_mutex().lock().await;
        let id = UUID4::new();
        let username = format!("cache-close-{id}");
        let password = UUID4::new().to_string();
        let trader_id = TraderId::from(format!("CLOSE-{id}"));
        let redis_config = redis_cache_config();
        let mut admin = create_redis_connection("cache-close-test", &redis_config)
            .await
            .unwrap();
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg(&["on", "+info", "+set", "+multi", "+exec"])
            .arg(format!(">{password}"))
            .arg(format!("~trader-{trader_id}:*"))
            .exec_async(&mut admin)
            .await
            .unwrap();

        let config = RedisCacheConfig {
            username: Some(username.clone()),
            password: Some(password),
            max_delay: 1,
            factor: 1_000,
            number_of_retries: RedisCacheConfig::default().number_of_retries,
            ..redis_config
        };

        let database = RedisCacheDatabase::new(trader_id, id, CacheConfig::default(), config)
            .await
            .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let payload = vec![Bytes::from_static(b"cache-close")];
        let trader_key = adapter.database.trader_key.clone();
        let ready_key = format!("{trader_key}:general:ready");
        adapter
            .database
            .insert("general:ready".to_string(), Some(payload.clone()))
            .unwrap();
        wait_until_async(
            || {
                let mut conn = admin.clone();
                let key = &ready_key;
                async move { conn.exists(key).await.unwrap() }
            },
            Duration::from_secs(3),
        )
        .await;

        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg("off")
            .exec_async(&mut admin)
            .await
            .unwrap();
        let disconnected: usize = redis::cmd("CLIENT")
            .arg(&["KILL", "USER", &username])
            .query_async(&mut admin)
            .await
            .unwrap();

        for key in ["general:disconnected", "general:reconnecting"] {
            adapter
                .database
                .insert(key.to_string(), Some(payload.clone()))
                .unwrap();
        }

        let (close_tx, close_rx) = tokio::sync::oneshot::channel();

        let _close = std::thread::spawn(move || {
            let first = adapter.close();
            let after_close = adapter
                .database
                .insert("general:closed".to_string(), Some(payload));
            let second = adapter.close();
            let _ = close_tx.send((first, after_close, second));
        });

        let closed = tokio::time::timeout(Duration::from_secs(10), close_rx).await;

        redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&username)
            .exec_async(&mut admin)
            .await
            .unwrap();
        let keys = ["ready", "disconnected", "reconnecting", "closed"]
            .map(|key| format!("{trader_key}:general:{key}"));
        let _: () = admin.del(&keys).await.unwrap();

        let (first, after_close, second) = closed.expect("Cache writer did not close").unwrap();
        assert_eq!(disconnected, 2);
        assert_eq!(
            first.unwrap_err().to_string(),
            "Redis cache writer made no progress for 5s during shutdown, pending writes may not have been persisted"
        );
        assert_eq!(
            after_close.unwrap_err().to_string(),
            "Failed to send to channel: channel closed"
        );
        second.unwrap();
    }

    /// Tests `add_custom_data` and `load_custom_data` roundtrip with filtering by `type_name`
    /// and identifier.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_and_load_custom_data_roundtrip() {
        let _guard = redis_test_mutex().lock().await;
        ensure_stub_custom_data_registered();
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let data = stub_custom_data(1000, 42, None, Some("id1".to_string()));
        let data_type = DataType::new("StubCustomData", None, Some("id1".to_string()));

        adapter
            .add_custom_data(&data)
            .expect("add_custom_data failed");

        let conn = adapter.database.con.clone();
        let custom_pattern = format!("{}:custom:*", adapter.database.trader_key);
        wait_until_async(
            move || {
                let mut conn = conn.clone();
                let custom_pattern = custom_pattern.clone();
                async move {
                    let keys: Vec<String> = conn.keys(custom_pattern).await.unwrap_or_default();
                    keys.len() == 1
                }
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = adapter
            .load_custom_data(&data_type)
            .expect("load_custom_data failed");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], data);

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    /// Tests that `load_custom_data` returns only items matching the requested `DataType`
    /// (identifier filter).
    #[tokio::test(flavor = "multi_thread")]
    async fn test_load_custom_data_filters_by_identifier() {
        let _guard = redis_test_mutex().lock().await;
        ensure_stub_custom_data_registered();
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let data1 = stub_custom_data(2000, 1, None, Some("id1".to_string()));
        let data2 = stub_custom_data(2001, 2, None, Some("id2".to_string()));
        adapter.add_custom_data(&data1).unwrap();
        adapter.add_custom_data(&data2).unwrap();

        let data_type1 = DataType::new("StubCustomData", None, Some("id1".to_string()));
        let data_type2 = DataType::new("StubCustomData", None, Some("id2".to_string()));

        let conn = adapter.database.con.clone();
        let custom_pattern = format!("{}:custom:*", adapter.database.trader_key);
        wait_until_async(
            move || {
                let mut conn = conn.clone();
                let custom_pattern = custom_pattern.clone();
                async move {
                    let keys: Vec<String> = conn.keys(custom_pattern).await.unwrap_or_default();
                    keys.len() == 2
                }
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded_id1 = adapter
            .load_custom_data(&data_type1)
            .expect("load_custom_data failed");
        assert_eq!(loaded_id1.len(), 1);
        assert_eq!(loaded_id1[0].data_type.identifier(), Some("id1"));

        let loaded_id2 = adapter
            .load_custom_data(&data_type2)
            .expect("load_custom_data failed");
        assert_eq!(loaded_id2.len(), 1);
        assert_eq!(loaded_id2[0].data_type.identifier(), Some("id2"));

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_index_order_clients_batch_survives_restart() {
        let _guard = redis_test_mutex().lock().await;
        let mut adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let client_a = ClientId::new("CLIENT-A");
        let client_b = ClientId::new("CLIENT-B");
        let order_1 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-REDIS-ORIGIN-001"))
            .build();
        let order_2 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-REDIS-ORIGIN-002"))
            .build();
        let claims = [
            (order_1.client_order_id(), client_a),
            (order_2.client_order_id(), client_b),
        ];

        adapter.add_instrument(&instrument).unwrap();
        adapter.add_order(&order_1, None).unwrap();
        adapter.add_order(&order_2, None).unwrap();
        adapter.index_order_clients(&claims).unwrap();

        wait_until_async(
            || async {
                let index = adapter.load_index_order_client().unwrap();
                adapter
                    .load_order(&order_1.client_order_id())
                    .await
                    .unwrap()
                    .is_some()
                    && adapter
                        .load_order(&order_2.client_order_id())
                        .await
                        .unwrap()
                        .is_some()
                    && index.get(&order_1.client_order_id()) == Some(&client_a)
                    && index.get(&order_2.client_order_id()) == Some(&client_b)
            },
            Duration::from_secs(5),
        )
        .await;

        let restarted_adapter = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let mut cache = Cache::new(None, Some(Box::new(restarted_adapter)));
        cache.cache_orders().await.unwrap();
        cache.build_index();

        assert!(cache.order(&order_1.client_order_id()).is_some());
        assert!(cache.order(&order_2.client_order_id()).is_some());
        assert_eq!(cache.client_id(&order_1.client_order_id()), Some(&client_a));
        assert_eq!(cache.client_id(&order_2.client_order_id()), Some(&client_b));

        cache.dispose();
        adapter.flush().unwrap();
        adapter.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_instrument_close_replacement_survives_restart() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        clear_test_trader(&adapter).await;
        let instrument_id = InstrumentId::from("BINARY-1.POLYMARKET");
        let close = InstrumentClose::new(
            instrument_id,
            Price::from("1.00000"),
            InstrumentCloseType::ContractExpired,
            UnixNanos::from(10),
            UnixNanos::from(11),
        );
        let replacement = InstrumentClose::new(
            close.instrument_id,
            Price::from("0.00000"),
            InstrumentCloseType::EndOfSession,
            UnixNanos::from(20),
            UnixNanos::from(21),
        );
        let mut cache = Cache::new(None, Some(Box::new(adapter)));

        cache.add_instrument_close(close).unwrap();
        cache.add_instrument_close(replacement).unwrap();
        assert_eq!(
            cache.instrument_close(&close.instrument_id),
            Some(&replacement)
        );
        cache.dispose();

        let restarted_adapter = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let mut restarted_cache = Cache::new(None, Some(Box::new(restarted_adapter)));
        restarted_cache.cache_all().await.unwrap();

        assert_eq!(
            restarted_cache.instrument_close(&close.instrument_id),
            Some(&replacement)
        );

        restarted_cache.dispose();
        let mut cleanup = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        clear_test_trader(&cleanup).await;
        cleanup.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_greeks_and_yield_curve_persistence_is_explicitly_unsupported() {
        let mut adapter = connect_redis_cache_adapter().await.unwrap();
        let greeks =
            GreeksData::from_delta(InstrumentId::from("SPY.OPRA"), 0.625, 100.0, 123.into());
        let curve = YieldCurve::new("USD".into(), vec![1.0], vec![0.04], 124.into(), 125.into());
        let greek_error = adapter.add_greeks(&greeks).unwrap_err();
        let curve_error = adapter.add_yield_curve(&curve).unwrap_err();
        assert_eq!(
            greek_error.to_string(),
            "Saving greeks for cache adapter not supported"
        );
        assert_eq!(
            curve_error.to_string(),
            "Saving yield curves for cache adapter not supported"
        );
        assert_eq!(
            adapter.load_greeks().await.unwrap_err().to_string(),
            "Loading greeks for cache adapter not supported"
        );
        assert_eq!(
            adapter.load_yield_curves().await.unwrap_err().to_string(),
            "Loading yield curves for cache adapter not supported"
        );
        adapter.close().unwrap();
    }

    async fn clear_test_trader(adapter: &RedisCacheDatabaseAdapter) {
        let mut conn = adapter.database.con.clone();
        let keys: Vec<String> = conn
            .keys(format!("{}:*", adapter.database.trader_key))
            .await
            .unwrap();
        if !keys.is_empty() {
            conn.del::<_, ()>(&keys).await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_restart_recovery_restores_order_indexes() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let client_id = ClientId::new("BINANCE");

        let expire_time = UnixNanos::from(1_780_360_584_479_000_000_u64);
        let mut order_1 = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("1000.00"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(expire_time)
            .post_only(true)
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-1"))
            .build();
        let order_2 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
            .build();

        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order_1,
            &instrument,
            None,
            Some(PositionId::new("P-1")),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        let mut position = Position::new(&instrument, fill);
        let mut account = AccountAny::from(cash_account_state_multi());

        adapter.add_instrument(&instrument).unwrap();
        adapter.add_order(&order_1, Some(client_id)).unwrap();
        adapter.add_order(&order_2, None).unwrap();
        adapter.add_position(&position).unwrap();
        adapter.add_account(&account).unwrap();
        adapter
            .index_order_position(order_1.client_order_id(), position.id)
            .unwrap();

        let submitted = TestOrderEventStubs::submitted(&order_1, AccountId::new("BINANCE-001"));
        order_1.apply(submitted.clone()).unwrap();
        adapter.update_order(&submitted).unwrap();

        let accepted = TestOrderEventStubs::accepted(
            &order_1,
            AccountId::new("BINANCE-001"),
            VenueOrderId::new("1"),
        );
        order_1.apply(accepted.clone()).unwrap();
        adapter.update_order(&accepted).unwrap();

        let mut update = cash_account_state_multi_changed_btc();
        update.event_id = UUID4::new();
        account.apply(update).unwrap();
        adapter.update_account(&account).unwrap();

        let OrderEventAny::Filled(close_fill) = TestOrderEventStubs::filled(
            &order_2,
            &instrument,
            Some(TradeId::new("E-2")),
            Some(position.id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        position.apply(&close_fill);
        adapter.update_position(&position).unwrap();

        let actor_id = ActorId::new("ACTOR-001");
        assert!(adapter.load_actor(&actor_id).unwrap().is_empty());
        let mut actor_state = AHashMap::new();
        actor_state.insert("A".to_string(), Bytes::from_static(b"1"));
        adapter.update_actor(&actor_id, &actor_state).unwrap();

        let strategy_id = StrategyId::new("S-001");
        assert!(adapter.load_strategy(&strategy_id).unwrap().is_empty());
        let mut strategy_state = AHashMap::new();
        strategy_state.insert("UserState".to_string(), Bytes::from_static(b"1"));
        adapter
            .update_strategy(&strategy_id, &strategy_state)
            .unwrap();

        adapter.snapshot_order_state(&order_1).unwrap();
        adapter
            .snapshot_position_state(
                &position,
                UnixNanos::from(2_000_000_000),
                Some(Money::from("1 USD")),
            )
            .unwrap();
        adapter.heartbeat(UnixNanos::from(1_000_000_000)).unwrap();

        // Wait until the asynchronous writes land in Redis
        wait_until_async(
            || async {
                adapter.load_orders().await.unwrap().len() == 2
                    && adapter.load_positions().await.unwrap().len() == 1
                    && adapter.load_accounts().await.unwrap().len() == 1
                    && adapter
                        .load_order(&order_1.client_order_id())
                        .await
                        .unwrap()
                        .is_some_and(|loaded| loaded.status() == OrderStatus::Accepted)
                    && adapter
                        .load_position(&position.id)
                        .await
                        .unwrap()
                        .is_some_and(|loaded| loaded == position)
                    && adapter
                        .load_account(&account.id())
                        .await
                        .unwrap()
                        .is_some_and(|loaded| loaded == account)
                    && adapter.load_index_order_position().unwrap().len() == 1
                    && adapter.load_index_order_client().unwrap().len() == 1
                    && adapter.load_actor(&actor_id).unwrap() == actor_state
                    && adapter.load_strategy(&strategy_id).unwrap() == strategy_state
            },
            Duration::from_secs(5),
        )
        .await;

        let mut conn = adapter.database.con.clone();
        let encoding = adapter.database.get_encoding();
        let order_snapshot_key = format!(
            "{}:snapshots:orders:{}",
            adapter.database.trader_key,
            order_1.client_order_id()
        );
        let position_snapshot_key = format!(
            "{}:snapshots:positions:{}",
            adapter.database.trader_key, position.id
        );
        let account_key = format!("{}:accounts:{}", adapter.database.trader_key, account.id());
        let order_1_key = format!(
            "{}:orders:{}",
            adapter.database.trader_key,
            order_1.client_order_id()
        );
        let order_2_key = format!(
            "{}:orders:{}",
            adapter.database.trader_key,
            order_2.client_order_id()
        );
        let position_key = format!("{}:positions:{}", adapter.database.trader_key, position.id);
        let heartbeat_key = format!("{}:health:heartbeat", adapter.database.trader_key);

        wait_until_async(
            || {
                let mut conn = adapter.database.con.clone();
                let order_snapshot_key = order_snapshot_key.clone();
                let position_snapshot_key = position_snapshot_key.clone();
                let heartbeat_key = heartbeat_key.clone();

                async move {
                    conn.llen::<_, usize>(&order_snapshot_key)
                        .await
                        .unwrap_or(0)
                        == 1
                        && conn
                            .llen::<_, usize>(&position_snapshot_key)
                            .await
                            .unwrap_or(0)
                            == 1
                        && conn
                            .exists::<_, bool>(&heartbeat_key)
                            .await
                            .unwrap_or(false)
                }
            },
            Duration::from_secs(5),
        )
        .await;

        let account_frames: Vec<Bytes> = conn.lrange(&account_key, 0, -1).await.unwrap();
        let order_1_frames: Vec<Bytes> = conn.lrange(&order_1_key, 0, -1).await.unwrap();
        let order_2_frames: Vec<Bytes> = conn.lrange(&order_2_key, 0, -1).await.unwrap();
        let position_frames: Vec<Bytes> = conn.lrange(&position_key, 0, -1).await.unwrap();
        let order_snapshot_frames: Vec<Bytes> =
            conn.lrange(&order_snapshot_key, 0, -1).await.unwrap();
        let position_snapshot_frames: Vec<Bytes> =
            conn.lrange(&position_snapshot_key, 0, -1).await.unwrap();
        let heartbeat: String = conn.get(&heartbeat_key).await.unwrap();

        let account_events: Vec<AccountState> = account_frames
            .iter()
            .map(|frame| DatabaseQueries::deserialize_payload(encoding, frame).unwrap())
            .collect();
        let order_1_events: Vec<OrderEventAny> = order_1_frames
            .iter()
            .map(|frame| DatabaseQueries::deserialize_payload(encoding, frame).unwrap())
            .collect();
        let order_2_events: Vec<OrderEventAny> = order_2_frames
            .iter()
            .map(|frame| DatabaseQueries::deserialize_payload(encoding, frame).unwrap())
            .collect();
        let position_events: Vec<OrderFilled> = position_frames
            .iter()
            .map(|frame| DatabaseQueries::deserialize_payload(encoding, frame).unwrap())
            .collect();
        let order_snapshot: OrderSnapshot =
            DatabaseQueries::deserialize_payload(encoding, &order_snapshot_frames[0]).unwrap();
        let position_snapshot: PositionSnapshot =
            DatabaseQueries::deserialize_payload(encoding, &position_snapshot_frames[0]).unwrap();

        assert_eq!(account_events, account.events());
        assert_eq!(
            order_1_events,
            order_1.events().into_iter().cloned().collect::<Vec<_>>()
        );
        assert_eq!(
            order_2_events,
            order_2.events().into_iter().cloned().collect::<Vec<_>>()
        );
        assert_eq!(position_events, position.events.clone());
        assert_eq!(order_snapshot.client_order_id, order_1.client_order_id());
        assert_eq!(position_snapshot.position_id, position.id);
        assert_eq!(position_snapshot.ts_init, UnixNanos::from(2_000_000_000));
        assert_eq!(heartbeat, "1970-01-01T00:00:01.000000000Z");

        let order_id = order_1.client_order_id().to_string();
        assert_eq!(
            conn.sismember::<_, _, bool>(
                format!("{}:index:orders_open", adapter.database.trader_key),
                &order_id,
            )
            .await
            .unwrap(),
            order_1.is_open()
        );
        assert_eq!(
            conn.sismember::<_, _, bool>(
                format!("{}:index:orders_closed", adapter.database.trader_key),
                &order_id,
            )
            .await
            .unwrap(),
            order_1.is_closed()
        );
        assert_eq!(
            conn.sismember::<_, _, bool>(
                format!("{}:index:orders_inflight", adapter.database.trader_key),
                &order_id,
            )
            .await
            .unwrap(),
            order_1.is_inflight()
        );

        let position_id = position.id.to_string();
        assert_eq!(
            conn.sismember::<_, _, bool>(
                format!("{}:index:positions_open", adapter.database.trader_key),
                &position_id,
            )
            .await
            .unwrap(),
            position.is_open()
        );
        assert_eq!(
            conn.sismember::<_, _, bool>(
                format!("{}:index:positions_closed", adapter.database.trader_key),
                &position_id,
            )
            .await
            .unwrap(),
            position.is_closed()
        );

        // Simulate a node restart: fresh adapter over the same trader key, fresh cache
        let restarted_adapter = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let mut cache = Cache::new(None, Some(Box::new(restarted_adapter)));
        cache.cache_all().await.unwrap();
        cache.build_index();

        assert_eq!(
            cache.position_id(&order_1.client_order_id()),
            Some(&position.id)
        );
        assert_eq!(
            cache.client_id(&order_1.client_order_id()),
            Some(&client_id)
        );
        assert!(cache.position_id(&order_2.client_order_id()).is_none());
        assert!(cache.client_id(&order_2.client_order_id()).is_none());
        assert!(cache.order(&order_1.client_order_id()).is_some());
        assert!(cache.position(&position.id).is_some());
        let recovered_order = cache
            .order(&order_1.client_order_id())
            .expect("managed GTD order should recover after restart");
        assert_eq!(recovered_order.status(), OrderStatus::Accepted);
        assert_eq!(recovered_order.time_in_force(), TimeInForce::Gtd);
        assert_eq!(recovered_order.expire_time(), Some(expire_time));
        assert!(recovered_order.is_post_only());
        assert_eq!(
            cache.account(&account.id()).map(|loaded| loaded.cloned()),
            Some(account.clone())
        );

        let restarted_node_adapter = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let config = LiveNodeConfig {
            trader_id: TraderId::from("test-trader"),
            timeout_connection: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            delay_post_stop: Duration::ZERO,
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut node = LiveNode::build("RedisRestartNode".to_string(), Some(config)).unwrap();
        node.set_cache_database(Box::new(restarted_node_adapter))
            .unwrap();
        node.start().await.unwrap();

        {
            let node_cache = node.kernel().cache();
            let node_cache = node_cache.borrow();
            assert_eq!(
                node_cache.position_id(&order_1.client_order_id()),
                Some(&position.id)
            );
            assert_eq!(
                node_cache.client_id(&order_1.client_order_id()),
                Some(&client_id)
            );
            assert!(node_cache.order(&order_1.client_order_id()).is_some());
            assert!(node_cache.position(&position.id).is_some());
            assert_eq!(
                node_cache
                    .order(&order_1.client_order_id())
                    .map(|order| order.status()),
                Some(OrderStatus::Accepted)
            );
            assert_eq!(
                node_cache
                    .account(&account.id())
                    .map(|loaded| loaded.cloned()),
                Some(account.clone())
            );
        }

        node.stop().await.unwrap();
        node.dispose();
        drop(node);

        let disabled_node_adapter = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let disabled_config = LiveNodeConfig {
            trader_id: TraderId::from("test-trader"),
            timeout_connection: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            delay_post_stop: Duration::ZERO,
            exec_engine: LiveExecutionEngineConfig {
                load_cache: false,
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut disabled_node =
            LiveNode::build("RedisLoadDisabledNode".to_string(), Some(disabled_config)).unwrap();
        disabled_node
            .set_cache_database(Box::new(disabled_node_adapter))
            .unwrap();
        disabled_node.start().await.unwrap();
        let order_loaded_when_disabled = disabled_node
            .kernel()
            .cache()
            .borrow()
            .order(&order_1.client_order_id())
            .is_some();
        disabled_node.stop().await.unwrap();
        disabled_node.dispose();
        drop(disabled_node);

        assert!(!order_loaded_when_disabled);

        adapter.delete_actor(&actor_id).unwrap();
        adapter.delete_strategy(&strategy_id).unwrap();
        wait_until_async(
            || async {
                adapter.load_actor(&actor_id).unwrap().is_empty()
                    && adapter.load_strategy(&strategy_id).unwrap().is_empty()
            },
            Duration::from_secs(5),
        )
        .await;

        let flush_node_adapter = connect_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let flush_config = LiveNodeConfig {
            trader_id: TraderId::from("test-trader"),
            cache: Some(CacheConfig {
                flush_on_start: true,
                ..Default::default()
            }),
            timeout_connection: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            delay_post_stop: Duration::ZERO,
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut flush_node =
            LiveNode::build("RedisFlushNode".to_string(), Some(flush_config)).unwrap();
        flush_node
            .set_cache_database(Box::new(flush_node_adapter))
            .unwrap();
        let flush_handle = flush_node.handle();

        tokio::spawn(async move {
            wait_until_async(
                || async { flush_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            flush_handle.stop();
        });
        flush_node.run().await.unwrap();
        let order_loaded_after_flush = flush_node
            .kernel()
            .cache()
            .borrow()
            .order(&order_1.client_order_id())
            .is_some();
        flush_node.dispose();

        assert!(!order_loaded_after_flush);

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_and_update_wallet_account() {
        let _guard = redis_test_mutex().lock().await;
        let mut adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        // Distinct account ID: the recovery test above shares this trader's keyspace
        let mut init_state = wallet_account_state();
        init_state.account_id = AccountId::from("WALLET-001");
        let mut account = AccountAny::try_from_state(init_state).unwrap();
        adapter.add_account(&account).unwrap();

        wait_until_async(
            || async { adapter.load_account(&account.id()).await.unwrap().is_some() },
            Duration::from_secs(5),
        )
        .await;

        let loaded = adapter.load_account(&account.id()).await.unwrap().unwrap();
        assert!(matches!(loaded, AccountAny::Wallet(_)));
        assert_eq!(
            serde_json::to_string(&loaded).unwrap(),
            serde_json::to_string(&account).unwrap()
        );

        let mut changed_state = wallet_account_state_changed();
        changed_state.account_id = AccountId::from("WALLET-001");
        account.apply(changed_state).unwrap();
        adapter.update_account(&account).unwrap();

        wait_until_async(
            || async {
                adapter
                    .load_account(&account.id())
                    .await
                    .unwrap()
                    .is_some_and(|loaded| loaded.events().len() >= 2)
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = adapter.load_account(&account.id()).await.unwrap().unwrap();
        assert!(matches!(loaded, AccountAny::Wallet(_)));
        assert_eq!(
            serde_json::to_string(&loaded).unwrap(),
            serde_json::to_string(&account).unwrap()
        );

        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_order_appends_event_and_reloads_latest_state() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-1"))
            .build();

        adapter.add_order(&order, None).unwrap();

        let submitted = TestOrderEventStubs::submitted(&order, AccountId::new("BINANCE-001"));
        order.apply(submitted.clone()).unwrap();
        adapter.update_order(&submitted).unwrap();

        wait_until_async(
            || async {
                adapter
                    .load_order(&order.client_order_id())
                    .await
                    .unwrap()
                    .is_some_and(|loaded| loaded.status() == OrderStatus::Submitted)
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = adapter
            .load_order(&order.client_order_id())
            .await
            .unwrap()
            .unwrap();
        let key = format!(
            "{}:orders:{}",
            adapter.database.trader_key,
            order.client_order_id()
        );
        let frames: Vec<Bytes> = adapter
            .database
            .con
            .clone()
            .lrange(key, 0, -1)
            .await
            .unwrap();
        let events: Vec<OrderEventAny> = frames
            .iter()
            .map(|frame| {
                DatabaseQueries::deserialize_payload(adapter.database.get_encoding(), frame)
                    .unwrap()
            })
            .collect();

        assert_eq!(loaded.status(), OrderStatus::Submitted);
        assert_eq!(loaded, order);
        assert_eq!(
            events,
            order.events().into_iter().cloned().collect::<Vec<_>>()
        );

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_order_replaces_event_log_with_initialized_event() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
            .build();

        adapter.add_order(&order, None).unwrap();

        let submitted = TestOrderEventStubs::submitted(&order, AccountId::new("BINANCE-001"));
        order.apply(submitted.clone()).unwrap();
        adapter.update_order(&submitted).unwrap();

        wait_until_async(
            || async {
                adapter
                    .load_order(&order.client_order_id())
                    .await
                    .unwrap()
                    .is_some_and(|loaded| loaded.status() == OrderStatus::Submitted)
            },
            Duration::from_secs(5),
        )
        .await;

        adapter.add_order(&order, None).unwrap();

        let key = format!(
            "{}:orders:{}",
            adapter.database.trader_key,
            order.client_order_id()
        );
        wait_until_async(
            || {
                let mut conn = adapter.database.con.clone();
                let key = key.clone();
                async move { conn.llen::<_, usize>(&key).await.unwrap_or(0) == 1 }
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = adapter
            .load_order(&order.client_order_id())
            .await
            .unwrap()
            .unwrap();
        let frames: Vec<Bytes> = adapter
            .database
            .con
            .clone()
            .lrange(key, 0, -1)
            .await
            .unwrap();
        let events: Vec<OrderEventAny> = frames
            .iter()
            .map(|frame| {
                DatabaseQueries::deserialize_payload(adapter.database.get_encoding(), frame)
                    .unwrap()
            })
            .collect();

        assert_eq!(loaded.status(), OrderStatus::Initialized);
        assert_eq!(events.len(), 1);
        assert!(matches!(events.as_slice(), [OrderEventAny::Initialized(_)]));

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_position_replaces_event_log_for_reused_position_id() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        adapter.add_instrument(&instrument).unwrap();

        let open_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-1"))
            .build();
        let close_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
            .build();
        let reopen_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-3"))
            .build();

        let position_id = PositionId::new("P-NETTING-REUSED");
        let OrderEventAny::Filled(open_fill) = TestOrderEventStubs::filled(
            &open_order,
            &instrument,
            Some(TradeId::new("E-1")),
            Some(position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        let mut closed_position = Position::new(&instrument, open_fill);
        adapter.add_position(&closed_position).unwrap();

        let OrderEventAny::Filled(close_fill) = TestOrderEventStubs::filled(
            &close_order,
            &instrument,
            Some(TradeId::new("E-2")),
            Some(position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        closed_position.apply(&close_fill);
        adapter.update_position(&closed_position).unwrap();

        let OrderEventAny::Filled(reopen_fill) = TestOrderEventStubs::filled(
            &reopen_order,
            &instrument,
            Some(TradeId::new("E-3")),
            Some(position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        let reopened_position = Position::new(&instrument, reopen_fill.clone());
        adapter.add_position(&reopened_position).unwrap();

        let key = format!(
            "{}:positions:{}",
            adapter.database.trader_key, reopened_position.id
        );
        let positions_open_key = format!("{}:index:positions_open", adapter.database.trader_key);
        let positions_closed_key =
            format!("{}:index:positions_closed", adapter.database.trader_key);
        let con = adapter.database.con.clone();
        let encoding = adapter.database.get_encoding();
        let expected_position = reopened_position.clone();
        let wait_key = key.clone();
        let wait_positions_open_key = positions_open_key.clone();
        let wait_positions_closed_key = positions_closed_key.clone();
        let reopen_event_id = reopen_fill.event_id;

        wait_until_async(
            move || {
                let con = con.clone();
                let key = wait_key.clone();
                let positions_open_key = wait_positions_open_key.clone();
                let positions_closed_key = wait_positions_closed_key.clone();
                let expected_position = expected_position.clone();
                async move {
                    let mut conn = con.clone();
                    let frames: Vec<Bytes> = conn.lrange(&key, 0, -1).await.unwrap_or_default();

                    if frames.len() != 1 {
                        return false;
                    }
                    let fill: OrderFilled =
                        DatabaseQueries::deserialize_payload(encoding, &frames[0]).unwrap();
                    fill.event_id == reopen_event_id
                        && conn
                            .sismember::<_, _, bool>(
                                &positions_open_key,
                                expected_position.id.to_string(),
                            )
                            .await
                            .unwrap_or(false)
                        && !conn
                            .sismember::<_, _, bool>(
                                &positions_closed_key,
                                expected_position.id.to_string(),
                            )
                            .await
                            .unwrap_or(true)
                }
            },
            Duration::from_secs(5),
        )
        .await;

        let frames: Vec<Bytes> = adapter
            .database
            .con
            .clone()
            .lrange(&key, 0, -1)
            .await
            .unwrap();
        let fills: Vec<OrderFilled> = frames
            .iter()
            .map(|frame| {
                DatabaseQueries::deserialize_payload(adapter.database.get_encoding(), frame)
                    .unwrap()
            })
            .collect();

        assert_eq!(fills, reopened_position.events.clone());

        let trader_key = &adapter.database.trader_key;
        let snapshot = PositionSnapshot::from(&closed_position, None);
        let summary = DatabaseQueries::serialize_payload(encoding, &snapshot).unwrap();
        redis::pipe()
            .atomic()
            .rpush(
                format!("{trader_key}:snapshots:positions:{position_id}"),
                summary,
            )
            .hdel(
                format!("{trader_key}:index:positions_replay_source"),
                position_id.to_string(),
            )
            .query_async::<()>(&mut adapter.database.con.clone())
            .await
            .unwrap();

        let loaded = adapter.load_position(&position_id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(reopened_position).unwrap(),
        );

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_load_position_fails_on_duplicate_fill_or_missing_instrument() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        adapter.add_instrument(&instrument).unwrap();

        wait_until_async(
            || async {
                adapter
                    .load_instrument(&instrument.id())
                    .await
                    .unwrap()
                    .is_some()
            },
            Duration::from_secs(5),
        )
        .await;

        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-1"))
            .build();
        let position_id = PositionId::new("P-DUPLICATE-FILL");
        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("E-1")),
            Some(position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };

        let payload =
            DatabaseQueries::serialize_payload(adapter.database.get_encoding(), &fill).unwrap();
        let key = format!("{}:positions:{position_id}", adapter.database.trader_key);
        let mut conn = adapter.database.con.clone();
        conn.rpush::<_, _, ()>(&key, payload.clone()).await.unwrap();
        conn.rpush::<_, _, ()>(&key, payload).await.unwrap();

        let duplicate = adapter.load_position(&position_id).await.unwrap_err();
        let instrument_id = instrument.id();
        let instrument_key = format!(
            "{}:instruments:{instrument_id}",
            adapter.database.trader_key
        );
        let removed: usize = conn.del(instrument_key).await.unwrap();
        let missing = adapter.load_positions().await.unwrap_err();

        let mut adapter = adapter;
        adapter.flush().unwrap();

        assert_eq!(
            duplicate.to_string(),
            format!("Duplicate fill event for position {position_id}: E-1")
        );
        assert_eq!(removed, 1);
        assert_eq!(
            missing.root_cause().to_string(),
            format!("missing instrument {instrument_id} for position {position_id}")
        );
    }

    #[rstest]
    #[case::typed_json(SerializationEncoding::Json, None)]
    #[case::raw_json(SerializationEncoding::Json, Some("ZZVOIDJSON"))]
    #[case::raw_msgpack(SerializationEncoding::MsgPack, Some("ZZVOIDMP"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_load_position_uses_latest_fill_void_snapshot(
        #[case] encoding: SerializationEncoding,
        #[case] raw_quote_code: Option<&str>,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("void-replay-{}", UUID4::new()));

        let config = CacheConfig {
            encoding,
            ..Default::default()
        };

        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            config.clone(),
            redis_cache_config(),
        )
        .await
        .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };

        let quote_currency = raw_quote_code.map_or_else(Currency::USDT, unregistered_currency);
        let instrument = instrument_quoted_in(quote_currency);
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-VOID-SNAPSHOT"))
            .build();
        let position_id = PositionId::new("P-VOID-SNAPSHOT");
        let trade_id = TradeId::new("E-VOID-SNAPSHOT");
        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(trade_id),
            Some(position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        let mut position = Position::new(&instrument, fill.clone());
        let snapshot_key = format!("snapshots:positions:{position_id}");

        adapter.add_currency(&quote_currency).unwrap();
        adapter.add_instrument(&instrument).unwrap();
        adapter.add_position(&position).unwrap();

        for voided_qty in [Quantity::from("0.2"), Quantity::from("0.5")] {
            let event = OrderFillVoidedSpec::builder()
                .trader_id(fill.trader_id)
                .strategy_id(fill.strategy_id)
                .instrument_id(fill.instrument_id)
                .client_order_id(fill.client_order_id)
                .venue_order_id(fill.venue_order_id)
                .account_id(fill.account_id)
                .trade_id(fill.trade_id)
                .voided_qty(voided_qty)
                .order_side(fill.order_side)
                .order_type(fill.order_type)
                .last_px(fill.last_px)
                .currency(fill.currency)
                .liquidity_side(fill.liquidity_side)
                .position_id(position_id)
                .build();
            position.apply_fill_void(event, voided_qty, None).unwrap();
            if raw_quote_code.is_some() {
                let snapshot = PositionSnapshot::from_replay_state(&position, None);
                let payload = DatabaseQueries::serialize_payload(encoding, &snapshot).unwrap();
                adapter
                    .database
                    .insert(snapshot_key.clone(), Some(vec![Bytes::from(payload)]))
                    .unwrap();
            } else {
                adapter.update_position(&position).unwrap();
            }
        }
        adapter
            .snapshot_position_state(&position, UnixNanos::from(2_000_000_000), None)
            .unwrap();

        adapter.close().unwrap();

        if let Some(code) = raw_quote_code {
            assert_eq!(Currency::try_from_str(code), None);
        }

        adapter.database =
            RedisCacheDatabase::new(trader_id, UUID4::new(), config, redis_cache_config())
                .await
                .unwrap();
        let restored = adapter.load_all().await.unwrap();
        let loaded = restored.positions.get(&position_id).unwrap();
        let snapshots = adapter.database.read(&snapshot_key).await.unwrap();
        let source = adapter.database.read("index:positions_replay_source").await;
        let full_snapshot_key = format!("{}:{snapshot_key}", adapter.database.trader_key);
        let mut con = adapter.database.con.clone();
        let removed: usize = con.del(&full_snapshot_key).await.unwrap();
        let missing_snapshot = adapter.load_positions().await.unwrap_err();
        clear_test_trader(&adapter).await;
        adapter.close().unwrap();

        assert_eq!(removed, 1);
        assert_eq!(
            missing_snapshot.root_cause().to_string(),
            format!("Missing replay snapshot for position {position_id}")
        );
        assert_eq!(loaded.quantity, Quantity::from("0.5"));
        assert_eq!(
            restored.currencies.get(&quote_currency.code),
            Some(&quote_currency)
        );
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(position).unwrap(),
        );
        assert_eq!(snapshots.len(), 3);
        let source = source.unwrap();

        let [source] = source.as_slice() else {
            panic!("Expected one replay-source hash");
        };

        let source: AHashMap<String, String> = serde_json::from_slice(source).unwrap();
        assert_eq!(
            source,
            AHashMap::from([(position_id.to_string(), "1".to_string())])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_load_position_uses_settlement_snapshot() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::BinaryOption(binary_option());
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.00"))
            .client_order_id(ClientOrderId::new("O-SETTLED-SNAPSHOT"))
            .build();
        let position_id = PositionId::new("P-SETTLED-SNAPSHOT");

        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("E-SETTLED-SNAPSHOT")),
            Some(position_id),
            Some(Price::from("0.400")),
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };

        let mut position = Position::new(&instrument, fill);

        adapter.add_instrument(&instrument).unwrap();
        adapter.add_position(&position).unwrap();
        position
            .apply_instrument_close(InstrumentClose::new(
                instrument.id(),
                Price::from("1.000"),
                InstrumentCloseType::ContractExpired,
                UnixNanos::from(300),
                UnixNanos::from(301),
            ))
            .unwrap();
        adapter.update_position(&position).unwrap();

        wait_until_async(
            || async {
                adapter
                    .load_position(&position_id)
                    .await
                    .unwrap()
                    .is_some_and(|loaded| loaded.is_settled())
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = adapter.load_position(&position_id).await.unwrap().unwrap();

        assert!(loaded.is_closed());
        assert_eq!(loaded.quantity, Quantity::from("0.00"));
        assert_eq!(loaded.realized_pnl, position.realized_pnl);
        assert_eq!(loaded.ts_closed, Some(UnixNanos::from(300)));

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_order_appends_event_when_index_replay_fails() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-1"))
            .build();
        let key = format!(
            "{}:orders:{}",
            adapter.database.trader_key,
            order.client_order_id()
        );
        let encoding = adapter.database.get_encoding();
        let init_payload =
            DatabaseQueries::serialize_payload(encoding, order.last_event()).unwrap();
        let mut conn = adapter.database.con.clone();
        conn.rpush::<_, _, ()>(&key, init_payload).await.unwrap();
        conn.rpush::<_, _, ()>(&key, vec![0xc1_u8]).await.unwrap();

        let submitted = TestOrderEventStubs::submitted(&order, AccountId::new("BINANCE-001"));
        order.apply(submitted.clone()).unwrap();
        adapter.update_order(&submitted).unwrap();

        wait_until_async(
            || {
                let mut conn = adapter.database.con.clone();
                let key = key.clone();
                async move { conn.llen::<_, usize>(&key).await.unwrap_or(0) == 3 }
            },
            Duration::from_secs(5),
        )
        .await;

        let frames: Vec<Bytes> = adapter
            .database
            .con
            .clone()
            .lrange(&key, 0, -1)
            .await
            .unwrap();
        let appended: OrderEventAny =
            DatabaseQueries::deserialize_payload(encoding, &frames[2]).unwrap();

        assert_eq!(appended, submitted);

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_redis_loads_reject_snapshot_market_data_and_signals() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let client_order_id = ClientOrderId::new("O-19700101-000000-001-001-1");
        let position_id = PositionId::new("P-UNSUPPORTED");

        assert!(adapter.load_order_snapshot(&client_order_id).is_err());
        assert!(adapter.load_position_snapshot(&position_id).is_err());
        assert!(adapter.load_quotes(&instrument.id()).is_err());
        assert!(adapter.load_trades(&instrument.id()).is_err());
        assert!(adapter.load_funding_rates(&instrument.id()).is_err());
        assert!(adapter.load_bars(&instrument.id()).is_err());
        assert!(adapter.load_signals("signals").is_err());

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    /// A currency this process has never registered; a built-in could not prove load order.
    fn unregistered_currency(code: &str) -> Currency {
        assert!(
            Currency::try_from_str(code).is_none(),
            "{code} must start unregistered"
        );
        Currency::new(code, 6, 0, code, CurrencyType::Crypto)
    }

    fn instrument_quoted_in(currency: Currency) -> InstrumentAny {
        let symbol = format!("ETH{}", currency.code);
        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(InstrumentId::from(
                    format!("{symbol}-PERP.BINANCE").as_str(),
                ))
                .raw_symbol(Symbol::from(symbol.as_str()))
                .base_currency(Currency::from("ETH"))
                .quote_currency(currency)
                .settlement_currency(currency)
                .is_inverse(false)
                .price_precision(2)
                .size_precision(3)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.001"))
                .min_notional(Money::new(10.0, currency))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn account_holding(currency: Currency, account_id: &str) -> AccountAny {
        let balance = AccountBalance::new(
            Money::new(10.0, currency),
            Money::new(0.0, currency),
            Money::new(10.0, currency),
        );
        AccountAny::from(AccountState::new(
            AccountId::new(account_id),
            AccountType::Cash,
            vec![balance],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ))
    }

    /// Waits until the asynchronous writer has persisted the three keys.
    async fn wait_until_persisted(
        adapter: &RedisCacheDatabaseAdapter,
        currency: &Currency,
        instrument: &InstrumentAny,
        account: &AccountAny,
    ) {
        let trader_key = adapter.database.trader_key.clone();
        let instrument_key = format!("{trader_key}:instruments:{}", instrument.id());
        let account_key = format!("{trader_key}:accounts:{}", account.id());
        wait_until_async(
            || async {
                let mut con = adapter.database.con.clone();
                adapter
                    .load_currency(&currency.code)
                    .await
                    .is_ok_and(|loaded| loaded.is_some())
                    && con
                        .exists::<_, bool>(&instrument_key)
                        .await
                        .unwrap_or(false)
                    && con.exists::<_, bool>(&account_key).await.unwrap_or(false)
            },
            Duration::from_secs(5),
        )
        .await;
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_lazy_instrument_load_registers_persisted_currencies(
        #[values(false, true)] sync: bool,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let mut adapter = get_redis_cache_adapter().await.unwrap();
        let mut currency = unregistered_currency(if sync { "ZZQL1" } else { "ZZQL2" });
        currency.name = "Lazy quote token".into();
        let instrument = instrument_quoted_in(currency);
        adapter.add_currency(&currency).unwrap();
        adapter.add_instrument(&instrument).unwrap();
        adapter.close().unwrap();
        let mut restarted = connect_redis_cache_adapter().await.unwrap();
        let loaded = if sync {
            restarted.load_instrument_sync(&instrument.id())
        } else {
            restarted.load_instrument(&instrument.id()).await
        }
        .unwrap()
        .unwrap();

        let registered = Currency::try_from_str(currency.code.as_str()).unwrap();

        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(instrument).unwrap()
        );
        assert_eq!(registered.code, currency.code);
        assert_eq!(registered.precision, currency.precision);
        assert_eq!(registered.iso4217, currency.iso4217);
        assert_eq!(registered.name, currency.name);
        assert_eq!(registered.currency_type, currency.currency_type);
        restarted.flush().unwrap();
        restarted.close().unwrap();
    }

    /// `load_all` registers a stored currency before the payloads denominated in it decode.
    ///
    /// The instrument and account carry a code this process has never registered, so they decode
    /// only if the stored currency reaches the registry first.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_adapter_load_all_registers_a_stored_currency_before_its_dependents() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let currency = unregistered_currency("ZZQ7");
        let instrument = instrument_quoted_in(currency);
        let account = account_holding(currency, "SIM-ZZQ7");

        adapter.add_currency(&currency).unwrap();
        adapter.add_instrument(&instrument).unwrap();
        adapter.add_account(&account).unwrap();
        wait_until_persisted(&adapter, &currency, &instrument, &account).await;

        let loaded = adapter.load_all().await.unwrap();

        let restored = loaded
            .currencies
            .get(&currency.code)
            .expect("the currency is loaded");
        assert_eq!(
            restored.precision, currency.precision,
            "equality is by code only"
        );
        assert_eq!(restored.name, currency.name);
        assert_eq!(restored.currency_type, currency.currency_type);
        assert_eq!(loaded.instruments.get(&instrument.id()), Some(&instrument));
        assert!(
            loaded.accounts.contains_key(&account.id()),
            "the account denominated in {} must survive the reload",
            currency.code
        );
        assert_eq!(
            Currency::try_from_str("ZZQ7").map(|c| c.precision),
            Some(currency.precision)
        );

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    /// The query-level `load_all` registers the currency first as well.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_queries_load_all_registers_a_stored_currency_before_its_dependents() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let currency = unregistered_currency("ZZQ8");
        let instrument = instrument_quoted_in(currency);
        let account = account_holding(currency, "SIM-ZZQ8");

        adapter.add_currency(&currency).unwrap();
        adapter.add_instrument(&instrument).unwrap();
        adapter.add_account(&account).unwrap();
        wait_until_persisted(&adapter, &currency, &instrument, &account).await;

        let loaded = DatabaseQueries::load_all(
            &adapter.database.con,
            adapter.database.get_encoding(),
            &adapter.database.trader_key,
        )
        .await
        .unwrap();

        let restored = loaded
            .currencies
            .get(&currency.code)
            .expect("the currency is loaded");
        assert_eq!(
            restored.precision, currency.precision,
            "equality is by code only"
        );
        assert_eq!(restored.name, currency.name);
        assert_eq!(restored.currency_type, currency.currency_type);
        assert_eq!(loaded.instruments.get(&instrument.id()), Some(&instrument));
        assert!(loaded.accounts.contains_key(&account.id()));
        assert_eq!(
            Currency::try_from_str("ZZQ8").map(|c| c.precision),
            Some(currency.precision)
        );

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    /// A record whose currency write is lost stays readable, since its own write stores the currency.
    #[rstest]
    #[case::instrument("instrument", "ZZLW1", 1)]
    #[case::account("account", "ZZLW2", 1)]
    #[case::account_update("account update", "ZZLW3", 1)]
    #[case::instrument_rewritten("instrument", "ZZLW4", 2)]
    #[case::account_rewritten("account", "ZZLW5", 2)]
    #[case::account_update_rewritten("account update", "ZZLW6", 2)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_record_restores_after_its_currency_write_is_lost(
        #[case] record: &str,
        #[case] code: &str,
        #[case] lost_writes: usize,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let trader_id = TraderId::from(format!("LOST-{}", UUID4::new()));
        let currency = unregistered_currency(code);
        let instrument = instrument_quoted_in(currency);
        let account_id = AccountId::new("SIM-001");
        let mut account = account_holding(currency, account_id.as_str());
        let (mut admin, config, dropped) =
            redis_dropping_connections_at(format!(":currencies:{code}\r\n"), lost_writes).await;
        let database =
            RedisCacheDatabase::new(trader_id, UUID4::new(), CacheConfig::default(), config)
                .await
                .unwrap();
        let trader_key = database.trader_key.clone();
        let adapter = RedisCacheDatabaseAdapter { database };
        let mut cache = Cache::new(None, Some(Box::new(adapter)));

        if record == "account update" {
            let event = account.last_event().unwrap();
            account = account_holding(Currency::USD(), account_id.as_str());
            cache.add_account(account.clone()).unwrap();
            account.apply(event).unwrap();
        }

        // Each lost write drops the connection, the last of them ahead of the write that lands
        for _ in 0..lost_writes {
            match record {
                "instrument" => cache.add_instrument(instrument.clone()).unwrap(),
                "account" => cache.add_account(account.clone()).unwrap(),
                "account update" => cache.update_account(&account).unwrap(),
                _ => unreachable!(),
            }
        }

        cache.dispose();

        let database = RedisCacheDatabase::new(
            trader_id,
            UUID4::new(),
            CacheConfig::default(),
            redis_cache_config(),
        )
        .await
        .unwrap();
        let loaded = RedisCacheDatabaseAdapter { database }.load_all().await;
        let keys: Vec<String> = admin.keys(format!("{trader_key}:*")).await.unwrap();
        let _: () = admin.del(keys).await.unwrap();

        let loaded = loaded.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), lost_writes);
        assert_eq!(loaded.currencies[&currency.code].name, currency.name);
        assert_eq!(
            loaded.currencies[&currency.code].precision,
            currency.precision
        );

        if record == "instrument" {
            assert_eq!(loaded.instruments.get(&instrument.id()), Some(&instrument));
        } else {
            let restored = &loaded.accounts[&account_id];
            assert_eq!(restored.last_event(), account.last_event());
            assert_eq!(restored.event_count(), account.event_count());
        }
    }

    /// The currencies stored with a record leave one already stored as it is, expiration included.
    #[rstest]
    #[case::instrument("ZZLW7", false)]
    #[case::account("ZZLW8", true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_record_write_keeps_a_stored_currency(#[case] code: &str, #[case] account: bool) {
        let _guard = redis_test_mutex().lock().await;
        let mut adapter = get_redis_cache_adapter().await.unwrap();
        let currency = unregistered_currency(code);
        let stored = Currency {
            name: "Stored".into(),
            ..currency
        };

        adapter.add_currency(&stored).unwrap();
        let key = format!("{}:currencies:{code}", adapter.database.trader_key);
        let mut con = adapter.database.con.clone();
        wait_until_async(
            || {
                let (mut con, key) = (con.clone(), key.clone());
                async move { con.expire::<_, bool>(key, 3_600).await.unwrap() }
            },
            Duration::from_secs(5),
        )
        .await;

        if account {
            adapter
                .add_account(&account_holding(currency, "SIM-001"))
                .unwrap();
        } else {
            adapter
                .add_instrument(&instrument_quoted_in(currency))
                .unwrap();
        }

        adapter.close().unwrap();
        let mut restarted = connect_redis_cache_adapter().await.unwrap();
        let loaded = restarted.load_currency(&currency.code).await.unwrap();
        let expires_in: i64 = con.ttl(&key).await.unwrap();
        restarted.flush().unwrap();
        restarted.close().unwrap();

        assert_eq!(loaded.unwrap().name, stored.name);
        assert!(expires_in > 0, "{expires_in}");
    }

    /// A currency write the writer cannot access discards only the instrument stored with it, and
    /// leaves the buffered writes around it in place. With `defi`, an instrument write runs its own
    /// checked transaction before the buffer.
    #[cfg(not(feature = "defi"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_refused_instrument_currency_write_keeps_other_buffered_writes() {
        let _guard = redis_test_mutex().lock().await;
        let mut con = create_redis_connection("currency-acl-test", &redis_cache_config())
            .await
            .unwrap();
        let username = format!("currency-acl-test-{}", UUID4::new());
        let password = UUID4::new().to_string();
        let trader_id = TraderId::from(format!("CURRENCY-ACL-{}", UUID4::new()));
        let trader_key = format!("trader-{trader_id}");
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&username)
            .arg("on")
            .arg(format!(">{password}"))
            .arg(format!("~{trader_key}:general:*"))
            .arg(format!("~{trader_key}:instruments:*"))
            .arg(&["+info", "+set", "+multi", "+exec"])
            .exec_async(&mut con)
            .await
            .unwrap();

        let config = RedisCacheConfig {
            username: Some(username.clone()),
            password: Some(password),
            ..redis_cache_config()
        };
        let cache_config = CacheConfig {
            buffer_interval_ms: Some(60_000),
            ..Default::default()
        };
        let database = RedisCacheDatabase::new(trader_id, UUID4::new(), cache_config, config)
            .await
            .unwrap();
        let mut adapter = RedisCacheDatabaseAdapter { database };
        let instrument = instrument_quoted_in(unregistered_currency("ZZLX1"));
        adapter
            .database
            .insert(
                "general:before".to_string(),
                Some(vec![Bytes::from_static(b"before")]),
            )
            .unwrap();
        adapter.add_instrument(&instrument).unwrap();
        adapter
            .database
            .insert(
                "general:after".to_string(),
                Some(vec![Bytes::from_static(b"after")]),
            )
            .unwrap();

        let closed = adapter.close();

        let removed: usize = redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&username)
            .query_async(&mut con)
            .await
            .unwrap();
        let mut keys: Vec<String> = con.keys(format!("{trader_key}:*")).await.unwrap();
        keys.sort();

        if !keys.is_empty() {
            con.del::<_, ()>(&keys).await.unwrap();
        }

        assert_eq!(removed, 1);
        assert_eq!(
            keys,
            vec![
                format!("{trader_key}:general:after"),
                format!("{trader_key}:general:before"),
            ]
        );
        let error = format!(
            "{:#}",
            closed.expect_err("the refused instrument write must surface")
        );
        assert!(
            error.contains(&format!("{trader_key}:instruments:{}", instrument.id())),
            "{error}"
        );
    }

    /// A code containing the key delimiter round-trips through the bulk load.
    ///
    /// Hyperliquid HIP-3 base currencies look like `xyz:TSLA`, so the code is read from the whole
    /// key after the collection prefix rather than its last segment.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_load_all_round_trips_a_code_containing_the_delimiter() {
        let _guard = redis_test_mutex().lock().await;
        let mut adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let currency = Currency::new("zzq:ZZQA", 4, 0, "zzq:ZZQA", CurrencyType::Crypto);
        adapter.add_currency(&currency).unwrap();
        wait_until_async(
            || async {
                adapter
                    .load_currency(&currency.code)
                    .await
                    .unwrap()
                    .is_some()
            },
            Duration::from_secs(2),
        )
        .await;

        let loaded = adapter.load_all().await.unwrap();

        let restored = loaded
            .currencies
            .get(&currency.code)
            .expect("the full code is the key");
        assert_eq!(restored.code, currency.code);
        assert_eq!(restored.precision, currency.precision);

        adapter.flush().unwrap();
    }

    /// A record filed under a key for another code fails the load.
    ///
    /// The key is what the dependents resolve, so the mismatch would register one currency and
    /// index another.
    #[rstest]
    #[case::record(None)]
    #[case::bare_code(Some("ZZQ6"))]
    #[case::empty_bare_code(Some(""))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_load_all_fails_on_a_record_filed_under_another_code(
        #[case] bare_code: Option<&str>,
    ) {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let encoding = adapter.database.get_encoding();

        let record = bare_code.map_or_else(
            || {
                serde_json::json!({
                    "code": "ZZQ6",
                    "precision": 4,
                    "iso4217": 0,
                    "name": "ZZQ6",
                    "currency_type": serde_json::to_value(CurrencyType::Crypto).unwrap(),
                })
            },
            |code| serde_json::json!(code),
        );

        let payload = DatabaseQueries::serialize_payload(encoding, &record).unwrap();
        let key = format!("{}:currencies:ZZQ9X", adapter.database.trader_key);
        let mut con = adapter.database.con.clone();
        con.set::<_, _, ()>(&key, payload).await.unwrap();

        let error = adapter
            .load_all()
            .await
            .expect_err("a record under another code's key must fail the load");

        let expected = bare_code.map_or_else(
            || "Invalid currency record for ZZQ9X: Currency record under key ZZQ9X holds code ZZQ6".to_string(),
            |code| format!("Invalid currency record for ZZQ9X: bare currency code '{code}' does not match key 'ZZQ9X'"),
        );
        assert_eq!(error.to_string(), expected);

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    /// A stored record that describes an invalid currency fails the load rather than being skipped.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_load_all_fails_on_an_invalid_currency_record() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");
        let encoding = adapter.database.get_encoding();
        let record = serde_json::json!({
            "code": "ZZQ5",
            "precision": 20,
            "iso4217": 0,
            "name": "ZZQ5",
            "currency_type": serde_json::to_value(CurrencyType::Crypto).unwrap(),
        });
        let payload = DatabaseQueries::serialize_payload(encoding, &record).unwrap();
        let key = format!("{}:currencies:ZZQ5", adapter.database.trader_key);
        let mut con = adapter.database.con.clone();
        con.set::<_, _, ()>(&key, payload).await.unwrap();

        let error = adapter
            .load_all()
            .await
            .expect_err("an invalid currency record must fail the load");

        assert!(
            error.to_string().contains("ZZQ5"),
            "the error names the record: {error}"
        );

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_reference_data_round_trips() {
        let _guard = redis_test_mutex().lock().await;
        let adapter = get_redis_cache_adapter()
            .await
            .expect("Failed to create adapter");

        let key = "risk-state".to_string();
        let value = Bytes::from_static(b"enabled");
        let currency = Currency::USD();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let synthetic = SyntheticInstrument::default();

        adapter.add(key.clone(), value.clone()).unwrap();
        adapter.add_currency(&currency).unwrap();
        adapter.add_instrument(&instrument).unwrap();
        adapter.add_synthetic(&synthetic).unwrap();

        wait_until_async(
            || async {
                adapter.load().unwrap().get(&key) == Some(&value)
                    && adapter.load_currency(&currency.code).await.unwrap() == Some(currency)
                    && adapter
                        .load_instrument(&instrument.id())
                        .await
                        .unwrap()
                        .is_some_and(|loaded| loaded == instrument)
                    && adapter
                        .load_synthetic(&synthetic.id)
                        .await
                        .unwrap()
                        .is_some_and(|loaded| loaded == synthetic)
            },
            Duration::from_secs(5),
        )
        .await;

        let mut adapter = adapter;
        adapter.flush().unwrap();
    }
}
