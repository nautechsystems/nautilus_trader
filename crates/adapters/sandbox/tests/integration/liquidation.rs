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
    clock::{Clock, VirtualClock},
    live::runner::replace_exec_event_sender,
    logging::logger::LoggerConfig,
    messages::{
        ExecutionEvent,
        execution::{ModifyOrder, QueryAccount, SubmitOrder, SubmitOrderList, TradingCommand},
    },
    msgbus::{self, MessageBus, MessagingSwitchboard, TypedHandler},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_data::engine::DataEngine;
use nautilus_execution::{
    client::{ExecutionClientAdapter, core::ExecutionClientCore},
    engine::ExecutionEngine,
    models::{
        fee::{FeeModelAny, MakerTakerFeeModel},
        latency::{LatencyModelAny, StaticLatencyModel},
    },
};
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{
        Bar, BarType, BookOrder, Data, HasTsInit, MarkPriceUpdate, OrderBookDelta, OrderBookDeltas,
        OrderBookDepth, QuoteTick, TradeTick,
    },
    enums::{
        AccountType, AggressorSide, BookAction, BookType, OmsType, OptionPremiumStyle, OrderSide,
        OrderStatus, OrderType, RecordFlag,
    },
    events::OrderEventAny,
    identifiers::{
        AccountId, ClientId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
        new_generic_spread_id,
    },
    instruments::{
        Instrument, InstrumentAny,
        stubs::{
            crypto_futures_spread_btc_deribit, crypto_option_btc_deribit, crypto_perpetual_ethusdt,
        },
    },
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::OrderFilledTestBuilder},
    position::Position,
    types::{Currency, Money, Price, Quantity},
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
const OTHER_ACCOUNT_ID: &str = "BINANCE-002";
const SHARED_STRATEGY: &str = "S-SHARED";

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

        // Without clients to register, a test drives its own with synchronous dispatch
        if !account_ids.is_empty() {
            replace_exec_event_sender(tx);
        }

        for account_id in account_ids {
            let mut client = create_client(account_id, &clock, &cache, &customize);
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

    /// Applies the events on the execution channel as [`Self::settle`] does, giving all fills but
    /// those of a liquidation one trade ID. Returns how many it gave it to.
    fn settle_with_duplicate_trade_ids(&mut self) -> usize {
        let mut trade_id = None;
        let mut fills = 0;

        while let Ok(event) = self.rx.try_recv() {
            if let ExecutionEvent::Order(mut event) = event {
                if let OrderEventAny::Filled(fill) = &mut event
                    && !is_liquidation(fill.client_order_id.as_str())
                {
                    fill.trade_id = *trade_id.get_or_insert(fill.trade_id);
                    fills += 1;
                }
                self.engine.borrow_mut().process(&event);
            }
        }
        fills
    }

    /// Gives each fill its own trade ID, as clients of one venue can generate the same ones.
    fn settle_with_unique_trade_ids(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            if let ExecutionEvent::Order(mut event) = event {
                if let OrderEventAny::Filled(fill) = &mut event {
                    fill.trade_id = TradeId::from(UUID4::new().to_string().as_str());
                }
                self.engine.borrow_mut().process(&event);
            }
        }
    }

    fn add_other_instrument(&self) -> InstrumentId {
        let mut other = crypto_perpetual_ethusdt();
        other.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let instrument_id = other.id;
        self.cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(other))
            .unwrap();
        instrument_id
    }

    /// Adds a long position to the cache, as a durable cache restores it.
    fn restore_position(
        &self,
        instrument: &InstrumentAny,
        account_id: &str,
        strategy_id: &str,
        price: &str,
    ) {
        let opening = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .strategy_id(strategy_id.into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(POSITION_QTY))
            .build();
        let fill = OrderFilledTestBuilder::new(&opening, instrument)
            .account_id(account_id.into())
            .position_id(format!("{}-{strategy_id}", instrument.id()).as_str().into())
            .last_px(Price::from(price))
            .build();
        let OrderEventAny::Filled(fill) = fill else {
            unreachable!()
        };
        self.cache
            .borrow_mut()
            .add_position(&Position::new(instrument, fill), OmsType::Netting)
            .unwrap();
    }

    /// Adds a long position and its margin to the cache.
    fn restore_long(&self, account_id: &str, strategy_id: &str, price: &str) {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        self.restore_position(&instrument, account_id, strategy_id, price);

        let mut cache = self.cache.borrow_mut();
        let mut account = cache.account_owned(&account_id.into()).unwrap();
        if let AccountAny::Margin(margin) = &mut account {
            margin.update_maintenance_margin(instrument_id(), Money::from("35 USDT"));
        }
        cache.update_account(&account).unwrap();
    }

    /// Starts a client which no execution engine holds, for direct calls.
    async fn start_direct_client(&self, account_id: &str) -> SandboxExecutionClient {
        let mut client = create_client(account_id, &self.clock, &self.cache, |_| {});
        client.start().unwrap();
        client.connect().await.unwrap();
        client
    }

    fn submit_direct(&self, client: &SandboxExecutionClient, order: &OrderAny) {
        self.cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        client
            .submit_order(SubmitOrder::from_order(
                order,
                order.trader_id(),
                None,
                None,
                UUID4::new(),
                order.ts_init(),
            ))
            .unwrap();
    }

    fn submit_market(&self, account_id: &str, side: OrderSide) {
        let order = market_order(&format!("S-{account_id}"), side);
        self.submit(account_id, &order);
    }

    fn submit(&self, account_id: &str, order: &OrderAny) {
        self.submit_to_position(account_id, order, None);
    }

    fn submit_to_position(
        &self,
        account_id: &str,
        order: &OrderAny,
        position_id: Option<PositionId>,
    ) {
        let client_id = ClientId::from(account_id);
        self.cache
            .borrow_mut()
            .add_order(order.clone(), position_id, Some(client_id), false)
            .unwrap();
        msgbus::send_trading_command(
            MessagingSwitchboard::exec_engine_execute(),
            TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                order.trader_id(),
                Some(client_id),
                position_id,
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

    fn order_status(&self, order: &OrderAny) -> OrderStatus {
        self.cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status()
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

#[rstest]
#[case::order_rejected(true)]
#[case::liquidation_refused(false)]
#[tokio::test]
async fn test_liquidation_protects_position_shared_by_accounts(#[case] other_enabled: bool) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        config.liquidation_enabled =
            other_enabled || config.account_id == AccountId::from(ACCOUNT_ID);
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));

    sandbox.submit(ACCOUNT_ID, &market_order(SHARED_STRATEGY, OrderSide::Buy));
    sandbox.settle();
    // Both accounts would generate the same trade ID at the same time
    sandbox.process(quote("1000.00", "1001.00", 2));
    let other = market_order(SHARED_STRATEGY, OrderSide::Buy);
    sandbox.submit(OTHER_ACCOUNT_ID, &other);
    sandbox.settle();
    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();

    // Either the other account never joins the position, or the position is left open
    let expected = if other_enabled {
        (OrderStatus::Rejected, 1, 0)
    } else {
        (OrderStatus::Filled, 0, 1)
    };
    assert_eq!(
        (
            sandbox.order_status(&other),
            sandbox.liquidation_orders(),
            sandbox.open_positions(ACCOUNT_ID),
        ),
        expected
    );
}

#[rstest]
#[tokio::test]
async fn test_each_new_fill_triggers_liquidation_from_cached_prices(
    #[values(false, true)] liquidity_consumption: bool,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.liquidity_consumption = liquidity_consumption;
        config.starting_balances = vec![Money::from("120 USDT")];
    })
    .await;

    // Not published, so no market data triggers a check
    let (Data::MarkPrice(mark), Data::Quote(quote)) =
        (mark("900.00", 1), quote("1000.00", "1001.00", 1))
    else {
        unreachable!()
    };
    sandbox.cache.borrow_mut().add_mark_price(mark).unwrap();
    sandbox.cache.borrow_mut().add_quote(quote).unwrap();

    for expected in 1..=2 {
        sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
        sandbox.settle();

        assert_eq!(sandbox.liquidation_orders(), expected);
        assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
    }
}

#[rstest]
#[tokio::test]
async fn test_unfilled_liquidation_waits_for_liquidity_in_its_instrument() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.liquidity_consumption = true;
    })
    .await;
    sandbox.process(mark("900.00", 1));
    sandbox.process(quote_with_bid_size("1000.00", "1001.00", "0.100", 2));

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);

    sandbox.submit(
        ACCOUNT_ID,
        &OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id())
            .strategy_id(StrategyId::from(format!("S-{ACCOUNT_ID}").as_str()))
            .client_order_id("O-ADD".into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.100"))
            .build(),
    );
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);

    let mut other = crypto_perpetual_ethusdt();
    other.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    sandbox
        .cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(other.clone()))
        .unwrap();

    for data in [
        mark("899.00", 3),
        quote_for(other.id, "500.00", "501.00", "100.000", 4),
        quote_for(instrument_id(), "1000.001", "1001.001", "100.000", 5),
    ] {
        sandbox.process(data);
        sandbox.settle();
        assert_eq!(sandbox.liquidation_orders(), 1);
    }

    sandbox.process(quote("1000.00", "1001.00", 6));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 2);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_spread_fill_triggers_liquidation_of_its_legs() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    let mut other_leg = crypto_perpetual_ethusdt();
    other_leg.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let legs = [(instrument_id(), 1), (other_leg.id, -1)];
    let mut spread = crypto_futures_spread_btc_deribit();
    spread.id = new_generic_spread_id(&legs).unwrap();
    spread.activation_ns = UnixNanos::default();
    spread.quote_currency = Currency::USDT();
    spread.settlement_currency = Currency::USDT();

    for instrument in [
        InstrumentAny::CryptoPerpetual(other_leg.clone()),
        InstrumentAny::CryptoFuturesSpread(spread.clone()),
    ] {
        sandbox
            .cache
            .borrow_mut()
            .add_instrument(instrument)
            .unwrap();
    }
    sandbox.process(mark("900.00", 1));
    sandbox.process(quote("1000.00", "1001.00", 2));
    sandbox.process(quote_for(other_leg.id, "500.00", "501.00", "100.000", 3));
    sandbox.process(quote_for(spread.id, "499.0", "501.0", "100", 4));

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(spread.id)
        .client_order_id("O-SPREAD".into())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .build();
    sandbox.submit(ACCOUNT_ID, &order);
    sandbox.settle();

    assert_eq!(sandbox.order_status(&order), OrderStatus::Filled);
    assert_eq!(sandbox.liquidation_orders(), 2);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_declined_fill_triggers_liquidation_it_delayed() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(mark("900.00", 1));
    sandbox.process(quote("1000.00", "1001.00", 2));

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    assert_eq!(sandbox.settle_with_duplicate_trade_ids(), 2);

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_fill_declined_after_stop_does_not_trigger_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(mark("900.00", 1));
    sandbox.process(quote("1000.00", "1001.00", 2));

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    sandbox.with_client(ACCOUNT_ID, |client| client.stop().unwrap());
    assert_eq!(sandbox.settle_with_duplicate_trade_ids(), 2);

    assert_eq!(sandbox.liquidation_orders(), 0);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);
}

#[rstest]
#[tokio::test]
async fn test_submission_does_not_liquidate_within_the_call() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    // Breaches without market data, as a strategy holds its own borrow while it submits
    let Data::MarkPrice(mark) = mark("900.00", 2) else {
        unreachable!()
    };
    sandbox.cache.borrow_mut().add_mark_price(mark).unwrap();
    sandbox.submit(ACCOUNT_ID, &limit_order("S-001", "O-RESTING", "990.00"));
    assert_eq!(sandbox.liquidation_orders(), 0);

    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
}

#[rstest]
#[tokio::test]
async fn test_direct_calls_trigger_liquidation_with_synchronous_dispatch(
    #[values(false, true)] has_latency: bool,
) {
    let mut sandbox = Sandbox::new(&[], |_| {}).await;
    sandbox.process(mark("900.00", 1));
    sandbox.process(quote("1000.00", "1001.00", 2));

    let mut client = create_client(ACCOUNT_ID, &sandbox.clock, &sandbox.cache, |config| {
        config.latency_model = has_latency.then(|| {
            LatencyModelAny::Static(StaticLatencyModel::new(
                DurationNanos::ZERO,
                DurationNanos::new(1),
                DurationNanos::ZERO,
                DurationNanos::ZERO,
            ))
        });
    });
    client.start().unwrap();
    client.connect().await.unwrap();

    // Fires the alert which releases a delayed command
    let run_next_timer = || {
        let ts_next = sandbox.clock.borrow().timestamp_ns() + DurationNanos::new(1);
        let events = sandbox.clock.borrow_mut().advance_time(ts_next, true);
        let handlers = sandbox.clock.borrow().match_handlers(events);
        for handler in handlers {
            handler.run();
        }
    };
    let submit = |order: &OrderAny| {
        sandbox
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        client
            .submit_order(SubmitOrder::from_order(
                order,
                order.trader_id(),
                None,
                None,
                UUID4::new(),
                order.ts_init(),
            ))
            .unwrap();
        run_next_timer();
    };

    for expected in 1..=2 {
        submit(&market_order("S-001", OrderSide::Buy));
        assert_eq!(sandbox.liquidation_orders(), expected);
        assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
    }

    let listed = market_order("S-001", OrderSide::Buy);
    sandbox
        .cache
        .borrow_mut()
        .add_order(listed.clone(), None, None, false)
        .unwrap();
    client
        .submit_order_list(submit_order_list(&[&listed], None))
        .unwrap();
    run_next_timer();
    assert_eq!(sandbox.liquidation_orders(), 3);

    submit(&limit_order("S-001", "O-MODIFIED", "990.00"));
    let modified = sandbox
        .cache
        .borrow()
        .order_owned(&"O-MODIFIED".into())
        .unwrap();
    client
        .modify_order(ModifyOrder::new(
            modified.trader_id(),
            None,
            modified.strategy_id(),
            modified.instrument_id(),
            modified.client_order_id(),
            modified.venue_order_id(),
            None,
            Some(Price::from("1001.00")),
            None,
            UUID4::new(),
            modified.ts_init(),
            None,
            None,
        ))
        .unwrap();
    assert_eq!(sandbox.liquidation_orders(), 4);

    submit(&limit_order("S-001", "O-RESTING", "990.00"));
    let Data::Quote(quote) = quote("989.00", "990.00", 10) else {
        unreachable!()
    };
    client.process_quote_tick(&quote).unwrap();
    assert_eq!(sandbox.liquidation_orders(), 5);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[case::quote(
    quote_for(instrument_id(), "900.001", "901.001", "100.000", 2),
    quote("900.00", "901.00", 4)
)]
#[case::trade(trade("900.001", 2), trade("900.00", 4))]
#[case::bar(bar("900.001", 2), bar("900.00", 4))]
#[tokio::test]
async fn test_dropped_market_data_does_not_trigger_liquidation(
    #[case] dropped: Data,
    #[case] accepted: Data,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.book_type = BookType::L2_MBP;
    })
    .await;
    sandbox.process(depth(Some("1000.00"), "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    // The dropped data stays cached for the check which the book update triggers
    sandbox.process(dropped);
    sandbox.process(depth(Some("1000.00"), "1001.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 0);

    sandbox.process(accepted);
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_order_list_rejected_as_a_whole() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |_| {}).await;
    let other_id = sandbox.add_other_instrument();
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.process(quote_for(other_id, "1000.00", "1001.00", "100.000", 1));
    sandbox.submit(
        OTHER_ACCOUNT_ID,
        &market_order(SHARED_STRATEGY, OrderSide::Buy),
    );
    sandbox.settle();

    let entry = limit_order(SHARED_STRATEGY, "O-ENTRY", "990.00");
    let exit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(other_id)
        .strategy_id(SHARED_STRATEGY.into())
        .client_order_id("O-EXIT".into())
        .side(OrderSide::Sell)
        .price(Price::from("1100.00"))
        .quantity(Quantity::from(POSITION_QTY))
        .reduce_only(true)
        .build();
    let client_id = ClientId::from(ACCOUNT_ID);

    for order in [&entry, &exit] {
        sandbox
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), false)
            .unwrap();
    }
    msgbus::send_trading_command(
        MessagingSwitchboard::exec_engine_execute(),
        TradingCommand::SubmitOrderList(submit_order_list(&[&entry, &exit], Some(client_id))),
    );
    sandbox.settle();

    for order in [&entry, &exit] {
        assert_eq!(sandbox.order_status(order), OrderStatus::Rejected);
    }
}

#[rstest]
#[case::historical_quote(|cache: &mut Cache| cache.add_quotes(&[cached_quote("850.00", "851.00", 1, 1)]))]
#[case::late_quote(|cache: &mut Cache| cache.add_quote(cached_quote("850.00", "851.00", 2, 4)))]
#[tokio::test]
async fn test_cached_data_refused_by_engine_does_not_trigger_liquidation(
    #[case] add: impl FnOnce(&mut Cache) -> anyhow::Result<()>,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    let other = sandbox.add_other_instrument();
    sandbox.process(quote("1000.00", "1001.00", 3));
    sandbox.open_long(ACCOUNT_ID);

    add(&mut sandbox.cache.borrow_mut()).unwrap();
    sandbox.process(quote_for(other, "500.00", "501.00", "100.000", 5));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 0);

    sandbox.process(quote("900.00", "901.00", 6));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
}

#[rstest]
#[tokio::test]
async fn test_late_live_quote_does_not_trigger_liquidation(
    #[values(BookType::L1_MBP, BookType::L2_MBP)] book_type: BookType,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.book_type = book_type;
    })
    .await;
    sandbox.process(depth(Some("1000.00"), "1001.00", 1));
    sandbox.process(quote("1000.00", "1001.00", 3));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.process(Data::Quote(cached_quote("900.00", "901.00", 2, 4)));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[tokio::test]
async fn test_quote_older_than_last_trade_does_not_trigger_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    sandbox.process(trade("1000.00", 3));

    sandbox.process(Data::Quote(cached_quote("900.00", "901.00", 2, 4)));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[tokio::test]
async fn test_requested_bar_does_not_trigger_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    let other = sandbox.add_other_instrument();
    sandbox.process(bar("1000.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    // Some adapters stamp requested bars with the time of receipt
    let Data::Bar(mut requested) = bar("850.00", 2) else {
        unreachable!()
    };
    requested.bar_type = BarType::from(format!("{}-1-DAY-LAST-EXTERNAL", instrument_id()).as_str());
    sandbox.cache.borrow_mut().add_bars(&[requested]).unwrap();
    sandbox.process(quote_for(other, "500.00", "501.00", "100.000", 3));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[case::cached_definition("900.000", "901.000")]
#[case::engine_definition("900.00", "901.00")]
#[tokio::test]
async fn test_quote_for_other_definition_does_not_trigger_liquidation(
    #[case] bid: &str,
    #[case] ask: &str,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    // A requested definition reaches the cache, but not the matching engine
    let mut instrument = crypto_perpetual_ethusdt();
    instrument.price_precision = 3;
    instrument.price_increment = Price::from("0.001");
    sandbox
        .cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
        .unwrap();
    sandbox.process(quote(bid, ask, 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[tokio::test]
async fn test_fill_triggers_liquidation_from_cached_quote() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox
        .cache
        .borrow_mut()
        .add_quote(cached_quote("900.00", "1000.00", 1, 1))
        .unwrap();

    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_cached_quote_older_than_book_does_not_trigger_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.book_type = BookType::L2_MBP;
    })
    .await;
    sandbox.process(depth(Some("1000.00"), "1001.00", 2));
    sandbox
        .cache
        .borrow_mut()
        .add_quote(cached_quote("850.00", "851.00", 1, 1))
        .unwrap();

    sandbox.open_long(ACCOUNT_ID);

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[tokio::test]
async fn test_restored_position_is_liquidated_once_its_book_arrives() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.book_type = BookType::L2_MBP;
    })
    .await;
    sandbox.restore_long(ACCOUNT_ID, SHARED_STRATEGY, "1000.00");

    sandbox.process(mark("900.00", 1));
    assert_eq!(sandbox.liquidation_orders(), 0);

    sandbox.process(depth(Some("900.00"), "901.00", 2));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_external_orders_of_two_accounts_do_not_conflict() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |_| {}).await;

    for (account_id, ts) in [(ACCOUNT_ID, 1), (OTHER_ACCOUNT_ID, 2)] {
        sandbox.process(quote("1000.00", "1001.00", ts));
        sandbox.submit(account_id, &market_order("EXTERNAL", OrderSide::Buy));
        sandbox.settle();
    }
    assert_eq!(sandbox.open_positions(OTHER_ACCOUNT_ID), 1);

    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 2);
}

#[rstest]
#[tokio::test]
async fn test_no_liquidation_of_account_shared_by_clients() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        config.account_id = ACCOUNT_ID.into();
        config.use_reduce_only = false;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.process(quote("900.00", "901.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);
}

#[rstest]
#[tokio::test]
async fn test_shared_position_stops_liquidation_of_its_accounts() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |_| {}).await;

    for (account_id, ts) in [(ACCOUNT_ID, 1), (OTHER_ACCOUNT_ID, 2)] {
        sandbox.process(quote("1000.00", "1001.00", ts));
        sandbox.submit(account_id, &market_order(SHARED_STRATEGY, OrderSide::Buy));
        sandbox.submit_market(account_id, OrderSide::Buy);
    }
    sandbox.settle();
    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();

    // Neither account can be valued, so their own positions stay open as well
    assert_eq!(sandbox.liquidation_orders(), 0);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 2);
    assert_eq!(sandbox.open_positions(OTHER_ACCOUNT_ID), 1);
}

#[rstest]
#[tokio::test]
async fn test_order_for_hedging_position_of_another_account_rejected() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        config.oms_type = OmsType::Hedging;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    let position_id = sandbox
        .cache
        .borrow()
        .positions_open(None, None, None, None, None)[0]
        .id;

    sandbox.process(quote("1000.00", "1001.00", 2));
    let order = market_order(&format!("S-{ACCOUNT_ID}"), OrderSide::Buy);
    sandbox.submit_to_position(OTHER_ACCOUNT_ID, &order, Some(position_id));
    sandbox.settle();

    assert_eq!(sandbox.order_status(&order), OrderStatus::Rejected);
}

#[rstest]
#[tokio::test]
async fn test_no_liquidation_of_hedging_position_shared_by_generated_id() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        config.oms_type = OmsType::Hedging;
        config.use_position_ids = true;
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    for account_id in [ACCOUNT_ID, OTHER_ACCOUNT_ID] {
        sandbox.submit(
            account_id,
            &limit_order(SHARED_STRATEGY, &format!("O-{account_id}"), "990.00"),
        );
    }
    sandbox.settle();
    sandbox.process(quote("989.00", "990.00", 2));
    sandbox.settle_with_unique_trade_ids();
    let positions: Vec<_> = sandbox
        .cache
        .borrow()
        .positions_open(None, None, None, None, None)
        .iter()
        .map(|position| (position.id, position.account_id, position.quantity))
        .collect();
    assert_eq!(positions.len(), 1, "{positions:?}");

    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[case::same_side(OrderSide::Buy, POSITION_QTY)]
#[case::hedged(OrderSide::Sell, "0.500")]
#[tokio::test]
async fn test_liquidation_closes_each_virtual_position_on_netting_client(
    #[case] second_side: OrderSide,
    #[case] second_qty: &str,
    #[values(false, true)] use_reduce_only: bool,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.starting_balances = vec![Money::from("220 USDT")];
        config.use_reduce_only = use_reduce_only;
    })
    .await;
    sandbox
        .cache
        .borrow_mut()
        .set_strategy_oms_type(SHARED_STRATEGY.into(), OmsType::Hedging);
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.submit(ACCOUNT_ID, &market_order(SHARED_STRATEGY, OrderSide::Buy));
    sandbox.submit(
        ACCOUNT_ID,
        &OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id())
            .strategy_id(SHARED_STRATEGY.into())
            .client_order_id("O-SECOND".into())
            .side(second_side)
            .quantity(Quantity::from(second_qty))
            .build(),
    );
    sandbox.settle();
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 2);

    sandbox.process(quote("600.00", "601.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
    assert_eq!(sandbox.liquidation_orders(), 2);
}

#[rstest]
#[case::quote(quote("900.00", "901.00", 2))]
#[case::trade(trade("900.00", 2))]
#[case::bar(bar("900.00", 2))]
#[tokio::test]
async fn test_direct_market_data_triggers_liquidation(#[case] data: Data) {
    let sandbox = Sandbox::new(&[], |_| {}).await;
    let client = sandbox.start_direct_client(ACCOUNT_ID).await;
    let opening = match &data {
        Data::Trade(_) => trade("1000.00", 1),
        Data::Bar(_) => bar("1000.00", 1),
        _ => quote("1000.00", "1001.00", 1),
    };
    process_direct(&client, &opening);
    sandbox.submit_direct(&client, &market_order("S-001", OrderSide::Buy));
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);

    process_direct(&client, &data);

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_direct_book_deltas_complete_pending_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    let mut client = create_client(OTHER_ACCOUNT_ID, &sandbox.clock, &sandbox.cache, |config| {
        config.book_type = BookType::L2_MBP;
    });
    client.start().unwrap();
    client.connect().await.unwrap();
    sandbox.process(depth(None, "1001.00", 1));
    sandbox.submit_direct(&client, &market_order("S-001", OrderSide::Buy));
    sandbox.settle();
    assert_eq!(sandbox.open_positions(OTHER_ACCOUNT_ID), 1);

    // Neither brings the bid which the close needs
    sandbox.process(mark("900.00", 2));
    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 0);

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("900.00"),
        Quantity::from("5.000"),
        1,
    );
    let delta = OrderBookDelta::new(
        instrument_id(),
        BookAction::Add,
        bid,
        RecordFlag::F_LAST as u8,
        4,
        4.into(),
        4.into(),
    );
    client
        .process_order_book_deltas(&OrderBookDeltas::new(instrument_id(), vec![delta]))
        .unwrap();
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(OTHER_ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_direct_quote_for_unknown_instrument_errors_within_order_event() {
    let mut sandbox = Sandbox::new(&[], |_| {}).await;
    let client = Rc::new(sandbox.start_direct_client(ACCOUNT_ID).await);
    sandbox.process(quote("1000.00", "1001.00", 1));
    let errors = Rc::new(RefCell::new(0));
    let handler = {
        let client = client.clone();
        let errors = errors.clone();
        TypedHandler::from(move |event: &OrderEventAny| {
            if matches!(event, OrderEventAny::Accepted(_)) {
                let Data::Quote(quote) =
                    quote_for("UNKNOWN.BINANCE".into(), "1.00", "2.00", "1.000", 1)
                else {
                    unreachable!()
                };
                assert!(client.process_quote_tick(&quote).is_err());
                *errors.borrow_mut() += 1;
            }
        })
    };
    msgbus::subscribe_order_events("events.order.*".into(), handler, None);

    sandbox.submit_direct(&client, &limit_order("S-001", "O-1", "990.00"));

    assert_eq!(*errors.borrow(), 1);
}

#[rstest]
#[tokio::test]
async fn test_account_query_with_synchronous_dispatch_does_not_liquidate() {
    let sandbox = Sandbox::new(&[], |_| {}).await;
    let client = sandbox.start_direct_client(ACCOUNT_ID).await;
    process_direct(&client, &quote("1000.00", "1001.00", 1));
    sandbox.submit_direct(&client, &market_order("S-001", OrderSide::Buy));
    sandbox
        .engine
        .borrow_mut()
        .register_client(Box::new(client))
        .unwrap();

    // The execution engine cannot process a closing order while it executes this command
    let Data::MarkPrice(mark) = mark("900.00", 2) else {
        unreachable!()
    };
    sandbox.cache.borrow_mut().add_mark_price(mark).unwrap();
    msgbus::send_trading_command(
        MessagingSwitchboard::exec_engine_execute(),
        TradingCommand::QueryAccount(QueryAccount::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from(ACCOUNT_ID)),
            ACCOUNT_ID.into(),
            UUID4::new(),
            2.into(),
            None,
            None,
        )),
    );
    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[case::flipped("1.500", "1250.00")]
#[case::closed(POSITION_QTY, "900.00")]
#[tokio::test]
async fn test_no_liquidation_after_account_fills_through_position_of_another(
    #[case] quantity: &str,
    #[case] adverse: &str,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    let resting = sell_limit_order(quantity, "1010.00");
    sandbox.submit(OTHER_ACCOUNT_ID, &resting);
    sandbox.submit(ACCOUNT_ID, &market_order(SHARED_STRATEGY, OrderSide::Buy));
    sandbox.settle();
    sandbox.process(quote("1010.00", "1011.00", 2));
    sandbox.settle();
    assert_eq!(sandbox.order_status(&resting), OrderStatus::Filled);

    // The cache shows one account half of its fills, and the other none of them
    if quantity == POSITION_QTY {
        sandbox.process(quote("1000.00", "1001.00", 3));
        sandbox.submit(ACCOUNT_ID, &market_order(SHARED_STRATEGY, OrderSide::Buy));
        sandbox.settle();
    }
    assert_eq!(
        sandbox.open_positions(ACCOUNT_ID) + sandbox.open_positions(OTHER_ACCOUNT_ID),
        1
    );
    sandbox.process(mark(adverse, 4));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[tokio::test]
async fn test_liquidation_resumes_once_accounts_closed_their_shares() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.submit(OTHER_ACCOUNT_ID, &sell_limit_order(POSITION_QTY, "1010.00"));
    sandbox.submit(ACCOUNT_ID, &market_order(SHARED_STRATEGY, OrderSide::Buy));
    sandbox.settle();
    sandbox.process(quote("1010.00", "1011.00", 2));
    sandbox.settle();

    // One is long and the other short, so the second to close trades against a position which the
    // cache shows for the first
    for (account_id, side, ts) in [
        (ACCOUNT_ID, OrderSide::Sell, 3),
        (OTHER_ACCOUNT_ID, OrderSide::Buy, 4),
        (ACCOUNT_ID, OrderSide::Buy, 5),
    ] {
        sandbox.process(quote("1000.00", "1001.00", ts));

        if account_id == OTHER_ACCOUNT_ID {
            let excessive = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument_id())
                .strategy_id(SHARED_STRATEGY.into())
                .client_order_id("O-EXCESSIVE".into())
                .side(side)
                .quantity(Quantity::from("1.500"))
                .build();
            sandbox.submit(account_id, &excessive);
            sandbox.settle();
            assert_eq!(sandbox.order_status(&excessive), OrderStatus::Rejected);
        }
        let order = market_order(SHARED_STRATEGY, side);
        sandbox.submit(account_id, &order);
        sandbox.settle();
        assert_eq!(sandbox.order_status(&order), OrderStatus::Filled);
    }
    sandbox.process(quote("900.00", "901.00", 6));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_no_liquidation_of_restored_position_reduced_by_another_account() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        config.liquidation_enabled = config.account_id == AccountId::from(ACCOUNT_ID);
    })
    .await;
    sandbox.restore_long(ACCOUNT_ID, SHARED_STRATEGY, "1000.00");
    sandbox.with_client(ACCOUNT_ID, |client| {
        client.stop().unwrap();
        client.start().unwrap();
    });
    sandbox.process(quote("1000.00", "1001.00", 1));
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id())
        .strategy_id(SHARED_STRATEGY.into())
        .client_order_id("O-REDUCE".into())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.500"))
        .build();
    sandbox.submit(OTHER_ACCOUNT_ID, &order);
    sandbox.settle();
    assert_eq!(sandbox.order_status(&order), OrderStatus::Filled);

    sandbox.process(quote("700.00", "701.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);
}

#[rstest]
#[case::other_settlement_currency(false)]
#[case::futures_style_option(true)]
#[tokio::test]
async fn test_no_liquidation_of_account_holding_unsupported_position(#[case] is_option: bool) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        if !is_option {
            config.base_currency = Some(Currency::USDT());
        }
    })
    .await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    let instrument = if is_option {
        let mut option =
            crypto_option_btc_deribit(2, 3, Price::from("0.01"), Quantity::from("0.001"));
        option.settlement_currency = Currency::USDT();
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        InstrumentAny::CryptoOption(option)
    } else {
        let mut other = crypto_perpetual_ethusdt();
        other.id = InstrumentId::from("ETHUSD-PERP.BINANCE");
        other.quote_currency = Currency::USD();
        other.settlement_currency = Currency::USD();
        InstrumentAny::CryptoPerpetual(other)
    };
    sandbox
        .cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    sandbox.restore_position(&instrument, ACCOUNT_ID, "S-001", "10.00");

    sandbox.process(quote("900.00", "901.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[tokio::test]
async fn test_restarted_client_liquidates_only_after_new_market_data() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    sandbox.with_client(ACCOUNT_ID, |client| {
        client.stop().unwrap();
        client.start().unwrap();
    });

    // The book and quote are from before the stop
    sandbox.process(mark("900.00", 2));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 0);

    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_quote_from_before_restart_does_not_hide_breach() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    sandbox.with_client(ACCOUNT_ID, |client| {
        client.stop().unwrap();
        client.start().unwrap();
    });

    sandbox.process(trade("900.00", 2));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_order_does_not_liquidate_held_position_at_requested_quote(
    #[values(false, true)] has_mark: bool,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    let other_id = sandbox.add_other_instrument();
    sandbox.process(quote_for(other_id, "1000.00", "1001.00", "100.000", 1));
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(other_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.100"))
        .build();
    sandbox.submit(ACCOUNT_ID, &order);
    sandbox.settle();
    sandbox.restore_long(ACCOUNT_ID, SHARED_STRATEGY, "1000.00");
    sandbox
        .cache
        .borrow_mut()
        .add_quotes(&[cached_quote("500.00", "501.00", 1, 1)])
        .unwrap();

    sandbox.submit(ACCOUNT_ID, &limit_order(SHARED_STRATEGY, "O-1", "400.00"));
    sandbox.settle();

    // A breach at the mark price closes the position with a live book only
    let data = if has_mark {
        mark("900.00", 2)
    } else {
        quote_for(other_id, "1000.00", "1001.00", "100.000", 2)
    };
    sandbox.process(data);
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), usize::from(has_mark));

    sandbox.process(quote("900.00", "901.00", 3));
    sandbox.settle();
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_order_does_not_retry_partial_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    sandbox.process(quote_with_bid_size("880.00", "881.00", "0.100", 2));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);

    // Submission replays the cached quote into the book
    sandbox.submit(ACCOUNT_ID, &limit_order(SHARED_STRATEGY, "O-1", "400.00"));
    sandbox.settle();
    sandbox.process(mark("880.00", 3));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 1);
}

#[rstest]
#[case::flipped("1.500")]
#[case::reduced("0.500")]
#[tokio::test]
async fn test_queued_liquidation_does_not_fill_position_changed_by_another_account(
    #[case] quantity: &str,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        config.liquidation_enabled = config.account_id == AccountId::from(ACCOUNT_ID);
    })
    .await;

    let submit = |sandbox: &Sandbox, account_id, side, quantity: &str| {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id())
            .strategy_id(SHARED_STRATEGY.into())
            .client_order_id(UUID4::new().to_string().as_str().into())
            .side(side)
            .quantity(Quantity::from(quantity))
            .build();
        sandbox.submit(account_id, &order);
    };

    sandbox.process(quote("1000.00", "1001.00", 1));
    submit(&sandbox, ACCOUNT_ID, OrderSide::Buy, POSITION_QTY);
    sandbox.settle();

    // The other account's fill is queued ahead of the liquidation
    sandbox.process(quote("1000.00", "1001.00", 2));
    submit(&sandbox, OTHER_ACCOUNT_ID, OrderSide::Sell, quantity);
    sandbox.process(mark("900.00", 3));
    assert_eq!(sandbox.liquidation_orders(), 1);
    sandbox.settle();

    let signed_qty = |sandbox: &Sandbox| -> Decimal {
        sandbox
            .cache
            .borrow()
            .positions_open(None, None, None, None, None)
            .iter()
            .map(|position| position.signed_decimal_qty())
            .sum()
    };
    let expected =
        Quantity::from(POSITION_QTY).as_decimal() - Quantity::from(quantity).as_decimal();
    assert_eq!(signed_qty(&sandbox), expected);

    let liquidation = |status| {
        sandbox
            .cache
            .borrow()
            .orders(None, None, None, None, None)
            .iter()
            .filter(|order| is_liquidation(order.client_order_id().as_str()))
            .filter(|order| order.status() == status)
            .count()
    };
    assert_eq!(liquidation(OrderStatus::Canceled), 1);

    // The declined close leaves nothing behind which limits the next one
    sandbox.process(mark("1000.00", 4));
    sandbox.process(quote("1000.00", "1001.00", 4));
    submit(&sandbox, ACCOUNT_ID, OrderSide::Sell, POSITION_QTY);
    sandbox.settle();
    sandbox.process(quote("1000.00", "1001.00", 5));
    submit(&sandbox, OTHER_ACCOUNT_ID, OrderSide::Buy, quantity);
    sandbox.settle();
    assert_eq!(signed_qty(&sandbox), Decimal::ZERO);

    sandbox.process(quote("1000.00", "1001.00", 6));
    submit(&sandbox, ACCOUNT_ID, OrderSide::Buy, POSITION_QTY);
    sandbox.settle();
    sandbox.process(mark("900.00", 7));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 2);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_hedging_and_netting_accounts_trade_under_one_strategy(
    #[values(
        [ACCOUNT_ID, OTHER_ACCOUNT_ID],
        [OTHER_ACCOUNT_ID, ACCOUNT_ID]
    )]
    account_ids: [&str; 2],
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID, OTHER_ACCOUNT_ID], |config| {
        if config.account_id == AccountId::from(OTHER_ACCOUNT_ID) {
            config.oms_type = OmsType::Hedging;
        }
    })
    .await;

    for (account_id, ts) in account_ids.into_iter().zip(1..) {
        sandbox.process(quote("1000.00", "1001.00", ts));
        let order = market_order(SHARED_STRATEGY, OrderSide::Buy);
        sandbox.submit(account_id, &order);
        sandbox.settle();

        assert_eq!(sandbox.order_status(&order), OrderStatus::Filled);
        assert_eq!(sandbox.open_positions(account_id), 1);
    }

    sandbox.process(mark("900.00", 3));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 2);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
    assert_eq!(sandbox.open_positions(OTHER_ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_position_opened_behind_queued_liquidation_is_checked() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);

    sandbox.process(mark("900.00", 2));
    sandbox.submit_market(ACCOUNT_ID, OrderSide::Buy);
    assert_eq!(sandbox.liquidation_orders(), 1);
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 2);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[case::long(OrderSide::Buy)]
#[case::short(OrderSide::Sell)]
#[tokio::test]
async fn test_partial_liquidation_waits_for_liquidity_on_its_side(#[case] side: OrderSide) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.liquidity_consumption = true;
    })
    .await;

    // The first level is the side which the close needs
    let quote = |close_px, close_qty: &str, other_px, ts: u64| {
        let (close, other) = (
            (Price::from(close_px), Quantity::from(close_qty)),
            (Price::from(other_px), Quantity::from("100.000")),
        );
        let (bid, ask) = match side {
            OrderSide::Buy => (close, other),
            OrderSide::Sell => (other, close),
        };
        Data::Quote(QuoteTick::new(
            instrument_id(),
            bid.0,
            ask.0,
            bid.1,
            ask.1,
            ts.into(),
            ts.into(),
        ))
    };
    let (adverse, others) = match side {
        OrderSide::Buy => ("900.00", ["901.00", "902.00"]),
        OrderSide::Sell => ("1100.00", ["1099.00", "1098.00"]),
    };

    sandbox.process(quote("1000.00", "100.000", "1000.00", 1));
    sandbox.submit_market(ACCOUNT_ID, side);
    sandbox.settle();

    // Neither the other side nor less size can fill the rest
    for (close_qty, other_px, ts) in [
        ("0.400", others[0], 2),
        ("0.400", others[1], 3),
        ("0.300", others[1], 4),
    ] {
        sandbox.process(quote(adverse, close_qty, other_px, ts));
        sandbox.settle();

        assert_eq!(sandbox.liquidation_orders(), 1);
        assert_eq!(sandbox.open_positions(ACCOUNT_ID), 1);
    }

    sandbox.process(quote(adverse, "100.000", others[1], 5));
    sandbox.settle();

    assert_eq!(sandbox.liquidation_orders(), 2);
    assert_eq!(sandbox.open_positions(ACCOUNT_ID), 0);
}

#[rstest]
#[tokio::test]
async fn test_late_mark_price_does_not_trigger_liquidation() {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    sandbox.process(mark("1000.00", 3));

    sandbox.process(Data::MarkPrice(MarkPriceUpdate::new(
        instrument_id(),
        Price::from("900.00"),
        2.into(),
        4.into(),
    )));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 0);

    sandbox.process(mark("900.00", 5));
    sandbox.settle();
    assert_eq!(sandbox.liquidation_orders(), 1);
}

#[rstest]
#[case::quote(|cache: &mut Cache| cache.add_quotes(&[cached_quote("850.00", "851.00", 2, 2)]))]
#[case::trade(|cache: &mut Cache| {
    let Data::Trade(trade) = trade("850.00", 2) else {
        unreachable!()
    };
    cache.add_trades(&[trade])
})]
#[tokio::test]
async fn test_requested_price_does_not_value_position_opened_at_live_depth(
    #[case] add: impl FnOnce(&mut Cache) -> anyhow::Result<()>,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |config| {
        config.book_type = BookType::L2_MBP;
    })
    .await;
    sandbox.process(depth(Some("1000.00"), "1001.00", 1));
    add(&mut sandbox.cache.borrow_mut()).unwrap();

    sandbox.open_long(ACCOUNT_ID);

    assert_eq!(sandbox.liquidation_orders(), 0);
}

#[rstest]
#[case::quote(|cache: &mut Cache| cache.add_quotes(&[cached_quote("950.00", "951.00", 2, 2)]))]
#[case::trade(|cache: &mut Cache| {
    let Data::Trade(trade) = trade("950.00", 2) else {
        unreachable!()
    };
    cache.add_trades(&[trade])
})]
#[tokio::test]
async fn test_liquidation_does_not_fill_at_requested_price(
    #[case] add: impl FnOnce(&mut Cache) -> anyhow::Result<()>,
) {
    let mut sandbox = Sandbox::new(&[ACCOUNT_ID], |_| {}).await;
    sandbox.process(quote("1000.00", "1001.00", 1));
    sandbox.open_long(ACCOUNT_ID);
    add(&mut sandbox.cache.borrow_mut()).unwrap();

    // Submission replays cached prices into the book
    sandbox.submit(ACCOUNT_ID, &limit_order(SHARED_STRATEGY, "O-1", "400.00"));
    sandbox.settle();
    sandbox.process(mark("900.00", 3));
    sandbox.settle();

    let prices: Vec<_> = Outcome::from_cache(&sandbox.cache.borrow())
        .fills
        .into_iter()
        .filter_map(|(.., price, _, is_liquidation)| is_liquidation.then_some(price))
        .collect();
    assert_eq!(prices, [Price::from("1000.00")]);
}

fn create_client(
    account_id: &str,
    clock: &Rc<RefCell<VirtualClock>>,
    cache: &Rc<RefCell<Cache>>,
    customize: impl Fn(&mut SandboxExecutionClientConfig),
) -> SandboxExecutionClient {
    let mut config = SandboxExecutionClientConfig {
        account_id: AccountId::from(account_id),
        venue: instrument_id().venue,
        starting_balances: vec![Money::from(STARTING_BALANCE)],
        default_leverage: Decimal::TEN,
        fee_model: Some(fee_model()),
        liquidation_enabled: true,
        ..Default::default()
    };
    customize(&mut config);

    let core = ExecutionClientCore::new(
        TraderId::from("TRADER-001"),
        ClientId::from(account_id),
        config.venue,
        config.oms_type,
        config.account_id,
        config.account_type,
        config.base_currency,
        cache.clone(),
    );
    SandboxExecutionClient::new(core, config, clock.clone(), cache.clone()).unwrap()
}

fn instrument_id() -> InstrumentId {
    crypto_perpetual_ethusdt().id
}

fn market_order(strategy_id: &str, side: OrderSide) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id())
        .strategy_id(strategy_id.into())
        .client_order_id(UUID4::new().to_string().as_str().into())
        .side(side)
        .quantity(Quantity::from(POSITION_QTY))
        .build()
}

fn limit_order(strategy_id: &str, client_order_id: &str, price: &str) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id())
        .strategy_id(strategy_id.into())
        .client_order_id(client_order_id.into())
        .side(OrderSide::Buy)
        .price(Price::from(price))
        .quantity(Quantity::from(POSITION_QTY))
        .build()
}

fn sell_limit_order(quantity: &str, price: &str) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id())
        .strategy_id(SHARED_STRATEGY.into())
        .client_order_id("O-SELL".into())
        .side(OrderSide::Sell)
        .price(Price::from(price))
        .quantity(Quantity::from(quantity))
        .build()
}

fn submit_order_list(orders: &[&OrderAny], client_id: Option<ClientId>) -> SubmitOrderList {
    let order = orders[0];
    SubmitOrderList::new(
        order.trader_id(),
        client_id,
        order.strategy_id(),
        OrderList::new(
            "OL-001".into(),
            order.instrument_id(),
            order.strategy_id(),
            orders.iter().map(|order| order.client_order_id()).collect(),
            order.ts_init(),
        ),
        orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        None,
        None,
        None,
        UUID4::new(),
        order.ts_init(),
        None,
    )
}

fn process_direct(client: &SandboxExecutionClient, data: &Data) {
    match data {
        Data::Quote(quote) => client.process_quote_tick(quote).unwrap(),
        Data::Trade(trade) => client.process_trade_tick(trade).unwrap(),
        Data::Bar(bar) => client.process_bar(bar).unwrap(),
        _ => unreachable!(),
    }
}

fn cached_quote(bid: &str, ask: &str, ts_event: u64, ts_init: u64) -> QuoteTick {
    QuoteTick::new(
        instrument_id(),
        Price::from(bid),
        Price::from(ask),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        ts_event.into(),
        ts_init.into(),
    )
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

fn quote_for(instrument_id: InstrumentId, bid: &str, ask: &str, size: &str, ts: u64) -> Data {
    Data::Quote(QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from(size),
        Quantity::from(size),
        ts.into(),
        ts.into(),
    ))
}

fn trade(price: &str, ts: u64) -> Data {
    Data::Trade(TradeTick::new(
        instrument_id(),
        Price::from(price),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::from("T-1"),
        ts.into(),
        ts.into(),
    ))
}

fn bar(price: &str, ts: u64) -> Data {
    let price = Price::from(price);
    Data::Bar(Bar::new(
        BarType::from(format!("{}-1-MINUTE-LAST-EXTERNAL", instrument_id()).as_str()),
        price,
        price,
        price,
        price,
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
