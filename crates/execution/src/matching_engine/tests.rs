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

#[path = "../../tests/common/matching_engine.rs"]
mod fixtures;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
};

use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::execution::{CancelAllOrders, CancelOrder, ModifyOrder},
};
use nautilus_core::{UUID4, UnixNanos, correctness::CorrectnessError};
use nautilus_model::{
    data::{
        Bar, BarType, DEPTH10_LEN, IndexPriceUpdate, InstrumentClose, MarkPriceUpdate,
        OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        option_chain::OptionGreeks,
        order::{BookOrder, OrderId},
    },
    enums::{
        AccountType, AggressorSide, BookAction, BookType, ContingencyType, InstrumentCloseType,
        LiquiditySide, OmsType, OptionKind, OrderSide, OrderStatus, OrderType, PositionSide,
        RecordFlag, SettlementType, TimeInForce, TrailingOffsetType, TriggerType,
    },
    events::{
        OrderEventAny, OrderEventType, OrderReleased,
        order::spec::{OrderPendingCancelSpec, OrderPendingUpdateSpec},
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, VenueOrderId},
    instruments::{
        Instrument, InstrumentAny,
        stubs::{
            crypto_option_btc_deribit, crypto_perpetual_ethusdt, currency_pair_ethusdt,
            equity_aapl, futures_contract_es, futures_spread_es, index_instrument_spx,
            option_contract_appl, tokenized_asset_aaplx,
        },
    },
    orderbook::OrderBook,
    orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
    types::{
        Currency, Money, Price, Quantity, fixed::FIXED_PRECISION, price::PriceRaw,
        quantity::QuantityRaw,
    },
};
use proptest::prelude::*;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use strum::IntoEnumIterator;
use ustr::Ustr;

pub(super) use self::fixtures::{TestBookFillModel, pending_position_fill};
use self::fixtures::{build_book_engine, get_queue_engine};
use super::{
    BarTickSizes, OrderMatchingEngine, Position, PositionId, PostMatchOrderAction,
    order_precision_valid, post_match_order_action,
};
use crate::{
    matching_engine::config::{OrderMatchingEngineConfig, OrderPriorityResetPolicy},
    models::{
        fee::{FeeModel, FeeModelAny, FeeModelHandle, MakerTakerFeeModel},
        fill::{FillModel, FillModelHandle},
    },
};

// Caches the order before processing, as the execution engine does
pub(super) fn process_cached_order(
    engine: &mut OrderMatchingEngine,
    order: &mut OrderAny,
    account_id: AccountId,
) {
    if !engine.cache.borrow().order_exists(&order.client_order_id()) {
        engine
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    engine.process_order(order, account_id);
}

fn assert_valid_bar_tick_sizes(volume: Quantity, size_increment: Quantity) {
    let sizes = BarTickSizes::from_volume(volume, size_increment);
    let total_raw = sizes.open.raw() + sizes.high.raw() + sizes.low.raw() + sizes.close.raw();
    assert!(total_raw <= volume.raw());

    for quantity in [sizes.open, sizes.high, sizes.low, sizes.close] {
        assert_eq!(quantity.precision, volume.precision);
        assert!(
            OrderMatchingEngine::quantity_matches_precision(quantity, volume.precision),
            "bar tick quantity {quantity} not aligned to precision {}",
            volume.precision,
        );
        assert!(
            size_increment.is_zero() || quantity.raw().is_multiple_of(size_increment.raw()),
            "bar tick quantity {quantity} not aligned to increment {size_increment}",
        );
    }

    if size_increment.is_positive() {
        assert!(
            volume.raw() - total_raw < size_increment.raw(),
            "bar tick split left {} raw units from volume {volume} and increment {size_increment}",
            volume.raw() - total_raw,
        );
    }
}

#[rstest]
#[case::lower(0, FIXED_PRECISION, true)]
#[case::equal(FIXED_PRECISION, FIXED_PRECISION, true)]
#[case::excess(3, 2, false)]
#[case::native_equal(18, 18, true)]
#[case::native_lower(17, 18, false)]
#[case::native_shared_lower(FIXED_PRECISION, 18, false)]
fn test_order_precision_valid(#[case] actual: u8, #[case] expected: u8, #[case] accepted: bool) {
    assert_eq!(order_precision_valid(actual, expected), accepted);
}

#[rstest]
#[case("100.009", "100.011", "100.000", true)]
#[case("100.009", "100.020", "100.008", false)]
#[case("100.010", "100.020", "100.000", false)]
fn test_bar_high_first_preserves_stored_distances(
    #[case] open: &str,
    #[case] high: &str,
    #[case] low: &str,
    #[case] expected: bool,
) {
    let mut engine = OrderMatchingEngine::new(
        InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(Cache::default())),
        OrderMatchingEngineConfig::default(),
    );
    engine.config.bar_adaptive_high_low_ordering = true;
    let mut prices = [Price::from(open), Price::from(high), Price::from(low)];
    for price in &mut prices {
        price.precision = 2;
    }

    let bar = Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        prices[0],
        prices[1],
        prices[2],
        prices[0],
        Quantity::from("1.000"),
        1.into(),
        1.into(),
    );
    assert_eq!(engine.bar_high_first(&bar), expected);
}

#[rstest]
fn test_post_match_order_action_does_not_clone_no_maintenance_order() {
    let order = post_match_limit_order();
    let clone_count = Cell::new(0);
    let action = post_match_order_action(&order, true, UnixNanos::from(1_u64), |order| {
        clone_count.set(clone_count.get() + 1);
        order.clone()
    });

    assert!(matches!(action, PostMatchOrderAction::NoMaintenance));
    assert_eq!(clone_count.get(), 0);
}

#[rstest]
#[case::spread(
    InstrumentAny::FuturesSpread(nautilus_model::instruments::stubs::futures_spread_es()),
    0
)]
#[case::outright(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()), 1)]
fn test_pending_fills_exclude_instruments_without_positions(
    #[case] instrument: InstrumentAny,
    #[case] expected_pending: usize,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let (order, fill) = pending_position_fill(
        &instrument,
        PositionId::from("POSITION-001"),
        "OPEN",
        OrderSide::Buy,
        "1",
    );
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    engine.record_pending_fill(&fill);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(fill))
        .unwrap();
    engine.purge_applied_fills();
    assert_eq!(engine.pending_fills.len(), expected_pending);
}

#[rstest]
fn test_iterate_purges_pending_fill_after_position_acknowledgement() {
    let (mut engine, _) = custom_book_engine(BookType::L1_MBP, false, false);
    let mut order = post_match_limit_order();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

    let instrument = engine.instrument.clone();
    let cache = engine.cache.clone();
    let position_id = PositionId::from("POSITION-001");
    engine.set_event_handler(Rc::new(move |event| {
        let mut cache = cache.borrow_mut();
        cache.update_order(&event).unwrap();

        let OrderEventAny::Filled(mut fill) = event else {
            panic!("Expected limit fill")
        };

        fill.position_id = Some(position_id);
        let position = Position::new(&instrument, fill);
        cache.add_position(&position, OmsType::Netting).unwrap();
    }));

    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        order.price().unwrap(),
        order.quantity(),
        AggressorSide::NoAggressor,
        TradeId::from("MATCH"),
        2.into(),
        2.into(),
    ));

    let cache = engine.cache.borrow();
    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        order.quantity()
    );
    assert!(engine.pending_fills.is_empty());
}

#[rstest]
fn test_pending_fills_wait_for_position_acknowledgement(
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
    #[values(OrderSide::Buy, OrderSide::Sell)] closing_side: OrderSide,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        oms_type,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let position_id = PositionId::from("POSITION-001");

    let opening_side = if closing_side == OrderSide::Buy {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    };

    let (opening, opening_fill) =
        pending_position_fill(&instrument, position_id, "OPEN", opening_side, "0.500");
    let (closing, first_fill) = pending_position_fill(
        &instrument,
        position_id,
        "CLOSE-FIRST",
        closing_side,
        "0.400",
    );
    let (_, second_fill) = pending_position_fill(
        &instrument,
        position_id,
        "CLOSE-SECOND",
        closing_side,
        "0.100",
    );
    let (unrelated, unrelated_fill) = pending_position_fill(
        &instrument,
        PositionId::from("POSITION-002"),
        "UNRELATED",
        closing_side,
        "0.200",
    );
    let position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_order(opening, None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position, oms_type)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(closing.clone(), Some(position_id), None, false)
        .unwrap();
    engine.record_pending_fill(&first_fill);
    cache
        .borrow_mut()
        .add_order(unrelated, None, None, false)
        .unwrap();
    engine.record_pending_fill(&unrelated_fill);
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("0.100")
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(first_fill.clone()))
        .unwrap();
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("0.100")
    );
    let position = cache
        .borrow_mut()
        .update_position_from_fill(position_id, &first_fill)
        .unwrap();
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("0.100")
    );
    assert!(!engine.pending_fills.contains_key(&first_fill.trade_id));

    engine.record_pending_fill(&second_fill);
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("0.000")
    );
    engine.reset();
    assert!(engine.pending_fills.is_empty());
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("0.100")
    );
}

#[rstest]
#[case::currency_pair_base_fee(InstrumentAny::CurrencyPair(currency_pair_ethusdt()), true, 0.89)]
#[case::currency_pair_quote_fee(InstrumentAny::CurrencyPair(currency_pair_ethusdt()), false, 0.90)]
#[case::tokenized_asset_base_fee(
    InstrumentAny::TokenizedAsset(tokenized_asset_aaplx()),
    true,
    0.89
)]
#[case::tokenized_asset_quote_fee(
    InstrumentAny::TokenizedAsset(tokenized_asset_aaplx()),
    false,
    0.90
)]
fn test_pending_spot_fills_include_base_currency_commission(
    #[case] instrument: InstrumentAny,
    #[case] base_fee: bool,
    #[case] expected: f64,
) {
    let qty = |value: f64| Quantity::new(value, instrument.size_precision());
    let commission_currency = if base_fee {
        instrument.base_currency().unwrap()
    } else {
        instrument.quote_currency()
    };

    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let position_id = PositionId::from("POSITION-001");
    let (opening, opening_fill) = pending_position_fill(
        &instrument,
        position_id,
        "OPEN",
        OrderSide::Buy,
        &qty(0.5).to_string(),
    );
    let (_, mut increase_fill) = pending_position_fill(
        &instrument,
        position_id,
        "INCREASE",
        OrderSide::Buy,
        &qty(0.4).to_string(),
    );
    let (closing, _) = pending_position_fill(
        &instrument,
        position_id,
        "CLOSE",
        OrderSide::Sell,
        &qty(1.0).to_string(),
    );
    increase_fill.commission = Some(Money::new(0.01, commission_currency));
    let position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_order(opening, None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    engine.record_pending_fill(&increase_fill);
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        qty(expected)
    );
    let position = cache
        .borrow_mut()
        .update_position_from_fill(position_id, &increase_fill)
        .unwrap();
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        qty(expected)
    );
    assert!(engine.pending_fills.is_empty());
}

#[rstest]
fn test_pending_fills_survive_position_flip_and_archive_acknowledgement() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let position_id = PositionId::from("POSITION-001");
    let (opening, opening_fill) =
        pending_position_fill(&instrument, position_id, "OPEN", OrderSide::Buy, "10.000");
    let (flipping, flip_fill) =
        pending_position_fill(&instrument, position_id, "FLIP", OrderSide::Sell, "15.000");
    let (closing, close_fill) =
        pending_position_fill(&instrument, position_id, "CLOSE", OrderSide::Buy, "4.000");

    for order in [opening, flipping, closing.clone()] {
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
    }

    let mut position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    engine.record_pending_fill(&flip_fill);
    engine.record_pending_fill(&close_fill);
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("1.000")
    );

    let (closing_flip, opening_flip) = flip_fill
        .split_for_position_flip(Quantity::from("10.000"), Some(position_id), UUID4::new())
        .unwrap();
    position.apply(&closing_flip);
    cache.borrow_mut().snapshot_position(&position).unwrap();
    let position = Position::new(&instrument, opening_flip);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("1.000")
    );
    assert!(!engine.pending_fills.contains_key(&flip_fill.trade_id));
    assert!(engine.pending_fills.contains_key(&close_fill.trade_id));

    let position = cache
        .borrow_mut()
        .update_position_from_fill(position_id, &close_fill)
        .unwrap();
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("1.000")
    );
    assert!(engine.pending_fills.is_empty());

    let (_, flatten_fill) =
        pending_position_fill(&instrument, position_id, "FLATTEN", OrderSide::Buy, "1.000");
    let (_, reopen_fill) =
        pending_position_fill(&instrument, position_id, "REOPEN", OrderSide::Sell, "3.000");
    engine.record_pending_fill(&flatten_fill);
    engine.record_pending_fill(&reopen_fill);
    cache
        .borrow_mut()
        .update_position_from_fill(position_id, &flatten_fill)
        .unwrap();
    let closed = cache.borrow().position(&position_id).unwrap().clone();
    cache.borrow_mut().snapshot_position(&closed).unwrap();
    let position = Position::new(&instrument, reopen_fill);
    cache
        .borrow_mut()
        .add_position_without_order(&position, OmsType::Netting)
        .unwrap();
    assert_eq!(
        engine
            .position_quantity_remaining(&closing, Some(&position))
            .unwrap(),
        Quantity::from("3.000")
    );
    assert!(engine.pending_fills.is_empty());
}

#[rstest]
#[case(("0.000", "0.000"), (None, None), "open", (["6.000", "4.000"], [Some("6.000"), Some("4.000")]), false)]
#[case(("2.000", "3.000"), (None, None), "open", (["8.000", "6.000"], [Some("9.000"), Some("7.000")]), false)]
#[case(("2.000", "3.000"), (Some("7.000"), Some("6.000")), "open", (["7.000", "6.000"], [Some("6.000"), None]), false)]
#[case(("2.000", "3.000"), (Some("2.000"), None), "open", (["2.000", "2.000"], [None, None]), true)]
#[case(("2.000", "3.000"), (None, Some("3.000")), "open", (["8.000", "6.000"], [Some("3.000"), None]), true)]
#[case(("0.000", "0.000"), (None, None), "closed", (["6.000", "4.000"], [None, None]), false)]
#[case(("0.000", "0.000"), (None, None), "local", (["6.000", "4.000"], [None, None]), false)]
#[case(("0.000", "0.000"), (None, None), "cancellation_unacknowledged", (["6.000", "4.000"], [None, None]), false)]
fn test_position_sync_resizes_mixed_ouo_sibling(
    #[case] filled: (&str, &str),
    #[case] parents: (Option<&str>, Option<&str>),
    #[case] sibling_state: &str,
    #[case] expected: ([&str; 2], [Option<&str>; 2]),
    #[case] first_cancel: bool,
    #[values(0, 1, 2)] delivery: usize,
    #[values(false, true)] support_contingent_orders: bool,
) {
    let (source_filled, sibling_filled) = filled;
    let (source_parent, sibling_parent) = parents;
    let (source_quantities, sibling_updates) = expected;
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let position_id = PositionId::from("MIXED-POSITION");
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            support_contingent_orders,
            ..Default::default()
        },
    );

    let opening_quantity =
        Quantity::from("10.000") + Quantity::from(source_filled) + Quantity::from(sibling_filled);
    let (opening, opening_fill) = pending_position_fill(
        &instrument,
        position_id,
        "MIXED-OPEN",
        OrderSide::Buy,
        &opening_quantity.to_string(),
    );
    let mut position = Position::new(&instrument, opening_fill.clone());
    engine
        .account_ids
        .insert(position.trader_id, position.account_id);
    cache
        .borrow_mut()
        .add_order(opening, Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(opening_fill))
        .unwrap();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        handler_cache.borrow_mut().update_order(&event).unwrap();
    }));

    for (id, sibling, reduce_only, filled, parent_quantity) in [
        ("MIXED-A", "MIXED-B", true, source_filled, source_parent),
        ("MIXED-B", "MIXED-A", false, sibling_filled, sibling_parent),
    ] {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);

        if let Some(quantity) = parent_quantity {
            let parent_id = format!("{id}-PARENT");
            let (parent, mut fill) = pending_position_fill(
                &instrument,
                position_id,
                &parent_id,
                OrderSide::Buy,
                quantity,
            );
            fill.venue_order_id = VenueOrderId::from(parent_id.as_str());
            cache
                .borrow_mut()
                .add_order(parent, Some(position_id), None, false)
                .unwrap();
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(fill))
                .unwrap();
            builder.parent_order_id(ClientOrderId::from(parent_id));
        }

        let mut order = builder
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(id))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.000"))
            .price(Price::from("2000.00"))
            .reduce_only(reduce_only)
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![ClientOrderId::from(sibling)])
            .submit(sibling_state != "local" || reduce_only)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), Some(position_id), None, false)
            .unwrap();

        if sibling_state != "local" || reduce_only {
            engine.accept_order(&mut order);
        }

        if Quantity::from(filled).non_zero() {
            let (_, mut fill) =
                pending_position_fill(&instrument, position_id, id, OrderSide::Sell, filled);
            fill.venue_order_id = order.venue_order_id().unwrap();
            fill.order_type = OrderType::Limit;
            position.apply(&fill);
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(fill))
                .unwrap();
        }

        if !reduce_only && sibling_state == "closed" {
            engine.cancel_order(&order, Some(false));
        }
    }

    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if delivery == 0 {
            apply_order_and_position_event(&handler_cache, position_id, &event);
        }

        events_handler.borrow_mut().push(event);
    }));

    if sibling_state == "cancellation_unacknowledged" {
        let sibling = engine
            .order_snapshot(ClientOrderId::from("MIXED-B"))
            .unwrap();
        engine.cancel_order(&sibling, Some(false));
    }

    let (closing, _) = pending_position_fill(
        &instrument,
        position_id,
        "MIXED-CLOSE",
        OrderSide::Sell,
        "10.000",
    );
    cache
        .borrow_mut()
        .add_order(closing.clone(), Some(position_id), None, false)
        .unwrap();
    let mut acknowledged = 0;
    let mut source_quantity = Quantity::from("10.000");
    let mut sibling_quantity = Quantity::from("10.000");
    let mut source_canceled = false;
    let mut sibling_canceled = matches!(sibling_state, "closed" | "cancellation_unacknowledged");

    for (step, (quantity, remaining)) in
        [("4.000", "6.000"), ("2.000", "4.000"), ("4.000", "0.000")]
            .into_iter()
            .enumerate()
    {
        let start = events.borrow().len();
        engine
            .apply_fills(
                &closing,
                &[(Price::from("1000.00"), Quantity::from(quantity))],
                LiquiditySide::Taker,
                Some(position_id),
                Some(&position),
                None,
                None,
                false,
            )
            .unwrap();
        let mut expected = vec![("fill", "MIXED-CLOSE", Quantity::from(quantity))];

        if !source_canceled {
            if step < 2 {
                let target = if support_contingent_orders {
                    Quantity::from(source_quantities[step])
                } else {
                    Quantity::from(source_filled) + Quantity::from(remaining)
                };

                if target != source_quantity {
                    expected.push(("update", "MIXED-A", target));
                    source_quantity = target;

                    if support_contingent_orders && source_parent == Some(source_filled) {
                        expected.push(("cancel", "MIXED-A", Quantity::zero(3)));
                        source_canceled = true;

                        if !sibling_canceled && sibling_state != "local" {
                            expected.push(("cancel", "MIXED-B", Quantity::zero(3)));
                            sibling_canceled = true;
                        }
                    } else if support_contingent_orders {
                        if let Some(target) = sibling_updates[step] {
                            sibling_quantity = Quantity::from(target);
                            expected.push(("update", "MIXED-B", sibling_quantity));
                        }

                        if step == 0 && first_cancel {
                            expected.push(("cancel", "MIXED-B", Quantity::zero(3)));
                            sibling_canceled = true;
                        }
                    }
                }
            } else {
                expected.push(("cancel", "MIXED-A", Quantity::zero(3)));
                source_canceled = true;

                if support_contingent_orders && !sibling_canceled && sibling_state != "local" {
                    expected.push(("cancel", "MIXED-B", Quantity::zero(3)));
                    sibling_canceled = true;
                }
            }
        }

        let recorded = events.borrow();

        let actual: Vec<_> = recorded[start..]
            .iter()
            .map(|event| match event {
                OrderEventAny::Filled(fill) => {
                    assert_eq!(fill.last_px, Price::from("1000.00"));
                    ("fill", fill.client_order_id.as_str(), fill.last_qty)
                }
                OrderEventAny::Updated(update) => {
                    assert_eq!(update.price, Some(Price::from("2000.00")));
                    assert_eq!(update.trigger_price, None);
                    ("update", update.client_order_id.as_str(), update.quantity)
                }
                OrderEventAny::Canceled(cancel) => {
                    ("cancel", cancel.client_order_id.as_str(), Quantity::zero(3))
                }
                other => panic!("Unexpected event {other:?}"),
            })
            .collect();

        assert_eq!(actual, expected);
        drop(recorded);

        if delivery == 2 {
            let end = events.borrow().len() - 1;
            for event in &events.borrow()[acknowledged..end] {
                apply_order_and_position_event(&cache, position_id, event);
            }

            acknowledged = end;
        }

        let before = events.borrow().len();
        let ids = engine.reduce_only_order_ids(position_id);
        engine
            .sync_reduce_only_orders(&closing, Some(&position), &ids)
            .unwrap();
        assert_eq!(events.borrow().len(), before);
    }

    if delivery != 0 {
        for event in &events.borrow()[acknowledged..] {
            apply_order_and_position_event(&cache, position_id, event);
        }
    }

    let cache = cache.borrow();
    for (id, filled, quantity, canceled) in [
        ("MIXED-A", source_filled, source_quantity, source_canceled),
        (
            "MIXED-B",
            sibling_filled,
            sibling_quantity,
            sibling_canceled,
        ),
    ] {
        let order = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.filled_qty(), Quantity::from(filled));
        assert_eq!(order.leaves_qty(), quantity - Quantity::from(filled));
        assert_eq!(
            order.status(),
            if canceled {
                OrderStatus::Canceled
            } else if sibling_state == "local" {
                OrderStatus::Initialized
            } else if Quantity::from(filled).is_zero() {
                OrderStatus::Accepted
            } else {
                OrderStatus::PartiallyFilled
            }
        );
        assert_eq!(
            engine.order_exists(order.client_order_id()),
            !canceled && sibling_state != "local"
        );
    }

    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from("0.000")
    );
    assert_eq!(
        cache.position(&position_id).unwrap().side,
        PositionSide::Flat
    );
}

#[rstest]
#[case("5.000", "5.000", false)]
#[case("10.000", "0.000", true)]
fn test_position_sync_handles_unacknowledged_sibling_acceptance(
    #[case] closing_quantity: &str,
    #[case] remaining_quantity: &str,
    #[case] canceled: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let position_id = PositionId::from("REENTRANT-POSITION");
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let (opening, opening_fill) = pending_position_fill(
        &instrument,
        position_id,
        "REENTRANT-OPEN",
        OrderSide::Buy,
        "10.000",
    );
    let position = Position::new(&instrument, opening_fill.clone());
    engine
        .account_ids
        .insert(position.trader_id, position.account_id);
    cache
        .borrow_mut()
        .add_order(opening, Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(opening_fill))
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = events.clone();
    let handler_cache = cache.clone();
    let sibling_id = ClientOrderId::from("ACCEPT-B");
    engine.set_event_handler(Rc::new(move |event| {
        let id = match &event {
            OrderEventAny::Accepted(event) => event.client_order_id,
            OrderEventAny::Filled(event) => event.client_order_id,
            OrderEventAny::Canceled(event) => event.client_order_id,
            OrderEventAny::Updated(event) => event.client_order_id,
            other => panic!("Unexpected event {other:?}"),
        };

        let applied =
            id != sibling_id && (!deferred || matches!(event, OrderEventAny::Accepted(_)));

        if applied {
            apply_order_and_position_event(&handler_cache, position_id, &event);
        }

        events_handler.borrow_mut().push((event, applied));
    }));

    for (id, sibling, reduce_only) in [
        ("ACCEPT-A", "ACCEPT-B", true),
        ("ACCEPT-B", "ACCEPT-A", false),
    ] {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(id))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.000"))
            .price(Price::from("2000.00"))
            .reduce_only(reduce_only)
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![ClientOrderId::from(sibling)])
            .submit(true)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), Some(position_id), None, false)
            .unwrap();
        engine.accept_order(&mut order);
    }

    assert_eq!(
        cache.borrow().order(&sibling_id).unwrap().status(),
        OrderStatus::Submitted
    );
    assert!(engine.order_exists(sibling_id));
    let (closing, _) = pending_position_fill(
        &instrument,
        position_id,
        "ACCEPT-CLOSE",
        OrderSide::Sell,
        closing_quantity,
    );
    cache
        .borrow_mut()
        .add_order(closing.clone(), Some(position_id), None, false)
        .unwrap();
    engine
        .apply_fills(
            &closing,
            &[(Price::from("1000.00"), Quantity::from(closing_quantity))],
            LiquiditySide::Taker,
            Some(position_id),
            Some(&position),
            None,
            None,
            false,
        )
        .unwrap();
    let ids = engine.reduce_only_order_ids(position_id);
    engine
        .sync_reduce_only_orders(&closing, Some(&position), &ids)
        .unwrap();
    let events = events.borrow();

    let actual: Vec<_> = events
        .iter()
        .map(|(event, _)| match event {
            OrderEventAny::Accepted(event) => ("accepted", event.client_order_id.as_str()),
            OrderEventAny::Filled(fill) => {
                assert_eq!(fill.last_qty, Quantity::from(closing_quantity));
                assert_eq!(fill.last_px, Price::from("1000.00"));
                ("filled", fill.client_order_id.as_str())
            }
            OrderEventAny::Updated(event) => {
                assert_eq!(event.quantity, Quantity::from("5.000"));
                assert_eq!(event.price, Some(Price::from("2000.00")));
                assert_eq!(event.trigger_price, None);
                ("updated", event.client_order_id.as_str())
            }
            OrderEventAny::Canceled(event) => ("canceled", event.client_order_id.as_str()),
            other => panic!("Unexpected event {other:?}"),
        })
        .collect();

    let mut expected = vec![
        ("accepted", "ACCEPT-A"),
        ("accepted", "ACCEPT-B"),
        ("filled", "ACCEPT-CLOSE"),
    ];

    if canceled {
        expected.extend([("canceled", "ACCEPT-A"), ("canceled", "ACCEPT-B")]);
    } else {
        expected.push(("updated", "ACCEPT-A"));
    }

    assert_eq!(actual, expected);
    assert_eq!(engine.order_exists(sibling_id), !canceled);

    for (event, applied) in events.iter() {
        if !applied {
            apply_order_and_position_event(&cache, position_id, event);
        }
    }

    let cache = cache.borrow();
    for id in ["ACCEPT-A", "ACCEPT-B"] {
        let order = cache.order(&ClientOrderId::from(id)).unwrap();

        let quantity = Quantity::from(if !canceled && id == "ACCEPT-A" {
            "5.000"
        } else {
            "10.000"
        });

        assert_eq!(
            order.status(),
            if canceled {
                OrderStatus::Canceled
            } else {
                OrderStatus::Accepted
            }
        );
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
        assert_eq!(order.leaves_qty(), quantity);
    }

    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from(remaining_quantity)
    );
    assert_eq!(
        cache.position(&position_id).unwrap().side,
        if canceled {
            PositionSide::Flat
        } else {
            PositionSide::Long
        }
    );
}

#[rstest]
fn test_position_sync_mixed_ouo_does_not_match_recursively(#[values(0, 1, 2)] delivery: usize) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let position_id = PositionId::from("REENTRANT-POSITION");
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let (opening, opening_fill) = pending_position_fill(
        &instrument,
        position_id,
        "REENTRANT-OPEN",
        OrderSide::Buy,
        "10.000",
    );
    let position = Position::new(&instrument, opening_fill.clone());
    engine
        .account_ids
        .insert(position.trader_id, position.account_id);
    cache
        .borrow_mut()
        .add_order(opening, Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(opening_fill))
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    for (id, price, size) in [(1, "1000.00", "1.000"), (2, "999.00", "9.000")] {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                instrument.id(),
                BookAction::Add,
                BookOrder::new(OrderSide::Buy, Price::from(price), Quantity::from(size), id),
                0,
                id,
                UnixNanos::from(id),
                UnixNanos::from(id),
            ))
            .unwrap();
    }

    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if delivery == 0 || matches!(event, OrderEventAny::Accepted(_)) {
            apply_order_and_position_event(&handler_cache, position_id, &event);
        }

        events_handler.borrow_mut().push(event);
    }));

    for (id, sibling, reduce_only) in [
        ("REENTRANT-A", "REENTRANT-B", true),
        ("REENTRANT-B", "REENTRANT-A", false),
    ] {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(id))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.000"))
            .price(Price::from("999.00"))
            .reduce_only(reduce_only)
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![ClientOrderId::from(sibling)])
            .submit(true);
        let mut order = builder.build();
        order.set_liquidity_side(LiquiditySide::Taker);
        cache
            .borrow_mut()
            .add_order(order.clone(), Some(position_id), None, false)
            .unwrap();
        engine.accept_order(&mut order);
    }

    events.borrow_mut().clear();

    let (mut closing, _) = pending_position_fill(
        &instrument,
        position_id,
        "REENTRANT-CLOSE",
        OrderSide::Sell,
        "4.000",
    );
    cache
        .borrow_mut()
        .add_order(closing.clone(), Some(position_id), None, false)
        .unwrap();
    engine.process_order(&mut closing, position.account_id);
    let mut acknowledged = 0;

    if delivery == 2 {
        for event in &events.borrow()[..5] {
            apply_order_and_position_event(&cache, position_id, event);
        }

        acknowledged = 5;
    }

    assert_eq!(
        engine
            .position_quantity_remaining(
                &closing,
                Some(&cache.borrow().position(&position_id).unwrap())
            )
            .unwrap(),
        Quantity::from("6.000")
    );

    for id in ["REENTRANT-A", "REENTRANT-B"] {
        let order = engine.order_snapshot(ClientOrderId::from(id)).unwrap();
        assert_eq!(order.quantity(), Quantity::from("6.000"));
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
        assert_eq!(order.leaves_qty(), Quantity::from("6.000"));
    }

    let (mut flattening, _) = pending_position_fill(
        &instrument,
        position_id,
        "REENTRANT-FLAT",
        OrderSide::Sell,
        "6.000",
    );
    cache
        .borrow_mut()
        .add_order(flattening.clone(), Some(position_id), None, false)
        .unwrap();
    engine.process_order(&mut flattening, position.account_id);
    let recorded = events.borrow();

    let actual: Vec<_> = recorded
        .iter()
        .map(|event| match event {
            OrderEventAny::Filled(fill) => (
                "fill",
                fill.client_order_id.as_str(),
                fill.last_qty,
                Some(fill.last_px),
            ),
            OrderEventAny::Updated(update) => {
                assert_eq!(update.trigger_price, None);
                (
                    "update",
                    update.client_order_id.as_str(),
                    update.quantity,
                    update.price,
                )
            }
            OrderEventAny::Canceled(cancel) => (
                "cancel",
                cancel.client_order_id.as_str(),
                Quantity::zero(3),
                None,
            ),
            other => panic!("Unexpected event {other:?}"),
        })
        .collect();

    assert_eq!(
        actual,
        vec![
            (
                "fill",
                "REENTRANT-CLOSE",
                Quantity::from("1.000"),
                Some(Price::from("1000.00"))
            ),
            (
                "update",
                "REENTRANT-A",
                Quantity::from("9.000"),
                Some(Price::from("999.00"))
            ),
            (
                "update",
                "REENTRANT-B",
                Quantity::from("9.000"),
                Some(Price::from("999.00"))
            ),
            (
                "fill",
                "REENTRANT-CLOSE",
                Quantity::from("3.000"),
                Some(Price::from("999.00"))
            ),
            (
                "update",
                "REENTRANT-A",
                Quantity::from("6.000"),
                Some(Price::from("999.00"))
            ),
            (
                "update",
                "REENTRANT-B",
                Quantity::from("6.000"),
                Some(Price::from("999.00"))
            ),
            (
                "fill",
                "REENTRANT-FLAT",
                Quantity::from("1.000"),
                Some(Price::from("1000.00"))
            ),
            (
                "update",
                "REENTRANT-A",
                Quantity::from("5.000"),
                Some(Price::from("999.00"))
            ),
            (
                "update",
                "REENTRANT-B",
                Quantity::from("5.000"),
                Some(Price::from("999.00"))
            ),
            (
                "fill",
                "REENTRANT-FLAT",
                Quantity::from("5.000"),
                Some(Price::from("999.00"))
            ),
            ("cancel", "REENTRANT-A", Quantity::zero(3), None),
            ("cancel", "REENTRANT-B", Quantity::zero(3), None),
        ]
    );

    if delivery != 0 {
        for event in &recorded[acknowledged..] {
            apply_order_and_position_event(&cache, position_id, event);
        }
    }

    let cache = cache.borrow();
    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from("0.000")
    );
    assert_eq!(
        cache.position(&position_id).unwrap().side,
        PositionSide::Flat
    );

    for id in ["REENTRANT-A", "REENTRANT-B"] {
        let order = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.quantity(), Quantity::from("5.000"));
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
        assert_eq!(order.leaves_qty(), Quantity::from("5.000"));
        assert!(!engine.order_exists(order.client_order_id()));
    }
}

#[rstest]
fn test_position_sync_includes_newly_activated_oto_child(#[values(false, true)] deferred: bool) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let position_id = PositionId::from("ACTIVATION-POSITION");
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let (opening, opening_fill) = pending_position_fill(
        &instrument,
        position_id,
        "ACTIVATION-OPEN",
        OrderSide::Buy,
        "10.000",
    );
    let position = Position::new(&instrument, opening_fill.clone());
    engine
        .account_ids
        .insert(position.trader_id, position.account_id);
    cache
        .borrow_mut()
        .add_order(opening, Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(opening_fill))
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let parent_id = ClientOrderId::from("ACTIVATION-PARENT");
    let child_id = ClientOrderId::from("ACTIVATION-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.000"))
        .price(Price::from("2000.00"))
        .reduce_only(true)
        .parent_order_id(parent_id)
        .submit(true)
        .build();

    for order in [parent.clone(), child] {
        cache
            .borrow_mut()
            .add_order(order, Some(position_id), None, false)
            .unwrap();
    }

    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if !deferred || matches!(event, OrderEventAny::Accepted(_)) {
            apply_order_and_position_event(&handler_cache, position_id, &event);
        }

        events_handler.borrow_mut().push(event);
    }));

    assert!(!engine.order_exists(child_id));

    engine
        .apply_fills(
            &parent,
            &[(Price::from("1000.00"), Quantity::from("2.000"))],
            LiquiditySide::Taker,
            Some(position_id),
            Some(&position),
            None,
            None,
            false,
        )
        .unwrap();

    let events = events.borrow();
    assert_eq!(events.len(), 3);
    assert!(
        matches!(&events[0], OrderEventAny::Filled(fill) if fill.client_order_id == parent_id && fill.last_qty == Quantity::from("2.000"))
    );
    assert!(
        matches!(&events[1], OrderEventAny::Accepted(accepted) if accepted.client_order_id == child_id)
    );

    let OrderEventAny::Updated(update) = &events[2] else {
        panic!("Expected child quantity update")
    };

    assert_eq!(update.client_order_id, child_id);
    assert_eq!(update.quantity, Quantity::from("2.000"));
    assert_eq!(update.price, Some(Price::from("2000.00")));
    assert_eq!(update.trigger_price, None);
    assert!(engine.order_exists(child_id));
    assert_eq!(
        engine.order_snapshot(child_id).unwrap().quantity(),
        Quantity::from("2.000")
    );

    if deferred {
        for event in events.iter() {
            if matches!(event, OrderEventAny::Accepted(_)) {
                continue;
            }

            apply_order_and_position_event(&cache, position_id, event);
        }
    }

    let cache = cache.borrow();
    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from("12.000")
    );
    let child = cache.order(&child_id).unwrap();
    assert_eq!(child.status(), OrderStatus::Accepted);
    assert_eq!(child.quantity(), Quantity::from("2.000"));
    assert_eq!(child.filled_qty(), Quantity::from("0.000"));
    assert_eq!(child.leaves_qty(), Quantity::from("2.000"));
}

fn apply_order_and_position_event(
    cache: &RefCell<Cache>,
    position_id: PositionId,
    event: &OrderEventAny,
) {
    cache.borrow_mut().update_order(event).unwrap();

    if let OrderEventAny::Filled(fill) = event {
        cache
            .borrow_mut()
            .update_position_from_fill(position_id, fill)
            .unwrap();
    }
}

#[rstest]
fn test_pending_modify_updates_acknowledge_individually_and_reset() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("99.00"))
        .submit(true)
        .build();
    let id = order.client_order_id();
    engine.set_event_handler(Rc::new(|_| {}));
    process_cached_order(&mut engine, &mut order, AccountId::from("ACCOUNT-001"));
    let pending = Rc::new(RefCell::new(Vec::new()));
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    for (quantity, price) in [
        (Some(Quantity::from("2.000")), None),
        (None, Some(Price::from("100.00"))),
    ] {
        engine.process_modify(
            &ModifyOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                id,
                None,
                quantity,
                price,
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
                None,
            ),
            AccountId::from("ACCOUNT-001"),
        );
    }

    assert_eq!(pending.borrow().len(), 2);
    cache
        .borrow_mut()
        .update_order(&pending.borrow()[0])
        .unwrap();
    let snapshot = engine.order_snapshot(id).unwrap();
    assert_eq!(snapshot.quantity(), Quantity::from("2.000"));
    assert_eq!(snapshot.price(), Some(Price::from("100.00")));
    assert_eq!(engine.orders.pending_updates.borrow()[&id].len(), 1);
    cache
        .borrow_mut()
        .update_order(&pending.borrow()[1])
        .unwrap();
    engine.iterate(UnixNanos::from(2), AggressorSide::NoAggressor);
    assert!(engine.orders.pending_updates.borrow().is_empty());
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            None,
            Some(Quantity::from("3.000")),
            None,
            None,
            UUID4::new(),
            UnixNanos::from(3),
            None,
            None,
            None,
        ),
        AccountId::from("ACCOUNT-001"),
    );
    assert_eq!(
        engine.order_snapshot(id).unwrap().quantity(),
        Quantity::from("3.000")
    );
    engine.reset();
    assert!(engine.orders.pending_updates.borrow().is_empty());
    assert_eq!(
        engine.order_snapshot(id).unwrap().quantity(),
        Quantity::from("2.000")
    );
}

#[rstest]
#[case::stop_limit(OrderType::StopLimit)]
#[case::limit_if_touched(OrderType::LimitIfTouched)]
#[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
fn test_deferred_limit_style_trigger_rests_as_limit_without_double_trigger(
    #[case] order_type: OrderType,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock.clone(),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let quote = |bid: &str, ask: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("5.000"),
            Quantity::from("5.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    clock.borrow_mut().set_time(UnixNanos::from(1));
    engine.process_quote_tick(&quote("100.00", "101.00", 1));

    let mut order = match order_type {
        OrderType::StopLimit => OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(instrument_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .price(Price::from("96.00"))
            .trigger_price(Price::from("98.00"))
            .trigger_type(TriggerType::BidAsk)
            .submit(true)
            .build(),
        OrderType::LimitIfTouched => OrderTestBuilder::new(OrderType::LimitIfTouched)
            .instrument_id(instrument_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .price(Price::from("102.00"))
            .trigger_price(Price::from("102.00"))
            .trigger_type(TriggerType::MarkPrice)
            .submit(true)
            .build(),
        OrderType::TrailingStopLimit => OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(instrument_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .trailing_offset(dec!(2))
            .limit_offset(dec!(4))
            .trailing_offset_type(TrailingOffsetType::Price)
            .trigger_type(TriggerType::BidAsk)
            .submit(true)
            .build(),
        _ => unreachable!(),
    };

    let id = order.client_order_id();
    let account_id = AccountId::from("ACCOUNT-001");

    let accept_events = Rc::new(RefCell::new(Vec::new()));
    let accept_sink = accept_events.clone();
    engine.set_event_handler(Rc::new(move |event| accept_sink.borrow_mut().push(event)));
    clock.borrow_mut().set_time(UnixNanos::from(2));
    process_cached_order(&mut engine, &mut order, account_id);

    for event in accept_events.borrow().iter() {
        cache.borrow_mut().update_order(event).unwrap();
    }

    accept_events.borrow_mut().clear();

    // Sync initial trailing stop prices into the core before testing deferred triggering
    clock.borrow_mut().set_time(UnixNanos::from(3));
    engine.process_quote_tick(&quote("100.00", "101.00", 3));

    for event in accept_events.borrow().iter() {
        cache.borrow_mut().update_order(event).unwrap();
    }

    // Switch to deferred delivery so canonical cache lags behind matching
    let pending = Rc::new(RefCell::new(Vec::new()));
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));

    let (amended_limit, fill_bid, fill_ask) = match order_type {
        OrderType::LimitIfTouched => ("103.00", "103.50", "105.00"),
        _ => ("96.50", "97.00", "101.00"),
    };

    let send_trigger_tick = |engine: &mut OrderMatchingEngine, ts: u64| {
        clock.borrow_mut().set_time(UnixNanos::from(ts));

        if order_type == OrderType::LimitIfTouched {
            engine.process_mark_price(&MarkPriceUpdate::new(
                instrument_id,
                Price::from("102.00"),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            ));
        } else {
            engine.process_quote_tick(&quote("95.00", "101.00", ts));
        }
    };

    send_trigger_tick(&mut engine, 10);

    let trigger_count = |list: &[OrderEventAny]| {
        list.iter()
            .filter(|e| matches!(e, OrderEventAny::Triggered(_)))
            .count()
    };

    assert_eq!(trigger_count(&pending.borrow()), 1);

    // Canonical cache must remain untouched until the execution engine applies the event
    {
        let cache_ref = cache.borrow();
        let cached = cache_ref.order(&id).unwrap();
        assert_eq!(cached.status(), OrderStatus::Accepted);
        assert_eq!(cached.is_triggered(), Some(false));
    }

    assert_eq!(
        engine.order_snapshot(id).unwrap().is_triggered(),
        Some(true)
    );
    let resting = engine.get_core().get_order(id).unwrap();
    assert_eq!(resting.trigger_price, None);
    assert!(resting.limit_price.is_some());

    // Subsequent market ticks, core resyncs, and modifies before drain must not rearm or re-trigger
    send_trigger_tick(&mut engine, 11);
    engine.resync_core_entry(id);
    clock.borrow_mut().set_time(UnixNanos::from(12));
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument_id,
            id,
            order.venue_order_id(),
            None,
            Some(Price::from(amended_limit)),
            None,
            UUID4::new(),
            UnixNanos::from(12),
            None,
            None,
            None,
        ),
        account_id,
    );
    send_trigger_tick(&mut engine, 13);

    assert_eq!(trigger_count(&pending.borrow()), 1);
    let resting = engine.get_core().get_order(id).unwrap();
    assert_eq!(resting.trigger_price, None);
    assert_eq!(resting.limit_price, Some(Price::from(amended_limit)));

    // Snapshot before drain must preserve Triggered(10) -> Updated(12) dispatch order and ts_last
    let snapshot = engine.order_snapshot(id).unwrap();
    assert_eq!(snapshot.ts_last(), UnixNanos::from(12));
    assert_eq!(snapshot.last_event().event_type(), OrderEventType::Updated);
    let tail: Vec<(OrderEventType, UnixNanos)> = snapshot
        .events()
        .into_iter()
        .rev()
        .take(2)
        .map(|e| (e.event_type(), e.ts_event()))
        .collect();
    assert_eq!(
        tail,
        vec![
            (OrderEventType::Updated, UnixNanos::from(12)),
            (OrderEventType::Triggered, UnixNanos::from(10)),
        ]
    );

    for event in pending.borrow().iter() {
        cache.borrow_mut().update_order(event).unwrap();
    }

    pending.borrow_mut().clear();

    {
        let cache_ref = cache.borrow();
        let cached = cache_ref.order(&id).unwrap();
        assert_eq!(cached.status(), OrderStatus::Triggered);
        assert_eq!(cached.is_triggered(), Some(true));
    }

    clock.borrow_mut().set_time(UnixNanos::from(14));
    engine.iterate(UnixNanos::from(14), AggressorSide::NoAggressor);
    assert!(engine.orders.pending_triggers.borrow().is_empty());

    clock.borrow_mut().set_time(UnixNanos::from(20));
    engine.process_quote_tick(&quote(fill_bid, fill_ask, 20));
    assert_eq!(trigger_count(&pending.borrow()), 0);
    assert!(
        pending
            .borrow()
            .iter()
            .any(|e| matches!(e, OrderEventAny::Filled(_)))
    );
}

#[rstest]
#[case::stop_limit(OrderType::StopLimit)]
#[case::limit_if_touched(OrderType::LimitIfTouched)]
fn test_deferred_immediate_limit_style_trigger_on_submit_rests_and_drains_cleanly(
    #[case] order_type: OrderType,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock.clone(),
        cache.clone(),
        config,
    );

    let quote = |bid: &str, ask: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("5.000"),
            Quantity::from("5.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    let (init_bid, init_ask, trigger_px, limit_px, trigger_type, fill_bid, fill_ask) =
        match order_type {
            OrderType::StopLimit => (
                "95.00",
                "101.00",
                "98.00",
                "96.00",
                TriggerType::BidAsk,
                "97.00",
                "101.00",
            ),
            OrderType::LimitIfTouched => (
                "100.00",
                "101.00",
                "102.00",
                "102.00",
                TriggerType::MarkPrice,
                "103.00",
                "105.00",
            ),
            _ => unreachable!(),
        };

    clock.borrow_mut().set_time(UnixNanos::from(1));
    engine.process_quote_tick(&quote(init_bid, init_ask, 1));

    if order_type == OrderType::LimitIfTouched {
        engine.process_mark_price(&MarkPriceUpdate::new(
            instrument_id,
            Price::from("102.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ));
    }

    let pending = Rc::new(RefCell::new(Vec::new()));
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));

    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .price(Price::from(limit_px))
        .trigger_price(Price::from(trigger_px))
        .trigger_type(trigger_type)
        .submit(true)
        .build();
    let id = order.client_order_id();
    let account_id = AccountId::from("ACCOUNT-001");

    clock.borrow_mut().set_time(UnixNanos::from(2));
    process_cached_order(&mut engine, &mut order, account_id);

    assert_eq!(pending.borrow().len(), 2);
    assert!(matches!(pending.borrow()[0], OrderEventAny::Accepted(_)));
    assert!(matches!(pending.borrow()[1], OrderEventAny::Triggered(_)));
    assert_eq!(order.is_triggered(), Some(true));

    // Canonical cache still holds Submitted until deferred events drain
    {
        let cache_ref = cache.borrow();
        let cached = cache_ref.order(&id).unwrap();
        assert_eq!(cached.status(), OrderStatus::Submitted);
        assert_eq!(cached.is_triggered(), Some(false));
    }

    assert_eq!(
        engine.order_snapshot(id).unwrap().is_triggered(),
        Some(true)
    );
    engine.resync_core_entry(id);

    let resting = engine.get_core().get_order(id).unwrap();
    assert_eq!(resting.trigger_price, None);
    assert_eq!(resting.limit_price, Some(Price::from(limit_px)));

    // Follow-up tick before drain must not emit a duplicate trigger
    clock.borrow_mut().set_time(UnixNanos::from(3));

    if order_type == OrderType::LimitIfTouched {
        engine.process_mark_price(&MarkPriceUpdate::new(
            instrument_id,
            Price::from("102.00"),
            UnixNanos::from(3),
            UnixNanos::from(3),
        ));
    } else {
        engine.process_quote_tick(&quote(init_bid, init_ask, 3));
    }

    assert_eq!(pending.borrow().len(), 2);

    for event in pending.borrow().iter() {
        cache.borrow_mut().update_order(event).unwrap();
    }

    pending.borrow_mut().clear();

    {
        let cache_ref = cache.borrow();
        let cached = cache_ref.order(&id).unwrap();
        assert_eq!(cached.status(), OrderStatus::Triggered);
        assert_eq!(cached.is_triggered(), Some(true));
    }

    clock.borrow_mut().set_time(UnixNanos::from(4));
    engine.process_quote_tick(&quote(fill_bid, fill_ask, 4));
    assert_eq!(pending.borrow().len(), 1);
    assert!(matches!(pending.borrow()[0], OrderEventAny::Filled(_)));
}

#[rstest]
fn test_trigger_limit_style_stop_stops_when_order_closes_during_dispatch() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock.clone(),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let quote = |bid: &str, ask: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("5.000"),
            Quantity::from("5.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    clock.borrow_mut().set_time(UnixNanos::from(1));
    engine.process_quote_tick(&quote("100.00", "101.00", 1));

    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("96.00"))
        .trigger_price(Price::from("98.00"))
        .trigger_type(TriggerType::BidAsk)
        .time_in_force(TimeInForce::Ioc)
        .submit(true)
        .build();
    let id = order.client_order_id();
    let account_id = AccountId::from("ACCOUNT-001");

    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = events.clone();
    engine.set_event_handler(Rc::new(move |event| {
        cache.borrow_mut().update_order(&event).unwrap();

        if matches!(&event, OrderEventAny::Triggered(_)) {
            let cached = cache.borrow().order(&id).unwrap().clone();
            let cancel =
                TestOrderEventStubs::canceled(&cached, account_id, cached.venue_order_id());
            cache.borrow_mut().update_order(&cancel).unwrap();
        }

        sink.borrow_mut().push(event);
    }));

    clock.borrow_mut().set_time(UnixNanos::from(2));
    process_cached_order(&mut engine, &mut order, account_id);
    events.borrow_mut().clear();

    // Bid 95.00 triggers the IOC stop-limit without matching its limit, so closing
    // during dispatch must prevent a duplicate cancel event.
    clock.borrow_mut().set_time(UnixNanos::from(10));
    engine.process_quote_tick(&quote("95.00", "101.00", 10));

    assert_eq!(events.borrow().len(), 1);
    assert!(matches!(events.borrow()[0], OrderEventAny::Triggered(_)));
    assert!(!engine.order_exists(id));
    assert!(engine.orders.pending_triggers.borrow().is_empty());
}

#[rstest]
fn test_deferred_pending_cancel_trigger_purges_once_applied_to_cache() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock.clone(),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let quote = |bid: &str, ask: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("5.000"),
            Quantity::from("5.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    clock.borrow_mut().set_time(UnixNanos::from(1));
    engine.process_quote_tick(&quote("100.00", "101.00", 1));

    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("96.00"))
        .trigger_price(Price::from("98.00"))
        .trigger_type(TriggerType::BidAsk)
        .submit(true)
        .build();
    let id = order.client_order_id();
    let account_id = AccountId::from("ACCOUNT-001");

    let accept_events = Rc::new(RefCell::new(Vec::new()));
    let accept_sink = accept_events.clone();
    engine.set_event_handler(Rc::new(move |event| accept_sink.borrow_mut().push(event)));
    clock.borrow_mut().set_time(UnixNanos::from(2));
    process_cached_order(&mut engine, &mut order, account_id);

    for event in accept_events.borrow().iter() {
        cache.borrow_mut().update_order(event).unwrap();
    }

    let pending_cancel = OrderPendingCancelSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(id)
        .account_id(account_id)
        .venue_order_id(order.venue_order_id().unwrap())
        .ts_event(UnixNanos::from(5))
        .ts_init(UnixNanos::from(5))
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending_cancel))
        .unwrap();

    let pending = Rc::new(RefCell::new(Vec::new()));
    let sink = pending.clone();
    engine.set_event_handler(Rc::new(move |event| sink.borrow_mut().push(event)));

    clock.borrow_mut().set_time(UnixNanos::from(10));
    engine.process_quote_tick(&quote("95.00", "101.00", 10));

    assert_eq!(pending.borrow().len(), 1);
    assert!(matches!(pending.borrow()[0], OrderEventAny::Triggered(_)));
    let snapshot = engine.order_snapshot(id).unwrap();
    assert_eq!(snapshot.status(), OrderStatus::PendingCancel);
    assert_eq!(snapshot.is_triggered(), Some(true));

    // Apply OrderTriggered to cache: status stays PendingCancel while is_triggered is true
    cache
        .borrow_mut()
        .update_order(&pending.borrow()[0])
        .unwrap();

    {
        let cache_ref = cache.borrow();
        let cached = cache_ref.order(&id).unwrap();
        assert_eq!(cached.status(), OrderStatus::PendingCancel);
        assert_eq!(cached.is_triggered(), Some(true));
    }

    // Purge must clear pending_triggers based on is_triggered even when status stays PendingCancel
    clock.borrow_mut().set_time(UnixNanos::from(11));
    engine.iterate(UnixNanos::from(11), AggressorSide::NoAggressor);
    assert!(engine.orders.pending_triggers.borrow().is_empty());
}

#[rstest]
fn test_deferred_resting_stop_trigger_before_accept_drains_rests_and_applies_cleanly() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock.clone(),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let quote = |bid: &str, ask: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("5.000"),
            Quantity::from("5.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    clock.borrow_mut().set_time(UnixNanos::from(1));
    engine.process_quote_tick(&quote("100.00", "101.00", 1));

    let pending = Rc::new(RefCell::new(Vec::new()));
    let sink = pending.clone();
    engine.set_event_handler(Rc::new(move |event| sink.borrow_mut().push(event)));

    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("96.00"))
        .trigger_price(Price::from("98.00"))
        .trigger_type(TriggerType::BidAsk)
        .submit(true)
        .build();
    let id = order.client_order_id();
    let account_id = AccountId::from("ACCOUNT-001");

    // Submit while deferred so OrderAccepted stays queued and cache remains Submitted
    clock.borrow_mut().set_time(UnixNanos::from(2));
    process_cached_order(&mut engine, &mut order, account_id);

    // Trigger on a subsequent tick before OrderAccepted drains to cache
    clock.borrow_mut().set_time(UnixNanos::from(10));
    engine.process_quote_tick(&quote("95.00", "101.00", 10));

    assert_eq!(pending.borrow().len(), 2);
    assert!(matches!(pending.borrow()[0], OrderEventAny::Accepted(_)));
    assert!(matches!(pending.borrow()[1], OrderEventAny::Triggered(_)));
    assert_eq!(
        engine.order_snapshot(id).unwrap().is_triggered(),
        Some(true)
    );

    let resting = engine.get_core().get_order(id).unwrap();
    assert_eq!(resting.trigger_price, None);
    assert_eq!(resting.limit_price, Some(Price::from("96.00")));

    // Follow-up tick before drain must not double-trigger
    clock.borrow_mut().set_time(UnixNanos::from(11));
    engine.process_quote_tick(&quote("95.00", "101.00", 11));
    assert_eq!(pending.borrow().len(), 2);

    for event in pending.borrow().iter() {
        cache.borrow_mut().update_order(event).unwrap();
    }

    let cache_ref = cache.borrow();
    let cached = cache_ref.order(&id).unwrap();
    assert_eq!(cached.status(), OrderStatus::Triggered);
    assert_eq!(cached.is_triggered(), Some(true));
}

#[rstest]
fn test_deferred_snapshot_preserves_interleaved_update_trigger_update_order() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock.clone(),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let quote = |bid: &str, ask: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("5.000"),
            Quantity::from("5.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    clock.borrow_mut().set_time(UnixNanos::from(1));
    engine.process_quote_tick(&quote("100.00", "101.00", 1));

    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("96.00"))
        .trigger_price(Price::from("98.00"))
        .trigger_type(TriggerType::BidAsk)
        .submit(true)
        .build();
    let id = order.client_order_id();
    let account_id = AccountId::from("ACCOUNT-001");

    let accept_events = Rc::new(RefCell::new(Vec::new()));
    let accept_sink = accept_events.clone();
    engine.set_event_handler(Rc::new(move |event| accept_sink.borrow_mut().push(event)));
    clock.borrow_mut().set_time(UnixNanos::from(2));
    process_cached_order(&mut engine, &mut order, account_id);

    for event in accept_events.borrow().iter() {
        cache.borrow_mut().update_order(event).unwrap();
    }

    let pending = Rc::new(RefCell::new(Vec::new()));
    let sink = pending.clone();
    engine.set_event_handler(Rc::new(move |event| sink.borrow_mut().push(event)));

    // Dispatch Updated(pre) -> Triggered -> Updated(post) all at the same timestamp (10)
    clock.borrow_mut().set_time(UnixNanos::from(10));
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument_id,
            id,
            order.venue_order_id(),
            Some(Quantity::from("3.000")),
            None,
            None,
            UUID4::new(),
            UnixNanos::from(10),
            None,
            None,
            None,
        ),
        account_id,
    );
    engine.process_quote_tick(&quote("95.00", "101.00", 10));
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument_id,
            id,
            order.venue_order_id(),
            None,
            Some(Price::from("96.50")),
            None,
            UUID4::new(),
            UnixNanos::from(10),
            None,
            None,
            None,
        ),
        account_id,
    );

    assert_eq!(pending.borrow().len(), 3);
    let expected_events = pending.borrow().clone();

    let snapshot_tail = |order: &OrderAny| -> Vec<OrderEventAny> {
        order
            .events()
            .into_iter()
            .rev()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    };

    // Before drain, snapshot preserves Updated(pre) -> Triggered -> Updated(post) order
    let snapshot = engine.order_snapshot(id).unwrap();
    assert_eq!(snapshot_tail(&snapshot), expected_events);
    assert_eq!(snapshot.last_event(), &expected_events[2]);
    assert_eq!(snapshot.quantity(), Quantity::from("3.000"));
    assert_eq!(snapshot.price(), Some(Price::from("96.50")));
    assert_eq!(snapshot.is_triggered(), Some(true));

    // After only the pre-trigger update drains, Triggered must still precede Updated(post)
    cache
        .borrow_mut()
        .update_order(&pending.borrow()[0])
        .unwrap();
    let snapshot = engine.order_snapshot(id).unwrap();
    assert_eq!(snapshot_tail(&snapshot), expected_events);
    assert_eq!(snapshot.last_event(), &expected_events[2]);

    // Draining remaining events matches snapshot state and clears pending_triggers
    cache
        .borrow_mut()
        .update_order(&pending.borrow()[1])
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&pending.borrow()[2])
        .unwrap();
    let snapshot = engine.order_snapshot(id).unwrap();
    assert_eq!(snapshot_tail(&snapshot), expected_events);
    assert!(engine.orders.pending_triggers.borrow().is_empty());
}

#[rstest]
#[case::accepted_parent(false, false)]
#[case::rejected_parent(true, false)]
#[case::child_listed_first(false, true)]
fn test_process_order_parks_oto_child_until_parent_rejected(
    #[case] parent_rejected: bool,
    #[case] child_first: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::builder()
            .use_reduce_only(false)
            .build(),
    );
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        handler_cache.borrow_mut().update_order(&event).unwrap();
    }));

    let parent_id = ClientOrderId::from("PARK-PARENT");
    let child_id = ClientOrderId::from("PARK-CHILD");
    // A reduce-only parent is rejected because this engine does not support reduce-only
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("900.00"))
        .reduce_only(parent_rejected)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1100.00"))
        .parent_order_id(parent_id)
        .submit(true)
        .build();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let account_id = AccountId::from("ACCOUNT-001");
    if child_first {
        engine.process_order(&mut child, account_id);
        engine.process_order(&mut parent, account_id);
    } else {
        engine.process_order(&mut parent, account_id);
        engine.process_order(&mut child, account_id);
    }

    assert_eq!(engine.order_exists(parent_id), !parent_rejected);
    assert!(!engine.order_exists(child_id));
    assert_eq!(
        engine
            .orders
            .pending_oto_order_ids
            .borrow()
            .contains(&child_id),
        !parent_rejected
    );
    assert_eq!(
        cache.borrow().order(&child_id).unwrap().status(),
        if parent_rejected {
            OrderStatus::Rejected
        } else {
            OrderStatus::Submitted
        }
    );
}

#[rstest]
fn test_process_order_rejects_oto_child_of_deferred_parent_rejection_until_purged() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::builder()
            .use_reduce_only(false)
            .build(),
    );
    // Defers events as an immediate-mode venue does until its command completes
    let deferred = Rc::new(RefCell::new(Vec::new()));
    let handler_deferred = deferred.clone();
    engine.set_event_handler(Rc::new(move |event| {
        handler_deferred.borrow_mut().push(event);
    }));

    let parent_id = ClientOrderId::from("PARK-PARENT");
    let child_id = ClientOrderId::from("PARK-CHILD");
    // A reduce-only parent is rejected because this engine does not support reduce-only
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("900.00"))
        .reduce_only(true)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1100.00"))
        .parent_order_id(parent_id)
        .submit(true)
        .build();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let account_id = AccountId::from("ACCOUNT-001");
    engine.process_order(&mut parent, account_id);
    engine.process_order(&mut child, account_id);

    let events = deferred.borrow().clone();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|event| matches!(event, OrderEventAny::Rejected(_)))
    );
    assert_eq!(events[1].client_order_id(), child_id);
    assert!(
        !engine
            .orders
            .pending_oto_order_ids
            .borrow()
            .contains(&child_id)
    );

    // Kept until the cache shows the rejection
    engine.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);
    assert!(
        engine
            .orders
            .rejected_oto_parent_ids
            .borrow()
            .contains(&parent_id)
    );

    for event in &events {
        cache.borrow_mut().update_order(event).unwrap();
    }

    engine.iterate(UnixNanos::from(2), AggressorSide::NoAggressor);
    assert!(engine.orders.rejected_oto_parent_ids.borrow().is_empty());
}

#[rstest]
#[case::cache_closed(false, false)]
#[case::cache_missing(true, false)]
#[case::engine_reset(false, true)]
fn test_deferred_canceled_oto_child_lifecycle(#[case] cache_missing: bool, #[case] reset: bool) {
    let (mut engine, _) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.support_contingent_orders = true;
    let child_id = ClientOrderId::from("OTO-CANCELED-CHILD");
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("7.000"))
        .price(Price::from("1600.00"))
        .parent_order_id(ClientOrderId::from("OTO-PARENT"))
        .submit(true)
        .build();
    engine
        .cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    let deferred = Rc::new(RefCell::new(Vec::new()));
    let handler_deferred = deferred.clone();
    engine.set_event_handler(Rc::new(move |event| {
        handler_deferred.borrow_mut().push(event);
    }));

    engine.cancel_order(&child, Some(false));
    for timestamp in [2, 3] {
        engine.iterate(UnixNanos::from(timestamp), AggressorSide::NoAggressor);
        assert_eq!(
            engine.cache.borrow().order(&child_id).unwrap().status(),
            OrderStatus::Submitted
        );
        assert_eq!(
            engine
                .orders
                .closed_oto_order_ids
                .borrow()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![child_id]
        );
    }

    let events = deferred.borrow().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type(), OrderEventType::Canceled);
    assert_eq!(events[0].client_order_id(), child_id);

    if reset {
        engine.reset();
    } else {
        if cache_missing {
            engine.cache.borrow_mut().reset();
            assert!(!engine.cache.borrow().order_exists(&child_id));
        } else {
            engine.cache.borrow_mut().update_order(&events[0]).unwrap();
            assert_eq!(
                engine.cache.borrow().order(&child_id).unwrap().status(),
                OrderStatus::Canceled
            );
        }

        engine.iterate(UnixNanos::from(4), AggressorSide::NoAggressor);
    }

    assert!(engine.orders.closed_oto_order_ids.borrow().is_empty());
}

#[rstest]
fn test_post_match_order_action_does_not_clone_closed_order() {
    let order = post_match_closed_limit_order();
    let clone_count = Cell::new(0);
    let action = post_match_order_action(&order, true, UnixNanos::from(1_u64), |order| {
        clone_count.set(clone_count.get() + 1);
        order.clone()
    });

    assert!(matches!(action, PostMatchOrderAction::RemoveClosed));
    assert_eq!(clone_count.get(), 0);
}

#[rstest]
fn test_post_match_order_action_clones_expired_gtd_order_once() {
    let order = post_match_gtd_limit_order();
    let clone_count = Cell::new(0);
    let action = post_match_order_action(&order, true, UnixNanos::from(10_u64), |order| {
        clone_count.set(clone_count.get() + 1);
        order.clone()
    });

    let PostMatchOrderAction::Expire(cloned) = action else {
        panic!("Expected expired action, was {action:?}");
    };

    assert_eq!(cloned.client_order_id(), order.client_order_id());
    assert_eq!(clone_count.get(), 1);
}

#[rstest]
fn test_post_match_order_action_clones_trailing_order_once() {
    let order = post_match_trailing_stop_order();
    let clone_count = Cell::new(0);
    let action = post_match_order_action(&order, true, UnixNanos::from(1_u64), |order| {
        clone_count.set(clone_count.get() + 1);
        order.clone()
    });

    let PostMatchOrderAction::UpdateTrailing(cloned) = action else {
        panic!("Expected trailing update action, was {action:?}");
    };

    assert_eq!(cloned.client_order_id(), order.client_order_id());
    assert_eq!(clone_count.get(), 1);
}

fn post_match_limit_order() -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(crypto_perpetual_ethusdt().id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("POST-MATCH-LIMIT"))
        .submit(true)
        .build()
}

fn post_match_closed_limit_order() -> OrderAny {
    let account_id = AccountId::from("SIM-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let mut order = post_match_limit_order();
    order
        .apply(TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();
    order
        .apply(TestOrderEventStubs::canceled(
            &order,
            account_id,
            Some(venue_order_id),
        ))
        .unwrap();
    order
}

fn post_match_gtd_limit_order() -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(crypto_perpetual_ethusdt().id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(10_u64))
        .client_order_id(ClientOrderId::from("POST-MATCH-GTD"))
        .submit(true)
        .build()
}

fn post_match_trailing_stop_order() -> OrderAny {
    OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(crypto_perpetual_ethusdt().id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1510.00"))
        .trigger_type(TriggerType::BidAsk)
        .trailing_offset(Decimal::new(5, 0))
        .trailing_offset_type(TrailingOffsetType::Price)
        .client_order_id(ClientOrderId::from("POST-MATCH-TRAIL"))
        .submit(true)
        .build()
}

#[rstest]
fn test_fill_order_calculates_commission_from_fill_liquidity_side() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.0002), dec!(0.0004))).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = Rc::clone(&events);
    engine.set_event_handler(Rc::new(move |event| {
        events_handler.borrow_mut().push(event);
    }));

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    order.set_liquidity_side(LiquiditySide::Maker);
    engine
        .account_ids
        .insert(order.trader_id(), AccountId::from("ACCOUNT-001"));

    engine
        .fill_order(
            &order,
            (Price::from("1500.00"), Quantity::from("1.000")),
            LiquiditySide::Taker,
            None,
            None,
            None,
        )
        .unwrap();

    let events = events.borrow();
    assert_eq!(events.len(), 1);

    let fill = match &events[0] {
        OrderEventAny::Filled(fill) => fill,
        event => panic!("Expected OrderFilled, was {event:?}"),
    };

    let commission = fill.commission.expect("expected commission");
    let expected_commission = fill.last_qty.as_decimal() * fill.last_px.as_decimal() * dec!(0.0004);

    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(commission.currency, instrument.quote_currency());
    assert_eq!(commission.as_decimal(), expected_commission);
}

#[rstest]
fn test_fill_order_does_not_cache_filled_qty_when_fee_model_fails() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelHandle::new(FailingFeeModel),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = Rc::clone(&events);
    engine.set_event_handler(Rc::new(move |event| {
        events_handler.borrow_mut().push(event);
    }));

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    engine
        .account_ids
        .insert(order.trader_id(), AccountId::from("ACCOUNT-001"));

    let result = engine.fill_order(
        &order,
        (Price::from("1500.00"), Quantity::from("1.000")),
        LiquiditySide::Taker,
        None,
        None,
        None,
    );

    assert!(result.is_err());
    assert_eq!(engine.cached_filled_qty_len(), 0);
    assert!(events.borrow().is_empty());
}

struct FailingFeeModel;

impl FeeModel for FailingFeeModel {
    fn get_commission(
        &self,
        _order: &OrderAny,
        _fill_quantity: Quantity,
        _fill_px: Price,
        _instrument: &InstrumentAny,
        _underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        Err(anyhow::anyhow!("fee model failed"))
    }
}

#[rstest]
fn test_l1_depth_matches_unsorted_snapshot_and_queue() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let id = instrument.id();
    let (mut engine, _) = get_queue_engine(instrument, BookType::L1_MBP);
    let mut book = OrderBook::new(id, BookType::L1_MBP);

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("1499.00"),
        Quantity::from("2.000"),
        2,
    );

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("1500.00"),
        Quantity::from("3.000"),
        4,
    );

    let depth = OrderBookDepth::new(
        id,
        [
            BookOrder::new(
                OrderSide::Buy,
                Price::from("1498.00"),
                Quantity::from("1.000"),
                1,
            ),
            bid,
        ],
        [
            BookOrder::new(
                OrderSide::Sell,
                Price::from("1501.00"),
                Quantity::from("4.000"),
                3,
            ),
            ask,
            BookOrder::new(OrderSide::Sell, ask.price, Quantity::from("5.000"), 5),
        ],
        [1, 1],
        [1, 1, 1],
        0,
        1,
        2.into(),
        3.into(),
    );

    book.apply_depth(&depth).unwrap();
    engine.process_order_book_depth(&depth).unwrap();

    assert_eq!(engine.best_bid_price(), book.best_bid_price());
    assert_eq!(engine.best_ask_price(), book.best_ask_price());
    assert_eq!(engine.book.best_bid_size(), book.best_bid_size());
    assert_eq!(engine.book.best_ask_size(), book.best_ask_size());
    assert_eq!(engine.last_quote_bid, Some(bid.price));
    assert_eq!(engine.last_quote_ask, Some(ask.price));
    assert_eq!(engine.prev_bid_price_raw, bid.price.raw());
    assert_eq!(engine.prev_ask_price_raw, ask.price.raw());
    assert_eq!(engine.book.best_bid_size(), Some(bid.size));
    assert_eq!(engine.book.best_ask_size(), Some(ask.size));
    assert!(engine.tob_initialized);
}

#[rstest]
fn test_l1_depth_skips_padding_for_last_quote_tracking() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );
    let mut bids = [BookOrder::default(); DEPTH10_LEN];
    let mut asks = [BookOrder::default(); DEPTH10_LEN];

    bids[1] = BookOrder::new(
        OrderSide::Buy,
        Price::from("1499.00"),
        Quantity::from("1.000"),
        1,
    );

    asks[0] = BookOrder::new(
        OrderSide::Sell,
        Price::from("1500.00"),
        Quantity::from("1.000"),
        2,
    );

    let depth = OrderBookDepth::new(
        instrument.id(),
        bids,
        asks,
        [0; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        0,
        0,
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_order_book_depth(&depth).unwrap();

    assert_eq!(engine.last_quote_bid, Some(Price::from("1499.00")));
    assert_eq!(engine.last_quote_ask, Some(Price::from("1500.00")));

    let depth_without_bid = OrderBookDepth::new(
        instrument.id(),
        [BookOrder::default(); DEPTH10_LEN],
        asks,
        [0; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        0,
        1,
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_order_book_depth(&depth_without_bid).unwrap();

    assert_eq!(engine.last_quote_bid, None);
    assert_eq!(engine.last_quote_ask, Some(Price::from("1500.00")));
}

#[rstest]
#[case::historical_gtc((None, TimeInForce::Gtc, "3.000", OrderStatus::Filled))]
#[case::historical_ioc((None, TimeInForce::Ioc, "3.000", OrderStatus::Filled))]
#[case::historical_fok((None, TimeInForce::Fok, "3.000", OrderStatus::Filled))]
fn test_l2_historical_book_order_lifecycle(
    #[case] scenario: (Option<&str>, TimeInForce, &str, OrderStatus),
    #[values(OrderType::Market, OrderType::Limit)] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] liquidity_consumption: bool,
    #[values(false, true)] use_market_order_acks: bool,
    #[values(false, true)] one_sided: bool,
) {
    assert_l2_book_order_lifecycle(
        scenario,
        order_type,
        side,
        liquidity_consumption,
        use_market_order_acks,
        one_sided,
    );
}

#[rstest]
#[case::custom_fok((Some("3.000"), TimeInForce::Fok, "3.000", OrderStatus::Filled))]
#[case::empty_gtc((Some("0.000"), TimeInForce::Gtc, "0.000", OrderStatus::Accepted))]
#[case::empty_ioc((Some("0.000"), TimeInForce::Ioc, "0.000", OrderStatus::Canceled))]
#[case::empty_fok((Some("0.000"), TimeInForce::Fok, "0.000", OrderStatus::Canceled))]
#[case::partial_gtc((Some("1.000"), TimeInForce::Gtc, "1.000", OrderStatus::PartiallyFilled))]
#[case::partial_ioc((Some("1.000"), TimeInForce::Ioc, "1.000", OrderStatus::Canceled))]
#[case::partial_fok((Some("1.000"), TimeInForce::Fok, "0.000", OrderStatus::Canceled))]
fn test_l2_custom_book_order_lifecycle(
    #[case] scenario: (Option<&str>, TimeInForce, &str, OrderStatus),
    #[values(OrderType::Market, OrderType::Limit)] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] liquidity_consumption: bool,
    #[values(false, true)] use_market_order_acks: bool,
    #[values(false, true)] one_sided: bool,
) {
    assert_l2_book_order_lifecycle(
        scenario,
        order_type,
        side,
        liquidity_consumption,
        use_market_order_acks,
        one_sided,
    );
}

fn assert_l2_book_order_lifecycle(
    scenario: (Option<&str>, TimeInForce, &str, OrderStatus),
    order_type: OrderType,
    side: OrderSide,
    liquidity_consumption: bool,
    use_market_order_acks: bool,
    one_sided: bool,
) {
    let (custom_size, time_in_force, expected_qty, expected_status) = scenario;
    let (mut engine, events) = custom_book_engine(
        BookType::L2_MBP,
        liquidity_consumption,
        use_market_order_acks,
    );

    if one_sided {
        match side {
            OrderSide::Buy => engine.book.clear_bids(2, UnixNanos::from(2)),
            OrderSide::Sell => engine.book.clear_asks(2, UnixNanos::from(2)),
        }

        engine.iterate(UnixNanos::from(2), AggressorSide::NoAggressor);
    }

    if let Some(size) = custom_size {
        set_custom_fill_book(&mut engine, size, false);
    }

    let price = Price::from(if side == OrderSide::Buy {
        "1501.00"
    } else {
        "1499.00"
    });

    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(engine.instrument.id())
        .side(side)
        .price(price)
        .quantity(Quantity::from("3.000"))
        .time_in_force(time_in_force)
        .submit(true)
        .build();
    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if matches!((order_type, custom_size), (OrderType::Market, Some(_))) {
        assert!(
            engine
                .determine_market_fill_model_price_and_volume(&order)
                .unwrap()
                .1
        );
    }

    engine.process_order(&mut order, AccountId::from("ACCOUNT-001"));

    let expected_qty = Quantity::from(expected_qty);

    let expected_status = match (order_type, expected_status, use_market_order_acks) {
        (OrderType::Market, OrderStatus::Accepted, false) => OrderStatus::Rejected,
        (OrderType::Market, OrderStatus::Accepted, true) => OrderStatus::Canceled,
        _ => expected_status,
    };

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.order_side, fill.last_px, fill.last_qty)),
            _ => None,
        })
        .collect();

    let expected_fills = if expected_qty.is_zero() {
        Vec::new()
    } else {
        vec![(side, price, expected_qty)]
    };

    assert_eq!(fills, expected_fills);
    let cached = engine
        .cache
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(cached.status(), expected_status);
    assert_eq!(cached.filled_qty(), expected_qty);
    assert_eq!(cached.leaves_qty(), Quantity::from("3.000") - expected_qty);
    let historical_size = Some(Quantity::from("10.000"));
    let expected_sizes = match (one_sided, side) {
        (true, OrderSide::Buy) => (None, historical_size),
        (true, OrderSide::Sell) => (historical_size, None),
        (false, _) => (historical_size, historical_size),
    };

    assert_eq!(
        (engine.book.best_bid_size(), engine.book.best_ask_size()),
        expected_sizes,
    );

    if custom_size.is_some() {
        assert!(engine.bid_consumption.is_empty());
        assert!(engine.ask_consumption.is_empty());
    }

    if expected_qty.is_zero() {
        assert!(engine.orders.cached_filled_qty.borrow().is_empty());
        assert!(engine.pending_fills.is_empty());
        assert_eq!(
            engine
                .cache
                .borrow()
                .positions_total_count(None, None, None, None, None),
            0
        );
    }
}

#[rstest]
#[case::empty("0.000", false, "0.000")]
#[case::outside_limit("3.000", true, "0.000")]
#[case::partial("1.000", false, "1.000")]
fn test_l2_custom_book_limit_waits_for_replenishment(
    #[case] custom_size: &str,
    #[case] outside_limit: bool,
    #[case] initial_filled_qty: &str,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(TimeInForce::Gtc, TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
    #[values(false, true)] liquidity_consumption: bool,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, liquidity_consumption, false);
    set_custom_fill_book(&mut engine, custom_size, outside_limit);

    let price = Price::from(if side == OrderSide::Buy {
        "1501.00"
    } else {
        "1499.00"
    });

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .side(side)
        .price(price)
        .quantity(Quantity::from("3.000"))
        .time_in_force(time_in_force)
        .submit(true)
        .build();
    let id = order.client_order_id();
    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut order, AccountId::from("ACCOUNT-001"));

    let initial_filled_qty = if time_in_force == TimeInForce::Fok {
        Quantity::from("0.000")
    } else {
        Quantity::from(initial_filled_qty)
    };

    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().filled_qty(),
        initial_filled_qty
    );
    events.borrow_mut().clear();

    set_custom_fill_book(&mut engine, "0.000", false);
    engine.iterate(UnixNanos::from(2), AggressorSide::NoAggressor);
    assert!(events.borrow().is_empty());
    assert_eq!(engine.order_exists(id), time_in_force == TimeInForce::Gtc);

    set_custom_fill_book(&mut engine, "3.000", false);
    engine.iterate(UnixNanos::from(3), AggressorSide::NoAggressor);

    let cache = engine.cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.price(), Some(price));
    assert!(engine.bid_consumption.is_empty());
    assert!(engine.ask_consumption.is_empty());

    if time_in_force == TimeInForce::Gtc {
        assert_eq!(cached.status(), OrderStatus::Filled);
        assert_eq!(cached.filled_qty(), Quantity::from("3.000"));
        let events = events.borrow();
        assert_eq!(events.len(), 1);

        let OrderEventAny::Filled(fill) = &events[0] else {
            panic!("Expected fill")
        };

        assert_eq!(fill.last_px, price);
        assert_eq!(fill.last_qty, Quantity::from("3.000") - initial_filled_qty);
    } else {
        assert_eq!(cached.status(), OrderStatus::Canceled);
        assert_eq!(cached.filled_qty(), initial_filled_qty);
        assert!(events.borrow().is_empty());
    }
}

#[rstest]
fn test_l2_custom_book_empty_market_before_acceptance(
    #[values(
        OrderStatus::Initialized,
        OrderStatus::Released,
        OrderStatus::Submitted
    )]
    status: OrderStatus,
    #[values(TimeInForce::Gtc, TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] liquidity_consumption: bool,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, liquidity_consumption, false);
    set_custom_fill_book(&mut engine, "0.000", false);
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(engine.instrument.id())
        .side(side)
        .quantity(Quantity::from("3.000"))
        .time_in_force(time_in_force)
        .submit(status == OrderStatus::Submitted)
        .build();

    if status == OrderStatus::Released {
        order
            .apply(OrderEventAny::Released(OrderReleased::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                Price::from("1500.00"),
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )))
            .unwrap();
    }

    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    engine.process_order(&mut order, AccountId::from("ACCOUNT-001"));

    let expected_status = if time_in_force == TimeInForce::Gtc && status != OrderStatus::Released {
        OrderStatus::Rejected
    } else {
        OrderStatus::Canceled
    };

    let events = events.borrow();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        OrderEventAny::Rejected(_) | OrderEventAny::Canceled(_)
    ));
    let cache = engine.cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.status(), expected_status);
    assert!(cached.filled_qty().is_zero());
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    assert!(engine.bid_consumption.is_empty());
    assert!(engine.ask_consumption.is_empty());
    assert!(engine.orders.cached_filled_qty.borrow().is_empty());
}

fn set_custom_fill_book(engine: &mut OrderMatchingEngine, size: &str, outside_limit: bool) {
    let mut book = OrderBook::new(engine.instrument.id(), BookType::L2_MBP);
    let size = Quantity::from(size);
    if size.is_positive() {
        for (side, price) in [
            (
                OrderSide::Buy,
                if outside_limit { "1498.00" } else { "1499.00" },
            ),
            (
                OrderSide::Sell,
                if outside_limit { "1502.00" } else { "1501.00" },
            ),
        ] {
            book.add(
                BookOrder::new(side, Price::from(price), size, 0),
                0,
                1,
                UnixNanos::from(1),
            );
        }
    }

    engine.set_fill_model(FillModelHandle::new(TestBookFillModel { book }));
}

pub(super) fn custom_book_engine(
    book_type: BookType,
    liquidity_consumption: bool,
    use_market_order_acks: bool,
) -> (OrderMatchingEngine, Rc<RefCell<Vec<OrderEventAny>>>) {
    build_book_engine(
        Rc::new(RefCell::new(Cache::default())),
        book_type,
        liquidity_consumption,
        use_market_order_acks,
    )
}

#[rstest]
#[case::strike_currency("EUR", "USD", "USD", "has a EUR strike")]
#[case::settlement_currency("USD", "USD", "EUR", "Currency conversion is required")]
#[case::intrinsic_currency("USD", "EUR", "EUR", "without converting its strike currency")]
fn test_option_cash_settlement_rejects_incompatible_currencies(
    #[case] strike_currency: &str,
    #[case] quote_currency: &str,
    #[case] settlement_currency: &str,
    #[case] expected_error: &str,
) {
    let underlying = InstrumentAny::Equity(equity_aapl());
    let mut option = option_contract_appl();
    option.underlying_instrument_id = Some(underlying.id());
    option.option_kind = OptionKind::Call;
    option.strike_price = Price::from("149.00");
    option.strike_currency = Currency::from(strike_currency);
    option.quote_currency = Currency::from(quote_currency);
    option.settlement_currency = Currency::from(settlement_currency);
    option.settlement_type = Some(SettlementType::Cash);
    let mut engine =
        option_settlement_engine(InstrumentAny::OptionContract(option), underlying, "2");

    assert_option_settlement_error(&mut engine, expected_error, "2");
}

#[rstest]
#[case::another_currency(
    InstrumentAny::CurrencyPair(currency_pair_ethusdt()),
    "underlying base currency ETH"
)]
#[case::equity(
    InstrumentAny::Equity(equity_aapl()),
    "has no base currency for inverse settlement"
)]
fn test_inverse_option_cash_settlement_rejects_incompatible_reference(
    #[case] underlying: InstrumentAny,
    #[case] expected_error: &str,
) {
    let mut option = crypto_option_btc_deribit(2, 0, Price::from("0.01"), Quantity::from(1));
    option.underlying_instrument_id = Some(underlying.id());
    option.option_kind = OptionKind::Call;
    option.strike_price = Price::from("149.00");
    option.strike_currency = underlying.quote_currency();
    option.quote_currency = Currency::BTC();
    option.settlement_currency = Currency::BTC();
    option.settlement_type = Some(SettlementType::Cash);
    option.is_inverse = true;
    let mut engine = option_settlement_engine(InstrumentAny::CryptoOption(option), underlying, "2");

    assert_option_settlement_error(&mut engine, expected_error, "2");
}

#[rstest]
fn test_option_expiry_rejects_its_own_instrument_as_underlying() {
    let mut option = option_contract_appl();
    option.underlying_instrument_id = Some(option.id);
    option.option_kind = OptionKind::Put;
    option.strike_price = Price::from("170.00");
    option.settlement_type = Some(SettlementType::Physical);
    let instrument = InstrumentAny::OptionContract(option);
    let mut engine = option_settlement_engine(instrument.clone(), instrument, "2");

    assert_option_settlement_error(&mut engine, "cannot be its own underlying", "2");
    assert_eq!(
        engine.fee_underlying_price(&engine.instrument).unwrap(),
        None
    );
}

#[rstest]
#[case::reference_index(
    InstrumentAny::IndexInstrument(index_instrument_spx()),
    "149.00",
    None,
    "reference index"
)]
#[case::reference_index_otm(
    InstrumentAny::IndexInstrument(index_instrument_spx()),
    "170.00",
    None,
    "reference index"
)]
#[case::spread(
    InstrumentAny::FuturesSpread(futures_spread_es()),
    "149.00",
    None,
    "spread underlying"
)]
#[case::spread_otm(
    InstrumentAny::FuturesSpread(futures_spread_es()),
    "170.00",
    None,
    "spread underlying"
)]
#[case::expired_underlying(
    InstrumentAny::FuturesContract(futures_contract_es(Some(0.into()), Some(1.into()))),
    "149.00", None, "underlying expired at 1"
)]
#[case::other_account(
    InstrumentAny::Equity(equity_aapl()),
    "149.00",
    Some(AccountId::from("IB-001")),
    "belongs to account IB-001"
)]
fn test_option_physical_settlement_rejects_invalid_delivery(
    #[case] underlying: InstrumentAny,
    #[case] strike: &str,
    #[case] other_account: Option<AccountId>,
    #[case] expected_error: &str,
) {
    let mut option = option_contract_appl();
    option.id = InstrumentId::from("AAPL-C149.OPRA");
    option.underlying_instrument_id = Some(underlying.id());
    option.option_kind = OptionKind::Call;
    option.strike_price = Price::from(strike);
    option.settlement_type = Some(SettlementType::Physical);
    let mut engine = option_settlement_engine(
        InstrumentAny::OptionContract(option),
        underlying.clone(),
        "2",
    );
    let mut cache = engine.cache.borrow_mut();
    let option_position = cache
        .position_ref(&PositionId::from("OPTION-POSITION"))
        .unwrap();

    let other_position_id = PositionId::new(format!(
        "{}-{}",
        underlying.id(),
        option_position.strategy_id
    ));

    let strategy_id = option_position.strategy_id;
    drop(option_position);

    if let Some(account_id) = other_account {
        let (_, mut fill) = pending_position_fill(
            &underlying,
            other_position_id,
            "EXISTING",
            OrderSide::Buy,
            "7",
        );
        fill.account_id = account_id;
        fill.strategy_id = strategy_id;
        cache
            .add_position(&Position::new(&underlying, fill), OmsType::Netting)
            .unwrap();
    }

    drop(cache);

    assert_option_settlement_error(&mut engine, expected_error, "2");
    if let Some(account_id) = other_account {
        let cache = engine.cache.borrow();
        let existing = cache.position_ref(&other_position_id).unwrap();
        assert_eq!(existing.account_id, account_id);
        assert_eq!(existing.quantity, Quantity::from(7));
    }
}

#[cfg(feature = "high-precision")]
#[rstest]
fn test_option_physical_settlement_rejects_rounding_before_quantity_validation() {
    let underlying = InstrumentAny::CurrencyPair(currency_pair_ethusdt());
    let mut option = crypto_option_btc_deribit(
        2,
        16,
        Price::from("0.01"),
        Quantity::from("0.0000000000000001"),
    );
    option.underlying = Currency::ETH();
    option.underlying_instrument_id = Some(underlying.id());
    option.option_kind = OptionKind::Call;
    option.strike_price = Price::from("149.00");
    option.strike_currency = underlying.quote_currency();
    option.quote_currency = underlying.quote_currency();
    option.settlement_currency = underlying.quote_currency();
    option.settlement_type = Some(SettlementType::Physical);
    option.multiplier = Quantity::from("0.9999999999999999");
    option.is_inverse = false;
    let quantity = "1.0000000000000001";
    let mut engine =
        option_settlement_engine(InstrumentAny::CryptoOption(option), underlying, quantity);

    assert_option_settlement_error(&mut engine, "cannot deliver", quantity);
}

fn option_settlement_engine(
    instrument: InstrumentAny,
    underlying: InstrumentAny,
    quantity: &str,
) -> OrderMatchingEngine {
    let position_id = PositionId::from("OPTION-POSITION");
    let (_, fill) =
        pending_position_fill(&instrument, position_id, "OPEN", OrderSide::Buy, quantity);
    let position = Position::new(&instrument, fill);
    let underlying_id = underlying.id();
    let mut cache = Cache::default();
    cache.add_instrument(instrument.clone()).unwrap();
    cache.add_position(&position, OmsType::Netting).unwrap();
    let spot = Price::from("160.00");

    if matches!(underlying, InstrumentAny::IndexInstrument(_)) {
        cache
            .add_index_price(IndexPriceUpdate::new(
                underlying_id,
                spot,
                1.into(),
                1.into(),
            ))
            .unwrap();
    } else {
        cache
            .add_trade(TradeTick::new(
                underlying_id,
                spot,
                Quantity::from(1),
                AggressorSide::NoAggressor,
                TradeId::from("UNDERLYING"),
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    cache.add_instrument(underlying).unwrap();

    OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(cache)),
        OrderMatchingEngineConfig::default(),
    )
}

fn assert_option_settlement_error(
    engine: &mut OrderMatchingEngine,
    expected_error: &str,
    quantity: &str,
) {
    let result = engine.process_option_expiry(2.into());

    let error = result.expect_err("Invalid option settlement inputs must fail");
    assert!(
        error.to_string().contains(expected_error),
        "Unexpected error: {error}"
    );
    let cache = engine.cache.borrow();
    assert!(cache.orders(None, None, None, None, None).is_empty());
    assert_eq!(
        cache
            .position_ref(&PositionId::from("OPTION-POSITION"))
            .unwrap()
            .quantity,
        Quantity::from(quantity),
    );
}

#[rstest]
fn test_option_fee_rejects_an_underlying_price_in_another_currency(
    #[values(false, true)] underlying_cached: bool,
) {
    let mut underlying = equity_aapl();
    underlying.id = InstrumentId::from("AAPL.XETR");
    underlying.currency = Currency::EUR();
    let mut option = option_contract_appl();
    option.underlying_instrument_id = Some(underlying.id);
    option.strike_currency = underlying.currency;
    let engine = option_settlement_engine(option.into(), underlying.into(), "2");
    if !underlying_cached {
        engine
            .cache
            .borrow_mut()
            .purge_instrument(InstrumentId::from("AAPL.XETR"));
    }

    engine.cache.borrow_mut().add_option_greeks(OptionGreeks {
        instrument_id: engine.instrument.id(),
        underlying_price: Some(160.0),
        ..Default::default()
    });

    let price = engine.fee_underlying_price(&engine.instrument).unwrap();

    assert_eq!(price, None);
}

#[rstest]
fn test_fee_underlying_price_uses_valid_cached_greeks_price() {
    let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit(
        3,
        1,
        Price::from("0.001"),
        Quantity::from("0.1"),
    ));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache.borrow_mut().add_option_greeks(OptionGreeks {
        instrument_id: instrument.id(),
        underlying_price: Some(50_000.0),
        ..Default::default()
    });

    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    let price = engine
        .fee_underlying_price(&engine.instrument)
        .unwrap()
        .expect("expected underlying price");

    assert_eq!(price.precision, FIXED_PRECISION);
    assert_eq!(price.as_decimal(), Decimal::from(50_000));
}

#[rstest]
fn test_fee_underlying_price_rejects_invalid_cached_greeks_price() {
    let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit(
        3,
        1,
        Price::from("0.001"),
        Quantity::from("0.1"),
    ));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache.borrow_mut().add_option_greeks(OptionGreeks {
        instrument_id: instrument.id(),
        underlying_price: Some(f64::NAN),
        ..Default::default()
    });

    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    let error = engine.fee_underlying_price(&engine.instrument).unwrap_err();

    assert_eq!(
        error,
        CorrectnessError::InvalidValue {
            param: "value".to_string(),
            value: "NaN".to_string(),
            type_name: "f64",
        }
    );
}

#[rstest]
fn test_bar_tick_sizes_divisible() {
    // precision=3, units=100_000: exactly divisible by 4, no rounding.
    let volume = Quantity::from("100.000");
    let increment = Quantity::from("0.001");
    let sizes = BarTickSizes::from_volume(volume, increment);
    assert_eq!(sizes.open, Quantity::from("25.000"));
    assert_eq!(sizes.high, Quantity::from("25.000"));
    assert_eq!(sizes.low, Quantity::from("25.000"));
    assert_eq!(sizes.close, Quantity::from("25.000"));
    assert_valid_bar_tick_sizes(volume, increment);
}

#[rstest]
fn test_bar_tick_sizes_indivisible_with_remainder() {
    // precision=2, units=5: quarter_units=1, remainder=1; close carries 2 units.
    let volume = Quantity::from("0.05");
    let increment = Quantity::from("0.01");
    let sizes = BarTickSizes::from_volume(volume, increment);
    assert_eq!(sizes.open, Quantity::from("0.01"));
    assert_eq!(sizes.high, Quantity::from("0.01"));
    assert_eq!(sizes.low, Quantity::from("0.01"));
    assert_eq!(sizes.close, Quantity::from("0.02"));
    assert_valid_bar_tick_sizes(volume, increment);
    assert_eq!(
        sizes.open.raw() + sizes.high.raw() + sizes.low.raw() + sizes.close.raw(),
        volume.raw()
    );
}

#[rstest]
#[case("1", "0", "0", "0", "1")]
#[case("2", "0", "1", "1", "0")]
#[case("3", "1", "1", "1", "0")]
fn test_bar_tick_sizes_units_less_than_four_preserves_volume(
    #[case] volume: &str,
    #[case] open_size: &str,
    #[case] high_size: &str,
    #[case] low_size: &str,
    #[case] close_size: &str,
) {
    let volume = Quantity::from(volume);
    let increment = Quantity::from("1");
    let sizes = BarTickSizes::from_volume(volume, increment);

    assert_eq!(sizes.open, Quantity::from(open_size));
    assert_eq!(sizes.high, Quantity::from(high_size));
    assert_eq!(sizes.low, Quantity::from(low_size));
    assert_eq!(sizes.close, Quantity::from(close_size));
    assert_valid_bar_tick_sizes(volume, increment);
    assert_eq!(
        sizes.open.raw() + sizes.high.raw() + sizes.low.raw() + sizes.close.raw(),
        volume.raw()
    );
}

#[rstest]
fn test_bar_tick_sizes_zero_volume_remains_zero() {
    let volume = Quantity::zero(3);
    let increment = Quantity::from("0.001");
    let sizes = BarTickSizes::from_volume(volume, increment);
    assert_eq!(sizes.open, Quantity::zero(3));
    assert_eq!(sizes.high, Quantity::zero(3));
    assert_eq!(sizes.low, Quantity::zero(3));
    assert_eq!(sizes.close, Quantity::zero(3));
    assert_valid_bar_tick_sizes(volume, increment);
}

#[rstest]
fn test_bar_tick_sizes_rounds_down_to_size_increment() {
    let volume = Quantity::from("1.07");
    let increment = Quantity::from("0.10");
    let sizes = BarTickSizes::from_volume(volume, increment);
    assert_eq!(sizes.open, Quantity::from("0.20"));
    assert_eq!(sizes.high, Quantity::from("0.20"));
    assert_eq!(sizes.low, Quantity::from("0.20"));
    assert_eq!(sizes.close, Quantity::from("0.40"));
    assert_valid_bar_tick_sizes(volume, increment);
}

#[rstest]
fn test_bar_tick_sizes_at_fixed_precision() {
    // When volume.precision == FIXED_PRECISION the scale is 1 and the formula
    // degenerates to a plain raw-space quartering.
    let units: QuantityRaw = 17;
    let volume = Quantity::from_raw(units, FIXED_PRECISION);
    let increment = Quantity::from_raw(1, FIXED_PRECISION);
    let sizes = BarTickSizes::from_volume(volume, increment);
    assert_eq!(sizes.open.raw(), 4);
    assert_eq!(sizes.high.raw(), 4);
    assert_eq!(sizes.low.raw(), 4);
    assert_eq!(sizes.close.raw(), 5);
    assert_valid_bar_tick_sizes(volume, increment);
}

fn get_l3_queue_engine(instrument: InstrumentAny) -> (OrderMatchingEngine, Rc<RefCell<Cache>>) {
    get_queue_engine(instrument, BookType::L3_MBO)
}

fn assert_l3_queue_synced(engine: &OrderMatchingEngine) {
    for (client_order_id, orders_ahead) in &engine.queue_ahead_orders {
        let set_sum: QuantityRaw = orders_ahead.values().sum();
        let counter = engine
            .queue_ahead_total
            .get(client_order_id)
            .map_or(0, |&(_, ahead_raw)| ahead_raw);
        assert_eq!(
            set_sum, counter,
            "tracked orders out of sync with quantity-ahead counter for {client_order_id}",
        );
    }

    for (client_order_id, price_raw) in &engine.queue_pending {
        assert!(
            engine
                .queue_ids_by_price
                .get(price_raw)
                .is_some_and(|ids| ids.contains(client_order_id)),
            "pending order {client_order_id} missing from price index",
        );
    }

    for (client_order_id, (price_raw, _)) in &engine.queue_ahead_total {
        assert!(
            engine
                .queue_ids_by_price
                .get(price_raw)
                .is_some_and(|ids| ids.contains(client_order_id)),
            "tracked order {client_order_id} missing from price index",
        );
    }

    for (price_raw, client_order_ids) in &engine.queue_ids_by_price {
        for client_order_id in client_order_ids {
            let pending_at_price = engine.queue_pending.get(client_order_id) == Some(price_raw);
            let tracked_at_price = engine
                .queue_ahead_total
                .get(client_order_id)
                .is_some_and(|(tracked_price_raw, _)| tracked_price_raw == price_raw);
            assert!(
                pending_at_price || tracked_at_price,
                "price index contains stale order {client_order_id}",
            );
        }
    }
}

#[rstest]
fn test_reset_clears_queue_positions() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, _cache) = get_l3_queue_engine(instrument);
    let price = Price::from("100.00");
    let client_order_id = ClientOrderId::from("O-RESET-QUEUE");

    rest_l3_queue_order(&mut engine, price, 1, client_order_id);

    assert!(engine.queue_ahead_total.contains_key(&client_order_id));
    assert!(engine.queue_ahead_orders.contains_key(&client_order_id));
    assert!(
        engine
            .queue_ids_by_price
            .get(&price.raw())
            .is_some_and(|ids| ids.contains(&client_order_id)),
    );

    engine.reset();

    assert!(engine.queue_pending.is_empty());
    assert!(engine.queue_ahead_total.is_empty());
    assert!(engine.queue_ahead_orders.is_empty());
    assert!(engine.queue_excess.is_empty());
    assert!(engine.queue_ids_by_price.is_empty());
}

#[rstest]
fn test_cancel_removes_queue_position() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, _cache) = get_l3_queue_engine(instrument);
    let price = Price::from("100.00");
    let order = rest_l3_queue_order(&mut engine, price, 1, ClientOrderId::from("O-CANCEL-QUEUE"));
    let client_order_id = order.client_order_id();

    assert!(engine.queue_ahead_total.contains_key(&client_order_id));
    assert!(engine.queue_ahead_orders.contains_key(&client_order_id));
    assert!(
        engine
            .queue_ids_by_price
            .get(&price.raw())
            .is_some_and(|ids| ids.contains(&client_order_id)),
    );

    engine.cancel_order(&order, None);

    assert!(!engine.queue_pending.contains_key(&client_order_id));
    assert!(!engine.queue_ahead_total.contains_key(&client_order_id));
    assert!(!engine.queue_ahead_orders.contains_key(&client_order_id));
    assert!(!engine.queue_excess.contains_key(&client_order_id));
    assert!(!engine.queue_ids_by_price.contains_key(&price.raw()));
}

#[rstest]
#[case(OrderType::StopMarket, "1505.00", "stop")]
#[case(OrderType::StopLimit, "1505.00", "stop")]
#[case(OrderType::MarketIfTouched, "1490.00", "trigger")]
#[case(OrderType::LimitIfTouched, "1490.00", "trigger")]
fn test_modify_rejects_trigger_at_market(
    #[case] order_type: OrderType,
    #[case] trigger: &str,
    #[case] field: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from(trigger))
        .price(Price::from("1510.00"))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, account_id);
    let command_id = UUID4::new();

    let command = ModifyOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.venue_order_id(),
        None,
        None,
        Some(Price::from("1501.00")),
        command_id,
        2.into(),
        None,
        None,
        None,
    );

    engine.process_modify(&command, account_id);

    let events = events.borrow();

    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::ModifyRejected(rejected),
    ] = events.as_slice()
    else {
        panic!("Expected acceptance then modify rejection, received {events:?}");
    };

    assert_eq!(rejected.trader_id, order.trader_id());
    assert_eq!(rejected.strategy_id, order.strategy_id());
    assert_eq!(rejected.instrument_id, order.instrument_id());
    assert_eq!(rejected.client_order_id, order.client_order_id());
    assert_eq!(rejected.venue_order_id, Some(accepted.venue_order_id));
    assert_eq!(rejected.account_id, order.account_id());
    assert_eq!(rejected.causation_id, Some(command_id));
    assert_eq!(
        rejected.reason.as_str(),
        format!(
            "{order_type} BUY order new {field} px of 1501.00 was in the market: bid=1499.00, ask=1501.00"
        )
    );
}

#[rstest]
fn test_modify_reindexes_queue_position(
    #[values(
        OrderPriorityResetPolicy::PriceChange,
        OrderPriorityResetPolicy::PriceOrQuantityIncrease,
        OrderPriorityResetPolicy::AnyModify
    )]
    policy: OrderPriorityResetPolicy,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, _cache) = get_l3_queue_engine(instrument);
    engine.config.order_priority_reset_policy = policy;
    let old_price = Price::from("100.00");
    let new_price = Price::from("101.00");
    let client_order_id = ClientOrderId::from("O-MODIFY-QUEUE");
    let order = rest_l3_queue_order(&mut engine, old_price, 1, client_order_id);

    let new_level = OrderBookDelta::new(
        engine.instrument.id(),
        BookAction::Add,
        BookOrder::new(OrderSide::Sell, new_price, Quantity::from("10.000"), 2),
        0,
        2,
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_order_book_delta(&new_level).unwrap();

    let command = ModifyOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        order.venue_order_id(),
        None,
        Some(new_price),
        None,
        UUID4::new(),
        UnixNanos::from(3),
        None,
        None,
        None,
    );
    engine.process_modify(&command, AccountId::from("SIM-001"));

    assert!(!engine.queue_ids_by_price.contains_key(&old_price.raw()));
    assert_eq!(
        engine
            .queue_ids_by_price
            .get(&new_price.raw())
            .map(|ids| ids.iter().copied().collect::<Vec<_>>()),
        Some(vec![client_order_id]),
    );
    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(new_price.raw(), Quantity::from("10.000").raw())),
    );
    assert_eq!(
        engine
            .queue_ahead_orders
            .get(&client_order_id)
            .map(|orders| orders.keys().copied().collect::<Vec<_>>()),
        Some(vec![2]),
    );
}

#[rstest]
#[case::price_decrease(OrderPriorityResetPolicy::PriceChange, "3.000", "4.000", [0, 1])]
#[case::price_same(OrderPriorityResetPolicy::PriceChange, "5.000", "4.000", [0, 1])]
#[case::price_increase(OrderPriorityResetPolicy::PriceChange, "7.000", "4.000", [0, 1])]
#[case::increase_decrease(OrderPriorityResetPolicy::PriceOrQuantityIncrease, "3.000", "4.000", [0, 1])]
#[case::increase_same(OrderPriorityResetPolicy::PriceOrQuantityIncrease, "5.000", "4.000", [0, 1])]
#[case::increase_increase(OrderPriorityResetPolicy::PriceOrQuantityIncrease, "7.000", "17.000", [1, 0])]
#[case::any_decrease(OrderPriorityResetPolicy::AnyModify, "3.000", "17.000", [1, 0])]
#[case::any_same(OrderPriorityResetPolicy::AnyModify, "5.000", "17.000", [1, 0])]
#[case::any_increase(OrderPriorityResetPolicy::AnyModify, "7.000", "17.000", [1, 0])]
fn test_modify_order_priority_reset(
    #[values(BookType::L1_MBP, BookType::L2_MBP, BookType::L3_MBO)] book_type: BookType,
    #[case] policy: OrderPriorityResetPolicy,
    #[case] qty: &str,
    #[case] expected_ahead: &str,
    #[case] expected_indices: [usize; 2],
    #[values(
        (OrderSide::Buy, "100.00", AggressorSide::Sell),
        (OrderSide::Sell, "101.00", AggressorSide::Buy),
    )]
    market: (OrderSide, &str, AggressorSide),
) {
    let reset_priority = expected_indices[0] == 1;
    let (side, price, aggressor) = market;
    let price = Price::from(price);
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument, book_type);
    engine.config.order_priority_reset_policy = policy;
    let events = Rc::new(RefCell::new(Vec::new()));
    let saved_events = events.clone();
    engine.set_event_handler(Rc::new(move |event| {
        cache.borrow_mut().update_order(&event).unwrap();
        saved_events.borrow_mut().push(event);
    }));

    let quote = QuoteTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        1.into(),
        1.into(),
    );

    if book_type == BookType::L1_MBP {
        engine.process_quote_tick(&quote);
    } else {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(side, price, Quantity::from("10.000"), 1),
                0,
                1,
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    let ids = [
        ClientOrderId::from("MODIFY-FIRST"),
        ClientOrderId::from("MODIFY-SECOND"),
    ];

    for id in ids {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(engine.instrument.id())
            .client_order_id(id)
            .side(side)
            .price(price)
            .quantity(Quantity::from("5.000"))
            .post_only(true)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    }

    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        price,
        Quantity::from("6.000"),
        aggressor,
        TradeId::from("PROGRESS"),
        2.into(),
        2.into(),
    ));
    assert_eq!(
        engine.queue_ahead_total[&ids[0]],
        (price.raw(), Quantity::from("4.000").raw())
    );

    if book_type == BookType::L1_MBP {
        engine.process_quote_tick(&QuoteTick::new(
            quote.instrument_id,
            quote.bid_price,
            quote.ask_price,
            Quantity::from("17.000"),
            Quantity::from("17.000"),
            3.into(),
            3.into(),
        ));
    } else {
        let (action, size, id) = if book_type == BookType::L3_MBO {
            (BookAction::Add, "7.000", 2)
        } else {
            (BookAction::Update, "17.000", 1)
        };

        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                action,
                BookOrder::new(side, price, Quantity::from(size), id),
                0,
                3,
                3.into(),
                3.into(),
            ))
            .unwrap();
    }

    let order = engine.order_snapshot(ids[0]).unwrap();
    let quantity = Quantity::from(qty);
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            ids[0],
            order.venue_order_id(),
            Some(quantity),
            None,
            None,
            UUID4::new(),
            4.into(),
            None,
            None,
            None,
        ),
        AccountId::from("SIM-001"),
    );
    let expected_ahead = Quantity::from(expected_ahead);
    let expected_ids = expected_indices.map(|index| ids[index]);
    let orders = engine.core.get_orders();

    assert_eq!(
        orders.iter().map(|o| o.client_order_id).collect::<Vec<_>>(),
        expected_ids
    );
    assert_eq!(
        engine.queue_ahead_total[&ids[0]],
        (price.raw(), expected_ahead.raw())
    );
    assert_eq!(engine.order_snapshot(ids[0]).unwrap().quantity(), quantity);

    if book_type == BookType::L3_MBO {
        let expected = if reset_priority {
            vec![
                (1, Quantity::from("10.000").raw()),
                (2, Quantity::from("7.000").raw()),
            ]
        } else {
            vec![(1, Quantity::from("4.000").raw())]
        };

        assert_eq!(
            engine.queue_ahead_orders[&ids[0]]
                .iter()
                .map(|(id, qty)| (*id, *qty))
                .collect::<Vec<_>>(),
            expected
        );
        assert_l3_queue_synced(&engine);
    }

    events.borrow_mut().clear();
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        price,
        Quantity::from("5.000"),
        aggressor,
        TradeId::from("FILL"),
        5.into(),
        5.into(),
    ));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    let expected_fills = vec![(expected_ids[0], price, Quantity::from("1.000"))];

    assert_eq!(fills, expected_fills);
}

// The trigger an amended order has, as it stands before the amend
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AmendedTrigger {
    // The order type has no trigger
    None,
    // A trailing order whose trigger the venue has not yet set
    Unset,
    Armed,
    Fired,
}

impl AmendedTrigger {
    fn of(order: &OrderAny) -> Self {
        match (order.is_triggered(), order.trigger_price()) {
            (None, _) => Self::None,
            (Some(true), _) => Self::Fired,
            (Some(false), None) => Self::Unset,
            (Some(false), Some(_)) => Self::Armed,
        }
    }
}

// A modify: the limit price moved to a level behind the touch on the order's side (level 0 is the
// touch), the trigger moved one level further from the touch, or the quantity increased
#[derive(Clone, Copy, Debug)]
enum QueueAmend {
    Price(u32),
    Trigger,
    QuantityIncrease,
}

// The limit rests this many levels behind the touch, so the price amends move it toward the touch,
// to it, or away from it
const QUEUE_AMEND_RESTING_LEVEL: u32 = 2;
// The trigger is behind every limit the amends set, as a buy limit-if-touched needs its trigger at
// or below its limit
const QUEUE_AMEND_TRIGGER_LEVEL: u32 = QUEUE_AMEND_RESTING_LEVEL + 2;

fn queue_amends() -> impl Iterator<Item = QueueAmend> {
    (0..=QUEUE_AMEND_RESTING_LEVEL + 1)
        .filter(|level| *level != QUEUE_AMEND_RESTING_LEVEL)
        .map(QueueAmend::Price)
        .chain([QueueAmend::Trigger, QueueAmend::QuantityIncrease])
}

// One order to amend: the book, the side, the order type, whether it is built with a trigger price,
// whether its trigger is fired before the amend, and the amend
#[derive(Clone, Copy, Debug)]
struct QueueAmendCase {
    book_type: BookType,
    side: OrderSide,
    order_type: OrderType,
    with_trigger: bool,
    fire: bool,
    amend: QueueAmend,
}

// What one case showed: the order left the engine before the amend, the amend does not apply to
// it, or the amend ran and left the queue entry the law expects (whether the order queued)
enum QueueAmendOutcome {
    NotHeld(OrderStatus),
    NotApplicable,
    Checked(AmendedTrigger, bool),
}

// The price `level` whole units behind the touch on the side's own side of the book
fn queue_amend_level(engine: &OrderMatchingEngine, side: OrderSide, level: u32) -> Price {
    let level = f64::from(level);

    match side {
        OrderSide::Buy => {
            let bid = engine.best_bid_price().unwrap();
            Price::new(bid.as_f64() - level, bid.precision)
        }
        _ => {
            let ask = engine.best_ask_price().unwrap();
            Price::new(ask.as_f64() + level, ask.precision)
        }
    }
}

// Every field an order type may read is set, so each type takes what it needs. The quantity is
// more than the 10 displayed, so a market-to-limit order leaves a remainder resting as a limit.
// The orders trigger on the last price and no trade prints, so a trigger fires only when the
// engine is told to fire it, and a trailing trigger the venue sets awaits a last price
fn build_queue_amend_order(
    engine: &OrderMatchingEngine,
    order_type: OrderType,
    side: OrderSide,
    with_trigger: bool,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("O-QUEUE-AMEND"))
        .side(side)
        .quantity(Quantity::from("15.000"))
        .price(queue_amend_level(engine, side, QUEUE_AMEND_RESTING_LEVEL))
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(dec!(1))
        .limit_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true);

    if with_trigger {
        builder.trigger_price(queue_amend_level(engine, side, QUEUE_AMEND_TRIGGER_LEVEL));
    }
    builder.build()
}

// A queue engine with the policy, and 10 displayed at a 100 bid and a 101 ask
fn queue_amend_engine(
    book_type: BookType,
    policy: OrderPriorityResetPolicy,
) -> (OrderMatchingEngine, Rc<RefCell<Cache>>) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument, book_type);
    engine.config.order_priority_reset_policy = policy;

    let instrument_id = engine.instrument.id();
    let (bid, ask, size) = (
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
    );

    if book_type == BookType::L1_MBP {
        engine.process_quote_tick(&QuoteTick::new(
            instrument_id,
            bid,
            ask,
            size,
            size,
            1.into(),
            1.into(),
        ));
    } else {
        for (order_id, (side, price)) in (1..).zip([(OrderSide::Buy, bid), (OrderSide::Sell, ask)])
        {
            let delta = OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(side, price, size, order_id),
                0,
                order_id,
                1.into(),
                1.into(),
            );
            engine.process_order_book_delta(&delta).unwrap();
        }
    }

    (engine, cache)
}

// The price of the order's queue entry, whether it waits behind an L1 touch or counts the size
// ahead of it
fn queue_entry_price(
    engine: &OrderMatchingEngine,
    client_order_id: ClientOrderId,
) -> Option<PriceRaw> {
    engine
        .queue_pending
        .get(&client_order_id)
        .copied()
        .or_else(|| {
            engine
                .queue_ahead_total
                .get(&client_order_id)
                .map(|&(price_raw, _)| price_raw)
        })
}

// Submits the order, fires its trigger if the case asks, then amends it as a strategy does, marking
// it pending update in the cache first. With deferred events the engine's events reach the cache
// only after the amend; a fired order's trigger is fired by the market, after its earlier events
// have reached the cache
fn run_queue_amend_case(
    case: QueueAmendCase,
    policy: OrderPriorityResetPolicy,
    defer_events: bool,
) -> Result<QueueAmendOutcome, String> {
    let QueueAmendCase {
        book_type,
        side,
        order_type,
        with_trigger,
        fire,
        amend,
    } = case;
    let account_id = AccountId::from("SIM-001");
    let (mut engine, cache) = queue_amend_engine(book_type, policy);
    let events = Rc::new(RefCell::new(Vec::new()));
    let handler_events = Rc::clone(&events);
    let handler_cache = Rc::clone(&cache);
    engine.set_event_handler(Rc::new(move |event: OrderEventAny| {
        if !defer_events && let Ok(mut cache) = handler_cache.try_borrow_mut() {
            let _ = cache.update_order(&event);
        }
        handler_events.borrow_mut().push(event);
    }));

    let mut delivered = 0;
    let deliver = |delivered: &mut usize| {
        if defer_events {
            for event in &events.borrow()[*delivered..] {
                let _ = cache.borrow_mut().update_order(event);
            }
        }
        *delivered = events.borrow().len();
    };

    let mut order = build_queue_amend_order(&engine, order_type, side, with_trigger);
    let client_order_id = order.client_order_id();
    process_cached_order(&mut engine, &mut order, account_id);

    if fire {
        deliver(&mut delivered);
        engine.trigger_stop_order(client_order_id);
        deliver(&mut delivered);
    }

    if !engine.core.order_exists(client_order_id) {
        deliver(&mut delivered);
        let status = cache.borrow().order(&client_order_id).unwrap().status();
        return Ok(QueueAmendOutcome::NotHeld(status));
    }

    let before = cache.borrow().order(&client_order_id).unwrap().clone();
    let trigger = AmendedTrigger::of(&before);
    let (quantity, price, trigger_price) = match amend {
        QueueAmend::Price(level) if before.price().is_some() => {
            (None, Some(queue_amend_level(&engine, side, level)), None)
        }
        QueueAmend::Trigger if trigger == AmendedTrigger::Armed => (
            None,
            None,
            Some(queue_amend_level(
                &engine,
                side,
                QUEUE_AMEND_TRIGGER_LEVEL + 1,
            )),
        ),
        QueueAmend::QuantityIncrease => (
            Some(before.quantity() + Quantity::from("1.000")),
            None,
            None,
        ),
        _ => return Ok(QueueAmendOutcome::NotApplicable),
    };

    let command_id = UUID4::new();
    let mut pending_update = OrderPendingUpdateSpec::builder()
        .trader_id(before.trader_id())
        .strategy_id(before.strategy_id())
        .instrument_id(before.instrument_id())
        .client_order_id(client_order_id)
        .maybe_account_id(before.account_id())
        .maybe_venue_order_id(before.venue_order_id())
        .build();
    pending_update.causation_id = Some(command_id);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending_update))
        .unwrap();

    let entry_before = queue_entry_price(&engine, client_order_id);
    let amend_events = events.borrow().len();
    engine.process_modify(
        &ModifyOrder::new(
            before.trader_id(),
            None,
            before.strategy_id(),
            before.instrument_id(),
            client_order_id,
            before.venue_order_id(),
            quantity,
            price,
            trigger_price,
            command_id,
            2.into(),
            None,
            None,
            None,
        ),
        account_id,
    );
    let entry = queue_entry_price(&engine, client_order_id);
    let updated = events.borrow()[amend_events..]
        .iter()
        .any(|event| matches!(event, OrderEventAny::Updated(_)));
    deliver(&mut delivered);
    let after = cache.borrow().order(&client_order_id).unwrap().clone();

    // The policy's reset, as its variants document it
    let price_changed =
        after.price() != before.price() || after.trigger_price() != before.trigger_price();
    let reset = updated
        && match policy {
            OrderPriorityResetPolicy::PriceChange => price_changed,
            OrderPriorityResetPolicy::PriceOrQuantityIncrease => {
                price_changed || after.quantity() > before.quantity()
            }
            OrderPriorityResetPolicy::AnyModify => true,
        };

    // The law: an order rests in the book as a limit while it is open, has a limit price and has
    // fired any trigger it has. A reset queues such an order at its price, and no other order
    let rests_as_limit = !after.is_closed() && after.is_triggered().unwrap_or(true);
    let expected = if reset {
        after
            .price()
            .filter(|_| rests_as_limit)
            .map(|price| price.raw())
    } else {
        entry_before
    };

    if entry == expected {
        Ok(QueueAmendOutcome::Checked(trigger, expected.is_some()))
    } else {
        Err(format!(
            "{book_type:?} {side:?} {order_type:?} {trigger:?} {amend:?}: queue entry {entry:?}, \
             expected {expected:?} (status {:?}, reset {reset})",
            after.status()
        ))
    }
}

// Which orders hold a queue position after a modify: only an order resting in the book as a limit.
// The cases are every order type in each trigger state the engine leaves it in, on each side and
// book type, under each modify that may reset the queue. A modify the policy does not reset leaves
// the queue as it was. With deferred events the submit and the modify reach the engine before
// `OrderAccepted` reaches the cache, as with `use_message_queue=false`
#[rstest]
fn test_modify_queue_position_only_while_resting_as_limit(
    #[values(
        OrderPriorityResetPolicy::PriceChange,
        OrderPriorityResetPolicy::PriceOrQuantityIncrease,
        OrderPriorityResetPolicy::AnyModify
    )]
    policy: OrderPriorityResetPolicy,
    #[values(false, true)] defer_events: bool,
) {
    let mut checked: BTreeMap<(String, AmendedTrigger), (usize, usize)> = BTreeMap::new();
    let mut not_held: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut failures = Vec::new();

    for book_type in BookType::iter() {
        for side in [OrderSide::Buy, OrderSide::Sell] {
            for order_type in OrderType::iter() {
                // An order type with a trigger is amended armed and fired, and one whose trigger
                // the venue trails also before the venue sets it
                let (engine, _) = queue_amend_engine(book_type, policy);
                let probe = build_queue_amend_order(&engine, order_type, side, true);
                let mut setups = vec![(true, false)];

                if probe.is_triggered().is_some() {
                    setups.push((true, true));

                    if probe.trailing_offset().is_some() {
                        setups.push((false, false));
                    }
                }

                for (with_trigger, fire) in setups {
                    for amend in queue_amends() {
                        let case = QueueAmendCase {
                            book_type,
                            side,
                            order_type,
                            with_trigger,
                            fire,
                            amend,
                        };

                        match run_queue_amend_case(case, policy, defer_events) {
                            Ok(QueueAmendOutcome::Checked(trigger, queued)) => {
                                let cases = checked
                                    .entry((order_type.to_string(), trigger))
                                    .or_default();
                                cases.0 += 1;
                                cases.1 += usize::from(queued);
                            }
                            Ok(QueueAmendOutcome::NotHeld(status)) => {
                                *not_held
                                    .entry((order_type.to_string(), format!("{status:?}")))
                                    .or_default() += 1;
                            }
                            Ok(QueueAmendOutcome::NotApplicable) => {}
                            Err(failure) => failures.push(failure),
                        }
                    }
                }
            }
        }
    }

    for ((order_type, trigger), (cases, queued)) in &checked {
        println!("{order_type} {trigger:?}: {cases} cases checked, {queued} queued");
    }

    for ((order_type, status), cases) in &not_held {
        println!("{order_type}: {status} before the amend, so not amended, in {cases} cases");
    }

    assert!(!checked.is_empty());
    assert!(
        failures.is_empty(),
        "{} cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[rstest]
fn test_modify_order_priority_without_queue_tracking(
    #[values(
        OrderPriorityResetPolicy::PriceChange,
        OrderPriorityResetPolicy::PriceOrQuantityIncrease,
        OrderPriorityResetPolicy::AnyModify
    )]
    policy: OrderPriorityResetPolicy,
    #[values(false, true)] rejected: bool,
    #[values(false, true)] internal: bool,
) {
    let reset_priority = policy == OrderPriorityResetPolicy::AnyModify;
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.order_priority_reset_policy = policy;
    let ids = [
        ClientOrderId::from("MODIFY-FIRST"),
        ClientOrderId::from("MODIFY-SECOND"),
    ];

    for id in ids {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(engine.instrument.id())
            .client_order_id(id)
            .side(OrderSide::Buy)
            .price(Price::from("1499.00"))
            .quantity(Quantity::from("5.000"))
            .post_only(true)
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    }

    events.borrow_mut().clear();
    let order = engine.order_snapshot(ids[0]).unwrap();
    let price = rejected.then_some(Price::from("1501.00"));

    if internal {
        assert_eq!(
            engine.update_order(
                &order,
                Some(Quantity::from("3.000")),
                price,
                None,
                Some(false),
                None
            ),
            !rejected
        );
        engine.resync_core_entry(ids[0]);
    } else {
        engine.process_modify(
            &ModifyOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                ids[0],
                order.venue_order_id(),
                Some(Quantity::from("3.000")),
                price,
                None,
                UUID4::new(),
                2.into(),
                None,
                None,
                None,
            ),
            AccountId::from("SIM-001"),
        );
    }

    let expected = if reset_priority && !rejected && !internal {
        vec![ids[1], ids[0]]
    } else {
        ids.to_vec()
    };

    assert_eq!(
        engine
            .core
            .get_orders_bid()
            .iter()
            .map(|o| o.client_order_id)
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        engine.order_snapshot(ids[0]).unwrap().quantity(),
        Quantity::from(if rejected { "5.000" } else { "3.000" })
    );
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| matches!(e, OrderEventAny::ModifyRejected(_)))
            .count(),
        usize::from(rejected)
    );
}

#[rstest]
fn test_modify_order_priority_preserves_rejected_and_internal_queue(
    #[values(
        OrderPriorityResetPolicy::PriceChange,
        OrderPriorityResetPolicy::PriceOrQuantityIncrease,
        OrderPriorityResetPolicy::AnyModify
    )]
    policy: OrderPriorityResetPolicy,
    #[values(false, true)] internal: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, _cache) = get_l3_queue_engine(instrument);
    engine.config.order_priority_reset_policy = policy;
    let price = Price::from("100.00");
    let order = rest_l3_queue_order(&mut engine, price, 1, ClientOrderId::from("MODIFY-QUEUE"));
    let id = order.client_order_id();
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        price,
        Quantity::from("6.000"),
        AggressorSide::Buy,
        TradeId::from("PROGRESS"),
        2.into(),
        2.into(),
    ));

    if internal {
        assert!(engine.update_order(
            &order,
            Some(Quantity::from("3.000")),
            None,
            None,
            Some(false),
            None
        ));
        engine.resync_core_entry(id);
    } else {
        engine.process_modify(
            &ModifyOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                id,
                order.venue_order_id(),
                Some(Quantity::from("3.000")),
                Some(Price::from("100.001")),
                None,
                UUID4::new(),
                3.into(),
                None,
                None,
                None,
            ),
            AccountId::from("SIM-001"),
        );
    }

    assert_eq!(
        engine.queue_ahead_total[&id],
        (price.raw(), Quantity::from("4.000").raw())
    );
    assert_eq!(
        engine.queue_ahead_orders[&id]
            .iter()
            .map(|(id, qty)| (*id, *qty))
            .collect::<Vec<_>>(),
        vec![(1, Quantity::from("4.000").raw())]
    );
    assert_eq!(
        engine.order_snapshot(id).unwrap().quantity(),
        Quantity::from(if internal { "3.000" } else { "5.000" })
    );
    assert_l3_queue_synced(&engine);
}

#[rstest]
#[case::legacy(OrderPriorityResetPolicy::PriceChange, "7.000", "100.00", "4.000")]
#[case::increase(
    OrderPriorityResetPolicy::PriceOrQuantityIncrease,
    "7.000",
    "100.00",
    "10.000"
)]
#[case::price(
    OrderPriorityResetPolicy::PriceOrQuantityIncrease,
    "5.000",
    "101.00",
    "7.000"
)]
#[case::any(OrderPriorityResetPolicy::AnyModify, "3.000", "100.00", "10.000")]
fn test_modify_order_priority_with_deferred_acceptance(
    #[case] policy: OrderPriorityResetPolicy,
    #[case] qty: &str,
    #[case] limit: &str,
    #[case] expected_ahead: &str,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, _cache) = get_l3_queue_engine(instrument);
    engine.config.order_priority_reset_policy = policy;
    engine.set_event_handler(Rc::new(|_| {}));
    let price = Price::from("100.00");
    let order = rest_l3_queue_order(
        &mut engine,
        price,
        1,
        ClientOrderId::from("MODIFY-DEFERRED"),
    );
    let id = order.client_order_id();
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        price,
        Quantity::from("6.000"),
        AggressorSide::Buy,
        TradeId::from("PROGRESS"),
        2.into(),
        2.into(),
    ));
    assert_eq!(
        engine.queue_ahead_total[&id],
        (price.raw(), Quantity::from("4.000").raw())
    );
    let new_price = Price::from(limit);
    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("101.00"),
                Quantity::from("7.000"),
                2,
            ),
            0,
            3,
            3.into(),
            3.into(),
        ))
        .unwrap();
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            order.venue_order_id(),
            Some(Quantity::from(qty)),
            Some(new_price),
            None,
            UUID4::new(),
            3.into(),
            None,
            None,
            None,
        ),
        AccountId::from("SIM-001"),
    );
    let refreshed = engine.order_snapshot(id).unwrap();
    assert_eq!(refreshed.status(), OrderStatus::Submitted);
    assert_eq!(refreshed.quantity(), Quantity::from(qty));
    assert_eq!(refreshed.price(), Some(new_price));
    assert_eq!(
        engine.queue_ahead_total[&id],
        (new_price.raw(), Quantity::from(expected_ahead).raw())
    );
    assert_eq!(
        engine
            .core
            .get_orders_ask()
            .iter()
            .map(|o| o.client_order_id)
            .collect::<Vec<_>>(),
        vec![id]
    );
    assert_l3_queue_synced(&engine);
}

#[rstest]
#[case::legacy(OrderPriorityResetPolicy::PriceChange, "0.000", Some(0))]
#[case::increase(OrderPriorityResetPolicy::PriceOrQuantityIncrease, "0.000", Some(0))]
#[case::any(OrderPriorityResetPolicy::AnyModify, "10.000", None)]
fn test_modify_order_priority_resets_partially_filled_remainder(
    #[case] policy: OrderPriorityResetPolicy,
    #[case] expected_ahead: &str,
    #[case] expected_excess: Option<QuantityRaw>,
    #[values("4.000", "2.000")] qty: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.queue_position = true;
    engine.config.order_priority_reset_policy = policy;
    let price = Price::from("1499.00");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Buy)
        .price(price)
        .quantity(Quantity::from("5.000"))
        .post_only(true)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    let id = order.client_order_id();
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        price,
        Quantity::from("12.000"),
        AggressorSide::Sell,
        TradeId::from("PARTIAL"),
        2.into(),
        2.into(),
    ));
    assert_eq!(
        engine.order_snapshot(id).unwrap().filled_qty(),
        Quantity::from("2.000")
    );
    events.borrow_mut().clear();
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            order.venue_order_id(),
            Some(Quantity::from(qty)),
            None,
            None,
            UUID4::new(),
            3.into(),
            None,
            None,
            None,
        ),
        AccountId::from("SIM-001"),
    );
    let refreshed = engine.order_snapshot(id).unwrap();
    assert_eq!(refreshed.quantity(), Quantity::from(qty));
    assert_eq!(refreshed.filled_qty(), Quantity::from("2.000"));

    if qty == "2.000" {
        assert_eq!(refreshed.status(), OrderStatus::Canceled);
        assert!(!engine.core.order_exists(id));
        assert!(!engine.queue_ahead_total.contains_key(&id));
    } else {
        assert_eq!(refreshed.status(), OrderStatus::PartiallyFilled);
        assert_eq!(refreshed.leaves_qty(), Quantity::from("2.000"));
        assert_eq!(
            engine.queue_ahead_total[&id],
            (price.raw(), Quantity::from(expected_ahead).raw())
        );
        assert_eq!(engine.queue_excess.get(&id).copied(), expected_excess);
    }

    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        0
    );
}

#[rstest]
#[case::legacy(OrderPriorityResetPolicy::PriceChange, [0, 1])]
#[case::increase(OrderPriorityResetPolicy::PriceOrQuantityIncrease, [1, 0])]
#[case::any(OrderPriorityResetPolicy::AnyModify, [1, 0])]
fn test_modify_order_priority_triggered_limit_trigger_change(
    #[case] policy: OrderPriorityResetPolicy,
    #[case] expected_indices: [usize; 2],
) {
    let (mut engine, _events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.order_priority_reset_policy = policy;
    engine.config.trade_execution = false;
    let ids = [
        ClientOrderId::from("MODIFY-TRIGGERED"),
        ClientOrderId::from("MODIFY-PEER"),
    ];
    let mut stop = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ids[0])
        .side(OrderSide::Buy)
        .price(Price::from("1499.00"))
        .trigger_price(Price::from("1502.00"))
        .trigger_type(TriggerType::LastPrice)
        .quantity(Quantity::from("5.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut stop, AccountId::from("SIM-001"));
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        Price::from("1502.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::from("TRIGGER"),
        2.into(),
        2.into(),
    ));
    assert_eq!(
        engine.order_snapshot(ids[0]).unwrap().status(),
        OrderStatus::Triggered
    );
    let mut peer = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ids[1])
        .side(OrderSide::Buy)
        .price(Price::from("1499.00"))
        .quantity(Quantity::from("5.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut peer, AccountId::from("SIM-001"));
    engine.process_modify(
        &ModifyOrder::new(
            stop.trader_id(),
            None,
            stop.strategy_id(),
            stop.instrument_id(),
            ids[0],
            stop.venue_order_id(),
            None,
            None,
            Some(Price::from("1503.00")),
            UUID4::new(),
            3.into(),
            None,
            None,
            None,
        ),
        AccountId::from("SIM-001"),
    );
    let refreshed = engine.order_snapshot(ids[0]).unwrap();
    assert_eq!(refreshed.status(), OrderStatus::Triggered);
    assert_eq!(refreshed.quantity(), Quantity::from("5.000"));
    assert_eq!(refreshed.trigger_price(), Some(Price::from("1503.00")));
    assert_eq!(
        engine
            .core
            .get_orders_bid()
            .iter()
            .map(|order| order.client_order_id)
            .collect::<Vec<_>>(),
        expected_indices.map(|i| ids[i])
    );
}

#[rstest]
#[case::legacy(OrderPriorityResetPolicy::PriceChange, [0, 1])]
#[case::increase(OrderPriorityResetPolicy::PriceOrQuantityIncrease, [0, 1])]
#[case::any(OrderPriorityResetPolicy::AnyModify, [1, 0])]
fn test_modify_order_priority_uses_effective_qty(
    #[case] policy: OrderPriorityResetPolicy,
    #[case] expected_indices: [usize; 2],
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.order_priority_reset_policy = policy;
    engine.config.oto_full_trigger = true;
    let book = OrderBook::new(engine.instrument.id(), BookType::L2_MBP);
    engine.set_fill_model(FillModelHandle::new(TestBookFillModel { book }));
    let ids = [
        ClientOrderId::from("MODIFY-CHILD"),
        ClientOrderId::from("MODIFY-PEER"),
    ];
    let parent_id = ClientOrderId::from("MODIFY-PARENT");
    let parent_instrument = InstrumentAny::CurrencyPair(currency_pair_ethusdt());
    assert_ne!(parent_instrument.id(), engine.instrument.id());
    let parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(parent_instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("5.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![ids[0]])
        .submit(true)
        .build();
    let fill = TestOrderEventStubs::filled(
        &parent,
        &parent_instrument,
        None,
        None,
        Some(Price::from("1500.00")),
        None,
        None,
        Some(Money::zero(parent_instrument.quote_currency())),
        None,
        None,
    );
    engine
        .cache
        .borrow_mut()
        .add_order(parent, None, None, false)
        .unwrap();
    engine.cache.borrow_mut().update_order(&fill).unwrap();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ids[0])
        .side(OrderSide::Buy)
        .price(Price::from("1499.00"))
        .quantity(Quantity::from("5.000"))
        .parent_order_id(parent_id)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut child, AccountId::from("SIM-001"));
    let mut peer = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ids[1])
        .side(OrderSide::Buy)
        .price(Price::from("1499.00"))
        .quantity(Quantity::from("5.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut peer, AccountId::from("SIM-001"));
    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("1499.00"),
                Quantity::from("10.000"),
                2,
            ),
            RecordFlag::F_LAST as u8,
            2,
            2.into(),
            2.into(),
        ))
        .unwrap();
    events.borrow_mut().clear();
    engine.process_modify(
        &ModifyOrder::new(
            child.trader_id(),
            None,
            child.strategy_id(),
            child.instrument_id(),
            ids[0],
            child.venue_order_id(),
            Some(Quantity::from("7.000")),
            None,
            None,
            UUID4::new(),
            3.into(),
            None,
            None,
            None,
        ),
        AccountId::from("SIM-001"),
    );
    let refreshed = engine.order_snapshot(ids[0]).unwrap();

    let updates: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) => Some((update.client_order_id, update.quantity)),
            _ => None,
        })
        .collect();

    assert_eq!(
        updates,
        vec![
            (ids[0], Quantity::from("7.000")),
            (ids[0], Quantity::from("5.000"))
        ]
    );
    assert_eq!(refreshed.quantity(), Quantity::from("5.000"));
    assert_eq!(refreshed.filled_qty(), Quantity::from("0.000"));
    assert_eq!(refreshed.status(), OrderStatus::Accepted);
    assert_eq!(
        engine
            .core
            .get_orders_bid()
            .iter()
            .map(|order| order.client_order_id)
            .collect::<Vec<_>>(),
        expected_indices.map(|i| ids[i])
    );
}

#[rstest]
#[case::snapshot("snapshot", false)]
#[case::size_cap("size_cap", false)]
#[case::price_move_tracked("price_move", false)]
#[case::price_move_pending("price_move", true)]
#[case::quote("quote", true)]
#[case::trade("trade", true)]
fn test_queue_refresh_removes_missing_or_closed_orders(
    #[case] refresh: &str,
    #[case] pending: bool,
    #[values(false, true)] missing: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument, BookType::L1_MBP);
    let order = post_match_closed_limit_order();
    let id = order.client_order_id();
    let price = order.price().unwrap();
    let price_raw = price.raw();
    let ahead_raw = Quantity::from("3.000").raw();

    if !missing {
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
    }

    engine
        .queue_ids_by_price
        .entry(price_raw)
        .or_default()
        .insert(id);
    if pending {
        engine.queue_pending.insert(id, price_raw);
    } else {
        engine.queue_ahead_total.insert(id, (price_raw, ahead_raw));
    }

    match refresh {
        "snapshot" => engine.rebase_queue_positions(),
        "size_cap" => engine.cap_queue_ahead(price_raw, 0, Some(OrderSide::Buy)),
        "price_move" => engine.adjust_l1_queue_on_price_move(price_raw, 0, OrderSide::Buy),
        "quote" => engine.resolve_pending_l1_snapshots(price_raw, 0, price_raw, 0),
        "trade" => engine.process_trade_tick(&TradeTick::new(
            engine.instrument.id(),
            price,
            Quantity::from("1.000"),
            AggressorSide::Sell,
            TradeId::from("REFRESH"),
            1.into(),
            1.into(),
        )),
        _ => unreachable!("Unknown queue refresh"),
    }

    assert!(engine.queue_pending.is_empty());
    assert!(engine.queue_ahead_total.is_empty());
    assert!(engine.queue_ids_by_price.is_empty());
}

#[rstest]
fn test_snapshot_rebases_l2_queue_position_after_size_decrease() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let (mut engine, cache) = get_queue_engine(instrument, BookType::L2_MBP);

    let initial = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("10.000"),
            0,
        ),
        0,
        1,
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_order_book_delta(&initial).unwrap();

    let client_order_id = ClientOrderId::from("O-SNAPSHOT-DECREASE");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("10.000").raw())),
    );

    let clear = OrderBookDelta::clear(
        instrument_id,
        2,
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_order_book_delta(&clear).unwrap();
    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("10.000").raw())),
        "partial snapshot must not discard the old queue estimate",
    );

    let snapshot = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("8.000"),
            0,
        ),
        RecordFlag::F_LAST as u8,
        2,
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_order_book_delta(&snapshot).unwrap();

    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("8.000").raw())),
    );
    assert!(cache.borrow().order(&client_order_id).is_some());
}

#[rstest]
fn test_snapshot_rebase_does_not_increase_l2_queue_position() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let (mut engine, _cache) = get_queue_engine(instrument, BookType::L2_MBP);

    let initial = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("10.000"),
            0,
        ),
        0,
        1,
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_order_book_delta(&initial).unwrap();

    let client_order_id = ClientOrderId::from("O-SNAPSHOT-INCREASE");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

    let snapshot = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("15.000"),
            0,
        ),
        RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
        2,
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_order_book_delta(&snapshot).unwrap();

    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("10.000").raw())),
    );
}

#[rstest]
fn test_depth_rebases_l2_queue_position() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let (mut engine, _cache) = get_queue_engine(instrument, BookType::L2_MBP);

    let mut asks = [BookOrder::default(); DEPTH10_LEN];

    asks[0] = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.00"),
        Quantity::from("10.000"),
        0,
    );

    let initial = OrderBookDepth::new(
        instrument_id,
        [BookOrder::default(); DEPTH10_LEN],
        asks,
        [0; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        0,
        1,
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_order_book_depth(&initial).unwrap();

    let client_order_id = ClientOrderId::from("O-DEPTH-REBASE");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

    asks[0] = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.00"),
        Quantity::from("8.000"),
        0,
    );

    let replacement = OrderBookDepth::new(
        instrument_id,
        [BookOrder::default(); DEPTH10_LEN],
        asks,
        [0; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        0,
        2,
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_order_book_depth(&replacement).unwrap();

    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("8.000").raw())),
    );
}

#[rstest]
fn test_snapshot_rebases_each_l3_order_independently() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let (mut engine, _cache) = get_l3_queue_engine(instrument);

    for (order_id, sequence) in [(1, 1), (2, 2)] {
        let delta = OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("100.00"),
                Quantity::from("5.000"),
                order_id,
            ),
            0,
            sequence,
            UnixNanos::from(sequence),
            UnixNanos::from(sequence),
        );
        engine.process_order_book_delta(&delta).unwrap();
    }

    let client_order_id = ClientOrderId::from("O-SNAPSHOT-L3");
    let order = rest_l3_queue_order(&mut engine, Price::from("100.00"), 3, client_order_id);
    assert_eq!(
        engine.queue_ahead_orders[&client_order_id]
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![1, 2, 3],
    );
    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("20.000").raw())),
    );

    let snapshot = OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::clear(
                instrument_id,
                4,
                UnixNanos::from(4_u64),
                UnixNanos::from(4_u64),
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from("100.00"),
                    Quantity::from("10.000"),
                    1,
                ),
                RecordFlag::F_SNAPSHOT as u8,
                4,
                UnixNanos::from(4_u64),
                UnixNanos::from(4_u64),
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from("100.00"),
                    Quantity::from("5.000"),
                    2,
                ),
                RecordFlag::F_LAST as u8,
                4,
                UnixNanos::from(4_u64),
                UnixNanos::from(4_u64),
            ),
        ],
    );
    engine.process_order_book_deltas(&snapshot).unwrap();

    assert_eq!(
        engine.queue_ahead_orders[&client_order_id]
            .iter()
            .map(|(&order_id, &size)| (order_id, size))
            .collect::<Vec<_>>(),
        vec![
            (1, Quantity::from("5.000").raw()),
            (2, Quantity::from("5.000").raw())
        ],
    );
    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("10.000").raw())),
    );

    let delete_a = OrderBookDelta::new(
        instrument_id,
        BookAction::Delete,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("10.000"),
            1,
        ),
        0,
        5,
        UnixNanos::from(5_u64),
        UnixNanos::from(5_u64),
    );
    engine.process_order_book_delta(&delete_a).unwrap();

    assert_eq!(
        engine.queue_ahead_orders[&client_order_id]
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![2],
    );
    assert_eq!(
        engine.queue_ahead_total.get(&client_order_id),
        Some(&(Price::from("100.00").raw(), Quantity::from("5.000").raw())),
    );
    assert_eq!(order.client_order_id(), client_order_id);
}

#[rstest]
fn test_queue_price_index_filters_other_prices() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, _cache) = get_l3_queue_engine(instrument);
    let target_price = Price::from("100.00");
    let other_price = Price::from("101.00");
    let target_id = ClientOrderId::from("O-QUEUE-TARGET");
    let other_id = ClientOrderId::from("O-QUEUE-OTHER");

    rest_l3_queue_order(&mut engine, target_price, 1, target_id);
    rest_l3_queue_order(&mut engine, other_price, 2, other_id);

    let indexed_ids = engine.take_queue_ids_at_price(target_price.raw());

    assert_eq!(indexed_ids, vec![target_id]);
    assert!(
        engine
            .queue_ids_by_price
            .get(&other_price.raw())
            .is_some_and(|ids| ids.contains(&other_id)),
    );
}

fn rest_l3_queue_order(
    engine: &mut OrderMatchingEngine,
    price: Price,
    sequence: u64,
    client_order_id: ClientOrderId,
) -> OrderAny {
    let instrument_id = engine.instrument.id();

    let delta = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(OrderSide::Sell, price, Quantity::from("10.000"), sequence),
        0,
        sequence,
        UnixNanos::from(sequence),
        UnixNanos::from(sequence),
    );
    engine.process_order_book_delta(&delta).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .price(price)
        .quantity(Quantity::from("5.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    process_cached_order(engine, &mut order, AccountId::from("SIM-001"));

    order
}

#[derive(Clone, Copy, Debug)]
enum QueueEvent {
    Add { id: OrderId, size: u64 },
    Update { id: OrderId, size: u64 },
    MoveAway { id: OrderId },
    Delete { id: OrderId },
    Trade { size: u64, aggressor: u8 },
    AggregateCap { size: u64 },
    AggregateDelete,
    RestOrder,
}

fn granular_queue_event() -> impl Strategy<Value = QueueEvent> {
    prop_oneof![
        3 => (1_u64..=6, 1_u64..=9).prop_map(|(id, size)| QueueEvent::Add { id, size }),
        3 => (1_u64..=6, 1_u64..=9).prop_map(|(id, size)| QueueEvent::Update { id, size }),
        1 => (1_u64..=6).prop_map(|id| QueueEvent::MoveAway { id }),
        2 => (1_u64..=6).prop_map(|id| QueueEvent::Delete { id }),
        2 => Just(QueueEvent::RestOrder),
    ]
}

fn any_queue_event() -> impl Strategy<Value = QueueEvent> {
    prop_oneof![
        5 => granular_queue_event(),
        3 => (1_u64..=9, 0_u8..3).prop_map(|(size, aggressor)| QueueEvent::Trade {
            size,
            aggressor,
        }),
        1 => (1_u64..=9).prop_map(|size| QueueEvent::AggregateCap { size }),
        1 => Just(QueueEvent::AggregateDelete),
    ]
}

// Drives generated events through an L3 queue_position engine; the
// shadow id maps sanitize the feed to what real MBO feeds guarantee
struct L3QueueSim {
    engine: OrderMatchingEngine,
    account_id: AccountId,
    live_main: HashMap<OrderId, u64>,
    live_away: HashSet<OrderId>,
    rest_snapshots: HashMap<ClientOrderId, HashSet<OrderId>>,
    rested: usize,
    sequence: u64,
}

impl L3QueueSim {
    const MAIN_PRICE: &'static str = "100.00";
    const AWAY_PRICE: &'static str = "101.00";

    fn new() -> Self {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let (engine, _cache) = get_l3_queue_engine(instrument);

        Self {
            engine,
            account_id: AccountId::from("SIM-001"),
            live_main: HashMap::new(),
            live_away: HashSet::new(),
            rest_snapshots: HashMap::new(),
            rested: 0,
            sequence: 0,
        }
    }

    fn quantity(size: u64) -> Quantity {
        Quantity::from(format!("{size}.000").as_str())
    }

    fn process_delta(
        &mut self,
        action: BookAction,
        price: &str,
        size: u64,
        order_id: OrderId,
        flags: u8,
    ) {
        self.sequence += 1;

        let delta = OrderBookDelta::new(
            self.engine.instrument.id(),
            action,
            BookOrder::new(
                OrderSide::Sell,
                Price::from(price),
                Self::quantity(size),
                order_id,
            ),
            flags,
            self.sequence,
            UnixNanos::from(self.sequence),
            UnixNanos::from(self.sequence),
        );
        self.engine.process_order_book_delta(&delta).unwrap();
    }

    fn apply(&mut self, event: QueueEvent) {
        match event {
            QueueEvent::Add { id, size } => {
                if self.live_main.contains_key(&id) || self.live_away.contains(&id) {
                    return;
                }

                self.process_delta(BookAction::Add, Self::MAIN_PRICE, size, id, 0);
                self.live_main.insert(id, size);
            }
            QueueEvent::Update { id, size } => {
                if !self.live_main.contains_key(&id) {
                    return;
                }

                self.process_delta(BookAction::Update, Self::MAIN_PRICE, size, id, 0);
                self.live_main.insert(id, size);
            }
            QueueEvent::MoveAway { id } => {
                let Some(size) = self.live_main.remove(&id) else {
                    return;
                };

                self.process_delta(BookAction::Update, Self::AWAY_PRICE, size, id, 0);
                self.live_away.insert(id);
            }
            QueueEvent::Delete { id } => {
                if let Some(size) = self.live_main.remove(&id) {
                    self.process_delta(BookAction::Delete, Self::MAIN_PRICE, size, id, 0);
                } else if self.live_away.remove(&id) {
                    self.process_delta(BookAction::Delete, Self::AWAY_PRICE, 1, id, 0);
                } else {
                    // Unknown id exercises the ignore path
                    self.process_delta(BookAction::Delete, Self::MAIN_PRICE, 1, id, 0);
                }

                // A later Add reusing this id is a new order, not the
                // snapshot-time one (real feeds never reuse ids)
                for snapshot_ids in self.rest_snapshots.values_mut() {
                    snapshot_ids.remove(&id);
                }
            }
            QueueEvent::Trade { size, aggressor } => {
                self.sequence += 1;

                let aggressor_side = match aggressor {
                    0 => AggressorSide::Buy,
                    1 => AggressorSide::Sell,
                    _ => AggressorSide::NoAggressor,
                };

                let trade = TradeTick::new(
                    self.engine.instrument.id(),
                    Price::from(Self::MAIN_PRICE),
                    Self::quantity(size),
                    aggressor_side,
                    TradeId::new(format!("T-{}", self.sequence).as_str()),
                    UnixNanos::from(self.sequence),
                    UnixNanos::from(self.sequence),
                );
                self.engine.process_trade_tick(&trade);
            }
            QueueEvent::AggregateCap { size } => {
                self.process_delta(
                    BookAction::Update,
                    Self::MAIN_PRICE,
                    size,
                    0,
                    RecordFlag::F_MBP as u8,
                );
            }
            QueueEvent::AggregateDelete => {
                self.process_delta(
                    BookAction::Delete,
                    Self::MAIN_PRICE,
                    1,
                    0,
                    RecordFlag::F_MBP as u8,
                );
            }
            QueueEvent::RestOrder => {
                if self.rested >= 3 {
                    return;
                }

                self.rested += 1;
                let mut order = OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(self.engine.instrument.id())
                    .side(OrderSide::Sell)
                    .price(Price::from(Self::MAIN_PRICE))
                    .quantity(Self::quantity(5))
                    .client_order_id(ClientOrderId::from(
                        format!("O-PROP-{}", self.rested).as_str(),
                    ))
                    .submit(true)
                    .build();
                process_cached_order(&mut self.engine, &mut order, self.account_id);

                assert!(
                    self.engine
                        .queue_ahead_orders
                        .contains_key(&order.client_order_id()),
                    "L3 snapshot must track the resting order",
                );

                self.rest_snapshots.insert(
                    order.client_order_id(),
                    self.live_main.keys().copied().collect(),
                );
            }
        }
    }

    // Without trades or aggregate rows, tracked orders must mirror the book
    // exactly, and equal the rest-time snapshot ids still at the level
    fn assert_tracked_orders_match_book(&self) {
        let level: HashMap<OrderId, QuantityRaw> = self
            .engine
            .book
            .get_orders_at_level(Price::from(Self::MAIN_PRICE), OrderSide::Buy)
            .iter()
            .map(|order| (order.order_id, order.size.raw()))
            .collect();

        for (client_order_id, orders_ahead) in &self.engine.queue_ahead_orders {
            for (order_id, size_raw) in orders_ahead {
                let book_size = level.get(order_id).copied().unwrap_or_else(|| {
                    panic!("tracked order {order_id} for {client_order_id} not in book level")
                });

                assert_eq!(
                    book_size, *size_raw,
                    "tracked size diverged from book for order {order_id}",
                );
            }

            let tracked: HashSet<OrderId> = orders_ahead.keys().copied().collect();
            let expected: HashSet<OrderId> = self.rest_snapshots[client_order_id]
                .iter()
                .filter(|id| self.live_main.contains_key(id))
                .copied()
                .collect();
            assert_eq!(
                tracked, expected,
                "tracked set incomplete or stale for {client_order_id}",
            );
        }
    }
}

#[rstest]
fn prop_test_l3_queue_tracking_stays_synced_with_counter() {
    proptest!(|(events in prop::collection::vec(any_queue_event(), 1..=80))| {
        let mut sim = L3QueueSim::new();
        for event in events {
            sim.apply(event);
            assert_l3_queue_synced(&sim.engine);
        }
    });
}

#[rstest]
fn prop_test_l3_queue_tracking_mirrors_book_without_trades() {
    proptest!(|(events in prop::collection::vec(granular_queue_event(), 1..=80))| {
        let mut sim = L3QueueSim::new();
        for event in events {
            sim.apply(event);
            assert_l3_queue_synced(&sim.engine);
            sim.assert_tracked_orders_match_book();
        }
    });
}

// Replays real GLBX MBO flow (records 9150..10650 of
// test_data/databento/esh4-glbx-mdp3-20231225.mbo.dbn.zst as JSON),
// joining the touch periodically; the mid-stream start also exercises
// unseen-id ignore paths
#[rstest]
fn test_l3_queue_position_replay_databento_mbo_stays_synced() {
    let json = include_str!("../../../../test_data/databento/esh4-glbx-mdp3-20231225.mbo.json");
    let records: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
    assert!(records.len() > 1000);

    let instrument = InstrumentAny::FuturesContract(futures_contract_es(None, None));
    let instrument_id = instrument.id();
    let (mut engine, cache) = get_l3_queue_engine(instrument);
    let account_id = AccountId::from("SIM-001");

    let mut rested = 0_usize;
    let mut trades = 0_usize;

    for (index, record) in records.iter().enumerate() {
        match record.get("type").and_then(serde_json::Value::as_str) {
            Some("OrderBookDelta") => {
                let mut delta: OrderBookDelta = serde_json::from_value(record.clone()).unwrap();
                delta.instrument_id = instrument_id;
                engine.process_order_book_delta(&delta).unwrap();
            }
            Some("TradeTick") => {
                let mut trade: TradeTick = serde_json::from_value(record.clone()).unwrap();
                trade.instrument_id = instrument_id;
                engine.process_trade_tick(&trade);
                trades += 1;
            }
            other => panic!("unexpected record type {other:?}"),
        }

        if index % 150 == 100 {
            let (side, price) = if rested.is_multiple_of(2) {
                (OrderSide::Sell, engine.book.best_ask_price())
            } else {
                (OrderSide::Buy, engine.book.best_bid_price())
            };

            if let Some(price) = price {
                rested += 1;
                let mut order = OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(instrument_id)
                    .side(side)
                    .price(price)
                    .quantity(Quantity::from("1"))
                    .client_order_id(ClientOrderId::from(format!("O-MBO-{rested}").as_str()))
                    .submit(true)
                    .build();
                engine.process_order(&mut order, account_id);

                // A crossed mid-stream book can fill a joined order on
                // arrival; only open orders are tracked
                let is_open = cache
                    .borrow()
                    .order(&order.client_order_id())
                    .is_some_and(|order| order.is_open());

                if is_open {
                    assert!(
                        engine
                            .queue_ahead_orders
                            .contains_key(&order.client_order_id()),
                        "L3 snapshot must track the resting order",
                    );
                }
            }
        }

        assert_l3_queue_synced(&engine);
    }

    assert!(rested >= 5, "replay must exercise resting orders");
    assert!(trades >= 50, "replay must exercise trade interleavings");
}

#[rstest]
fn test_l1_queue_price_move_preserves_pending_and_resolved_order() {
    let (mut engine, _) = queue_amend_engine(BookType::L1_MBP, OrderPriorityResetPolicy::default());
    let instrument_id = engine.instrument.id();
    let prices = ["100.00", "98.00", "97.00", "99.00", "96.00"].map(Price::from);
    let ids = prices.map(|price| ClientOrderId::from(format!("QUEUE-{price}")));
    let ask = Price::from("101.00");
    let ask_id = ClientOrderId::from("QUEUE-ASK");
    let bids = ids
        .into_iter()
        .zip(prices)
        .map(|(id, price)| (id, price, OrderSide::Buy));

    for (id, price, side) in bids.chain([(ask_id, ask, OrderSide::Sell)]) {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(id)
            .side(side)
            .price(price)
            .quantity(Quantity::from("1.000"))
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    }

    let bid_size = Quantity::from("7.000");
    let ask_size = Quantity::from("9.000");
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        prices[1],
        ask,
        bid_size,
        ask_size,
        2.into(),
        2.into(),
    ));

    assert_eq!(
        engine.queue_pending.into_iter().collect::<Vec<_>>(),
        [2, 4].map(|i| (ids[i], prices[i].raw()))
    );
    assert_eq!(
        engine.queue_ahead_total.into_iter().collect::<Vec<_>>(),
        [
            (ids[0], (prices[0].raw(), 0)),
            (ask_id, (ask.raw(), ask_size.raw())),
            (ids[1], (prices[1].raw(), bid_size.raw())),
            (ids[3], (prices[3].raw(), 0)),
        ]
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, AggressorSide::Sell)]
#[case::sell(OrderSide::Sell, AggressorSide::Buy)]
fn test_l1_partial_queue_trades_preserve_remaining_ahead(
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument.clone(), BookType::L1_MBP);
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        1.into(),
        1.into(),
    ));

    let price = Price::from(if side == OrderSide::Buy {
        "100.00"
    } else {
        "101.00"
    });

    let id = ClientOrderId::from("QUEUE-PARTIAL");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(id)
        .side(side)
        .price(price)
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );

    for (ts, size, ahead) in [(2, "4.000", "6.000"), (3, "3.000", "3.000")] {
        engine.process_trade_tick(&TradeTick::new(
            instrument.id(),
            price,
            Quantity::from(size),
            aggressor,
            TradeId::from(format!("T-{ts}")),
            ts.into(),
            ts.into(),
        ));
        assert_eq!(
            engine.queue_ahead_total[&id],
            (price.raw(), Quantity::from(ahead).raw())
        );
        let cache = cache.borrow();
        let resting = cache.order(&id).unwrap();
        assert_eq!(resting.status(), OrderStatus::Accepted);
        assert_eq!(resting.filled_qty(), Quantity::from("0.000"));
        assert_eq!(resting.leaves_qty(), Quantity::from("2.000"));
    }

    engine.process_trade_tick(&TradeTick::new(
        instrument.id(),
        price,
        Quantity::from("5.000"),
        aggressor,
        TradeId::from("T-4"),
        4.into(),
        4.into(),
    ));
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(
        cache.borrow().order(&id).unwrap().filled_qty(),
        Quantity::from("2.000")
    );
}

#[rstest]
#[case::at_bid(OrderSide::Buy, "100.00", "5.000", "8.000", "1.000")]
#[case::at_ask(OrderSide::Sell, "101.00", "5.000", "8.000", "1.000")]
#[case::inside_buy(OrderSide::Buy, "100.50", "0.000", "3.000", "1.000")]
#[case::inside_sell(OrderSide::Sell, "100.50", "0.000", "3.000", "1.000")]
#[case::exhausted_bid(OrderSide::Buy, "100.00", "5.000", "7.000", "0.000")]
#[case::exhausted_ask(OrderSide::Sell, "101.00", "5.000", "7.000", "0.000")]
fn test_l1_queue_orders_share_exact_trade_budget(
    #[case] side: OrderSide,
    #[case] limit: &str,
    #[case] ahead: &str,
    #[case] trade_size: &str,
    #[case] second_filled: &str,
    #[values(false, true)] liquidity_consumption: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument.clone(), BookType::L1_MBP);
    engine.config.liquidity_consumption = liquidity_consumption;
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("5.000"),
        Quantity::from("5.000"),
        1.into(),
        1.into(),
    ));
    let price = Price::from(limit);
    let ids = [
        ClientOrderId::from("QUEUE-FIRST"),
        ClientOrderId::from("QUEUE-SECOND"),
    ];

    for id in ids {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(id)
            .side(side)
            .price(price)
            .quantity(Quantity::from("2.000"))
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
        assert_eq!(
            cache.borrow().order(&id).unwrap().status(),
            OrderStatus::Accepted
        );
        assert_eq!(
            engine.queue_ahead_total[&id],
            (price.raw(), Quantity::from(ahead).raw())
        );
    }

    let aggressor = if side == OrderSide::Buy {
        AggressorSide::Sell
    } else {
        AggressorSide::Buy
    };

    engine.process_trade_tick(&TradeTick::new(
        instrument.id(),
        price,
        Quantity::from(trade_size),
        aggressor,
        TradeId::from("QUEUE-TRADE"),
        2.into(),
        2.into(),
    ));
    let cache = cache.borrow();
    let first = cache.order(&ids[0]).unwrap();
    let second = cache.order(&ids[1]).unwrap();
    assert_eq!(first.status(), OrderStatus::Filled);
    assert_eq!(first.filled_qty(), Quantity::from("2.000"));
    assert_eq!(first.leaves_qty(), Quantity::from("0.000"));
    let second_filled = Quantity::from(second_filled);
    assert_eq!(
        second.status(),
        if second_filled.is_zero() {
            OrderStatus::Accepted
        } else {
            OrderStatus::PartiallyFilled
        }
    );
    assert_eq!(second.filled_qty(), second_filled);
    assert_eq!(second.leaves_qty(), Quantity::from("2.000") - second_filled);
}

#[rstest]
#[case::buy(OrderSide::Buy, "99.00", "100.00", "99.00", "101.00")]
#[case::sell(OrderSide::Sell, "102.00", "101.00", "100.00", "102.00")]
fn test_l1_quote_return_to_order_price_preserves_queue(
    #[case] side: OrderSide,
    #[case] initial: &str,
    #[case] improved: &str,
    #[case] bid: &str,
    #[case] ask: &str,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument.clone(), BookType::L1_MBP);

    let quote = |price: &str, size: &str, ts| {
        QuoteTick::new(
            instrument.id(),
            Price::from(if side == OrderSide::Buy { price } else { bid }),
            Price::from(if side == OrderSide::Sell { price } else { ask }),
            Quantity::from(size),
            Quantity::from(size),
            ts,
            ts,
        )
    };

    engine.process_quote_tick(&quote(initial, "5.000", 1.into()));
    let id = ClientOrderId::from("QUEUE-RETURN");
    let price = Price::from(initial);
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(id)
        .side(side)
        .price(price)
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    engine.process_quote_tick(&quote(improved, "7.000", 2.into()));
    engine.process_quote_tick(&quote(initial, "6.000", 3.into()));
    assert_eq!(
        engine.queue_ahead_total[&id],
        (price.raw(), Quantity::from("5.000").raw())
    );
    engine.process_trade_tick(&TradeTick::new(
        instrument.id(),
        price,
        Quantity::from("3.000"),
        if side == OrderSide::Buy {
            AggressorSide::Sell
        } else {
            AggressorSide::Buy
        },
        TradeId::from("RETURN-TRADE"),
        4.into(),
        4.into(),
    ));

    assert_eq!(
        engine.queue_ahead_total[&id],
        (price.raw(), Quantity::from("2.000").raw())
    );
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(
        cache.borrow().order(&id).unwrap().filled_qty(),
        Quantity::from("0.000")
    );
}

#[rstest]
fn test_l1_pending_sell_resolves_from_first_quote_after_trade() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument.clone(), BookType::L1_MBP);
    engine.process_trade_tick(&TradeTick::new(
        instrument.id(),
        Price::from("100.00"),
        Quantity::from("10.000"),
        AggressorSide::NoAggressor,
        TradeId::from("INITIAL"),
        1.into(),
        1.into(),
    ));
    let id = ClientOrderId::from("PENDING-SELL");
    let price = Price::from("101.00");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(id)
        .side(OrderSide::Sell)
        .price(price)
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    assert_eq!(engine.queue_pending.get(&id), Some(&price.raw()));
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("100.00"),
        price,
        Quantity::from("7.000"),
        Quantity::from("10.000"),
        2.into(),
        2.into(),
    ));
    assert!(!engine.queue_pending.contains_key(&id));
    assert_eq!(
        engine.queue_ahead_total[&id],
        (price.raw(), Quantity::from("10.000").raw())
    );
    engine.process_trade_tick(&TradeTick::new(
        instrument.id(),
        price,
        Quantity::from("12.000"),
        AggressorSide::Buy,
        TradeId::from("RESOLVED"),
        3.into(),
        3.into(),
    ));
    let cache = cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.status(), OrderStatus::Filled);
    assert_eq!(cached.filled_qty(), Quantity::from("2.000"));
    assert_eq!(cached.avg_px(), Some(dec!(101)));
}

#[rstest]
#[case::buy(
    OrderSide::Buy,
    "99.00",
    "98.00",
    AggressorSide::Buy,
    AggressorSide::Sell
)]
#[case::sell(
    OrderSide::Sell,
    "102.00",
    "103.00",
    AggressorSide::Sell,
    AggressorSide::Buy
)]
fn test_l1_pending_queue_resolves_on_opposite_aggressor_trade_through(
    #[case] side: OrderSide,
    #[case] limit: &str,
    #[case] crossed: &str,
    #[case] opposite: AggressorSide,
    #[case] matching: AggressorSide,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument.clone(), BookType::L1_MBP);
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        1.into(),
        1.into(),
    ));
    let id = ClientOrderId::from("PENDING-THROUGH");
    let price = Price::from(limit);
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(id)
        .side(side)
        .price(price)
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    assert_eq!(engine.queue_pending.get(&id), Some(&price.raw()));
    engine.process_trade_tick(&TradeTick::new(
        instrument.id(),
        Price::from(crossed),
        Quantity::from("2.000"),
        opposite,
        TradeId::from("THROUGH"),
        2.into(),
        2.into(),
    ));
    assert!(!engine.queue_pending.contains_key(&id));
    assert_eq!(engine.queue_ahead_total[&id], (price.raw(), 0));
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    engine.process_trade_tick(&TradeTick::new(
        instrument.id(),
        price,
        Quantity::from("2.000"),
        matching,
        TradeId::from("AT-LIMIT"),
        3.into(),
        3.into(),
    ));
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(
        cache.borrow().order(&id).unwrap().filled_qty(),
        Quantity::from("2.000")
    );
}

#[rstest]
fn test_market_to_limit_stops_after_first_book_level(#[values(false, true)] deferred: bool) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, true, false);
    engine.book.clear(1, 1.into());
    for (price, id) in [("100.00", 1), ("101.00", 2), ("102.00", 3)] {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from(price),
                    Quantity::from("1.000"),
                    id,
                ),
                RecordFlag::F_LAST as u8,
                id,
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    if deferred {
        let saved = events.clone();
        engine.set_event_handler(Rc::new(move |event| saved.borrow_mut().push(event)));
    }

    let id = ClientOrderId::from("MTL-FIRST-LEVEL");
    let mut order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("3.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

    if deferred {
        for event in events.borrow().iter() {
            engine.cache.borrow_mut().update_order(event).unwrap();
        }
    }

    let saved = events.borrow();
    assert_eq!(saved.len(), 3);

    let OrderEventAny::Updated(update) = &saved[0] else {
        panic!("Expected Updated")
    };

    let OrderEventAny::Filled(fill) = &saved[1] else {
        panic!("Expected Filled")
    };

    let OrderEventAny::Accepted(accepted) = &saved[2] else {
        panic!("Expected Accepted")
    };

    assert_eq!(update.client_order_id, id);
    assert_eq!(update.price, Some(Price::from("100.00")));
    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.last_px, Price::from("100.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(accepted.client_order_id, id);
    let cache = engine.cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.price(), Some(Price::from("100.00")));
    assert_eq!(cached.filled_qty(), Quantity::from("1.000"));
    assert_eq!(cached.leaves_qty(), Quantity::from("2.000"));
    assert_eq!(engine.core.get_orders().len(), 1);
    assert_eq!(
        engine.core.get_order(id).unwrap().limit_price,
        Some(Price::from("100.00"))
    );
    drop(cached);
    drop(cache);
    drop(saved);
    events.borrow_mut().clear();
    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Update,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("100.00"),
                Quantity::from("3.000"),
                1,
            ),
            RecordFlag::F_LAST as u8,
            4,
            2.into(),
            2.into(),
        ))
        .unwrap();

    if deferred {
        for event in events.borrow().iter() {
            engine.cache.borrow_mut().update_order(event).unwrap();
        }
    }

    assert_eq!(
        events
            .borrow()
            .iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        vec![OrderEventType::Filled]
    );
    let cache = engine.cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.status(), OrderStatus::Filled);
    assert_eq!(cached.filled_qty(), Quantity::from("3.000"));
    assert!(!engine.core.order_exists(id));
}

#[rstest]
#[case::expiration(true, TimeInForce::Gtc, "EXPIRATION_BINANCE_CLOSE")]
#[case::liquidation(false, TimeInForce::Ioc, "LIQUIDATION_BINANCE_CLOSE")]
fn test_position_close_order(
    #[case] expired: bool,
    #[case] time_in_force: TimeInForce,
    #[case] tag: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    let (_, fill) = pending_position_fill(
        &engine.instrument,
        PositionId::from("CLOSE-POS"),
        "CLOSE-OPEN",
        OrderSide::Buy,
        "2.000",
    );
    let position = Position::new(&engine.instrument, fill);
    engine
        .cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    if expired {
        let close = InstrumentClose::new(
            engine.instrument.id(),
            Price::from("1500.00"),
            InstrumentCloseType::ContractExpired,
            2.into(),
            2.into(),
        );

        engine.process_instrument_close(close);
    } else {
        engine.liquidate_open_positions(2.into(), false, engine.instrument.settlement_currency());
    }

    let events = events.borrow();

    let Some(OrderEventAny::Filled(fill)) = events.last() else {
        panic!("Expected a position close fill, received {events:?}");
    };

    let cache = engine.cache.borrow();
    let order = cache.order(&fill.client_order_id).unwrap();
    assert_eq!(order.time_in_force(), time_in_force);
    assert!(order.is_reduce_only());
    assert_eq!(order.tags().unwrap(), [tag]);
}

#[rstest]
#[case::long_bid(OrderSide::Buy, Some(OrderSide::Buy), true)]
#[case::long_ask(OrderSide::Buy, Some(OrderSide::Sell), false)]
#[case::short_ask(OrderSide::Sell, Some(OrderSide::Sell), true)]
#[case::short_bid(OrderSide::Sell, Some(OrderSide::Buy), false)]
#[case::long_empty(OrderSide::Buy, None, false)]
#[case::short_empty(OrderSide::Sell, None, false)]
fn test_liquidation_requires_price_on_closing_side(
    #[case] opening: OrderSide,
    #[case] quoted: Option<OrderSide>,
    #[case] fills: bool,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.book.clear(1, 1.into());
    engine.core.bid = None;
    engine.core.ask = None;
    if let Some(side) = quoted {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(side, Price::from("123.45"), Quantity::from("5.000"), 1),
                RecordFlag::F_LAST as u8,
                1,
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    let (_, fill) = pending_position_fill(
        &engine.instrument,
        PositionId::from("LIQ-POS"),
        "LIQ-OPEN",
        opening,
        "2.000",
    );
    let account_id = fill.account_id;
    let position = Position::new(&engine.instrument, fill);
    engine
        .cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let orders_before = engine
        .cache
        .borrow()
        .orders_total_count(None, None, None, None, None);
    engine.liquidate_open_positions(2.into(), false, engine.instrument.settlement_currency());
    let saved = events.borrow();

    if !fills {
        assert!(saved.is_empty());
        assert_eq!(
            engine
                .cache
                .borrow()
                .orders_total_count(None, None, None, None, None),
            orders_before
        );
        assert_eq!(
            engine
                .cache
                .borrow()
                .position(&position.id)
                .unwrap()
                .quantity,
            Quantity::from("2.000")
        );
        return;
    }

    assert_eq!(saved.len(), 3);
    assert!(matches!(&saved[0], OrderEventAny::Submitted(_)));
    assert!(matches!(&saved[1], OrderEventAny::Accepted(_)));

    let OrderEventAny::Filled(fill) = &saved[2] else {
        panic!("Expected liquidation fill")
    };

    assert_eq!(fill.instrument_id, engine.instrument.id());
    assert_eq!(fill.account_id, account_id);
    assert_eq!(
        engine.cache.borrow().position_id(&fill.client_order_id),
        Some(&position.id)
    );
    assert_eq!(fill.position_id, None);
    assert_eq!(
        fill.order_side,
        if opening == OrderSide::Buy {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        }
    );
    assert_eq!(fill.order_type, OrderType::Market);
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.last_px, Price::from("123.45"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(
        fill.commission,
        Some(Money::zero(engine.instrument.quote_currency()))
    );
}

#[rstest]
fn test_l1_opposite_orders_share_cached_trade_liquidity() {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, true, false);
    engine.config.trade_execution = true;
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Quantity::from("10.000"),
        AggressorSide::NoAggressor,
        TradeId::from("SHARED"),
        2.into(),
        2.into(),
    ));
    let ids = [
        ClientOrderId::from("SHARED-BUY"),
        ClientOrderId::from("SHARED-SELL"),
    ];

    for (id, side) in [(ids[0], OrderSide::Buy), (ids[1], OrderSide::Sell)] {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(engine.instrument.id())
            .client_order_id(id)
            .side(side)
            .price(Price::from("100.00"))
            .quantity(Quantity::from("6.000"))
            .submit(true)
            .build();
        process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    }

    let saved = events.borrow();

    let fills: Vec<_> = saved
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![
            (ids[0], Price::from("100.00"), Quantity::from("6.000")),
            (ids[1], Price::from("100.00"), Quantity::from("4.000")),
        ]
    );
    assert_eq!(engine.trade_consumption, Quantity::from("10.000").raw());
    let cache = engine.cache.borrow();
    assert_eq!(cache.order(&ids[0]).unwrap().status(), OrderStatus::Filled);
    assert_eq!(
        cache.order(&ids[1]).unwrap().status(),
        OrderStatus::PartiallyFilled
    );
    assert_eq!(
        cache.order(&ids[1]).unwrap().leaves_qty(),
        Quantity::from("2.000")
    );
}

#[rstest]
#[case::zero("0.000", 0)]
#[case::one("0.001", 1)]
#[case::two("0.002", 2)]
#[case::three("0.003", 3)]
#[case::four("0.004", 4)]
fn test_flat_bar_processes_allocated_volume(
    #[values("LAST", "MID")] price_type: &str,
    #[case] volume: &str,
    #[case] increments: usize,
    #[values(false, true)] liquidity_consumption: bool,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, liquidity_consumption, false);
    engine.book.reset();
    engine.core.reset();
    engine.config.bar_execution = true;
    let id = ClientOrderId::from("FLAT-BAR");
    let price = Price::from("100.00");
    let order_qty = Quantity::from("0.005");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .price(price)
        .quantity(order_qty)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    events.borrow_mut().clear();
    let bar_type =
        BarType::from(format!("ETHUSDT-PERP.BINANCE-1-MINUTE-{price_type}-EXTERNAL").as_str());
    let volume = Quantity::from(volume);
    engine.process_bar(&Bar::new(
        bar_type,
        price,
        price,
        price,
        price,
        volume,
        2.into(),
        2.into(),
    ));

    let events = events.borrow();

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.client_order_id,
                fill.last_px,
                fill.last_qty,
                fill.trade_id.as_str().rsplit_once('-').unwrap().1,
            )),
            _ => None,
        })
        .collect();

    let market_price = (increments > 0).then_some(price);
    let market_size = (increments > 0).then_some(Quantity::from("0.001"));
    let cache = engine.cache.borrow();
    let cached = cache.order(&id).unwrap();

    let fill_count = if liquidity_consumption {
        increments.min(1)
    } else {
        increments
    };

    let filled_qty = if fill_count == 0 {
        Quantity::zero(3)
    } else if liquidity_consumption {
        Quantity::from("0.001")
    } else {
        volume
    };

    let leg_qty = Quantity::from("0.001");
    let expected_fills: Vec<_> = ["002", "004", "006", "008"][..fill_count]
        .iter()
        .map(|&counter| (id, price, leg_qty, counter))
        .collect();

    assert_eq!(engine.instrument.size_increment(), Quantity::from("0.001"));
    assert_eq!(engine.core.last, Some(price));
    assert_eq!(engine.core.bid, market_price);
    assert_eq!(engine.core.ask, market_price);
    assert_eq!(engine.book.best_bid_price(), market_price);
    assert_eq!(engine.book.best_ask_price(), market_price);
    assert_eq!(engine.book.best_bid_size(), market_size);
    assert_eq!(engine.book.best_ask_size(), market_size);
    assert_eq!(fills, expected_fills);
    assert_eq!(cached.filled_qty(), filled_qty);
    assert_eq!(cached.leaves_qty(), order_qty - filled_qty);
    assert_eq!(
        cached.status(),
        if increments == 0 {
            OrderStatus::Accepted
        } else {
            OrderStatus::PartiallyFilled
        }
    );
    assert!(engine.fill_at_market);
}

#[rstest]
fn test_later_flat_bar_processes_repeated_price_legs(#[values("LAST", "MID")] price_type: &str) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.bar_execution = true;
    let price = Price::from("100.00");
    let bar_type =
        BarType::from(format!("ETHUSDT-PERP.BINANCE-1-MINUTE-{price_type}-EXTERNAL").as_str());

    let mut bar = Bar::new(
        bar_type,
        price,
        price,
        price,
        price,
        Quantity::from("0.004"),
        2.into(),
        2.into(),
    );
    engine.process_bar(&bar);
    let id = ClientOrderId::from("LATER-FLAT-BAR");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .price(price)
        .quantity(Quantity::from("0.006"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().filled_qty(),
        Quantity::from("0.001")
    );
    events.borrow_mut().clear();
    bar.ts_event = 3.into();
    bar.ts_init = 3.into();
    engine.process_bar(&bar);

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    let cache = engine.cache.borrow();
    let cached = cache.order(&id).unwrap();

    assert_eq!(fills, vec![(id, price, Quantity::from("0.001")); 4]);
    assert_eq!(cached.status(), OrderStatus::PartiallyFilled);
    assert_eq!(cached.filled_qty(), Quantity::from("0.005"));
    assert_eq!(cached.leaves_qty(), Quantity::from("0.001"));
    assert_eq!(engine.book.best_bid_price(), Some(price));
    assert_eq!(engine.book.best_ask_price(), Some(price));
    assert_eq!(engine.book.best_bid_size(), Some(Quantity::from("0.001")));
    assert_eq!(engine.book.best_ask_size(), Some(Quantity::from("0.001")));
    assert!(engine.fill_at_market);
}

#[rstest]
#[case::one("0.001")]
#[case::two("0.002")]
fn test_flat_bar_stop_fills_at_open(
    #[values("LAST", "MID")] price_type: &str,
    #[values(false, true)] first_bar: bool,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[case] volume: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.book.reset();
    engine.core.reset();
    engine.config.bar_execution = true;
    let bar_type =
        BarType::from(format!("ETHUSDT-PERP.BINANCE-1-MINUTE-{price_type}-EXTERNAL").as_str());

    if !first_bar {
        let price = Price::from("100.00");
        engine.process_bar(&Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from("0.004"),
            2.into(),
            2.into(),
        ));
    }

    let (trigger_price, open_price) = match side {
        OrderSide::Buy => (Price::from("105.00"), Price::from("110.00")),
        OrderSide::Sell => (Price::from("95.00"), Price::from("90.00")),
    };

    let id = ClientOrderId::from("FLAT-STOP");
    let order_qty = Quantity::from("0.001");
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(side)
        .trigger_price(trigger_price)
        .quantity(order_qty)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    events.borrow_mut().clear();
    engine.process_bar(&Bar::new(
        bar_type,
        open_price,
        open_price,
        open_price,
        open_price,
        Quantity::from(volume),
        3.into(),
        3.into(),
    ));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.client_order_id,
                fill.order_side,
                fill.last_px,
                fill.last_qty,
                fill.liquidity_side,
            )),
            _ => None,
        })
        .collect();

    let cache = engine.cache.borrow();
    let cached = cache.order(&id).unwrap();

    assert_eq!(
        fills,
        vec![(id, side, open_price, order_qty, LiquiditySide::Taker)]
    );
    assert_eq!(cached.status(), OrderStatus::Filled);
    assert_eq!(cached.filled_qty(), order_qty);
    assert_eq!(cached.leaves_qty(), Quantity::zero(3));
    assert!(engine.fill_at_market);
}

#[rstest]
#[case::zero("0.000", None)]
#[case::one("0.001", Some("006"))]
#[case::two("0.002", Some("011"))]
#[case::three("0.003", Some("016"))]
#[case::four("0.004", Some("021"))]
#[case::many("10.000", Some("021"))]
fn test_bar_trades_without_orders_match_per_tick_processing(
    #[case] volume: &str,
    #[case] fill_counter: Option<&str>,
    #[values(false, true)] adaptive_ordering: bool,
    #[values(false, true)] liquidity_consumption: bool,
) {
    // A resting order away from the market keeps the second engine on the per-tick path
    let mut engines = [false, true].map(|with_order| {
        let (mut engine, events) =
            custom_book_engine(BookType::L1_MBP, liquidity_consumption, false);
        engine.config.bar_execution = true;
        engine.config.bar_adaptive_high_low_ordering = adaptive_ordering;

        if with_order {
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(engine.instrument.id())
                .client_order_id(ClientOrderId::from("AWAY"))
                .side(OrderSide::Buy)
                .price(Price::from("1.00"))
                .quantity(Quantity::from("1.000"))
                .submit(true)
                .build();
            process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
        }

        (engine, events)
    });
    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");
    // The last bar is stale, so the book skips its trade ticks
    let bars = [
        (2, ["100.00", "102.00", "99.00", "101.00"]),
        (3, ["103.00", "103.00", "100.00", "100.00"]),
        (4, ["100.00", "100.00", "100.00", "100.00"]),
        (5, ["98.00", "101.00", "97.50", "99.00"]),
        (4, ["99.50", "100.50", "98.50", "100.00"]),
    ];

    for (ts, [open, high, low, close]) in bars {
        let ts = UnixNanos::from(ts);
        let bar = Bar::new(
            bar_type,
            Price::from(open),
            Price::from(high),
            Price::from(low),
            Price::from(close),
            Quantity::from(volume),
            ts,
            ts,
        );
        let [(idle_updates, idle), (busy_updates, busy)] = engines.each_mut().map(|(engine, _)| {
            let sequence = engine.book.sequence;
            engine.process_bar(&bar);
            let state = (
                engine.core.last,
                engine.core.bid,
                engine.core.ask,
                engine.book.best_bid_price(),
                engine.book.best_bid_size(),
                engine.book.best_ask_price(),
                engine.book.best_ask_size(),
                engine.book.ts_last,
                engine.fill_at_market,
                engine.l1_trade_size,
                engine.trade_consumption,
            );
            (engine.book.sequence - sequence, state)
        });

        assert_eq!(idle, busy);
        assert_eq!(idle_updates, busy_updates.min(1));
    }

    let [idle_fill, busy_fill] = engines.each_mut().map(|(engine, events)| {
        events.borrow_mut().clear();
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(engine.instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.001"))
            .submit(true)
            .build();
        process_cached_order(engine, &mut order, AccountId::from("SIM-001"));

        events
            .borrow()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some((fill.last_px, fill.last_qty, fill.trade_id)),
                _ => None,
            })
            .collect::<Vec<_>>()
    });

    assert_eq!(idle_fill.len(), usize::from(fill_counter.is_some()));
    assert_eq!(
        idle_fill
            .first()
            .map(|(_, _, trade_id)| trade_id.as_str().rsplit_once('-').unwrap().1),
        fill_counter,
    );
    assert_eq!(idle_fill, busy_fill);
}

#[rstest]
#[case::tick("TICK")]
#[case::tick_imbalance("TICK_IMBALANCE")]
#[case::tick_runs("TICK_RUNS")]
#[case::volume("VOLUME")]
#[case::volume_imbalance("VOLUME_IMBALANCE")]
#[case::volume_runs("VOLUME_RUNS")]
#[case::value("VALUE")]
#[case::value_imbalance("VALUE_IMBALANCE")]
#[case::value_runs("VALUE_RUNS")]
#[case::renko("RENKO")]
fn test_non_time_bars_preserve_execution_state(
    #[case] aggregation: &str,
    #[values("LAST", "MID", "BID", "ASK")] price_type: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.bar_execution = true;
    engine.book.reset();
    engine.core.reset();
    let bar_type = BarType::from(format!(
        "ETHUSDT-PERP.BINANCE-200-{aggregation}-{price_type}-EXTERNAL"
    ));

    let mut bar = Bar::new(
        bar_type,
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1490.00"),
        Price::from("1494.00"),
        Quantity::from("100.000"),
        2.into(),
        2.into(),
    );

    engine.process_bar(&bar);

    assert!(engine.execution_bar_types.is_empty());
    assert!(engine.execution_bar_deltas.is_empty());
    assert_eq!(
        (engine.core.last, engine.core.bid, engine.core.ask),
        (None, None, None)
    );
    assert_eq!((engine.last_bar_bid, engine.last_bar_ask), (None, None));
    assert_eq!(
        (engine.book.best_bid_price(), engine.book.best_ask_price()),
        (None, None)
    );
    assert!(events.borrow().is_empty());

    let time_bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");

    let mut time_bar = Bar::new(
        time_bar_type,
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1499.00"),
        Price::from("1502.00"),
        Quantity::from("100.000"),
        3.into(),
        3.into(),
    );
    engine.process_bar(&time_bar);
    let sequence = engine.book.sequence;
    let id = ClientOrderId::from("NON-TIME-BAR");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    events.borrow_mut().clear();
    bar.ts_event = 4.into();
    bar.ts_init = 4.into();

    engine.process_bar(&bar);

    assert_eq!(engine.execution_bar_types.len(), 1);
    assert_eq!(
        engine.execution_bar_types[&engine.instrument.id()],
        time_bar_type
    );
    assert_eq!(engine.execution_bar_deltas.len(), 1);
    assert_eq!(
        engine.execution_bar_deltas[&time_bar_type],
        time_bar_type.spec().timedelta()
    );
    assert_eq!(engine.core.last, Some(Price::from("1502.00")));
    assert_eq!(engine.book.best_bid_price(), Some(Price::from("1502.00")));
    assert_eq!(engine.book.best_ask_price(), Some(Price::from("1502.00")));
    assert_eq!(engine.book.sequence, sequence);
    assert_eq!((engine.last_bar_bid, engine.last_bar_ask), (None, None));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert!(events.borrow().is_empty());

    time_bar.low = Price::from("1490.00");
    time_bar.ts_event = 5.into();
    time_bar.ts_init = 5.into();
    engine.process_bar(&time_bar);

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![(id, Price::from("1495.00"), Quantity::from("1.000"))]
    );
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(engine.core.last, Some(time_bar.close));
}

#[rstest]
#[case::finer("1-HOUR-LAST", "1-MINUTE-LAST", true)]
#[case::coarser("1-MINUTE-LAST", "1-HOUR-LAST", false)]
#[case::equal_duration("1-MINUTE-LAST", "1-MINUTE-MID", true)]
fn test_bar_execution_selects_shortest_timeframe(
    #[case] first_spec: &str,
    #[case] next_spec: &str,
    #[case] replaces: bool,
) {
    let (mut engine, _) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.bar_execution = true;
    let first_type = BarType::from(format!("ETHUSDT-PERP.BINANCE-{first_spec}-EXTERNAL"));
    let next_type = BarType::from(format!("ETHUSDT-PERP.BINANCE-{next_spec}-EXTERNAL"));

    let mut bar = Bar::new(
        first_type,
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1499.00"),
        Price::from("1502.00"),
        Quantity::from("100.000"),
        2.into(),
        2.into(),
    );
    engine.process_bar(&bar);
    bar.bar_type = next_type;
    bar.close = Price::from("1504.00");
    bar.ts_event = 3.into();
    bar.ts_init = 3.into();
    engine.process_bar(&bar);

    assert_eq!(
        engine.execution_bar_types[&engine.instrument.id()],
        if replaces { next_type } else { first_type }
    );
    assert_eq!(
        engine.core.last,
        Some(Price::from(if replaces { "1504.00" } else { "1502.00" }))
    );
}

#[rstest]
fn test_non_time_bar_preserves_pending_quote() {
    let (mut engine, _) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.bar_execution = true;
    engine.book.reset();
    engine.core.reset();

    let bid = Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1499.00"),
        Price::from("1502.00"),
        Quantity::from("100.000"),
        2.into(),
        2.into(),
    );

    let ask = Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        Price::from("1501.00"),
        Price::from("1506.00"),
        Price::from("1500.00"),
        Price::from("1503.00"),
        Quantity::from("200.000"),
        2.into(),
        2.into(),
    );

    let non_time_ask = Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-200-TICK-ASK-EXTERNAL"),
        Price::from("1000.00"),
        Price::from("1005.00"),
        Price::from("999.00"),
        Price::from("1002.00"),
        Quantity::from("60.000"),
        2.into(),
        2.into(),
    );
    engine.process_bar(&bid);
    engine.process_bar(&non_time_ask);

    assert_eq!(engine.last_bar_bid, Some(bid));
    assert_eq!(engine.last_bar_ask, None);
    assert_eq!((engine.core.bid, engine.core.ask), (None, None));
    assert_eq!(
        engine.execution_bar_types[&engine.instrument.id()],
        bid.bar_type
    );

    engine.process_bar(&ask);

    assert_eq!((engine.last_bar_bid, engine.last_bar_ask), (None, None));
    assert_eq!(
        (engine.core.bid, engine.core.ask),
        (Some(bid.close), Some(ask.close))
    );
    assert_eq!(engine.book.best_bid_price(), Some(bid.close));
    assert_eq!(engine.book.best_ask_price(), Some(ask.close));
    assert_eq!(engine.book.best_bid_size(), Some(Quantity::from("25.000")));
    assert_eq!(engine.book.best_ask_size(), Some(Quantity::from("50.000")));
}

#[rstest]
#[case::neither(None, None)]
#[case::bid_only(Some(1), None)]
#[case::ask_only(None, Some(1))]
#[case::different_timestamps(Some(1), Some(2))]
fn test_quote_bar_waits_for_matching_pair(
    #[case] bid_ts: Option<u64>,
    #[case] ask_ts: Option<u64>,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);

    let bar = |price_type, ts: u64| {
        Bar::new(
            BarType::from(format!("ETHUSDT-PERP.BINANCE-1-MINUTE-{price_type}-EXTERNAL").as_str()),
            Price::from("100.00"),
            Price::from("102.00"),
            Price::from("98.00"),
            Price::from("101.00"),
            Quantity::from("4.000"),
            ts.into(),
            ts.into(),
        )
    };

    let bid_bar = bid_ts.map(|ts| bar("BID", ts));
    let ask_bar = ask_ts.map(|ts| bar("ASK", ts));
    engine.last_bar_bid = bid_bar;
    engine.last_bar_ask = ask_bar;
    engine.fill_at_market = false;

    engine.process_quotes_from_bar();

    assert_eq!(engine.last_bar_bid, bid_bar);
    assert_eq!(engine.last_bar_ask, ask_bar);
    assert_eq!(engine.best_bid_price(), None);
    assert_eq!(engine.best_ask_price(), None);
    assert!(!engine.fill_at_market);
    assert!(events.borrow().is_empty());
}

#[rstest]
fn test_quote_bar_close_restores_market_fill_and_clears_pair() {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.bar_execution = true;
    engine.config.reject_stop_orders = false;

    for (bar_type, price) in [
        ("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL", "100.00"),
        ("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL", "101.00"),
    ] {
        let price = Price::from(price);
        engine.process_bar(&Bar::new(
            BarType::from(bar_type),
            price,
            price,
            price,
            price,
            Quantity::from("100.000"),
            2.into(),
            2.into(),
        ));
    }

    let id = ClientOrderId::from("AFTER-QUOTE-BAR");
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .trigger_price(Price::from("100.00"))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    let saved = events.borrow();
    assert_eq!(saved.len(), 1);

    let OrderEventAny::Filled(fill) = &saved[0] else {
        panic!("Expected market fill")
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.last_px, Price::from("101.00"));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert!(engine.fill_at_market);
    assert_eq!(engine.last_bar_bid, None);
    assert_eq!(engine.last_bar_ask, None);
}

#[rstest]
#[case::buy(OrderSide::Buy, "105.00", "103.00", "99.00", "100.00")]
#[case::sell(OrderSide::Sell, "95.00", "97.00", "100.00", "101.00")]
fn test_last_triggered_stop_limit_inside_book_fills_as_maker(
    #[case] side: OrderSide,
    #[case] trigger: &str,
    #[case] limit: &str,
    #[case] bid: &str,
    #[case] ask: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.trade_execution = false;
    engine.fee_model =
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.001), dec!(0.002))).into();
    engine.book.clear(1, 1.into());
    for (side, price, id) in [(OrderSide::Buy, bid, 1), (OrderSide::Sell, ask, 2)] {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(side, Price::from(price), Quantity::from("10.000"), id),
                RecordFlag::F_LAST as u8,
                id,
                2.into(),
                2.into(),
            ))
            .unwrap();
    }

    let id = ClientOrderId::from("LAST-MAKER");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(side)
        .trigger_type(TriggerType::LastPrice)
        .trigger_price(Price::from(trigger))
        .price(Price::from(limit))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    events.borrow_mut().clear();
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        Price::from(trigger),
        Quantity::from("10.000"),
        AggressorSide::NoAggressor,
        TradeId::from("TRIGGER"),
        3.into(),
        3.into(),
    ));
    let saved = events.borrow();
    assert_eq!(saved.len(), 2);
    assert!(matches!(&saved[0], OrderEventAny::Triggered(event) if event.client_order_id == id));

    let OrderEventAny::Filled(fill) = &saved[1] else {
        panic!("Expected maker fill")
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, Price::from(limit));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    let commission = Price::from(limit).as_decimal() * dec!(2) * dec!(0.001);
    assert_eq!(
        fill.commission,
        Some(Money::from_decimal(commission, engine.instrument.quote_currency()).unwrap())
    );
}

#[rstest]
#[case::resting(false)]
#[case::restored(true)]
fn test_equal_trigger_and_limit_keeps_taker_price_after_resting(#[case] restored: bool) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.trade_execution = false;
    engine.fee_model =
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.001), dec!(0.002))).into();
    engine.book.clear(1, 1.into());
    for (side, price, id) in [(OrderSide::Buy, "99.00", 1), (OrderSide::Sell, "101.00", 2)] {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(side, Price::from(price), Quantity::from("10.000"), id),
                RecordFlag::F_LAST as u8,
                id,
                2.into(),
                2.into(),
            ))
            .unwrap();
    }

    let id = ClientOrderId::from("EQUAL-TRIGGER-LIMIT");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .trigger_type(TriggerType::LastPrice)
        .trigger_price(Price::from("100.00"))
        .price(Price::from("100.00"))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Quantity::from("10.000"),
        AggressorSide::NoAggressor,
        TradeId::from("EQUAL-TRIGGER"),
        3.into(),
        3.into(),
    ));

    if restored {
        let cached = engine.cache.borrow().order_owned(&id).unwrap();
        engine.reset();
        engine.restore_open_order(&cached, AccountId::from("SIM-001"));
    }

    let cached = engine.cache.borrow().order_owned(&id).unwrap();
    let replayed = OrderAny::from_events(cached.events_ref().to_vec()).unwrap();
    assert_eq!(cached.status(), OrderStatus::Triggered);
    assert_eq!(
        cached.liquidity_side(),
        Some(LiquiditySide::NoLiquiditySide)
    );
    assert_eq!(cached.liquidity_side(), replayed.liquidity_side());
    events.borrow_mut().clear();
    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("99.00"),
                Quantity::from("10.000"),
                3,
            ),
            RecordFlag::F_LAST as u8,
            3,
            4.into(),
            4.into(),
        ))
        .unwrap();
    let saved = events.borrow();
    assert_eq!(saved.len(), 1);

    let OrderEventAny::Filled(fill) = &saved[0] else {
        panic!("Expected taker fill")
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.last_px, Price::from("99.00"));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(
        fill.commission,
        Some(Money::from_decimal(dec!(0.396), engine.instrument.quote_currency()).unwrap())
    );
}

#[rstest]
fn test_parent_modify_does_not_resize_canceled_oto_child() {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.support_contingent_orders = true;
    let parent_id = ClientOrderId::from("OTO-PARENT");
    let child_id = ClientOrderId::from("OTO-CANCELED-CHILD");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1400.00"))
        .quantity(Quantity::from("10.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("10.000"))
        .parent_order_id(parent_id)
        .submit(true)
        .build();

    for order in [&parent, &child] {
        engine
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let account_id = AccountId::from("SIM-001");
    engine.process_order(&mut parent, account_id);
    engine.process_order(&mut child, account_id);
    engine.cancel_order(&child, None);
    assert_eq!(
        engine.cache.borrow().order(&child_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert!(
        !engine
            .orders
            .closed_oto_order_ids
            .borrow()
            .contains(&child_id)
    );
    events.borrow_mut().clear();
    engine.process_modify(
        &ModifyOrder::new(
            parent.trader_id(),
            None,
            parent.strategy_id(),
            parent.instrument_id(),
            parent_id,
            None,
            Some(Quantity::from("5.000")),
            None,
            None,
            UUID4::new(),
            2.into(),
            None,
            None,
            None,
        ),
        account_id,
    );
    let saved = events.borrow();
    assert_eq!(saved.len(), 1);

    let OrderEventAny::Updated(update) = &saved[0] else {
        panic!("Expected parent update")
    };

    assert_eq!(update.client_order_id, parent_id);
    assert_eq!(update.quantity, Quantity::from("5.000"));
    let cache = engine.cache.borrow();
    let cached_child = cache.order(&child_id).unwrap();
    assert_eq!(cached_child.status(), OrderStatus::Canceled);
    assert_eq!(cached_child.quantity(), Quantity::from("10.000"));
    assert_eq!(cached_child.filled_qty(), Quantity::from("0.000"));
}

#[rstest]
fn test_triggered_sell_maker_modified_below_trigger_keeps_trigger_fill_price() {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.trade_execution = false;
    engine.fee_model =
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.001), dec!(0.002))).into();
    engine.book.clear(1, 1.into());
    for (side, price, id) in [(OrderSide::Buy, "99.00", 1), (OrderSide::Sell, "101.00", 2)] {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(side, Price::from(price), Quantity::from("10.000"), id),
                RecordFlag::F_LAST as u8,
                id,
                2.into(),
                2.into(),
            ))
            .unwrap();
    }

    let id = ClientOrderId::from("SELL-MAKER-MODIFIED");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Sell)
        .trigger_type(TriggerType::LastPrice)
        .trigger_price(Price::from("100.00"))
        .price(Price::from("102.00"))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    let account_id = AccountId::from("SIM-001");
    process_cached_order(&mut engine, &mut order, account_id);
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Quantity::from("10.000"),
        AggressorSide::Sell,
        TradeId::from("SELL-TRIGGER"),
        3.into(),
        3.into(),
    ));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Triggered
    );
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().liquidity_side(),
        Some(LiquiditySide::NoLiquiditySide)
    );
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            None,
            None,
            Some(Price::from("99.50")),
            None,
            UUID4::new(),
            4.into(),
            None,
            None,
            None,
        ),
        account_id,
    );
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().price(),
        Some(Price::from("99.50"))
    );
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().filled_qty(),
        Quantity::from("0.000")
    );
    events.borrow_mut().clear();
    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Add,
            BookOrder::new(
                OrderSide::Buy,
                Price::from("100.50"),
                Quantity::from("10.000"),
                3,
            ),
            RecordFlag::F_LAST as u8,
            3,
            5.into(),
            5.into(),
        ))
        .unwrap();
    let saved = events.borrow();
    assert_eq!(saved.len(), 1);

    let OrderEventAny::Filled(fill) = &saved[0] else {
        panic!("Expected maker fill")
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.last_px, Price::from("100.00"));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert_eq!(
        fill.commission,
        Some(Money::from_decimal(dec!(0.2), engine.instrument.quote_currency()).unwrap())
    );
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
}

#[rstest]
#[case::sized_gtc("2.000", "10.000", TimeInForce::Gtc)]
#[case::oversized_gtc("10.000", "10.000", TimeInForce::Gtc)]
#[case::sized_fok("2.000", "10.000", TimeInForce::Fok)]
#[case::oversized_fok("10.000", "10.000", TimeInForce::Fok)]
#[case::intermediate_depth_fok("10.000", "5.000", TimeInForce::Fok)]
fn test_reduce_only_consumes_executable_qty(
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(OrderType::Market, OrderType::Limit, OrderType::MarketToLimit)] order_type: OrderType,
    #[case] order_qty: &str,
    #[case] level_qty: &str,
    #[case] time_in_force: TimeInForce,
    #[values(false, true)] liquidity_consumption: bool,
    #[values(false, true)] synthetic: bool,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, liquidity_consumption, false);
    for (side, price) in [(OrderSide::Buy, "1499.00"), (OrderSide::Sell, "1501.00")] {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Update,
                BookOrder::new(side, Price::from(price), Quantity::from(level_qty), 0),
                RecordFlag::F_LAST as u8,
                2,
                2.into(),
                2.into(),
            ))
            .unwrap();
    }

    if synthetic {
        set_custom_fill_book(&mut engine, level_qty, false);
    }

    let (opening, fill) = pending_position_fill(
        &engine.instrument,
        PositionId::from("CONSUMPTION-POS"),
        "CONSUMPTION-OPEN",
        side.opposite(),
        "2.000",
    );
    let position = Position::new(&engine.instrument, fill.clone());
    engine
        .cache
        .borrow_mut()
        .add_order(opening, Some(position.id), None, false)
        .unwrap();
    engine
        .cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(fill))
        .unwrap();
    engine
        .cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let price = Price::from(if side == OrderSide::Buy {
        "1501.00"
    } else {
        "1499.00"
    });

    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("CONSUMPTION-CLOSE"))
        .side(side)
        .quantity(Quantity::from(order_qty))
        .time_in_force(time_in_force)
        .reduce_only(true)
        .submit(true);

    if order_type == OrderType::Limit {
        builder.price(price);
    }

    let mut order = builder.build();
    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), Some(position.id), None, false)
        .unwrap();
    engine.process_order(&mut order, AccountId::from("SIM-001"));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| {
            if let OrderEventAny::Filled(fill) = event {
                Some((fill.last_px, fill.last_qty))
            } else {
                None
            }
        })
        .collect();

    assert_eq!(fills, vec![(price, Quantity::from("2.000"))]);

    let consumption = if side == OrderSide::Buy {
        &engine.ask_consumption
    } else {
        &engine.bid_consumption
    };

    assert_eq!(
        consumption.get(&price.raw()),
        (liquidity_consumption && !synthetic).then_some(&(
            Quantity::from(level_qty).raw(),
            Quantity::from("2.000").raw()
        ))
    );
    {
        let cache = engine.cache.borrow();
        let closed = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(closed.status(), OrderStatus::Filled);
        assert_eq!(closed.quantity(), Quantity::from("2.000"));
        assert_eq!(closed.filled_qty(), Quantity::from("2.000"));
        assert_eq!(closed.leaves_qty(), Quantity::from("0.000"));
    }

    events.borrow_mut().clear();
    let next_qty = Quantity::from(level_qty) - Quantity::from("2.000");
    let mut next = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("CONSUMPTION-NEXT"))
        .side(side)
        .price(price)
        .quantity(next_qty)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut next, AccountId::from("SIM-001"));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| {
            if let OrderEventAny::Filled(fill) = event {
                Some((fill.last_px, fill.last_qty))
            } else {
                None
            }
        })
        .collect();

    assert_eq!(fills, vec![(price, next_qty)]);
}

#[rstest]
fn test_reduce_only_trade_budget_uses_executable_qty(
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values("2.000", "10.000")] order_qty: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, true, false);
    engine.config.trade_execution = true;
    let (opening, fill) = pending_position_fill(
        &engine.instrument,
        PositionId::from("TRADE-POS"),
        "TRADE-OPEN",
        side.opposite(),
        "2.000",
    );
    let position = Position::new(&engine.instrument, fill.clone());
    engine
        .cache
        .borrow_mut()
        .add_order(opening, Some(position.id), None, false)
        .unwrap();
    engine
        .cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(fill))
        .unwrap();
    engine
        .cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let price = Price::from("1500.00");
    let ids = [
        ClientOrderId::from("TRADE-CLOSE"),
        ClientOrderId::from("TRADE-NEXT"),
    ];
    let mut closing = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ids[0])
        .side(side)
        .price(price)
        .quantity(Quantity::from(order_qty))
        .reduce_only(true)
        .submit(true)
        .build();
    engine
        .cache
        .borrow_mut()
        .add_order(closing.clone(), Some(position.id), None, false)
        .unwrap();
    engine.process_order(&mut closing, AccountId::from("SIM-001"));
    let mut next = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ids[1])
        .side(side)
        .price(price)
        .quantity(Quantity::from("8.000"))
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut next, AccountId::from("SIM-001"));
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        price,
        Quantity::from("10.000"),
        AggressorSide::NoAggressor,
        TradeId::from("TRADE-BUDGET"),
        2.into(),
        2.into(),
    ));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![
            (ids[0], price, Quantity::from("2.000")),
            (ids[1], price, Quantity::from("8.000"))
        ]
    );
    assert_eq!(engine.trade_consumption, Quantity::from("10.000").raw());
    assert!(engine.ask_consumption.is_empty());
    assert!(engine.bid_consumption.is_empty());

    let mut exhausted = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("TRADE-EXHAUSTED"))
        .side(side)
        .price(price)
        .quantity(Quantity::from("1.000"))
        .reduce_only(true)
        .submit(true)
        .build();
    engine
        .cache
        .borrow_mut()
        .add_order(exhausted.clone(), Some(position.id), None, false)
        .unwrap();
    engine.accept_order(&mut exhausted);
    engine.fill_limit_order(exhausted.client_order_id());
    assert_eq!(
        engine
            .cache
            .borrow()
            .order(&exhausted.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Canceled
    );
    assert_eq!(engine.trade_consumption, Quantity::from("10.000").raw());
}

#[rstest]
#[case::buy(OrderSide::Buy, "1501.00")]
#[case::sell(OrderSide::Sell, "1499.00")]
fn test_queue_cap_consumes_only_fills_and_reverts_fok(
    #[case] side: OrderSide,
    #[case] limit: &str,
    #[values(TimeInForce::Gtc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, true, false);
    engine.config.queue_position = true;
    let price = Price::from(limit);
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("QUEUE-CONSUMPTION"))
        .side(side)
        .price(price)
        .quantity(Quantity::from("10.000"))
        .time_in_force(time_in_force)
        .submit(true)
        .build();
    order.set_liquidity_side(LiquiditySide::Maker);
    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine
        .account_ids
        .insert(order.trader_id(), AccountId::from("SIM-001"));
    engine.accept_order(&mut order);
    engine.last_trade_size = Some(Quantity::from("10.000"));
    engine.core.last = Some(price);
    engine
        .queue_ahead_total
        .insert(order.client_order_id(), (price.raw(), 0));
    engine
        .queue_excess
        .insert(order.client_order_id(), Quantity::from("2.000").raw());
    engine.fill_limit_order(order.client_order_id());

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    let consumption = if side == OrderSide::Buy {
        &engine.ask_consumption
    } else {
        &engine.bid_consumption
    };

    let (expected_fills, expected_consumption, expected_trade, expected_status, next_qty) =
        match time_in_force {
            TimeInForce::Fok => (
                vec![],
                None,
                Quantity::from("0.000"),
                OrderStatus::Canceled,
                Quantity::from("10.000"),
            ),
            _ => (
                vec![(order.client_order_id(), price, Quantity::from("2.000"))],
                Some((
                    Quantity::from("10.000").raw(),
                    Quantity::from("2.000").raw(),
                )),
                Quantity::from("2.000"),
                OrderStatus::PartiallyFilled,
                Quantity::from("8.000"),
            ),
        };

    assert_eq!(fills, expected_fills);
    assert_eq!(consumption.get(&price.raw()).copied(), expected_consumption);
    assert_eq!(engine.trade_consumption, expected_trade.raw());
    assert_eq!(
        engine
            .cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        expected_status
    );
    events.borrow_mut().clear();
    engine.config.queue_position = false;
    engine.last_trade_size = None;
    let mut next = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("QUEUE-CONSUMPTION-NEXT"))
        .side(side)
        .price(price)
        .quantity(next_qty)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut next, AccountId::from("SIM-001"));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    assert_eq!(fills, vec![(next.client_order_id(), price, next_qty)]);
}

#[rstest]
#[case::filled("1.000", OrderStatus::Filled)]
#[case::canceled("0.500", OrderStatus::Canceled)]
fn test_market_to_limit_fok_caps_same_price_reduce_only_fills(
    #[case] size: &str,
    #[case] status: OrderStatus,
    #[values(false, true)] deferred: bool,
) {
    let (mut engine, events) = custom_book_engine(BookType::L3_MBO, false, false);
    engine.book.clear(1, 1.into());
    for (idx, (price, quantity)) in [("1501.00", size), ("1501.00", size), ("1502.00", "3.000")]
        .into_iter()
        .enumerate()
    {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                engine.instrument.id(),
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from(price),
                    Quantity::from(quantity),
                    idx as u64 + 1,
                ),
                RecordFlag::F_LAST as u8,
                1,
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    let (opening, fill) = pending_position_fill(
        &engine.instrument,
        PositionId::from("MTL-REDUCE-POS"),
        "MTL-REDUCE-OPEN",
        OrderSide::Sell,
        "1.500",
    );
    let position = Position::new(&engine.instrument, fill.clone());
    engine
        .cache
        .borrow_mut()
        .add_order(opening, Some(position.id), None, false)
        .unwrap();
    engine
        .cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(fill))
        .unwrap();
    engine
        .cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    if deferred {
        let captured = events.clone();
        engine.set_event_handler(Rc::new(move |event| captured.borrow_mut().push(event)));
    }

    let mut order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("MTL-REDUCE-CLOSE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("3.000"))
        .time_in_force(TimeInForce::Fok)
        .reduce_only(true)
        .submit(true)
        .build();
    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), Some(position.id), None, false)
        .unwrap();
    engine.process_order(&mut order, AccountId::from("SIM-001"));
    assert!(!engine.core.order_exists(order.client_order_id()));

    if deferred {
        for event in events.borrow().iter() {
            engine.cache.borrow_mut().update_order(event).unwrap();
        }
    }

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.last_px, fill.last_qty)),
            _ => None,
        })
        .collect();
    let expected = if status == OrderStatus::Filled {
        vec![
            (Price::from("1501.00"), Quantity::from("1.000")),
            (Price::from("1501.00"), Quantity::from("0.500")),
        ]
    } else {
        vec![]
    };
    assert_eq!(fills, expected);
    let cache = engine.cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.status(), status);
    assert_eq!(
        cached.quantity(),
        Quantity::from(if status == OrderStatus::Filled {
            "1.500"
        } else {
            "3.000"
        })
    );
    assert_eq!(
        cached.filled_qty(),
        Quantity::from(if status == OrderStatus::Filled {
            "1.500"
        } else {
            "0.000"
        })
    );
}

#[rstest]
#[case::filled("2.000", OrderStatus::Filled)]
#[case::canceled("3.000", OrderStatus::Canceled)]
fn test_market_to_limit_fok_ignores_nonexecutable_fills(
    #[case] quantity: &str,
    #[case] status: OrderStatus,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    let order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(quantity))
        .time_in_force(TimeInForce::Fok)
        .submit(true)
        .build();
    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine
        .account_ids
        .insert(order.trader_id(), AccountId::from("SIM-001"));
    let fills = [
        (Price::from("1500.00"), Quantity::from("0.000")),
        (Price::from("1500.001"), Quantity::from("1.000")),
        (Price::from("1501.00"), Quantity::from("0.0005")),
        (Price::from("1501.00"), Quantity::from("1.000")),
        (Price::from("1500.00"), Quantity::from("0.000")),
        (Price::from("1501.00"), Quantity::from("1.000")),
        (Price::from("1502.00"), Quantity::from("10.000")),
    ];
    engine
        .apply_fills(
            &order,
            &fills,
            LiquiditySide::Taker,
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
    let cached = engine
        .cache
        .borrow()
        .try_order_owned(&order.client_order_id())
        .unwrap();
    assert_eq!(cached.status(), status);
    assert_eq!(
        cached.filled_qty(),
        Quantity::from(if status == OrderStatus::Filled {
            "2.000"
        } else {
            "0.000"
        })
    );
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count(),
        if status == OrderStatus::Filled { 2 } else { 0 }
    );
}

#[rstest]
#[case::zero_only(false)]
#[case::zero_then_valid(true)]
fn test_market_to_limit_ioc_zero_fill_candidates(#[case] has_valid_fill: bool) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    let order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Ioc)
        .submit(true)
        .build();
    engine
        .cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine
        .account_ids
        .insert(order.trader_id(), AccountId::from("SIM-001"));
    // Normal book ingestion rejects zero-size adds; exercise the consumer boundary directly.
    let mut fills = vec![(Price::from("1500.00"), Quantity::from("0.000"))];

    if has_valid_fill {
        fills.push((Price::from("1501.00"), Quantity::from("1.000")));
    }

    engine
        .apply_fills(
            &order,
            &fills,
            LiquiditySide::Taker,
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
    let expected_events = if has_valid_fill {
        vec![OrderEventType::Updated, OrderEventType::Filled]
    } else {
        vec![OrderEventType::Canceled]
    };
    assert_eq!(
        events
            .borrow()
            .iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        expected_events
    );
    let cache = engine.cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(
        cached.status(),
        if has_valid_fill {
            OrderStatus::Filled
        } else {
            OrderStatus::Canceled
        }
    );
    assert_eq!(
        cached.filled_qty(),
        Quantity::from(if has_valid_fill { "1.000" } else { "0.000" })
    );
    assert_eq!(
        cached.price(),
        has_valid_fill.then_some(Price::from("1501.00"))
    );
    assert!(!engine.core.order_exists(order.client_order_id()));
}

#[rstest]
fn test_unfilled_order_liquidity_matches_replay(
    #[values(OrderType::Limit, OrderType::StopMarket, OrderType::TrailingStopLimit)]
    order_type: OrderType,
    #[values(false, true)] restored: bool,
) {
    let (mut engine, _) = custom_book_engine(BookType::L2_MBP, false, false);
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .trigger_price(Price::from("1510.00"))
        .trailing_offset(dec!(10))
        .limit_offset(dec!(20))
        .trailing_offset_type(TrailingOffsetType::Price)
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    let id = order.client_order_id();
    if restored {
        let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-1"));
        order.apply(accepted).unwrap();
        engine
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        engine.restore_open_order(&order, account_id);
    } else {
        process_cached_order(&mut engine, &mut order, account_id);
    }

    let working = engine.cache.borrow().order_owned(&id).unwrap();
    assert!(engine.order_exists(id));
    engine.cancel_order(&working, None);
    let canceled = engine.cache.borrow().order_owned(&id).unwrap();
    assert!(!engine.order_exists(id));

    for (order, status) in [
        (working, OrderStatus::Accepted),
        (canceled, OrderStatus::Canceled),
    ] {
        let replayed = OrderAny::from_events(order.events_ref().to_vec()).unwrap();
        assert_eq!(order.status(), status);
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
        assert_eq!(order.liquidity_side(), Some(LiquiditySide::NoLiquiditySide));
        assert_eq!(order.liquidity_side(), replayed.liquidity_side());
    }
}

#[rstest]
fn test_marketable_limit_keeps_taker_fill_side_while_remainder_rests() {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, true, false);
    engine.fee_model =
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.001), dec!(0.002))).into();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1502.00"))
        .quantity(Quantity::from("12.000"))
        .submit(true)
        .build();
    let id = order.client_order_id();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    let partial = engine.cache.borrow().order_owned(&id).unwrap();

    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("1500.00"),
                Quantity::from("2.000"),
                1,
            ),
            RecordFlag::F_LAST as u8,
            2,
            2.into(),
            2.into(),
        ))
        .unwrap();

    let filled = engine.cache.borrow().order_owned(&id).unwrap();

    for (order, status, qty, side) in [
        (
            partial,
            OrderStatus::PartiallyFilled,
            "10.000",
            LiquiditySide::Taker,
        ),
        (filled, OrderStatus::Filled, "12.000", LiquiditySide::Maker),
    ] {
        let replayed = OrderAny::from_events(order.events_ref().to_vec()).unwrap();
        assert_eq!(order.status(), status);
        assert_eq!(order.filled_qty(), Quantity::from(qty));
        assert_eq!(order.liquidity_side(), Some(side));
        assert_eq!(order.liquidity_side(), replayed.liquidity_side());
    }

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.liquidity_side,
                fill.last_px,
                fill.last_qty,
                fill.commission.unwrap().as_decimal(),
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        [
            (
                LiquiditySide::Taker,
                Price::from("1501.00"),
                Quantity::from("10.000"),
                dec!(30.02)
            ),
            (
                LiquiditySide::Maker,
                Price::from("1502.00"),
                Quantity::from("2.000"),
                dec!(3.004)
            ),
        ]
    );
}

#[rstest]
#[case::working(None)]
#[case::canceled(Some(OrderEventType::Canceled))]
#[case::expired(Some(OrderEventType::Expired))]
fn test_restore_open_order_respects_oto_terminal(#[case] terminal: Option<OrderEventType>) {
    let (mut engine, _) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.config.support_contingent_orders = true;
    let parent_id = ClientOrderId::from("OTO-PARENT");
    let child_id = ClientOrderId::from("OTO-CHILD");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1400.00"))
        .quantity(Quantity::from("3.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("3.000"))
        .parent_order_id(parent_id)
        .submit(true)
        .build();
    let account_id = AccountId::from("SIM-001");

    for order in [&parent, &child] {
        engine
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    engine.process_order(&mut parent, account_id);
    engine.process_order(&mut child, account_id);
    let events = Rc::new(RefCell::new(Vec::new()));
    let captured = events.clone();
    engine.set_event_handler(Rc::new(move |event| captured.borrow_mut().push(event)));
    match terminal {
        Some(OrderEventType::Expired) => engine.expire_order(&child),
        Some(_) => engine.cancel_order(&child, None),
        None => {
            let accepted =
                TestOrderEventStubs::accepted(&child, account_id, VenueOrderId::from("V-CHILD"));
            engine.cache.borrow_mut().update_order(&accepted).unwrap();
        }
    }

    let cached = engine.cache.borrow().try_order_owned(&child_id).unwrap();
    engine.restore_open_order(&cached, account_id);

    let expected_status = if terminal.is_some() {
        OrderStatus::Submitted
    } else {
        OrderStatus::Accepted
    };

    assert_eq!(cached.status(), expected_status);
    assert_eq!(engine.core.order_exists(child_id), terminal.is_none());
    assert!(engine.core.order_exists(parent_id));
    let terminals: Vec<_> = events
        .borrow()
        .iter()
        .map(|event| (event.client_order_id(), event.event_type()))
        .collect();

    let expected: Vec<_> = terminal.into_iter().map(|kind| (child_id, kind)).collect();
    assert_eq!(terminals, expected);
}

#[rstest]
fn test_mark_price_trailing_stop_uses_mark(
    #[values(OrderType::TrailingStopMarket, OrderType::TrailingStopLimit)] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] explicit_activation: bool,
    #[values(false, true)] fill_at_market: bool,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, true, false);
    let instrument_id = engine.instrument.id();

    let (activation, favorable, improved, reversal, trigger) = if side == OrderSide::Buy {
        ("1490.00", "1480.00", "1460.00", "1470.00", "1465.00")
    } else {
        ("1510.00", "1520.00", "1540.00", "1530.00", "1535.00")
    };

    let id = ClientOrderId::from("MARK-TRAILING");
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument_id)
        .client_order_id(id)
        .side(side)
        .trigger_type(TriggerType::MarkPrice)
        .trailing_offset(dec!(5))
        .limit_offset(dec!(100))
        .trailing_offset_type(TrailingOffsetType::Price)
        .quantity(Quantity::from("1.000"))
        .submit(true);

    if explicit_activation {
        builder.activation_price(Price::from(activation));
    }

    let mut order = builder.build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from(favorable),
        Price::from(favorable),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        2.into(),
        2.into(),
    ));
    assert!(!engine.core.get_order(id).unwrap().is_activated);
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().trigger_price(),
        None
    );

    for (ts, value) in [(3_u64, favorable), (4, improved)] {
        engine.process_mark_price(&MarkPriceUpdate::new(
            instrument_id,
            Price::from(value),
            ts.into(),
            ts.into(),
        ));
    }

    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        5.into(),
        5.into(),
    ));
    {
        let cache = engine.cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.trigger_price(), Some(Price::from(trigger)));
        assert_eq!(
            order.activation_price(),
            Some(Price::from(if explicit_activation {
                activation
            } else {
                favorable
            }))
        );
    }

    events.borrow_mut().clear();
    engine.fill_at_market = fill_at_market;
    engine.process_mark_price(&MarkPriceUpdate::new(
        instrument_id,
        Price::from(reversal),
        6.into(),
        6.into(),
    ));
    let cache = engine.cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("1.000"));
    assert_eq!(
        order.avg_px(),
        Some(
            Price::from(if side == OrderSide::Buy {
                "1501.00"
            } else {
                "1499.00"
            })
            .as_decimal()
        )
    );
    assert_eq!(engine.core.mark, Some(Price::from(reversal)));
    assert_eq!(engine.core.last, None);
}

#[rstest]
fn test_mark_price_update_without_liquidity_does_not_create_a_market() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument, BookType::L2_MBP);
    let id = ClientOrderId::from("MARK-NO-LIQUIDITY");
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("110.00"))
        .trigger_type(TriggerType::MarkPrice)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));

    let mark = MarkPriceUpdate::new(
        engine.instrument.id(),
        Price::from("120.00"),
        3.into(),
        3.into(),
    );
    engine.process_mark_price(&mark);
    assert_eq!(engine.core.mark, Some(Price::from("120.00")));
    assert_eq!(engine.core.bid, None);
    assert_eq!(engine.core.ask, None);
    assert_eq!(engine.core.last, None);
    assert_eq!(engine.book.best_bid_price(), None);
    assert_eq!(engine.book.best_ask_price(), None);
    assert_eq!(engine.book.ts_last, UnixNanos::default());
    let order = cache.borrow().order(&id).unwrap().clone();
    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.filled_qty(), Quantity::from("0.000"));
    assert_eq!(order.avg_px(), None);
    engine.reset();
    assert_eq!(engine.core.mark, None);
}

#[rstest]
#[case::limit(OrderType::Limit, TriggerType::Default)]
#[case::quote_stop(OrderType::StopMarket, TriggerType::BidAsk)]
#[case::last_stop(OrderType::StopMarket, TriggerType::LastPrice)]
fn test_mark_price_update_does_not_match_other_sources(
    #[case] order_type: OrderType,
    #[case] trigger_type: TriggerType,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    let instrument_id = engine.instrument.id();
    let id = ClientOrderId::from("OTHER-SOURCE");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_id)
        .client_order_id(id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1498.00"))
        .trigger_price(Price::from("1505.00"))
        .trigger_type(trigger_type)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    events.borrow_mut().clear();

    let price = match order_type {
        OrderType::Limit => "1497.00",
        _ => "1510.00",
    };

    engine
        .book
        .update_quote_tick(&QuoteTick::new(
            instrument_id,
            Price::from(price),
            Price::from(price),
            Quantity::from("10.000"),
            Quantity::from("10.000"),
            2.into(),
            2.into(),
        ))
        .unwrap();
    engine.core.last = Some(Price::from("1510.00"));
    engine.process_mark_price(&MarkPriceUpdate::new(
        instrument_id,
        Price::from("1520.00"),
        3.into(),
        3.into(),
    ));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert!(events.borrow().is_empty());
}

#[rstest]
fn test_mark_price_snapshot_remains_valid_for_later_submissions() {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.reject_stop_orders = false;
    let instrument_id = engine.instrument.id();
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        1.into(),
        1.into(),
    ));
    engine.process_mark_price(&MarkPriceUpdate::new(
        instrument_id,
        Price::from("1520.00"),
        2.into(),
        2.into(),
    ));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .advance_time(UnixNanos::from(3_600_000_000_000_u64), true);
    engine.clock = clock;
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1510.00"))
        .trigger_type(TriggerType::MarkPrice)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    let cache = engine.cache.borrow();
    let order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.avg_px(), Some(dec!(1501)));
    assert_eq!(order.filled_qty(), Quantity::from("1.000"));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill.clone()),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].last_px, Price::from("1501.00"));
    assert_eq!(fills[0].ts_event, UnixNanos::from(3_600_000_000_000_u64));
}

#[rstest]
fn test_mark_price_precision_is_independent_of_trading_tick(
    #[values(1, 3, FIXED_PRECISION)] precision: u8,
) {
    let (mut engine, _) = custom_book_engine(BookType::L1_MBP, false, false);
    let instrument_id = engine.instrument.id();
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        1.into(),
        1.into(),
    ));
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1505.00"))
        .trigger_type(TriggerType::MarkPrice)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    engine.precision_mismatch_streak = 19;
    let value = Price::from_decimal_dp(dec!(1505.123456789), precision).unwrap();
    engine.process_mark_price(&MarkPriceUpdate::new(
        instrument_id,
        value,
        2.into(),
        2.into(),
    ));
    let cache = engine.cache.borrow();
    let order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("1.000"));
    assert_eq!(order.avg_px(), Some(dec!(1501)));
    assert_eq!(engine.core.mark, Some(value));
    assert_eq!(engine.precision_mismatch_streak, 19);
}

#[rstest]
fn test_spread_consumption_rejection_preserves_reservations(
    #[values(BookType::L1_MBP, BookType::L2_MBP, BookType::L3_MBO)] book_type: BookType,
    #[values(false, true)] restored: bool,
) {
    let instrument = InstrumentAny::FuturesSpread(futures_spread_es());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        book_type,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache,
        OrderMatchingEngineConfig {
            liquidity_consumption: true,
            ..Default::default()
        },
    );

    engine.bid_consumption.insert(
        Price::from("1.00").raw(),
        (Quantity::from(10).raw(), Quantity::from(3).raw()),
    );
    engine.ask_consumption.insert(
        Price::from("2.00").raw(),
        (Quantity::from(12).raw(), Quantity::from(4).raw()),
    );
    engine.trade_consumption = Quantity::from(2).raw();
    let bids = engine.bid_consumption.clone();
    let asks = engine.ask_consumption.clone();
    let trade = engine.trade_consumption;
    let events = Rc::new(RefCell::new(Vec::new()));
    let saved = events.clone();
    engine.set_event_handler(Rc::new(move |event| saved.borrow_mut().push(event)));

    let mut builder = OrderTestBuilder::new(if restored {
        OrderType::Limit
    } else {
        OrderType::Market
    });

    builder
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(5))
        .submit(true);

    if restored {
        builder.price(Price::from("2.00"));
    }

    let mut order = builder.build();
    let account_id = AccountId::from("ACCOUNT-001");

    if restored {
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-SPREAD"));
        order.apply(accepted).unwrap();
        engine
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        engine.restore_open_order(&order, account_id);
    } else {
        process_cached_order(&mut engine, &mut order, account_id);
    }

    let events = events.borrow();
    assert_eq!(events.len(), 1);

    let expected_event = if restored {
        OrderEventType::Canceled
    } else {
        OrderEventType::Rejected
    };

    assert_eq!(events[0].event_type(), expected_event);
    assert_eq!(events[0].client_order_id(), order.client_order_id());
    order.apply(events[0].clone()).unwrap();
    assert_eq!(
        order.status(),
        if restored {
            OrderStatus::Canceled
        } else {
            OrderStatus::Rejected
        }
    );

    if let OrderEventAny::Rejected(rejected) = &events[0] {
        assert_eq!(
            rejected.reason.as_str(),
            "Simulated spread orders do not support liquidity_consumption=true"
        );
    }

    assert!(!engine.core.order_exists(order.client_order_id()));
    assert_eq!(engine.bid_consumption, bids);
    assert_eq!(engine.ask_consumption, asks);
    assert_eq!(engine.trade_consumption, trade);
    assert_eq!(engine.orders.cached_filled_qty.borrow().len(), 0);
}

#[rstest]
fn test_trigger_post_only_stop_limit_rejection_defers_cache_mutation() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            reject_stop_orders: false,
            ..Default::default()
        },
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let saved_events = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if matches!(event, OrderEventAny::Accepted(_)) {
            handler_cache.borrow_mut().update_order(&event).unwrap();
        }
        saved_events.borrow_mut().push(event);
    }));

    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("1500.00"),
                Quantity::from("2.000"),
                1,
            ),
            RecordFlag::F_LAST as u8,
            1,
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let id = ClientOrderId::from("STOP-LIMIT-POST-ONLY-DEFERRED");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .trigger_type(TriggerType::LastPrice)
        .trigger_price(Price::from("1505.00"))
        .price(Price::from("1506.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .submit(true)
        .build();
    process_cached_order(&mut engine, &mut order, AccountId::from("SIM-001"));
    events.borrow_mut().clear();

    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        Price::from("1505.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::from("T-TRIG-PO"),
        2.into(),
        2.into(),
    ));

    let saved = events.borrow();
    assert_eq!(saved.len(), 2);
    assert!(matches!(saved[0], OrderEventAny::Triggered(_)));
    assert!(matches!(saved[1], OrderEventAny::Rejected(_)));
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert!(engine.orders.pending_triggers.borrow().is_empty());

    cache.borrow_mut().update_order(&saved[0]).unwrap();
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Triggered
    );
    cache.borrow_mut().update_order(&saved[1]).unwrap();
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Rejected
    );
}

#[rstest]
#[case::oco_reciprocal(ContingencyType::Oco, true)]
#[case::ouo_reciprocal(ContingencyType::Ouo, true)]
#[case::oco_one_way(ContingencyType::Oco, false)]
#[case::ouo_one_way(ContingencyType::Ouo, false)]
fn test_deferred_post_only_stop_limit_rejection_rejects_linked_contingent_leg(
    #[case] contingency: ContingencyType,
    #[case] reciprocal: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            reject_stop_orders: false,
            support_contingent_orders: true,
            ..Default::default()
        },
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let saved_events = events.clone();
    engine.set_event_handler(Rc::new(move |event| {
        saved_events.borrow_mut().push(event);
    }));

    engine
        .process_order_book_delta(&OrderBookDelta::new(
            engine.instrument.id(),
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("1500.00"),
                Quantity::from("2.000"),
                1,
            ),
            RecordFlag::F_LAST as u8,
            1,
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();
    engine.process_trade_tick(&TradeTick::new(
        engine.instrument.id(),
        Price::from("1505.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::from("T-SEED"),
        1.into(),
        1.into(),
    ));

    let stop_id = ClientOrderId::from("CONTINGENT-STOP-LIMIT");
    let limit_id = ClientOrderId::from("CONTINGENT-LIMIT");
    let mut stop_builder = OrderTestBuilder::new(OrderType::StopLimit);
    stop_builder
        .instrument_id(engine.instrument.id())
        .client_order_id(stop_id)
        .side(OrderSide::Buy)
        .trigger_type(TriggerType::LastPrice)
        .trigger_price(Price::from("1505.00"))
        .price(Price::from("1506.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .submit(true);

    if reciprocal {
        stop_builder
            .contingency_type(contingency)
            .linked_order_ids(vec![limit_id]);
    }

    let mut stop_order = stop_builder.build();
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(limit_id)
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .contingency_type(contingency)
        .linked_order_ids(vec![stop_id])
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(stop_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();

    let account_id = AccountId::from("SIM-001");
    engine.process_order(&mut stop_order, account_id);

    assert_eq!(
        cache.borrow().order(&stop_id).unwrap().status(),
        OrderStatus::Submitted
    );
    assert!(engine.orders.rejected_order_ids.borrow().contains(&stop_id));
    assert!(engine.orders.pending_triggers.borrow().is_empty());

    engine.process_order(&mut limit_order, account_id);

    let deferred = events.borrow().clone();
    assert_eq!(deferred.len(), 4);
    assert_eq!(deferred[0].event_type(), OrderEventType::Accepted);
    assert_eq!(deferred[0].client_order_id(), stop_id);
    assert_eq!(deferred[1].event_type(), OrderEventType::Triggered);
    assert_eq!(deferred[1].client_order_id(), stop_id);
    assert_eq!(deferred[2].event_type(), OrderEventType::Rejected);
    assert_eq!(deferred[2].client_order_id(), stop_id);
    assert_eq!(deferred[3].event_type(), OrderEventType::Rejected);
    assert_eq!(deferred[3].client_order_id(), limit_id);
    assert_eq!(
        deferred[3].message(),
        Some(Ustr::from(
            format!("Contingent order {stop_id} already closed").as_str()
        ))
    );
    assert!(!engine.core.order_exists(limit_id));

    for event in &deferred {
        cache.borrow_mut().update_order(event).unwrap();
    }

    assert_eq!(
        cache.borrow().order(&stop_id).unwrap().status(),
        OrderStatus::Rejected
    );
    assert_eq!(
        cache.borrow().order(&limit_id).unwrap().status(),
        OrderStatus::Rejected
    );
    engine.purge_applied_order_state();
    assert!(engine.orders.rejected_order_ids.borrow().is_empty());
    assert!(engine.orders.pending_triggers.borrow().is_empty());
}

#[rstest]
fn test_deferred_post_only_ouo_stop_rejection_does_not_cascade_cancel_on_same_quote_fill() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            reject_stop_orders: false,
            support_contingent_orders: true,
            ..Default::default()
        },
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let saved_events = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if matches!(event, OrderEventAny::Accepted(_)) {
            handler_cache.borrow_mut().update_order(&event).unwrap();
        }
        saved_events.borrow_mut().push(event);
    }));

    engine.process_quote_tick(&QuoteTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("3.000"),
        Quantity::from("3.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));

    let stop_id = ClientOrderId::from("OUO-STOP-PO");
    let limit_fill_id = ClientOrderId::from("OUO-LIMIT-FILL");
    let limit_rest_id = ClientOrderId::from("OUO-LIMIT-REST");

    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(stop_id)
        .side(OrderSide::Buy)
        .trigger_type(TriggerType::BidAsk)
        .trigger_price(Price::from("102.00"))
        .price(Price::from("105.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![limit_fill_id, limit_rest_id])
        .submit(true)
        .build();
    let mut limit_fill = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(limit_fill_id)
        .side(OrderSide::Sell)
        .price(Price::from("102.00"))
        .quantity(Quantity::from("1.000"))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![stop_id])
        .submit(true)
        .build();
    let mut limit_rest = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(limit_rest_id)
        .side(OrderSide::Sell)
        .price(Price::from("110.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(stop_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_fill.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_rest.clone(), None, None, false)
        .unwrap();

    let account_id = AccountId::from("SIM-001");
    engine.process_order(&mut stop_order, account_id);
    engine.process_order(&mut limit_fill, account_id);
    engine.process_order(&mut limit_rest, account_id);
    events.borrow_mut().clear();

    engine.process_quote_tick(&QuoteTick::new(
        engine.instrument.id(),
        Price::from("103.00"),
        Price::from("104.00"),
        Quantity::from("3.000"),
        Quantity::from("3.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    ));

    let deferred = events.borrow().clone();
    assert!(deferred.iter().any(|e| {
        e.client_order_id() == stop_id && e.event_type() == OrderEventType::Triggered
    }));
    assert!(
        deferred.iter().any(|e| {
            e.client_order_id() == stop_id && e.event_type() == OrderEventType::Rejected
        })
    );
    assert!(
        !deferred.iter().any(|e| {
            e.client_order_id() == stop_id && e.event_type() == OrderEventType::Canceled
        })
    );
    assert!(deferred.iter().any(|e| {
        e.client_order_id() == limit_fill_id && e.event_type() == OrderEventType::Filled
    }));
    assert!(!deferred.iter().any(|e| {
        e.client_order_id() == limit_rest_id && e.event_type() == OrderEventType::Canceled
    }));
    assert!(engine.core.order_exists(limit_rest_id));

    for event in &deferred {
        cache.borrow_mut().update_order(event).unwrap();
    }

    assert_eq!(
        cache.borrow().order(&stop_id).unwrap().status(),
        OrderStatus::Rejected
    );
    assert_eq!(
        cache.borrow().order(&limit_fill_id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(
        cache.borrow().order(&limit_rest_id).unwrap().status(),
        OrderStatus::Accepted
    );
    engine.purge_applied_order_state();
    assert!(engine.orders.rejected_order_ids.borrow().is_empty());
}

#[rstest]
#[case::oco(ContingencyType::Oco)]
#[case::ouo(ContingencyType::Ouo)]
fn test_deferred_post_only_stop_rejection_rejects_direct_cancel_and_keeps_linked_limits_working(
    #[case] contingency: ContingencyType,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            reject_stop_orders: false,
            support_contingent_orders: true,
            ..Default::default()
        },
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let saved_events = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if matches!(event, OrderEventAny::Accepted(_)) {
            handler_cache.borrow_mut().update_order(&event).unwrap();
        }
        saved_events.borrow_mut().push(event);
    }));

    engine.process_quote_tick(&QuoteTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("3.000"),
        Quantity::from("3.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));

    let stop_id = ClientOrderId::from("CANCEL-STOP-PO");
    let limit_a_id = ClientOrderId::from("CANCEL-LIMIT-A");
    let limit_b_id = ClientOrderId::from("CANCEL-LIMIT-B");

    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(stop_id)
        .side(OrderSide::Buy)
        .trigger_type(TriggerType::BidAsk)
        .trigger_price(Price::from("102.00"))
        .price(Price::from("105.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .contingency_type(contingency)
        .linked_order_ids(vec![limit_a_id, limit_b_id])
        .submit(true)
        .build();
    let mut limit_a = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(limit_a_id)
        .side(OrderSide::Sell)
        .price(Price::from("110.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    let mut limit_b = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(limit_b_id)
        .side(OrderSide::Sell)
        .price(Price::from("111.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(stop_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_a.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_b.clone(), None, None, false)
        .unwrap();

    let account_id = AccountId::from("SIM-001");
    engine.process_order(&mut stop_order, account_id);
    engine.process_order(&mut limit_a, account_id);
    engine.process_order(&mut limit_b, account_id);
    events.borrow_mut().clear();

    engine.process_quote_tick(&QuoteTick::new(
        engine.instrument.id(),
        Price::from("103.00"),
        Price::from("104.00"),
        Quantity::from("3.000"),
        Quantity::from("3.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    ));

    let cancel = CancelOrder::new(
        stop_order.trader_id(),
        None,
        stop_order.strategy_id(),
        engine.instrument.id(),
        stop_id,
        None,
        UUID4::new(),
        UnixNanos::from(3),
        None,
        None,
        None,
    );
    engine.process_cancel(&cancel, account_id);

    let deferred = events.borrow().clone();
    assert!(deferred.iter().any(|e| {
        e.client_order_id() == stop_id && e.event_type() == OrderEventType::Triggered
    }));
    assert!(
        deferred.iter().any(|e| {
            e.client_order_id() == stop_id && e.event_type() == OrderEventType::Rejected
        })
    );
    assert!(deferred.iter().any(|e| {
        e.client_order_id() == stop_id && e.event_type() == OrderEventType::CancelRejected
    }));
    assert!(!deferred.iter().any(|e| {
        matches!(e.event_type(), OrderEventType::Canceled)
            && matches!(e.client_order_id(), id if id == stop_id || id == limit_a_id || id == limit_b_id)
    }));
    assert!(engine.core.order_exists(limit_a_id));
    assert!(engine.core.order_exists(limit_b_id));

    for event in &deferred {
        if !matches!(event, OrderEventAny::CancelRejected(_)) {
            cache.borrow_mut().update_order(event).unwrap();
        }
    }

    assert_eq!(
        cache.borrow().order(&stop_id).unwrap().status(),
        OrderStatus::Rejected
    );
    assert_eq!(
        cache.borrow().order(&limit_a_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(
        cache.borrow().order(&limit_b_id).unwrap().status(),
        OrderStatus::Accepted
    );
    engine.purge_applied_order_state();
    assert!(engine.orders.rejected_order_ids.borrow().is_empty());
}

#[rstest]
#[case::oco(ContingencyType::Oco)]
#[case::ouo(ContingencyType::Ouo)]
fn test_deferred_post_only_stop_rejection_ignores_buy_cancel_all_and_keeps_linked_limits_working(
    #[case] contingency: ContingencyType,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            reject_stop_orders: false,
            support_contingent_orders: true,
            ..Default::default()
        },
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let saved_events = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if matches!(event, OrderEventAny::Accepted(_)) {
            handler_cache.borrow_mut().update_order(&event).unwrap();
        }
        saved_events.borrow_mut().push(event);
    }));

    engine.process_quote_tick(&QuoteTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("3.000"),
        Quantity::from("3.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));

    let stop_id = ClientOrderId::from("CANCELALL-STOP-PO");
    let limit_a_id = ClientOrderId::from("CANCELALL-LIMIT-A");
    let limit_b_id = ClientOrderId::from("CANCELALL-LIMIT-B");

    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(engine.instrument.id())
        .client_order_id(stop_id)
        .side(OrderSide::Buy)
        .trigger_type(TriggerType::BidAsk)
        .trigger_price(Price::from("102.00"))
        .price(Price::from("105.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .contingency_type(contingency)
        .linked_order_ids(vec![limit_a_id, limit_b_id])
        .submit(true)
        .build();
    let mut limit_a = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(limit_a_id)
        .side(OrderSide::Sell)
        .price(Price::from("110.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    let mut limit_b = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(engine.instrument.id())
        .client_order_id(limit_b_id)
        .side(OrderSide::Sell)
        .price(Price::from("111.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(stop_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_a.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_b.clone(), None, None, false)
        .unwrap();

    let account_id = AccountId::from("SIM-001");
    engine.process_order(&mut stop_order, account_id);
    engine.process_order(&mut limit_a, account_id);
    engine.process_order(&mut limit_b, account_id);
    events.borrow_mut().clear();

    engine.process_quote_tick(&QuoteTick::new(
        engine.instrument.id(),
        Price::from("103.00"),
        Price::from("104.00"),
        Quantity::from("3.000"),
        Quantity::from("3.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    ));

    let cancel_all = CancelAllOrders::new(
        stop_order.trader_id(),
        None,
        stop_order.strategy_id(),
        engine.instrument.id(),
        Some(OrderSide::Buy),
        UUID4::new(),
        UnixNanos::from(3),
        None,
        None,
        None,
    );
    engine.process_cancel_all(&cancel_all, account_id);

    let deferred = events.borrow().clone();
    assert!(deferred.iter().any(|e| {
        e.client_order_id() == stop_id && e.event_type() == OrderEventType::Triggered
    }));
    assert!(
        deferred.iter().any(|e| {
            e.client_order_id() == stop_id && e.event_type() == OrderEventType::Rejected
        })
    );
    assert!(!deferred.iter().any(|e| {
        matches!(
            e.event_type(),
            OrderEventType::Canceled | OrderEventType::CancelRejected
        )
    }));
    assert!(engine.core.order_exists(limit_a_id));
    assert!(engine.core.order_exists(limit_b_id));

    for event in &deferred {
        cache.borrow_mut().update_order(event).unwrap();
    }

    assert_eq!(
        cache.borrow().order(&stop_id).unwrap().status(),
        OrderStatus::Rejected
    );
    assert_eq!(
        cache.borrow().order(&limit_a_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(
        cache.borrow().order(&limit_b_id).unwrap().status(),
        OrderStatus::Accepted
    );
    engine.purge_applied_order_state();
    assert!(engine.orders.rejected_order_ids.borrow().is_empty());
}

mod spread_price_allocator {
    use nautilus_model::{
        accounts::MarginAccount,
        events::account::stubs::margin_account_state,
        identifiers::{InstrumentId, Symbol},
        instruments::{
            CryptoFuture, CryptoFuturesSpread, TickScheme, TieredTickScheme, register_tick_scheme,
            stubs::futures_spread_es, tick_scheme::SIGNIFICANT_FIGURES_TICK_SCHEME_NAME,
        },
    };
    use ustr::Ustr;

    use super::*;
    use crate::models::fee::FixedFeeModel;

    #[derive(Clone)]
    struct Leg {
        ratio: i64,
        bid: Price,
        ask: Price,
        tick: Price,
        scheme: Option<&'static str>,
        min: Option<Price>,
        max: Option<Price>,
    }

    impl Leg {
        fn new(ratio: i64, bid: &str, ask: &str, tick: &str) -> Self {
            Self {
                ratio,
                bid: Price::from(bid),
                ask: Price::from(ask),
                tick: Price::from(tick),
                scheme: None,
                min: None,
                max: None,
            }
        }
    }

    #[rstest]
    #[case::named(Some("FIXED_PRECISION_2"), ["1.01", "0.51"])]
    #[case::unnamed(None, ["1.02", "0.52"])]
    fn test_spread_price_allocator_fixed_midpoint(
        #[case] scheme: Option<&'static str>,
        #[case] expected: [&str; 2],
    ) {
        let mut legs = [
            Leg::new(1, "1.01", "1.02", "0.01"),
            Leg::new(-1, "0.51", "0.52", "0.01"),
        ];

        for leg in &mut legs {
            leg.scheme = scheme;
        }

        assert_eq!(execute(&legs, "0.50").unwrap(), expected.map(Price::from));
    }

    #[rstest]
    #[case::precision_nine(
        "FIXED_PRECISION_9", "0.000000001",
        ["1000000000.000000001", "1000000000.000000002", "1.000000001", "1.000000002"],
        "999999999.000000000", ["1000000000.000000001", "1.000000001"]
    )]
    #[case::negative(
        "FIXED_PRECISION_2", "0.01", ["-1.01", "-1.00", "-1.51", "-1.50"],
        "0.50", ["-1.01", "-1.51"]
    )]
    fn test_spread_price_allocator_named_decimal_rounding(
        #[case] scheme: &'static str,
        #[case] tick: &str,
        #[case] quotes: [&str; 4],
        #[case] target: &str,
        #[case] expected: [&str; 2],
    ) {
        let mut legs = [
            Leg::new(1, quotes[0], quotes[1], tick),
            Leg::new(-1, quotes[2], quotes[3], tick),
        ];

        for leg in &mut legs {
            leg.scheme = Some(scheme);
        }

        assert_eq!(execute(&legs, target).unwrap(), expected.map(Price::from));
    }

    #[rstest]
    fn test_spread_price_allocator_respects_maximum() {
        let mut legs = [
            Leg::new(1, "0.99", "1.00", "0.01"),
            Leg::new(-1, "0.50", "0.51", "0.01"),
        ];

        legs[0].max = Some(Price::from("1.00"));
        assert_eq!(
            execute(&legs, "0.51").unwrap(),
            [Price::from("1.00"), Price::from("0.49")]
        );
    }

    #[rstest]
    fn test_spread_price_allocator_selects_best_fixed_pair() {
        let legs = [
            Leg::new(2, "100.00", "100.00", "0.01"),
            Leg::new(5, "50.00", "50.00", "0.01"),
            Leg::new(-3, "80.00", "80.00", "0.01"),
        ];

        assert_eq!(
            execute(&legs, "210.01").unwrap(),
            [
                Price::from("99.99"),
                Price::from("50.00"),
                Price::from("79.99")
            ]
        );
    }

    #[rstest]
    fn test_spread_price_allocator_large_quadratic_intermediates() {
        let legs = [
            Leg::new(18_000_000_000, "1.00", "1.00", "1.00"),
            Leg::new(-17_999_999_999, "1.00", "1.00", "1.00"),
        ];

        let step = 18_000_000_000_i128;
        let tick = 1_000_000_000_i128;
        assert_eq!((step * step).checked_mul(tick * tick), None);
        assert_eq!(
            execute(&legs, "2.000000000").unwrap(),
            [Price::from("2.00"), Price::from("2.00")]
        );
    }

    #[rstest]
    fn test_spread_price_allocator_rejects_grid_intermediate_overflow() {
        let ratios = [i64::MAX, -(i64::MAX - 1)];
        let prices = [Price::from("0.999999999"); 2];
        let quantity = Quantity::from("0.000000001");
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache_fractional_legs(&cache, &ratios, &prices, quantity);
        let mut leg = cache
            .borrow()
            .instrument(&InstrumentId::from("L1.SIM"))
            .unwrap()
            .clone();

        let InstrumentAny::CryptoFuture(instrument) = &mut leg else {
            panic!("Expected a crypto future");
        };

        instrument.price_increment = Price::from("0.000000003");
        cache.borrow_mut().add_instrument(leg).unwrap();

        let error = execute_prepared(cache, &fractional_spread(&ratios), quantity, "1.999999998")
            .unwrap_err();

        assert_eq!(
            exact_weighted_units(&[Price::from("1.999999998"); 2], &ratios),
            1_999_999_998
        );
        assert_eq!(
            error.to_string(),
            "Spread execution price 1.999999998 cannot be allocated exactly on leg price grids"
        );
    }

    #[rstest]
    #[case::within_tier("ALLOC_GAP", &[(0.01, 3.0, 0.01), (3.0, 10.0, 0.05)], ["3.45", "3.55", "1.19", "1.21"], "1.11", ["3.55", "1.22"], 2)]
    #[case::cross_tier("ALLOC_CROSS", &[(0.05, 3.0, 0.05), (3.0, 10.0, 0.10)], ["3.20", "3.20", "1.00", "1.00"], "1.05", ["2.95", "0.95"], 2)]
    #[case::native_precision("ALLOC_PRECISION", &[(0.01, 3.0, 0.01), (3.0, 10.0, 0.05)], ["3.45", "3.55", "1.19", "1.21"], "1.11", ["3.55", "1.22"], 4)]
    fn test_spread_price_allocator_variable_pair(
        #[case] name: &'static str,
        #[case] tiers: &[(f64, f64, f64)],
        #[case] quotes: [&str; 4],
        #[case] target: &str,
        #[case] expected: [&str; 2],
        #[case] precision: u8,
    ) {
        register_tick_scheme(
            name,
            TickScheme::Tiered(TieredTickScheme::new(tiers, precision, 1000).unwrap()),
        )
        .unwrap();

        let mut legs = [
            Leg::new(1, quotes[0], quotes[1], "0.01"),
            Leg::new(-2, quotes[2], quotes[3], "0.01"),
        ];

        for leg in &mut legs {
            leg.scheme = Some(name);
        }

        let prices = execute(&legs, target).unwrap();
        assert_eq!(prices, expected.map(Price::from));
        assert_eq!([prices[0].precision, prices[1].precision], [2, 2]);
    }

    #[rstest]
    fn test_spread_price_allocator_accepts_unrepresentable_references() {
        let mut legs = [
            Leg::new(1, "2000", "2001", "1"),
            Leg::new(-1, "1200", "1201", "1"),
        ];

        // The quotes put the leg references at 2000.5 and 1200.5
        for leg in &mut legs {
            leg.scheme = Some("TOPIX100");
        }

        assert_eq!(
            execute(&legs, "800").unwrap(),
            [Price::from("2000"), Price::from("1200")]
        );
    }

    #[rstest]
    fn test_spread_price_allocator_keeps_representable_adjacent_tick() {
        let scheme = TieredTickScheme::new(&[(10.0, 11.0, 0.5), (12.0, 14.0, 1.0)], 1, 10).unwrap();
        register_tick_scheme("ALLOC_ADJACENT_TICK", TickScheme::Tiered(scheme)).unwrap();

        let mut legs = [
            Leg::new(1, "10", "12", "1"),
            Leg::new(9, "20", "22", "1"),
            Leg::new(-6, "30", "31", "1"),
        ];

        // The reference is near 10.6, between 10.5 and 12, and the leg cannot represent 10.5
        legs[0].scheme = Some("ALLOC_ADJACENT_TICK");

        assert_eq!(
            execute(&legs, "12").unwrap(),
            [Price::from("12"), Price::from("20"), Price::from("30")]
        );
    }

    #[rstest]
    fn test_spread_price_allocator_searches_past_unrepresentable_ticks() {
        let mut legs = [
            Leg::new(2, "2000", "2000", "1"),
            Leg::new(-3, "1200", "1200", "1"),
        ];

        // The nearest ticks are 1999.5 and 2000.5, which the leg's precision cannot represent
        legs[0].scheme = Some("TOPIX100");

        assert_eq!(
            execute(&legs, "401").unwrap(),
            [Price::from("1999"), Price::from("1199")]
        );
    }

    #[rstest]
    #[case::fractional_target(1, -1, "0.05", "0.1", Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME))]
    #[case::ratio(2, -2, "0.10", "0.1", Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME))]
    #[case::mixed(1, -1, "0.05", "0.50", None)]
    fn test_spread_price_allocator_rejects_target_outside_variable_grid(
        #[case] left_ratio: i64,
        #[case] right_ratio: i64,
        #[case] target: &str,
        #[case] right_tick: &str,
        #[case] right_scheme: Option<&'static str>,
    ) {
        let mut legs = [
            Leg::new(left_ratio, "3000.0", "3000.0", "0.1"),
            Leg::new(right_ratio, "3000.0", "3000.0", right_tick),
        ];

        legs[0].scheme = Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME);
        legs[1].scheme = right_scheme;

        assert_eq!(
            execute(&legs, target).unwrap_err().to_string(),
            format!(
                "Spread execution price {target} cannot be allocated exactly on leg price grids"
            )
        );
    }

    #[rstest]
    #[case::integer_band("10000.10", "0.50", None)]
    #[case::mixed_bands("9999.60", "0.25", None)]
    #[case::nearby("10000.50", "0.30", Some(["11001.0", "1000.50"]))]
    fn test_spread_price_allocator_with_significant_figures_and_fixed_tick(
        #[case] target: &str,
        #[case] fixed_tick: &str,
        #[case] expected: Option<[&str; 2]>,
    ) {
        let mut legs = [
            Leg::new(1, "11000.0", "11000.0", "0.1"),
            Leg::new(-1, "1000.00", "1000.00", fixed_tick),
        ];

        legs[0].scheme = Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME);
        legs[1].min = Some(Price::from(fixed_tick));

        let result = execute(&legs, target);

        if let Some(expected) = expected {
            assert_eq!(result.unwrap(), expected.map(Price::from));
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Spread execution price {target} cannot be allocated exactly on leg price grids"
                )
            );
        }
    }

    #[rstest]
    #[case::impossible("20000.37")]
    #[case::distant("-20.50")]
    fn test_spread_price_allocator_limits_significant_figures_search(#[case] target: &str) {
        let mut legs = [
            Leg::new(1, "110000.00", "110000.00", "0.01"),
            Leg::new(-1, "110000.0", "110000.0", "0.1"),
        ];

        for leg in &mut legs {
            leg.scheme = Some(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME);
        }

        assert_eq!(
            execute(&legs, target).unwrap_err().to_string(),
            format!(
                "Spread execution price {target} cannot be allocated exactly on leg price grids"
            )
        );
    }

    #[rstest]
    fn test_spread_price_allocator_finite_ladder_without_solution() {
        register_tick_scheme(
            "ALLOC_NO_SOLUTION",
            TickScheme::Tiered(TieredTickScheme::new(&[(0.02, 0.66, 0.02)], 2, 32).unwrap()),
        )
        .unwrap();

        let mut legs = [
            Leg::new(1, "0.32", "0.32", "0.02"),
            Leg::new(-1, "0.32", "0.32", "0.02"),
        ];

        for leg in &mut legs {
            leg.scheme = Some("ALLOC_NO_SOLUTION");
        }

        assert_eq!(
            execute(&legs, "0.01").unwrap_err().to_string(),
            "Spread execution price 0.01 cannot be allocated exactly on leg price grids"
        );
    }

    #[rstest]
    #[case::fixed(None)]
    #[case::variable(Some("ALLOC_ORACLE"))]
    fn test_spread_price_allocator_matches_tiny_grid_oracle(#[case] scheme: Option<&'static str>) {
        if let Some(name) = scheme {
            register_tick_scheme(
                name,
                TickScheme::Tiered(TieredTickScheme::new(&[(0.02, 0.62, 0.02)], 2, 30).unwrap()),
            )
            .unwrap();
        }

        let mut legs = [
            Leg::new(2, "0.30", "0.30", "0.02"),
            Leg::new(-3, "0.20", "0.20", "0.02"),
        ];

        for leg in &mut legs {
            leg.scheme = scheme;
            leg.min = Some(Price::from("0.02"));
            leg.max = Some(Price::from("0.60"));
        }

        for target in ["0.02", "0.10", "0.14", "0.22", "0.26", "0.34"] {
            assert_tiny_grid_objective(&legs, target);
        }
    }

    #[rstest]
    #[case::upper(1)]
    #[case::lower(-1)]
    fn test_spread_price_allocator_implicit_domain_bounds(#[case] sign: i64) {
        let sign = Decimal::from(sign);
        let boundary = Price::max(0).as_decimal() * sign;
        let reference = (dec!(999999) * sign).to_string();

        let legs = [
            Leg::new(1, &boundary.to_string(), &boundary.to_string(), "2"),
            Leg::new(-1, &reference, &reference, "3"),
        ];

        let target = boundary - dec!(499996) * sign;

        let expected = [
            Price::from_decimal_dp(boundary - dec!(4) * sign, 0).unwrap(),
            Price::from_decimal_dp(dec!(499992) * sign, 0).unwrap(),
        ];

        assert_eq!(execute(&legs, &target.to_string()).unwrap(), expected);
    }

    #[rstest]
    fn test_spread_price_allocator_checks_exact_large_ratio_sum() {
        let ratios = [7_540_113_804_746_346_429, -4_660_046_610_375_530_309, 1];

        let prices = [
            Price::from("2880067194.370816120"),
            Price::from("4660046610.375530309"),
            Price::from("1.000000000"),
        ];

        let quantity = Quantity::from("0.000000001");
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache_fractional_legs(&cache, &ratios, &prices, quantity);
        let spread = fractional_spread(&ratios);
        assert_eq!(spread.try_normalize_qty(quantity).unwrap(), quantity);
        let allocated = execute_prepared(cache, &spread, quantity, "1.000000000").unwrap();

        assert_eq!(exact_weighted_units(&prices, &ratios), 999_999_999);
        assert_eq!(
            allocated,
            [prices[0], prices[1], Price::from("1.000000001")]
        );
        assert_eq!(exact_weighted_units(&allocated, &ratios), 1_000_000_000);
    }

    #[rstest]
    fn test_spread_price_allocator_preserves_highest_anchor_with_large_ratios() {
        let ratios = [7_540_113_804_746_346_429, -4_660_046_610_375_530_309, 1, 2];

        let prices = [
            Price::from("2880067194.370816120"),
            Price::from("4660046610.375530309"),
            Price::from("5000000000.000000000"),
            Price::from("100.000000000"),
        ];

        let quantity = Quantity::from("0.000000001");
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache_fractional_legs(&cache, &ratios, &prices, quantity);
        let allocated = execute_prepared(
            cache,
            &fractional_spread(&ratios),
            quantity,
            "5000000200.000000009",
        )
        .unwrap();
        assert_eq!(
            allocated,
            [
                prices[0],
                prices[1],
                Price::from("5000000000.000000010"),
                prices[3]
            ]
        );
    }

    #[rstest]
    fn test_spread_price_allocator_mixed_precision() {
        let legs = [
            Leg::new(1, "1.0", "1.0", "0.1"),
            Leg::new(-1, "0.50", "0.50", "0.01"),
        ];

        let prices = execute(&legs, "0.50").unwrap();
        assert_eq!(prices, [Price::from("1.0"), Price::from("0.50")]);
        assert_eq!(
            prices
                .iter()
                .map(|price| price.precision)
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[cfg(feature = "high-precision")]
    #[rstest]
    fn test_spread_price_allocator_rejects_inexact_decimal_target() {
        let legs = [
            Leg::new(1, "8000000000001.0", "8000000000001.0", "1.0"),
            Leg::new(-1, "1.0", "1.0", "1.0"),
        ];

        let target = "8000000000000.0000000000000001";
        assert_eq!(
            execute(&legs, target).unwrap_err().to_string(),
            format!("Spread execution price {target} cannot use exact Decimal arithmetic")
        );
    }

    fn assert_tiny_grid_objective(legs: &[Leg], target: &str) {
        let target = Price::from(target).as_decimal();
        let prices = execute(legs, &target.to_string()).unwrap();
        let actual = prices[0].as_decimal() * dec!(2) - prices[1].as_decimal() * dec!(3);
        let objective = square(prices[0].as_decimal() - dec!(0.30))
            + square(prices[1].as_decimal() - dec!(0.20));

        let minimum = (1..=30)
            .flat_map(|left| {
                (1..=30).map(move |right| (Decimal::new(left * 2, 2), Decimal::new(right * 2, 2)))
            })
            .filter(|(left, right)| *left * dec!(2) - *right * dec!(3) == target)
            .map(|(left, right)| square(left - dec!(0.30)) + square(right - dec!(0.20)))
            .min()
            .unwrap();

        assert_eq!(actual, target);
        assert_eq!(objective, minimum);
    }

    fn execute(legs: &[Leg], target: &str) -> anyhow::Result<Vec<Price>> {
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut spread = futures_spread_es();
        spread.id = spread_id(legs.iter().map(|leg| leg.ratio));
        spread.raw_symbol = Symbol::from("SPREAD");
        let target_price = Price::from(target);
        spread.price_precision = target_price.precision;
        spread.price_increment = Price::from_decimal_dp(
            Decimal::new(1, u32::from(target_price.precision)),
            target_price.precision,
        )?;
        cache_legs(&cache, legs)?;
        let instrument = InstrumentAny::FuturesSpread(spread);

        execute_prepared(cache, &instrument, Quantity::from(1), target)
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Fixture validity and unexpected events must fail independently of expected execution errors"
    )]
    fn execute_prepared(
        cache: Rc<RefCell<Cache>>,
        instrument: &InstrumentAny,
        quantity: Quantity,
        target: &str,
    ) -> anyhow::Result<Vec<Price>> {
        assert_eq!(instrument.try_normalize_qty(quantity).unwrap(), quantity);
        assert_eq!(
            instrument.try_normalize_price(Price::from(target)).unwrap(),
            Price::from(target)
        );
        let mut state = margin_account_state();
        state.account_id = AccountId::from("ACCOUNT-001");
        cache
            .borrow_mut()
            .add_account(MarginAccount::new(state, false).into())?;

        let mut engine = OrderMatchingEngine::new(
            instrument.clone(),
            1,
            FillModelHandle::default(),
            FeeModelAny::Fixed(FixedFeeModel::new(Money::from("0 USD"), Some(false))?).into(),
            BookType::L1_MBP,
            OmsType::Netting,
            AccountType::Margin,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache,
            OrderMatchingEngineConfig::default(),
        );

        let events = Rc::new(RefCell::new(Vec::new()));
        let saved = events.clone();
        engine.set_event_handler(Rc::new(move |event| saved.borrow_mut().push(event)));
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(quantity)
            .submit(true)
            .build();
        let prepared = engine.prepare_spread_leg_fills(
            &order,
            quantity,
            Price::from(target),
            LiquiditySide::Taker,
            Quantity::from(0),
        )?;
        engine.dispatch_spread_leg_fills(
            &order,
            VenueOrderId::from("ALLOC"),
            prepared,
            LiquiditySide::Taker,
        );

        let prices = events
            .borrow()
            .iter()
            .map(|event| match event {
                OrderEventAny::Filled(fill) => fill.last_px,
                other => panic!("Unexpected allocator event {other:?}"),
            })
            .collect();

        Ok(prices)
    }

    fn cache_legs(cache: &Rc<RefCell<Cache>>, legs: &[Leg]) -> anyhow::Result<()> {
        for (index, leg) in legs.iter().enumerate() {
            let mut instrument = futures_contract_es(None, None);
            instrument.id = InstrumentId::from(format!("L{index}.SIM"));
            instrument.raw_symbol = Symbol::from(format!("L{index}"));
            instrument.price_precision = leg.tick.precision;
            instrument.price_increment = leg.tick;
            instrument.min_price = leg.min;
            instrument.max_price = leg.max;
            instrument.tick_scheme = leg.scheme.map(Ustr::from);
            let id = instrument.id;
            cache
                .borrow_mut()
                .add_instrument(InstrumentAny::FuturesContract(instrument))?;
            cache.borrow_mut().add_quote(QuoteTick::new(
                id,
                leg.bid,
                leg.ask,
                Quantity::from(100),
                Quantity::from(100),
                UnixNanos::default(),
                UnixNanos::default(),
            ))?;
        }

        Ok(())
    }

    fn cache_fractional_legs(
        cache: &Rc<RefCell<Cache>>,
        ratios: &[i64],
        prices: &[Price],
        quantity: Quantity,
    ) {
        for index in 0..ratios.len() {
            let id = InstrumentId::from(format!("L{index}.SIM"));
            let instrument = CryptoFuture::builder()
                .instrument_id(id)
                .raw_symbol(Symbol::from(format!("L{index}")))
                .underlying(Currency::BTC())
                .quote_currency(Currency::USDT())
                .settlement_currency(Currency::USDT())
                .is_inverse(false)
                .activation_ns(0.into())
                .expiration_ns(100000000000.into())
                .price_precision(9)
                .size_precision(9)
                .price_increment(Price::from("0.000000001"))
                .size_increment(quantity)
                .ts_event(0.into())
                .ts_init(0.into())
                .build()
                .unwrap();
            let leg_quantity = Quantity::from_decimal_dp(
                quantity.as_decimal() * Decimal::from(ratios[index].unsigned_abs()),
                9,
            )
            .unwrap();
            assert_eq!(
                instrument.try_normalize_qty(leg_quantity).unwrap(),
                leg_quantity
            );
            assert_eq!(
                instrument.try_normalize_price(prices[index]).unwrap(),
                prices[index]
            );
            cache
                .borrow_mut()
                .add_instrument(InstrumentAny::CryptoFuture(instrument))
                .unwrap();
            cache
                .borrow_mut()
                .add_quote(QuoteTick::new(
                    id,
                    prices[index],
                    prices[index],
                    leg_quantity,
                    leg_quantity,
                    0.into(),
                    0.into(),
                ))
                .unwrap();
        }
    }

    fn fractional_spread(ratios: &[i64]) -> InstrumentAny {
        InstrumentAny::CryptoFuturesSpread(
            CryptoFuturesSpread::builder()
                .instrument_id(spread_id(ratios.iter().copied()))
                .raw_symbol(Symbol::from("SPREAD"))
                .underlying(Currency::BTC())
                .quote_currency(Currency::USDT())
                .settlement_currency(Currency::USDT())
                .is_inverse(false)
                .strategy_type(Ustr::from("SPREAD"))
                .activation_ns(0.into())
                .expiration_ns(100000000000.into())
                .price_precision(9)
                .size_precision(9)
                .price_increment(Price::from("0.000000001"))
                .size_increment(Quantity::from("0.000000001"))
                .ts_event(0.into())
                .ts_init(0.into())
                .build()
                .unwrap(),
        )
    }

    fn spread_id(ratios: impl IntoIterator<Item = i64>) -> InstrumentId {
        let symbols = ratios
            .into_iter()
            .enumerate()
            .map(|(index, ratio)| {
                if ratio > 0 {
                    format!("({ratio})L{index}")
                } else {
                    format!("(({}))L{index}", ratio.unsigned_abs())
                }
            })
            .collect::<Vec<_>>()
            .join("___");

        InstrumentId::from(format!("{symbols}.SIM"))
    }

    fn exact_weighted_units(prices: &[Price], ratios: &[i64]) -> i128 {
        prices
            .iter()
            .zip(ratios)
            .fold(0_i128, |sum, (price, ratio)| {
                let value = price.as_decimal();
                assert_eq!(value.scale(), 9);
                sum.checked_add(value.mantissa().checked_mul(i128::from(*ratio)).unwrap())
                    .unwrap()
            })
    }

    fn square(value: Decimal) -> Decimal {
        value * value
    }
}
