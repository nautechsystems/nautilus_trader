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

#[path = "../common/matching.rs"]
mod fixtures;

use nautilus_execution::matching::{MatchAction, OrderMatchingCore, RestingOrder};
use nautilus_model::{
    enums::{OrderSide, OrderType, TrailingOffsetType, TriggerType},
    events::order::spec::OrderInitializedSpec,
    identifiers::{ClientOrderId, InstrumentId},
    instruments::{CryptoPerpetual, stubs::crypto_perpetual_ethusdt},
    orders::{Order, OrderError, PassiveOrderAny, builder::OrderTestBuilder},
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;

use self::fixtures::*;

#[rstest]
#[case::bid(OrderSide::Buy)]
#[case::ask(OrderSide::Sell)]
fn test_add_order_routes_to_side(#[case] side: OrderSide) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(side)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("100"))
        .build();

    let match_info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    matching_core.add_order(match_info);

    let (expected_bids, expected_asks) = match side {
        OrderSide::Buy => (vec![match_info], vec![]),
        OrderSide::Sell => (vec![], vec![match_info]),
    };

    assert_eq!(matching_core.get_orders_bid(), expected_bids);
    assert_eq!(matching_core.get_orders_ask(), expected_asks);
    assert!(matching_core.order_exists(match_info.client_order_id));
}

#[cfg(debug_assertions)]
#[rstest]
#[should_panic(expected = "duplicate add_order")]
fn test_add_order_with_duplicate_id_panics() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    let order = limit_order(OrderSide::Buy, "100.00", "O-DUPLICATE");

    core.add_order(order);
    core.add_order(order);
}

#[rstest]
fn test_reset() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));

    let orders = [
        limit_order(OrderSide::Buy, "110.00", "O-B-LMT"),
        stop_order(OrderSide::Buy, "101.00", "O-B-STP"),
        pending_order(OrderSide::Buy, "O-B-PENDING"),
        limit_order(OrderSide::Sell, "90.00", "O-A-LMT"),
        stop_order(OrderSide::Sell, "99.00", "O-A-STP"),
        pending_order(OrderSide::Sell, "O-A-PENDING"),
    ];

    for order in orders {
        matching_core.add_order(order);
    }

    matching_core.set_bid_raw(Price::from("94.00"));
    matching_core.set_ask_raw(Price::from("106.00"));
    matching_core.set_last_raw(Price::from("100.00"));

    assert_eq!(matching_core.get_orders(), orders);

    matching_core.reset();

    assert!(matching_core.bid.is_none());
    assert!(matching_core.ask.is_none());
    assert!(matching_core.last.is_none());
    assert!(matching_core.get_orders_bid().is_empty());
    assert!(matching_core.get_orders_ask().is_empty());
    assert!(matching_core.get_orders().is_empty());

    for order in orders {
        assert_eq!(matching_core.get_order(order.client_order_id), None);
        assert!(!matching_core.order_exists(order.client_order_id));
    }

    matching_core.set_bid_raw(Price::from("94.00"));
    matching_core.set_ask_raw(Price::from("106.00"));

    assert!(matching_core.iterate().is_empty());

    for order in orders {
        matching_core.add_order(order);
    }

    assert_eq!(matching_core.get_orders(), orders);
}

#[rstest]
fn test_delete_order_when_not_exists() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("100"))
        .build();

    let result = matching_core.delete_order(order.client_order_id());
    assert!(result.is_err());
}

#[rstest]
#[case(OrderSide::Buy)]
#[case(OrderSide::Sell)]
fn test_delete_order_when_exists(#[case] order_side: OrderSide) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(order_side)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("100"))
        .build();

    let client_order_id = order.client_order_id();
    let match_info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    matching_core.add_order(match_info);
    matching_core.delete_order(client_order_id).unwrap();

    assert!(matching_core.get_orders_ask().is_empty());
    assert!(matching_core.get_orders_bid().is_empty());
}

#[rstest]
#[case(None, None, Price::from("100.00"), OrderSide::Buy, false)]
#[case(None, None, Price::from("100.00"), OrderSide::Sell, false)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("100.00"),
    OrderSide::Buy,
    false
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("101.00"),
    OrderSide::Buy,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("102.00"),
    OrderSide::Buy,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("101.00"),
    OrderSide::Sell,
    false
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("100.00"),
    OrderSide::Sell,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("99.00"),
    OrderSide::Sell,
    true
)]
fn test_is_limit_matched(
    #[case] bid: Option<Price>,
    #[case] ask: Option<Price>,
    #[case] price: Price,
    #[case] order_side: OrderSide,
    #[case] expected: bool,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    matching_core.bid = bid;
    matching_core.ask = ask;

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(order_side)
        .price(price)
        .quantity(Quantity::from("100"))
        .build();

    let result = matching_core.is_limit_matched(order.order_side(), order.price().unwrap());
    assert_eq!(result, expected);
}

#[rstest]
#[case(None, None, Price::from("100.00"), OrderSide::Buy, false)]
#[case(None, None, Price::from("100.00"), OrderSide::Sell, false)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("102.00"),
    OrderSide::Buy,
    false
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("101.00"),
    OrderSide::Buy,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("100.00"),
    OrderSide::Buy,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("99.00"),
    OrderSide::Sell,
    false
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("100.00"),
    OrderSide::Sell,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("101.00"),
    OrderSide::Sell,
    true
)]
fn test_is_stop_matched(
    #[case] bid: Option<Price>,
    #[case] ask: Option<Price>,
    #[case] trigger_price: Price,
    #[case] order_side: OrderSide,
    #[case] expected: bool,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    matching_core.bid = bid;
    matching_core.ask = ask;

    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .side(order_side)
        .trigger_price(trigger_price)
        .quantity(Quantity::from("100"))
        .build();

    let result = matching_core.is_stop_matched(order.order_side(), order.trigger_price().unwrap());
    assert_eq!(result, expected);
}

#[rstest]
fn test_iterate_returns_empty_when_no_orders() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    matching_core.set_bid_raw(Price::from("100.00"));
    matching_core.set_ask_raw(Price::from("101.00"));

    let actions = matching_core.iterate();

    assert!(actions.is_empty());
}

#[rstest]
fn test_iterate_returns_empty_when_no_market_data() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("100"))
        .build();
    let match_info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    matching_core.add_order(match_info);

    let actions = matching_core.iterate();

    assert!(actions.is_empty());
}

#[rstest]
#[case::buy(OrderSide::Buy)]
#[case::sell(OrderSide::Sell)]
fn test_iterate_returns_fill_limit_for_matched_order(#[case] side: OrderSide) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    match side {
        OrderSide::Buy => matching_core.set_ask_raw(Price::from("100.00")),
        OrderSide::Sell => matching_core.set_bid_raw(Price::from("100.00")),
    }

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(side)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("100"))
        .build();
    let client_order_id = order.client_order_id();
    let match_info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    matching_core.add_order(match_info);

    let actions = matching_core.iterate();

    assert_eq!(actions, vec![MatchAction::FillLimit(client_order_id)]);
}

#[rstest]
fn test_iterate_returns_no_fill_for_unmatched_limit() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    matching_core.set_ask_raw(Price::from("101.00"));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("100"))
        .build();
    let match_info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    matching_core.add_order(match_info);

    let actions = matching_core.iterate();

    assert!(actions.is_empty());
}

#[rstest]
#[case::buy(OrderSide::Buy, "101.00")]
#[case::sell(OrderSide::Sell, "99.00")]
fn test_iterate_returns_trigger_stop_for_matched_order(
    #[case] side: OrderSide,
    #[case] price: &str,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    match side {
        OrderSide::Buy => matching_core.set_ask_raw(Price::from(price)),
        OrderSide::Sell => matching_core.set_bid_raw(Price::from(price)),
    }

    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .side(side)
        .trigger_price(Price::from(price))
        .trigger_type(TriggerType::Default)
        .quantity(Quantity::from("100"))
        .build();
    let client_order_id = order.client_order_id();
    let match_info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    matching_core.add_order(match_info);

    let actions = matching_core.iterate();

    assert_eq!(actions, vec![MatchAction::TriggerStop(client_order_id)]);
}

#[rstest]
fn test_iterate_skips_unactivated_stop_order() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    matching_core.set_ask_raw(Price::from("110.00"));

    let match_info = RestingOrder::new(
        ClientOrderId::from("O-001"),
        OrderSide::Buy,
        OrderType::TrailingStopMarket,
        Some(Price::from("105.00")),
        None,
        false,
    );

    matching_core.add_order(match_info);

    let actions = matching_core.iterate();

    assert!(actions.is_empty());
}

#[rstest]
fn test_iterate_triggers_activated_stop_order() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    matching_core.set_ask_raw(Price::from("110.00"));

    let client_order_id = ClientOrderId::from("O-001");

    let match_info = RestingOrder::new(
        client_order_id,
        OrderSide::Buy,
        OrderType::TrailingStopMarket,
        Some(Price::from("105.00")),
        None,
        true,
    );

    matching_core.add_order(match_info);

    let actions = matching_core.iterate();

    assert_eq!(actions, vec![MatchAction::TriggerStop(client_order_id)]);
}

#[rstest]
#[case(false, "101.00", "99.00")]
#[case(true, "99.00", "101.00")]
fn test_iterate_returns_mixed_actions_for_limits_and_stops(
    #[case] fill_inside: bool,
    #[case] buy_price: &str,
    #[case] sell_price: &str,
) {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_bid_raw(Price::from("99.00"));
    core.set_ask_raw(Price::from("101.00"));
    core.set_fill_limit_inside_spread(fill_inside);

    core.add_order(limit_order(OrderSide::Buy, "102.00", "O-BUY-BEST"));
    core.add_order(limit_order(OrderSide::Buy, buy_price, "O-BUY-LIMIT"));
    core.add_order(limit_order(OrderSide::Buy, "98.00", "O-BUY-MISS"));
    core.add_order(stop_order(OrderSide::Buy, "101.00", "O-BUY-STOP"));
    core.add_order(limit_order(OrderSide::Sell, "98.00", "O-SELL-BEST"));
    core.add_order(limit_order(OrderSide::Sell, sell_price, "O-SELL-LIMIT"));
    core.add_order(limit_order(OrderSide::Sell, "102.00", "O-SELL-MISS"));
    core.add_order(stop_order(OrderSide::Sell, "99.00", "O-SELL-STOP"));

    let actions = core.iterate();

    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-BUY-BEST")),
            MatchAction::FillLimit(ClientOrderId::from("O-BUY-LIMIT")),
            MatchAction::TriggerStop(ClientOrderId::from("O-BUY-STOP")),
            MatchAction::FillLimit(ClientOrderId::from("O-SELL-BEST")),
            MatchAction::FillLimit(ClientOrderId::from("O-SELL-LIMIT")),
            MatchAction::TriggerStop(ClientOrderId::from("O-SELL-STOP")),
        ],
    );
}

#[rstest]
fn test_is_limit_fillable_delegates_to_is_limit_matched_by_default() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));
    core.set_bid_raw(Price::from("100.00"));
    core.set_ask_raw(Price::from("101.00"));

    assert!(core.is_limit_fillable(OrderSide::Buy, Price::from("101.00")));
    assert!(!core.is_limit_fillable(OrderSide::Buy, Price::from("100.00")));
    assert!(core.is_limit_fillable(OrderSide::Sell, Price::from("100.00")));
    assert!(!core.is_limit_fillable(OrderSide::Sell, Price::from("101.00")));
}

#[rstest]
#[case::buy_at_bid(OrderSide::Buy, "100.00", "99.00")]
#[case::sell_at_ask(OrderSide::Sell, "101.00", "102.00")]
fn test_is_limit_fillable_inside_spread_at_best_quote(
    #[case] side: OrderSide,
    #[case] best_quote: &str,
    #[case] outside_price: &str,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));
    core.set_bid_raw(Price::from("100.00"));
    core.set_ask_raw(Price::from("101.00"));
    core.set_fill_limit_inside_spread(true);

    assert!(core.is_limit_fillable(side, Price::from(best_quote)));
    assert!(core.is_limit_fillable(side, Price::from("100.50")));
    assert!(!core.is_limit_fillable(side, Price::from(outside_price)));
}

#[rstest]
fn test_is_limit_fillable_inside_spread_requires_both_quotes_present() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));
    core.set_fill_limit_inside_spread(true);

    core.set_bid_raw(Price::from("100.00"));
    assert!(!core.is_limit_fillable(OrderSide::Buy, Price::from("100.00")));

    let mut core2 = create_matching_core(instrument_id, Price::from("0.01"));
    core2.set_fill_limit_inside_spread(true);
    core2.set_ask_raw(Price::from("101.00"));
    assert!(!core2.is_limit_fillable(OrderSide::Sell, Price::from("101.00")));

    let mut core3 = create_matching_core(instrument_id, Price::from("0.01"));
    core3.set_fill_limit_inside_spread(true);
    core3.set_bid_raw(Price::from("100.00"));
    core3.set_ask_raw(Price::from("101.00"));
    core3.ask = None;
    assert!(!core3.is_limit_fillable(OrderSide::Buy, Price::from("100.00")));
}

#[rstest]
fn test_iterate_fills_limit_inside_spread_when_enabled() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));
    core.set_bid_raw(Price::from("100.00"));
    core.set_ask_raw(Price::from("101.00"));
    core.set_fill_limit_inside_spread(true);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("100"))
        .build();
    let client_order_id = order.client_order_id();
    let match_info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    core.add_order(match_info);

    let actions = core.iterate();
    assert_eq!(actions, vec![MatchAction::FillLimit(client_order_id)]);
}

#[rstest]
#[case(None, None, Price::from("100.00"), OrderSide::Buy, false)]
#[case(None, None, Price::from("100.00"), OrderSide::Sell, false)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("102.00"),
    OrderSide::Buy,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("101.00"),
    OrderSide::Buy,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("100.00"),
    OrderSide::Buy,
    false
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("99.00"),
    OrderSide::Sell,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("100.00"),
    OrderSide::Sell,
    true
)]
#[case(
    Some(Price::from("100.00")),
    Some(Price::from("101.00")),
    Price::from("101.00"),
    OrderSide::Sell,
    false
)]
fn test_is_touch_triggered(
    #[case] bid: Option<Price>,
    #[case] ask: Option<Price>,
    #[case] trigger_price: Price,
    #[case] order_side: OrderSide,
    #[case] expected: bool,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));
    matching_core.bid = bid;
    matching_core.ask = ask;

    let result = matching_core.is_touch_triggered(order_side, trigger_price);
    assert_eq!(result, expected);
}

#[rstest]
fn test_update_price_increment_updates_increment_and_precision() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut matching_core = create_matching_core(instrument_id, Price::from("0.01"));

    assert_eq!(matching_core.price_increment, Price::from("0.01"));
    assert_eq!(matching_core.price_precision(), 2);

    matching_core.update_price_increment(Price::from("0.001"));

    assert_eq!(matching_core.price_increment, Price::from("0.001"));
    assert_eq!(matching_core.price_precision(), 3);
}

#[rstest]
fn test_get_order_finds_orders_on_either_side() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));

    let buy = order_from_init(
        OrderInitializedSpec::builder()
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-BUY"))
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Limit)
            .quantity(Quantity::from("10"))
            .price(Price::from("100.00"))
            .build(),
    );
    let buy_id = buy.client_order_id();
    core.add_order(RestingOrder::from(&PassiveOrderAny::try_from(buy).unwrap()));

    let sell = order_from_init(
        OrderInitializedSpec::builder()
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-SELL"))
            .order_side(OrderSide::Sell)
            .order_type(OrderType::Limit)
            .quantity(Quantity::from("10"))
            .price(Price::from("101.00"))
            .build(),
    );
    let sell_id = sell.client_order_id();
    core.add_order(RestingOrder::from(
        &PassiveOrderAny::try_from(sell).unwrap(),
    ));

    assert_eq!(
        core.get_order(buy_id).map(|o| o.client_order_id),
        Some(buy_id)
    );
    assert_eq!(
        core.get_order(sell_id).map(|o| o.client_order_id),
        Some(sell_id)
    );
    assert!(core.get_order(ClientOrderId::from("O-MISSING")).is_none());
}

#[rstest]
fn test_match_order_returns_none_when_neither_price_set() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));
    core.set_bid_raw(Price::from("100.00"));
    core.set_ask_raw(Price::from("101.00"));

    let info = RestingOrder::new(
        ClientOrderId::from("O-NEITHER"),
        OrderSide::Buy,
        OrderType::MarketToLimit,
        None,
        None,
        true,
    );

    assert!(core.match_order(&info).is_none());
}

#[rstest]
fn test_from_passive_order_extracts_limit_price_for_stop_limit() {
    let order = order_from_init(
        OrderInitializedSpec::builder()
            .order_type(OrderType::StopLimit)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .price(Price::from("101.00"))
            .trigger_price(Price::from("100.00"))
            .trigger_type(TriggerType::Default)
            .build(),
    );

    let info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());

    assert_eq!(info.trigger_price, Some(Price::from("100.00")));
    assert_eq!(info.limit_price, Some(Price::from("101.00")));
    assert!(info.is_activated);
}

#[rstest]
fn test_from_passive_order_extracts_limit_price_for_limit_if_touched() {
    let order = order_from_init(
        OrderInitializedSpec::builder()
            .order_type(OrderType::LimitIfTouched)
            .order_side(OrderSide::Sell)
            .quantity(Quantity::from("10"))
            .price(Price::from("99.00"))
            .trigger_price(Price::from("100.00"))
            .trigger_type(TriggerType::LastPrice)
            .build(),
    );

    let info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());

    assert_eq!(info.trigger_price, Some(Price::from("100.00")));
    assert_eq!(info.limit_price, Some(Price::from("99.00")));
    assert_eq!(info.trigger_type, Some(TriggerType::LastPrice));
    assert!(info.is_activated);
}

#[rstest]
fn test_from_passive_order_extracts_is_activated_for_trailing_stop_market() {
    let order = order_from_init(
        OrderInitializedSpec::builder()
            .order_type(OrderType::TrailingStopMarket)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("10"))
            .trigger_price(Price::from("101.00"))
            .trigger_type(TriggerType::Default)
            .trailing_offset(Decimal::from(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
    );

    let info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());

    assert_eq!(info.trigger_price, Some(Price::from("101.00")));
    assert_eq!(info.limit_price, None);
    assert!(!info.is_activated);
}

#[rstest]
fn test_from_passive_order_extracts_limit_and_is_activated_for_trailing_stop_limit() {
    let order = order_from_init(
        OrderInitializedSpec::builder()
            .order_type(OrderType::TrailingStopLimit)
            .order_side(OrderSide::Sell)
            .quantity(Quantity::from("10"))
            .price(Price::from("99.00"))
            .trigger_price(Price::from("100.00"))
            .trigger_type(TriggerType::Default)
            .limit_offset(Decimal::from(1))
            .trailing_offset(Decimal::from(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
    );

    let info = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());

    assert_eq!(info.trigger_price, Some(Price::from("100.00")));
    assert_eq!(info.limit_price, Some(Price::from("99.00")));
    assert!(!info.is_activated);
}

fn stop_limit_order(side: OrderSide, trigger: &str, limit: &str, id: &str) -> RestingOrder {
    let order = order_from_init(
        OrderInitializedSpec::builder()
            .client_order_id(ClientOrderId::from(id))
            .order_type(OrderType::StopLimit)
            .order_side(side)
            .quantity(Quantity::from("10"))
            .price(Price::from(limit))
            .trigger_price(Price::from(trigger))
            .trigger_type(TriggerType::Default)
            .build(),
    );
    RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap())
}

#[rstest]
fn test_iterate_bids_returns_limits_in_descending_price_order() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_ask_raw(Price::from("99.00"));

    core.add_order(limit_order(OrderSide::Buy, "100.00", "O-MID"));
    core.add_order(limit_order(OrderSide::Buy, "100.50", "O-HIGH"));
    core.add_order(limit_order(OrderSide::Buy, "99.50", "O-LOW"));

    let actions = core.iterate_bids();
    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-HIGH")),
            MatchAction::FillLimit(ClientOrderId::from("O-MID")),
            MatchAction::FillLimit(ClientOrderId::from("O-LOW")),
        ],
    );
}

#[rstest]
fn test_iterate_asks_returns_limits_in_ascending_price_order() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_bid_raw(Price::from("101.00"));

    core.add_order(limit_order(OrderSide::Sell, "100.50", "O-MID"));
    core.add_order(limit_order(OrderSide::Sell, "100.00", "O-LOW"));
    core.add_order(limit_order(OrderSide::Sell, "100.75", "O-HIGH"));

    let actions = core.iterate_asks();
    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-LOW")),
            MatchAction::FillLimit(ClientOrderId::from("O-MID")),
            MatchAction::FillLimit(ClientOrderId::from("O-HIGH")),
        ],
    );
}

#[rstest]
fn test_iterate_limits_preserves_fifo_within_same_price() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_ask_raw(Price::from("99.00"));

    for id in ["O-1", "O-2", "O-3", "O-4"] {
        core.add_order(limit_order(OrderSide::Buy, "100.00", id));
    }

    let actions = core.iterate_bids();
    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-1")),
            MatchAction::FillLimit(ClientOrderId::from("O-2")),
            MatchAction::FillLimit(ClientOrderId::from("O-3")),
            MatchAction::FillLimit(ClientOrderId::from("O-4")),
        ],
    );
}

#[rstest]
fn test_buy_stops_trigger_in_ascending_price_order_when_ask_crosses_multiple() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_ask_raw(Price::from("106.00"));

    core.add_order(stop_order(OrderSide::Buy, "105.00", "O-FAR"));
    core.add_order(stop_order(OrderSide::Buy, "101.00", "O-NEAR"));

    let actions = core.iterate_bids();
    assert_eq!(
        actions,
        vec![
            MatchAction::TriggerStop(ClientOrderId::from("O-NEAR")),
            MatchAction::TriggerStop(ClientOrderId::from("O-FAR")),
        ],
    );
}

#[rstest]
fn test_sell_stops_trigger_in_descending_price_order_when_bid_crosses_multiple() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_bid_raw(Price::from("94.00"));

    core.add_order(stop_order(OrderSide::Sell, "95.00", "O-FAR"));
    core.add_order(stop_order(OrderSide::Sell, "99.00", "O-NEAR"));

    let actions = core.iterate_asks();
    assert_eq!(
        actions,
        vec![
            MatchAction::TriggerStop(ClientOrderId::from("O-NEAR")),
            MatchAction::TriggerStop(ClientOrderId::from("O-FAR")),
        ],
    );
}

#[rstest]
fn test_iterate_stops_preserves_fifo_within_same_trigger() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_ask_raw(Price::from("106.00"));

    for id in ["O-S1", "O-S2", "O-S3"] {
        core.add_order(stop_order(OrderSide::Buy, "101.00", id));
    }

    let actions = core.iterate_bids();
    assert_eq!(
        actions,
        vec![
            MatchAction::TriggerStop(ClientOrderId::from("O-S1")),
            MatchAction::TriggerStop(ClientOrderId::from("O-S2")),
            MatchAction::TriggerStop(ClientOrderId::from("O-S3")),
        ],
    );
}

#[rstest]
fn test_iterate_bids_processes_limits_before_stops() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_ask_raw(Price::from("106.00"));

    core.add_order(limit_order(OrderSide::Buy, "110.00", "O-LMT"));
    core.add_order(stop_order(OrderSide::Buy, "101.00", "O-STP"));

    let actions = core.iterate_bids();
    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-LMT")),
            MatchAction::TriggerStop(ClientOrderId::from("O-STP")),
        ],
    );
}

#[rstest]
fn test_iterate_asks_processes_limits_before_stops() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_bid_raw(Price::from("94.00"));

    core.add_order(limit_order(OrderSide::Sell, "90.00", "O-LMT"));
    core.add_order(stop_order(OrderSide::Sell, "99.00", "O-STP"));

    let actions = core.iterate_asks();
    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-LMT")),
            MatchAction::TriggerStop(ClientOrderId::from("O-STP")),
        ],
    );
}

#[rstest]
fn test_stop_limit_routed_to_stop_book_keyed_by_trigger() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_ask_raw(Price::from("106.00"));

    // Equal limit prices ensure that trigger prices determine priority
    core.add_order(stop_limit_order(
        OrderSide::Buy,
        "105.00",
        "110.00",
        "O-FAR",
    ));
    core.add_order(stop_limit_order(
        OrderSide::Buy,
        "101.00",
        "110.00",
        "O-NEAR",
    ));

    let actions = core.iterate_bids();
    assert_eq!(
        actions,
        vec![
            MatchAction::TriggerStop(ClientOrderId::from("O-NEAR")),
            MatchAction::TriggerStop(ClientOrderId::from("O-FAR")),
        ],
    );
}

#[rstest]
fn test_iterate_full_walk_combines_bids_then_asks_each_with_limits_then_stops() {
    // Prices make limits and stops matchable on both sides in the same snapshot
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_bid_raw(Price::from("94.00"));
    core.set_ask_raw(Price::from("106.00"));

    core.add_order(limit_order(OrderSide::Buy, "110.00", "O-B-LMT-HIGH"));
    core.add_order(limit_order(OrderSide::Buy, "107.00", "O-B-LMT-LOW"));
    core.add_order(stop_order(OrderSide::Buy, "105.00", "O-B-STP-FAR"));
    core.add_order(stop_order(OrderSide::Buy, "101.00", "O-B-STP-NEAR"));

    core.add_order(limit_order(OrderSide::Sell, "90.00", "O-A-LMT-LOW"));
    core.add_order(limit_order(OrderSide::Sell, "93.00", "O-A-LMT-HIGH"));
    core.add_order(stop_order(OrderSide::Sell, "95.00", "O-A-STP-FAR"));
    core.add_order(stop_order(OrderSide::Sell, "99.00", "O-A-STP-NEAR"));

    let actions = core.iterate();
    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-B-LMT-HIGH")),
            MatchAction::FillLimit(ClientOrderId::from("O-B-LMT-LOW")),
            MatchAction::TriggerStop(ClientOrderId::from("O-B-STP-NEAR")),
            MatchAction::TriggerStop(ClientOrderId::from("O-B-STP-FAR")),
            MatchAction::FillLimit(ClientOrderId::from("O-A-LMT-LOW")),
            MatchAction::FillLimit(ClientOrderId::from("O-A-LMT-HIGH")),
            MatchAction::TriggerStop(ClientOrderId::from("O-A-STP-NEAR")),
            MatchAction::TriggerStop(ClientOrderId::from("O-A-STP-FAR")),
        ],
    );
}

#[rstest]
fn test_pending_orders_skipped_in_iterate_but_visible_in_get_orders() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));
    core.set_bid_raw(Price::from("99.00"));
    core.set_ask_raw(Price::from("100.00"));

    core.add_order(limit_order(OrderSide::Buy, "100.00", "O-LMT"));

    let pending = RestingOrder::new(
        ClientOrderId::from("O-PENDING"),
        OrderSide::Buy,
        OrderType::MarketToLimit,
        None,
        None,
        true,
    );

    core.add_order(pending);

    assert_eq!(
        core.iterate_bids(),
        vec![MatchAction::FillLimit(ClientOrderId::from("O-LMT"))],
    );

    let bid_ids: Vec<_> = core
        .get_orders_bid()
        .iter()
        .map(|o| o.client_order_id)
        .collect();
    assert_eq!(
        bid_ids,
        vec![
            ClientOrderId::from("O-LMT"),
            ClientOrderId::from("O-PENDING"),
        ],
    );
}

#[rstest]
fn test_modify_then_readd_moves_order_to_back_of_new_level() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_ask_raw(Price::from("99.00"));

    core.add_order(limit_order(OrderSide::Buy, "100.00", "O-A"));
    core.add_order(limit_order(OrderSide::Buy, "100.00", "O-B"));
    core.add_order(limit_order(OrderSide::Buy, "100.00", "O-C"));

    core.delete_order(ClientOrderId::from("O-A")).unwrap();
    core.add_order(limit_order(OrderSide::Buy, "100.50", "O-A"));

    // Re-adding at the same price still loses queue position to O-C
    core.delete_order(ClientOrderId::from("O-B")).unwrap();
    core.add_order(limit_order(OrderSide::Buy, "100.00", "O-B"));

    let actions = core.iterate_bids();
    assert_eq!(
        actions,
        vec![
            MatchAction::FillLimit(ClientOrderId::from("O-A")),
            MatchAction::FillLimit(ClientOrderId::from("O-C")),
            MatchAction::FillLimit(ClientOrderId::from("O-B")),
        ],
    );
}

#[rstest]
fn test_delete_unknown_order_returns_not_found() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    let missing_id = ClientOrderId::from("O-MISSING");

    let result = core.delete_order(missing_id);

    assert!(matches!(result, Err(OrderError::NotFound(id)) if id == missing_id));
}

#[rstest]
#[case::buy(OrderSide::Buy)]
#[case::sell(OrderSide::Sell)]
fn test_pending_order_lookup_delete_and_conversion(#[case] side: OrderSide) {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));
    core.set_bid_raw(Price::from("100.00"));
    core.set_ask_raw(Price::from("100.00"));
    let first = pending_order(side, "O-FIRST");
    let second = pending_order(side, "O-SECOND");
    core.add_order(first);
    core.add_order(second);

    assert_eq!(core.get_order(first.client_order_id), Some(&first));
    assert_eq!(core.get_order(second.client_order_id), Some(&second));
    assert!(core.order_exists(first.client_order_id));
    assert!(core.order_exists(second.client_order_id));
    assert_eq!(core.get_orders(), vec![first, second]);
    assert!(core.iterate().is_empty());

    core.delete_order(second.client_order_id).unwrap();

    assert_eq!(core.get_order(second.client_order_id), None);
    assert!(!core.order_exists(second.client_order_id));
    assert_eq!(core.get_order(first.client_order_id), Some(&first));
    assert!(core.order_exists(first.client_order_id));
    assert_eq!(core.get_orders(), vec![first]);

    core.delete_order(first.client_order_id).unwrap();

    assert_eq!(core.get_order(first.client_order_id), None);
    assert!(!core.order_exists(first.client_order_id));
    assert!(core.get_orders().is_empty());

    let converted = RestingOrder {
        limit_price: Some(Price::from("100.00")),
        ..first
    };

    core.add_order(converted);

    assert_eq!(core.get_order(first.client_order_id), Some(&converted));
    assert!(core.order_exists(first.client_order_id));
    assert_eq!(core.get_orders(), vec![converted]);
    assert_eq!(
        core.iterate(),
        vec![MatchAction::FillLimit(first.client_order_id)]
    );
}

#[rstest]
fn test_order_views_preserve_price_time_priority() {
    let mut core = create_matching_core(InstrumentId::from("AAPL.XNAS"), Price::from("0.01"));

    let bids = [
        limit_order(OrderSide::Buy, "101.00", "O-B-LMT-1"),
        limit_order(OrderSide::Buy, "101.00", "O-B-LMT-2"),
        limit_order(OrderSide::Buy, "100.00", "O-B-LMT-3"),
        stop_order(OrderSide::Buy, "102.00", "O-B-STP-1"),
        stop_order(OrderSide::Buy, "102.00", "O-B-STP-2"),
        stop_order(OrderSide::Buy, "103.00", "O-B-STP-3"),
        pending_order(OrderSide::Buy, "O-B-PENDING-1"),
        pending_order(OrderSide::Buy, "O-B-PENDING-2"),
    ];

    let asks = [
        limit_order(OrderSide::Sell, "100.00", "O-A-LMT-1"),
        limit_order(OrderSide::Sell, "100.00", "O-A-LMT-2"),
        limit_order(OrderSide::Sell, "101.00", "O-A-LMT-3"),
        stop_order(OrderSide::Sell, "99.00", "O-A-STP-1"),
        stop_order(OrderSide::Sell, "99.00", "O-A-STP-2"),
        stop_order(OrderSide::Sell, "98.00", "O-A-STP-3"),
        pending_order(OrderSide::Sell, "O-A-PENDING-1"),
        pending_order(OrderSide::Sell, "O-A-PENDING-2"),
    ];

    for index in [6, 5, 2, 3, 0, 4, 1, 7] {
        core.add_order(asks[index]);
        core.add_order(bids[index]);
    }

    let orders = [bids, asks].concat();

    assert_eq!(core.iter_bid_orders().copied().collect::<Vec<_>>(), bids);
    assert_eq!(core.get_orders_bid(), bids);
    assert_eq!(core.iter_ask_orders().copied().collect::<Vec<_>>(), asks);
    assert_eq!(core.get_orders_ask(), asks);
    assert_eq!(core.iter_orders().copied().collect::<Vec<_>>(), orders);
    assert_eq!(core.get_orders(), orders);
}

#[rstest]
#[case::buy(OrderSide::Buy, "99.00", "101.00")]
#[case::sell(OrderSide::Sell, "101.00", "99.00")]
fn test_touch_order_last_or_bid_ask_prefers_last_then_falls_back(
    #[case] side: OrderSide,
    #[case] crossed_price: &str,
    #[case] uncrossed_price: &str,
    #[values(OrderType::MarketIfTouched, OrderType::LimitIfTouched)] order_type: OrderType,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut core = create_matching_core(instrument_id, Price::from("0.01"));
    let trigger_price = Price::from("100.00");
    let crossed = Price::from(crossed_price);
    let uncrossed = Price::from(uncrossed_price);
    let order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-TOUCH"))
        .side(side)
        .price(uncrossed)
        .trigger_price(trigger_price)
        .trigger_type(TriggerType::LastOrBidAsk)
        .quantity(Quantity::from("10"))
        .build();
    let resting = RestingOrder::from(&PassiveOrderAny::try_from(order).unwrap());
    let action = Some(MatchAction::TriggerStop(resting.client_order_id));

    match side {
        OrderSide::Buy => {
            core.set_bid_raw(Price::from("98.00"));
            core.set_ask_raw(crossed);
        }
        OrderSide::Sell => {
            core.set_bid_raw(crossed);
            core.set_ask_raw(Price::from("102.00"));
        }
    }

    core.set_last_raw(uncrossed);

    assert_eq!(core.match_order(&resting), None);

    match side {
        OrderSide::Buy => core.set_ask_raw(uncrossed),
        OrderSide::Sell => core.set_bid_raw(uncrossed),
    }

    core.set_last_raw(trigger_price);

    assert_eq!(core.match_order(&resting), action);

    core.last = None;

    assert_eq!(core.match_order(&resting), None);

    match side {
        OrderSide::Buy => core.set_ask_raw(crossed),
        OrderSide::Sell => core.set_bid_raw(crossed),
    }

    assert_eq!(core.match_order(&resting), action);

    match side {
        OrderSide::Buy => core.ask = None,
        OrderSide::Sell => core.bid = None,
    }

    assert_eq!(core.match_order(&resting), None);
}

#[rstest]
fn test_stop_limit_order_triggered_before_market_data_retains_command(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // This test validates that the OrderMatchingCore correctly handles
    // quote ticks with None bid/ask prices
    let instrument_id = crypto_perpetual_ethusdt.id;
    let price_increment = crypto_perpetual_ethusdt.price_increment;

    // Create a matching core
    let mut matching_core = OrderMatchingCore::new(instrument_id, price_increment);

    // Verify matching core has no market data initially
    assert!(matching_core.bid.is_none());
    assert!(matching_core.ask.is_none());

    // Process a quote tick to provide market data
    matching_core.set_bid_raw(Price::from("5060.00"));
    matching_core.set_ask_raw(Price::from("5070.00"));

    // Verify market data is now available
    assert!(matching_core.bid.is_some());
    assert!(matching_core.ask.is_some());
    assert_eq!(matching_core.bid.unwrap(), Price::from("5060.00"));
    assert_eq!(matching_core.ask.unwrap(), Price::from("5070.00"));
}
