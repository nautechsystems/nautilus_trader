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

#[cfg(test)]
#[cfg(feature = "postgres")]
#[cfg(target_os = "linux")] // Databases only tested and supported on Linux
mod serial_tests {
    use std::{
        cell::{Cell, RefCell},
        collections::HashSet,
        io::ErrorKind,
        panic::{AssertUnwindSafe, catch_unwind},
        rc::Rc,
        str::FromStr,
        time::Duration,
    };

    use ahash::AHashMap;
    use bytes::Bytes;
    use indexmap::indexmap;
    use nautilus_common::{
        cache::{
            Cache, CacheConfig,
            database::{CacheDatabaseAdapter, CacheDatabaseFactory, POSITION_OMS_KEY_PREFIX},
        },
        clock::VirtualClock,
        enums::Environment,
        live::get_runtime,
        messages::execution::SubmitOrder,
        signal::Signal,
        testing::wait_until_async,
    };
    use nautilus_core::{Params, UUID4, UnixNanos};
    use nautilus_execution::{engine::ExecutionEngine, order_emulator::emulator::OrderEmulator};
    use nautilus_infrastructure::sql::{
        cache::{PostgresCacheConfig, PostgresCacheDatabase, get_pg_cache_database},
        models::instruments::{InstrumentAnyRow, OptionSpreadRow},
        pg::{connect_pg, get_postgres_connect_options, init_postgres},
        queries::DatabaseQueries,
    };
    use nautilus_live::{
        config::LiveExecutionEngineConfig,
        node::{LiveNode, NodeState},
    };
    use nautilus_model::{
        accounts::{AccountAny, CashAccount},
        data::{
            Bar, BarType, CustomData, DataType, InstrumentClose, QuoteTick,
            greeks::{GreeksData, OptionGreekValues, YieldCurve},
            stubs::{quote_ethusdt_binance, stub_bar, stub_trade_ethusdt_buy},
        },
        enums::{
            CurrencyType, InstrumentCloseType, OmsType, OrderSide, OrderStatus, OrderType,
            TriggerType,
        },
        events::{
            OrderCanceled, OrderEmulated, OrderEventAny, OrderFilled, OrderSnapshot,
            PositionSnapshot,
            account::stubs::{
                cash_account_state_million_usd, cash_account_state_multi,
                cash_account_state_multi_changed_btc, wallet_account_state,
                wallet_account_state_changed,
            },
            order::spec::OrderFillVoidedSpec,
        },
        identifiers::{
            AccountId, ActorId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId,
            Symbol, TradeId, TraderId, VenueOrderId, stubs::account_id,
        },
        instruments::{
            FuturesSpread, Instrument, InstrumentAny, OptionSpread, SyntheticInstrument,
            stubs::{
                audusd_sim, betting, binary_option, cfd_gold, commodity_gold,
                crypto_future_btcusdt, crypto_futures_spread_btc_deribit,
                crypto_option_btc_deribit, crypto_option_spread_btc_deribit,
                crypto_perpetual_ethusdt, currency_pair_ethusdt, equity_aapl, futures_contract_es,
                futures_spread_es, index_instrument_spx, option_contract_appl, option_spread,
                perpetual_contract_eurusd, tokenized_asset_aaplx,
            },
            tick_scheme::SIGNIFICANT_FIGURES_TICK_SCHEME_NAME,
        },
        orders::{Order, OrderAny, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        types::{AccountBalance, Currency, Money, Price, Quantity},
    };
    use nautilus_persistence::test_data::RustTestCustomData;
    use nautilus_serialization::ensure_custom_data_registered;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde::Serialize;
    use sqlx::{
        AssertSqlSafe, FromRow, PgPool, Postgres, Transaction,
        postgres::{PgConnectOptions, PgPoolOptions},
    };
    use tokio::process::Command;
    use ustr::Ustr;

    use crate::{
        order_list_restart::check_order_lists_restored_with_unused_ids,
        position_archive_restart::check_archived_cycles_survive_restarts,
        position_reopen::{ReplayMode, check_netting_position_reopen},
    };

    const POSTGRES_SETUP_TIMEOUT: Duration = Duration::from_secs(10);

    pub(crate) fn assert_entirely_equal<T: Serialize>(a: T, b: T) {
        let a_serialized = serde_json::to_string(&a).unwrap();
        let b_serialized = serde_json::to_string(&b).unwrap();

        assert_eq!(a_serialized, b_serialized);
    }

    async fn get_test_pg_cache_database() -> anyhow::Result<PostgresCacheDatabase> {
        get_test_pg_cache_database_for_trader(TraderId::default()).await
    }

    // Clears every table between tests. The cache's own `flush` only removes its trader's rows.
    async fn reset_test_database(database: &PostgresCacheDatabase) {
        DatabaseQueries::truncate(&database.pool).await.unwrap();
    }

    async fn connect_test_pg(options: PgConnectOptions) -> anyhow::Result<PgPool> {
        tokio::time::timeout(POSTGRES_SETUP_TIMEOUT, connect_pg(options))
            .await
            .map_err(|e| anyhow::anyhow!("PostgreSQL connection timed out: {e}"))?
            .map_err(|e| {
                anyhow::anyhow!("A running PostgreSQL service is required for this test: {e}")
            })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_cache_factory_connects_with_postgres_config() {
        const EXPLICIT_PORT: &str = "NAUTILUS_POSTGRES_TEST_EXPLICIT_PORT";

        let Ok(port) = std::env::var(EXPLICIT_PORT) else {
            let options = get_postgres_connect_options(None, None, None, None, None);
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .env(EXPLICIT_PORT, options.port.to_string())
                .env("POSTGRES_PORT", "0");
            run_postgres_test_child(
                command,
                stringify!(test_cache_factory_connects_with_postgres_config),
            )
            .await
            .unwrap();
            return;
        };

        let options =
            get_postgres_connect_options(None, Some(port.parse().unwrap()), None, None, None);

        let config = PostgresCacheConfig {
            host: Some(options.host),
            port: Some(options.port),
            username: Some(options.username),
            password: Some(options.password),
            database: Some(options.database),
        };

        let trader_id = TraderId::from(format!("TESTER-PG-{}", UUID4::new()));
        let mut database = config
            .create(trader_id, UUID4::new(), CacheConfig::default())
            .await
            .unwrap();
        let order_id = ClientOrderId::from(format!("absent-{}", UUID4::new()));

        let loaded = database.load_order(&order_id).await.unwrap();

        database.close().unwrap();

        assert!(loaded.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_default_cache_connection_preserves_trader() {
        let trader_id = TraderId::from(format!("TESTER-PG-{}", UUID4::new()));
        let mut database = get_pg_cache_database(trader_id).await.unwrap();
        let owner = database.trader_id();
        let order_id = ClientOrderId::from(format!("absent-{}", UUID4::new()));

        let loaded = database.load_order(&order_id).await.unwrap();

        database.close().unwrap();

        assert_eq!(owner, trader_id);
        assert!(loaded.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_live_node_recovers_postgres_cache_on_current_thread() {
        const CHILD: &str = "NAUTILUS_POSTGRES_RECOVERY_CHILD";

        if std::env::var_os(CHILD).is_some() {
            Box::pin(recover_postgres_cache_on_current_thread()).await;
            return;
        }

        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env(CHILD, "1").env("NAUTILUS_WORKER_THREADS", "1");
        run_postgres_test_in_schema(
            command,
            stringify!(test_live_node_recovers_postgres_cache_on_current_thread),
        )
        .await
        .unwrap();
    }

    async fn recover_postgres_cache_on_current_thread() {
        let trader_id = TraderId::from(format!("PG-RECOVERY-{}", UUID4::new()));
        let config = PostgresCacheConfig::default();
        let writer = config
            .create(trader_id, UUID4::new(), CacheConfig::default())
            .await
            .unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        add_test_instrument(writer.as_ref(), &instrument).await;
        let client_id = ClientId::new("PG-RECOVERY-CLIENT");
        let (order, position, account) = write_shared_state(
            writer.as_ref(),
            &instrument,
            trader_id,
            "1.0",
            "1000000 USD",
            client_id,
        );
        let key = "startup-recovery";
        let value = Bytes::from(format!("persisted by {trader_id}"));
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pool = connect_test_pg(options.into()).await.unwrap();
        writer.add(key.to_string(), value.clone()).unwrap();
        wait_until_async(
            || async {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM general WHERE value = $1)",
                )
                .bind(value.as_ref())
                .fetch_one(&pool)
                .await
                .unwrap()
            },
            Duration::from_secs(5),
        )
        .await;

        drop(writer);
        let order_id = order.client_order_id();
        let position_id = position.id;

        let mut lock = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE order_position_index IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        let lock_pid = backend_pid(&mut lock).await;

        let mut node = LiveNode::builder(trader_id, Environment::Live)
            .unwrap()
            .with_delay_post_stop_secs(0)
            .with_exec_engine_config(LiveExecutionEngineConfig {
                reconciliation: false,
                load_cache: true,
                ..Default::default()
            })
            .with_cache_database_factory(Box::new(config))
            .build()
            .unwrap();

        let handle = node.handle();

        let drive = async {
            // Recovery must yield to this future while PostgreSQL waits for the index lock
            wait_until_async(
                || async {
                    sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE relation = 'order_position_index'::regclass
                            AND mode = 'AccessShareLock' AND NOT granted
                            AND $1 = ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(lock_pid)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                },
                Duration::from_secs(5),
            )
            .await;

            lock.commit().await.unwrap();
            wait_until_async(|| async { handle.is_running() }, Duration::from_secs(5)).await;
            handle.stop();
        };

        let (result, ()) = tokio::join!(node.run(), drive);
        result.unwrap();

        {
            let cache = node.kernel().cache();
            let cache = cache.borrow();
            assert_eq!(node.state(), NodeState::Stopped);
            assert_eq!(cache.get(key).unwrap(), Some(&value));
            assert_entirely_equal(&*cache.account(&account.id()).unwrap(), &account);
            assert_entirely_equal(&*cache.order(&order_id).unwrap(), &order);
            assert_entirely_equal(&*cache.position(&position_id).unwrap(), &position);
            assert_eq!(cache.position_id(&order_id), Some(&position_id));
            assert_eq!(cache.client_id(&order_id), Some(&client_id));
        }

        drop(node);

        let reader = get_pg_cache_database(trader_id).await.unwrap();
        assert_entirely_equal(
            reader.load_account(&account.id()).await.unwrap(),
            Some(account),
        );
        assert_entirely_equal(reader.load_order(&order_id).await.unwrap(), Some(order));
        assert_entirely_equal(
            &reader.load_position(&position_id).await.unwrap().unwrap(),
            &position,
        );
        assert_entirely_equal(
            &reader.load_positions().await.unwrap()[&position_id],
            &position,
        );
        let runtime = get_runtime();
        assert_eq!(runtime.metrics().num_workers(), 1);

        let foreign = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let reader = foreign
            .spawn(async move { get_pg_cache_database(trader_id).await.unwrap() })
            .await
            .unwrap();
        let foreign_handle = foreign.handle().clone();
        let (general, position_index, client_index) = runtime
            .spawn(async move {
                let _guard = foreign_handle.enter();

                (
                    reader.load().unwrap(),
                    reader.load_index_order_position().unwrap(),
                    reader.load_index_order_client().unwrap(),
                )
            })
            .await
            .unwrap();

        foreign.shutdown_background();
        assert_eq!(general.get(key), Some(&value));
        assert_eq!(position_index, AHashMap::from([(order_id, position_id)]));
        assert_eq!(client_index, AHashMap::from([(order_id, client_id)]));
    }

    #[tokio::test(start_paused = true)]
    async fn test_live_node_reports_postgres_connection_refused() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();

        let config = PostgresCacheConfig {
            host: Some("127.0.0.1".to_string()),
            port: Some(socket.local_addr().unwrap().port()),
            ..Default::default()
        };

        let mut node = LiveNode::builder(TraderId::from("PG-REFUSED-001"), Environment::Live)
            .unwrap()
            .with_cache_database_factory(Box::new(config))
            .build()
            .unwrap();

        // The paused clock advances through SQLx's connection retries and pool timeout
        let error = tokio::time::timeout(Duration::from_secs(40), node.run())
            .await
            .expect("PostgreSQL connection refusal exceeded the startup deadline")
            .unwrap_err();

        assert_eq!(error.to_string(), "failed to create cache database backing");
        assert!(matches!(
            error.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::PoolTimedOut)
        ));
        assert_eq!(node.state(), NodeState::Idle);
        assert!(node.has_pending_cache_database());
        assert!(!node.kernel().cache().borrow().has_backing());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_cache_factory_reports_postgres_writer_connection_failure() {
        const CHILD: &str = "NAUTILUS_POSTGRES_WRITER_FAILURE_CHILD";

        if std::env::var_os(CHILD).is_some() {
            check_cache_factory_writer_connection_failure().await;
            return;
        }

        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env(CHILD, "1");
        run_postgres_test_in_schema(
            command,
            stringify!(test_cache_factory_reports_postgres_writer_connection_failure),
        )
        .await
        .unwrap();
    }

    async fn check_cache_factory_writer_connection_failure() {
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pool = connect_test_pg(options.clone().into()).await.unwrap();
        let mut lock = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE account_event IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        let lock_pid = backend_pid(&mut lock).await;

        let proxy = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();

        let config = PostgresCacheConfig {
            host: Some("127.0.0.1".to_string()),
            port: Some(proxy.local_addr().unwrap().port()),
            username: Some(options.username),
            password: Some(options.password),
            database: Some(options.database),
        };

        let accept_new_connections = Cell::new(true);

        let serve = async {
            loop {
                let (mut client, _) = proxy.accept().await.unwrap();

                if !accept_new_connections.get() {
                    continue;
                }

                let host = options.host.clone();
                let port = options.port;

                tokio::spawn(async move {
                    if host.starts_with('/') {
                        let path = format!("{host}/.s.PGSQL.{port}");
                        let mut backend = tokio::net::UnixStream::connect(path).await.unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut backend).await;
                    } else {
                        let mut backend = tokio::net::TcpStream::connect((host.as_str(), port))
                            .await
                            .unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut backend).await;
                    }
                });
            }
        };

        let deny_writer = async {
            // Reject new connections only after the read pool reaches its last validation query
            wait_until_async(
                || async {
                    sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'
                            AND $1 = ANY(pg_blocking_pids(pid))
                            AND query LIKE '%FROM \"account_event\"%'
                            AND query LIKE '%trader_id IS NULL%')",
                    )
                    .bind(lock_pid)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                },
                POSTGRES_SETUP_TIMEOUT,
            )
            .await;

            accept_new_connections.set(false);
            lock.commit().await.unwrap();
        };

        let trader_id = TraderId::from("PG-WRITER-REFUSED-001");

        let start = async {
            tokio::join!(
                config.create(trader_id, UUID4::new(), CacheConfig::default()),
                deny_writer
            )
            .0
        };

        let result = tokio::time::timeout(POSTGRES_SETUP_TIMEOUT, async {
            tokio::select! {
                result = start => result,
                () = serve => unreachable!(),
            }
        })
        .await
        .unwrap();

        let error = result.err().expect("factory accepted an unusable writer");

        assert!(
            matches!(
                error.downcast_ref::<sqlx::Error>(),
                Some(sqlx::Error::Io(e)) if matches!(
                    e.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
                )
            ),
            "expected the writer transport to close, error was {error:#}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_account_event_purge_preserves_incremental_replay() {
        const CHILD: &str = "NAUTILUS_POSTGRES_ACCOUNT_PURGE_CHILD";

        if std::env::var_os(CHILD).is_some() {
            check_account_event_purge_replay().await;
            return;
        }

        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env(CHILD, "1");
        run_postgres_test_in_schema(
            command,
            stringify!(test_account_event_purge_preserves_incremental_replay),
        )
        .await
        .unwrap();
    }

    async fn check_account_event_purge_replay() {
        let trader_id = TraderId::from(format!("ACCOUNT-PURGE-{}", UUID4::new()));
        let mut adapter = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut initial = cash_account_state_multi();
        initial.event_id = UUID4::new();
        let mut account = AccountAny::from(initial);
        let mut update = cash_account_state_multi_changed_btc();
        update
            .balances
            .retain(|balance| balance.currency == Currency::BTC());
        update.event_id = UUID4::new();
        update.ts_event = UnixNanos::from(10);
        update.ts_init = UnixNanos::from(11);
        adapter.add_currency(&Currency::BTC()).unwrap();
        adapter.add_currency(&Currency::ETH()).unwrap();
        adapter.add_account(&account).unwrap();
        account.apply(update.clone()).unwrap();
        adapter.update_account(&account).unwrap();
        adapter.close().unwrap();
        let adapter = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        assert_eq!(
            adapter
                .load_account(&account.id())
                .await
                .unwrap()
                .expect("account must be persisted before purge")
                .events(),
            account.events(),
        );
        let mut cache = Cache::default();
        cache.add_account(account.clone()).unwrap();
        cache.set_database(Box::new(adapter));

        cache
            .purge_account_events(UnixNanos::from(u64::MAX), 0, true)
            .unwrap();
        assert_eq!(cache.account(&account.id()).unwrap().events(), vec![update]);
        cache.dispose();

        let mut restarted = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let loaded = restarted
            .load_account(&account.id())
            .await
            .unwrap()
            .expect("persisted account must survive purge");
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(account).unwrap()
        );
        restarted.close().unwrap();
    }

    async fn run_postgres_test_in_schema(
        mut command: Command,
        test_name: &str,
    ) -> anyhow::Result<()> {
        let schema = format!("cache_test_{}", UUID4::new()).replace('-', "_");

        // Both adapter pools must use a schema that another test's TRUNCATE cannot reach
        command.env("PGOPTIONS", format!("-c search_path={schema}"));
        let options: PgConnectOptions =
            get_postgres_connect_options(None, None, None, None, None).into();
        let pool = connect_test_pg(options.options([("search_path", &schema)])).await?;
        let mut setup = pool.begin().await?;
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&mut *setup)
            .await?;

        for sql in [
            include_str!("../../../../schema/sql/types.sql"),
            include_str!("../../../../schema/sql/tables.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&mut *setup).await?;
        }

        setup.commit().await?;

        let result = run_postgres_test_child(command, test_name).await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&pool)
            .await?;
        result
    }

    async fn run_postgres_test_child(mut command: Command, test_name: &str) -> anyhow::Result<()> {
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::{test_name}");
        let selection = Command::new(command.as_std().get_program())
            .args(["--list", "--exact", &test])
            .output()
            .await?;
        anyhow::ensure!(
            selection.status.success()
                && String::from_utf8_lossy(&selection.stdout)
                    .lines()
                    .any(|line| line.strip_suffix(": test") == Some(&test)),
            "PostgreSQL child test is missing: {test}"
        );

        let mut child = command
            .args(["--exact", &test, "--nocapture"])
            .kill_on_drop(true)
            .spawn()?;

        let status = match tokio::time::timeout(Duration::from_secs(20), child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                child.kill().await?;
                anyhow::bail!("PostgreSQL child test {test} exceeded the process deadline");
            }
        };

        anyhow::ensure!(
            status.success(),
            "PostgreSQL child test {test} exited with {status}"
        );
        Ok(())
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_lazy_instrument_load_registers_persisted_currencies(
        #[values(false, true)] sync: bool,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&database).await;

        let code = if sync { "ZZQP1" } else { "ZZQP2" };
        let currency = Currency::new(code, 6, 0, "Lazy base token", CurrencyType::Crypto);
        let mut pair = audusd_sim();
        pair.id = InstrumentId::from(format!("{code}/USD.SIM").as_str());
        pair.raw_symbol = Symbol::from(format!("{code}/USD"));
        pair.base_currency = currency;
        pair.tick_scheme = None;
        let instrument = InstrumentAny::CurrencyPair(pair);
        database.add_currency(&currency).unwrap();
        database.add_currency(&Currency::USD()).unwrap();
        database.add_instrument(&instrument).unwrap();
        database.close().unwrap();
        assert!(Currency::try_from_str(code).is_none());
        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let loaded = if sync {
            restarted.load_instrument_sync(&instrument.id())
        } else {
            restarted.load_instrument(&instrument.id()).await
        }
        .unwrap()
        .unwrap();

        let registered = Currency::try_from_str(code).unwrap();

        assert_entirely_equal(&loaded, &instrument);
        assert_eq!(registered.code, currency.code);
        assert_eq!(registered.precision, currency.precision);
        assert_eq!(registered.iso4217, currency.iso4217);
        assert_eq!(registered.name, currency.name);
        assert_eq!(registered.currency_type, currency.currency_type);
        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_component_state_and_synthetics_survive_restart() {
        let trader_a = TraderId::from("CACHE-A");
        let trader_b = TraderId::from("CACHE-A:SECOND-B");
        let actor_id = ActorId::from("PERSISTED-ACTOR");
        let strategy_id = StrategyId::from("PERSISTED-STRATEGY");
        let state_a = AHashMap::from([("value".to_string(), Bytes::from_static(b"actor-a"))]);
        let state_b = AHashMap::from([("value".to_string(), Bytes::from_static(b"actor-b"))]);
        let synthetic = SyntheticInstrument::default();
        let mut pair = audusd_sim();
        pair.ts_event = UnixNanos::from(123);
        pair.ts_init = UnixNanos::from(456);
        let instrument = InstrumentAny::CurrencyPair(pair);
        let database = get_pg_cache_database(trader_a).await.unwrap();
        reset_test_database(&database).await;
        database.update_actor(&actor_id, &state_a).unwrap();
        database.update_strategy(&strategy_id, &state_b).unwrap();
        database.add_synthetic(&synthetic).unwrap();
        database.heartbeat(UnixNanos::from(987_654_321)).unwrap();
        let mut cache = Cache::new(None, Some(Box::new(database)));
        cache.add_instrument(instrument.clone()).unwrap();
        cache.dispose();
        let mut other = get_pg_cache_database(trader_b).await.unwrap();
        other.update_actor(&actor_id, &state_b).unwrap();
        other.close().unwrap();

        let database = get_pg_cache_database(trader_a).await.unwrap();
        assert_eq!(database.load_actor(&actor_id).unwrap(), state_a);
        assert_eq!(database.load_strategy(&strategy_id).unwrap(), state_b);
        let heartbeat: Vec<u8> = sqlx::query_scalar("SELECT value FROM general WHERE id = $1")
            .bind("cache-database:trader:7:CACHE-A:health:heartbeat")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<UnixNanos>(&heartbeat).unwrap(),
            UnixNanos::from(987_654_321)
        );
        assert!(database.load().unwrap().is_empty());
        let synthetics = database.load_all().await.unwrap().synthetics;
        assert_eq!(synthetics.len(), 1);
        assert_entirely_equal(synthetics.get(&synthetic.id).unwrap(), &synthetic);
        let expected_instrument = database
            .load_instrument(&instrument.id())
            .await
            .unwrap()
            .unwrap();
        let mut cache = Cache::new(None, Some(Box::new(database)));
        let loaded = cache.load_instrument(&instrument.id()).unwrap().unwrap();
        assert_entirely_equal(&loaded, &expected_instrument);
        assert_eq!(loaded.ts_event(), UnixNanos::from(123));
        assert_eq!(loaded.ts_init(), UnixNanos::from(456));
        let loaded = cache.load_synthetic(&synthetic.id).unwrap().unwrap();
        assert_entirely_equal(&loaded, &synthetic);
        cache.delete_actor(&actor_id).unwrap();
        cache.delete_strategy(&strategy_id).unwrap();
        cache.dispose();

        let mut restarted = get_pg_cache_database(trader_a).await.unwrap();
        assert!(restarted.load_actor(&actor_id).unwrap().is_empty());
        assert!(restarted.load_strategy(&strategy_id).unwrap().is_empty());
        restarted.flush().unwrap();
        let heartbeat_count: i64 = sqlx::query_scalar("SELECT count(*) FROM general WHERE id = $1")
            .bind("cache-database:trader:7:CACHE-A:health:heartbeat")
            .fetch_one(&restarted.pool)
            .await
            .unwrap();
        assert_eq!(heartbeat_count, 0);
        assert_eq!(restarted.load_synthetics().await.unwrap().len(), 1);
        let mut other = get_pg_cache_database(trader_b).await.unwrap();
        assert_eq!(other.load_actor(&actor_id).unwrap(), state_b);
        other.close().unwrap();
        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_component_state_and_synthetic_loads_propagate_invalid_payloads() {
        let mut database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&database).await;
        let actor_id = ActorId::from("INVALID-ACTOR");
        let strategy_id = StrategyId::from("INVALID-STRATEGY");
        let state = AHashMap::from([("value".to_string(), Bytes::from_static(b"state"))]);
        let synthetic = SyntheticInstrument::default();
        database.update_actor(&actor_id, &state).unwrap();
        database.update_strategy(&strategy_id, &state).unwrap();
        database.add_synthetic(&synthetic).unwrap();
        database.close().unwrap();

        let mut database = get_test_pg_cache_database().await.unwrap();
        let corrupted = sqlx::query("UPDATE general SET value = $1")
            .bind(b"invalid JSON".as_slice())
            .execute(&database.pool)
            .await
            .unwrap();
        let results = [
            database.load_actor(&actor_id).map(drop),
            database.load_strategy(&strategy_id).map(drop),
            database.load_synthetic_sync(&synthetic.id).map(drop),
            database.load_synthetic(&synthetic.id).await.map(drop),
        ];
        let load_all_error = database.load_all().await.unwrap_err();

        assert_eq!(corrupted.rows_affected(), 3);

        for result in results {
            assert_eq!(
                result.unwrap_err().to_string(),
                "expected value at line 1 column 1"
            );
        }

        assert_eq!(
            load_all_error.to_string(),
            "Error loading cache data: expected value at line 1 column 1"
        );
        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_database_purge_preserves_other_traders_and_retained_positions() {
        let traders = [TraderId::from("PURGE-A"), TraderId::from("PURGE-B")];
        let mut expected = Vec::new();

        for (index, trader_id) in traders.into_iter().enumerate() {
            let database = get_pg_cache_database(trader_id).await.unwrap();
            if index == 0 {
                reset_test_database(&database).await;
            }

            let mut cache = Cache::new(None, Some(Box::new(database)));
            let (_, source_id, destination_id) =
                crate::position_flip::populate_flip_cache(&mut cache, trader_id, "", false);
            let source = cache.position(&source_id).unwrap().cloned();
            let destination = cache.position(&destination_id).unwrap().cloned();
            cache.dispose();
            let mut database = get_pg_cache_database(trader_id).await.unwrap();
            database
                .add_position_snapshot(&PositionSnapshot::from_replay_state(&source, None))
                .unwrap();
            database.close().unwrap();
            expected.push((source, destination));
        }

        let database = get_pg_cache_database(traders[0]).await.unwrap();
        let source_id = expected[0].0.id;
        let destination_id = expected[0].1.id;
        assert!(database.load_position(&source_id).await.unwrap().is_some());
        assert!(
            database
                .load_position_snapshot(&source_id)
                .unwrap()
                .is_some()
        );
        let mut cache = Cache::new(None, Some(Box::new(database)));
        cache.cache_all().await.unwrap();
        cache.build_index();
        let source_oms_key = format!("{POSITION_OMS_KEY_PREFIX}{source_id}");
        assert_eq!(
            cache.get(&source_oms_key).unwrap(),
            Some(&Bytes::from(serde_json::to_vec(&OmsType::Hedging).unwrap()))
        );
        cache.clear_index();
        cache.purge_position(source_id, true).unwrap();
        assert_eq!(cache.get(&source_oms_key).unwrap(), None);
        cache
            .purge_order(ClientOrderId::from("O-PERSISTED-OPEN"), true)
            .unwrap();
        cache.dispose();

        let mut restarted = get_pg_cache_database(traders[0]).await.unwrap();
        assert!(
            restarted
                .load_order(&ClientOrderId::from("O-PERSISTED-OPEN"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            restarted
                .load_order_snapshot(&ClientOrderId::from("O-PERSISTED-OPEN"))
                .unwrap()
                .is_none()
        );
        assert!(restarted.load_position(&source_id).await.unwrap().is_none());
        assert!(
            restarted
                .load_position_snapshot(&source_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(restarted.load_positions().await.unwrap().len(), 1);
        let retained = restarted
            .load_position(&destination_id)
            .await
            .unwrap()
            .unwrap();
        assert_entirely_equal(&retained, &expected[0].1);
        let mut other = get_pg_cache_database(traders[1]).await.unwrap();
        let other_source = other.load_position(&source_id).await.unwrap().unwrap();
        assert_entirely_equal(&other_source, &expected[1].0);
        assert!(
            other
                .load_order(&ClientOrderId::from("O-PERSISTED-OPEN"))
                .await
                .unwrap()
                .is_some()
        );
        other.close().unwrap();
        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_greeks_and_yield_curves_survive_cache_restart() {
        let database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&database).await;

        let config = CacheConfig {
            save_market_data: true,
            ..Default::default()
        };

        let mut cache = Cache::new(Some(config), Some(Box::new(database)));
        let first = persisted_greeks();

        let second = GreeksData {
            instrument_id: InstrumentId::from("SPY:PUT.OPRA"),
            is_call: false,
            quantity: -3.0,
            ts_event: 1_800_000_000_123_456_790_u64.into(),
            ts_init: 1_800_000_000_987_654_322_u64.into(),
            ..first.clone()
        };

        let curves = [
            YieldCurve::new(
                "USD:DISCOUNT".into(),
                vec![0.25, 0.5, 1.0],
                vec![0.03, 0.04, 0.05],
                101.into(),
                102.into(),
            ),
            YieldCurve::new(
                "EUR".into(),
                vec![0.75],
                vec![0.025],
                103.into(),
                104.into(),
            ),
        ];
        cache
            .add_greeks(GreeksData {
                quantity: 9.0,
                ..first.clone()
            })
            .unwrap();

        cache.add_greeks(first.clone()).unwrap();
        cache.add_greeks(second.clone()).unwrap();
        cache
            .add_yield_curve(YieldCurve::new(
                "USD:DISCOUNT".into(),
                vec![0.0],
                vec![0.09],
                91.into(),
                92.into(),
            ))
            .unwrap();

        for curve in &curves {
            cache.add_yield_curve(curve.clone()).unwrap();
        }

        cache.dispose();
        drop(cache);

        let mut adapter = get_test_pg_cache_database().await.unwrap();
        let greek_values = adapter.load_greeks().await.unwrap();
        let curve_values = adapter.load_yield_curves().await.unwrap();
        adapter.flush().unwrap();
        let greeks_after_flush = adapter.load_greeks().await.unwrap();
        let curves_after_flush = adapter.load_yield_curves().await.unwrap();
        adapter.close().unwrap();
        let database = get_test_pg_cache_database().await.unwrap();
        let mut restored = Cache::new(None, Some(Box::new(database)));
        restored.cache_all().await.unwrap();
        let restored_first = restored.greeks(&first.instrument_id);
        let restored_second = restored.greeks(&second.instrument_id);
        let usd_rate = restored.yield_curve("USD:DISCOUNT").unwrap()(0.5);
        let eur_rate = restored.yield_curve("EUR").unwrap()(0.5);
        restored.dispose();
        let mut cleanup = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&cleanup).await;
        cleanup.close().unwrap();

        assert_eq!(
            greek_values,
            AHashMap::from([
                (first.instrument_id, first.clone()),
                (second.instrument_id, second.clone())
            ])
        );
        assert_eq!(
            curve_values,
            AHashMap::from(curves.map(|curve| (curve.curve_name.clone(), curve)))
        );
        assert_eq!(greeks_after_flush, greek_values);
        assert_eq!(curves_after_flush, curve_values);
        assert_eq!(restored_first, Some(first));
        assert_eq!(restored_second, Some(second));
        assert_eq!(usd_rate, 0.04);
        assert_eq!(eur_rate, 0.025);
    }

    #[rstest]
    #[case::strike(|g: &mut GreeksData, value| g.strike = value)]
    #[case::expiry_in_years(|g: &mut GreeksData, value| g.expiry_in_years = value)]
    #[case::multiplier(|g: &mut GreeksData, value| g.multiplier = value)]
    #[case::quantity(|g: &mut GreeksData, value| g.quantity = value)]
    #[case::underlying_price(|g: &mut GreeksData, value| g.underlying_price = value)]
    #[case::interest_rate(|g: &mut GreeksData, value| g.interest_rate = value)]
    #[case::cost_of_carry(|g: &mut GreeksData, value| g.cost_of_carry = value)]
    #[case::vol(|g: &mut GreeksData, value| g.vol = value)]
    #[case::pnl(|g: &mut GreeksData, value| g.pnl = value)]
    #[case::price(|g: &mut GreeksData, value| g.price = value)]
    #[case::delta(|g: &mut GreeksData, value| g.greeks.delta = value)]
    #[case::gamma(|g: &mut GreeksData, value| g.greeks.gamma = value)]
    #[case::vega(|g: &mut GreeksData, value| g.greeks.vega = value)]
    #[case::theta(|g: &mut GreeksData, value| g.greeks.theta = value)]
    #[case::rho(|g: &mut GreeksData, value| g.greeks.rho = value)]
    #[case::itm_prob(|g: &mut GreeksData, value| g.itm_prob = value)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_greeks_persistence_failure_keeps_non_finite_values_in_memory(
        #[case] set_value: fn(&mut GreeksData, f64),
        #[values(f64::NAN, f64::INFINITY, f64::NEG_INFINITY)] invalid: f64,
    ) {
        let database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&database).await;

        let config = CacheConfig {
            save_market_data: true,
            ..Default::default()
        };

        let mut cache = Cache::new(Some(config), Some(Box::new(database)));
        let expected = persisted_greeks();
        cache.add_greeks(expected.clone()).unwrap();
        let mut rejected = expected.clone();
        set_value(&mut rejected, invalid);

        let result = cache.add_greeks(rejected.clone());
        let cached = cache.greeks(&expected.instrument_id);
        cache.dispose();
        let mut adapter = get_test_pg_cache_database().await.unwrap();
        let recovered = adapter.load_greeks().await;
        reset_test_database(&adapter).await;
        adapter.close().unwrap();

        result.unwrap();

        // MessagePack preserves non-finite values, which JSON equality would collapse to null
        assert_eq!(
            rmp_serde::to_vec_named(&cached.unwrap()).unwrap(),
            rmp_serde::to_vec_named(&rejected).unwrap()
        );
        assert_eq!(
            recovered.unwrap(),
            AHashMap::from([(expected.instrument_id, expected)])
        );
    }

    #[rstest]
    #[case::empty(vec![], vec![], "`interest_rates` must hold one rate or at least three points")]
    #[case::non_finite(vec![1.0], vec![f64::NAN], "`tenors` and `interest_rates` must be finite")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_yield_curve_persistence_rejects_invalid_replacement(
        #[case] tenors: Vec<f64>,
        #[case] rates: Vec<f64>,
        #[case] message: &str,
    ) {
        let mut adapter = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&adapter).await;

        let expected = YieldCurve::new(
            "USD".into(),
            vec![0.75],
            vec![0.025],
            101.into(),
            102.into(),
        );
        adapter.add_yield_curve(&expected).unwrap();

        let rejected = YieldCurve::new(
            expected.curve_name.clone(),
            tenors,
            rates,
            103.into(),
            104.into(),
        );
        let result = adapter.add_yield_curve(&rejected);
        adapter.close().unwrap();
        let mut restored = get_test_pg_cache_database().await.unwrap();
        let recovered = restored.load_yield_curves().await;
        reset_test_database(&restored).await;
        restored.close().unwrap();

        assert_eq!(result.unwrap_err().to_string(), message);
        assert_eq!(
            recovered.unwrap(),
            AHashMap::from([(expected.curve_name.clone(), expected)])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_greeks_and_yield_curve_writes_reject_closed_writer() {
        let mut adapter = get_test_pg_cache_database().await.unwrap();
        adapter.close().unwrap();
        let greek_error = adapter.add_greeks(&persisted_greeks()).unwrap_err();
        let curve = YieldCurve::new("USD".into(), vec![1.0], vec![0.04], 1.into(), 2.into());
        let curve_error = adapter.add_yield_curve(&curve).unwrap_err();
        assert!(
            greek_error
                .to_string()
                .starts_with("Failed to send query add_greeks to database message handler:")
        );
        assert!(
            curve_error
                .to_string()
                .starts_with("Failed to send query add_yield_curve to database message handler:")
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_greeks_and_yield_curve_loads_reject_mismatched_keys(#[case] is_curve: bool) {
        let mut adapter = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&adapter).await;

        let message = if is_curve {
            let curve =
                YieldCurve::new("USD".into(), vec![1.0], vec![0.04], 101.into(), 102.into());
            sqlx::query("INSERT INTO yield_curve (curve_name, value) VALUES ('EUR', $1)")
                .bind(serde_json::to_value(curve).unwrap())
                .execute(&adapter.pool)
                .await
                .unwrap();
            "Error loading cache data: Yield curve key EUR did not match payload name USD"
        } else {
            sqlx::query("INSERT INTO greeks (instrument_id, value) VALUES ('SPY:WRONG.OPRA', $1)")
                .bind(serde_json::to_value(persisted_greeks()).unwrap())
                .execute(&adapter.pool)
                .await
                .unwrap();
            "Error loading cache data: Greeks key ID SPY:WRONG.OPRA did not match payload ID SPY:CALL.OPRA"
        };

        let result = adapter.load_all().await;
        reset_test_database(&adapter).await;
        adapter.close().unwrap();
        assert_eq!(result.unwrap_err().to_string(), message);
    }

    #[rstest]
    #[case("INSERT INTO greeks (instrument_id, value) VALUES ('SPY:CALL.OPRA', 'null'::jsonb)")]
    #[case("INSERT INTO yield_curve (curve_name, value) VALUES ('USD', 'null'::jsonb)")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_greeks_and_yield_curve_loads_reject_corrupt_payload(#[case] statement: &str) {
        let mut adapter = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&adapter).await;
        sqlx::query(AssertSqlSafe(statement))
            .execute(&adapter.pool)
            .await
            .unwrap();
        let result = adapter.load_all().await;
        reset_test_database(&adapter).await;
        adapter.close().unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .starts_with("Error loading cache data: invalid type: null, expected struct")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_yield_curve_load_rejects_invalid_stored_curve() {
        let mut adapter = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&adapter).await;
        let curve = YieldCurve::new("USD".into(), vec![], vec![], 101.into(), 102.into());
        sqlx::query("INSERT INTO yield_curve (curve_name, value) VALUES ('USD', $1)")
            .bind(serde_json::to_value(curve).unwrap())
            .execute(&adapter.pool)
            .await
            .unwrap();
        let result = adapter.load_yield_curves().await;
        reset_test_database(&adapter).await;
        adapter.close().unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("one rate or at least three points")
        );
    }

    #[rstest]
    #[case(
        "ALTER TABLE greeks RENAME TO greeks_old",
        "greeks.instrument_id, greeks.value",
        "DROP TABLE greeks_old"
    )]
    #[case(
        "ALTER TABLE yield_curve RENAME TO yield_curve_old",
        "yield_curve.curve_name, yield_curve.value",
        "DROP TABLE yield_curve_old"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_connect_requires_greek_and_curve_schema_migration(
        #[case] rename: &str,
        #[case] missing: &str,
        #[case] cleanup: &str,
    ) {
        let mut adapter = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&adapter).await;
        adapter.close().unwrap();
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.clone().into()).await.unwrap();
        sqlx::query(AssertSqlSafe(rename))
            .execute(&pg)
            .await
            .unwrap();
        let blocked = get_test_pg_cache_database().await;
        let schema_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/sql").to_string();

        for _ in 0..2 {
            init_postgres(
                &pg,
                options.database.clone(),
                options.password.clone(),
                Some(schema_dir.clone()),
            )
            .await
            .unwrap();
        }

        sqlx::query(AssertSqlSafe(cleanup))
            .execute(&pg)
            .await
            .unwrap();
        let mut restored = get_test_pg_cache_database().await.unwrap();
        let greeks = restored.load_greeks().await.unwrap();
        let curves = restored.load_yield_curves().await.unwrap();
        restored.close().unwrap();
        pg.close().await;
        assert!(
            blocked
                .unwrap_err()
                .to_string()
                .contains(&format!("missing cache columns {missing}"))
        );
        assert!(greeks.is_empty());
        assert!(curves.is_empty());
    }

    fn persisted_greeks() -> GreeksData {
        GreeksData::new(
            InstrumentId::from("SPY:CALL.OPRA"),
            true,
            500.0,
            20_270_315,
            40,
            0.125,
            100.0,
            2.0,
            510.0,
            0.035,
            0.015,
            0.25,
            12.5,
            18.75,
            OptionGreekValues {
                delta: 0.625,
                gamma: 0.0125,
                vega: 2.5,
                theta: -0.125,
                rho: 1.0568268194997255,
            },
            0.75,
            1_800_000_000_123_456_789_u64.into(),
            1_800_000_000_987_654_321_u64.into(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_general_object_twice_updates_value() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let key = String::from("test_upsert_id");
        let first = Bytes::from("first_value");
        let second = Bytes::from("second_value");

        pg_cache.add(key.clone(), first.clone()).unwrap();
        wait_until_async(
            || async { pg_cache.load().unwrap().get(&key) == Some(&first) },
            Duration::from_secs(5),
        )
        .await;

        // Re-adding an existing key must update the stored value, matching the
        // in-memory cache's insert semantics, rather than fail on the primary key.
        pg_cache.add(key.clone(), second.clone()).unwrap();
        wait_until_async(
            || async { pg_cache.load().unwrap().get(&key) == Some(&second) },
            Duration::from_secs(5),
        )
        .await;

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_general_object_adds_to_cache() {
        let trader_id = TraderId::from(format!("GENERAL-ADD-{}", UUID4::new()));
        let mut pg_cache = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();

        let key = "test_id";
        let test_id_value = Bytes::from("test_value");
        pg_cache
            .add(key.to_string(), test_id_value.clone())
            .unwrap();
        wait_until_async(
            || async { pg_cache.load().unwrap().get(key) == Some(&test_id_value) },
            Duration::from_secs(5),
        )
        .await;

        let result = pg_cache.load().unwrap();
        assert_eq!(result, AHashMap::from([(key.to_string(), test_id_value)]));

        pg_cache.flush().unwrap();
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_general_entries_are_trader_scoped() {
        let trader_a = TraderId::from("GENERAL-001");
        let trader_b = TraderId::from("GENERAL-001:SECOND-002");
        let mut database = get_pg_cache_database(trader_a).await.unwrap();
        reset_test_database(&database).await;
        let key = "strategy:préférences";
        let legacy_key = "legacy-preferences";
        let legacy_value = b"old shared value";
        DatabaseQueries::add(
            &database.pool,
            legacy_key.to_string(),
            legacy_value.to_vec(),
        )
        .await
        .unwrap();

        let value_a = Bytes::from_static(b"value-a");
        let value_b = Bytes::from_static(b"value-b");
        for (trader_id, value) in [(trader_a, &value_a), (trader_b, &value_b)] {
            let writer = get_pg_cache_database(trader_id).await.unwrap();
            let mut cache = Cache::new(None, Some(Box::new(writer)));
            cache.add(key, value.clone()).unwrap();
            cache.dispose();
        }

        let reader_a = get_pg_cache_database(trader_a).await.unwrap();
        let reader_b = get_pg_cache_database(trader_b).await.unwrap();
        let mut cache_a = Cache::new(None, Some(Box::new(reader_a)));
        let mut cache_b = Cache::new(None, Some(Box::new(reader_b)));
        cache_a.reload().await.unwrap();
        cache_b.reload().await.unwrap();
        assert_eq!(cache_a.get(key).unwrap(), Some(&value_a));
        assert_eq!(cache_b.get(key).unwrap(), Some(&value_b));
        assert_eq!(cache_a.get(legacy_key).unwrap(), None);
        assert_eq!(cache_b.get(legacy_key).unwrap(), None);

        cache_a.flush_db().unwrap();
        cache_a.reload().await.unwrap();
        cache_b.reload().await.unwrap();
        assert_eq!(cache_a.get(key).unwrap(), None);
        assert_eq!(cache_b.get(key).unwrap(), Some(&value_b));
        assert_eq!(
            DatabaseQueries::load(&database.pool).await.unwrap()[legacy_key],
            legacy_value
        );

        cache_a.dispose();
        cache_b.dispose();
        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_archive_is_trader_local_and_survives_flush() {
        let owner = TraderId::from("ARCHIVE-001:OWNER-002");
        let writer = get_pg_cache_database(owner).await.unwrap();
        reset_test_database(&writer).await;
        let pool = writer.pool.clone();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let order = shared_order(&instrument, owner, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        let mut cache = Cache::new(None, Some(Box::new(writer)));

        let legacy = Cache::default()
            .snapshot_position_encoded(&position)
            .unwrap();
        DatabaseQueries::add(&pool, legacy.blob_ref.clone(), legacy.blob.to_vec())
            .await
            .unwrap();
        assert_eq!(cache.load_snapshot_blob(&legacy.blob_ref).unwrap(), None);

        let snapshot = cache.snapshot_position_encoded(&position).unwrap();
        let (blob_ref, blob) = (snapshot.blob_ref, snapshot.blob);

        cache.flush_db().unwrap();
        cache.dispose();

        let other = get_pg_cache_database(TraderId::from("ARCHIVE-002"))
            .await
            .unwrap();
        let mut other_cache = Cache::new(None, Some(Box::new(other)));
        assert_eq!(other_cache.load_snapshot_blob(&blob_ref).unwrap(), None);
        other_cache.dispose();

        let reader = get_pg_cache_database(owner).await.unwrap();
        let pool = reader.pool.clone();
        let mut restarted = Cache::new(None, Some(Box::new(reader)));
        let oms_key = format!(
            "cache-database:trader:{}:{owner}:{POSITION_OMS_KEY_PREFIX}P-OTHER",
            owner.as_str().len(),
        );
        DatabaseQueries::add(&pool, oms_key, b"INVALID".to_vec())
            .await
            .unwrap();
        let error = restarted.reload().await.unwrap_err();
        assert!(error.downcast_ref::<serde_json::Error>().is_some());

        let loaded = restarted.load_snapshot_blob(&blob_ref).unwrap().unwrap();
        assert_eq!(loaded, blob);
        restarted.restore_snapshot_blob(&blob_ref, loaded).unwrap();
        assert_eq!(
            restarted.position_snapshot_bytes(&position.id),
            Some(vec![blob.to_vec()])
        );

        DatabaseQueries::truncate(&pool).await.unwrap();
        restarted.dispose();
    }

    #[expect(
        clippy::similar_names,
        reason = "USDC and USDT are distinct currency symbols in this integration test"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "integration test inserts all supported instrument variants"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_currency_and_instruments() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        // Define currencies
        let btc = Currency::new("BTC", 8, 0, "BTC", CurrencyType::Crypto);
        let eth = Currency::new("ETH", 2, 0, "ETH", CurrencyType::Crypto);
        let gbp = Currency::new("GBP", 2, 0, "GBP", CurrencyType::Fiat);
        let usd = Currency::new("USD", 2, 0, "USD", CurrencyType::Fiat);
        let usdc = Currency::new("USDC", 8, 0, "USDC", CurrencyType::Crypto);
        let usdt = Currency::new("USDT", 2, 0, "USDT", CurrencyType::Crypto);

        // Insert all currencies
        pg_cache.add_currency(&btc).unwrap();
        pg_cache.add_currency(&eth).unwrap();
        pg_cache.add_currency(&gbp).unwrap();
        pg_cache.add_currency(&usd).unwrap();
        pg_cache.add_currency(&usdc).unwrap();
        pg_cache.add_currency(&usdt).unwrap();

        // Define all instruments
        let binary_option = binary_option();
        let crypto_future =
            crypto_future_btcusdt(2, 6, Price::from("0.01"), Quantity::from("0.000001"));
        let crypto_perpetual = crypto_perpetual_ethusdt();
        let currency_pair = currency_pair_ethusdt();
        let equity = equity_aapl();
        let futures_contract = futures_contract_es(None, None);
        let option_contract = option_contract_appl();

        // Insert all instruments
        pg_cache
            .add_instrument(&InstrumentAny::BinaryOption(binary_option.clone()))
            .unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::CryptoFuture(crypto_future.clone()))
            .unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual.clone()))
            .unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::CurrencyPair(currency_pair.clone()))
            .unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::Equity(equity.clone()))
            .unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::FuturesContract(futures_contract.clone()))
            .unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::OptionContract(option_contract.clone()))
            .unwrap();

        // Wait for cache to update
        wait_until_async(
            || async {
                let currencies = pg_cache.load_currencies().await.unwrap();
                let instruments = pg_cache.load_instruments().await.unwrap();
                currencies.len() >= 6 && instruments.len() >= 7
            },
            Duration::from_secs(5),
        )
        .await;

        // Check currency list is correct
        let currencies = pg_cache.load_currencies().await.unwrap();
        assert_eq!(currencies.len(), 6);
        assert_eq!(
            currencies
                .into_values()
                .map(|c| c.code.to_string())
                .collect::<HashSet<String>>(),
            vec![
                String::from("BTC"),
                String::from("ETH"),
                String::from("GBP"),
                String::from("USD"),
                String::from("USDC"),
                String::from("USDT")
            ]
            .into_iter()
            .collect::<HashSet<String>>()
        );

        // Check individual currencies
        assert_eq!(
            pg_cache
                .load_currency(&Ustr::from("BTC"))
                .await
                .unwrap()
                .unwrap(),
            btc
        );
        assert_eq!(
            pg_cache
                .load_currency(&Ustr::from("ETH"))
                .await
                .unwrap()
                .unwrap(),
            eth
        );
        assert_eq!(
            pg_cache
                .load_currency(&Ustr::from("GBP"))
                .await
                .unwrap()
                .unwrap(),
            gbp
        );
        assert_eq!(
            pg_cache
                .load_currency(&Ustr::from("USD"))
                .await
                .unwrap()
                .unwrap(),
            usd
        );
        assert_eq!(
            pg_cache
                .load_currency(&Ustr::from("USDC"))
                .await
                .unwrap()
                .unwrap(),
            usdc
        );
        assert_eq!(
            pg_cache
                .load_currency(&Ustr::from("USDT"))
                .await
                .unwrap()
                .unwrap(),
            usdt
        );

        // Check individual instruments
        assert_eq!(
            pg_cache
                .load_instrument(&binary_option.id())
                .await
                .unwrap()
                .unwrap(),
            InstrumentAny::BinaryOption(binary_option.clone())
        );
        assert_eq!(
            pg_cache
                .load_instrument(&crypto_future.id())
                .await
                .unwrap()
                .unwrap(),
            InstrumentAny::CryptoFuture(crypto_future.clone())
        );
        assert_eq!(
            pg_cache
                .load_instrument(&crypto_perpetual.id())
                .await
                .unwrap()
                .unwrap(),
            InstrumentAny::CryptoPerpetual(crypto_perpetual.clone())
        );
        assert_eq!(
            pg_cache
                .load_instrument(&currency_pair.id())
                .await
                .unwrap()
                .unwrap(),
            InstrumentAny::CurrencyPair(currency_pair.clone())
        );
        assert_eq!(
            pg_cache
                .load_instrument(&equity.id())
                .await
                .unwrap()
                .unwrap(),
            InstrumentAny::Equity(equity.clone())
        );
        assert_eq!(
            pg_cache
                .load_instrument(&futures_contract.id())
                .await
                .unwrap()
                .unwrap(),
            InstrumentAny::FuturesContract(futures_contract.clone())
        );
        assert_eq!(
            pg_cache
                .load_instrument(&option_contract.id())
                .await
                .unwrap()
                .unwrap(),
            InstrumentAny::OptionContract(option_contract.clone())
        );

        // Check instrument list is correct
        let instruments = pg_cache.load_instruments().await.unwrap();
        assert_eq!(instruments.len(), 7);
        assert_eq!(
            instruments.into_keys().collect::<HashSet<InstrumentId>>(),
            vec![
                binary_option.id(),
                crypto_future.id(),
                crypto_perpetual.id(),
                currency_pair.id(),
                equity.id(),
                futures_contract.id(),
                option_contract.id()
            ]
            .into_iter()
            .collect::<HashSet<InstrumentId>>()
        );

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[rstest]
    #[case("instrument", "underlying_instrument_id")]
    #[case("instrument", "strike_currency")]
    #[case("instrument", "premium_style")]
    #[case("instrument", "exercise_style")]
    #[case("instrument", "settlement_type")]
    #[case("instrument", "tick_scheme")]
    #[case("betting_instrument", "selection_handicap")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_connect_requires_instrument_schema_migration(
        #[case] table: &str,
        #[case] column: &str,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&database).await;
        database.close().unwrap();
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pool = connect_test_pg(options.into()).await.unwrap();
        sqlx::query(AssertSqlSafe(format!(
            "ALTER TABLE {table} RENAME COLUMN {column} TO hidden_test_column"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let blocked = get_test_pg_cache_database().await;
        sqlx::query(AssertSqlSafe(format!(
            "ALTER TABLE {table} RENAME COLUMN hidden_test_column TO {column}"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let mut restored = get_test_pg_cache_database().await.unwrap();
        restored.close().unwrap();
        pool.close().await;
        assert!(
            blocked
                .unwrap_err()
                .to_string()
                .contains(&format!("missing cache columns {table}.{column}"))
        );
    }

    #[rstest]
    #[case::missing(
        "ALTER TRIGGER instrument_delete_betting_metadata ON instrument RENAME TO hidden_test_trigger",
        "ALTER TRIGGER hidden_test_trigger ON instrument RENAME TO instrument_delete_betting_metadata"
    )]
    #[case::disabled(
        "ALTER TABLE instrument DISABLE TRIGGER instrument_delete_betting_metadata",
        "ALTER TABLE instrument ENABLE TRIGGER instrument_delete_betting_metadata"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_connect_requires_betting_cleanup_trigger(
        #[case] hide_trigger: &'static str,
        #[case] restore_trigger: &'static str,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        sqlx::query(hide_trigger)
            .execute(&database.pool)
            .await
            .unwrap();
        let blocked = get_test_pg_cache_database().await;
        sqlx::query(restore_trigger)
            .execute(&database.pool)
            .await
            .unwrap();

        let mut restored = get_test_pg_cache_database().await.unwrap();
        restored.close().unwrap();
        database.close().unwrap();

        assert!(
            blocked
                .unwrap_err()
                .to_string()
                .contains("missing or disabled instrument_delete_betting_metadata trigger")
        );
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_betting_instrument_round_trip() {
        let mut original = betting();
        original.event_id = u64::MAX;
        original.event_name = Ustr::from("Conference final");
        original.market_start_time = UnixNanos::from(1_700_000_000_000_000_456_u64);
        original.selection_handicap = -1.5;
        original.ts_event = UnixNanos::from(1_700_000_000_000_000_123_u64);
        original.ts_init = UnixNanos::from(1_700_000_000_000_000_789_u64);

        let mut replacement = original.clone();
        original.max_price = None;
        original.min_price = None;
        replacement.event_type_id = 2;
        replacement.event_type_name = Ustr::from("Tennis");
        replacement.competition_id = 3;
        replacement.competition_name = Ustr::from("Australian Open");
        replacement.event_id = 4;
        replacement.event_name = Ustr::from("Women's final");
        replacement.event_country_code = Ustr::from("AU");
        replacement.event_open_date = UnixNanos::from(1_800_000_000_000_000_123_u64);
        replacement.betting_type = Ustr::from("LINE");
        replacement.market_id = Ustr::from("1-55555555");
        replacement.market_name = Ustr::from("Total games");
        replacement.market_type = Ustr::from("OVER_UNDER");
        replacement.market_start_time = UnixNanos::from(1_800_000_000_000_000_456_u64);
        replacement.selection_id = 5;
        replacement.selection_name = Ustr::from("Over");
        replacement.selection_handicap = 21.5;
        replacement.tick_scheme = Some(Ustr::from("FIXED_PRECISION_2"));

        let mut other = betting();
        other.id = InstrumentId::from("1-77777777.BETFAIR");
        other.raw_symbol = Symbol::from("1-77777777");
        other.market_id = Ustr::from("1-77777777");

        let original = original.into_any();
        let replacement = replacement.into_any();
        let other = other.into_any();
        let mut writer = get_test_pg_cache_database().await.unwrap();
        writer.add_currency(&original.quote_currency()).unwrap();
        writer.add_instrument(&original).unwrap();
        writer.add_instrument(&other).unwrap();
        writer.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let id = original.id();
        let loaded = restarted.load_instrument(&id).await.unwrap().unwrap();
        assert_entirely_equal(&loaded, &original);

        DatabaseQueries::add_instrument(&restarted.pool, "BETTING", Box::new(replacement.clone()))
            .await
            .unwrap();
        let (_, recovered) = restarted.load_for_recovery(false).await.unwrap();
        assert_entirely_equal(&recovered.instruments[&id], &replacement);
        assert_entirely_equal(&recovered.instruments[&other.id()], &other);

        sqlx::query("DELETE FROM instrument WHERE id = $1")
            .bind(id.to_string())
            .execute(&restarted.pool)
            .await
            .unwrap();
        let metadata: Option<String> = sqlx::query_scalar(
            "SELECT instrument_id FROM betting_instrument WHERE instrument_id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(&restarted.pool)
        .await
        .unwrap();
        assert_eq!(metadata, None);

        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[rstest]
    #[case::missing(None, "missing betting_instrument row")]
    #[case::negative_id(Some("-1"), "event_type_id")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_betting_instrument_reports_invalid_metadata(
        #[case] event_type_id: Option<&str>,
        #[case] expected_error: &str,
    ) {
        let expected = betting().into_any();
        let id = expected.id();
        let mut writer = get_test_pg_cache_database().await.unwrap();
        writer.add_currency(&expected.quote_currency()).unwrap();
        writer.add_instrument(&expected).unwrap();
        writer.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();

        if let Some(event_type_id) = event_type_id {
            sqlx::query(
                "UPDATE betting_instrument SET event_type_id = $2 WHERE instrument_id = $1",
            )
            .bind(id.to_string())
            .bind(event_type_id)
            .execute(&restarted.pool)
            .await
            .unwrap();
        } else {
            sqlx::query("DELETE FROM betting_instrument WHERE instrument_id = $1")
                .bind(id.to_string())
                .execute(&restarted.pool)
                .await
                .unwrap();
        }

        let single = restarted.load_instrument(&id).await.unwrap_err();
        let bulk = restarted.load_for_recovery(false).await.unwrap_err();
        for error in [single, bulk] {
            let message = format!("{error:#}");
            assert!(message.contains(&format!("Invalid betting instrument row {id}")));
            assert!(message.contains(expected_error));
        }

        DatabaseQueries::add_instrument(&restarted.pool, "BETTING", Box::new(expected.clone()))
            .await
            .unwrap();
        let (_, recovered) = restarted.load_for_recovery(false).await.unwrap();
        assert_entirely_equal(&recovered.instruments[&id], &expected);

        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_betting_instrument_upsert_rolls_back_on_metadata_error() {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let original = betting();
        let id = original.id();
        DatabaseQueries::add_currency(&database.pool, original.quote_currency())
            .await
            .unwrap();
        DatabaseQueries::add_instrument(&database.pool, "BETTING", Box::new(original.clone()))
            .await
            .unwrap();

        sqlx::query(
            "ALTER TABLE betting_instrument ADD CONSTRAINT test_reject_event_type
             CHECK (event_type_id <> '2')",
        )
        .execute(&database.pool)
        .await
        .unwrap();

        let mut replacement = original.clone();
        replacement.event_type_id = 2;
        replacement.raw_symbol = Symbol::from("replacement");
        let failed =
            DatabaseQueries::add_instrument(&database.pool, "BETTING", Box::new(replacement)).await;

        sqlx::query("ALTER TABLE betting_instrument DROP CONSTRAINT test_reject_event_type")
            .execute(&database.pool)
            .await
            .unwrap();

        assert!(
            failed
                .unwrap_err()
                .to_string()
                .contains("test_reject_event_type")
        );
        let loaded = database.load_instrument(&id).await.unwrap().unwrap();
        assert_entirely_equal(&loaded, &original.into_any());

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_betting_instrument_clears_metadata_after_concurrent_kind_change() {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let replacement = audusd_sim();
        let id = replacement.id();
        for currency in [replacement.base_currency, replacement.quote_currency] {
            DatabaseQueries::add_currency(&database.pool, currency)
                .await
                .unwrap();
        }

        let mut transaction = database.pool.begin().await.unwrap();
        let writer_pid = backend_pid(&mut transaction).await;

        // The uncommitted insert is invisible to the DeFi writer's preliminary row lookup
        sqlx::query(
            "WITH inserted AS (
                INSERT INTO instrument (
                    id, kind, raw_symbol, price_precision, price_increment, margin_init,
                    margin_maint, ts_event, ts_init
                )
                VALUES ($1, 'BETTING', 'race', 2, '0.01', '0', '0', '1', '2')
                RETURNING id
             )
             INSERT INTO betting_instrument (
                instrument_id, event_type_id, event_type_name, competition_id, competition_name,
                event_id, event_name, event_country_code, event_open_date, betting_type, market_id,
                market_name, market_type, market_start_time, selection_id, selection_name, selection_handicap
             )
             SELECT id, '1', 'Tennis', '2', 'Open', '3', 'Final', 'AU', '4', 'ODDS', 'market',
                    'Winner', 'MATCH_ODDS', '5', '6', 'Player', 0.0
             FROM inserted",
        )
        .bind(id.to_string())
        .execute(&mut *transaction)
        .await
        .unwrap();

        let pool = database.pool.clone();
        let replace = tokio::spawn(async move {
            DatabaseQueries::add_instrument(&pool, "CURRENCY_PAIR", Box::new(replacement)).await
        });

        wait_until_async(
            || async {
                sqlx::query_scalar::<_, bool>(
                    r#"SELECT EXISTS (
                        SELECT 1 FROM pg_stat_activity
                        WHERE $1 = ANY(pg_blocking_pids(pid))
                          AND query LIKE '%INSERT INTO "instrument"%'
                    )"#,
                )
                .bind(writer_pid)
                .fetch_one(&database.pool)
                .await
                .unwrap()
            },
            POSTGRES_SETUP_TIMEOUT,
        )
        .await;

        transaction.commit().await.unwrap();
        replace.await.unwrap().unwrap();

        let loaded = database.load_instrument(&id).await.unwrap();
        let metadata: Option<String> = sqlx::query_scalar(
            "SELECT instrument_id FROM betting_instrument WHERE instrument_id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(&database.pool)
        .await
        .unwrap();

        assert!(matches!(loaded, Some(InstrumentAny::CurrencyPair(pair)) if pair.id == id));
        assert_eq!(metadata, None);

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[case::populated(true)]
    #[case::nulls(false)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_futures_spread_round_trip(
        mut futures_spread_es: FuturesSpread,
        #[case] populated: bool,
    ) {
        futures_spread_es.raw_symbol = Symbol::from("ESM4-ESU4-LOCAL");
        futures_spread_es.currency = Currency::EUR();
        futures_spread_es.price_precision = 3;
        futures_spread_es.price_increment = Price::from("0.025");
        futures_spread_es.multiplier = Quantity::from("50");
        futures_spread_es.lot_size = Quantity::from("5");
        futures_spread_es.margin_init = Decimal::from_str("0.17").unwrap();
        futures_spread_es.margin_maint = Decimal::from_str("0.09").unwrap();
        futures_spread_es.ts_event = UnixNanos::from(1_700_000_000_000_000_123_u64);
        futures_spread_es.ts_init = UnixNanos::from(1_700_000_000_000_000_456_u64);
        futures_spread_es.exchange = populated.then(|| Ustr::from("XCME"));
        futures_spread_es.max_quantity = populated.then(|| Quantity::from("137"));
        futures_spread_es.min_quantity = populated.then(|| Quantity::from("2"));
        futures_spread_es.max_price = populated.then(|| Price::from("8.625"));
        futures_spread_es.min_price = populated.then(|| Price::from("-3.125"));
        futures_spread_es.tick_scheme = populated.then(|| Ustr::from("FIXED_PRECISION_3"));
        futures_spread_es.info = populated.then(|| {
            serde_json::from_value(serde_json::json!({
                "legs": [
                    {"instrument_id": "ESM4.GLBX", "ratio": 1},
                    {"instrument_id": "ESU4.GLBX", "ratio": -1}
                ],
                "strategy": "calendar"
            }))
            .unwrap()
        });

        let expected = futures_spread_es.into_any();
        let mut writer = get_test_pg_cache_database().await.unwrap();
        writer.add_currency(&expected.quote_currency()).unwrap();
        writer.add_instrument(&expected).unwrap();
        writer.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let loaded = restarted
            .load_instrument(&expected.id())
            .await
            .unwrap()
            .unwrap();
        let recovered = restarted.load_all().await.unwrap().instruments;

        assert_entirely_equal(&loaded, &expected);
        assert_entirely_equal(&recovered[&expected.id()], &expected);

        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[rstest]
    #[case("raw_symbol", "''")]
    #[case("settlement_currency", "'EUR'")]
    #[case("is_inverse", "TRUE")]
    #[case("activation_ns", "'invalid'")]
    #[case("activation_ns", "'1.0'")]
    #[case("expiration_ns", "'2024-06-21'")]
    #[case("ts_event", "'1e3'")]
    #[case("ts_init", "'1.5'")]
    #[case("price_precision", "3")]
    #[case("size_precision", "1")]
    #[case("size_increment", "'2'")]
    #[case("size_increment", "'1.0'")]
    #[case("max_price", "'invalid'")]
    #[case("margin_init", "'0.00000000000000000000000000001'")]
    #[case("margin_maint", "'1.23456789012345678901234567891'")]
    #[case("tick_scheme", "'UNKNOWN'")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_futures_spread_invalid_rows(
        futures_spread_es: FuturesSpread,
        #[case] column: &str,
        #[case] value: &str,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let id = futures_spread_es.id;
        for currency in [futures_spread_es.currency, Currency::EUR()] {
            DatabaseQueries::add_currency(&database.pool, currency)
                .await
                .unwrap();
        }

        DatabaseQueries::add_instrument(
            &database.pool,
            "FUTURES_SPREAD",
            Box::new(futures_spread_es),
        )
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE instrument SET {column} = {value} WHERE id = $1"
        )))
        .bind(id.to_string())
        .execute(&database.pool)
        .await
        .unwrap();

        let lookup_error = database.load_instrument(&id).await.unwrap_err();
        let bulk_error = database.load_instruments().await.unwrap_err();
        for error in [lookup_error, bulk_error] {
            let sqlx::Error::Decode(source) = error.downcast::<sqlx::Error>().unwrap() else {
                panic!("Expected a SQL decode error for {id}");
            };

            let message = source.to_string();
            assert!(
                message.starts_with(&format!("Invalid FuturesSpread row Some(\"{id}\"): ")),
                "{message}"
            );
            assert!(message.contains(column), "{message}");
        }

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_option_spread_round_trip(mut option_spread: OptionSpread) {
        option_spread.raw_symbol = Symbol::from("SR3-VERTICAL-LOCAL");
        option_spread.price_precision = 3;
        option_spread.price_increment = Price::from("0.025");
        option_spread.multiplier = Quantity::from("25");
        option_spread.lot_size = Quantity::from("5");
        option_spread.margin_init = Decimal::from_str("0.17").unwrap();
        option_spread.margin_maint = Decimal::from_str("0.09").unwrap();
        option_spread.ts_event = UnixNanos::from(1_700_000_000_000_000_123_u64);
        option_spread.ts_init = UnixNanos::from(1_700_000_000_000_000_456_u64);
        for populated in [true, false] {
            option_spread.exchange = populated.then(|| Ustr::from("XCME"));
            option_spread.max_quantity = populated.then(|| Quantity::from("137"));
            option_spread.min_quantity = populated.then(|| Quantity::from("2"));
            option_spread.max_price = populated.then(|| Price::from("8.625"));
            option_spread.min_price = populated.then(|| Price::from("-3.125"));
            option_spread.tick_scheme = populated.then(|| Ustr::from("FIXED_PRECISION_3"));
            option_spread.info = populated.then(|| {
                let info = serde_json::json!({
                    "legs": [
                        {"instrument_id": "SR3H4-C95.GLBX", "ratio": 1},
                        {"instrument_id": "SR3H4-C96.GLBX", "ratio": -1}
                    ],
                    "strategy": "vertical"
                });
                serde_json::from_value(info).unwrap()
            });

            let expected = option_spread.clone().into_any();
            let mut database = get_test_pg_cache_database().await.unwrap();
            database.add_currency(&expected.quote_currency()).unwrap();
            database.add_instrument(&expected).unwrap();
            database.close().unwrap();

            let mut restarted = get_test_pg_cache_database().await.unwrap();
            let loaded = restarted
                .load_instrument(&expected.id())
                .await
                .unwrap()
                .unwrap();
            let all = restarted.load_instruments().await.unwrap();

            assert_entirely_equal(&loaded, &expected);
            assert_entirely_equal(&all[&expected.id()], &expected);

            if !populated {
                reset_test_database(&restarted).await;
            }

            restarted.close().unwrap();
        }
    }

    #[rstest]
    #[case("id", "'BROKEN'")]
    #[case("raw_symbol", "''")]
    #[case("asset_class", "NULL")]
    #[case("exchange", "chr(233)")]
    #[case("underlying", "NULL")]
    #[case("strategy_type", "''")]
    #[case("quote_currency", "NULL")]
    #[case("activation_ns", "'invalid'")]
    #[case("expiration_ns", "'-1'")]
    #[case("price_precision", "-1")]
    #[case("price_precision", "256")]
    #[case("price_precision", "3")]
    #[case("price_increment", "'invalid'")]
    #[case("price_increment", "'0.00'")]
    #[case("size_precision", "1")]
    #[case("size_increment", "'0'")]
    #[case("size_increment", "'1.0'")]
    #[case("multiplier", "'0'")]
    #[case("lot_size", "'0'")]
    #[case("max_quantity", "'invalid'")]
    #[case("min_quantity", "'invalid'")]
    #[case("max_price", "'invalid'")]
    #[case("min_price", "'invalid'")]
    #[case("margin_init", "'invalid'")]
    #[case("margin_maint", "'invalid'")]
    #[case("tick_scheme", "'UNKNOWN'")]
    #[case("info", "'[]'::json")]
    #[case("ts_event", "'invalid'")]
    #[case("ts_init", "'invalid'")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_option_spread_invalid_rows(
        option_spread: OptionSpread,
        #[case] column: &str,
        #[case] value: &str,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        DatabaseQueries::add_currency(&database.pool, option_spread.currency)
            .await
            .unwrap();
        DatabaseQueries::add_instrument(
            &database.pool,
            "OPTION_SPREAD",
            Box::new(option_spread.clone()),
        )
        .await
        .unwrap();
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE instrument SET {column} = {value} WHERE id = $1 RETURNING *"
        )))
        .bind(option_spread.id.to_string())
        .fetch_one(&database.pool)
        .await
        .unwrap();

        let direct_error = OptionSpreadRow::from_row(&row).unwrap_err().to_string();
        let dispatch_error = InstrumentAnyRow::from_row(&row).unwrap_err().to_string();
        let load_error = database.load_instruments().await.unwrap_err().to_string();
        for error in [direct_error, dispatch_error, load_error] {
            assert!(error.contains("OptionSpread row"), "{error}");

            let column_context = if column == "id" { "column id:" } else { column };

            assert!(error.contains(column_context), "{error}");

            let id = if column == "id" {
                "BROKEN".to_string()
            } else {
                option_spread.id.to_string()
            };

            assert!(error.contains(&id), "{error}");
        }

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[case("", "raw_symbol")]
    #[case(
        ", 'TEST'::text AS raw_symbol, 'FX'::asset_class AS asset_class",
        "exchange"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_option_spread_missing_column(#[case] projection: &str, #[case] column: &str) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT 'OPTION_SPREAD'::text AS kind, 'TEST.GLBX'::text AS id{projection}"
        )))
        .fetch_one(&database.pool)
        .await
        .unwrap();

        let error = InstrumentAnyRow::from_row(&row).unwrap_err().to_string();

        assert!(error.contains("TEST.GLBX"), "{error}");
        assert!(error.contains(column), "{error}");
        database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_instrument_null_kind_returns_error() {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let row = sqlx::query("SELECT NULL::text AS kind")
            .fetch_one(&database.pool)
            .await
            .unwrap();

        let error = InstrumentAnyRow::from_row(&row).unwrap_err();

        let sqlx::Error::ColumnDecode { index, .. } = error else {
            panic!("expected column decode error, was {error:?}");
        };

        assert_eq!(index, "\"kind\"");
        database.close().unwrap();
    }

    #[rstest]
    #[case::option_contract(option_contract_appl().into_any())]
    #[case::crypto_option(crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1")).into_any())]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_option_terms_round_trip(
        #[case] instrument: InstrumentAny,
        #[values(false, true)] boxed: bool,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        for currency in [
            instrument.base_currency(),
            Some(instrument.quote_currency()),
            Some(Currency::JPY()),
            Some(Currency::EUR()),
        ]
        .into_iter()
        .flatten()
        {
            DatabaseQueries::add_currency(&database.pool, currency)
                .await
                .unwrap();
        }

        let id = instrument.id();
        let (underlying_id, option_kind) = match &instrument {
            InstrumentAny::OptionContract(_) => ("AAPL.NASDAQ", "CALL"),
            InstrumentAny::CryptoOption(_) => ("BTCUSDT.BINANCE", "PUT"),
            _ => unreachable!("option fixtures only"),
        };

        for (known, style, settlement, premium) in [
            (true, Some("AMERICAN"), Some("CASH"), Some("UPFRONT")),
            (
                true,
                Some("EUROPEAN"),
                Some("PHYSICAL"),
                Some("FUTURES_STYLE"),
            ),
            (false, Some("BERMUDAN"), Some("CASH"), None),
            (true, Some("EUROPEAN"), None, Some("FUTURES_STYLE")),
            (true, None, Some("PHYSICAL"), Some("UPFRONT")),
            (false, None, None, None),
        ] {
            let mut encoded = serde_json::to_value(&instrument).unwrap();
            let fields = encoded
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap();
            fields["strike_currency"] = serde_json::json!(if known { "JPY" } else { "EUR" });
            fields["settlement_currency"] = serde_json::json!(if known { "EUR" } else { "JPY" });
            fields["underlying_instrument_id"] =
                serde_json::to_value(known.then_some(underlying_id)).unwrap();
            fields["premium_style"] = serde_json::to_value(premium).unwrap();
            fields["exercise_style"] = serde_json::to_value(style).unwrap();
            fields["settlement_type"] = serde_json::to_value(settlement).unwrap();
            let expected: InstrumentAny = serde_json::from_value(encoded.clone()).unwrap();
            if boxed {
                let kind = match &expected {
                    InstrumentAny::OptionContract(_) => "OPTION_CONTRACT",
                    InstrumentAny::CryptoOption(_) => "CRYPTO_OPTION",
                    _ => unreachable!("option fixtures only"),
                };

                DatabaseQueries::add_instrument(&database.pool, kind, Box::new(expected.clone()))
                    .await
                    .unwrap();
            } else {
                database.add_instrument(&expected).unwrap();
                wait_until_async(
                    || async {
                        database
                            .load_instrument(&id)
                            .await
                            .unwrap()
                            .is_some_and(|loaded| serde_json::to_value(loaded).unwrap() == encoded)
                    },
                    Duration::from_secs(5),
                )
                .await;
            }

            let loaded = database.load_instrument(&id).await.unwrap().unwrap();
            let all = database.load_instruments().await.unwrap();
            let stored: (Option<String>, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
                "SELECT option_kind, premium_style, exercise_style, settlement_type FROM instrument WHERE id = $1",
            )
            .bind(id.to_string())
            .fetch_one(&database.pool)
            .await
            .unwrap();
            assert_entirely_equal(&loaded, &expected);
            assert_entirely_equal(&all[&id], &expected);
            assert_eq!(
                stored,
                (
                    Some(option_kind.to_string()),
                    premium.map(str::to_string),
                    style.map(str::to_string),
                    settlement.map(str::to_string)
                )
            );
        }

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[case::option_contract(option_contract_appl().into_any())]
    #[case::crypto_option(crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1")).into_any())]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_invalid_option_terms_return_field_error(
        #[case] instrument: InstrumentAny,
        #[values("single", "bulk", "all")] load: &str,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&database).await;
        let valid = currency_pair_ethusdt().into_any();

        for currency in [
            instrument.base_currency(),
            Some(instrument.quote_currency()),
            Some(instrument.settlement_currency()),
            valid.base_currency(),
            Some(valid.quote_currency()),
        ]
        .into_iter()
        .flatten()
        {
            DatabaseQueries::add_currency(&database.pool, currency)
                .await
                .unwrap();
        }

        let id = instrument.id();
        database.add_instrument(&instrument).unwrap();
        database.add_instrument(&valid).unwrap();
        wait_until_async(
            || async { database.load_instruments().await.unwrap().len() == 2 },
            Duration::from_secs(5),
        )
        .await;

        for field in [
            "underlying_instrument_id",
            "exercise_style",
            "settlement_type",
        ] {
            sqlx::query(AssertSqlSafe(format!(
                "UPDATE instrument SET {field} = 'INVALID' WHERE id = $1"
            )))
            .bind(id.to_string())
            .execute(&database.pool)
            .await
            .unwrap();

            let error = match load {
                "single" => database.load_instrument(&id).await.unwrap_err(),
                "bulk" => database.load_instruments().await.unwrap_err(),
                "all" => database.load_all().await.unwrap_err(),
                _ => unreachable!("cache load methods only"),
            };

            let valid_loaded = database
                .load_instrument(&valid.id())
                .await
                .unwrap()
                .unwrap();

            if load == "all" {
                assert!(error.to_string().contains(field));
            } else {
                let sqlx::Error::ColumnDecode { index, source } =
                    error.downcast_ref::<sqlx::Error>().unwrap()
                else {
                    panic!("expected column decode error, was {error:?}");
                };

                assert_eq!(index, field);

                if field != "underlying_instrument_id" {
                    assert_eq!(
                        source.downcast_ref::<strum::ParseError>(),
                        Some(&strum::ParseError::VariantNotFound),
                    );
                }
            }

            assert_entirely_equal(&valid_loaded, &valid);

            sqlx::query(AssertSqlSafe(format!(
                "UPDATE instrument SET {field} = NULL WHERE id = $1"
            )))
            .bind(id.to_string())
            .execute(&database.pool)
            .await
            .unwrap();
            let restored = database.load_all().await.unwrap().instruments;

            assert_eq!(restored.len(), 2);
            assert_entirely_equal(&restored[&id], &instrument);
            assert_entirely_equal(&restored[&valid.id()], &valid);
        }

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_cache_queries_report_invalid_instrument_and_order_scalars() {
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(POSTGRES_SETUP_TIMEOUT)
            .connect_with(options.into())
            .await
            .unwrap();

        // Session-local views supply synthetic rows through the pool's single connection
        sqlx::raw_sql(
            r#"
            CREATE TEMP VIEW instrument AS
            SELECT 'DEMO.XNAS'::text AS id, 'BINARY_OPTION'::text AS kind,
                   'DEMO'::text AS raw_symbol, 'EQUITY'::text AS asset_class,
                   'USD'::text AS quote_currency, '1'::text AS activation_ns,
                   '2'::text AS expiration_ns, 2 AS price_precision, 0 AS size_precision,
                   ''::text AS price_increment, NULL::text AS base_currency,
                   NULL::text AS settlement_currency, NULL::text AS strike_currency;
            CREATE TEMP VIEW betting_instrument AS SELECT NULL::text AS instrument_id;
            CREATE TEMP VIEW order_event AS
            SELECT '00000000-0000-4000-8000-000000000000'::text AS id,
                   'OrderInitialized'::text AS kind, 'DEMO-001'::text AS trader_id,
                   'DEMO-002'::text AS strategy_id, 'DEMO.XNAS'::text AS instrument_id,
                   'DEMO-003'::text AS client_order_id, ''::text AS order_type,
                   CURRENT_TIMESTAMP AS created_at;
            CREATE TEMP VIEW "order" AS
            SELECT trader_id, strategy_id, instrument_id, client_order_id, order_type,
                   NULL::text AS venue_order_id, NULL::text AS position_id,
                   NULL::text AS account_id, NULL::text AS last_trade_id
            FROM order_event;
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let instrument_id = InstrumentId::from("DEMO.XNAS");
        let trader_id = TraderId::new("DEMO-001");
        let order_id = ClientOrderId::new("DEMO-003");
        let mut database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let original_pool = std::mem::replace(&mut database.pool, pool.clone());

        let snapshot_error = database.load_order_snapshot(&order_id).unwrap_err();
        let snapshot_message = snapshot_error.to_string();

        let errors = [
            (
                DatabaseQueries::load_instrument(&pool, &instrument_id)
                    .await
                    .unwrap_err(),
                "price_increment",
            ),
            (
                DatabaseQueries::load_instruments(&pool).await.unwrap_err(),
                "price_increment",
            ),
            (
                DatabaseQueries::load_order(&pool, &order_id, &trader_id)
                    .await
                    .unwrap_err(),
                "order_type",
            ),
            (
                DatabaseQueries::load_orders(&pool, &trader_id)
                    .await
                    .unwrap_err(),
                "order_type",
            ),
            (
                database.load_order(&order_id).await.unwrap_err(),
                "order_type",
            ),
            (snapshot_error, "order_type"),
        ];

        for (error, field) in errors {
            let Some(sqlx::Error::Decode(source)) = error.downcast_ref::<sqlx::Error>() else {
                panic!("Expected a decode error for {field}, was {error:#}");
            };

            assert!(
                source
                    .to_string()
                    .starts_with(&format!("Invalid {field}: "))
            );
        }

        assert!(snapshot_message.contains(order_id.as_str()));
        assert!(snapshot_message.contains("Invalid order_type"));

        database.close().unwrap();
        original_pool.close().await;
    }

    #[rstest]
    #[case(binary_option().into_any())]
    #[case(cfd_gold().into_any())]
    #[case(commodity_gold().into_any())]
    #[case(crypto_future_btcusdt(2, 6, Price::from("0.01"), Quantity::from("0.000001")).into_any())]
    #[case(crypto_futures_spread_btc_deribit().into_any())]
    #[case(crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1")).into_any())]
    #[case(crypto_option_spread_btc_deribit().into_any())]
    #[case(crypto_perpetual_ethusdt().into_any())]
    #[case(currency_pair_ethusdt().into_any())]
    #[case(equity_aapl().into_any())]
    #[case(futures_contract_es(None, None).into_any())]
    #[case(index_instrument_spx().into_any())]
    #[case(option_contract_appl().into_any())]
    #[case(perpetual_contract_eurusd().into_any())]
    #[case(tokenized_asset_aaplx().into_any())]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_instrument_info_round_trip(#[case] instrument: InstrumentAny) {
        let mut database = get_test_pg_cache_database().await.unwrap();

        for currency in [
            instrument.base_currency(),
            Some(instrument.quote_currency()),
            Some(instrument.settlement_currency()),
        ]
        .into_iter()
        .flatten()
        {
            database.add_currency(&currency).unwrap();
        }
        let id = instrument.id();
        let mut encoded = serde_json::to_value(instrument).unwrap();
        for info in [
            serde_json::json!({"symbol": id.to_string(), "filters": [{"min": "10.005", "applyToMarket": false}], "active": true}),
            serde_json::json!({"replacement": ["98.76543219", false, null]}),
            serde_json::json!({}),
            serde_json::Value::Null,
        ] {
            encoded
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()["info"] = info.clone();
            let instrument: InstrumentAny = serde_json::from_value(encoded.clone()).unwrap();
            database.add_instrument(&instrument).unwrap();
            wait_until_async(
                || async {
                    database
                        .load_instrument(&id)
                        .await
                        .unwrap()
                        .is_some_and(|loaded| serde_json::to_value(loaded.info()).unwrap() == info)
                },
                Duration::from_secs(5),
            )
            .await;

            let loaded = database.load_instrument(&id).await.unwrap().unwrap();
            let all = database.load_instruments().await.unwrap();
            assert_eq!(serde_json::to_value(loaded.info()).unwrap(), info);
            assert_eq!(serde_json::to_value(all[&id].info()).unwrap(), info);
        }
        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[case::perpetual("CRYPTO_PERPETUAL", crypto_perpetual_ethusdt().into_any())]
    #[case::spot("CURRENCY_PAIR", currency_pair_ethusdt().into_any())]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_significant_figures_tick_scheme_round_trip(
        #[case] kind: &str,
        #[case] mut instrument: InstrumentAny,
    ) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let unknown = Ustr::from("CACHE_TEST_UNREGISTERED_GRID");
        let significant_figures = Ustr::from(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME);
        let mut option = binary_option();
        option.tick_scheme = Some(unknown);
        let option = option.into_any();
        let option_id = option.id();

        for currency in [
            instrument.base_currency(),
            Some(instrument.quote_currency()),
            Some(instrument.settlement_currency()),
            Some(option.quote_currency()),
        ]
        .into_iter()
        .flatten()
        {
            DatabaseQueries::add_currency(&database.pool, currency)
                .await
                .unwrap();
        }

        DatabaseQueries::add_instrument(&database.pool, "BINARY_OPTION", Box::new(option))
            .await
            .unwrap();

        let id = instrument.id();
        for (scheme, expected_scheme, expected_bid) in [
            (None, None, "2599.99"),
            (
                Some(significant_figures),
                Some(significant_figures),
                "2599.90",
            ),
            (Some(unknown), None, "2599.99"),
        ] {
            match &mut instrument {
                InstrumentAny::CryptoPerpetual(perpetual) => perpetual.tick_scheme = scheme,
                InstrumentAny::CurrencyPair(spot) => spot.tick_scheme = scheme,
                _ => unreachable!("expected a crypto perpetual or currency pair"),
            }

            DatabaseQueries::add_instrument(&database.pool, kind, Box::new(instrument.clone()))
                .await
                .unwrap();

            let loaded = database.load_instrument(&id).await.unwrap().unwrap();
            let all = database.load_instruments().await.unwrap();
            assert_eq!(loaded.tick_scheme(), expected_scheme);
            assert_eq!(all[&id].tick_scheme(), expected_scheme);
            assert_eq!(all[&option_id].tick_scheme(), None);

            if kind == "CRYPTO_PERPETUAL" {
                assert_eq!(
                    loaded.next_price_from_decimal(OrderSide::Buy, Decimal::from(2600), 1),
                    Some(Price::from(expected_bid)),
                );
            }
        }

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[case::binary_option(binary_option().into_any())]
    #[case::cfd(cfd_gold().into_any())]
    #[case::commodity(commodity_gold().into_any())]
    #[case::crypto_future(crypto_future_btcusdt(2, 6, Price::from("0.01"), Quantity::from("0.000001")).into_any())]
    #[case::crypto_futures_spread(crypto_futures_spread_btc_deribit().into_any())]
    #[case::crypto_option(crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1")).into_any())]
    #[case::crypto_option_spread(crypto_option_spread_btc_deribit().into_any())]
    #[case::crypto_perpetual(crypto_perpetual_ethusdt().into_any())]
    #[case::currency_pair(currency_pair_ethusdt().into_any())]
    #[case::perpetual_contract(perpetual_contract_eurusd().into_any())]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_instrument_exact_money_notional_restart(#[case] instrument: InstrumentAny) {
        let mut database = get_test_pg_cache_database().await.unwrap();
        for currency in [
            instrument.base_currency(),
            Some(instrument.quote_currency()),
            Some(instrument.settlement_currency()),
        ]
        .into_iter()
        .flatten()
        {
            database.add_currency(&currency).unwrap();
        }

        let currency = instrument.quote_currency();
        let maximum = Money::from_str_exact(&format!("1.000000001 {currency}")).unwrap();
        let minimum = Money::from_str_exact(&format!("0.000000003 {currency}")).unwrap();
        let mut encoded = serde_json::to_value(instrument).unwrap();
        let fields = encoded
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap();
        fields["max_notional"] = serde_json::to_value(maximum).unwrap();
        fields["min_notional"] = serde_json::to_value(minimum).unwrap();
        let instrument: InstrumentAny = serde_json::from_value(encoded).unwrap();
        let id = instrument.id();
        database.add_instrument(&instrument).unwrap();
        database.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let restored = restarted.load_instrument(&id).await.unwrap().unwrap();
        let all = restarted.load_instruments().await.unwrap();

        assert_eq!(restored.id(), id);
        assert_eq!(restored.max_notional(), Some(maximum));
        assert_eq!(restored.min_notional(), Some(minimum));
        assert_eq!(all[&id].max_notional(), Some(maximum));
        assert_eq!(all[&id].min_notional(), Some(minimum));
        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_currency_pair_info_survives_cache_restore() {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let mut pair = currency_pair_ethusdt();

        let info = Params::new(
            [
                ("raw_symbol".to_owned(), serde_json::Value::from("ETHUSDT")),
                ("z".to_owned(), serde_json::Value::from(1e16)),
                ("a".to_owned(), serde_json::Value::from(2)),
            ]
            .into(),
        );
        pair.info = Some(info.clone());
        let instrument = pair.into_any();
        database
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        database.add_currency(&instrument.quote_currency()).unwrap();
        database.add_instrument(&instrument).unwrap();
        database.close().unwrap();

        let restored_database = get_test_pg_cache_database().await.unwrap();
        let mut cache = Cache::new(None, Some(Box::new(restored_database)));
        cache.cache_instruments().await.unwrap();
        let restored = cache.instrument(&instrument.id()).unwrap();
        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            serde_json::to_value(&instrument).unwrap()
        );
        assert_eq!(restored.info(), Some(&info));
        assert_eq!(restored.info().unwrap().get_u64("z"), None);
        assert_eq!(restored.info().unwrap().get_u64("a"), Some(2));
        assert_eq!(
            serde_json::to_string(&restored.info()).unwrap(),
            serde_json::to_string(&Some(info)).unwrap()
        );
        let mut cleanup_database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&cleanup_database).await;
        cleanup_database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_truncate() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        // Add items in currency and instrument table
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();
        wait_until_async(
            || async {
                pg_cache.load_currencies().await.unwrap().len() == 2
                    && pg_cache.load_instruments().await.unwrap().len() == 1
            },
            Duration::from_secs(5),
        )
        .await;

        reset_test_database(&pg_cache).await;

        // Check if all the tables are empty
        let currencies = pg_cache.load_currencies().await.unwrap();
        assert_eq!(currencies.len(), 0);
        let instruments = pg_cache.load_instruments().await.unwrap();
        assert_eq!(instruments.len(), 0);

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_order_and_load_indexes() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let client_order_id_1 = ClientOrderId::new("O-19700101-000000-001-001-1");
        let client_order_id_2 = ClientOrderId::new("O-19700101-000000-001-001-2");
        let instrument = currency_pair_ethusdt();

        let market_order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(client_order_id_1)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .exec_algorithm_params(indexmap! { Ustr::from("speed") => Ustr::from("fast") })
            .tags(vec![Ustr::from("tag-1"), Ustr::from("tag-2")])
            .build();
        let limit_order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id_2)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .price(Price::from("100.0"))
            .quantity(Quantity::from("1.0"))
            .build();

        // Add foreign key dependencies: instrument and currencies
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::CurrencyPair(instrument))
            .unwrap();

        // Set client id
        let client_id = ClientId::new("TEST");

        // Add orders
        pg_cache.add_order(&market_order, Some(client_id)).unwrap();
        pg_cache.add_order(&limit_order, Some(client_id)).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_order(&market_order.client_order_id())
                    .await
                    .unwrap()
                    .is_some()
                    && pg_cache
                        .load_order(&limit_order.client_order_id())
                        .await
                        .unwrap()
                        .is_some()
            },
            Duration::from_secs(5),
        )
        .await;
        let market_order_result = pg_cache
            .load_order(&market_order.client_order_id())
            .await
            .unwrap();
        let limit_order_result = pg_cache
            .load_order(&limit_order.client_order_id())
            .await
            .unwrap();
        let client_order_ids = pg_cache.load_index_order_client().unwrap();
        assert_entirely_equal(market_order_result.unwrap(), market_order);
        assert_entirely_equal(limit_order_result.unwrap(), limit_order);

        // Check event client order ids
        assert_eq!(client_order_ids.len(), 2);
        assert_eq!(
            client_order_ids
                .keys()
                .copied()
                .collect::<HashSet<ClientOrderId>>(),
            vec![client_order_id_1, client_order_id_2]
                .into_iter()
                .collect::<HashSet<ClientOrderId>>()
        );
        assert_eq!(
            client_order_ids
                .values()
                .copied()
                .collect::<HashSet<ClientId>>(),
            vec![client_id].into_iter().collect::<HashSet<ClientId>>()
        );

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_index_order_clients_batch_survives_restart() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        let instrument = currency_pair_ethusdt();
        let client_a = ClientId::new("CLIENT-A");
        let client_b = ClientId::new("CLIENT-B");
        let order_1 = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-PG-ORIGIN-001"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();
        let order_2 = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-PG-ORIGIN-002"))
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .build();
        let claims = [
            (order_1.client_order_id(), client_a),
            (order_2.client_order_id(), client_b),
        ];

        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        pg_cache.add_order(&order_1, None).unwrap();
        pg_cache.add_order(&order_2, None).unwrap();

        wait_until_async(
            || async {
                pg_cache
                    .load_order(&order_1.client_order_id())
                    .await
                    .unwrap()
                    .is_some()
                    && pg_cache
                        .load_order(&order_2.client_order_id())
                        .await
                        .unwrap()
                        .is_some()
            },
            Duration::from_secs(5),
        )
        .await;

        let missing_order_id = ClientOrderId::new("O-PG-ORIGIN-MISSING");
        let error = DatabaseQueries::index_order_clients(
            &pg_cache.pool,
            &TraderId::default(),
            &[
                (order_1.client_order_id(), client_a),
                (missing_order_id, client_b),
            ],
        )
        .await
        .unwrap_err();
        let index_after_rollback = pg_cache.load_index_order_client().unwrap();

        assert!(error.to_string().contains("No persisted order events"));
        assert!(!index_after_rollback.contains_key(&order_1.client_order_id()));
        assert!(!index_after_rollback.contains_key(&missing_order_id));

        pg_cache.index_order_clients(&claims).unwrap();
        wait_until_async(
            || async {
                let index = pg_cache.load_index_order_client().unwrap();
                index.get(&order_1.client_order_id()) == Some(&client_a)
                    && index.get(&order_2.client_order_id()) == Some(&client_b)
            },
            Duration::from_secs(5),
        )
        .await;

        let restarted_adapter = get_test_pg_cache_database().await.unwrap();
        let mut cache = Cache::new(None, Some(Box::new(restarted_adapter)));
        cache.cache_orders().await.unwrap();
        cache.build_index();

        assert!(cache.order(&order_1.client_order_id()).is_some());
        assert!(cache.order(&order_2.client_order_id()).is_some());
        assert_eq!(cache.client_id(&order_1.client_order_id()), Some(&client_a));
        assert_eq!(cache.client_id(&order_2.client_order_id()), Some(&client_b));

        cache.dispose();
        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_index_order_clients_conflict_rolls_back_batch() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        let instrument = currency_pair_ethusdt();
        let existing_client = ClientId::new("CLIENT-EXISTING");
        let conflicting_client = ClientId::new("CLIENT-CONFLICTING");
        let unclaimed_order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-PG-ORIGIN-ROLLBACK-001"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();
        let claimed_order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-PG-ORIGIN-ROLLBACK-002"))
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .build();

        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache
            .add_instrument(&InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        pg_cache.add_order(&unclaimed_order, None).unwrap();
        pg_cache
            .add_order(&claimed_order, Some(existing_client))
            .unwrap();

        wait_until_async(
            || async {
                let index = pg_cache.load_index_order_client().unwrap();
                pg_cache
                    .load_order(&unclaimed_order.client_order_id())
                    .await
                    .unwrap()
                    .is_some()
                    && index.get(&claimed_order.client_order_id()) == Some(&existing_client)
            },
            Duration::from_secs(5),
        )
        .await;

        let error = DatabaseQueries::index_order_clients(
            &pg_cache.pool,
            &TraderId::default(),
            &[
                (unclaimed_order.client_order_id(), conflicting_client),
                (claimed_order.client_order_id(), conflicting_client),
            ],
        )
        .await
        .unwrap_err();
        let index_after_rollback = pg_cache.load_index_order_client().unwrap();

        assert!(
            error
                .to_string()
                .contains("already claimed by execution client")
        );
        assert!(!index_after_rollback.contains_key(&unclaimed_order.client_order_id()));
        assert_eq!(
            index_after_rollback.get(&claimed_order.client_order_id()),
            Some(&existing_client)
        );

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_index_order_position_round_trip() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let client_order_id = ClientOrderId::new("O-19700101-000000-001-001-1");
        let position_id_1 = PositionId::new("P-19700101-000000-001-001-1");
        let position_id_2 = PositionId::new("P-19700101-000000-001-001-2");

        pg_cache
            .index_order_position(client_order_id, position_id_1)
            .unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_index_order_position()
                    .unwrap()
                    .get(&client_order_id)
                    == Some(&position_id_1)
            },
            Duration::from_secs(5),
        )
        .await;

        // Re-indexing the same order updates the mapping
        pg_cache
            .index_order_position(client_order_id, position_id_2)
            .unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_index_order_position()
                    .unwrap()
                    .get(&client_order_id)
                    == Some(&position_id_2)
            },
            Duration::from_secs(5),
        )
        .await;

        let index = pg_cache.load_index_order_position().unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.get(&client_order_id), Some(&position_id_2));

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_and_update_position_round_trip() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let open_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-POSITION-001"))
            .build();
        let increase_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-POSITION-002"))
            .build();
        let close_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.0"))
            .client_order_id(ClientOrderId::new("O-PG-POSITION-003"))
            .build();
        let position_id = PositionId::new("P-PG-POSITION-ROUND-TRIP");

        let OrderEventAny::Filled(open_fill) = TestOrderEventStubs::filled(
            &open_order,
            &instrument,
            Some(TradeId::new("E-PG-POSITION-001")),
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
        let mut position = Position::new(&instrument, open_fill);
        pg_cache.add_position(&position).unwrap();

        let OrderEventAny::Filled(increase_fill) = TestOrderEventStubs::filled(
            &increase_order,
            &instrument,
            Some(TradeId::new("E-PG-POSITION-002")),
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
        position.apply(&increase_fill);
        pg_cache.update_position(&position).unwrap();

        let OrderEventAny::Filled(close_fill) = TestOrderEventStubs::filled(
            &close_order,
            &instrument,
            Some(TradeId::new("E-PG-POSITION-003")),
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
        pg_cache.update_position(&position).unwrap();

        wait_until_async(
            || async {
                pg_cache
                    .load_position(&position.id)
                    .await
                    .unwrap()
                    .is_some_and(|loaded| loaded.events == position.events)
                    && pg_cache.load_positions().await.unwrap().len() == 1
                    && DatabaseQueries::load_position_events(
                        &pg_cache.pool,
                        &position.id,
                        &TraderId::default(),
                    )
                    .await
                    .unwrap()
                    .len()
                        == 3
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = pg_cache.load_position(&position.id).await.unwrap().unwrap();
        let events = DatabaseQueries::load_position_events(
            &pg_cache.pool,
            &position.id,
            &TraderId::default(),
        )
        .await
        .unwrap();

        assert_entirely_equal(loaded, position.clone());
        assert_eq!(events, position.events.clone());

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_position_replaces_event_log_for_reused_position_id() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let open_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-NETTING-001"))
            .build();
        let close_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-NETTING-002"))
            .build();
        let reopen_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-NETTING-003"))
            .build();
        let position_id = PositionId::new("P-PG-NETTING-REUSED");

        let OrderEventAny::Filled(open_fill) = TestOrderEventStubs::filled(
            &open_order,
            &instrument,
            Some(TradeId::new("E-PG-NETTING-001")),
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
        pg_cache.add_position(&closed_position).unwrap();

        let OrderEventAny::Filled(close_fill) = TestOrderEventStubs::filled(
            &close_order,
            &instrument,
            Some(TradeId::new("E-PG-NETTING-002")),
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
        pg_cache.update_position(&closed_position).unwrap();

        let OrderEventAny::Filled(reopen_fill) = TestOrderEventStubs::filled(
            &reopen_order,
            &instrument,
            Some(TradeId::new("E-PG-NETTING-003")),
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
        pg_cache.add_position(&reopened_position).unwrap();

        wait_until_async(
            || async {
                let events = DatabaseQueries::load_position_events(
                    &pg_cache.pool,
                    &reopened_position.id,
                    &TraderId::default(),
                )
                .await
                .unwrap();
                events.len() == 1 && events[0].event_id == reopen_fill.event_id
            },
            Duration::from_secs(5),
        )
        .await;

        let events = DatabaseQueries::load_position_events(
            &pg_cache.pool,
            &reopened_position.id,
            &TraderId::default(),
        )
        .await
        .unwrap();

        assert_eq!(events, reopened_position.events.clone());

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_load_position_duplicate_fill_returns_error() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        wait_until_async(
            || async {
                pg_cache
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
            .client_order_id(ClientOrderId::new("O-PG-DUPLICATE-FILL"))
            .build();
        let position_id = PositionId::new("P-PG-DUPLICATE-FILL");
        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("E-PG-DUPLICATE-FILL")),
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

        DatabaseQueries::add_position_event(&pg_cache.pool, &fill)
            .await
            .unwrap();
        DatabaseQueries::add_position_event(&pg_cache.pool, &fill)
            .await
            .unwrap();

        let events: Vec<OrderFilled> = DatabaseQueries::load_position_events(
            &pg_cache.pool,
            &position_id,
            &TraderId::default(),
        )
        .await
        .unwrap();
        let result = pg_cache.load_position(&position_id).await;

        assert_eq!(events.len(), 2);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("E-PG-DUPLICATE-FILL")
        );

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_position_event_without_position_id_returns_error() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-MISSING-POSITION-ID"))
            .build();
        let OrderEventAny::Filled(mut fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("E-PG-MISSING-POSITION-ID")),
            Some(PositionId::new("P-PG-MISSING-POSITION-ID")),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        fill.position_id = None;

        let result = DatabaseQueries::add_position_event(&pg_cache.pool, &fill).await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no position_id"));

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_postgres_startup_rejects_duplicate_position_fill() {
        let trader_id = TraderId::default();
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&pg_cache).await;

        let build_node = || {
            LiveNode::builder(trader_id, Environment::Live)
                .unwrap()
                .with_delay_post_stop_secs(0)
                .with_exec_engine_config(LiveExecutionEngineConfig {
                    reconciliation: false,
                    ..Default::default()
                })
                .with_cache_database_factory(Box::new(PostgresCacheConfig::default()))
                .build()
                .unwrap()
        };

        let mut empty = build_node();
        empty.start().await.unwrap();
        assert_eq!(empty.state(), NodeState::Running);
        empty.stop().await.unwrap();
        empty.dispose();
        drop(empty);

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        add_test_instrument(&pg_cache, &instrument).await;

        let good_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-GOOD-POSITION"))
            .build();
        let corrupt_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(ClientOrderId::new("O-PG-CORRUPT-POSITION"))
            .build();
        let good_position_id = PositionId::new("P-PG-GOOD-POSITION");
        let corrupt_position_id = PositionId::new("P-PG-CORRUPT-POSITION");

        let OrderEventAny::Filled(good_fill) = TestOrderEventStubs::filled(
            &good_order,
            &instrument,
            Some(TradeId::new("E-PG-GOOD-POSITION")),
            Some(good_position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };
        let good_position = Position::new(&instrument, good_fill.clone());

        let OrderEventAny::Filled(corrupt_fill) = TestOrderEventStubs::filled(
            &corrupt_order,
            &instrument,
            Some(TradeId::new("E-PG-CORRUPT-POSITION")),
            Some(corrupt_position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ) else {
            unreachable!();
        };

        DatabaseQueries::add_position_event(&pg_cache.pool, &good_fill)
            .await
            .unwrap();
        DatabaseQueries::add_position_event(&pg_cache.pool, &corrupt_fill)
            .await
            .unwrap();
        DatabaseQueries::add_position_event(&pg_cache.pool, &corrupt_fill)
            .await
            .unwrap();

        let instruments = pg_cache.load_instruments().await.unwrap();
        let healthy = pg_cache.load_position(&good_position_id).await.unwrap();
        let bulk = pg_cache.load_all().await;
        let mut node = build_node();
        let startup = node.start().await;
        let node_state = node.state();
        node.dispose();

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();

        assert_entirely_equal(&instruments[&instrument.id()], &instrument);
        assert_entirely_equal(healthy.as_ref().unwrap(), &good_position);
        let startup_error = startup.unwrap_err();
        assert_eq!(startup_error.to_string(), "Failed to load persistent cache");
        assert_eq!(node_state, NodeState::Idle);

        for error in [bulk.unwrap_err(), startup_error] {
            assert_eq!(
                error.root_cause().to_string(),
                format!(
                    "Duplicate fill event for position {corrupt_position_id}: E-PG-CORRUPT-POSITION"
                ),
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_order_for_open_order() {
        let pg_cache = get_test_pg_cache_database().await.unwrap();

        let client_order_id_1 = ClientOrderId::new("O-19700101-000000-001-002-1");
        let instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());
        let account = account_id();

        // Add foreign key dependencies: instrument and currencies
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let mut market_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .client_order_id(client_order_id_1)
            .build();

        pg_cache.add_order(&market_order, None).unwrap();

        let submitted = TestOrderEventStubs::submitted(&market_order, account);
        market_order.apply(submitted).unwrap();

        pg_cache.update_order(market_order.last_event()).unwrap();

        let accepted =
            TestOrderEventStubs::accepted(&market_order, account, VenueOrderId::new("001"));
        market_order.apply(accepted).unwrap();

        pg_cache.update_order(market_order.last_event()).unwrap();

        let filled = TestOrderEventStubs::filled(
            &market_order,
            &instrument,
            Some(TradeId::new("T-19700101-000000-001-001-1")),
            None,
            Some(Price::from("100.0")),
            Some(Quantity::from("1.0")),
            None,
            None,
            None,
            Some(AccountId::new("SIM-001")),
        );
        market_order.apply(filled).unwrap();

        pg_cache.update_order(market_order.last_event()).unwrap();
        wait_until_async(
            || async {
                let result = pg_cache
                    .load_order(&market_order.client_order_id())
                    .await
                    .unwrap();
                result.is_some() && result.unwrap().status() == OrderStatus::Filled
            },
            Duration::from_secs(5),
        )
        .await;

        let market_order_result = pg_cache
            .load_order(&market_order.client_order_id())
            .await
            .unwrap();
        assert_entirely_equal(market_order_result.as_ref().unwrap(), &market_order);

        let pool = pg_cache.pool.clone();
        let mut cache = Cache::new(None, Some(Box::new(pg_cache)));
        cache.reload().await.unwrap();
        sqlx::query("UPDATE order_event SET order_side = 'INVALID' WHERE kind = 'OrderFilled'")
            .execute(&pool)
            .await
            .unwrap();
        let error = cache.reload().await.unwrap_err();
        assert!(error.to_string().contains("order_side"));
        assert_entirely_equal(&*cache.order(&client_order_id_1).unwrap(), &market_order);

        DatabaseQueries::truncate(&pool).await.unwrap();
        cache.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_and_update_account() {
        let trader_id = TraderId::from(format!("ACCOUNT-UPDATE-{}", UUID4::new()));
        let mut pg_cache = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();

        let mut account = AccountAny::Cash(CashAccount::new(
            cash_account_state_million_usd("1000000 USD", "0 USD", "1000000 USD"),
            false,
            false,
        ));
        let last_event = account.last_event().unwrap();
        if let Some(base_currency) = &last_event.base_currency {
            pg_cache.add_currency(base_currency).unwrap();
        }
        pg_cache.add_account(&account).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_account(&account.id())
                    .await
                    .unwrap()
                    .and_then(|loaded| loaded.last_event())
                    .is_some_and(|event| event.event_id == last_event.event_id)
            },
            Duration::from_secs(5),
        )
        .await;
        let account_result = pg_cache.load_account(&account.id()).await.unwrap();
        assert_entirely_equal(account_result.unwrap(), account.clone());

        // Update account
        let new_account_state_event =
            cash_account_state_million_usd("1000000 USD", "100000 USD", "900000 USD");
        let update_event_id = new_account_state_event.event_id;
        account.apply(new_account_state_event).unwrap();
        pg_cache.update_account(&account).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_account(&account.id())
                    .await
                    .unwrap()
                    .and_then(|loaded| loaded.last_event())
                    .is_some_and(|event| event.event_id == update_event_id)
            },
            Duration::from_secs(5),
        )
        .await;
        let account_result = pg_cache.load_account(&account.id()).await.unwrap();
        pg_cache.flush().unwrap();
        pg_cache.close().unwrap();
        assert_entirely_equal(account_result.unwrap(), account);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_account_info_round_trip() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&pg_cache).await;

        let initial_info = Params::new(indexmap! {
            "venue".to_string() => serde_json::json!("BINANCE"),
            "wallet".to_string() => serde_json::json!({
                "total": "123.456789012345678901",
                "components": ["1.000000000000000001", null, true],
            }),
            "large_number".to_string() => serde_json::Value::from(1e16),
        });
        let initial_event = cash_account_state_million_usd("1000000 USD", "0 USD", "1000000 USD")
            .with_info(Some(initial_info.clone()));
        let mut account = AccountAny::Cash(CashAccount::new(initial_event, false, false));
        pg_cache.add_currency(&Currency::USD()).unwrap();
        pg_cache.add_account(&account).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_account(&account.id())
                    .await
                    .unwrap()
                    .is_some()
            },
            Duration::from_secs(5),
        )
        .await;

        let updated_info = Params::new(indexmap! {
            "available".to_string() => serde_json::json!("0.000000000000000001"),
            "status".to_string() => serde_json::json!("NORMAL"),
        });
        let updated_event =
            cash_account_state_million_usd("1000000 USD", "100000 USD", "900000 USD")
                .with_info(Some(updated_info.clone()));
        account.apply(updated_event).unwrap();
        pg_cache.update_account(&account).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_account(&account.id())
                    .await
                    .unwrap()
                    .is_some_and(|loaded| loaded.events().len() == 2)
            },
            Duration::from_secs(5),
        )
        .await;

        pg_cache.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let restored = restarted
            .load_account(&account.id())
            .await
            .unwrap()
            .unwrap();

        assert_entirely_equal(&restored, &account);
        let restored_events = restored.events();
        let restored_info = restored_events[0].info.as_ref().unwrap();
        assert_eq!(restored_info.get_u64("large_number"), None);

        let empty_info = Params::default();
        let mut replacement = account.events()[1].clone();
        for replacement_info in [Some(empty_info), None] {
            replacement.info = replacement_info.clone();
            DatabaseQueries::add_account(
                &restarted.pool,
                true,
                replacement.clone(),
                &TraderId::default(),
            )
            .await
            .unwrap();
            let updated_events = DatabaseQueries::load_account_events(
                &restarted.pool,
                &account.id(),
                &TraderId::default(),
            )
            .await
            .unwrap();
            assert_eq!(updated_events.len(), 2);
            assert_eq!(updated_events[1].info, replacement_info);
        }

        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_account_info_migration_preserves_legacy_rows() {
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.clone().into()).await.unwrap();
        let schema_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/sql").to_string();
        init_postgres(
            &pg,
            options.database.clone(),
            options.password.clone(),
            Some(schema_dir.clone()),
        )
        .await
        .unwrap();
        let mut database = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&database).await;
        let event = cash_account_state_million_usd("1000000 USD", "0 USD", "1000000 USD");
        DatabaseQueries::add_currency(&database.pool, Currency::USD())
            .await
            .unwrap();
        DatabaseQueries::add_account(&database.pool, false, event.clone(), &TraderId::default())
            .await
            .unwrap();
        database.close().unwrap();
        sqlx::query("ALTER TABLE account_event DROP COLUMN info")
            .execute(&pg)
            .await
            .unwrap();

        let connection_result = get_test_pg_cache_database().await;

        for _ in 0..2 {
            init_postgres(
                &pg,
                options.database.clone(),
                options.password.clone(),
                Some(schema_dir.clone()),
            )
            .await
            .unwrap();
        }

        let error = connection_result.unwrap_err().to_string();
        assert!(
            error.contains("missing cache columns account_event.info"),
            "{error}"
        );

        let mut restored_database = get_test_pg_cache_database().await.unwrap();
        let restored = DatabaseQueries::load_account_events(
            &restored_database.pool,
            &event.account_id,
            &TraderId::default(),
        )
        .await
        .unwrap();
        assert_eq!(restored.len(), 1);
        assert_entirely_equal(&restored[0], &event);
        reset_test_database(&restored_database).await;
        restored_database.close().unwrap();
        pg.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_exact_usd_account_restart() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        let total = Money::from_str_exact("1.0001 USD").unwrap();
        let locked = Money::from_str_exact("0.000001 USD").unwrap();
        let free = Money::from_str_exact("1.000099 USD").unwrap();
        let mut event = cash_account_state_million_usd("1 USD", "0 USD", "1 USD");
        event.balances = vec![AccountBalance::new(total, locked, free)];
        let account = AccountAny::Cash(CashAccount::new(event, false, false));
        pg_cache.add_currency(&Currency::USD()).unwrap();
        pg_cache.add_account(&account).unwrap();
        pg_cache.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let restored = restarted
            .load_account(&account.id())
            .await
            .unwrap()
            .unwrap();
        let balance = restored.last_event().unwrap().balances[0];

        assert_eq!(balance.total, total);
        assert_eq!(balance.locked, locked);
        assert_eq!(balance.free, free);
        assert_entirely_equal(restored, account);
        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_exact_usd_order_and_position_snapshot_restart() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-EXACT-USD"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .build();
        pg_cache.add_order(&order, None).unwrap();
        let account_id = AccountId::new("SIM-001");
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        order.apply(submitted).unwrap();
        pg_cache.update_order(order.last_event()).unwrap();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new("V-EXACT-USD"));
        order.apply(accepted).unwrap();
        pg_cache.update_order(order.last_event()).unwrap();
        let commission = Money::from_str_exact("0.000001 USD").unwrap();
        let position_id = PositionId::new("P-EXACT-USD");

        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("T-EXACT-USD")),
            Some(position_id),
            Some(Price::from("0.60000")),
            Some(Quantity::from("1")),
            None,
            Some(commission),
            Some(UnixNanos::from(123)),
            Some(account_id),
        ) else {
            unreachable!();
        };

        order.apply(OrderEventAny::Filled(fill.clone())).unwrap();
        pg_cache.update_order(order.last_event()).unwrap();
        let order_snapshot = OrderSnapshot::from(order.clone());
        pg_cache.add_order_snapshot(&order_snapshot).unwrap();
        let position = Position::new(&instrument, fill);
        let unrealized = Money::from_str_exact("0.000007 USD").unwrap();
        let mut position_snapshot = PositionSnapshot::from(&position, Some(unrealized));
        position_snapshot.realized_pnl = Some(Money::from_str_exact("0.000003 USD").unwrap());
        position_snapshot.avg_px_open =
            Decimal::from_str("0.6666666666666666666666666667").unwrap();
        position_snapshot.avg_px_close =
            Some(Decimal::from_str("0.9999999999999999999999999999").unwrap());
        pg_cache.add_position_snapshot(&position_snapshot).unwrap();
        pg_cache.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let restored_order = restarted
            .load_order(&order.client_order_id())
            .await
            .unwrap()
            .unwrap();
        let restored_order_snapshot = restarted
            .load_order_snapshot(&order.client_order_id())
            .unwrap()
            .unwrap();
        let restored_position_snapshot = restarted
            .load_position_snapshot(&position_id)
            .unwrap()
            .unwrap();

        assert_eq!(restored_order_snapshot.commissions, vec![commission]);
        assert_eq!(restored_position_snapshot.commissions, vec![commission]);
        assert_eq!(restored_position_snapshot.unrealized_pnl, Some(unrealized));
        assert_eq!(
            restored_position_snapshot.realized_pnl,
            position_snapshot.realized_pnl
        );
        assert_entirely_equal(restored_order, order);
        assert_entirely_equal(restored_order_snapshot, order_snapshot);
        assert_entirely_equal(restored_position_snapshot, position_snapshot);
        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_and_update_wallet_account() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        // Distinct account ID and flush: these tests share one database
        reset_test_database(&pg_cache).await;

        let mut init_state = wallet_account_state();
        init_state.account_id = AccountId::from("WALLET-001");
        let token = Currency::new(
            "ENG729P",
            6,
            0,
            "Postgres wallet token",
            CurrencyType::Crypto,
        );
        let total = Money::from_mantissa_exponent(123_456_789, -6, token);
        init_state.balances[1] = AccountBalance::new(total, Money::zero(token), total);
        assert!(Currency::try_from_str("ENG729P").is_none());
        let mut account = AccountAny::try_from_state(init_state).unwrap();
        pg_cache.add_account(&account).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_account(&account.id())
                    .await
                    .unwrap()
                    .is_some()
            },
            Duration::from_secs(5),
        )
        .await;
        let account_result = pg_cache.load_account(&account.id()).await.unwrap();
        let loaded = account_result.unwrap();
        assert!(matches!(loaded, AccountAny::Wallet(_)));
        assert_entirely_equal(loaded, account.clone());

        // Update account
        let mut changed_state = wallet_account_state_changed();
        changed_state.account_id = AccountId::from("WALLET-001");
        account.apply(changed_state).unwrap();
        pg_cache.update_account(&account).unwrap();
        wait_until_async(
            || async {
                let result = pg_cache.load_account(&account.id()).await.unwrap();
                result.is_some() && result.unwrap().events().len() >= 2
            },
            Duration::from_secs(5),
        )
        .await;
        let account_result = pg_cache.load_account(&account.id()).await.unwrap();
        let loaded = account_result.unwrap();
        assert!(matches!(loaded, AccountAny::Wallet(_)));
        assert_entirely_equal(loaded, account);
        assert!(Currency::try_from_str("ENG729P").is_none());

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_load_wallet_account_rejects_malformed_balance() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        reset_test_database(&pg_cache).await;

        let mut event = wallet_account_state();
        event.account_id = AccountId::from("WALLET-MALFORMED-001");
        DatabaseQueries::add_account(&pg_cache.pool, false, event, &TraderId::default())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE account_event SET balances = '[{\"currency\":\"USD\"}]'::jsonb \
             WHERE account_id = 'WALLET-MALFORMED-001'",
        )
        .execute(&pg_cache.pool)
        .await
        .unwrap();

        let error = DatabaseQueries::load_account_events(
            &pg_cache.pool,
            &AccountId::from("WALLET-MALFORMED-001"),
            &TraderId::default(),
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains("missing field `total`"),
            "was: {error}"
        );
        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_account_without_existing_event_returns_error() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        let event = cash_account_state_million_usd("1000000 USD", "100000 USD", "900000 USD");

        let result =
            DatabaseQueries::add_account(&pg_cache.pool, true, event, &TraderId::default()).await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Account event does not exist")
        );

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_quote() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        // Add target instrument and currencies
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        // Add quote
        let quote = quote_ethusdt_binance();
        pg_cache.add_quote(&quote).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_instrument(&instrument.id())
                    .await
                    .unwrap()
                    .is_some()
                    && !pg_cache.load_quotes(&instrument.id()).unwrap().is_empty()
            },
            Duration::from_secs(5),
        )
        .await;
        let quotes = pg_cache.load_quotes(&instrument.id()).unwrap();
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0], quote);

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_trade() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        // Add target instrument and currencies
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        // Add trade
        let trade = stub_trade_ethusdt_buy();
        pg_cache.add_trade(&trade).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_instrument(&instrument.id())
                    .await
                    .unwrap()
                    .is_some()
                    && !pg_cache.load_trades(&instrument.id()).unwrap().is_empty()
            },
            Duration::from_secs(5),
        )
        .await;
        let trades = pg_cache.load_trades(&instrument.id()).unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0], trade);

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_bar() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        // Add target instrument and currencies
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let bars = ["LAST", "MARK", "INDEX"].map(|source| Bar {
            bar_type: BarType::from(
                format!("{}-1-MINUTE-{source}-EXTERNAL", instrument.id()).as_str(),
            ),
            ..stub_bar()
        });

        for bar in &bars {
            pg_cache.add_bar(bar).unwrap();
        }

        wait_until_async(
            || async {
                pg_cache
                    .load_instrument(&instrument.id())
                    .await
                    .unwrap()
                    .is_some()
                    && pg_cache.load_bars(&instrument.id()).unwrap().len() == bars.len()
            },
            Duration::from_secs(5),
        )
        .await;

        let mut loaded = pg_cache.load_bars(&instrument.id()).unwrap();
        loaded.sort_by_key(|bar| bar.bar_type);
        assert_eq!(loaded, bars);

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_signal() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        // Add signal
        let name = Ustr::from("SignalExample");
        let value = "0.0".to_string();
        let signal = Signal::new(name, value, UnixNanos::from(1), UnixNanos::from(2));
        pg_cache.add_signal(&signal).unwrap();

        wait_until_async(
            || async { pg_cache.load_signals(name.as_str()).unwrap().len() == 1 },
            Duration::from_secs(5),
        )
        .await;

        let signals = pg_cache.load_signals(name.as_str()).unwrap();
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0], signal);

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_custom_data() {
        ensure_custom_data_registered::<RustTestCustomData>();

        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let instrument_id = InstrumentId::from("RUST.TEST");
        let metadata = indexmap! {
            "a".to_string() => serde_json::Value::String("1".to_string()),
            "b".to_string() => serde_json::Value::String("2".to_string()),
        };
        let params = Params::new(metadata);

        let data_type = DataType::new(
            "RustTestCustomData",
            Some(params),
            Some("RUST.TEST".to_string()),
        );
        let inner = RustTestCustomData {
            instrument_id,
            value: 42.0,
            flag: true,
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        };
        let data = CustomData::new(std::sync::Arc::new(inner), data_type.clone());

        pg_cache.add_custom_data(&data).unwrap();

        wait_until_async(
            || async { pg_cache.load_custom_data(&data_type).unwrap().len() == 1 },
            Duration::from_secs(5),
        )
        .await;

        let datas = pg_cache.load_custom_data(&data_type).unwrap();
        assert_eq!(datas.len(), 1);
        assert_eq!(datas[0].data_type.type_name(), "RustTestCustomData");
        assert_eq!(datas[0].data_type.identifier(), Some("RUST.TEST"));
        // Full CustomData wrapper roundtrip: loaded value must equal original
        assert_eq!(
            datas[0], data,
            "CustomData roundtrip through Postgres must preserve equality"
        );

        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_snapshot_order_state() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let client_order_id = ClientOrderId::new("O-19700101-000000-001-002-1");
        let instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());

        // Add foreign key dependencies: instrument and currencies
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(client_order_id)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .tags(vec![Ustr::from("tag-1"), Ustr::from("tag-2")])
            .build();
        let expected = OrderSnapshot::from(order.clone());

        pg_cache.snapshot_order_state(&order).unwrap();

        wait_until_async(
            || async {
                pg_cache
                    .load_order_snapshot(&client_order_id)
                    .unwrap()
                    .is_some()
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = pg_cache
            .load_order_snapshot(&client_order_id)
            .unwrap()
            .unwrap();

        assert_entirely_equal(loaded, expected);
        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_order_snapshot_keeps_exact_avg_px_and_slippage() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let client_order_id = ClientOrderId::new("O-19700101-000000-001-002-2");
        let instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());

        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(client_order_id)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();

        // Full 28-place scale, which the previous `double precision` column could not hold
        let mut snapshot: OrderSnapshot = order.into();
        snapshot.avg_px = Some(Decimal::from_str("1.6666666666666666666666666667").unwrap());
        snapshot.slippage = Some(Decimal::from_str("0.0000000000000000000000000001").unwrap());

        pg_cache.add_order_snapshot(&snapshot).unwrap();

        wait_until_async(
            || async {
                pg_cache
                    .load_order_snapshot(&client_order_id)
                    .unwrap()
                    .is_some()
            },
            Duration::from_secs(5),
        )
        .await;

        let loaded = pg_cache
            .load_order_snapshot(&client_order_id)
            .unwrap()
            .unwrap();

        assert_eq!(loaded.avg_px, snapshot.avg_px);
        assert_eq!(loaded.slippage, snapshot.slippage);
        reset_test_database(&pg_cache).await;
        pg_cache.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_init_postgres_skips_existing_objects_on_re_run() {
        // `types.sql` has no `CREATE TYPE IF NOT EXISTS`, so a re-run against an initialized
        // database always raises "already exists" on the first statement. The loader must skip it
        // and carry on; it previously mapped that branch to `Err(())` and unwrapped, aborting init.
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.clone().into()).await.unwrap();
        let schema_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/sql").to_string();

        let result = init_postgres(&pg, options.database, options.password, Some(schema_dir)).await;

        assert!(
            result.is_ok(),
            "re-running init must succeed, was {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_instrument_info_migration_preserves_legacy_rows() {
        let mut database = get_test_pg_cache_database().await.unwrap();
        let instrument = currency_pair_ethusdt().into_any();
        database
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        database.add_currency(&instrument.quote_currency()).unwrap();
        database.add_instrument(&instrument).unwrap();
        database.close().unwrap();
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.clone().into()).await.unwrap();
        sqlx::query("ALTER TABLE instrument DROP COLUMN info")
            .execute(&pg)
            .await
            .unwrap();

        let connection_result = get_test_pg_cache_database().await;
        let schema_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/sql").to_string();

        for _ in 0..2 {
            init_postgres(
                &pg,
                options.database.clone(),
                options.password.clone(),
                Some(schema_dir.clone()),
            )
            .await
            .unwrap();
        }
        let error = connection_result.unwrap_err().to_string();
        assert!(
            error.contains("missing cache columns instrument.info"),
            "{error}"
        );
        let mut restored_database = get_test_pg_cache_database().await.unwrap();
        let restored = restored_database
            .load_instrument(&instrument.id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(instrument).unwrap()
        );
        assert_eq!(restored.info(), None);
        reset_test_database(&restored_database).await;
        restored_database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_postgres_application_role_owns_schema_objects() {
        let options = get_postgres_connect_options(None, None, None, None, None);
        let expected_owner = options.database.clone();
        let pg = connect_test_pg(options.clone().into()).await.unwrap();
        let schema_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/sql").to_string();

        init_postgres(&pg, options.database, options.password, Some(schema_dir))
            .await
            .unwrap();

        let owners: Vec<(String, String)> = sqlx::query_as(
            "SELECT 'database', pg_get_userbyid(datdba)
             FROM pg_database
             WHERE datname = current_database()
             UNION ALL
             SELECT 'domain', pg_get_userbyid(t.typowner)
             FROM pg_type t
             JOIN pg_namespace n ON n.oid = t.typnamespace
             WHERE n.nspname = 'public' AND t.typname = 'i256'
             UNION ALL
             SELECT 'function', pg_get_userbyid(p.proowner)
             FROM pg_proc p
             JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = 'public' AND p.proname = 'get_all_tables'
             UNION ALL
             SELECT 'schema', pg_get_userbyid(nspowner)
             FROM pg_namespace
             WHERE nspname = 'public'
             UNION ALL
             SELECT 'table', pg_get_userbyid(c.relowner)
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'public' AND c.relname = 'order'
             UNION ALL
             SELECT 'type', pg_get_userbyid(t.typowner)
             FROM pg_type t
             JOIN pg_namespace n ON n.oid = t.typnamespace
             WHERE n.nspname = 'public' AND t.typname = 'account_type'
             ORDER BY 1",
        )
        .fetch_all(&pg)
        .await
        .unwrap();

        assert_eq!(
            owners,
            vec![
                (String::from("database"), expected_owner.clone()),
                (String::from("domain"), expected_owner.clone()),
                (String::from("function"), expected_owner.clone()),
                (String::from("schema"), expected_owner.clone()),
                (String::from("table"), expected_owner.clone()),
                (String::from("type"), expected_owner),
            ]
        );
    }

    // Extracts the guarded order-column migration from the real schema file, so the test runs the
    // shipped SQL rather than a copy of it.
    fn order_numeric_migration_sql() -> String {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/sql/tables.sql");
        let schema = std::fs::read_to_string(path).unwrap();
        let marker = schema
            .find("ALTER COLUMN avg_px TYPE NUMERIC")
            .expect("no order-column migration in tables.sql");
        let start = schema[..marker]
            .rfind("DO $$")
            .expect("missing order-column migration guard");
        let end = schema[start..]
            .find("END $$;")
            .expect("unterminated DO block in tables.sql")
            + start
            + "END $$;".len();
        let block = schema[start..end].to_string();
        assert!(
            block.contains("avg_px TYPE NUMERIC") && block.contains("slippage TYPE NUMERIC"),
            "incomplete order-column migration in tables.sql"
        );
        block
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_order_column_migration_converts_legacy_floats_without_rounding() {
        // A direct `double precision::numeric` cast rounds to 15 significant digits, so these
        // would land as 1.23456789012346 and 1.66666666666667. The shipped migration casts through
        // `text` instead, which takes float8's shortest round-trip output.
        const LEGACY_AVG_PX: &str = "1.2345678901234567";
        const LEGACY_SLIPPAGE: &str = "1.6666666666666667";

        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.into()).await.unwrap();

        // The whole exercise runs inside a transaction that is always rolled back: PostgreSQL DDL
        // is transactional, so neither the column downgrade nor the probe row can outlive the
        // test, even on panic.
        let mut tx = pg.begin().await.unwrap();

        sqlx::query(
            r#"ALTER TABLE "order"
               ALTER COLUMN avg_px TYPE DOUBLE PRECISION USING avg_px::float8,
               ALTER COLUMN slippage TYPE DOUBLE PRECISION USING slippage::float8"#,
        )
        .execute(&mut *tx)
        .await
        .unwrap();

        sqlx::query(r#"INSERT INTO "trader" (id) VALUES ('TRADER-LEGACY') ON CONFLICT DO NOTHING"#)
            .execute(&mut *tx)
            .await
            .unwrap();

        sqlx::query(
            r#"INSERT INTO "order" (id, trader_id, strategy_id, client_order_id, order_type,
               order_side, quantity, time_in_force, status, avg_px, slippage, init_id, ts_init,
               ts_last)
               VALUES ('O-LEGACY-FLOAT', 'TRADER-LEGACY', 'S-1', 'O-LEGACY-FLOAT', 'MARKET', 'BUY',
               '1', 'GTC', 'FILLED', $1, $2, 'i', '0', '0')"#,
        )
        .bind(LEGACY_AVG_PX.parse::<f64>().unwrap())
        .bind(LEGACY_SLIPPAGE.parse::<f64>().unwrap())
        .execute(&mut *tx)
        .await
        .unwrap();

        sqlx::query(AssertSqlSafe(order_numeric_migration_sql()))
            .execute(&mut *tx)
            .await
            .unwrap();

        let (avg_px, slippage): (Decimal, Decimal) =
            sqlx::query_as(r#"SELECT avg_px, slippage FROM "order" WHERE id = 'O-LEGACY-FLOAT'"#)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        let types: Vec<String> = sqlx::query_scalar(
            "SELECT data_type FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = 'order'
               AND column_name IN ('avg_px', 'slippage')
             ORDER BY column_name",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();

        tx.rollback().await.unwrap();

        assert_eq!(types, vec!["numeric".to_string(), "numeric".to_string()]);
        assert_eq!(avg_px, Decimal::from_str(LEGACY_AVG_PX).unwrap());
        assert_eq!(slippage, Decimal::from_str(LEGACY_SLIPPAGE).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_snapshot_position_state_replays_later_fill_after_restart() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());
        let position_id = PositionId::new("P-PG-ROUTINE-SNAPSHOT");
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let opening_order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-PG-ROUTINE-SNAPSHOT-1"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();
        let OrderEventAny::Filled(opening_fill) = TestOrderEventStubs::filled(
            &opening_order,
            &instrument,
            Some(TradeId::new("T-PG-ROUTINE-SNAPSHOT-1")),
            Some(position_id),
            Some(Price::from("100.0")),
            Some(Quantity::from("1.0")),
            None,
            None,
            None,
            Some(AccountId::new("SIM-001")),
        ) else {
            unreachable!();
        };
        let mut position = Position::new(&instrument, opening_fill);

        pg_cache.add_position(&position).unwrap();
        pg_cache
            .snapshot_position_state(&position, UnixNanos::from(1_000_000_000), None)
            .unwrap();

        let next_order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-PG-ROUTINE-SNAPSHOT-2"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.5"))
            .build();
        let OrderEventAny::Filled(next_fill) = TestOrderEventStubs::filled(
            &next_order,
            &instrument,
            Some(TradeId::new("T-PG-ROUTINE-SNAPSHOT-2")),
            Some(position_id),
            Some(Price::from("101.0")),
            Some(Quantity::from("0.5")),
            None,
            None,
            None,
            Some(AccountId::new("SIM-001")),
        ) else {
            unreachable!();
        };
        position.apply(&next_fill);
        pg_cache.update_position(&position).unwrap();
        pg_cache.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let snapshot = restarted
            .load_position_snapshot(&position_id)
            .unwrap()
            .expect("routine position snapshot should survive restart");
        let loaded = restarted
            .load_position(&position_id)
            .await
            .unwrap()
            .expect("position should replay fills newer than its routine snapshot");

        assert_eq!(snapshot.quantity, Quantity::from("1.0"));
        assert!(snapshot.replay_state.is_none());
        assert_eq!(loaded.quantity, Quantity::from("1.5"));
        assert_eq!(loaded.events.len(), 2);
        assert_entirely_equal(&loaded, &position);

        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_snapshot_position_state_survives_restart_with_fill_void() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();

        let client_order_id = ClientOrderId::new("O-PG-POSITION-SNAPSHOT");
        let instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());

        // Add foreign key dependencies: instrument and currencies
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(client_order_id)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build();

        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("T-PG-POSITION-SNAPSHOT")),
            Some(PositionId::new("P-PG-POSITION-SNAPSHOT")),
            Some(Price::from("100.0")),
            Some(Quantity::from("1.0")),
            None,
            None,
            None,
            Some(AccountId::new("SIM-001")),
        ) else {
            unreachable!();
        };
        let mut position = Position::new(&instrument, fill.clone());
        let voided_qty = Quantity::from("0.4");
        let fill_void = OrderFillVoidedSpec::builder()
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
            .position_id(position.id)
            .build();
        position
            .apply_fill_void(fill_void, voided_qty, None)
            .unwrap();

        let ts_snapshot = UnixNanos::from(2_000_000_000);
        let unrealized_pnl = Money::from("12.34 USDT");
        pg_cache.add_position(&position).unwrap();
        pg_cache
            .snapshot_position_state(&position, ts_snapshot, Some(unrealized_pnl))
            .unwrap();
        pg_cache.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let snapshot = restarted
            .load_position_snapshot(&position.id)
            .unwrap()
            .expect("position snapshot should survive restart");
        let loaded = restarted
            .load_position(&position.id)
            .await
            .unwrap()
            .expect("position should load from the persisted snapshot");

        assert_eq!(snapshot.position_id, position.id);
        assert_eq!(snapshot.ts_init, ts_snapshot);
        assert_eq!(snapshot.unrealized_pnl, Some(unrealized_pnl));
        assert!(snapshot.replay_state.is_some());
        assert_eq!(loaded.quantity, Quantity::from("0.6"));
        assert_eq!(loaded.fill_voids.len(), 1);
        assert_entirely_equal(&loaded, &position);

        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_position_survives_restart_with_settlement() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        let instrument = InstrumentAny::BinaryOption(binary_option());
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_instrument(&instrument).unwrap();

        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::new("O-PG-SETTLED"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.00"))
            .build();

        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("T-PG-SETTLED")),
            Some(PositionId::new("P-PG-SETTLED")),
            Some(Price::from("0.400")),
            Some(Quantity::from("10.00")),
            None,
            None,
            None,
            Some(AccountId::new("POLYMARKET-001")),
        ) else {
            unreachable!();
        };

        let mut position = Position::new(&instrument, fill);
        pg_cache.add_position(&position).unwrap();
        position
            .apply_instrument_close(InstrumentClose::new(
                instrument.id(),
                Price::from("1.000"),
                InstrumentCloseType::ContractExpired,
                UnixNanos::from(300),
                UnixNanos::from(301),
            ))
            .unwrap();
        pg_cache.update_position(&position).unwrap();
        pg_cache.close().unwrap();

        let mut restarted = get_test_pg_cache_database().await.unwrap();
        let loaded = restarted
            .load_position(&position.id)
            .await
            .unwrap()
            .expect("position should load from the settled snapshot");

        assert!(loaded.is_settled());
        assert!(loaded.is_closed());
        assert_entirely_equal(&loaded, &position);

        reset_test_database(&restarted).await;
        restarted.close().unwrap();
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_virtual_hedging_flip_survives_cache_restart(
        #[values("none", "source", "destination")] reopen: &str,
        #[values(false, true)] void_fill: bool,
    ) {
        let trader_id = TraderId::from(format!("flip-{}", UUID4::new()));
        let database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut cache = Cache::default();
        cache.set_database(Box::new(database));
        let (order_id, source_id, destination_id) =
            crate::position_flip::populate_flip_cache(&mut cache, trader_id, reopen, void_fill);
        let expected_order =
            serde_json::to_value(cache.order(&order_id).unwrap().cloned()).unwrap();
        let expected_source =
            serde_json::to_value(cache.position(&source_id).unwrap().cloned()).unwrap();
        let expected_destination =
            serde_json::to_value(cache.position(&destination_id).unwrap().cloned()).unwrap();
        cache.dispose();

        let database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        cache.set_database(Box::new(database));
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
        assert_eq!(
            serde_json::to_value(cache.order(&order_id).unwrap().cloned()).unwrap(),
            expected_order
        );
        assert_eq!(cache.oms_type(&source_id), Some(OmsType::Hedging));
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
        cache.flush_db().unwrap();
        cache.dispose();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_order_lists_survive_cache_restart() {
        let trader_id = TraderId::from(format!("lists-{}", UUID4::new()));
        let adapter = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut restarted = Box::pin(check_order_lists_restored_with_unused_ids(
            Box::new(adapter),
            &PostgresCacheConfig::default(),
            CacheConfig::default(),
            trader_id,
        ))
        .await;
        restarted.flush().unwrap();
        restarted.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_archived_position_cycles_survive_restarts() {
        let trader_id = TraderId::from(format!("archive-{}", UUID4::new()));
        let adapter = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut restarted = Box::pin(check_archived_cycles_survive_restarts(
            Box::new(adapter),
            &PostgresCacheConfig::default(),
            CacheConfig::default(),
            trader_id,
        ))
        .await;
        restarted.close().unwrap();

        // A cache flush keeps position archives, so clear every table instead
        let database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&database).await;
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_netting_position_reopen_survives_cache_restart(
        #[values(ReplayMode::Fresh, ReplayMode::Carry, ReplayMode::Corrected)] mode: ReplayMode,
    ) {
        let trader_id = TraderId::from(format!("reopen-{}", UUID4::new()));
        let adapter = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut restarted = check_netting_position_reopen(
            Box::new(adapter),
            &PostgresCacheConfig::default(),
            CacheConfig::default(),
            trader_id,
            mode,
        )
        .await;
        restarted.flush().unwrap();
        restarted.close().unwrap();
    }

    async fn get_test_pg_cache_database_for_trader(
        trader_id: TraderId,
    ) -> anyhow::Result<PostgresCacheDatabase> {
        tokio::time::timeout(POSTGRES_SETUP_TIMEOUT, get_pg_cache_database(trader_id))
            .await
            .map_err(|e| anyhow::anyhow!("PostgreSQL cache initialization timed out: {e}"))?
            .map_err(|e| {
                anyhow::anyhow!("A running PostgreSQL service is required for this test: {e}")
            })
    }

    async fn add_test_instrument(pg_cache: &dyn CacheDatabaseAdapter, instrument: &InstrumentAny) {
        pg_cache
            .add_currency(&instrument.base_currency().unwrap())
            .unwrap();
        pg_cache.add_currency(&instrument.quote_currency()).unwrap();
        pg_cache.add_currency(&Currency::USD()).unwrap();
        pg_cache.add_instrument(instrument).unwrap();
        wait_until_async(
            || async {
                pg_cache
                    .load_instrument(&instrument.id())
                    .await
                    .unwrap()
                    .is_some()
            },
            Duration::from_secs(5),
        )
        .await;
    }

    const SHARED_CLIENT_ORDER_ID: &str = "O-PG-SHARED-001";
    const SHARED_STRATEGY_ID: &str = "S-001";

    // The NETTING position ID `{instrument_id}-{strategy_id}` has no trader component, so every
    // trader running the same strategy on the same instrument produces it
    fn shared_netting_position_id(instrument: &InstrumentAny) -> PositionId {
        PositionId::new(format!("{}-{SHARED_STRATEGY_ID}", instrument.id()))
    }

    fn shared_order(instrument: &InstrumentAny, trader_id: TraderId, quantity: &str) -> OrderAny {
        OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .strategy_id(StrategyId::new(SHARED_STRATEGY_ID))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(quantity))
            .client_order_id(ClientOrderId::new(SHARED_CLIENT_ORDER_ID))
            .build()
    }

    #[rstest]
    #[case::market(OrderType::StopMarket, OrderType::Market, false)]
    #[case::limit(OrderType::StopLimit, OrderType::Limit, false)]
    #[case::legacy_market(OrderType::StopMarket, OrderType::Market, true)]
    #[case::legacy_limit(OrderType::StopLimit, OrderType::Limit, true)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_released_emulated_order_survives_postgres_restart(
        #[case] original_type: OrderType,
        #[case] released_type: OrderType,
        #[case] legacy: bool,
    ) {
        let trader_id = TraderId::from("TRADER-001");
        let other_trader_id = TraderId::from("TRADER-002");
        let client_order_id = ClientOrderId::new(SHARED_CLIENT_ORDER_ID);
        let client_id = ClientId::new("CLIENT-A");
        let other_client_id = ClientId::new("CLIENT-B");
        let position_id = PositionId::new("POSITION-A");
        let other_position_id = PositionId::new("POSITION-B");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&database).await;
        add_test_instrument(&database, &instrument).await;

        let unrelated = OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::new("O-PG-UNRELATED"))
            .quantity(Quantity::from("3.0"))
            .build();
        let foreign = shared_order(&instrument, other_trader_id, "2.0");
        DatabaseQueries::add_order(&database.pool, unrelated.init_event().clone(), None)
            .await
            .unwrap();
        DatabaseQueries::add_order(
            &database.pool,
            foreign.init_event().clone(),
            Some(other_client_id),
        )
        .await
        .unwrap();
        DatabaseQueries::index_order_position(
            &database.pool,
            &other_trader_id,
            client_order_id,
            other_position_id,
        )
        .await
        .unwrap();

        let backing = if legacy {
            None
        } else {
            let writer = get_test_pg_cache_database_for_trader(trader_id)
                .await
                .unwrap();
            Some(Box::new(writer) as Box<dyn CacheDatabaseAdapter>)
        };

        let released = release_pg_test_order(
            backing,
            &instrument,
            trader_id,
            client_order_id,
            client_id,
            position_id,
            original_type,
        );

        if legacy {
            for (index, event) in released.events().into_iter().enumerate() {
                let event_client_id = (index == 0).then_some(client_id);
                DatabaseQueries::add_order_event(
                    &database.pool,
                    event.clone().into_boxed(),
                    event_client_id,
                )
                .await
                .unwrap();
            }

            DatabaseQueries::index_order_position(
                &database.pool,
                &trader_id,
                client_order_id,
                position_id,
            )
            .await
            .unwrap();
        }

        database.close().unwrap();

        let reader = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let restored = DatabaseQueries::load_order(&reader.pool, &client_order_id, &trader_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.order_type(), released_type);
        assert_eq!(restored.status(), OrderStatus::Released);
        assert_eq!(restored.events(), released.events());

        let other_orders = DatabaseQueries::load_orders(&reader.pool, &other_trader_id)
            .await
            .unwrap();
        assert_entirely_equal(other_orders.as_slice(), std::slice::from_ref(&foreign));
        let other_clients =
            DatabaseQueries::load_distinct_order_event_client_ids(&reader.pool, &other_trader_id)
                .await
                .unwrap();
        assert_eq!(
            other_clients,
            AHashMap::from([(client_order_id, other_client_id)])
        );
        let other_positions =
            DatabaseQueries::load_index_order_position(&reader.pool, &other_trader_id)
                .await
                .unwrap();
        assert_eq!(
            other_positions,
            AHashMap::from([(client_order_id, other_position_id)])
        );
        let recovery_pool = reader.pool.clone();
        let mut restarted = Cache::new(None, Some(Box::new(reader)));
        restarted.cache_all().await.unwrap();
        restarted.build_index();
        assert_entirely_equal(&restarted.order_owned(&client_order_id).unwrap(), &released);
        assert_entirely_equal(
            &restarted.order_owned(&unrelated.client_order_id()).unwrap(),
            &unrelated,
        );
        assert_eq!(restarted.client_id(&client_order_id), Some(&client_id));
        assert_eq!(restarted.position_id(&client_order_id), Some(&position_id));

        DatabaseQueries::truncate(&recovery_pool).await.unwrap();
        restarted.dispose();
    }

    fn release_pg_test_order(
        backing: Option<Box<dyn CacheDatabaseAdapter>>,
        instrument: &InstrumentAny,
        trader_id: TraderId,
        client_order_id: ClientOrderId,
        client_id: ClientId,
        position_id: PositionId,
        original_type: OrderType,
    ) -> OrderAny {
        let cache = Rc::new(RefCell::new(Cache::new(None, backing)));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let emulator_clock = Rc::clone(&clock);
        let mut emulator = OrderEmulator::new(emulator_clock, Rc::clone(&cache));

        let mut builder = OrderTestBuilder::new(original_type);
        builder
            .trader_id(trader_id)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .quantity(Quantity::from("1.0"))
            .emulation_trigger(TriggerType::BidAsk)
            .trigger_price(Price::from("5100.00"))
            .ts_init(1.into());

        if original_type == OrderType::StopLimit {
            builder.price(Price::from("5105.00"));
        }

        let order = builder.build();
        let command = SubmitOrder::from_order(
            &order,
            trader_id,
            Some(client_id),
            Some(position_id),
            UUID4::new(),
            1.into(),
        );
        cache
            .borrow_mut()
            .add_order(order, Some(position_id), Some(client_id), false)
            .unwrap();

        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("5099.00"),
            Price::from("5101.00"),
            Quantity::from("10.0"),
            Quantity::from("10.0"),
            3.into(),
            3.into(),
        );

        if original_type == OrderType::StopMarket {
            cache.borrow_mut().add_quote(quote).unwrap();
            clock.borrow_mut().advance_time(3.into(), true);
            emulator.handle_submit_order(&command);
        } else {
            clock.borrow_mut().advance_time(2.into(), true);
            emulator.handle_submit_order(&command);
            assert_eq!(
                cache.borrow().order(&client_order_id).unwrap().status(),
                OrderStatus::Emulated
            );
            clock.borrow_mut().advance_time(3.into(), true);
            emulator.on_quote_tick(quote);
        }

        let released = cache.borrow().order_owned(&client_order_id).unwrap();
        assert_eq!(released.status(), OrderStatus::Released);
        cache.borrow_mut().dispose();
        released
    }

    #[rstest]
    #[case::pending(None)]
    #[case::rolled_back(Some(false))]
    #[case::canceled(Some(true))]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_postgres_order_replacement_commits_with_first_update(
        #[case] commit: Option<bool>,
    ) {
        let trader_id = TraderId::from("TRADER-001");
        let strategy_id = StrategyId::new(SHARED_STRATEGY_ID);
        let client_order_id = ClientOrderId::new(SHARED_CLIENT_ORDER_ID);
        let original_client_id = ClientId::new("CLIENT-ORIGINAL");
        let replacement_client_id = ClientId::new("CLIENT-REPLACEMENT");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let mut writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&writer).await;
        add_test_instrument(&writer, &instrument).await;

        let (original, mut replacement) = pending_replacement_orders(&instrument, trader_id);
        writer
            .add_order(&original, Some(original_client_id))
            .unwrap();
        writer.update_order(original.last_event()).unwrap();
        writer
            .add_order(&replacement, Some(replacement_client_id))
            .unwrap();

        if let Some(commit) = commit {
            let instrument_id = if commit {
                instrument.id()
            } else {
                InstrumentId::from("MISSING.SIM")
            };

            let canceled = OrderCanceled::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                UUID4::new(),
                2.into(),
                2.into(),
                false,
                None,
                None,
                None,
                None,
            );

            let canceled = OrderEventAny::Canceled(canceled);
            writer.update_order(&canceled).unwrap();
            if commit {
                replacement.apply(canceled).unwrap();
            } else {
                writer
                    .add_order(&replacement, Some(replacement_client_id))
                    .unwrap();
                let submitted = TestOrderEventStubs::submitted(&replacement, account_id());
                writer.update_order(&submitted).unwrap();
            }
        }

        writer.close().unwrap();

        let mut reader = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let restored = DatabaseQueries::load_order(&reader.pool, &client_order_id, &trader_id)
            .await
            .unwrap()
            .unwrap();
        let clients = reader.load_index_order_client().unwrap();

        let (expected, expected_client_id) = if commit == Some(true) {
            (replacement, replacement_client_id)
        } else {
            (original, original_client_id)
        };

        assert_entirely_equal(restored, expected);
        assert_eq!(
            clients,
            AHashMap::from([(client_order_id, expected_client_id)])
        );
        DatabaseQueries::index_order_clients(
            &reader.pool,
            &trader_id,
            &[(client_order_id, expected_client_id)],
        )
        .await
        .unwrap();

        reset_test_database(&reader).await;
        reader.close().unwrap();
    }

    #[rstest]
    #[case::reload(true, OrderType::StopMarket)]
    #[case::requeue(false, OrderType::Market)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_postgres_pending_order_replacement_route(
        #[case] reload: bool,
        #[case] order_type: OrderType,
    ) {
        let trader_id = TraderId::from("TRADER-001");
        let client_order_id = ClientOrderId::new(SHARED_CLIENT_ORDER_ID);
        let original_client_id = ClientId::new("CLIENT-ORIGINAL");
        let replacement_client_id = ClientId::new("CLIENT-REPLACEMENT");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&writer).await;
        add_test_instrument(&writer, &instrument).await;

        let (original, replacement) = pending_replacement_orders(&instrument, trader_id);
        writer
            .add_order(&original, Some(original_client_id))
            .unwrap();
        writer.update_order(original.last_event()).unwrap();
        wait_until_async(
            || async {
                DatabaseQueries::load_order(&writer.pool, &client_order_id, &trader_id)
                    .await
                    .unwrap()
                    .is_some_and(|order| order.status() == OrderStatus::Emulated)
            },
            Duration::from_secs(5),
        )
        .await;

        DatabaseQueries::index_order_clients(
            &writer.pool,
            &trader_id,
            &[(client_order_id, original_client_id)],
        )
        .await
        .unwrap();

        let mut cache = Cache::new(None, Some(Box::new(writer)));
        cache.cache_all().await.unwrap();
        cache.build_index();
        cache
            .add_order(replacement.clone(), None, Some(replacement_client_id), true)
            .unwrap();

        let expected_client_id = if reload {
            cache.reload().await.unwrap();
            cache.build_index();
            original_client_id
        } else {
            cache.add_order(replacement, None, None, true).unwrap();
            replacement_client_id
        };

        let active = cache.order_owned(&client_order_id).unwrap();
        let canceled = TestOrderEventStubs::canceled(&active, account_id(), None);
        let expected = cache.update_order(&canceled).unwrap();
        assert_eq!(expected.order_type(), order_type);
        assert_eq!(cache.client_id(&client_order_id), Some(&expected_client_id));
        cache.dispose();

        let mut reader = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let restored = DatabaseQueries::load_order(&reader.pool, &client_order_id, &trader_id)
            .await
            .unwrap()
            .unwrap();
        let clients = reader.load_index_order_client().unwrap();
        assert_entirely_equal(restored, expected);
        assert_eq!(
            clients,
            AHashMap::from([(client_order_id, expected_client_id)])
        );
        DatabaseQueries::index_order_clients(
            &reader.pool,
            &trader_id,
            &[(client_order_id, expected_client_id)],
        )
        .await
        .unwrap();
        reset_test_database(&reader).await;
        reader.close().unwrap();
    }

    fn pending_replacement_orders(
        instrument: &InstrumentAny,
        trader_id: TraderId,
    ) -> (OrderAny, OrderAny) {
        let strategy_id = StrategyId::new(SHARED_STRATEGY_ID);
        let client_order_id = ClientOrderId::new(SHARED_CLIENT_ORDER_ID);
        let mut original = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .quantity(Quantity::from("2.0"))
            .trigger_price(Price::from("5100.00"))
            .emulation_trigger(TriggerType::BidAsk)
            .build();

        let emulated = OrderEmulated::new(
            trader_id,
            strategy_id,
            instrument.id(),
            client_order_id,
            UUID4::new(),
            1.into(),
            1.into(),
            None,
        );

        original.apply(OrderEventAny::Emulated(emulated)).unwrap();

        let OrderAny::Market(mut replacement) = shared_order(instrument, trader_id, "2.0") else {
            unreachable!();
        };

        replacement.prepend_events(original.events().into_iter().cloned());
        (original, OrderAny::Market(replacement))
    }

    fn shared_position(instrument: &InstrumentAny, order: &OrderAny, quantity: &str) -> Position {
        position_with_id(
            instrument,
            order,
            quantity,
            shared_netting_position_id(instrument),
        )
    }

    fn position_with_id(
        instrument: &InstrumentAny,
        order: &OrderAny,
        quantity: &str,
        position_id: PositionId,
    ) -> Position {
        let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
            order,
            instrument,
            Some(TradeId::new("E-PG-SHARED-001")),
            Some(position_id),
            Some(Price::from("100.0")),
            Some(Quantity::from(quantity)),
            None,
            None,
            None,
            Some(AccountId::new("SIM-001")),
        ) else {
            unreachable!();
        };
        Position::new(instrument, fill)
    }

    // A cash account under the shared account ID, with a trader-specific balance
    fn shared_account(balance: &str) -> AccountAny {
        AccountAny::Cash(CashAccount::new(
            cash_account_state_million_usd(balance, "0 USD", balance),
            false,
            false,
        ))
    }

    // Persists an order, a NETTING position, the order-position index, a client claim, both
    // snapshots and an account under the shared IDs, as a trader's node would
    fn write_shared_state(
        pg_cache: &dyn CacheDatabaseAdapter,
        instrument: &InstrumentAny,
        trader_id: TraderId,
        quantity: &str,
        balance: &str,
        client_id: ClientId,
    ) -> (OrderAny, Position, AccountAny) {
        let order = shared_order(instrument, trader_id, quantity);
        let position = shared_position(instrument, &order, quantity);
        let account = shared_account(balance);

        pg_cache.add_order(&order, None).unwrap();
        pg_cache.add_position(&position).unwrap();
        pg_cache
            .index_order_position(order.client_order_id(), position.id)
            .unwrap();
        pg_cache
            .index_order_clients(&[(order.client_order_id(), client_id)])
            .unwrap();
        pg_cache.snapshot_order_state(&order).unwrap();
        pg_cache
            .snapshot_position_state(&position, UnixNanos::from(1_000_000_000), None)
            .unwrap();
        pg_cache.add_account(&account).unwrap();

        (order, position, account)
    }

    async fn count_rows(pool: &PgPool, table: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!(r#"SELECT COUNT(*) FROM "{table}""#)))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn wait_for_shared_rows(pool: &PgPool, expected: i64) {
        wait_until_async(
            || async {
                count_rows(pool, "order").await == expected
                    && count_rows(pool, "position").await == expected
                    && count_rows(pool, "order_position_index").await == expected
                    && count_rows(pool, "account_event").await == expected
            },
            Duration::from_secs(5),
        )
        .await;
    }

    // Asserts that `pg_cache` restores exactly one trader's shared-ID state
    async fn assert_shared_state(
        pg_cache: &PostgresCacheDatabase,
        order: &OrderAny,
        position: &Position,
        account: &AccountAny,
        client_id: ClientId,
    ) {
        let client_order_id = order.client_order_id();

        let orders = pg_cache.load_orders().await.unwrap();
        assert_eq!(orders.len(), 1);
        assert_entirely_equal(&orders[&client_order_id], order);

        let positions = pg_cache.load_positions().await.unwrap();
        assert_eq!(positions.len(), 1);
        assert_entirely_equal(&positions[&position.id], position);
        assert_eq!(
            DatabaseQueries::load_position_events(
                &pg_cache.pool,
                &position.id,
                &pg_cache.trader_id()
            )
            .await
            .unwrap(),
            position.events
        );

        let order_snapshot = pg_cache
            .load_order_snapshot(&client_order_id)
            .unwrap()
            .unwrap();
        assert_eq!(order_snapshot.trader_id, pg_cache.trader_id());
        assert_eq!(order_snapshot.quantity, order.quantity());

        let position_snapshot = pg_cache
            .load_position_snapshot(&position.id)
            .unwrap()
            .unwrap();
        assert_eq!(position_snapshot.trader_id, pg_cache.trader_id());
        assert_eq!(position_snapshot.quantity, position.quantity);

        let index = pg_cache.load_index_order_position().unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.get(&client_order_id), Some(&position.id));

        let clients = pg_cache.load_index_order_client().unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients.get(&client_order_id), Some(&client_id));

        let accounts = pg_cache.load_accounts().await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_entirely_equal(&accounts[&account.id()], account);
    }

    async fn assert_no_trader_state(pg_cache: &PostgresCacheDatabase, position_id: &PositionId) {
        let client_order_id = ClientOrderId::new(SHARED_CLIENT_ORDER_ID);

        assert!(pg_cache.load_orders().await.unwrap().is_empty());
        assert!(pg_cache.load_positions().await.unwrap().is_empty());
        assert!(pg_cache.load_accounts().await.unwrap().is_empty());
        assert!(pg_cache.load_index_order_position().unwrap().is_empty());
        assert!(pg_cache.load_index_order_client().unwrap().is_empty());
        assert!(
            pg_cache
                .load_order_snapshot(&client_order_id)
                .unwrap()
                .is_none()
        );
        assert!(
            pg_cache
                .load_position_snapshot(position_id)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_traders_sharing_ids_restore_their_own_state_after_restart() {
        let trader_a = TraderId::from("TRADER-001");
        let trader_b = TraderId::from("TRADER-002");
        let client_a = ClientId::new("CLIENT-A");
        let client_b = ClientId::new("CLIENT-B");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

        let pg_cache_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&pg_cache_a).await;
        let pg_cache_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        add_test_instrument(&pg_cache_a, &instrument).await;

        let (order_a, position_a, account_a) = write_shared_state(
            &pg_cache_a,
            &instrument,
            trader_a,
            "1.0",
            "1000000 USD",
            client_a,
        );
        let (order_b, position_b, account_b) = write_shared_state(
            &pg_cache_b,
            &instrument,
            trader_b,
            "2.0",
            "500000 USD",
            client_b,
        );
        assert_eq!(order_a.client_order_id(), order_b.client_order_id());
        assert_eq!(position_a.id, position_b.id);
        wait_for_shared_rows(&pg_cache_a.pool, 2).await;

        let mut pg_cache_a = pg_cache_a;
        let mut pg_cache_b = pg_cache_b;
        pg_cache_a.close().unwrap();
        pg_cache_b.close().unwrap();

        let mut restarted_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        let mut restarted_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();

        assert_shared_state(&restarted_a, &order_a, &position_a, &account_a, client_a).await;
        assert_shared_state(&restarted_b, &order_b, &position_b, &account_b, client_b).await;

        reset_test_database(&restarted_a).await;
        restarted_a.close().unwrap();
        restarted_b.close().unwrap();
    }

    #[rstest]
    #[case::all(true)]
    #[case::positions_only(false)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_reload_is_trader_scoped(#[case] load_all: bool) {
        let trader_a = TraderId::from("GENERAL-001");
        let trader_b = TraderId::from("GENERAL-001:OTHER-002");
        let traders = [(trader_a, OmsType::Hedging), (trader_b, OmsType::Netting)];
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let position_id = PositionId::new("P-SHARED-OMS");
        let mut database = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&database).await;
        add_test_instrument(&database, &instrument).await;

        for (trader_id, oms) in traders {
            let database = get_test_pg_cache_database_for_trader(trader_id)
                .await
                .unwrap();
            let mut cache = Cache::new(None, Some(Box::new(database)));
            let order = shared_order(&instrument, trader_id, "1.0");
            let position = position_with_id(&instrument, &order, "1.0", position_id);
            cache.add_position_without_order(&position, oms).unwrap();
            cache.dispose();
        }

        for (trader_id, oms) in traders {
            let database = get_test_pg_cache_database_for_trader(trader_id)
                .await
                .unwrap();
            let mut cache = Cache::new(None, Some(Box::new(database)));
            if load_all {
                cache.cache_all().await.unwrap();
            } else {
                cache.cache_positions().await.unwrap();
            }

            cache.build_index();

            assert_eq!(cache.oms_type(&position_id), Some(oms));
            assert_eq!(cache.position(&position_id).unwrap().trader_id, trader_id);
            cache.dispose();
        }

        if !load_all {
            let reader_a = get_test_pg_cache_database_for_trader(trader_a)
                .await
                .unwrap();
            let reader_b = get_test_pg_cache_database_for_trader(trader_b)
                .await
                .unwrap();
            let mut cache = Cache::new(None, Some(Box::new(reader_a)));
            cache.cache_positions().await.unwrap();
            cache.set_database(Box::new(reader_b));

            sqlx::query("ALTER TABLE general RENAME TO general_oms_reload_test")
                .execute(&database.pool)
                .await
                .unwrap();
            let result = cache.cache_positions().await;
            sqlx::query("ALTER TABLE general_oms_reload_test RENAME TO general")
                .execute(&database.pool)
                .await
                .unwrap();

            let error = result.unwrap_err();
            let error = error.downcast_ref::<sqlx::Error>().unwrap();
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some("42P01")
            );
            assert_eq!(cache.position(&position_id).unwrap().trader_id, trader_a);
            assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));
            cache.dispose();
        }

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[rstest]
    #[case::missing_general("general")]
    #[case::invalid_replay_state("replay_state")]
    #[case::wrong_position_id("id")]
    #[case::wrong_trader_id("trader_id")]
    #[case::invalid_fill_side("order_side")]
    #[case::invalid_fill_quantity("last_qty")]
    #[case::invalid_oms("oms")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_survives_failed_engine_reload(#[case] failure: &str) {
        let trader_id = TraderId::from("GENERAL-001");
        let mut writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&writer).await;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        add_test_instrument(&writer, &instrument).await;
        let order = shared_order(&instrument, trader_id, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        let position_id = position.id;
        let oms = Bytes::from(serde_json::to_vec(&OmsType::Hedging).unwrap());
        writer
            .add_position_with_oms(&position, OmsType::Hedging)
            .unwrap();

        if matches!(failure, "replay_state" | "id" | "trader_id") {
            writer
                .add_position_snapshot(&PositionSnapshot::from_replay_state(&position, None))
                .unwrap();
        }

        writer.close().unwrap();

        let reader = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let pool = reader.pool.clone();
        let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(reader)))));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
        engine.load_cache().await.unwrap();
        assert_eq!(
            cache.borrow().oms_type(&position_id),
            Some(OmsType::Hedging)
        );

        match failure {
            "general" => {
                sqlx::query("ALTER TABLE general RENAME TO general_engine_reload_test")
                    .execute(&pool)
                    .await
                    .unwrap();
                let result = engine.load_cache().await;
                sqlx::query("ALTER TABLE general_engine_reload_test RENAME TO general")
                    .execute(&pool)
                    .await
                    .unwrap();

                let error = result.unwrap_err();
                let error = error.downcast_ref::<sqlx::Error>().unwrap();
                assert_eq!(
                    error.as_database_error().unwrap().code().as_deref(),
                    Some("42P01")
                );
            }
            "replay_state" => {
                sqlx::query(r#"UPDATE "position" SET replay_state = '{}'::jsonb"#)
                    .execute(&pool)
                    .await
                    .unwrap();
                let error = engine.load_cache().await.unwrap_err();
                assert!(format!("{error:#}").contains("Failed to decode position replay state"));
            }
            "id" | "trader_id" => {
                let (replay_trader, replay_position) = if failure == "id" {
                    (trader_id, PositionId::new("P-WRONG"))
                } else {
                    (TraderId::new("WRONG-001"), position_id)
                };

                let value = if failure == "id" {
                    replay_position.as_str()
                } else {
                    replay_trader.as_str()
                };

                sqlx::query(
                    r#"UPDATE "position"
                       SET replay_state = jsonb_set(replay_state, ARRAY[$1], to_jsonb($2::text))"#,
                )
                .bind(failure)
                .bind(value)
                .execute(&pool)
                .await
                .unwrap();
                let error = engine.load_cache().await.unwrap_err();
                assert_eq!(
                    error.root_cause().to_string(),
                    format!(
                        "Position replay state for {trader_id}/{position_id} contains {replay_trader}/{replay_position}"
                    ),
                );
            }
            "order_side" | "last_qty" => {
                let statement = if failure == "order_side" {
                    "UPDATE position_event SET order_side = 'INVALID'"
                } else {
                    "UPDATE position_event SET last_qty = 'INVALID'"
                };

                sqlx::query(statement).execute(&pool).await.unwrap();
                let error = engine.load_cache().await.unwrap_err();
                match error.downcast_ref::<sqlx::Error>() {
                    Some(sqlx::Error::ColumnDecode { index, .. }) => assert_eq!(index, failure),
                    other => panic!("expected a decode error in {failure}, was {other:?}"),
                }
            }
            "oms" => {
                sqlx::query("UPDATE general SET value = $1")
                    .bind(b"INVALID".as_slice())
                    .execute(&pool)
                    .await
                    .unwrap();
                let error = engine.load_cache().await.unwrap_err();
                assert!(error.downcast_ref::<serde_json::Error>().is_some());
                assert!(error.to_string().contains(position_id.as_str()));
            }
            _ => unreachable!("unknown recovery failure {failure}"),
        }

        {
            let cache = cache.borrow();
            assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));
            let cached = cache.position(&position_id).unwrap();
            assert_entirely_equal(&*cached, &position);
            let key = format!("{POSITION_OMS_KEY_PREFIX}{position_id}");
            assert_eq!(cache.get(&key).unwrap(), Some(&oms));
        }

        DatabaseQueries::truncate(&pool).await.unwrap();
        cache.borrow_mut().dispose();
    }

    #[rstest]
    #[case::accounts("account_event")]
    #[case::invalid_account_kind("kind")]
    #[case::currencies("currency")]
    #[case::order_position_index("order_position_index")]
    #[case::order_client_index("client_id")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_engine_reload_preserves_account_on_read_error(#[case] failure: &str) {
        let trader_id = TraderId::from("GENERAL-001");
        let mut writer = get_pg_cache_database(trader_id).await.unwrap();
        reset_test_database(&writer).await;
        let account = shared_account("1000000 USD");
        writer.add_currency(&Currency::USD()).unwrap();
        writer.add_account(&account).unwrap();
        writer.close().unwrap();

        let reader = get_pg_cache_database(trader_id).await.unwrap();
        let pool = reader.pool.clone();
        let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(reader)))));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
        engine.load_cache().await.unwrap();

        let (break_read, restore, expected_error) = match failure {
            "kind" => (
                "UPDATE account_event SET kind = 'INVALID'".to_string(),
                "UPDATE account_event SET kind = 'CASH'".to_string(),
                None,
            ),
            "client_id" => (
                "ALTER TABLE order_event RENAME COLUMN client_id TO client_id_test".to_string(),
                "ALTER TABLE order_event RENAME COLUMN client_id_test TO client_id".to_string(),
                Some("column \"client_id\" does not exist".to_string()),
            ),
            missing => (
                format!("ALTER TABLE {missing} RENAME TO engine_reload_test"),
                format!("ALTER TABLE engine_reload_test RENAME TO {missing}"),
                Some(format!("relation \"{missing}\" does not exist")),
            ),
        };

        sqlx::query(AssertSqlSafe(break_read))
            .execute(&pool)
            .await
            .unwrap();
        let result = engine.load_cache().await;
        sqlx::query(AssertSqlSafe(restore))
            .execute(&pool)
            .await
            .unwrap();

        let error = result.unwrap_err();

        match expected_error {
            Some(expected) => assert!(format!("{error:#}").contains(&expected), "{error:#}"),
            None => assert!(
                error
                    .downcast_ref::<tokio::task::JoinError>()
                    .unwrap()
                    .is_panic()
            ),
        }

        assert_entirely_equal(&*cache.borrow().account(&account.id()).unwrap(), &account);

        DatabaseQueries::truncate(&pool).await.unwrap();
        cache.borrow_mut().dispose();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_survives_an_instrument_decode_error() {
        let trader_id = TraderId::from("GENERAL-001");
        let mut writer = get_pg_cache_database(trader_id).await.unwrap();
        reset_test_database(&writer).await;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        add_test_instrument(&writer, &instrument).await;
        let order = shared_order(&instrument, trader_id, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        let healthy_instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());
        add_test_instrument(&writer, &healthy_instrument).await;
        let healthy_order = shared_order(&healthy_instrument, trader_id, "2.0");
        let healthy_position = shared_position(&healthy_instrument, &healthy_order, "2.0");
        writer
            .add_position_with_oms(&position, OmsType::Hedging)
            .unwrap();
        writer
            .add_position_with_oms(&healthy_position, OmsType::Netting)
            .unwrap();
        writer.close().unwrap();

        let reader = get_pg_cache_database(trader_id).await.unwrap();
        let pool = reader.pool.clone();
        let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(reader)))));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
        engine.load_cache().await.unwrap();
        sqlx::query("UPDATE instrument SET price_increment = 'INVALID' WHERE id = $1")
            .bind(instrument.id().to_string())
            .execute(&pool)
            .await
            .unwrap();

        let full = engine.load_cache().await.unwrap_err();
        drop(engine);
        let mut cache = Rc::into_inner(cache).unwrap().into_inner();
        let positions_only = cache.cache_positions().await.unwrap_err();
        let bulk = DatabaseQueries::load_positions(&pool, &trader_id)
            .await
            .unwrap_err();

        for error in [full, positions_only, bulk] {
            match error.downcast_ref::<sqlx::Error>() {
                Some(sqlx::Error::ColumnDecode { index, .. }) => {
                    assert_eq!(index, "price_increment");
                }
                other => panic!("expected a price increment decode error, was {other:?}"),
            }
        }

        assert_entirely_equal(
            &*cache.position(&healthy_position.id).unwrap(),
            &healthy_position,
        );
        assert_entirely_equal(&*cache.position(&position.id).unwrap(), &position);
        assert_eq!(cache.oms_type(&position.id), Some(OmsType::Hedging));

        DatabaseQueries::truncate(&pool).await.unwrap();
        cache.dispose();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_reload_uses_the_position_snapshot() {
        let trader_id = TraderId::from("GENERAL-001");
        let mut writer = get_pg_cache_database(trader_id).await.unwrap();
        reset_test_database(&writer).await;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        add_test_instrument(&writer, &instrument).await;
        let order = shared_order(&instrument, trader_id, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        let position_id = position.id;
        writer
            .add_position_with_oms(&position, OmsType::Hedging)
            .unwrap();
        writer.close().unwrap();

        let reader = get_pg_cache_database(trader_id).await.unwrap();
        let pool = reader.pool.clone();
        let mut transaction = pool.begin().await.unwrap();
        sqlx::query(r#"LOCK TABLE "position" IN ACCESS EXCLUSIVE MODE"#)
            .execute(&mut *transaction)
            .await
            .unwrap();
        let lock_pid = backend_pid(&mut transaction).await;

        let writer_pool = pool.clone();

        let replace = tokio::spawn(async move {
            let deadline = Duration::from_secs(5);

            let wait_for_lock = wait_until_async(
                || async {
                    sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE relation = 'position'::regclass
                         AND mode = 'AccessShareLock' AND NOT granted
                         AND $1 = ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(lock_pid)
                    .fetch_one(&writer_pool)
                    .await
                    .unwrap()
                },
                deadline,
            );

            tokio::time::timeout(deadline, wait_for_lock)
                .await
                .expect("reload waits for position replay read");

            sqlx::query("UPDATE position_event SET last_qty = '2.0'")
                .execute(&mut *transaction)
                .await
                .unwrap();
            let key = format!(
                "cache-database:trader:{}:{trader_id}:{POSITION_OMS_KEY_PREFIX}{position_id}",
                trader_id.as_str().len()
            );
            sqlx::query("UPDATE general SET value = $1 WHERE id = $2")
                .bind(serde_json::to_vec(&OmsType::Netting).unwrap())
                .bind(key)
                .execute(&mut *transaction)
                .await
                .unwrap();
            transaction.commit().await.unwrap();
        });

        let mut cache = Cache::new(None, Some(Box::new(reader)));
        cache.reload().await.unwrap();
        replace.await.unwrap();

        assert_entirely_equal(&*cache.position(&position_id).unwrap(), &position);
        assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));

        cache.reload().await.unwrap();
        assert_eq!(
            cache.position(&position_id).unwrap().quantity,
            Quantity::from("2.0")
        );
        assert_eq!(cache.oms_type(&position_id), Some(OmsType::Netting));

        DatabaseQueries::truncate(&pool).await.unwrap();
        cache.dispose();
    }

    async fn backend_pid(transaction: &mut Transaction<'_, Postgres>) -> i32 {
        sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut **transaction)
            .await
            .unwrap()
    }

    #[rstest]
    #[case::delete_position(false)]
    #[case::flush_trader(true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_cleanup_is_trader_scoped(#[case] flush: bool) {
        let trader_a = TraderId::from("GENERAL-001");
        let trader_b = TraderId::from("GENERAL-002");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let position_id = PositionId::new("P-SHARED-OMS");
        let oms_key = format!("{POSITION_OMS_KEY_PREFIX}{position_id}");
        let general_key = String::from("general-settings");
        let general_value = Bytes::from_static(b"trader preferences");
        let mut writer_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        let mut writer_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        reset_test_database(&writer_a).await;
        add_test_instrument(&writer_a, &instrument).await;
        writer_a
            .add(general_key.clone(), general_value.clone())
            .unwrap();
        let oms_b = Bytes::from(serde_json::to_vec(&OmsType::Netting).unwrap());

        for (writer, trader_id, oms_type) in [
            (&writer_a, trader_a, OmsType::Hedging),
            (&writer_b, trader_b, OmsType::Netting),
        ] {
            let order = shared_order(&instrument, trader_id, "1.0");
            let position = position_with_id(&instrument, &order, "1.0", position_id);
            writer.add_position_with_oms(&position, oms_type).unwrap();
        }

        if flush {
            writer_a.flush().unwrap();
        } else {
            writer_a.delete_position(&position_id).unwrap();
        }

        writer_a.close().unwrap();
        writer_b.close().unwrap();

        let mut reader_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        let mut reader_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();

        let expected_a = if flush {
            AHashMap::new()
        } else {
            AHashMap::from([(general_key, general_value)])
        };

        assert_eq!(reader_a.load().unwrap(), expected_a);
        assert_eq!(reader_b.load().unwrap(), AHashMap::from([(oms_key, oms_b)]));
        assert!(reader_a.load_positions().await.unwrap().is_empty());
        assert_eq!(
            reader_b.load_positions().await.unwrap()[&position_id].trader_id,
            trader_b
        );

        reader_b.close().unwrap();
        reset_test_database(&reader_a).await;
        reader_a.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_reserved_key_preserves_metadata_through_reload() {
        let trader_id = TraderId::from("GENERAL-001:OWNER-002");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let position_id = PositionId::new("P-RESERVED-OMS");
        let key = format!("{POSITION_OMS_KEY_PREFIX}{position_id}");
        let raw_value = Bytes::from_static(b"application preferences");
        let oms_value = Bytes::from(serde_json::to_vec(&OmsType::Hedging).unwrap());
        let mut database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&database).await;
        add_test_instrument(&database, &instrument).await;
        DatabaseQueries::add(&database.pool, key.clone(), raw_value.to_vec())
            .await
            .unwrap();

        let writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut cache = Cache::new(None, Some(Box::new(writer)));
        let order = shared_order(&instrument, trader_id, "1.0");
        let position = position_with_id(&instrument, &order, "1.0", position_id);
        cache
            .add_position_without_order(&position, OmsType::Hedging)
            .unwrap();

        for reserved_key in [key.as_str(), POSITION_OMS_KEY_PREFIX] {
            let error = cache.add(reserved_key, raw_value.clone()).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Cache key prefix {POSITION_OMS_KEY_PREFIX} is reserved for position OMS metadata"
                )
            );
        }

        cache.build_index();
        assert_eq!(cache.get(&key).unwrap(), Some(&oms_value));
        assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));
        cache.dispose();

        let mut other = get_test_pg_cache_database_for_trader(TraderId::from("GENERAL-003"))
            .await
            .unwrap();
        let scoped_key = format!(
            "cache-database:trader:{}:{trader_id}:{key}",
            trader_id.as_str().len()
        );
        let other_oms = Bytes::from(serde_json::to_vec(&OmsType::Netting).unwrap());
        for reserved_key in [scoped_key, key.clone()] {
            let error = other.add(reserved_key, other_oms.clone()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Postgres cache keys cannot use the cache-database: or position_oms: prefixes"
            );
        }

        other.close().unwrap();

        let reader = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut restarted = Cache::new(None, Some(Box::new(reader)));
        restarted.cache_general().unwrap();
        restarted.cache_all().await.unwrap();
        restarted.build_index();
        assert_eq!(restarted.get(&key).unwrap(), Some(&oms_value));
        assert_eq!(restarted.oms_type(&position_id), Some(OmsType::Hedging));
        assert_eq!(
            DatabaseQueries::load(&database.pool).await.unwrap()[&key],
            raw_value.as_ref()
        );
        restarted.dispose();
        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_legacy_owner_is_unspecified() {
        let trader_a = TraderId::from("GENERAL-001");
        let trader_b = TraderId::from("GENERAL-002");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let position_id = shared_netting_position_id(&instrument);
        let key = format!("{POSITION_OMS_KEY_PREFIX}{position_id}");
        let mut legacy_oms = serde_json::to_vec(&OmsType::Hedging).unwrap();
        legacy_oms.push(b' ');
        let mut database = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&database).await;
        add_test_instrument(&database, &instrument).await;
        DatabaseQueries::add(&database.pool, key.clone(), legacy_oms.clone())
            .await
            .unwrap();
        database.close().unwrap();

        for trader_id in [trader_a, trader_b] {
            let mut database = get_test_pg_cache_database_for_trader(trader_id)
                .await
                .unwrap();
            let order = shared_order(&instrument, trader_id, "1.0");
            database
                .add_position(&shared_position(&instrument, &order, "1.0"))
                .unwrap();
            database.close().unwrap();
        }

        for trader_id in [trader_a, trader_b] {
            let database = get_test_pg_cache_database_for_trader(trader_id)
                .await
                .unwrap();
            let mut cache = Cache::new(None, Some(Box::new(database)));
            cache.cache_all().await.unwrap();
            cache.build_index();
            assert_eq!(cache.oms_type(&position_id), Some(OmsType::Unspecified));
            cache.dispose();
        }

        let mut database = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        database.flush().unwrap();
        assert!(database.load().unwrap().is_empty());
        assert_eq!(
            DatabaseQueries::load(&database.pool).await.unwrap()[&key],
            legacy_oms
        );
        database.close().unwrap();

        let database = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        let mut cache = Cache::new(None, Some(Box::new(database)));
        cache.cache_positions().await.unwrap();
        assert_eq!(cache.oms_type(&position_id), Some(OmsType::Unspecified));

        let order = shared_order(&instrument, trader_a, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        cache
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
        cache.dispose();

        let database = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        let pool = database.pool.clone();
        let mut restarted = Cache::new(None, Some(Box::new(database)));
        restarted.cache_all().await.unwrap();
        assert_eq!(restarted.oms_type(&position_id), Some(OmsType::Netting));
        DatabaseQueries::truncate(&pool).await.unwrap();
        restarted.dispose();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_write_rolls_back_when_position_write_fails() {
        let trader_id = TraderId::from("GENERAL-001");
        let mut writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&writer).await;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let order = shared_order(&instrument, trader_id, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        // The fill's instrument is missing from PostgreSQL, so its foreign key rejects the write
        writer
            .add_position_with_oms(&position, OmsType::Hedging)
            .unwrap();
        writer.close().unwrap();

        let mut reader = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        assert_eq!(count_rows(&reader.pool, "position_event").await, 0);
        assert!(
            DatabaseQueries::load(&reader.pool)
                .await
                .unwrap()
                .is_empty()
        );
        reader.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_write_rolls_back_when_oms_upsert_fails() {
        let trader_id = TraderId::from("GENERAL-001");
        let mut writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&writer).await;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        add_test_instrument(&writer, &instrument).await;
        let order = shared_order(&instrument, trader_id, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        let oms = Bytes::from(serde_json::to_vec(&OmsType::Hedging).unwrap());
        writer
            .add_position_with_oms(&position, OmsType::Hedging)
            .unwrap();
        writer.close().unwrap();

        let mut database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut replacement_writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        sqlx::query(
            r#"ALTER TABLE general ADD CONSTRAINT reject_netting_oms
               CHECK (value <> convert_to('"NETTING"', 'UTF8'))"#,
        )
        .execute(&database.pool)
        .await
        .unwrap();
        let replacement_order = shared_order(&instrument, trader_id, "2.0");
        let replacement = shared_position(&instrument, &replacement_order, "2.0");
        replacement_writer
            .add_position_with_oms(&replacement, OmsType::Netting)
            .unwrap();
        replacement_writer.close().unwrap();
        sqlx::query("ALTER TABLE general DROP CONSTRAINT reject_netting_oms")
            .execute(&database.pool)
            .await
            .unwrap();

        let loaded = database.load_position(&position.id).await.unwrap().unwrap();
        let key = format!("{POSITION_OMS_KEY_PREFIX}{}", position.id);
        assert_entirely_equal(&loaded, &position);
        assert_eq!(database.load().unwrap()[&key], oms);

        reset_test_database(&database).await;
        database.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_rejects_another_traders_position() {
        let trader_id = TraderId::from("GENERAL-001");
        let mut database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&database).await;
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let foreign_trader = TraderId::from("GENERAL-002");
        let order = shared_order(&instrument, foreign_trader, "1.0");
        let position = shared_position(&instrument, &order, "1.0");
        let error = database
            .add_position_with_oms(&position, OmsType::Hedging)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "Cannot persist position {} with OMS metadata for trader {trader_id}",
                position.id
            )
        );
        database.close().unwrap();
    }

    #[expect(
        clippy::disallowed_types,
        reason = "exercises the PostgreSQL load from a Nautilus runtime LocalSet"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_load_propagates_database_failure() {
        let mut database = get_test_pg_cache_database().await.unwrap();
        database.close().unwrap();

        let runtime = get_runtime();
        let error = runtime
            .spawn_blocking(move || {
                tokio::task::LocalSet::new()
                    .block_on(runtime, async { database.load().unwrap_err() })
            })
            .await
            .unwrap();

        assert!(matches!(
            error.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::PoolClosed)
        ));
    }

    #[expect(
        clippy::disallowed_types,
        reason = "verifies that an unsupported runtime context cannot queue a flush"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_position_oms_flush_panic_keeps_trader_data() {
        let trader_id = TraderId::from("GENERAL-001");
        let mut reader = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        reset_test_database(&reader).await;
        let mut database = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let heartbeat = UnixNanos::from(42);
        database.heartbeat(heartbeat).unwrap();

        let runtime = get_runtime();
        let (mut database, result) = runtime
            .spawn_blocking(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    tokio::task::LocalSet::new().block_on(runtime, async { database.flush() })
                }));

                (database, result)
            })
            .await
            .unwrap();

        database.close().unwrap();

        assert!(result.is_err());
        let heartbeat_key = format!(
            "cache-database:trader:{}:{trader_id}:health:heartbeat",
            trader_id.as_str().len()
        );
        assert_eq!(
            DatabaseQueries::load(&reader.pool).await.unwrap(),
            AHashMap::from([(heartbeat_key, serde_json::to_vec(&heartbeat).unwrap())])
        );

        reset_test_database(&reader).await;
        reader.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_replacing_shared_position_id_keeps_other_trader_fills() {
        let trader_a = TraderId::from("TRADER-001");
        let trader_b = TraderId::from("TRADER-002");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

        let mut pg_cache_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&pg_cache_a).await;
        let mut pg_cache_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        add_test_instrument(&pg_cache_a, &instrument).await;

        let (_, position_a, _) = write_shared_state(
            &pg_cache_a,
            &instrument,
            trader_a,
            "1.0",
            "1000000 USD",
            ClientId::new("CLIENT-A"),
        );
        let (_, position_b, _) = write_shared_state(
            &pg_cache_b,
            &instrument,
            trader_b,
            "2.0",
            "500000 USD",
            ClientId::new("CLIENT-B"),
        );
        wait_for_shared_rows(&pg_cache_a.pool, 2).await;

        // A reopened position replaces its trader's event log under the same NETTING ID
        let reopened_order = shared_order(&instrument, trader_b, "3.0");
        let reopened_b = shared_position(&instrument, &reopened_order, "3.0");
        pg_cache_b.add_position(&reopened_b).unwrap();
        wait_until_async(
            || async {
                pg_cache_b
                    .load_position(&position_b.id)
                    .await
                    .unwrap()
                    .is_some_and(|position| position.events == reopened_b.events)
            },
            Duration::from_secs(5),
        )
        .await;

        let events_a =
            DatabaseQueries::load_position_events(&pg_cache_a.pool, &position_a.id, &trader_a)
                .await
                .unwrap();
        assert_eq!(events_a, position_a.events);

        reset_test_database(&pg_cache_a).await;
        pg_cache_a.close().unwrap();
        pg_cache_b.close().unwrap();
    }

    #[rstest]
    #[case::first_trader_flushes(true)]
    #[case::second_trader_flushes(false)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_flush_with_shared_ids_keeps_other_trader_state(#[case] flush_a: bool) {
        let trader_a = TraderId::from("TRADER-001");
        let trader_b = TraderId::from("TRADER-002");
        let client_a = ClientId::new("CLIENT-A");
        let client_b = ClientId::new("CLIENT-B");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

        let mut pg_cache_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&pg_cache_a).await;
        let mut pg_cache_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        add_test_instrument(&pg_cache_a, &instrument).await;

        let (order_a, position_a, account_a) = write_shared_state(
            &pg_cache_a,
            &instrument,
            trader_a,
            "1.0",
            "1000000 USD",
            client_a,
        );
        let (order_b, position_b, account_b) = write_shared_state(
            &pg_cache_b,
            &instrument,
            trader_b,
            "2.0",
            "500000 USD",
            client_b,
        );
        wait_for_shared_rows(&pg_cache_a.pool, 2).await;

        if flush_a {
            pg_cache_a.flush().unwrap();
            assert_no_trader_state(&pg_cache_a, &position_a.id).await;
            assert_shared_state(&pg_cache_b, &order_b, &position_b, &account_b, client_b).await;
        } else {
            pg_cache_b.flush().unwrap();
            assert_no_trader_state(&pg_cache_b, &position_b.id).await;
            assert_shared_state(&pg_cache_a, &order_a, &position_a, &account_a, client_a).await;
        }

        // Shared reference data survives a trader's flush
        assert!(
            pg_cache_a
                .load_instrument(&instrument.id())
                .await
                .unwrap()
                .is_some()
        );

        reset_test_database(&pg_cache_a).await;
        pg_cache_a.close().unwrap();
        pg_cache_b.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_flush_clears_queued_entry_and_keeps_other_trader() {
        let trader_id = TraderId::from(format!("flush-{}", UUID4::new()));
        let other_trader = TraderId::from(format!("flush-{}", UUID4::new()));
        let mut writer = get_test_pg_cache_database_for_trader(trader_id)
            .await
            .unwrap();
        let mut other = get_test_pg_cache_database_for_trader(other_trader)
            .await
            .unwrap();
        let key = "flush-order";
        let pending_value = Bytes::from(trader_id.to_string());
        let other_value = Bytes::from(other_trader.to_string());

        other.add(key.to_string(), other_value.clone()).unwrap();
        wait_until_async(
            || async { other.load().unwrap().get(key) == Some(&other_value) },
            Duration::from_secs(5),
        )
        .await;

        writer.pool.close().await;
        writer.add(key.to_string(), pending_value.clone()).unwrap();
        writer.flush().unwrap();
        writer.close().unwrap();
        let pending_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM general WHERE value = $1")
            .bind(pending_value.as_ref())
            .fetch_one(&other.pool)
            .await
            .unwrap();
        let other_rows = other.load().unwrap();
        other.flush().unwrap();
        other.close().unwrap();

        assert_eq!(pending_rows, 0);
        assert_eq!(other_rows.get(key), Some(&other_value));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_traders_sharing_an_account_id_load_their_own_account_state() {
        let trader_a = TraderId::from("TRADER-001");
        let trader_b = TraderId::from("TRADER-002");
        let pg_cache_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&pg_cache_a).await;
        let pg_cache_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        pg_cache_a.add_currency(&Currency::USD()).unwrap();

        // Each cache writes on its own connection, so B's account needs A's currency committed
        wait_until_async(
            || async { count_rows(&pg_cache_a.pool, "currency").await == 1 },
            Duration::from_secs(5),
        )
        .await;

        let account_a = AccountAny::Cash(CashAccount::new(
            cash_account_state_million_usd("1000000 USD", "0 USD", "1000000 USD"),
            false,
            false,
        ));
        let account_b = AccountAny::Cash(CashAccount::new(
            cash_account_state_million_usd("500000 USD", "0 USD", "500000 USD"),
            false,
            false,
        ));
        assert_eq!(account_a.id(), account_b.id());
        pg_cache_a.add_account(&account_a).unwrap();
        pg_cache_b.add_account(&account_b).unwrap();

        wait_until_async(
            || async { count_rows(&pg_cache_a.pool, "account_event").await == 2 },
            Duration::from_secs(5),
        )
        .await;

        let accounts_a = pg_cache_a.load_accounts().await.unwrap();
        let accounts_b = pg_cache_b.load_accounts().await.unwrap();
        assert_entirely_equal(&accounts_a[&account_a.id()], &account_a);
        assert_entirely_equal(&accounts_b[&account_b.id()], &account_b);

        let mut pg_cache_a = pg_cache_a;
        let mut pg_cache_b = pg_cache_b;
        reset_test_database(&pg_cache_a).await;
        pg_cache_a.close().unwrap();
        pg_cache_b.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_same_account_event_in_both_caches_keeps_first_trader_state() {
        let trader_a = TraderId::from("TRADER-001");
        let trader_b = TraderId::from("TRADER-002");
        let pg_cache_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&pg_cache_a).await;
        let mut pg_cache_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        pg_cache_a.add_currency(&Currency::USD()).unwrap();

        // Both caches persist the same `AccountState`, so both writes carry the same event ID
        let account = shared_account("1000000 USD");
        pg_cache_a.add_account(&account).unwrap();
        wait_until_async(
            || async { count_rows(&pg_cache_a.pool, "account_event").await == 1 },
            Duration::from_secs(5),
        )
        .await;

        let conflict = DatabaseQueries::add_account(
            &pg_cache_b.pool,
            false,
            account.last_event().unwrap(),
            &trader_b,
        )
        .await;
        pg_cache_b.add_account(&account).unwrap();
        pg_cache_b.flush().unwrap();

        let mut pg_cache_a = pg_cache_a;
        pg_cache_a.close().unwrap();
        let mut restarted_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        let accounts_a = restarted_a.load_accounts().await.unwrap();
        let accounts_b = pg_cache_b.load_accounts().await.unwrap();
        let owners: Vec<Option<String>> =
            sqlx::query_scalar(r#"SELECT trader_id FROM "account_event""#)
                .fetch_all(&restarted_a.pool)
                .await
                .unwrap();

        reset_test_database(&restarted_a).await;
        restarted_a.close().unwrap();
        pg_cache_b.close().unwrap();

        let error = conflict.unwrap_err().to_string();
        assert!(
            error.contains("is already persisted for another trader"),
            "was: {error}"
        );
        assert_eq!(owners, vec![Some(trader_a.to_string())]);
        assert_entirely_equal(&accounts_a[&account.id()], &account);
        assert!(accounts_b.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_same_order_event_in_both_caches_keeps_first_trader_state() {
        let trader_a = TraderId::from("TRADER-001");
        let trader_b = TraderId::from("TRADER-002");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let pg_cache_a = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&pg_cache_a).await;
        let mut pg_cache_b = get_test_pg_cache_database_for_trader(trader_b)
            .await
            .unwrap();
        add_test_instrument(&pg_cache_a, &instrument).await;

        let order = shared_order(&instrument, trader_a, "1.0");
        pg_cache_a.add_order(&order, None).unwrap();
        wait_until_async(
            || async { count_rows(&pg_cache_a.pool, "order_event").await == 1 },
            Duration::from_secs(5),
        )
        .await;

        // Re-persisting the event under another trader keeps its ID
        let mut initialized = order.init_event().clone();
        initialized.trader_id = trader_b;
        let conflict =
            DatabaseQueries::add_order_event(&pg_cache_b.pool, Box::new(initialized), None).await;
        pg_cache_b.flush().unwrap();

        let orders_a = pg_cache_a.load_orders().await.unwrap();
        let orders_b = pg_cache_b.load_orders().await.unwrap();
        let owners: Vec<Option<String>> =
            sqlx::query_scalar(r#"SELECT trader_id FROM "order_event""#)
                .fetch_all(&pg_cache_a.pool)
                .await
                .unwrap();

        let mut pg_cache_a = pg_cache_a;
        reset_test_database(&pg_cache_a).await;
        pg_cache_a.close().unwrap();
        pg_cache_b.close().unwrap();

        let error = conflict.unwrap_err().to_string();
        assert!(
            error.contains("is already persisted for another trader"),
            "was: {error}"
        );
        assert_eq!(owners, vec![Some(trader_a.to_string())]);
        assert_eq!(orders_a.len(), 1);
        assert_entirely_equal(&orders_a[&order.client_order_id()], &order);
        assert!(orders_b.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_fails_until_account_events_without_trader_are_assigned() {
        let trader_a = TraderId::from("TRADER-001");
        let trader_b = TraderId::from("TRADER-002");
        let mut writer = get_test_pg_cache_database_for_trader(trader_a)
            .await
            .unwrap();
        reset_test_database(&writer).await;
        writer.add_currency(&Currency::USD()).unwrap();

        let account = AccountAny::Cash(CashAccount::new(
            cash_account_state_million_usd("1000000 USD", "0 USD", "1000000 USD"),
            false,
            false,
        ));
        writer.add_account(&account).unwrap();
        wait_until_async(
            || async { count_rows(&writer.pool, "account_event").await == 1 },
            Duration::from_secs(5),
        )
        .await;
        writer.close().unwrap();

        // Account events persisted before trader-scoped persistence carry no trader
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.into()).await.unwrap();
        sqlx::query(r#"UPDATE "account_event" SET trader_id = NULL"#)
            .execute(&pg)
            .await
            .unwrap();

        // Every trader sharing the database is blocked until the account is assigned
        let mut blocked_errors = Vec::new();
        for trader_id in [trader_a, trader_b] {
            blocked_errors.push(
                get_test_pg_cache_database_for_trader(trader_id)
                    .await
                    .err()
                    .map(|e| e.to_string()),
            );
        }

        // Assignment connects directly, as the CLI does, so it works while the cache is blocked
        let assigned = DatabaseQueries::assign_account_trader(&pg, &account.id(), &trader_a).await;
        let reassigned =
            DatabaseQueries::assign_account_trader(&pg, &account.id(), &trader_b).await;
        let unassigned = DatabaseQueries::load_unassigned_account_ids(&pg).await;

        // Reconnect and load without panicking, so the cleanup below always runs
        let reconnected = async {
            let mut pg_cache_a = get_test_pg_cache_database_for_trader(trader_a).await?;
            let mut pg_cache_b = get_test_pg_cache_database_for_trader(trader_b).await?;
            let accounts_a = pg_cache_a.load_accounts().await?;
            let accounts_b = pg_cache_b.load_accounts().await?;
            pg_cache_a.close()?;
            pg_cache_b.close()?;
            anyhow::Ok((accounts_a, accounts_b))
        }
        .await;

        // Clean up before asserting, so a failure cannot leave later tests blocked
        DatabaseQueries::truncate(&pg).await.unwrap();

        let (accounts_a, accounts_b) = reconnected.unwrap();

        for error in blocked_errors {
            let error = error.expect("connect should fail while account events have no trader");
            assert!(
                error.contains(account.id().as_str())
                    && error.contains("nautilus database assign-account"),
                "was: {error}"
            );
        }
        assert_eq!(assigned.unwrap(), 1);
        assert_eq!(reassigned.unwrap(), 0);
        assert!(unassigned.unwrap().is_empty());
        assert_entirely_equal(&accounts_a[&account.id()], &account);
        assert!(accounts_b.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_assign_account_trader_rejects_unknown_account() {
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.into()).await.unwrap();

        let error = DatabaseQueries::assign_account_trader(
            &pg,
            &AccountId::from("SIM-UNKNOWN-ASSIGN"),
            &TraderId::from("TRADER-001"),
        )
        .await
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "No account events found for SIM-UNKNOWN-ASSIGN"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_flush_returns_error_when_database_fails() {
        let mut pg_cache = get_test_pg_cache_database().await.unwrap();
        pg_cache.close().unwrap();

        let result = pg_cache.flush();

        assert!(result.is_err());
    }

    // Extracts the trader-key migration from the real schema file, so the test runs the shipped
    // SQL rather than a copy of it.
    fn trader_key_migration_sql() -> String {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/sql/tables.sql");
        let schema = std::fs::read_to_string(path).unwrap();
        let marker = "DO $$\nDECLARE\n    unresolved TEXT;";
        let start = schema
            .find(marker)
            .expect("no trader-key migration in tables.sql");
        let end = schema[start..]
            .find("END $$;")
            .expect("unterminated trader-key migration in tables.sql")
            + start
            + "END $$;".len();
        schema[start..end].to_string()
    }

    // Restores the pre-migration keys inside `tx`: single-column primary keys and an index with
    // no trader
    async fn downgrade_trader_keys(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) {
        for statement in [
            r#"ALTER TABLE "order" DROP CONSTRAINT order_pkey"#,
            r#"ALTER TABLE "order" ADD PRIMARY KEY (id)"#,
            r#"ALTER TABLE "position" DROP CONSTRAINT position_pkey"#,
            r#"ALTER TABLE "position" ADD PRIMARY KEY (id)"#,
            r#"ALTER TABLE "order_position_index" DROP CONSTRAINT order_position_index_pkey"#,
            r#"ALTER TABLE "order_position_index" ALTER COLUMN trader_id DROP NOT NULL"#,
            r#"ALTER TABLE "order_position_index" ADD PRIMARY KEY (client_order_id)"#,
            r#"INSERT INTO "trader" (id) VALUES ('MIGRATE-001'), ('MIGRATE-002')
               ON CONFLICT (id) DO NOTHING"#,
            r#"INSERT INTO "order_event" (id, kind, trader_id, strategy_id, client_order_id,
                   ts_event, ts_init)
               VALUES ('MIGRATE-EVENT-1', 'OrderInitialized', 'MIGRATE-001', 'S-001',
                       'O-MIGRATE-1', '0', '0')"#,
            r#"INSERT INTO "position_event" (id, kind, trader_id, strategy_id, client_order_id,
                   venue_order_id, account_id, trade_id, order_type, order_side, last_px,
                   last_qty, liquidity_side, position_id, ts_event, ts_init)
               VALUES ('MIGRATE-FILL-2', 'OrderFilled', 'MIGRATE-002', 'S-001', 'O-MIGRATE-2',
                       'V-2', 'SIM-001', 'E-2', 'MARKET', 'BUY', '1', '1', 'TAKER',
                       'P-MIGRATE-2', '0', '0')"#,
            r#"INSERT INTO "order_position_index" (client_order_id, position_id)
               VALUES ('O-MIGRATE-1', 'P-MIGRATE-1'), ('O-MIGRATE-2', 'P-MIGRATE-2')"#,
        ] {
            sqlx::query(statement).execute(&mut **tx).await.unwrap();
        }
    }

    async fn primary_key_columns(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        table: &str,
    ) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT keys.column_name::TEXT
            FROM information_schema.table_constraints AS constraints
            JOIN information_schema.key_column_usage AS keys
              ON keys.constraint_schema = constraints.constraint_schema
             AND keys.constraint_name = constraints.constraint_name
            WHERE constraints.table_schema = current_schema()
              AND constraints.table_name = $1
              AND constraints.constraint_type = 'PRIMARY KEY'
            ORDER BY keys.ordinal_position",
        )
        .bind(table)
        .fetch_all(&mut **tx)
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_trader_key_migration_qualifies_keys_and_attributes_index_rows() {
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.into()).await.unwrap();

        // Rolled back at the end: PostgreSQL DDL is transactional, so neither the downgraded keys
        // nor the probe rows can outlive the test, even on panic
        let mut tx = pg.begin().await.unwrap();
        downgrade_trader_keys(&mut tx).await;

        sqlx::query(AssertSqlSafe(trader_key_migration_sql()))
            .execute(&mut *tx)
            .await
            .unwrap();

        let order_key = primary_key_columns(&mut tx, "order").await;
        let position_key = primary_key_columns(&mut tx, "position").await;
        let index_key = primary_key_columns(&mut tx, "order_position_index").await;
        let index: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT client_order_id, trader_id FROM "order_position_index"
               WHERE client_order_id LIKE 'O-MIGRATE-%' ORDER BY client_order_id"#,
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();

        // Re-running the migration once keys are qualified is a no-op
        sqlx::query(AssertSqlSafe(trader_key_migration_sql()))
            .execute(&mut *tx)
            .await
            .unwrap();

        tx.rollback().await.unwrap();

        assert_eq!(order_key, vec!["trader_id", "id"]);
        assert_eq!(position_key, vec!["trader_id", "id"]);
        assert_eq!(index_key, vec!["trader_id", "client_order_id"]);
        assert_eq!(
            index,
            vec![
                (String::from("O-MIGRATE-1"), String::from("MIGRATE-001")),
                (String::from("O-MIGRATE-2"), String::from("MIGRATE-002")),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_trader_key_migration_reports_unresolved_index_rows() {
        let options = get_postgres_connect_options(None, None, None, None, None);
        let pg = connect_test_pg(options.into()).await.unwrap();
        let mut tx = pg.begin().await.unwrap();
        downgrade_trader_keys(&mut tx).await;

        sqlx::query(
            r#"INSERT INTO "order_position_index" (client_order_id, position_id)
               VALUES ('O-MIGRATE-ORPHAN', 'P-MIGRATE-ORPHAN')"#,
        )
        .execute(&mut *tx)
        .await
        .unwrap();

        let error = sqlx::query(AssertSqlSafe(trader_key_migration_sql()))
            .execute(&mut *tx)
            .await
            .unwrap_err();

        tx.rollback().await.unwrap();

        let message = error.to_string();
        assert!(
            message.contains("Order position index entries have no resolvable trader")
                && message.contains("O-MIGRATE-ORPHAN"),
            "was: {message}"
        );
    }
}
