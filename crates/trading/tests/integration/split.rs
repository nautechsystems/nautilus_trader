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

mod dispatch;

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};

use indexmap::IndexMap;
use nautilus_common::{
    actor::{
        DataActor, QueuedCallbackScope, drain_callbacks,
        registry::{ActorEntry, deregister_actor, register_actor},
    },
    cache::Cache,
    clock::{Clock, VirtualClock},
    component::Component,
    enums::ComponentTrigger,
    messages::execution::{CancelOrder, SubmitOrder, SubmitOrderList, TradingCommand},
    msgbus::{
        self, MessageBus, MessagingSwitchboard, ShareableMessageHandler, TypedHandler,
        TypedIntoHandler, stubs::get_typed_into_message_saving_handler,
        switchboard::get_event_order_topic,
    },
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{Params, UUID4};
use nautilus_execution::order_emulator::emulator::OrderEmulator;
use nautilus_model::{
    data::QuoteTick,
    enums::{
        ContingencyType, LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce, TriggerType,
    },
    events::{
        OrderDenied, OrderEventAny, OrderInitialized,
        order::spec::{
            OrderDeniedSpec, OrderEmulatedSpec, OrderExpiredSpec, OrderFillVoidedSpec,
            OrderFilledSpec, OrderPendingUpdateSpec, OrderRejectedSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, TradeId, TraderId, VenueOrderId,
    },
    instruments::{
        CryptoOption, InstrumentAny,
        stubs::{crypto_option_btc_deribit, crypto_perpetual_ethusdt},
    },
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
    stubs::TestDefault,
    types::{Currency, Money, Price, Quantity},
};
use nautilus_portfolio::portfolio::Portfolio;
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmNative, SplitAlgorithm, SplitAlgorithmConfig, Strategy,
    StrategyConfig, StrategyCore, nautilus_strategy,
};
use rstest::rstest;
use ustr::Ustr;

const PRIMARY_ID: &str = "O-PRIMARY";
const ALGORITHM_ID: &str = "SPLIT";
const ENDPOINT: &str = "SPLIT.execute";

#[derive(Debug)]
struct TestStrategy {
    core: StrategyCore,
}

impl DataActor for TestStrategy {}

nautilus_strategy!(TestStrategy);

struct SplitFixture {
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    submissions: Rc<RefCell<Vec<SubmitOrder>>>,
}

impl SplitFixture {
    fn new(increment: &str, min: Option<&str>, max: Option<&str>) -> Self {
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_increment = Quantity::from(increment);
        instrument.size_precision = instrument.size_increment.precision;
        instrument.min_quantity = min.map(Quantity::from);
        instrument.max_quantity = max.map(Quantity::from);
        Self::with_instrument(InstrumentAny::CryptoPerpetual(instrument))
    }

    fn with_instrument(instrument: InstrumentAny) -> Self {
        msgbus::set_message_bus(Rc::new(RefCell::new(MessageBus::default())));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache.borrow_mut().add_instrument(instrument).unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_| {}));
        let mut algorithm = SplitAlgorithm::new(SplitAlgorithmConfig::default());
        algorithm
            .exec_algorithm_core_mut()
            .register(TraderId::test_default(), clock.clone(), cache.clone())
            .unwrap();
        algorithm
            .transition_state(ComponentTrigger::Initialize)
            .unwrap();
        algorithm.transition_state(ComponentTrigger::Start).unwrap();
        algorithm
            .transition_state(ComponentTrigger::StartCompleted)
            .unwrap();
        assert_eq!(algorithm.id(), ExecAlgorithmId::new(ALGORITHM_ID));
        register_actor(algorithm);

        msgbus::register_any(
            ENDPOINT.into(),
            ShareableMessageHandler::from_typed(|command: &TradingCommand| {
                let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
                SplitAlgorithm::run_execute(&entry, command.clone()).unwrap();
            }),
        );

        let submissions = Rc::new(RefCell::new(Vec::new()));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            TypedIntoHandler::from({
                let submissions = submissions.clone();
                move |command| {
                    let TradingCommand::SubmitOrder(command) = command else {
                        panic!("expected SubmitOrder");
                    };

                    submissions.borrow_mut().push(command);
                }
            }),
        );

        Self {
            clock,
            cache,
            submissions,
        }
    }

    fn cache_order(&self, order: &OrderAny) -> SubmitOrder {
        let position_id = Some(PositionId::from("P-123"));
        let client_id = Some(ClientId::from("SIM-ORDERS"));
        self.cache
            .borrow_mut()
            .add_order(order.clone(), position_id, client_id, false)
            .unwrap();
        let mut command = SubmitOrder::from_order(
            order,
            order.trader_id(),
            client_id,
            position_id,
            UUID4::new(),
            7.into(),
        );
        command.params = Some(Params::new(IndexMap::from([(
            "route".to_string(),
            serde_json::json!("priority"),
        )])));
        command
    }

    fn submit(&self, order: &OrderAny) {
        let command = self.cache_order(order);
        msgbus::send_any(ENDPOINT.into(), &TradingCommand::SubmitOrder(command));
    }

    fn advance(&self, ns: u64) {
        let events = self.clock.borrow_mut().advance_time(ns.into(), true);
        for event in events {
            self.deliver(&event);
        }

        assert_eq!(drain_callbacks(32), Ok(false));
    }

    fn deliver(&self, event: &TimeEvent) {
        ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into())
            .unwrap()
            .step(|algo| DataActor::on_time_event(algo, event))
            .unwrap()
            .unwrap();
    }

    fn deny_last(&self, reason: &str, correlated: bool) {
        self.apply_denial(reason, correlated);
        assert_eq!(drain_callbacks(32), Ok(false));
    }

    fn apply_denial(&self, reason: &str, correlated: bool) {
        let command = self.submissions.borrow().last().unwrap().clone();
        let now = self.clock.borrow().timestamp_ns();

        let denied = OrderDenied::new(
            command.trader_id,
            command.strategy_id,
            command.instrument_id,
            command.client_order_id,
            reason.into(),
            UUID4::new(),
            now,
            now,
            correlated.then_some(command.command_id),
        );

        apply_event(&self.cache, &OrderEventAny::Denied(denied));
    }

    fn submit_params(&self, id: ClientOrderId) -> Option<Params> {
        ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into())
            .unwrap()
            .read(|algo| algo.exec_algorithm_core().submit_params(&id))
            .unwrap()
    }

    fn order(&self, id: ClientOrderId) -> OrderAny {
        self.cache.borrow().try_order_owned(&id).unwrap()
    }
}

impl Drop for SplitFixture {
    fn drop(&mut self) {
        deregister_actor(&ALGORITHM_ID.into());
    }
}

fn build_order(kind: OrderType, quantity: &str, cap: Option<&str>) -> OrderTestBuilder {
    let mut builder = OrderTestBuilder::new(kind);
    builder
        .client_order_id(ClientOrderId::from(PRIMARY_ID))
        .instrument_id(InstrumentId::from("ETHUSDT-PERP.BINANCE"))
        .strategy_id(StrategyId::from("SPLIT-001"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(quantity))
        .reduce_only(true)
        .exec_algorithm_id(ExecAlgorithmId::new(ALGORITHM_ID))
        .exec_spawn_id(ClientOrderId::from(PRIMARY_ID))
        .tags(vec![Ustr::from("tag")])
        .ts_init(3.into());

    if kind == OrderType::Limit {
        builder
            .price(Price::from("1899.25"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(999_000_000.into())
            .display_qty(Quantity::from("0.25"))
            .post_only(true);
    }

    if let Some(cap) = cap {
        builder.exec_algorithm_params(IndexMap::from([("max_child_qty".into(), cap.into())]));
    }

    builder
}

#[rstest]
#[case("750", &["750"])]
#[case("1000", &["1000"])]
#[case("2000", &["1000", "1000"])]
#[case("2500", &["1000", "1000", "500"])]
fn test_split_caps_and_preserves_order_fields(
    #[values(OrderType::Market, OrderType::Limit)] kind: OrderType,
    #[case] quantity: &str,
    #[case] expected: &[&str],
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let original = build_order(kind, quantity, None).build();
    let command = fixture.cache_order(&original);
    let client_order_id = original.client_order_id();
    let request = TradingCommand::SubmitOrder(command.clone());
    msgbus::send_any(ENDPOINT.into(), &request);
    msgbus::send_any(ENDPOINT.into(), &request);

    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), expected.len());
    assert_eq!(fixture.submit_params(client_order_id), None);

    let mut init_ids = HashSet::new();

    for (index, (submitted, expected_quantity)) in submissions.iter().zip(expected).enumerate() {
        let is_primary = index + 1 == expected.len();
        let expected_id = if is_primary {
            client_order_id
        } else {
            ClientOrderId::new(format!("{client_order_id}-E{}", index + 1))
        };

        let mut expected_init = OrderInitialized::from(&original);
        expected_init.client_order_id = expected_id;
        expected_init.quantity = Quantity::from(*expected_quantity);

        if !is_primary {
            assert_ne!(submitted.order_init.event_id, original.init_id());
            expected_init.event_id = submitted.order_init.event_id;
            expected_init.ts_init = 0.into();
            expected_init.ts_event = 0.into();
        }

        assert!(init_ids.insert(submitted.order_init.event_id));
        assert_eq!(submitted.client_order_id, expected_id);
        assert_eq!(submitted.client_id, command.client_id);
        assert_eq!(submitted.position_id, command.position_id);
        assert_eq!(submitted.params, command.params);
        assert_eq!(submitted.exec_algorithm_id, command.exec_algorithm_id);
        assert_eq!(submitted.trader_id, command.trader_id);
        assert_eq!(submitted.strategy_id, command.strategy_id);
        assert_eq!(submitted.instrument_id, command.instrument_id);
        assert_eq!(submitted.order_init, expected_init);
        assert_eq!(
            fixture.order(expected_id).quantity(),
            expected_init.quantity
        );
    }

    let cache = fixture.cache.borrow();
    assert_eq!(
        cache.orders_for_exec_spawn(&client_order_id).len(),
        expected.len()
    );

    if expected.len() == 1 {
        assert_eq!(fixture.order(client_order_id).events(), original.events());
    }
}

#[rstest]
#[case(Quantity::from("1.5"), "1.5", false)]
#[case(Quantity::from("1.5") * Quantity::from("1.5"), "2.25", true)]
fn test_split_fitting_order_preserves_exact_qty(
    #[case] quantity: Quantity,
    #[case] expected: &str,
    #[case] updated: bool,
) {
    let fixture = SplitFixture::new("0.01", None, Some("3"));
    let order = build_order(OrderType::Market, "1", None)
        .quantity(quantity)
        .build();

    fixture.submit(&order);

    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), 1);
    let cached = fixture.order(order.client_order_id());

    for qty in [
        submissions[0].order_init.quantity,
        cached.quantity(),
        cached.leaves_qty(),
    ] {
        assert_eq!(qty, quantity);
        assert_eq!(qty.to_string(), expected);
    }

    if updated {
        let [
            OrderEventAny::Initialized(_),
            OrderEventAny::Updated(update),
        ] = cached.events_ref()
        else {
            panic!("expected precision update");
        };

        assert_eq!(update.quantity.to_string(), expected);
    } else {
        assert_eq!(cached.events(), order.events());
    }
}

#[rstest]
#[case("0.1", None, None, "1", Some("0.00000000000000000000000000009e28"), &["0.9", "0.1"])]
#[case("1", Some("1"), Some("1000"), "1700", Some("700"), &["700", "700", "300"])]
#[case("1", Some("1"), Some("1000"), "1700", Some("2000"), &["1000", "700"])]
#[case("1", Some("1"), None, "1700", Some("700"), &["700", "700", "300"])]
#[case("0.25", Some("0.5"), Some("1.1"), "2.25", None, &["1.00", "0.75", "0.50"])]
#[case("0.03", Some("0.04"), Some("0.53"), "1.2", None, &["0.51", "0.51", "0.18"])]
#[case("1", Some("400"), Some("1000"), "1100", None, &["700", "400"])]
#[case("1", Some("900"), Some("1000"), "2700", None, &["900", "900", "900"])]
fn test_split_uses_feasible_sizes(
    #[case] increment: &str,
    #[case] min: Option<&str>,
    #[case] max: Option<&str>,
    #[case] quantity: &str,
    #[case] cap: Option<&str>,
    #[case] expected: &[&str],
) {
    let fixture = SplitFixture::new(increment, min, max);
    fixture.submit(&build_order(OrderType::Market, quantity, cap).build());

    let quantities: Vec<_> = fixture
        .submissions
        .borrow()
        .iter()
        .map(|command| command.order_init.quantity)
        .collect();
    let expected: Vec<_> = expected.iter().copied().map(Quantity::from).collect();
    assert_eq!(quantities, expected);
    assert_eq!(
        quantities.iter().copied().sum::<Quantity>(),
        Quantity::from(quantity)
    );
    assert!(
        quantities
            .iter()
            .all(|qty| qty.precision == Quantity::from(increment).precision)
    );
}

#[rstest]
#[case(OrderType::Limit, false, "0.00046", &["0.00023", "0.00023"])]
#[case(OrderType::Market, false, "0.00046", &["0.00023", "0.00023"])]
#[case(OrderType::Limit, false, "0.00045", &[])]
#[case(OrderType::Limit, true, "0.00046", &["0.00024", "0.00022"])]
fn test_split_respects_minimum_notional(
    #[case] kind: OrderType,
    #[case] reduce_only: bool,
    #[case] total: &str,
    #[case] expected: &[&str],
) {
    let mut instrument = crypto_perpetual_ethusdt();
    instrument.id = InstrumentId::from("BTC-PERP.LIGHTER");
    instrument.size_increment = Quantity::from("0.00001");
    instrument.size_precision = 5;
    instrument.min_quantity = Some(Quantity::from("0.00007"));
    instrument.min_notional = Some(Money::from("10 USDT"));
    let instrument_id = instrument.id;
    let fixture = SplitFixture::with_instrument(InstrumentAny::CryptoPerpetual(instrument));
    let bid = Price::from("44216.50");
    let ask = Price::from("46500.00");

    let quote = QuoteTick::new(
        instrument_id,
        bid,
        ask,
        Quantity::from("1"),
        Quantity::from("1"),
        0.into(),
        0.into(),
    );

    fixture.cache.borrow_mut().add_quote(quote).unwrap();

    let id = ClientOrderId::from(PRIMARY_ID);
    let order = OrderTestBuilder::new(kind)
        .instrument_id(instrument_id)
        .client_order_id(id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(total))
        .price(bid)
        .reduce_only(reduce_only)
        .exec_algorithm_id(ExecAlgorithmId::from(ALGORITHM_ID))
        .exec_spawn_id(id)
        .exec_algorithm_params([("max_child_qty".into(), "0.00024".into())].into())
        .build();

    fixture.submit(&order);
    if expected.is_empty() {
        assert_denied(&fixture, id, "minimum notional");
    } else {
        let submissions = fixture.submissions.borrow();
        let actual: Vec<_> = submissions
            .iter()
            .map(|cmd| cmd.order_init.quantity)
            .collect();
        assert_eq!(
            actual,
            expected
                .iter()
                .copied()
                .map(Quantity::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(submissions.last().unwrap().client_order_id, id);
    }
}

#[rstest]
#[case(OrderType::Limit, "0.0750", "0.0001", &["0.0493", "0.0257"])]
#[case(OrderType::Market, "0.0999", "0.0001", &["0.0493", "0.0388", "0.0118"])]
#[case(OrderType::Limit, "0.0999", "0.0494", &[])]
fn test_split_respects_maximum_notional(
    #[case] kind: OrderType,
    #[case] total: &str,
    #[case] minimum_qty: &str,
    #[case] expected: &[&str],
) {
    let mut instrument = crypto_perpetual_ethusdt();
    instrument.size_increment = Quantity::from("0.0001");
    instrument.size_precision = 4;
    instrument.min_quantity = Some(Quantity::from(minimum_qty));
    instrument.min_notional = Some(Money::from("23.45678912 USDT"));
    instrument.max_notional = Some(Money::from("98.76543219 USDT"));
    let price = Price::from("2000.00");

    let quote = QuoteTick::new(
        instrument.id,
        price,
        Price::from("2100.00"),
        Quantity::from("1"),
        Quantity::from("1"),
        0.into(),
        0.into(),
    );

    let fixture = SplitFixture::with_instrument(InstrumentAny::CryptoPerpetual(instrument));
    fixture.cache.borrow_mut().add_quote(quote).unwrap();
    let order = build_order(kind, total, Some("0.05"))
        .price(price)
        .display_qty(Quantity::from("0.0002"))
        .reduce_only(false)
        .build();
    let id = order.client_order_id();

    fixture.submit(&order);
    if expected.is_empty() {
        assert_denied(&fixture, id, "cannot be split");
    } else {
        let submissions = fixture.submissions.borrow();
        let actual: Vec<_> = submissions
            .iter()
            .map(|cmd| cmd.order_init.quantity)
            .collect();
        assert_eq!(
            actual,
            expected
                .iter()
                .copied()
                .map(Quantity::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(submissions.last().unwrap().client_order_id, id);
    }
}

#[rstest]
#[case(OrderType::Limit, TimeInForce::Gtc, true, "DERIVE", "0.20", &["0.10", "0.10"])]
#[case(OrderType::Limit, TimeInForce::Gtc, false, "DERIVE", "0.20", &["0.10", "0.10"])]
#[case(OrderType::Limit, TimeInForce::Ioc, false, "DERIVE", "0.20", &["0.11", "0.09"])]
#[case(OrderType::Market, TimeInForce::Ioc, false, "DERIVE", "0.20", &["0.11", "0.09"])]
#[case(OrderType::Limit, TimeInForce::Gtc, true, "DERIBIT", "0.20", &["0.11", "0.09"])]
#[case(OrderType::Limit, TimeInForce::Gtc, true, "DERIVE", "0.19", &[])]
#[case(OrderType::Limit, TimeInForce::Gtc, true, "DERIVE", "0.09", &["0.09"])]
fn test_split_respects_derive_resting_minimum(
    mut crypto_option_btc_deribit: CryptoOption,
    #[case] kind: OrderType,
    #[case] time_in_force: TimeInForce,
    #[case] post_only: bool,
    #[case] venue: &str,
    #[case] total: &str,
    #[case] expected: &[&str],
) {
    let instrument = &mut crypto_option_btc_deribit;
    instrument.id = InstrumentId::from(format!("ETH-20261225-1600-C.{venue}").as_str());
    instrument.size_increment = Quantity::from("0.01");
    instrument.size_precision = 2;
    instrument.min_quantity = None;
    instrument.min_notional = None;
    instrument.info = Some(Params::new(
        [("minimum_amount".to_string(), serde_json::json!("0.10"))].into(),
    ));
    let id = ClientOrderId::from(PRIMARY_ID);
    let order = OrderTestBuilder::new(kind)
        .instrument_id(instrument.id)
        .client_order_id(id)
        .quantity(Quantity::from(total))
        .price(Price::from("4.90"))
        .post_only(post_only)
        .time_in_force(time_in_force)
        .exec_algorithm_id(ExecAlgorithmId::from(ALGORITHM_ID))
        .exec_spawn_id(id)
        .exec_algorithm_params([("max_child_qty".into(), "0.11".into())].into())
        .build();
    let fixture =
        SplitFixture::with_instrument(InstrumentAny::CryptoOption(crypto_option_btc_deribit));

    fixture.submit(&order);
    if expected.is_empty() {
        assert_denied(&fixture, id, "with minimum 0.10 and cap 0.11");
    } else {
        let submissions = fixture.submissions.borrow();
        let actual: Vec<_> = submissions
            .iter()
            .map(|cmd| cmd.order_init.quantity)
            .collect();
        assert_eq!(
            actual,
            expected
                .iter()
                .copied()
                .map(Quantity::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(submissions.last().unwrap().client_order_id, id);
    }
}

#[rstest]
#[case("wrong", "must be a positive quantity")]
#[case("9.9999999999999999999999999999e-1", "must be a positive quantity")]
#[case("-1", "must be a positive quantity")]
#[case("0", "must be a positive quantity")]
#[case("0.1", "below size increment")]
fn test_split_denies_invalid_override(#[case] cap: &str, #[case] reason: &str) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let original = build_order(OrderType::Market, "2500", Some(cap)).build();
    fixture.submit(&original);

    assert_denied(&fixture, original.client_order_id(), reason);
}

#[rstest]
#[case(
    "0.25",
    Some("0.5"),
    Some("1"),
    "1.10",
    "not aligned to size increment"
)]
#[case(
    "0.25",
    Some("0.5"),
    Some("1"),
    "1.000",
    "QUANTITY_PRECISION_EXCEEDS_MAXIMUM"
)]
#[case("1", Some("900"), Some("1000"), "1500", "cannot be split")]
#[case("1", Some("900"), Some("1000"), "800", "cannot be split")]
#[case("1", Some("1"), None, "2500", "set max_child_qty")]
#[case("1", Some("1"), Some("0"), "2500", "maximum quantity must be positive")]
fn test_split_denies_impossible_quantity(
    #[case] increment: &str,
    #[case] min: Option<&str>,
    #[case] max: Option<&str>,
    #[case] quantity: &str,
    #[case] reason: &str,
) {
    let fixture = SplitFixture::new(increment, min, max);
    let original = build_order(OrderType::Limit, quantity, None).build();
    fixture.submit(&original);

    assert_denied(&fixture, original.client_order_id(), reason);
}

fn assert_denied(fixture: &SplitFixture, id: ClientOrderId, reason: &str) {
    let order = fixture.order(id);
    assert_eq!(order.status(), OrderStatus::Denied);

    let OrderEventAny::Denied(event) = order.last_event() else {
        panic!("expected OrderDenied");
    };

    assert!(event.reason.as_str().contains(reason), "{}", event.reason);
    assert_eq!(fixture.submissions.borrow().len(), 0);
    assert_eq!(fixture.cache.borrow().orders_for_exec_spawn(&id).len(), 1);
}

#[rstest]
#[case(OrderType::StopMarket, "UNSUPPORTED_ORDER_TYPE")]
#[case(OrderType::Market, "standalone primary")]
#[case(OrderType::Limit, "standalone primary")]
#[case(OrderType::Market, "requires quantity in instrument units")]
#[case(OrderType::Limit, "requires a released emulated order")]
#[case(OrderType::Market, "cannot split a fill-or-kill order")]
#[case(OrderType::Limit, "cannot be split")]
fn test_split_denies_incompatible_orders(#[case] kind: OrderType, #[case] reason: &str) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let mut builder = build_order(kind, "2500", None);

    match reason {
        "UNSUPPORTED_ORDER_TYPE" => {
            builder
                .trigger_type(TriggerType::LastPrice)
                .trigger_price(Price::from("1700"));
        }
        "standalone primary" if kind == OrderType::Market => {
            builder
                .contingency_type(ContingencyType::Oto)
                .linked_order_ids(vec![ClientOrderId::from("O-CONTINGENT")]);
        }
        "standalone primary" => {
            builder.order_list_id(OrderListId::from("OL-1"));
        }
        "requires quantity in instrument units" => {
            builder.quote_quantity(true);
        }
        "requires a released emulated order" => {
            builder.emulation_trigger(TriggerType::BidAsk);
        }
        "cannot split a fill-or-kill order" => {
            builder.time_in_force(TimeInForce::Fok);
        }
        "cannot be split" => {
            builder.display_qty(Quantity::from("1001"));
        }
        _ => panic!("unexpected denial case"),
    }

    let original = builder.build();
    fixture.submit(&original);

    assert_denied(&fixture, original.client_order_id(), reason);
}

#[rstest]
fn test_split_denies_order_list_before_any_submission() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let first = build_order(OrderType::Market, "2500", None).build();
    let second_id = ClientOrderId::from("O-SECOND");
    let second = build_order(OrderType::Limit, "1800", None)
        .client_order_id(second_id)
        .exec_spawn_id(second_id)
        .build();
    let orders = [first, second];

    let order_list = OrderList::new(
        OrderListId::from("OL-1"),
        orders[0].instrument_id(),
        orders[0].strategy_id(),
        orders.iter().map(OrderAny::client_order_id).collect(),
        4.into(),
    );

    for order in &orders {
        fixture.cache_order(order);
    }

    let command = SubmitOrderList::new(
        orders[0].trader_id(),
        None,
        orders[0].strategy_id(),
        order_list,
        orders.iter().map(OrderInitialized::from).collect(),
        orders[0].exec_algorithm_id(),
        None,
        None,
        UUID4::new(),
        4.into(),
        None,
        None,
    );

    msgbus::send_any(ENDPOINT.into(), &TradingCommand::SubmitOrderList(command));

    for order in &orders {
        assert_denied(
            &fixture,
            order.client_order_id(),
            "order lists are unsupported",
        );
    }
}

#[rstest]
fn test_split_reentrant_resubmission_cannot_dispatch_a_stale_plan() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let original = build_order(OrderType::Market, "2500", None).build();
    let command = fixture.cache_order(&original);
    let topic = format!("events.order.{}", original.strategy_id());
    msgbus::subscribe_order_events(
        topic.into(),
        TypedHandler::from({
            let cache = fixture.cache.clone();
            let original = original.clone();
            let command = command.clone();
            let resubmitted = Cell::new(false);
            move |event: &OrderEventAny| {
                if matches!(event, OrderEventAny::Updated(_))
                    && event.client_order_id() == original.client_order_id()
                    && !resubmitted.replace(true)
                {
                    cache
                        .borrow_mut()
                        .add_order(
                            original.clone(),
                            command.position_id,
                            command.client_id,
                            true,
                        )
                        .unwrap();
                    msgbus::send_any(
                        ENDPOINT.into(),
                        &TradingCommand::SubmitOrder(command.clone()),
                    );
                }
            }
        }),
        None,
    );

    msgbus::send_any(ENDPOINT.into(), &TradingCommand::SubmitOrder(command));

    assert_denied(
        &fixture,
        original.client_order_id(),
        "primary changed during child dispatch",
    );
    assert_eq!(
        fixture.order(original.client_order_id()).quantity(),
        Quantity::from("2500")
    );
}

#[rstest]
#[case(Quantity::from("2500"), "1", 3)]
#[case(Quantity::from("0.1") * Quantity::from("0.1"), "0.01", 1)]
fn test_split_resubmission_preserves_plan_params(
    #[case] quantity: Quantity,
    #[case] increment: &str,
    #[case] slices: usize,
    #[values(false, true)] has_params: bool,
) {
    let fixture = SplitFixture::new(increment, Some(increment), Some("1000"));
    let original = build_order(OrderType::Market, "1", None)
        .quantity(quantity)
        .build();
    let mut command = fixture.cache_order(&original);
    if !has_params {
        command.params = None;
    }

    let expected_params = command.params.clone();
    let primary_id = original.client_order_id();
    let mut duplicate = command.clone();
    duplicate.command_id = UUID4::new();
    duplicate.params = Some(Params::new(
        [("route".to_string(), serde_json::json!("duplicate"))].into(),
    ));
    let topic = format!("events.order.{}", original.strategy_id());
    msgbus::subscribe_order_events(
        topic.into(),
        TypedHandler::from({
            let resubmitted = Cell::new(false);
            move |event: &OrderEventAny| {
                if matches!(event, OrderEventAny::Updated(_))
                    && event.client_order_id() == primary_id
                    && !resubmitted.replace(true)
                {
                    msgbus::send_any(
                        ENDPOINT.into(),
                        &TradingCommand::SubmitOrder(duplicate.clone()),
                    );
                }
            }
        }),
        None,
    );

    msgbus::send_any(ENDPOINT.into(), &TradingCommand::SubmitOrder(command));

    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), slices);
    assert_eq!(submissions.last().unwrap().client_order_id, primary_id);

    for command in submissions.iter() {
        assert_eq!(command.params, expected_params);
    }

    assert_eq!(fixture.submit_params(primary_id), None);
}

#[rstest]
#[case("O-PRIMARY-E1", 0, "2500")]
#[case("O-PRIMARY-E2", 1, "1500")]
fn test_split_denies_existing_child_id_without_replacing_order(
    #[case] collision: &str,
    #[case] submitted: usize,
    #[case] remainder: &str,
    #[values(false, true)] during_reduction: bool,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let child_id = ClientOrderId::from(collision);
    let existing = build_order(OrderType::Limit, "750", None)
        .client_order_id(child_id)
        .exec_spawn_id(child_id)
        .build();
    let primary = build_order(OrderType::Market, "2500", None).build();

    if during_reduction {
        let topic = format!("events.order.{}", primary.strategy_id());
        msgbus::subscribe_order_events(
            topic.into(),
            TypedHandler::from({
                let cache = fixture.cache.clone();
                let existing = existing.clone();
                let updates = Cell::new(0);
                move |event: &OrderEventAny| {
                    if matches!(event, OrderEventAny::Updated(_)) {
                        let count = updates.get();
                        updates.set(count + 1);

                        if count == submitted {
                            cache
                                .borrow_mut()
                                .add_order(existing.clone(), None, None, false)
                                .unwrap();
                        }
                    }
                }
            }),
            None,
        );
    } else {
        fixture.cache_order(&existing);
    }

    fixture.submit(&primary);

    let cached = fixture.order(primary.client_order_id());

    let OrderEventAny::Denied(event) = cached.last_event() else {
        panic!("expected OrderDenied");
    };

    let reason = format!("child order ID {child_id} already exists");
    assert!(event.reason.as_str().contains(&reason));
    assert_eq!(cached.status(), OrderStatus::Denied);
    let updates = submitted + if during_reduction { 2 } else { 0 };
    assert_eq!(cached.event_count(), updates + 2);
    assert_eq!(cached.quantity(), Quantity::from(remainder));
    assert_eq!(cached.leaves_qty(), Quantity::from(remainder));
    assert_eq!(fixture.submissions.borrow().len(), submitted);
    assert_eq!(
        fixture
            .cache
            .borrow()
            .orders_for_exec_spawn(&primary.client_order_id())
            .len(),
        submitted + 1
    );
    assert_eq!(fixture.order(child_id).events(), existing.events());
}

#[rstest]
fn test_split_preserves_primary_when_external_client_owns_uncached_child_id() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let child_id = ClientOrderId::from("O-PRIMARY-E1");
    fixture
        .cache
        .borrow_mut()
        .mark_orders_dispatched([child_id]);
    let order = build_order(OrderType::Market, "2500", None).build();

    fixture.submit(&order);

    assert_denied(
        &fixture,
        order.client_order_id(),
        "child order ID O-PRIMARY-E1 already exists",
    );
    assert_eq!(
        fixture.order(order.client_order_id()).quantity(),
        order.quantity()
    );
    assert!(!fixture.cache.borrow().order_exists(&child_id));
    assert!(fixture.cache.borrow().is_order_dispatched(&child_id));
}

#[rstest]
#[case(OrderType::StopMarket, OrderType::Market)]
#[case(OrderType::StopLimit, OrderType::Limit)]
fn test_split_routes_released_emulated_stop(
    #[case] stop_type: OrderType,
    #[case] released_type: OrderType,
    #[values(false, true)] queued: bool,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));

    let emulator = Rc::new(RefCell::new(OrderEmulator::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        fixture.cache.clone(),
    )));

    OrderEmulator::register_msgbus_handlers(&emulator);
    let _queued = queued.then(QueuedCallbackScope::enter);
    let stop = build_order(stop_type, "2500", None)
        .trigger_type(TriggerType::BidAsk)
        .trigger_price(Price::from("1700.00"))
        .price(Price::from("1699.00"))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let command = fixture.cache_order(&stop);
    msgbus::send_trading_command(
        MessagingSwitchboard::order_emulator_execute(),
        TradingCommand::SubmitOrder(command.clone()),
    );
    assert_eq!(
        fixture.order(stop.client_order_id()).status(),
        OrderStatus::Emulated
    );
    assert!(fixture.submissions.borrow().is_empty());

    emulator.borrow_mut().on_quote_tick(QuoteTick::new(
        stop.instrument_id(),
        Price::from("1698.00"),
        Price::from("1698.50"),
        Quantity::from("3000"),
        Quantity::from("4000"),
        1.into(),
        2.into(),
    ));
    assert_eq!(drain_callbacks(32), Ok(false));

    let submissions = fixture.submissions.borrow();
    assert_eq!(
        submissions
            .iter()
            .map(|cmd| (
                cmd.client_order_id,
                cmd.order_init.order_type,
                cmd.order_init.quantity,
                cmd.order_init.emulation_trigger,
                cmd.client_id,
                cmd.position_id,
            ))
            .collect::<Vec<_>>(),
        [
            ("O-PRIMARY-E1", "1000"),
            ("O-PRIMARY-E2", "1000"),
            (PRIMARY_ID, "500"),
        ]
        .map(|(id, qty)| (
            ClientOrderId::from(id),
            released_type,
            Quantity::from(qty),
            None,
            command.client_id,
            command.position_id,
        ))
    );
    assert_eq!(
        fixture.order(stop.client_order_id()).status(),
        OrderStatus::Released
    );
}

fn retry_order(total: &str, retries: &str, elapsed: &str) -> OrderAny {
    build_order(OrderType::Market, total, None)
        .exec_algorithm_params(
            [
                ("max_retries".into(), retries.into()),
                ("retry_delay_secs".into(), "1".into()),
                ("retry_max_elapsed_secs".into(), elapsed.into()),
            ]
            .into(),
        )
        .build()
}

#[rstest]
fn test_split_pacing_after_initialization(#[values(false, true)] retries: bool) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let mut params = IndexMap::from([("min_interval_secs".into(), "0.1".into())]);
    if retries {
        params.insert("max_retries".into(), "1".into());
        params.insert("retry_delay_secs".into(), "1".into());
        params.insert("retry_max_elapsed_secs".into(), "3".into());
    }

    let order = build_order(OrderType::Market, "1500", None)
        .exec_algorithm_params(params)
        .build();
    let clock = fixture.clock.clone();
    let child_id = ClientOrderId::from("O-PRIMARY-E1");
    msgbus::subscribe_order_events(
        get_event_order_topic(order.strategy_id()).into(),
        TypedHandler::from(move |event: &OrderEventAny| {
            if matches!(event, OrderEventAny::Initialized(_)) && event.client_order_id() == child_id
            {
                clock.borrow_mut().advance_time(75_000_000.into(), true);
            }
        }),
        None,
    );

    let command = fixture.cache_order(&order);
    let submit_command_id = command.command_id;
    msgbus::send_any(ENDPOINT.into(), &TradingCommand::SubmitOrder(command));
    deliver_slice_event(
        &fixture.cache,
        &fixture.order(child_id),
        OrderStatus::Submitted,
        VenueOrderId::from("V1"),
        0,
    );
    fixture.advance(174_999_999);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    fixture.advance(175_000_000);
    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), 2);
    assert_eq!(submissions[0].causation_id, Some(submit_command_id));
    assert_eq!(submissions[1].client_order_id, order.client_order_id());
    assert_eq!(submissions[1].causation_id, Some(submit_command_id));
    assert_eq!(submissions[1].ts_init.as_u64(), 175_000_000);
}

#[rstest]
fn test_split_pacing_from_actual_dispatch() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = build_order(OrderType::Market, "2500", None)
        .exec_algorithm_params([("min_interval_secs".into(), "0.5".into())].into())
        .build();
    fixture.submit(&order);
    fixture.advance(499_999_999);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    fixture.advance(700_000_000);
    fixture.advance(1_199_999_999);
    assert_eq!(fixture.submissions.borrow().len(), 2);
    fixture.advance(1_200_000_000);
    let submissions = fixture.submissions.borrow();

    let actual: Vec<_> = submissions
        .iter()
        .map(|cmd| {
            (
                cmd.client_order_id.as_str().to_string(),
                cmd.order_init.quantity,
                cmd.ts_init.as_u64(),
            )
        })
        .collect();

    assert_eq!(
        actual,
        vec![
            ("O-PRIMARY-E1".to_string(), Quantity::from("1000"), 0),
            (
                "O-PRIMARY-E2".to_string(),
                Quantity::from("1000"),
                700_000_000
            ),
            (PRIMARY_ID.to_string(), Quantity::from("500"), 1_200_000_000),
        ]
    );
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_split_retries_only_child_then_submits_primary(#[values(false, true)] queued: bool) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let order = retry_order("1500", "2", "4");
    let id = order.client_order_id();
    fixture.submit(&order);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    assert_eq!(fixture.order(id).quantity(), Quantity::from("1500"));
    fixture.advance(999_999_999);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    fixture.advance(1_000_000_000);
    let attempts = fixture.submissions.borrow().clone();
    assert_eq!(attempts.len(), 2);
    let retry = &attempts[1];
    assert_eq!(retry.client_order_id, ClientOrderId::from("O-PRIMARY-E2"));
    assert_eq!(retry.order_init.exec_spawn_id, Some(id));
    assert_eq!(retry.order_init.quantity, Quantity::from("1000"));
    assert_eq!(retry.position_id, attempts[0].position_id);
    assert_eq!(retry.client_id, attempts[0].client_id);
    assert_eq!(retry.params, attempts[0].params);
    assert_ne!(retry.command_id, attempts[0].command_id);
    assert_eq!(fixture.order(id).quantity(), Quantity::from("500"));
    let child = fixture.order(retry.client_order_id);
    deliver_slice_event(
        &fixture.cache,
        &child,
        OrderStatus::Submitted,
        VenueOrderId::from("V1"),
        0,
    );
    assert_eq!(drain_callbacks(32), Ok(false));
    fixture.advance(1_000_000_001);
    let primary = fixture.submissions.borrow().last().unwrap().clone();
    assert_eq!(primary.client_order_id, id);
    assert_eq!(primary.order_init.quantity, Quantity::from("500"));
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    fixture.advance(10_000_000_000);
    assert_eq!(fixture.submissions.borrow().len(), 3);
    assert_eq!(
        fixture.order(id).last_event().message().unwrap().as_str(),
        "RATE_LIMIT_EXCEEDED"
    );
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
fn test_split_retry_deadline_spans_children() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = build_order(OrderType::Market, "2500", None)
        .exec_algorithm_params(
            [
                ("min_interval_secs".into(), "2".into()),
                ("max_retries".into(), "1".into()),
                ("retry_delay_secs".into(), "1".into()),
                ("retry_max_elapsed_secs".into(), "5".into()),
            ]
            .into(),
        )
        .build();
    let id = order.client_order_id();
    fixture.submit(&order);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    fixture.advance(1_999_999_999);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    fixture.advance(2_000_000_000);
    assert_eq!(fixture.submissions.borrow().len(), 2);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    let retry = fixture.order(ClientOrderId::from("O-PRIMARY-E2"));
    deliver_slice_event(
        &fixture.cache,
        &retry,
        OrderStatus::Submitted,
        VenueOrderId::from("V2"),
        0,
    );
    fixture.advance(4_000_000_000);
    assert_eq!(fixture.submissions.borrow().len(), 3);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    fixture.advance(4_999_999_999);
    assert_eq!(fixture.order(id).status(), OrderStatus::Initialized);
    fixture.advance(5_000_000_000);
    let primary = fixture.order(id);
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from("1500"));
    assert_eq!(
        primary.last_event().message().unwrap().as_str(),
        "RATE_LIMIT_RETRY_EXHAUSTED"
    );
    assert_eq!(fixture.submissions.borrow().len(), 3);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
}

#[rstest]
#[case("1", "5", true)]
#[case("2", "1", false)]
fn test_split_retry_exhaustion(
    #[case] retries: &str,
    #[case] elapsed: &str,
    #[case] by_count: bool,
    #[values(false, true)] queued: bool,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let order = retry_order("2500", retries, elapsed);
    let id = order.client_order_id();
    fixture.submit(&order);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    fixture.advance(999_999_999);
    assert_eq!(fixture.order(id).status(), OrderStatus::Initialized);
    fixture.advance(1_000_000_000);

    if by_count {
        fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    }

    fixture.advance(10_000_000_000);
    let primary = fixture.order(id);
    assert_eq!(
        fixture.submissions.borrow().len(),
        if by_count { 2 } else { 1 }
    );
    assert_eq!(primary.quantity(), Quantity::from("2500"));
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(
        primary.last_event().message().unwrap().as_str(),
        "RATE_LIMIT_RETRY_EXHAUSTED"
    );
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
#[case("500", "RATE_LIMIT_EXCEEDED", true)]
#[case("1500", "RATE_LIMIT_EXCEEDED", false)]
#[case("1500", "TRADING_HALTED", true)]
fn test_split_unretryable_denial(
    #[case] total: &str,
    #[case] reason: &str,
    #[case] correlated: bool,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order(total, "1", "2");
    fixture.submit(&order);
    let attempt = fixture.submissions.borrow()[0].client_order_id;
    fixture.deny_last(reason, correlated);
    fixture.advance(3_000_000_000);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(
        fixture
            .order(attempt)
            .last_event()
            .message()
            .unwrap()
            .as_str(),
        reason
    );
    assert_eq!(
        fixture.order(order.client_order_id()).status(),
        OrderStatus::Denied
    );
}

#[rstest]
fn test_split_early_alert_keeps_retry_scheduled() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    let events = fixture
        .clock
        .borrow_mut()
        .advance_time(1_000_000_000.into(), false);
    assert_eq!(events.len(), 1);
    fixture.deliver(&events[0]);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    fixture.advance(1_000_000_000);
    assert_eq!(fixture.submissions.borrow().len(), 2);
}

#[rstest]
#[case::stop(OrderStatus::Denied)]
#[case::cancel(OrderStatus::Canceled)]
fn test_split_queued_denial_before_primary_close(#[case] terminal: OrderStatus) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let _queued = QueuedCallbackScope::enter();
    fixture.apply_denial("RATE_LIMIT_EXCEEDED", true);
    assert_eq!(fixture.order(id).quantity(), Quantity::from("500"));

    if terminal == OrderStatus::Canceled {
        cancel_primary(&order);
    } else {
        let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
        entry.step(Component::stop).unwrap().unwrap();
    }

    assert_eq!(drain_callbacks(32), Ok(false));

    let primary = fixture.order(id);
    assert_eq!(primary.status(), terminal);
    assert_eq!(primary.quantity(), order.quantity());
    assert_eq!(fixture.submit_params(id), None);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submissions.borrow().len(), 1);
}

#[rstest]
#[case::rejected("1500", 0, "1500", OrderStatus::Rejected)]
#[case::canceled("1500", 0, "1500", OrderStatus::Canceled)]
#[case::expired("1500", 0, "1500", OrderStatus::Expired)]
#[case::partial_cancel("2500", 350, "2150", OrderStatus::Canceled)]
#[case::partial_expiry("2500", 350, "2150", OrderStatus::Expired)]
fn test_split_queued_close_before_paced_dispatch(
    #[case] total: &str,
    #[case] filled: u32,
    #[case] remaining: &str,
    #[case] terminal: OrderStatus,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = build_order(OrderType::Limit, total, None)
        .exec_algorithm_params([("min_interval_secs".into(), "0.1".into())].into())
        .build();
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let venue = VenueOrderId::from("V1");
    deliver_slice_event(
        &fixture.cache,
        &fixture.order(child),
        OrderStatus::Submitted,
        venue,
        0,
    );

    if terminal != OrderStatus::Rejected {
        deliver_slice_event(
            &fixture.cache,
            &fixture.order(child),
            OrderStatus::Accepted,
            venue,
            0,
        );
    }

    if filled > 0 {
        deliver_slice_event(
            &fixture.cache,
            &fixture.order(child),
            OrderStatus::PartiallyFilled,
            venue,
            filled,
        );
    }

    let _queued = QueuedCallbackScope::enter();
    deliver_slice_event(&fixture.cache, &fixture.order(child), terminal, venue, 0);
    fixture.advance(100_000_000);

    let primary = fixture.order(id);
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from(remaining));
    assert_eq!(fixture.order(child).filled_qty(), Quantity::from(filled));
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
fn test_split_queued_sibling_close_after_restoration() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("2500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let first = ClientOrderId::from("O-PRIMARY-E1");
    let second = ClientOrderId::from("O-PRIMARY-E2");
    let v1 = VenueOrderId::from("V1");
    let v2 = VenueOrderId::from("V2");
    for (child, venue) in [(first, v1), (second, v2)] {
        for status in [OrderStatus::Submitted, OrderStatus::Accepted] {
            deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, 0);
        }

        if child == first {
            fixture.advance(1);
        }
    }

    deliver_slice_event(
        &fixture.cache,
        &fixture.order(first),
        OrderStatus::Canceled,
        v1,
        0,
    );
    assert_eq!(fixture.order(id).quantity(), Quantity::from("1500"));
    let _queued = QueuedCallbackScope::enter();
    deliver_slice_event(
        &fixture.cache,
        &fixture.order(second),
        OrderStatus::Canceled,
        v2,
        0,
    );
    fixture.advance(2);

    let primary = fixture.order(id);
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), order.quantity());
    assert_eq!(fixture.submissions.borrow().len(), 2);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
#[case::partial(350, false, "1150")]
#[case::full(1000, false, "500")]
#[case::voided(350, true, "1500")]
fn test_split_queued_fill_after_cancel_before_stop(
    #[case] filled: u32,
    #[case] voided: bool,
    #[case] remaining: &str,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let venue = VenueOrderId::from("V1");
    for status in [
        OrderStatus::Submitted,
        OrderStatus::Accepted,
        OrderStatus::Canceled,
    ] {
        deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, 0);
    }

    assert_eq!(fixture.order(id).quantity(), order.quantity());

    let _queued = (!voided).then(QueuedCallbackScope::enter);
    deliver_slice_event(
        &fixture.cache,
        &fixture.order(child),
        OrderStatus::Filled,
        venue,
        filled,
    );
    let _queued_void = voided.then(QueuedCallbackScope::enter);

    if voided {
        assert_eq!(fixture.order(id).quantity(), Quantity::from("1150"));
        deliver_slice_event(
            &fixture.cache,
            &fixture.order(child),
            OrderStatus::Voided,
            venue,
            filled,
        );
    }

    let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
    entry.step(Component::stop).unwrap().unwrap();
    assert_eq!(drain_callbacks(32), Ok(false));

    let primary = fixture.order(id);
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from(remaining));
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
#[case::terminal(1000, OrderStatus::Filled, OrderStatus::Voided, 0, 1500)]
#[case::working(350, OrderStatus::PartiallyFilled, OrderStatus::Accepted, 650, 850)]
fn test_split_fill_void_before_dispatch(
    #[case] filled: u32,
    #[case] before: OrderStatus,
    #[case] after: OrderStatus,
    #[case] leaves: u32,
    #[case] remaining: u32,
    #[values(false, true)] queued: bool,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let venue = VenueOrderId::from("V1");
    for status in [OrderStatus::Submitted, OrderStatus::Accepted, before] {
        deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, filled);
    }

    assert_eq!(fixture.order(child).status(), before);
    let _queued = queued.then(QueuedCallbackScope::enter);
    deliver_slice_event(
        &fixture.cache,
        &fixture.order(child),
        OrderStatus::Voided,
        venue,
        filled,
    );
    assert_eq!(fixture.order(child).status(), after);
    assert_eq!(fixture.order(child).leaves_qty(), Quantity::from(leaves));
    fixture.advance(1);

    let primary = fixture.order(id);
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from(remaining));
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
#[case::void("1500", 1, "850")]
#[case::void_and_canceled_sibling("2500", 2, "1850")]
fn test_split_cancel_during_fill_void_restoration(
    #[case] total: &str,
    #[case] submissions: usize,
    #[case] remaining: &str,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order(total, "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();

    if submissions == 2 {
        let first = fixture.submissions.borrow()[0].client_order_id;

        for status in [OrderStatus::Submitted, OrderStatus::Accepted] {
            deliver_slice_event(
                &fixture.cache,
                &fixture.order(first),
                status,
                VenueOrderId::from("V0"),
                0,
            );
        }

        fixture.advance(1);
    }

    let child = fixture.submissions.borrow()[submissions - 1].client_order_id;
    let venue = VenueOrderId::from("V1");
    for status in [
        OrderStatus::Submitted,
        OrderStatus::Accepted,
        OrderStatus::PartiallyFilled,
        OrderStatus::Voided,
    ] {
        deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, 350);
    }

    let canceled = Rc::new(Cell::new(false));
    msgbus::subscribe_order_events(
        get_event_order_topic(order.strategy_id()).into(),
        TypedHandler::from({
            let order = order.clone();
            let canceled = canceled.clone();
            move |event: &OrderEventAny| {
                if matches!(event, OrderEventAny::Canceled(_)) && event.client_order_id() != id {
                    cancel_primary(&order);
                }

                if matches!(event, OrderEventAny::Updated(_))
                    && event.client_order_id() == id
                    && !canceled.replace(true)
                {
                    cancel_primary(&order);
                }
            }
        }),
        Some(100),
    );

    if submissions == 2 {
        let first = fixture.submissions.borrow()[0].client_order_id;
        deliver_slice_event(
            &fixture.cache,
            &fixture.order(first),
            OrderStatus::Canceled,
            VenueOrderId::from("V0"),
            0,
        );
    } else {
        cancel_primary(&order);
    }

    fixture.advance(2);

    let primary = fixture.order(id);
    assert!(canceled.get());
    assert_eq!(primary.status(), OrderStatus::Canceled);
    assert_eq!(primary.quantity(), Quantity::from(remaining));
    assert_eq!(fixture.order(child).leaves_qty(), Quantity::from("650"));
    assert_eq!(fixture.submissions.borrow().len(), submissions);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
#[case::late_fill(OrderStatus::Canceled, OrderStatus::PartiallyFilled, 350, 1150)]
#[case::cancel_after_void(OrderStatus::Voided, OrderStatus::Canceled, 0, 1500)]
#[case::increase_void(OrderStatus::Voided, OrderStatus::Voided, 0, 1000)]
#[case::reopen_void(OrderStatus::Voided, OrderStatus::Accepted, 0, 500)]
fn test_split_child_event_during_primary_close(
    #[case] trigger: OrderStatus,
    #[case] outcome: OrderStatus,
    #[case] filled: u32,
    #[case] remaining: u32,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let venue = VenueOrderId::from("V1");
    for status in [OrderStatus::Submitted, OrderStatus::Accepted] {
        deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, 0);
    }

    if trigger == OrderStatus::Voided {
        deliver_slice_event(
            &fixture.cache,
            &fixture.order(child),
            OrderStatus::PartiallyFilled,
            venue,
            if outcome == OrderStatus::Canceled {
                350
            } else {
                500
            },
        );
    }

    msgbus::subscribe_order_events(
        get_event_order_topic(order.strategy_id()).into(),
        TypedHandler::from({
            let cache = fixture.cache.clone();
            let delivered = Cell::new(false);
            move |event: &OrderEventAny| {
                if !delivered.get()
                    && event.client_order_id() == child
                    && matches!(
                        (trigger, event),
                        (OrderStatus::Canceled, OrderEventAny::Canceled(_))
                            | (OrderStatus::Voided, OrderEventAny::FillVoided(_))
                    )
                {
                    cancel_primary(&order);
                }

                if matches!(event, OrderEventAny::Updated(_))
                    && event.client_order_id() == id
                    && !delivered.replace(true)
                {
                    let current = cache.borrow().order_owned(&child).unwrap();
                    if let OrderEventAny::FillVoided(mut voided) = current.last_event().clone()
                        && outcome != OrderStatus::Canceled
                    {
                        voided.event_id = UUID4::new();
                        voided.voided_qty = Quantity::from("500");
                        voided.is_reopened = outcome == OrderStatus::Accepted;
                        apply_event(&cache, &OrderEventAny::FillVoided(voided));
                    } else {
                        deliver_slice_event(&cache, &current, outcome, venue, filled);
                    }
                }
            }
        }),
        Some(100),
    );

    deliver_slice_event(&fixture.cache, &fixture.order(child), trigger, venue, 350);
    fixture.advance(1);

    let primary = fixture.order(id);
    assert_eq!(fixture.order(child).filled_qty(), Quantity::from(filled));
    assert_eq!(primary.status(), OrderStatus::Canceled);
    assert_eq!(primary.quantity(), Quantity::from(remaining));
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
#[case::inline_fill(false, OrderStatus::Denied)]
#[case::id_collision(true, OrderStatus::Denied)]
#[case::inline_cancel(false, OrderStatus::Canceled)]
fn test_split_terminal_void_during_dispatch(#[case] collision: bool, #[case] status: OrderStatus) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("2500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let venue = VenueOrderId::from("V1");
    for status in [OrderStatus::Submitted, OrderStatus::Accepted] {
        deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, 0);
    }

    let cache = fixture.cache.clone();

    let fill_and_void = move || {
        for status in [OrderStatus::Filled, OrderStatus::Voided] {
            let current = cache.borrow().order_owned(&child).unwrap();
            deliver_slice_event(&cache, &current, status, venue, 1000);
        }
    };

    if collision {
        fill_and_void();
        let next = ClientOrderId::from("O-PRIMARY-E2");
        let existing = build_order(OrderType::Limit, "750", None)
            .client_order_id(next)
            .exec_spawn_id(next)
            .build();
        fixture.cache_order(&existing);
    } else {
        let order = order.clone();
        msgbus::subscribe_order_events(
            get_event_order_topic(order.strategy_id()).into(),
            TypedHandler::from(move |event: &OrderEventAny| {
                if let OrderEventAny::Updated(update) = event
                    && update.client_order_id == id
                    && update.quantity == Quantity::from("500")
                {
                    fill_and_void();

                    if status == OrderStatus::Canceled {
                        cancel_primary(&order);
                    }
                }
            }),
            None,
        );
    }

    fixture.advance(1);

    let primary = fixture.order(id);
    assert_eq!(fixture.order(child).status(), OrderStatus::Voided);
    assert_eq!(primary.status(), status);
    assert_eq!(primary.quantity(), order.quantity());
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
fn test_split_late_fill_during_shutdown(#[values(false, true)] queued: bool) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let venue = VenueOrderId::from("V1");
    for status in [OrderStatus::Submitted, OrderStatus::Accepted] {
        deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, 0);
    }

    let cache = fixture.cache.clone();
    msgbus::subscribe_order_events(
        get_event_order_topic(order.strategy_id()).into(),
        TypedHandler::from(move |event: &OrderEventAny| {
            if matches!(event, OrderEventAny::Canceled(_)) && event.client_order_id() == child {
                let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
                entry.step(Component::stop).unwrap().unwrap();
            }

            if let OrderEventAny::Updated(update) = event
                && update.client_order_id == id
                && update.quantity == Quantity::from("1500")
            {
                let canceled = cache.borrow().order_owned(&child).unwrap();
                deliver_slice_event(&cache, &canceled, OrderStatus::PartiallyFilled, venue, 350);
            }
        }),
        Some(100),
    );

    let _queued = queued.then(QueuedCallbackScope::enter);
    deliver_slice_event(
        &fixture.cache,
        &fixture.order(child),
        OrderStatus::Canceled,
        venue,
        0,
    );
    fixture.advance(1);

    let primary = fixture.order(id);
    assert_eq!(fixture.order(child).filled_qty(), Quantity::from("350"));
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from("1150"));
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
fn test_split_nested_fill_void_reopenings() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let venue = VenueOrderId::from("V1");
    for status in [
        OrderStatus::Submitted,
        OrderStatus::Accepted,
        OrderStatus::PartiallyFilled,
    ] {
        deliver_slice_event(&fixture.cache, &fixture.order(child), status, venue, 200);
    }

    let OrderEventAny::Filled(mut second) = fixture.order(child).last_event().clone() else {
        unreachable!()
    };

    second.trade_id = TradeId::from("T2");
    second.event_id = UUID4::new();
    second.last_qty = Quantity::from("150");
    apply_event(&fixture.cache, &OrderEventAny::Filled(second));

    deliver_slice_event(
        &fixture.cache,
        &fixture.order(child),
        OrderStatus::Voided,
        venue,
        200,
    );

    let OrderEventAny::FillVoided(first) = fixture.order(child).last_event().clone() else {
        unreachable!()
    };

    let mut second = first.clone();
    second.trade_id = TradeId::from("T2");
    second.event_id = UUID4::new();
    second.voided_qty = Quantity::from("150");
    apply_event(&fixture.cache, &OrderEventAny::FillVoided(second.clone()));

    let cache = fixture.cache.clone();
    let corrections = RefCell::new(vec![second, first]);
    msgbus::subscribe_order_events(
        get_event_order_topic(order.strategy_id()).into(),
        TypedHandler::from(move |event: &OrderEventAny| {
            if let OrderEventAny::Updated(update) = event
                && update.client_order_id == id
            {
                let Some(mut correction) = corrections.borrow_mut().pop() else {
                    return;
                };

                correction.event_id = UUID4::new();
                correction.is_reopened = true;
                apply_event(&cache, &OrderEventAny::FillVoided(correction));
            }
        }),
        Some(100),
    );

    cancel_primary(&order);
    fixture.advance(1);

    assert_eq!(fixture.order(child).leaves_qty(), Quantity::from("1000"));
    assert_eq!(fixture.order(id).status(), OrderStatus::Canceled);
    assert_eq!(fixture.order(id).quantity(), Quantity::from("500"));
    assert_eq!(fixture.submissions.borrow().len(), 1);
}

fn cancel_primary(order: &OrderAny) {
    let cancel = CancelOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
        None,
    );

    msgbus::send_any(ENDPOINT.into(), &TradingCommand::CancelOrder(cancel));
}

#[rstest]
fn test_split_purged_during_initialization() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    let id = order.client_order_id();
    let child = ClientOrderId::from("O-PRIMARY-E1");
    let cache = fixture.cache.clone();
    msgbus::subscribe_order_events(
        get_event_order_topic(order.strategy_id()).into(),
        TypedHandler::from(move |event: &OrderEventAny| {
            if matches!(event, OrderEventAny::Initialized(_)) && event.client_order_id() == child {
                cache.borrow_mut().purge_order(child, false).unwrap();
            }
        }),
        None,
    );

    fixture.submit(&order);
    assert_eq!(drain_callbacks(32), Ok(false));

    assert!(!fixture.cache.borrow().order_exists(&child));
    assert_denied(&fixture, id, "child submission failed");
    assert_eq!(fixture.order(id).quantity(), order.quantity());
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
fn test_split_purged_pending_submission() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();
    let child = fixture.submissions.borrow()[0].client_order_id;
    let _queued = QueuedCallbackScope::enter();
    let submitted =
        TestOrderEventStubs::submitted(&fixture.order(child), AccountId::from("BINANCE-001"));
    apply_event(&fixture.cache, &submitted);
    fixture
        .cache
        .borrow_mut()
        .purge_order(child, false)
        .unwrap();
    assert!(!fixture.cache.borrow().order_exists(&child));
    assert_eq!(drain_callbacks(32), Ok(false));

    let primary = fixture.order(id);
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from("500"));
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
}

#[rstest]
#[case::pending(true, false)]
#[case::scheduled(false, false)]
#[case::timer_first(false, true)]
fn test_split_purged_primary_before_cancel_callback(
    #[case] pending: bool,
    #[case] timer_first: bool,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let id = order.client_order_id();

    if !pending {
        fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    }

    assert_eq!(fixture.clock.borrow().timer_count(), usize::from(!pending));
    let _queued = QueuedCallbackScope::enter();
    let canceled = TestOrderEventStubs::canceled(&order, AccountId::from("BINANCE-001"), None);
    apply_event(&fixture.cache, &canceled);
    fixture.cache.borrow_mut().purge_order(id, false).unwrap();
    assert!(!fixture.cache.borrow().order_exists(&id));

    if timer_first {
        fixture.advance(1_000_000_000);
    }

    assert_eq!(drain_callbacks(32), Ok(false));

    let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
    entry
        .read(ExecutionAlgorithm::check_shutdown)
        .unwrap()
        .unwrap();
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(id), None);
    assert_eq!(fixture.submissions.borrow().len(), 1);
}

#[rstest]
fn test_split_stop_continues_after_denial_errors() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let ids = ["O-A", "O-B", "O-C"].map(ClientOrderId::from);
    for id in ids {
        let order = build_order(OrderType::Market, "1500", None)
            .client_order_id(id)
            .exec_spawn_id(id)
            .exec_algorithm_params([("min_interval_secs".into(), "1".into())].into())
            .build();
        fixture.submit(&order);

        // Emulated orders are local but cannot transition directly to Denied
        if id != ids[2] {
            let event = OrderEmulatedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(id)
                .build();
            apply_event(&fixture.cache, &OrderEventAny::Emulated(event));
        }
    }

    assert_eq!(fixture.clock.borrow().timer_count(), 3);
    let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
    let error = entry.step(Component::stop).unwrap().unwrap_err();

    assert_eq!(fixture.order(ids[2]).status(), OrderStatus::Denied);
    assert_eq!(fixture.order(ids[2]).quantity(), Quantity::from("500"));
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(ids.map(|id| fixture.submit_params(id)), [None, None, None]);
    assert_eq!(
        error.to_string(),
        "O-A: Invalid order state transition; O-B: Invalid order state transition"
    );
}

#[rstest]
fn test_split_shutdown_uses_cached_cancel_before_callback() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let _queued = QueuedCallbackScope::enter();
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
    let check = || entry.read(ExecutionAlgorithm::check_shutdown).unwrap();
    assert_eq!(
        check().unwrap_err().to_string(),
        "Unfinished SPLIT schedules: 1"
    );
    let canceled = TestOrderEventStubs::canceled(&order, AccountId::from("BINANCE-001"), None);
    apply_event(&fixture.cache, &canceled);
    let result = check();
    assert_eq!(drain_callbacks(32), Ok(false));
    result.unwrap();
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
}

#[rstest]
#[case::correlated(true, false, "1500")]
#[case::unknown(false, false, "500")]
#[case::during_restoration(true, true, "1500")]
fn test_split_purged_pending_denial(
    #[case] correlated: bool,
    #[case] during_restoration: bool,
    #[case] remaining: &str,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let _queued = QueuedCallbackScope::enter();
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    let command = fixture.submissions.borrow()[0].clone();

    let denied = OrderEventAny::Denied(OrderDenied {
        causation_id: correlated.then_some(command.command_id),
        ..OrderDeniedSpec::builder()
            .trader_id(command.trader_id)
            .strategy_id(command.strategy_id)
            .instrument_id(command.instrument_id)
            .client_order_id(command.client_order_id)
            .reason("RATE_LIMIT_EXCEEDED".into())
            .build()
    });

    let topic = get_event_order_topic(order.strategy_id());
    let child_id = command.client_order_id;
    let cache = fixture.cache.clone();
    let purge = move || cache.borrow_mut().purge_order(child_id, false).unwrap();

    if during_restoration {
        let primary_id = order.client_order_id();
        msgbus::subscribe_order_events(
            topic.into(),
            TypedHandler::from(move |event: &OrderEventAny| {
                if matches!(event, OrderEventAny::Updated(_))
                    && event.client_order_id() == primary_id
                {
                    purge();
                }
            }),
            None,
        );

        apply_event(&fixture.cache, &denied);
    } else {
        apply_event(&fixture.cache, &denied);
        purge();
    }

    assert_eq!(drain_callbacks(32), Ok(false));
    assert_eq!(
        fixture.order(order.client_order_id()).status(),
        OrderStatus::Denied
    );
    msgbus::publish_order_event(topic, &denied);
    assert_eq!(drain_callbacks(32), Ok(false));
    fixture.advance(5_000_000_000);

    let primary = fixture.order(order.client_order_id());
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from(remaining));
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
    assert_eq!(fixture.submit_params(order.client_order_id()), None);
    assert!(
        !fixture
            .cache
            .borrow()
            .order_exists(&command.client_order_id)
    );
}

#[rstest]
#[case::expire_before_amendment(true, Some((1000, OrderStatus::Expired)), "1200", "1500", "500", (1, OrderStatus::Denied))]
#[case::cancel_before_amendment(true, Some((1000, OrderStatus::Canceled)), "1200", "1500", "500", (1, OrderStatus::Denied))]
#[case::fill_cancel(true, Some((1100, OrderStatus::Canceled)), "1200", "1500", "500", (1, OrderStatus::Denied))]
#[case::fill_purge(false, Some((1200, OrderStatus::Filled)), "1200", "1500", "500", (1, OrderStatus::Denied))]
#[case::pending(true, None, "1200", "1500", "500", (1, OrderStatus::Denied))]
#[case::confirmed(false, None, "1200", "1500", "500", (1, OrderStatus::Denied))]
#[case::intermediate(false, None, "1200", "2500", "1500", (1, OrderStatus::Denied))]
#[case::unchanged(false, None, "1000", "1500", "500", (2, OrderStatus::Initialized))]
fn test_split_child_upsize_stops_dispatch(
    #[values(false, true)] queued: bool,
    #[case] pending: bool,
    #[case] fill: Option<(u32, OrderStatus)>,
    #[case] amended: &str,
    #[case] total: &str,
    #[case] remaining: &str,
    #[case] expected: (usize, OrderStatus),
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("2000"));
    let order = build_order(OrderType::Limit, total, None)
        .exec_algorithm_params(
            [
                ("max_child_qty".into(), "1000".into()),
                ("min_interval_secs".into(), "0.1".into()),
            ]
            .into(),
        )
        .build();
    fixture.submit(&order);
    let child_id = ClientOrderId::from("O-PRIMARY-E1");
    let venue = VenueOrderId::from("V1");
    for status in [OrderStatus::Submitted, OrderStatus::Accepted] {
        deliver_slice_event(&fixture.cache, &fixture.order(child_id), status, venue, 0);
    }

    let event = if pending {
        OrderEventAny::PendingUpdate(
            OrderPendingUpdateSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(child_id)
                .venue_order_id(venue)
                .quantity(Quantity::from(amended))
                .build(),
        )
    } else {
        OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(child_id)
                .venue_order_id(venue)
                .quantity(Quantity::from(amended))
                .build(),
        )
    };

    let _queued = queued.then(QueuedCallbackScope::enter);
    apply_event(&fixture.cache, &event);

    if let Some((fill, status)) = fill {
        deliver_slice_event(
            &fixture.cache,
            &fixture.order(child_id),
            OrderStatus::Filled,
            venue,
            fill,
        );
        assert_eq!(fixture.order(child_id).filled_qty(), Quantity::from(fill));

        if status == OrderStatus::Filled {
            fixture
                .cache
                .borrow_mut()
                .purge_order(child_id, false)
                .unwrap();
            assert!(!fixture.cache.borrow().order_exists(&child_id));
        } else {
            deliver_slice_event(&fixture.cache, &fixture.order(child_id), status, venue, 0);
            assert_eq!(
                fixture.order(child_id).pending_fill_quantity_limit(),
                Quantity::from("1000")
            );
        }
    }

    fixture.advance(100_000_000);
    let primary = fixture.order(order.client_order_id());
    assert_eq!(
        (fixture.submissions.borrow().len(), primary.status()),
        expected
    );
    assert_eq!(primary.quantity(), Quantity::from(remaining));
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_split_cancel_during_retry_initialization_preserves_handoff() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("2500", "1", "3");
    let id = order.client_order_id();
    let retry_id = ClientOrderId::from("O-PRIMARY-E2");
    fixture.submit(&order);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    let cache = fixture.cache.clone();
    msgbus::subscribe_order_events(
        get_event_order_topic(order.strategy_id()).into(),
        TypedHandler::from(move |event: &OrderEventAny| {
            if matches!(event, OrderEventAny::Initialized(_)) && event.client_order_id() == retry_id
            {
                assert!(cache.borrow().is_order_algorithm_handed_off(&retry_id));
                let canceled =
                    TestOrderEventStubs::canceled(&order, AccountId::from("BINANCE-001"), None);
                apply_event(&cache, &canceled);
            }
        }),
        None,
    );

    fixture.advance(1_000_000_000);
    fixture.advance(5_000_000_000);
    assert_eq!(fixture.order(id).status(), OrderStatus::Canceled);
    assert_eq!(fixture.order(id).quantity(), Quantity::from("1500"));
    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), 2);
    assert_eq!(submissions[1].client_order_id, retry_id);
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_split_stale_retry_after_stop_or_cancel(#[values(false, true)] stop: bool) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = retry_order("1500", "1", "3");
    fixture.submit(&order);
    fixture.deny_last("RATE_LIMIT_EXCEEDED", true);
    let events = fixture
        .clock
        .borrow_mut()
        .advance_time(1_000_000_000.into(), true);
    assert_eq!(events.len(), 1);

    if stop {
        ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into())
            .unwrap()
            .step(Component::stop)
            .unwrap()
            .unwrap();
    } else {
        let canceled = TestOrderEventStubs::canceled(&order, AccountId::from("BINANCE-001"), None);
        apply_event(&fixture.cache, &canceled);
    }

    fixture.deliver(&events[0]);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    assert_eq!(
        fixture.order(order.client_order_id()).status(),
        if stop {
            OrderStatus::Denied
        } else {
            OrderStatus::Canceled
        }
    );
    assert_eq!(fixture.submit_params(order.client_order_id()), None);
}

#[rstest]
#[case("min_interval_secs", "0")]
#[case("min_interval_secs", "NaN")]
#[case("min_interval_secs", "1e35")]
#[case("max_retries", "-1")]
#[case("max_retries", "1")]
#[case("retry_delay_secs", "1")]
#[case("retry_max_elapsed_secs", "1")]
fn test_split_invalid_timing(#[case] key: &str, #[case] value: &str) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = build_order(OrderType::Market, "1500", None)
        .exec_algorithm_params([(key.into(), value.into())].into())
        .build();
    fixture.submit(&order);
    assert_eq!(
        fixture.order(order.client_order_id()).status(),
        OrderStatus::Denied
    );
    assert!(fixture.submissions.borrow().is_empty());
    assert_eq!(fixture.clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_split_rejected_child_never_retried(#[values(false, true)] queued: bool) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let order = retry_order("1500", "2", "5");
    fixture.submit(&order);
    let child = fixture.order(ClientOrderId::from("O-PRIMARY-E1"));
    deliver_slice_event(
        &fixture.cache,
        &child,
        OrderStatus::Rejected,
        VenueOrderId::from("V1"),
        0,
    );
    assert_eq!(drain_callbacks(32), Ok(false));
    fixture.advance(10_000_000_000);
    assert_eq!(fixture.submissions.borrow().len(), 1);
    let primary = fixture.order(order.client_order_id());
    assert_eq!(primary.status(), OrderStatus::Denied);
    assert_eq!(primary.quantity(), Quantity::from("1500"));
}

#[rstest]
fn test_split_retry_with_working_sibling(#[values(false, true)] queued: bool) {
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Fill,
        Cancel,
        Deny,
        Retry,
        Submit,
        Final,
    }
    let sibling = [Step::Fill, Step::Cancel];
    let retry = [Step::Deny, Step::Retry, Step::Submit, Step::Final];
    for steps in interleavings(&sibling, &retry) {
        let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
        let _queued = queued.then(QueuedCallbackScope::enter);
        let order = retry_order("2500", "1", "3");
        let id = order.client_order_id();
        fixture.submit(&order);
        let first = ClientOrderId::from("O-PRIMARY-E1");
        let venue = VenueOrderId::from("V1");
        for status in [OrderStatus::Submitted, OrderStatus::Accepted] {
            deliver_slice_event(&fixture.cache, &fixture.order(first), status, venue, 0);
        }

        assert_eq!(drain_callbacks(32), Ok(false));
        fixture.advance(1);
        assert_eq!(fixture.submissions.borrow().len(), 2);

        for step in &steps {
            match step {
                Step::Fill => deliver_slice_event(
                    &fixture.cache,
                    &fixture.order(first),
                    OrderStatus::PartiallyFilled,
                    venue,
                    350,
                ),
                Step::Cancel => deliver_slice_event(
                    &fixture.cache,
                    &fixture.order(first),
                    OrderStatus::Canceled,
                    venue,
                    0,
                ),
                Step::Deny => fixture.deny_last("RATE_LIMIT_EXCEEDED", true),
                Step::Retry => fixture.advance(1_000_000_001),
                Step::Submit => {
                    let retry_id = ClientOrderId::from("O-PRIMARY-E3");
                    if fixture.cache.borrow().order_exists(&retry_id) {
                        deliver_slice_event(
                            &fixture.cache,
                            &fixture.order(retry_id),
                            OrderStatus::Submitted,
                            VenueOrderId::from("V3"),
                            0,
                        );
                    }
                }
                Step::Final => fixture.advance(1_000_000_002),
            }

            assert_eq!(drain_callbacks(32), Ok(false));
        }

        let submissions = fixture.submissions.borrow();
        let primary = fixture.order(id);
        let cancel_at = steps
            .iter()
            .position(|s| matches!(s, Step::Cancel))
            .unwrap();
        let retry_at = steps.iter().position(|s| matches!(s, Step::Retry)).unwrap();
        let final_at = steps.iter().position(|s| matches!(s, Step::Final)).unwrap();
        assert_eq!(
            submissions.len(),
            if cancel_at < retry_at {
                2
            } else if cancel_at < final_at {
                3
            } else {
                4
            },
            "{steps:?}"
        );
        let working = submissions
            .iter()
            .map(|cmd| fixture.order(cmd.client_order_id))
            .filter(|o| !o.is_closed())
            .map(|o| o.leaves_qty())
            .sum::<Quantity>();

        let unallocated = if cancel_at < final_at {
            assert_eq!(primary.status(), OrderStatus::Denied);
            primary.quantity()
        } else {
            assert_eq!(submissions.last().unwrap().client_order_id, id);
            assert_eq!(primary.quantity(), Quantity::from("500"));
            Quantity::from("650")
        };

        assert_eq!(fixture.order(first).filled_qty(), Quantity::from("350"));
        assert_eq!(
            working + unallocated + Quantity::from("350"),
            order.quantity(),
            "{steps:?}"
        );
        assert_eq!(fixture.clock.borrow().timer_count(), 0);
    }
}

#[rstest]
fn test_split_child_denial_with_and_without_deferred_callbacks(
    #[values(false, true)] queued: bool,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let _queued = queued.then(QueuedCallbackScope::enter);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        TypedIntoHandler::from({
            let cache = fixture.cache.clone();
            let submissions = fixture.submissions.clone();
            move |command| {
                let TradingCommand::SubmitOrder(command) = command else {
                    panic!("expected SubmitOrder");
                };

                if submissions.borrow().is_empty() {
                    let denied = OrderEventAny::Denied(
                        OrderDeniedSpec::builder()
                            .trader_id(command.trader_id)
                            .strategy_id(command.strategy_id)
                            .instrument_id(command.instrument_id)
                            .client_order_id(command.client_order_id)
                            .reason("RISK_TEST_DENIAL".into())
                            .build(),
                    );
                    apply_event(&cache, &denied);
                }

                submissions.borrow_mut().push(command);
            }
        }),
    );

    let primary = build_order(OrderType::Market, "2500", None).build();
    fixture.submit(&primary);
    assert_eq!(drain_callbacks(32), Ok(false));

    let submissions = fixture.submissions.borrow();
    let primary = fixture.order(primary.client_order_id());
    let denied_child = fixture.order(submissions[0].client_order_id);
    assert_eq!(
        denied_child.client_order_id(),
        ClientOrderId::from("O-PRIMARY-E1")
    );
    assert_eq!(denied_child.status(), OrderStatus::Denied);
    assert_eq!(denied_child.quantity(), Quantity::from("1000"));

    if queued {
        assert_eq!(submissions.len(), 3);
        assert_eq!(
            submissions[1].client_order_id,
            ClientOrderId::from("O-PRIMARY-E2")
        );
        assert_eq!(submissions[1].order_init.quantity, Quantity::from("1000"));
        assert_eq!(submissions[2].client_order_id, primary.client_order_id());
        assert_eq!(submissions[2].order_init.quantity, Quantity::from("500"));
        assert_eq!(primary.status(), OrderStatus::Initialized);
        assert_eq!(primary.quantity(), Quantity::from("500"));
    } else {
        assert_eq!(submissions.len(), 1);
        assert_eq!(primary.status(), OrderStatus::Denied);
        assert_eq!(primary.quantity(), Quantity::from("2500"));

        let OrderEventAny::Denied(denied) = primary.last_event() else {
            panic!("expected OrderDenied");
        };

        assert_eq!(
            denied.reason.as_str(),
            "VALIDATION_FAILED: primary changed during child dispatch"
        );
    }
}

#[rstest]
#[case(OrderType::Market, OrderStatus::Canceled)]
#[case(OrderType::Limit, OrderStatus::Expired)]
fn test_split_slice_lifecycle_schedules(
    #[case] kind: OrderType,
    #[case] terminal: OrderStatus,
    #[values(false, true)] queued: bool,
) {
    let _queued = queued.then(QueuedCallbackScope::enter);
    let primary = [(0, OrderStatus::Submitted), (0, OrderStatus::Filled)];

    let first = [
        (1, OrderStatus::Submitted),
        (1, OrderStatus::Accepted),
        (1, OrderStatus::PartiallyFilled),
        (1, OrderStatus::PendingCancel),
        (1, terminal),
    ];

    let second = [(2, OrderStatus::Submitted), (2, OrderStatus::Rejected)];

    let mut seen = HashSet::new();

    for children in interleavings(&first, &second) {
        for schedule in interleavings(&primary, &children) {
            check_lifecycle_schedule(kind, &schedule);
            assert!(seen.insert(schedule));
        }
    }

    // Choose two of nine slots for the primary, then two of seven for the second child
    assert_eq!(seen.len(), 36 * 21);
}

fn interleavings<T: Copy>(left: &[T], right: &[T]) -> impl Iterator<Item = Vec<T>> {
    let len = left.len() + right.len();
    (0_usize..1 << len)
        .filter(move |mask| mask.count_ones() as usize == left.len())
        .map(move |mask| {
            let mut left = left.iter();
            let mut right = right.iter();
            (0..len)
                .map(|i| {
                    let stream = if mask & (1 << i) != 0 {
                        &mut left
                    } else {
                        &mut right
                    };

                    *stream.next().unwrap()
                })
                .collect()
        })
}

fn check_lifecycle_schedule(kind: OrderType, schedule: &[(usize, OrderStatus)]) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let request = build_order(kind, "2500", None).build();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let portfolio = Rc::new(RefCell::new(Portfolio::new(
        clock.clone(),
        fixture.cache.clone(),
        None,
    )));

    let mut strategy = TestStrategy {
        core: StrategyCore::new(StrategyConfig {
            strategy_id: Some(request.strategy_id()),
            ..Default::default()
        }),
    };

    strategy
        .core
        .register(request.trader_id(), clock, fixture.cache.clone(), portfolio)
        .unwrap();
    strategy
        .submit_order(request.clone(), None, None, None)
        .unwrap();

    let id = request.client_order_id();
    let first = ClientOrderId::from("O-PRIMARY-E1");
    let second = ClientOrderId::from("O-PRIMARY-E2");
    let first_venue = VenueOrderId::from("VENUE-CHILD-1");
    let (handler, cancellations) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        handler,
    );

    let ids = [id, first, second];

    let venues = [
        VenueOrderId::from("VENUE-PRIMARY"),
        first_venue,
        VenueOrderId::from("VENUE-CHILD-2"),
    ];

    let mut statuses = [OrderStatus::Initialized; 3];
    let mut filled = [0_u32; 3];
    let mut cancel_requested = false;

    for (step, &(slice, status)) in schedule.iter().enumerate() {
        if status == OrderStatus::PendingCancel {
            strategy.cancel_order(first, None, None).unwrap();
            cancel_requested = true;
        } else {
            match status {
                OrderStatus::Filled => filled[slice] = 500,
                OrderStatus::PartiallyFilled => filled[slice] = 350,
                _ => {}
            }

            deliver_slice_event(
                &fixture.cache,
                &fixture.order(ids[slice]),
                status,
                venues[slice],
                filled[slice],
            );
        }

        statuses[slice] = status;

        if step + 1 == schedule.len() {
            assert_eq!(drain_callbacks(32), Ok(false), "{schedule:?}");
        }

        let cache = fixture.cache.borrow();
        let group = cache.orders_for_exec_spawn(&id);
        assert_eq!(group.len(), 3, "{schedule:?} at {step}");

        for (index, qty) in [500_u32, 1_000, 1_000].into_iter().enumerate() {
            let order_id = ids[index];
            let order = group
                .iter()
                .find(|order| order.client_order_id() == order_id)
                .unwrap();
            assert_slice(
                &cache,
                order,
                statuses[index],
                qty,
                filled[index],
                statuses[index] == OrderStatus::Initialized,
                format_args!("{schedule:?} at {step}"),
            );
        }

        assert_eq!(
            fixture.submissions.borrow().len(),
            3,
            "{schedule:?} at {step}"
        );
        assert_eq!(
            cancellations.get_messages().len(),
            usize::from(cancel_requested),
            "{schedule:?} at {step}"
        );
    }

    let cancellations = cancellations.get_messages();

    let [TradingCommand::CancelOrder(cancel)] = cancellations.as_slice() else {
        panic!("expected one cancel for {schedule:?}");
    };

    assert_eq!(cancel.client_order_id, first);
    assert_eq!(cancel.venue_order_id, Some(first_venue));
    assert_eq!(cancel.strategy_id, request.strategy_id());
    assert_eq!(cancel.instrument_id, request.instrument_id());
}

#[rstest]
fn test_split_denies_excess_slices_before_dispatch(#[values(false, true)] queued: bool) {
    let fixture = SplitFixture::new("0.001", Some("0.001"), Some("10"));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let primary = build_order(OrderType::Market, "4.097", Some("0.001")).build();
    let id = primary.client_order_id();

    fixture.submit(&primary);
    assert_eq!(drain_callbacks(32), Ok(false));

    assert_denied(&fixture, id, "SPLIT allows at most 4096 slices per order");
    let cached = fixture.order(id);
    assert_eq!(cached.quantity(), primary.quantity());
    assert_eq!(cached.event_count(), 2);
}

#[rstest]
fn test_split_many_slices_are_unique_and_conserve_quantity(
    #[values(OrderType::Market, OrderType::Limit)] kind: OrderType,
) {
    let children = 2_048;
    let fixture = SplitFixture::new("1", Some("1"), Some("5"));
    fixture.submit(&build_order(kind, "10241", None).build());

    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), children + 1);
    let unique_commands: HashSet<_> = submissions.iter().map(|cmd| cmd.command_id).collect();
    assert_eq!(unique_commands.len(), children + 1);
    let primary = ClientOrderId::from(PRIMARY_ID);

    for (index, child) in submissions[..children].iter().enumerate() {
        assert_eq!(
            child.client_order_id,
            ClientOrderId::new(format!("{primary}-E{}", index + 1))
        );
        assert_eq!(child.order_init.exec_spawn_id, Some(primary));
        assert_eq!(child.order_init.quantity, Quantity::from("5"));
    }

    let last = &submissions[children];
    assert_eq!(last.client_order_id, primary);
    assert_eq!(last.order_init.exec_spawn_id, Some(primary));
    assert_eq!(last.order_init.quantity, Quantity::from("1"));
    assert_eq!(
        submissions
            .iter()
            .map(|cmd| cmd.order_init.quantity)
            .sum::<Quantity>(),
        Quantity::from("10241")
    );
}

#[rstest]
fn test_split_sums_near_standard_precision_quantity_limit() {
    let fixture = SplitFixture::new("0.25", Some("4000000000"), Some("7000000000"));
    fixture.submit(&build_order(OrderType::Market, "18446744073", None).build());

    let submissions = fixture.submissions.borrow();
    let quantities: Vec<_> = submissions
        .iter()
        .map(|cmd| cmd.order_init.quantity)
        .collect();
    assert_eq!(
        quantities,
        ["7000000000", "7000000000", "4446744073"].map(Quantity::from),
    );
    assert_eq!(
        quantities.into_iter().sum::<Quantity>(),
        Quantity::from("18446744073")
    );
}

#[cfg(feature = "high-precision")]
#[rstest]
fn test_split_preserves_sixteen_digits_near_high_precision_quantity_limit() {
    let fixture = SplitFixture::new("0.0000000000000001", None, Some("20000000000000"));
    let total = "34028236692092.9999999999999999";
    fixture.submit(&build_order(OrderType::Market, total, None).build());

    let submissions = fixture.submissions.borrow();
    let quantities: Vec<_> = submissions
        .iter()
        .map(|cmd| cmd.order_init.quantity.to_string())
        .collect();
    assert_eq!(
        quantities,
        [
            "20000000000000.0000000000000000",
            "14028236692092.9999999999999999"
        ]
    );
}

fn assert_slice(
    cache: &Cache,
    order: &OrderAny,
    status: OrderStatus,
    quantity: u32,
    filled: u32,
    handed_off: bool,
    context: std::fmt::Arguments<'_>,
) {
    let id = order.client_order_id();
    assert_eq!(
        (
            order.status(),
            order.quantity(),
            order.filled_qty(),
            order.leaves_qty()
        ),
        (
            status,
            Quantity::from(quantity),
            Quantity::from(filled),
            Quantity::from(quantity - filled)
        ),
        "{context} for {id}"
    );
    assert_eq!(
        (
            cache.is_order_algorithm_handed_off(&id),
            cache.is_order_pending_cancel_local(&id),
            cache.is_order_closed(&id)
        ),
        (
            handed_off,
            status == OrderStatus::PendingCancel,
            status.is_closed()
        ),
        "{context} for {id}"
    );
}

fn deliver_slice_event(
    cache: &RefCell<Cache>,
    order: &OrderAny,
    status: OrderStatus,
    venue: VenueOrderId,
    fill_qty: u32,
) {
    let account = AccountId::from("BINANCE-001");
    let event = match status {
        OrderStatus::Submitted => TestOrderEventStubs::submitted(order, account),
        OrderStatus::Accepted => TestOrderEventStubs::accepted(order, account, venue),
        OrderStatus::Canceled => TestOrderEventStubs::canceled(order, account, Some(venue)),
        OrderStatus::Rejected => OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(account)
                .reason("VENUE_TEST_REJECTION".into())
                .build(),
        ),
        OrderStatus::Expired => OrderEventAny::Expired(
            OrderExpiredSpec::builder()
                .trader_id(order.trader_id())
                .client_order_id(order.client_order_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .venue_order_id(venue)
                .account_id(account)
                .build(),
        ),
        OrderStatus::Voided => OrderEventAny::FillVoided(
            OrderFillVoidedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .venue_order_id(venue)
                .account_id(account)
                .trade_id(TradeId::from(venue.as_str()))
                .voided_qty(Quantity::from(fill_qty))
                .order_side(order.order_side())
                .order_type(order.order_type())
                .last_px(Price::from("2100.00"))
                .currency(Currency::USDT())
                .liquidity_side(LiquiditySide::Taker)
                .build(),
        ),
        OrderStatus::PartiallyFilled | OrderStatus::Filled => OrderEventAny::Filled(
            OrderFilledSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .venue_order_id(venue)
                .account_id(account)
                .trade_id(TradeId::from(venue.as_str()))
                .order_side(order.order_side())
                .order_type(order.order_type())
                .last_qty(Quantity::from(fill_qty))
                .last_px(Price::from("2100.00"))
                .currency(Currency::USDT())
                .liquidity_side(LiquiditySide::Taker)
                .build(),
        ),
        _ => unreachable!(),
    };

    apply_event(cache, &event);
}

fn apply_event(cache: &RefCell<Cache>, event: &OrderEventAny) {
    cache.borrow_mut().update_order(event).unwrap();
    msgbus::publish_order_event(get_event_order_topic(event.strategy_id()), event);
}

#[rstest]
fn test_failed_submit_admission_does_not_leak_submit_command_id() {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let order = build_order(OrderType::Market, "1500", None).build();
    let abandoned_command_id = UUID4::new();

    // Order is not in cache yet, so begin_execute fails admission
    let failed_command = SubmitOrder::from_order(
        &order,
        order.trader_id(),
        Some(ClientId::from("SIM-ORDERS")),
        Some(PositionId::from("P-123")),
        abandoned_command_id,
        7.into(),
    );
    let entry = ActorEntry::<SplitAlgorithm>::find(&ALGORITHM_ID.into()).unwrap();
    let result = SplitAlgorithm::run_execute(&entry, TradingCommand::SubmitOrder(failed_command));
    assert!(result.is_err());

    let valid_command = fixture.cache_order(&order);
    let valid_command_id = valid_command.command_id;
    msgbus::send_any(ENDPOINT.into(), &TradingCommand::SubmitOrder(valid_command));

    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), 2);
    assert_eq!(submissions[0].causation_id, Some(valid_command_id));
    assert_eq!(submissions[1].causation_id, Some(valid_command_id));
}
