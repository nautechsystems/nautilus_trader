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

//! Tests for sandbox margin liquidation.

use std::{cell::RefCell, fmt::Debug, rc::Rc};

use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
};
use nautilus_common::{
    actor::DataActor,
    cache::Cache,
    clients::ExecutionClient,
    clock::VirtualClock,
    live::runner::replace_exec_event_sender,
    logging::logger::LoggerConfig,
    messages::{
        ExecutionEvent,
        execution::{SubmitOrder, TradingCommand},
    },
    msgbus::{self, MessageBus, MessagingSwitchboard},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_data::engine::DataEngine;
use nautilus_execution::{
    client::{ExecutionClientAdapter, core::ExecutionClientCore},
    engine::ExecutionEngine,
    models::fee::{FeeModelAny, MakerTakerFeeModel},
};
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{BookOrder, Data, HasTsInit, MarkPriceUpdate, OrderBookDepth, QuoteTick},
    enums::{AccountType, BookType, OmsType, OrderSide, OrderStatus, OrderType, RecordFlag},
    events::OrderEventAny,
    identifiers::{AccountId, ClientId, InstrumentId, StrategyId, TraderId},
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{Order, OrderAny, OrderTestBuilder},
    types::{Money, Price, Quantity},
};
use nautilus_portfolio::Portfolio;
use nautilus_sandbox::{SandboxExecutionClient, SandboxExecutionClientConfig};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

// One 10x position of 1 ETH at about 1000 USDT carries 35 USDT maintenance margin
const STARTING_BALANCE: &str = "110 USDT";
const POSITION_QTY: &str = "1.000";
const ACCOUNT_ID: &str = "BINANCE-001";

struct Sandbox {
    engine: Rc<RefCell<ExecutionEngine>>,
    cache: Rc<RefCell<Cache>>,
    clock: Rc<RefCell<VirtualClock>>,
    data_engine: DataEngine,
    _portfolio: Portfolio,
    rx: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
}

impl Sandbox {
    async fn new(
        account_ids: &[&str],
        customize: impl Fn(&mut SandboxExecutionClientConfig),
    ) -> Self {
        *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let venue = instrument.id().venue;
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        cache.borrow_mut().add_instrument(instrument).unwrap();

        let engine = Rc::new(RefCell::new(ExecutionEngine::new(
            clock.clone(),
            cache.clone(),
            None,
        )));
        ExecutionEngine::register_msgbus_handlers(&engine);
        let portfolio = Portfolio::new(clock.clone(), cache.clone(), None);
        let data_engine = DataEngine::new(clock.clone(), cache.clone(), None);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(tx);

        for account_id in account_ids {
            let mut config = SandboxExecutionClientConfig {
                account_id: AccountId::from(*account_id),
                venue,
                starting_balances: vec![Money::from(STARTING_BALANCE)],
                default_leverage: Decimal::TEN,
                fee_model: Some(fee_model()),
                liquidation_enabled: true,
                ..Default::default()
            };
            customize(&mut config);

            let core = ExecutionClientCore::new(
                TraderId::from("TRADER-001"),
                ClientId::from(*account_id),
                venue,
                config.oms_type,
                config.account_id,
                config.account_type,
                config.base_currency,
                cache.clone(),
            );
            let mut client =
                SandboxExecutionClient::new(core, config, clock.clone(), cache.clone()).unwrap();
            client.start().unwrap();
            client.connect().await.unwrap();
            engine
                .borrow_mut()
                .register_client(Box::new(client))
                .unwrap();
        }

        Self {
            engine,
            cache,
            clock,
            data_engine,
            _portfolio: portfolio,
            rx,
        }
    }

    fn process(&mut self, data: Data) {
        self.clock.borrow_mut().set_time(data.ts_init());
        self.data_engine.process_data(data);
    }

    /// Applies everything on the execution channel in arrival order, as the runner does between
    /// turns, including events added while this runs.
    fn settle(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            if let ExecutionEvent::Order(event) = event {
                self.engine.borrow_mut().process(&event);
            }
        }
    }

    fn submit_market(&self, account_id: &str, side: OrderSide) {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id())
            .strategy_id(StrategyId::from(format!("S-{account_id}").as_str()))
            .client_order_id(UUID4::new().to_string().as_str().into())
            .side(side)
            .quantity(Quantity::from(POSITION_QTY))
            .build();
        self.submit(account_id, &order);
    }

    fn submit(&self, account_id: &str, order: &OrderAny) {
        let client_id = ClientId::from(account_id);
        self.cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), false)
            .unwrap();
        msgbus::send_trading_command(
            MessagingSwitchboard::exec_engine_execute(),
            TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                order.trader_id(),
                Some(client_id),
                None,
                UUID4::new(),
                order.ts_init(),
            )),
        );
    }

    fn with_client(&self, account_id: &str, f: impl FnOnce(&mut ExecutionClientAdapter)) {
        let mut engine = self.engine.borrow_mut();
        let adapter = engine
            .get_client_adapter_mut(&ClientId::from(account_id))
            .unwrap();
        f(adapter);
    }

    fn open_long(&mut self, account_id: &str) {
        self.submit_market(account_id, OrderSide::Buy);
        self.settle();
        assert_eq!(self.open_positions(account_id), 1);
    }

    fn open_positions(&self, account_id: &str) -> usize {
        let account_id = AccountId::from(account_id);
        self.cache
            .borrow()
            .positions_open(None, None, None, Some(&account_id), None)
            .len()
    }

    fn liquidation_orders(&self) -> usize {
        self.cache
            .borrow()
            .orders(None, None, None, None, None)
            .iter()
            .filter(|order| is_liquidation(order.client_order_id().as_str()))
            .count()
    }
}

#[derive(Debug, PartialEq)]
struct Outcome {
    /// The time, side, quantity, price, commission, and liquidation flag of each fill.
    fills: Vec<(UnixNanos, OrderSide, Quantity, Price, Option<Money>, bool)>,
    open_positions: usize,
    balance: Option<Money>,
}

impl Outcome {
    fn from_cache(cache: &Cache) -> Self {
        let mut fills: Vec<_> = cache
            .orders(None, None, None, None, None)
            .iter()
            .flat_map(|order| {
                order
                    .events()
                    .into_iter()
                    .filter_map(|event| match event {
                        OrderEventAny::Filled(fill) => Some((
                            fill.ts_event,
                            fill.order_side,
                            fill.last_qty,
                            fill.last_px,
                            fill.commission,
                            is_liquidation(fill.client_order_id.as_str()),
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        fills.sort_by_key(|fill| fill.0);

        let balance = cache
            .account(&AccountId::from(ACCOUNT_ID))
            .and_then(|account| {
                account.balance_total(Some(Money::from(STARTING_BALANCE).currency))
            });

        Self {
            fills,
            open_positions: cache.positions_open(None, None, None, None, None).len(),
            balance,
        }
    }
}

struct OpenOnce {
    core: StrategyCore,
    side: OrderSide,
    submitted: bool,
}

nautilus_strategy!(OpenOnce);

impl Debug for OpenOnce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OpenOnce)).finish()
    }
}

impl DataActor for OpenOnce {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(instrument_id(), None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted {
            return Ok(());
        }

        self.submitted = true;
        let order = self.order().market(
            instrument_id(),
            self.side,
            Quantity::from(POSITION_QTY),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        self.submit_order(order, None, None, None)
    }
}

fn replay_backtest(data: Vec<Data>, side: OrderSide, liquidation_enabled: bool) -> Outcome {
    let mut engine = BacktestEngine::new(BacktestEngineConfig {
        logging: LoggerConfig::from_spec("bypass_logging").unwrap(),
        bypass_logging: true,
        ..Default::default()
    })
    .unwrap();

    let venue = SimulatedVenueConfig::builder()
        .venue(instrument_id().venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from(STARTING_BALANCE)])
        .default_leverage(Decimal::TEN)
        .fee_model(fee_model().into())
        .liquidation_enabled(liquidation_enabled)
        .build()
        .unwrap();
    engine.add_venue(venue).unwrap();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
        .unwrap();
    engine
        .add_strategy(OpenOnce {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("OPEN-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            side,
            submitted: false,
        })
        .unwrap();
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache();
    let cache = cache.borrow();
    Outcome::from_cache(&cache)
}

async fn replay_sandbox(data: Vec<Data>, side: OrderSide, liquidation_enabled: bool) -> Outcome {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.liquidation_enabled = liquidation_enabled;
    })
    .await;

    for (i, data) in data.into_iter().enumerate() {
        sandbox.process(data);

        if i == 0 {
            sandbox.submit_market(ACCOUNT_ID, side);
        }
        sandbox.settle();
    }

    let cache = sandbox.cache.borrow();
    Outcome::from_cache(&cache)
}

#[rstest]
#[tokio::test]
async fn test_replay_matches_backtest(
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] mark_triggers: bool,
    #[values(false, true)] liquidation_enabled: bool,
) {
    let (adverse_bid, adverse_ask, adverse_mark) = match side {
        OrderSide::Buy => ("900.00", "901.00", "900.00"),
        OrderSide::Sell => ("1100.00", "1101.00", "1100.00"),
    };

    let breach = if mark_triggers {
        mark(adverse_mark, 3)
    } else {
        quote(adverse_bid, adverse_ask, 3)
    };
    let data = vec![
        quote("1000.00", "1001.00", 1),
        quote("1000.50", "1001.50", 2),
        breach,
        quote("1000.00", "1001.00", 4),
    ];

    let backtest = replay_backtest(data.clone(), side, liquidation_enabled);
    let sandbox = replay_sandbox(data, side, liquidation_enabled).await;

    assert_eq!(sandbox, backtest);
    let liquidated_at: Vec<_> = sandbox
        .fills
        .iter()
        .filter(|fill| fill.5)
        .map(|fill| fill.0)
        .collect();

    if liquidation_enabled {
        assert_eq!(liquidated_at, vec![UnixNanos::from(3)]);
        assert_eq!(sandbox.open_positions, 0);
    } else {
        assert!(liquidated_at.is_empty());
        assert_eq!(sandbox.open_positions, 1);
    }
}

#[rstest]
#[tokio::test]
async fn test_frozen_account_is_not_liquidated() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.frozen_account = true;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    // The portfolio does not calculate margins for a frozen account
    {
        let mut cache = sandbox.cache.borrow_mut();
        let account_id = AccountId::from(ACCOUNT_ID);
        let mut account = cache.account_owned(&account_id).unwrap();
        let AccountAny::Margin(margin_account) = &mut account else {
            panic!("expected margin account");
        };
        margin_account.update_maintenance_margin(instrument_id(), Money::from("35 USDT"));
        cache.update_account(&account).unwrap();
    }

    sandbox.process(quote("900.00", "901.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);
}

#[rstest]
#[tokio::test]
async fn test_fill_reaching_account_triggers_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("900.00", "1001.00", 1));

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    assert_eq!(sandbox.liquidation_orders(), 0);
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_no_second_liquidation_while_fill_is_in_flight(
    #[values(false, true)] use_reduce_only: bool,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.use_reduce_only = use_reduce_only;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.process(quote("900.00", "901.00", 2));
    sandbox.process(quote("899.00", "900.00", 3));
    sandbox.process(mark("899.00", 4));

    assert_eq!(sandbox.liquidation_orders(), 1);
    sandbox.settle();
    sandbox.process(quote("898.00", "899.00", 5));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_no_liquidation_while_closing_fill_is_in_flight(
    #[values(false, true)] use_reduce_only: bool,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.use_reduce_only = use_reduce_only;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Sell);
    sandbox.process(quote("900.00", "901.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_partial_liquidation_waits_for_market_data() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.liquidity_consumption = true;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.process(quote_with_bid_size("900.00", "901.00", "0.400", 2));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);

    sandbox.process(quote("899.00", "900.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 2);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_book_liquidity_completes_pending_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.book_type = BookType::L2_MBP;
    })
    .await;
    sandbox.process(depth(None, "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.process(mark("900.00", 2));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 0);

    sandbox.process(depth(Some("900.00"), "901.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[case::canceled(true, OrderStatus::Canceled)]
#[case::kept(false, OrderStatus::Accepted)]
#[tokio::test]
async fn test_liquidation_cancels_open_orders_when_configured(
    #[case] cancel_open_orders: bool,
    #[case] expected: OrderStatus,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.liquidation_cancel_open_orders = cancel_open_orders;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    let resting = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id())
        .client_order_id("O-RESTING".into())
        .side(OrderSide::Buy)
        .price(Price::from("500.00"))
        .quantity(Quantity::from("0.100"))
        .build();
    sandbox.submit(ACCOUNT_ID, &resting);
    sandbox.settle();

    sandbox.process(mark("900.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
    let cache = sandbox.cache.borrow();
    let order = cache.order(&resting.client_order_id()).unwrap();
    assert_eq!(order.status(), expected);
}

#[rstest]
#[tokio::test]
async fn test_liquidation_resumes_after_fill_applied_while_stopped() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Sell);
    sandbox.with_client(ACCOUNT_ID, |client| client.stop().unwrap());
    sandbox.settle();
    sandbox.with_client(ACCOUNT_ID, |client| client.start().unwrap());
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);

    sandbox.process(quote("1000.00", "1001.00", 2));
    sandbox.open_long(ACCOUNT_ID);
    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_no_liquidation_while_closing_fill_is_in_flight_across_restart() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Sell);
    sandbox.with_client(ACCOUNT_ID, |client| {
        client.stop().unwrap();
        client.start().unwrap();
    });
    sandbox.process(quote("900.00", "901.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_liquidation_resumes_after_reset_discards_fill_in_flight() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Sell);
    while sandbox.rx.try_recv().is_ok() {}
    sandbox.with_client(ACCOUNT_ID, |client| {
        client.stop().unwrap();
        client.reset().unwrap();
        client.start().unwrap();
    });
    sandbox.process(quote("900.00", "901.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_liquidation_closes_only_the_breached_account() {
    const OTHER_ACCOUNT_ID: &str = "BINANCE-002";

    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        if config.account_id == AccountId::from(OTHER_ACCOUNT_ID) {
            config.starting_balances = vec![Money::from("10_000 USDT")];
        }
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    sandbox.open_long(OTHER_ACCOUNT_ID);

    sandbox.process(mark("900.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
    assert_eq!(sandbox.open_positions(OTHER_ACCOUNT_ID), 1);
}

fn instrument_id() -> InstrumentId {
    crypto_perpetual_ethusdt().id
}

fn fee_model() -> FeeModelAny {
    FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.001), dec!(0.001)))
}

fn is_liquidation(client_order_id: &str) -> bool {
    client_order_id.starts_with("LIQUIDATION-")
}

fn quote(bid: &str, ask: &str, ts: u64) -> Data {
    quote_with_bid_size(bid, ask, "100.000", ts)
}

fn quote_with_bid_size(bid: &str, ask: &str, bid_size: &str, ts: u64) -> Data {
    Data::Quote(QuoteTick::new(
        instrument_id(),
        Price::from(bid),
        Price::from(ask),
        Quantity::from(bid_size),
        Quantity::from("100.000"),
        ts.into(),
        ts.into(),
    ))
}

fn mark(price: &str, ts: u64) -> Data {
    Data::MarkPrice(MarkPriceUpdate::new(
        instrument_id(),
        Price::from(price),
        ts.into(),
        ts.into(),
    ))
}

fn depth(bid: Option<&str>, ask: &str, ts: u64) -> Data {
    let level = |side, price| BookOrder::new(side, Price::from(price), Quantity::from("5.000"), 0);
    let bids: Vec<_> = bid
        .map(|price| level(OrderSide::Buy, price))
        .into_iter()
        .collect();
    let bid_counts = vec![1; bids.len()];

    Data::BookDepth(Box::new(OrderBookDepth::new(
        instrument_id(),
        bids,
        [level(OrderSide::Sell, ask)],
        bid_counts,
        [1],
        RecordFlag::F_SNAPSHOT as u8,
        ts,
        ts.into(),
        ts.into(),
    )))
}
