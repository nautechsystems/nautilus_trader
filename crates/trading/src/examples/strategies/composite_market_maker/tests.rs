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

use std::{cell::RefCell, rc::Rc};

use nautilus_common::{
    actor::{DataActor, drain_callbacks, registry::get_actor_unchecked},
    cache::Cache,
    clock::{Clock, VirtualClock},
    messages::execution::TradingCommand,
    msgbus::{
        self, MessagingSwitchboard,
        stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
        switchboard::get_event_order_topic,
    },
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::QuoteTick,
    enums::{OrderSide, OrderStatus, OrderType},
    events::{
        OrderCanceled, OrderEventAny, OrderExpired, OrderRejected,
        order::spec::{
            OrderCanceledSpec, OrderExpiredSpec, OrderFillVoidedSpec, OrderRejectedSpec,
        },
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
    },
    instruments::{InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{
        Order, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    types::{Price, Quantity},
};
use nautilus_portfolio::portfolio::Portfolio;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use ustr::Ustr;

use super::{CompositeMarketMaker, CompositeMarketMakerConfig};
use crate::strategy::{Strategy, stubs::run_with_queued_order_events};

const PRECISION: u8 = 2;

fn instrument_id() -> InstrumentId {
    InstrumentId::from("ETHUSDT-PERP.BINANCE")
}

fn signal_id() -> InstrumentId {
    InstrumentId::from("SEMI-COMPOSITE.SYNTH")
}

fn create_strategy(
    half_spread_bps: u32,
    inventory_skew_factor: f64,
    signal_skew_factor: f64,
    max_position: Quantity,
    requote_threshold_bps: u32,
) -> CompositeMarketMaker {
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(max_position)
        .trade_size(Quantity::from("0.100"))
        .half_spread_bps(half_spread_bps)
        .inventory_skew_factor(inventory_skew_factor)
        .signal_skew_factor(signal_skew_factor)
        .requote_threshold_bps(requote_threshold_bps)
        .build();

    let mut strategy = CompositeMarketMaker::new(config);
    strategy.instrument = Some(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()));
    strategy
}

fn price(value: &str) -> Price {
    Price::new(value.parse::<f64>().unwrap(), PRECISION)
}

fn quote(instrument: InstrumentId, bid: &str, ask: &str) -> QuoteTick {
    QuoteTick::new(
        instrument,
        price(bid),
        price(ask),
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

#[rstest]
fn test_config_defaults() {
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(Quantity::from("10.0"))
        .build();

    assert_eq!(
        config.base.strategy_id,
        Some(StrategyId::from("COMPOSITE_MM-001")),
    );
    assert_eq!(config.base.order_id_tag, Some("001".to_string()));
    assert_eq!(config.trade_size, None);
    assert_eq!(config.half_spread_bps, 5);
    assert_eq!(config.inventory_skew_factor, 0.0);
    assert_eq!(config.signal_skew_factor, 0.0);
    assert_eq!(config.signal_baseline, None);
    assert_eq!(config.requote_threshold_bps, 5);
    assert_eq!(config.expire_time_secs, None);
    assert!(!config.on_cancel_resubmit);
}

#[rstest]
fn test_should_requote_true_when_no_previous_quote() {
    let strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    assert!(strategy.should_requote(dec!(1000.00), dec!(0.0)));
}

#[rstest]
fn test_should_requote_false_within_threshold() {
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.0));
    assert!(!strategy.should_requote(dec!(1000.30), dec!(0.0)));
}

#[rstest]
fn test_should_requote_true_at_threshold() {
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.0));
    assert!(strategy.should_requote(dec!(1000.50), dec!(0.0)));
}

#[rstest]
fn test_should_requote_on_residual_change_when_anchor_static() {
    // requote_threshold_bps=5 -> 0.5 price units on 1000 anchor.
    // signal_skew_factor=10.0, residual_delta=0.06 -> price impact 0.6 units.
    let mut strategy = create_strategy(5, 0.0, 10.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.0));

    // Anchor unchanged but residual moved enough to clear the threshold.
    assert!(strategy.should_requote(dec!(1000.00), dec!(0.06)));
}

#[rstest]
fn test_should_not_requote_when_residual_change_below_threshold() {
    // 5 bps threshold on 1000 = 0.5 units. signal_skew=10, residual_delta=0.04 -> 0.4 units.
    let mut strategy = create_strategy(5, 0.0, 10.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.0));

    assert!(!strategy.should_requote(dec!(1000.00), dec!(0.04)));
}

#[rstest]
fn test_residual_gate_inactive_when_signal_skew_zero() {
    // With signal_skew_factor=0 the residual cannot shift quotes, so changes
    // in residual must not trigger a requote on their own.
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.0));

    assert!(!strategy.should_requote(dec!(1000.00), dec!(1.0)));
}

#[rstest]
fn test_should_requote_true_with_signal_skew_when_no_previous_quote() {
    // First quote: no last anchor and no last residual; even with the residual
    // gate active, should_requote must return true so the strategy seeds quotes.
    let strategy = create_strategy(5, 0.0, 10.0, Quantity::from("10.0"), 5);
    assert!(strategy.should_requote(dec!(1000.00), dec!(0.05)));
}

#[rstest]
fn test_signal_residual_unavailable_without_signal() {
    let strategy = create_strategy(5, 0.0, 1.0, Quantity::from("10.0"), 5);
    assert_eq!(strategy.signal_residual(), None);
}

#[rstest]
fn test_signal_residual_normalized_against_baseline() {
    let mut strategy = create_strategy(5, 0.0, 1.0, Quantity::from("10.0"), 5);
    strategy.signal_baseline = Some(dec!(100.0));
    strategy.last_signal = Some(dec!(110.0));
    assert_eq!(strategy.signal_residual(), Some(dec!(0.10)));
}

#[rstest]
#[case::missing(None)]
#[case::zero(Some(0.0))]
#[case::negative(Some(-100.0))]
#[case::nan(Some(f64::NAN))]
#[case::infinite(Some(f64::INFINITY))]
#[case::negative_infinite(Some(f64::NEG_INFINITY))]
#[case::overflow(Some(f64::MIN_POSITIVE))]
fn test_signal_residual_unavailable_with_invalid_baseline(#[case] baseline: Option<f64>) {
    let mut strategy = create_strategy(5, 0.0, 1.0, Quantity::from("10.0"), 5);
    strategy.signal_baseline = baseline.and_then(|value| Decimal::try_from(value).ok());
    strategy.last_signal = Some(dec!(110.0));
    assert_eq!(strategy.signal_residual(), None);
}

#[rstest]
#[case::missing(None)]
#[case::zero(Some(dec!(0)))]
#[case::negative(Some(dec!(-100)))]
fn test_signal_residual_unavailable_with_invalid_signal(#[case] signal: Option<Decimal>) {
    let mut strategy = create_strategy(5, 0.0, 1.0, Quantity::from("10.0"), 5);
    strategy.signal_baseline = Some(dec!(100));
    strategy.last_signal = signal;
    assert_eq!(strategy.signal_residual(), None);
}

#[rstest]
#[case::captured(None, "990.00", "1010.00", dec!(0))]
#[case::explicit(Some(100.0), "995.00", "1015.00", dec!(0.5))]
fn test_target_quotes_wait_for_signal_then_submit(
    #[case] baseline: Option<f64>,
    #[case] bid: &str,
    #[case] ask: &str,
    #[case] residual: Decimal,
) {
    let mut strategy = create_strategy(100, 0.0, 10.0, Quantity::from("10.0"), 5);
    strategy.signal_baseline = baseline.and_then(|value| Decimal::try_from(value).ok());
    let commands = register_strategy(&mut strategy);

    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1100.00", "1100.00"))
        .unwrap();

    assert!(commands.get_messages().is_empty());
    assert_eq!(
        strategy
            .cache()
            .orders_total_count(None, None, None, None, None),
        0
    );
    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
    assert_eq!(
        strategy.signal_baseline,
        baseline.map(|value| Decimal::try_from(value).unwrap())
    );

    strategy
        .on_quote(&quote(signal_id(), "149.00", "151.00"))
        .unwrap();
    assert!(commands.get_messages().is_empty());
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    assert_submitted_quotes(&strategy, &commands, bid, ask);
    assert_eq!(
        strategy.signal_baseline,
        Some(Decimal::try_from(baseline.unwrap_or(150.0)).unwrap())
    );
    assert_eq!(strategy.last_signal, Some(dec!(150.0)));
    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
    assert_eq!(strategy.last_quoted_residual, Some(residual));
}

#[rstest]
#[case::zero(0.0)]
#[case::negative(-100.0)]
#[case::nan(f64::NAN)]
#[case::infinite(f64::INFINITY)]
#[case::negative_infinite(f64::NEG_INFINITY)]
#[case::overflow(f64::MIN_POSITIVE)]
fn test_target_quotes_wait_with_invalid_explicit_baseline(#[case] baseline: f64) {
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(Quantity::from("10.0"))
        .trade_size(Quantity::from("0.100"))
        .signal_skew_factor(10.0)
        .signal_baseline(baseline)
        .build();
    let mut strategy = CompositeMarketMaker::new(config);
    let commands = register_strategy(&mut strategy);

    strategy
        .on_quote(&quote(signal_id(), "149.00", "151.00"))
        .unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    assert!(commands.get_messages().is_empty());
    assert_eq!(
        strategy
            .cache()
            .orders_total_count(None, None, None, None, None),
        0
    );
    assert_eq!(
        strategy.config.signal_baseline.unwrap().to_bits(),
        baseline.to_bits()
    );
    assert_eq!(strategy.last_signal, Some(dec!(150.0)));
    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
}

#[rstest]
#[case::zero_bid("0.00", "200.00")]
#[case::zero_ask("100.00", "0.00")]
#[case::negative_bid("-1.00", "201.00")]
#[case::negative_ask("100.00", "-1.00")]
#[case::crossed("151.00", "149.00")]
fn test_invalid_signal_quote_does_not_unlock_target_quotes(#[case] bid: &str, #[case] ask: &str) {
    let mut strategy = create_strategy(100, 0.0, 10.0, Quantity::from("10.0"), 5);
    let commands = register_strategy(&mut strategy);

    strategy.on_quote(&quote(signal_id(), bid, ask)).unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    assert!(commands.get_messages().is_empty());
    assert_eq!(strategy.last_signal, None);
    assert_eq!(strategy.signal_baseline, None);
    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);

    strategy
        .on_quote(&quote(signal_id(), "149.00", "151.00"))
        .unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    assert_submitted_quotes(&strategy, &commands, "990.00", "1010.00");
    strategy.on_quote(&quote(signal_id(), bid, ask)).unwrap();
    assert_eq!(strategy.last_signal, Some(dec!(150.0)));
    assert_eq!(strategy.signal_baseline, Some(dec!(150.0)));
}

#[rstest]
#[case::within_cap("0.250", true)]
#[case::at_cap("0.150", false)]
fn test_ready_signal_preserves_requote_threshold_and_pending_exposure(
    #[case] max_position: &str,
    #[case] can_quote: bool,
) {
    let mut strategy = create_strategy(100, 0.0, 10.0, Quantity::from(max_position), 5);
    let commands = register_strategy(&mut strategy);
    strategy
        .on_quote(&quote(signal_id(), "149.00", "151.00"))
        .unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    for message in commands.get_messages() {
        let TradingCommand::SubmitOrder(command) = message else {
            panic!("Expected SubmitOrder, received {message:?}");
        };

        let cache = strategy.core.cache_rc();
        let mut cache = cache.borrow_mut();
        let order = cache.order(&command.client_order_id).unwrap().clone();
        let account_id = AccountId::from("ACC-001");
        cache
            .update_order(&TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        cache
            .update_order(&TestOrderEventStubs::accepted(
                &order,
                account_id,
                VenueOrderId::from(command.client_order_id.as_str()),
            ))
            .unwrap();
    }

    commands.clear();
    strategy
        .on_quote(&quote(instrument_id(), "1000.30", "1000.30"))
        .unwrap();
    assert!(commands.get_messages().is_empty());

    strategy
        .on_quote(&quote(signal_id(), "158.00", "160.00"))
        .unwrap();
    assert!(commands.get_messages().is_empty());
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    if can_quote {
        assert_submitted_quotes(&strategy, &commands, "990.60", "1010.60");
        assert_eq!(strategy.last_quoted_residual, Some(dec!(0.06)));
    } else {
        assert!(commands.get_messages().is_empty());
        assert_eq!(strategy.last_quoted_residual, Some(dec!(0.0)));
    }

    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
}

#[rstest]
fn test_reset_requires_a_new_signal_before_quoting() {
    let mut strategy = create_strategy(100, 0.0, 10.0, Quantity::from("10.0"), 5);
    let commands = register_strategy(&mut strategy);
    strategy
        .on_quote(&quote(signal_id(), "149.00", "151.00"))
        .unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();
    assert_submitted_quotes(&strategy, &commands, "990.00", "1010.00");

    commands.clear();
    strategy.on_reset().unwrap();
    DataActor::on_start(&mut strategy).unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    assert!(commands.get_messages().is_empty());
    assert_eq!(strategy.last_signal, None);
    assert_eq!(strategy.signal_baseline, None);
    assert_eq!(strategy.last_quoted_anchor, None);

    strategy
        .on_quote(&quote(signal_id(), "119.00", "121.00"))
        .unwrap();
    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    assert_submitted_quotes(&strategy, &commands, "990.00", "1010.00");
    assert_eq!(strategy.signal_baseline, Some(dec!(120.0)));
    assert_eq!(strategy.last_signal, Some(dec!(120.0)));
}

#[rstest]
fn test_target_quotes_submit_without_signal_when_skew_disabled() {
    let mut strategy = create_strategy(100, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.config.signal_baseline = Some(f64::NAN);
    let commands = register_strategy(&mut strategy);

    strategy
        .on_quote(&quote(instrument_id(), "1000.00", "1000.00"))
        .unwrap();

    assert_submitted_quotes(&strategy, &commands, "990.00", "1010.00");
    assert_eq!(strategy.last_signal, None);
    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
    assert_eq!(strategy.last_quoted_residual, Some(dec!(0.0)));
}

fn register_strategy(
    strategy: &mut CompositeMarketMaker,
) -> TypedIntoMessageSavingHandler<TradingCommand> {
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument = strategy
        .instrument
        .clone()
        .unwrap_or_else(|| InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()));
    cache.borrow_mut().add_instrument(instrument).unwrap();

    let portfolio = Rc::new(RefCell::new(Portfolio::new(
        clock.clone(),
        cache.clone(),
        None,
    )));
    strategy
        .core
        .register(TraderId::from("TESTER-001"), clock, cache, portfolio)
        .unwrap();
    DataActor::on_start(strategy).unwrap();
    let (handler, commands) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    commands
}

#[rstest]
fn test_coarse_tick_quotes_use_unrounded_anchor() {
    let mut strategy = create_strategy(50, 0.0, 0.0, Quantity::from("10.0"), 5);
    let mut instrument = crypto_perpetual_ethusdt();
    instrument.price_precision = 0;
    instrument.price_increment = Price::from("1");
    strategy.instrument = Some(InstrumentAny::CryptoPerpetual(instrument));
    let commands = register_strategy(&mut strategy);

    strategy
        .on_quote(&quote(instrument_id(), "100", "101"))
        .unwrap();

    assert_eq!(strategy.last_quoted_anchor, Some(dec!(100.5)));
    assert_submitted_quotes(&strategy, &commands, "99", "102");
}

#[rstest]
fn test_failed_replacement_skew_preserves_resting_orders() {
    let mut strategy = create_strategy(100, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.config.on_cancel_resubmit = true;
    let commands = register_strategy(&mut strategy);
    strategy
        .on_quote(&quote(instrument_id(), "1000", "1000"))
        .unwrap();
    let cache = strategy.core.cache_rc();
    let account = AccountId::from("ACC-001");

    for message in commands.get_messages() {
        let TradingCommand::SubmitOrder(command) = message else {
            panic!("Expected SubmitOrder, received {message:?}");
        };

        let mut cache = cache.borrow_mut();
        let order = cache.order(&command.client_order_id).unwrap().clone();
        cache
            .update_order(&TestOrderEventStubs::submitted(&order, account))
            .unwrap();
        cache
            .update_order(&TestOrderEventStubs::accepted(
                &order,
                account,
                VenueOrderId::from(command.client_order_id.as_str()),
            ))
            .unwrap();
    }

    let (handler, cancels) = get_typed_into_message_saving_handler::<TradingCommand>(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        handler,
    );
    commands.clear();
    strategy.config.inventory_skew_factor = f64::MAX;

    let result = strategy.on_quote(&quote(instrument_id(), "1010", "1010"));

    assert!(result.is_err());
    assert_eq!(
        cache
            .borrow()
            .orders_open_count(None, None, None, None, None),
        2
    );
    assert!(commands.get_messages().is_empty());
    assert!(cancels.get_messages().is_empty());
    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000)));
}

#[rstest]
fn test_compute_quotes_reports_skewed_price_overflow() {
    let strategy = create_strategy(50, 1e16, 0.0, Quantity::from("10.0"), 5);
    let position = dec!(-7922816251426.433759354395);

    let e = strategy
        .compute_quotes(dec!(1000), Decimal::ZERO, position, position, position)
        .unwrap_err();

    assert_eq!(e.to_string(), "Skewed bid price exceeds the decimal range");
}

fn assert_submitted_quotes(
    strategy: &CompositeMarketMaker,
    commands: &TypedIntoMessageSavingHandler<TradingCommand>,
    bid: &str,
    ask: &str,
) {
    let messages = commands.get_messages();
    assert_eq!(messages.len(), 2);

    for (command, side, expected_price) in [
        (&messages[0], OrderSide::Buy, bid),
        (&messages[1], OrderSide::Sell, ask),
    ] {
        let TradingCommand::SubmitOrder(command) = command else {
            panic!("Expected SubmitOrder, received {command:?}");
        };

        let cache = strategy.cache();
        let order = cache.order(&command.client_order_id).unwrap();
        assert_eq!(command.instrument_id, instrument_id());
        assert_eq!(command.strategy_id, StrategyId::from("COMPOSITE_MM-001"));
        assert_eq!(order.order_side(), side);
        assert_eq!(order.price(), Some(price(expected_price)));
        assert_eq!(order.quantity(), Quantity::from("0.100"));
        assert!(order.is_post_only());
    }
}

#[rstest]
fn test_should_requote_on_residual_with_zero_anchor() {
    // An anchor of zero short-circuits the residual gate to false to avoid
    // dividing by zero, even with a residual change far above the threshold.
    let mut strategy = create_strategy(5, 0.0, 10.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.0));

    assert!(!strategy.should_requote_on_residual(dec!(1.0), dec!(0.00)));
}

#[rstest]
fn test_should_requote_on_anchor_with_zero_last_anchor() {
    // A zero last anchor short-circuits to true so the next quote can place.
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(0.00));

    assert!(strategy.should_requote_on_anchor(dec!(1000.00)));
}

#[rstest]
fn test_compute_quotes_flat_no_signal_symmetric() {
    // 10 bps half-spread on 1000 anchor -> 1.00 each side.
    let strategy = create_strategy(10, 0.0, 0.0, Quantity::from("10.0"), 5);
    let quotes = strategy
        .compute_quotes(dec!(1000.00), dec!(0.0), dec!(0.0), dec!(0), dec!(0))
        .unwrap();

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0], (OrderSide::Buy, price("999.00")));
    assert_eq!(quotes[1], (OrderSide::Sell, price("1001.00")));
}

#[rstest]
fn test_compute_quotes_inventory_skew_long_shifts_down() {
    // 100 bps half-spread, inv_skew=1.0, net_position=2.0 -> total shift -2.0.
    let strategy = create_strategy(100, 1.0, 0.0, Quantity::from("10.0"), 5);
    let quotes = strategy
        .compute_quotes(dec!(1000.00), dec!(0.0), dec!(2.0), dec!(2), dec!(2))
        .unwrap();

    assert_eq!(quotes.len(), 2);
    // bid = 1000 - 10 - 2 = 988.00, ask = 1000 + 10 - 2 = 1008.00
    assert_eq!(quotes[0], (OrderSide::Buy, price("988.00")));
    assert_eq!(quotes[1], (OrderSide::Sell, price("1008.00")));
}

#[rstest]
fn test_compute_quotes_inventory_skew_short_shifts_up() {
    let strategy = create_strategy(100, 1.0, 0.0, Quantity::from("10.0"), 5);
    let quotes = strategy
        .compute_quotes(dec!(1000.00), dec!(0.0), dec!(-2.0), dec!(-2), dec!(-2))
        .unwrap();

    assert_eq!(quotes.len(), 2);
    // total shift = +2.0, bid = 992.00, ask = 1012.00
    assert_eq!(quotes[0], (OrderSide::Buy, price("992.00")));
    assert_eq!(quotes[1], (OrderSide::Sell, price("1012.00")));
}

#[rstest]
fn test_compute_quotes_signal_skew_positive_residual_lifts() {
    // 100 bps half-spread, signal_skew=10.0, residual=+0.05 -> total shift +0.50.
    let strategy = create_strategy(100, 0.0, 10.0, Quantity::from("10.0"), 5);
    let quotes = strategy
        .compute_quotes(dec!(1000.00), dec!(0.05), dec!(0.0), dec!(0), dec!(0))
        .unwrap();

    assert_eq!(quotes.len(), 2);
    // bid = 1000 - 10 + 0.5 = 990.50, ask = 1000 + 10 + 0.5 = 1010.50
    assert_eq!(quotes[0], (OrderSide::Buy, price("990.50")));
    assert_eq!(quotes[1], (OrderSide::Sell, price("1010.50")));
}

#[rstest]
fn test_compute_quotes_combined_skew() {
    // half=100bps (10.0), inv_skew=1.0 with pos=2 -> -2.0,
    // sig_skew=10.0 with residual=+0.05 -> +0.5. total shift = +0.5 - 2.0 = -1.5.
    let strategy = create_strategy(100, 1.0, 10.0, Quantity::from("10.0"), 5);
    let quotes = strategy
        .compute_quotes(dec!(1000.00), dec!(0.05), dec!(2.0), dec!(2), dec!(2))
        .unwrap();

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0], (OrderSide::Buy, price("988.50")));
    assert_eq!(quotes[1], (OrderSide::Sell, price("1008.50")));
}

#[rstest]
fn test_compute_quotes_max_position_blocks_buy() {
    // worst_long=10.0 already at cap, trade_size=0.1 -> buy blocked.
    let strategy = create_strategy(10, 0.0, 0.0, Quantity::from("10.0"), 5);
    let quotes = strategy
        .compute_quotes(dec!(1000.00), dec!(0.0), dec!(10.0), dec!(10), dec!(10))
        .unwrap();

    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].0, OrderSide::Sell);
}

#[rstest]
fn test_compute_quotes_max_position_blocks_sell() {
    let strategy = create_strategy(10, 0.0, 0.0, Quantity::from("10.0"), 5);
    let quotes = strategy
        .compute_quotes(dec!(1000.00), dec!(0.0), dec!(-10.0), dec!(-10), dec!(-10))
        .unwrap();

    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].0, OrderSide::Buy);
}

#[rstest]
fn test_compute_quotes_skew_preserves_spread() {
    // Inventory and signal skew shift both sides equally, so the quoted
    // spread (ask - bid) is invariant in skew under the symmetric model.
    let strategy = create_strategy(50, 0.5, 5.0, Quantity::from("10.0"), 5);
    let flat = strategy
        .compute_quotes(dec!(1000.00), dec!(0.0), dec!(0.0), dec!(0), dec!(0))
        .unwrap();
    let skewed = strategy
        .compute_quotes(dec!(1000.00), dec!(0.02), dec!(3.0), dec!(3), dec!(3))
        .unwrap();

    assert_eq!(flat.len(), 2);
    assert_eq!(skewed.len(), 2);

    let flat_spread = flat[1].1.as_f64() - flat[0].1.as_f64();
    let skewed_spread = skewed[1].1.as_f64() - skewed[0].1.as_f64();
    assert!((flat_spread - skewed_spread).abs() < 1e-9);
}

#[rstest]
fn test_compute_quotes_errors_when_instrument_not_resolved() {
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(Quantity::from("10.0"))
        .trade_size(Quantity::from("0.100"))
        .build();
    let strategy = CompositeMarketMaker::new(config);

    let err = strategy
        .compute_quotes(dec!(1000.00), dec!(0.0), dec!(0.0), dec!(0), dec!(0))
        .unwrap_err()
        .to_string();

    assert_eq!(err, "Cannot compute quotes: instrument is not resolved");
}

#[rstest]
fn test_on_quote_errors_when_instrument_not_resolved() {
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(Quantity::from("10.0"))
        .trade_size(Quantity::from("0.100"))
        .build();
    let mut strategy = CompositeMarketMaker::new(config);

    let tick = quote(instrument_id(), "1000.00", "1000.10");
    let err = strategy.on_quote(&tick).unwrap_err().to_string();

    assert_eq!(err, "Cannot handle quote: instrument is not resolved");
}

fn order_canceled(client_order_id: &str) -> OrderCanceled {
    OrderCanceledSpec::builder()
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("COMPOSITE_MM-001"))
        .instrument_id(instrument_id())
        .client_order_id(ClientOrderId::from(client_order_id))
        .build()
}

fn create_cancel_resubmit_strategy() -> CompositeMarketMaker {
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(Quantity::from("10.0"))
        .trade_size(Quantity::from("0.100"))
        .on_cancel_resubmit(true)
        .build();

    CompositeMarketMaker::new(config)
}

#[rstest]
#[case(2)]
#[cfg_attr(feature = "defi", case(17))]
#[cfg_attr(feature = "defi", case(18))]
fn test_signal_tick_updates_last_signal_and_captures_baseline_once(#[case] precision: u8) {
    let mut strategy = create_strategy(5, 0.0, 1.0, Quantity::from("10.0"), 5);
    let first = quote(signal_id(), "100.00", "100.00");
    let next_mid = dec!(120) + Decimal::new(1, u32::from(precision));
    let second_price = Price::from_decimal_dp(next_mid, precision).unwrap();

    let second = QuoteTick {
        bid_price: second_price,
        ask_price: second_price,
        ..quote(signal_id(), "120.00", "120.00")
    };

    strategy.on_quote(&first).unwrap();
    strategy.on_quote(&second).unwrap();

    assert_eq!(strategy.last_signal, Some(next_mid));
    assert_eq!(strategy.signal_baseline, Some(dec!(100.0)));
}

#[rstest]
fn test_signal_tick_does_not_overwrite_explicit_baseline() {
    // When the config carries an explicit baseline, signal ticks update
    // last_signal but never the baseline.
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(Quantity::from("10.0"))
        .trade_size(Quantity::from("0.100"))
        .signal_skew_factor(1.0)
        .signal_baseline(50.0)
        .build();
    let mut strategy = CompositeMarketMaker::new(config);
    strategy.instrument = Some(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()));

    let tick = quote(signal_id(), "120.00", "120.00");
    strategy.on_quote(&tick).unwrap();

    assert_eq!(strategy.signal_baseline, Some(dec!(50.0)));
    assert_eq!(strategy.last_signal, Some(dec!(120.0)));
}

#[rstest]
fn test_on_quote_ignores_unrelated_instrument() {
    // A QuoteTick for a third instrument neither updates signal state nor
    // touches the cache (the early-return path covers this).
    let mut strategy = create_strategy(5, 0.0, 1.0, Quantity::from("10.0"), 5);
    let unrelated = InstrumentId::from("BTCUSD.BYBIT");
    let tick = quote(unrelated, "50000.00", "50000.10");

    strategy.on_quote(&tick).unwrap();

    assert_eq!(strategy.last_signal, None);
    assert_eq!(strategy.signal_baseline, None);
    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
}

#[rstest]
fn test_on_order_canceled_self_cancel_preserves_anchor() {
    let mut strategy = create_cancel_resubmit_strategy();
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));
    strategy
        .pending_self_cancels
        .insert(ClientOrderId::from("O-001"));

    let event = order_canceled("O-001");
    strategy.on_order_canceled(&event);

    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
    assert_eq!(strategy.last_quoted_residual, Some(dec!(0.05)));
}

#[rstest]
fn test_on_order_canceled_protocol_cancel_resets_anchor() {
    let mut strategy = create_cancel_resubmit_strategy();
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));

    let event = order_canceled("O-999");
    strategy.on_order_canceled(&event);

    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
}

#[rstest]
#[case::partial_fill_then_self_cancel("0.050", true)]
#[case::full_fill("0.100", false)]
fn test_on_order_filled_keeps_self_cancel_marker_until_full_fill(
    #[case] fill_qty: &str,
    #[case] canceled: bool,
) {
    let mut strategy = create_cancel_resubmit_strategy();
    register_strategy(&mut strategy);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));
    let order_id = ClientOrderId::from("O-001");
    strategy.pending_self_cancels.insert(order_id);

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("ACC-001");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id())
        .client_order_id(order_id)
        .side(OrderSide::Buy)
        .price(price("999.00"))
        .quantity(Quantity::from("0.100"))
        .build();
    let cache = strategy.core.cache_rc();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    let order = cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from("V-001"),
        ))
        .unwrap();
    let filled = OrderFilledTestBuilder::new(&order, &instrument)
        .last_qty(Quantity::from(fill_qty))
        .build();
    let order = cache.borrow_mut().update_order(&filled).unwrap();

    let OrderEventAny::Filled(fill) = filled else {
        panic!("Expected OrderFilled");
    };

    // Handle the fill only after the cache holds every event, as queued delivery allows
    if canceled {
        let event = TestOrderEventStubs::canceled(&order, account_id, None);
        cache.borrow_mut().update_order(&event).unwrap();

        let OrderEventAny::Canceled(cancel) = event else {
            panic!("Expected OrderCanceled");
        };

        strategy.on_order_filled(&fill);
        strategy.on_order_canceled(&cancel);
    } else {
        strategy.on_order_filled(&fill);
    }

    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
    assert_eq!(strategy.last_quoted_residual, Some(dec!(0.05)));
}

#[rstest]
fn test_on_order_filled_clears_self_cancel_marker_when_fill_closes_order_voided() {
    let mut strategy = create_cancel_resubmit_strategy();
    register_strategy(&mut strategy);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));
    let cache = strategy.core.cache_rc();
    let order_id = ClientOrderId::from("O-001");
    strategy.pending_self_cancels.insert(order_id);

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("ACC-001");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id())
        .client_order_id(order_id)
        .side(OrderSide::Buy)
        .price(Price::from("999.00"))
        .quantity(Quantity::from("0.100"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    let order = cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from("V-001"),
        ))
        .unwrap();
    let first = OrderFilledTestBuilder::new(&order, &instrument)
        .trade_id(TradeId::from("T-001"))
        .last_qty(Quantity::from("0.050"))
        .build();
    cache.borrow_mut().update_order(&first).unwrap();

    let OrderEventAny::Filled(first) = first else {
        panic!("Expected OrderFilled");
    };

    let void = OrderFillVoidedSpec::builder()
        .trader_id(first.trader_id)
        .strategy_id(first.strategy_id)
        .instrument_id(first.instrument_id)
        .client_order_id(order_id)
        .venue_order_id(first.venue_order_id)
        .account_id(first.account_id)
        .trade_id(first.trade_id)
        .voided_qty(first.last_qty)
        .order_side(first.order_side)
        .order_type(first.order_type)
        .last_px(first.last_px)
        .currency(first.currency)
        .liquidity_side(first.liquidity_side)
        .maybe_position_id(first.position_id)
        .build();
    let order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::FillVoided(void))
        .unwrap();

    // A fill that exhausts the leaves after a non-reopened void closes the order as Voided
    let remainder = OrderFilledTestBuilder::new(&order, &instrument)
        .trade_id(TradeId::from("T-002"))
        .last_qty(Quantity::from("0.050"))
        .build();
    let order = cache.borrow_mut().update_order(&remainder).unwrap();

    let OrderEventAny::Filled(remainder) = remainder else {
        panic!("Expected OrderFilled");
    };

    strategy.on_order_filled(&remainder);

    assert_eq!(order.status(), OrderStatus::Voided);
    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
    assert_eq!(strategy.last_quoted_residual, Some(dec!(0.05)));
}

#[rstest]
fn test_queued_late_remainder_fill_leaves_self_cancel_marker_to_cancel() {
    let mut strategy = create_cancel_resubmit_strategy();
    register_strategy(&mut strategy);
    let cache = strategy.core.cache_rc();
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));
    let order_id = ClientOrderId::from("O-001");
    strategy.pending_self_cancels.insert(order_id);
    let topic = get_event_order_topic(strategy.strategy_id().unwrap());
    let (actor_id, _queued_delivery) = run_with_queued_order_events(strategy);

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("ACC-001");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id())
        .client_order_id(order_id)
        .side(OrderSide::Buy)
        .price(Price::from("999.00"))
        .quantity(Quantity::from("0.100"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    let order = cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from("V-001"),
        ))
        .unwrap();

    // The cache holds the partial fill, self-cancel, and late remainder fill before delivery
    let partial = OrderFilledTestBuilder::new(&order, &instrument)
        .trade_id(TradeId::from("T-001"))
        .last_qty(Quantity::from("0.050"))
        .build();
    let order = cache.borrow_mut().update_order(&partial).unwrap();
    let canceled = TestOrderEventStubs::canceled(&order, account_id, None);
    let order = cache.borrow_mut().update_order(&canceled).unwrap();
    let remainder = OrderFilledTestBuilder::new(&order, &instrument)
        .trade_id(TradeId::from("T-002"))
        .last_qty(Quantity::from("0.050"))
        .build();
    let order = cache.borrow_mut().update_order(&remainder).unwrap();
    for event in [&partial, &canceled, &remainder] {
        msgbus::publish_order_event(topic, event);
    }

    let pending = drain_callbacks(8);

    let strategy = get_actor_unchecked::<CompositeMarketMaker>(&actor_id);
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(pending, Ok(false));
    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
    assert_eq!(strategy.last_quoted_residual, Some(dec!(0.05)));
}

#[rstest]
fn test_on_order_canceled_without_resubmit_does_nothing() {
    // on_cancel_resubmit=false: a protocol cancel must not reset state.
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));

    let event = order_canceled("O-999");
    strategy.on_order_canceled(&event);

    assert_eq!(strategy.last_quoted_anchor, Some(dec!(1000.00)));
    assert_eq!(strategy.last_quoted_residual, Some(dec!(0.05)));
}

fn order_rejected(client_order_id: &str) -> OrderRejected {
    OrderRejectedSpec::builder()
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("COMPOSITE_MM-001"))
        .instrument_id(instrument_id())
        .client_order_id(ClientOrderId::from(client_order_id))
        .account_id(AccountId::from("ACC-001"))
        .reason(Ustr::from("POST_ONLY_ORDER"))
        .due_post_only(true)
        .build()
}

fn order_expired(client_order_id: &str) -> OrderExpired {
    OrderExpiredSpec::builder()
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("COMPOSITE_MM-001"))
        .instrument_id(instrument_id())
        .client_order_id(ClientOrderId::from(client_order_id))
        .build()
}

#[rstest]
fn test_on_order_rejected_discards_pending_and_resets_anchor() {
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));
    strategy
        .pending_self_cancels
        .insert(ClientOrderId::from("O-001"));

    strategy.on_order_rejected(order_rejected("O-001"));

    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
}

#[rstest]
fn test_on_order_rejected_unknown_id_still_resets_anchor() {
    // Reject of an id that is not in pending_self_cancels still resets state.
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));

    strategy.on_order_rejected(order_rejected("O-999"));

    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
}

#[rstest]
fn test_on_order_expired_discards_pending_and_resets_anchor() {
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));
    strategy
        .pending_self_cancels
        .insert(ClientOrderId::from("O-001"));

    strategy.on_order_expired(order_expired("O-001"));

    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
}

#[rstest]
fn test_on_order_expired_unknown_id_still_resets_anchor() {
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));

    strategy.on_order_expired(order_expired("O-999"));

    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
}

#[rstest]
fn test_on_reset_clears_all_state() {
    let mut strategy = create_strategy(5, 0.0, 0.0, Quantity::from("10.0"), 5);
    strategy.last_quoted_anchor = Some(dec!(1000.00));
    strategy.last_quoted_residual = Some(dec!(0.05));
    strategy.signal_baseline = Some(dec!(100.0));
    strategy.last_signal = Some(dec!(110.0));
    strategy
        .pending_self_cancels
        .insert(ClientOrderId::from("O-001"));

    strategy.on_reset().unwrap();

    assert!(strategy.instrument.is_none());
    assert_eq!(strategy.last_quoted_anchor, None);
    assert_eq!(strategy.last_quoted_residual, None);
    // Reset reverts baseline to the configured value (None when unset)
    assert_eq!(strategy.signal_baseline, None);
    assert_eq!(strategy.last_signal, None);
    assert!(strategy.pending_self_cancels.is_empty());
    assert_eq!(strategy.trade_size, Some(Quantity::from("0.100")));
}

#[rstest]
fn test_on_reset_reverts_signal_baseline_to_config_value() {
    // When the config carries an explicit baseline, reset reverts to that
    // configured value, not None.
    let config = CompositeMarketMakerConfig::builder()
        .instrument_id(instrument_id())
        .signal_instrument_id(signal_id())
        .max_position(Quantity::from("10.0"))
        .trade_size(Quantity::from("0.100"))
        .signal_baseline(50.0)
        .build();
    let mut strategy = CompositeMarketMaker::new(config);
    strategy.instrument = Some(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()));
    // Mutate baseline away from the configured value before resetting.
    strategy.signal_baseline = Some(dec!(200.0));
    strategy.last_signal = Some(dec!(220.0));

    strategy.on_reset().unwrap();

    assert_eq!(strategy.signal_baseline, Some(dec!(50.0)));
    assert_eq!(strategy.last_signal, None);
}
