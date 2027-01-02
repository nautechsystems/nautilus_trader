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

use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
};

use ahash::AHashSet;
use indexmap::IndexMap;
use log::{Level, LevelFilter, Log, Metadata, Record};
use nautilus_core::{DurationNanos, UnixNanos, correctness::CorrectnessError};
use parking_lot::{Mutex, MutexGuard};
use rstest::{fixture, rstest};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use crate::{
    data::{
        OrderBookDelta, OrderBookDeltas, QuoteTick, TradeTick,
        depth::OrderBookDepth,
        order::{BookOrder, NULL_ORDER},
        stubs::*,
    },
    enums::{
        AggressorSide, BookAction, BookType, OrderSide, OrderStatus, OrderType, RecordFlag,
        TimeInForce, TriggerType,
    },
    identifiers::{ClientOrderId, InstrumentId, TradeId, TraderId, VenueOrderId},
    orderbook::{
        BookIntegrityError, BookLevel, BookPrice, BookViewError, InvalidBookOperation, OrderBook,
        OwnBookError, OwnBookOrder,
        analysis::{book_check_integrity, get_levels_for_price},
        ladder::BookLadder,
        own::{OwnBookLadder, OwnBookLevel, OwnOrderBook, should_handle_own_book_order},
    },
    orders::builder::OrderTestBuilder,
    stubs::TestDefault,
    types::{
        Price, Quantity,
        fixed::FIXED_PRECISION,
        price::ERROR_PRICE,
        quantity::{QUANTITY_RAW_MAX, QuantityRaw},
    },
};

#[rstest]
#[case::valid_book(
    BookType::L2_MBP,
    vec![
        (Some(OrderSide::Buy), "99.00", 100, 1001),
        (Some(OrderSide::Sell), "101.00", 100, 2001),
    ],
    Ok(())
)]
#[case::crossed_book(
    BookType::L2_MBP,
    vec![
        (Some(OrderSide::Buy), "101.00", 100, 1001),
        (Some(OrderSide::Sell), "99.00", 100, 2001),
    ],
    Err(BookIntegrityError::OrdersCrossed(
        BookPrice::new(Price::from("101.00"), OrderSide::Buy),
        BookPrice::new(Price::from("99.00"), OrderSide::Sell),
    ))
)]
#[case::l1_ghost_levels_handled(
    BookType::L1_MBP,
    vec![
        (Some(OrderSide::Buy), "99.00", 100, 1001),
        (Some(OrderSide::Buy), "98.00", 100, 1002),
    ],
    // With L1 ghost levels fix, adding two L1 orders at different prices
    // properly removes the old level, leaving only 1 level (valid state)
    Ok(())
)]
fn test_book_integrity_cases(
    #[case] book_type: BookType,
    #[case] orders: Vec<(Option<OrderSide>, &str, i64, u64)>,
    #[case] expected: Result<(), BookIntegrityError>,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, book_type);

    for (side, price, size, id) in orders {
        let order = BookOrder::new(side, Price::from(price), Quantity::from(size), id);
        book.add(order, 0, id, id.into());
    }

    assert_eq!(book_check_integrity(&book), expected);
}

#[rstest]
fn test_book_integrity_price_boundaries() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let min_bid = BookOrder::new(OrderSide::Buy, Price::min(2), Quantity::from(100), 1);
    let max_ask = BookOrder::new(OrderSide::Sell, Price::max(2), Quantity::from(100), 2);

    book.add(min_bid, 0, 1, 1.into());
    book.add(max_ask, 0, 2, 2.into());

    assert!(book_check_integrity(&book).is_ok());
}

#[rstest]
#[case::small_quantity(100)]
#[case::medium_quantity(1000)]
#[case::large_quantity(1_000_000)]
fn test_book_integrity_quantity_sizes(#[case] quantity: i64) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(quantity),
        1,
    );

    book.add(bid, 0, 1, 1.into());

    assert!(book_check_integrity(&book).is_ok());
    assert_eq!(book.best_bid_size().unwrap().as_f64() as i64, quantity);
}

#[rstest]
#[case::bid(OrderSide::Buy)]
#[case::ask(OrderSide::Sell)]
fn test_book_integrity_l1_rejects_multiple_levels(#[case] side: OrderSide) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);
    let ladder = match side {
        OrderSide::Buy => &mut book.bids,
        OrderSide::Sell => &mut book.asks,
    };

    for (order_id, price) in [(1, "100.00"), (2, "101.00")] {
        let order = BookOrder::new(side, Price::from(price), Quantity::from(10), order_id);
        ladder
            .levels
            .insert(order.to_book_price(), BookLevel::from_order(order));
    }

    assert_eq!(
        book_check_integrity(&book),
        Err(BookIntegrityError::TooManyLevels(side, 2))
    );
}

#[rstest]
#[case::bid(OrderSide::Buy)]
#[case::ask(OrderSide::Sell)]
fn test_book_integrity_l2_rejects_multiple_orders_at_level(#[case] side: OrderSide) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let first = BookOrder::new(side, Price::from("100.00"), Quantity::from(10), 1);
    let second = BookOrder::new(side, Price::from("100.00"), Quantity::from(20), 2);
    let mut level = BookLevel::from_order(first);
    level.add(second);
    match side {
        OrderSide::Buy => book.bids.levels.insert(level.price, level),
        OrderSide::Sell => book.asks.levels.insert(level.price, level),
    };

    assert_eq!(
        book_check_integrity(&book),
        Err(BookIntegrityError::TooManyOrders(side, 2))
    );
}

#[rstest]
fn test_book_display() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);
    assert_eq!(
        book.to_string(),
        "OrderBook(instrument_id=ETHUSDT-PERP.BINANCE, book_type=L2_MBP, update_count=0)"
    );
}

#[rstest]
fn test_book_equality_uses_instrument_and_book_type() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let bid = BookOrder::new(OrderSide::Buy, Price::from("100.00"), Quantity::from(10), 1);
    book.add(bid, 0, 1, 1.into());

    assert_eq!(book, OrderBook::new(instrument_id, BookType::L2_MBP));
    assert_ne!(book, OrderBook::new(instrument_id, BookType::L3_MBO));
    assert_ne!(
        book,
        OrderBook::new(InstrumentId::from("MSFT.XNAS"), BookType::L2_MBP)
    );
}

#[rstest]
fn test_book_empty_state() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    assert_eq!(book.best_bid_price(), None);
    assert_eq!(book.best_ask_price(), None);
    assert_eq!(book.best_bid_size(), None);
    assert_eq!(book.best_ask_size(), None);
    assert!(!book.has_bid());
    assert!(!book.has_ask());
}

#[rstest]
fn test_book_single_bid_state() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        1,
    );

    book.add(order1, 0, 1, 100.into());

    assert_eq!(book.best_bid_price(), Some(Price::from("1.000")));
    assert_eq!(book.best_bid_size(), Some(Quantity::from("1.0")));
    assert!(book.has_bid());
}

#[rstest]
fn test_book_single_ask_state() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let order = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("2.0"),
        2,
    );

    book.add(order, 0, 2, 200.into());

    assert_eq!(book.best_ask_price(), Some(Price::from("2.000")));
    assert_eq!(book.best_ask_size(), Some(Quantity::from("2.0")));
    assert!(book.has_ask());
}

#[rstest]
fn test_book_empty_book_spread() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L3_MBO);
    assert_eq!(book.spread(), None);
}

#[rstest]
fn test_book_spread_with_orders() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        1,
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("2.0"),
        2,
    );

    book.add(bid1, 0, 1, 100.into());
    book.add(ask1, 0, 2, 200.into());

    assert_eq!(book.spread(), Some(1.0));
}

#[rstest]
fn test_book_empty_book_midpoint() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);
    assert_eq!(book.midpoint(), None);
}

#[rstest]
fn test_book_midpoint_with_orders() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        1,
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("2.0"),
        2,
    );

    book.add(bid1, 0, 1, 100.into());
    book.add(ask1, 0, 2, 200.into());

    assert_eq!(book.midpoint(), Some(1.5));
}

#[rstest]
fn test_book_get_avg_px_for_quantity_no_market() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let qty = Quantity::from(1);

    assert_eq!(book.get_avg_px_for_quantity(qty, OrderSide::Buy), 0.0);
    assert_eq!(book.get_avg_px_for_quantity(qty, OrderSide::Sell), 0.0);
}

#[rstest]
fn test_book_get_quantity_for_price_no_market() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let price = Price::from("1.0");

    assert_eq!(book.get_quantity_for_price(price, OrderSide::Buy), 0.0);
    assert_eq!(book.get_quantity_for_price(price, OrderSide::Sell), 0.0);
}

#[rstest]
fn test_book_get_avg_px_for_quantity() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.010"),
        Quantity::from("2.0"),
        0, // order_id not applicable
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("1.0"),
        0, // order_id not applicable
    );

    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        0, // order_id not applicable
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("0.990"),
        Quantity::from("2.0"),
        0, // order_id not applicable
    );

    book.add(bid1, 0, 1, 2.into());
    book.add(bid2, 0, 1, 2.into());
    book.add(ask1, 0, 1, 2.into());
    book.add(ask2, 0, 1, 2.into());

    let qty = Quantity::from("1.5");

    assert_eq!(
        book.get_avg_px_for_quantity(qty, OrderSide::Buy),
        2.003_333_333_333_333_4
    );
    assert_eq!(
        book.get_avg_px_for_quantity(qty, OrderSide::Sell),
        0.996_666_666_666_666_7
    );
}

#[rstest]
fn test_book_get_avg_px_for_quantity_exact_accumulation() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let size = Quantity::from_raw(1, FIXED_PRECISION);

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("9007199253.999000000"),
        size,
        1,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("9007199253.999000001"),
        size,
        2,
    );

    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());

    let result =
        book.get_avg_px_for_quantity(Quantity::from_raw(2, FIXED_PRECISION), OrderSide::Buy);

    assert_eq!(result.to_bits(), 4_756_019_973_358_353_908);
}

#[cfg(feature = "high-precision")]
#[rstest]
fn test_book_get_avg_px_for_quantity_max_raw_size() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let size = Quantity::from_raw(QUANTITY_RAW_MAX, FIXED_PRECISION);
    let ask = BookOrder::new(OrderSide::Sell, Price::from("1.0"), size, 1);
    book.add(ask, 0, 1, 1.into());

    let result = book.get_avg_px_for_quantity(size, OrderSide::Buy);

    assert_eq!(result, 1.0);
}

#[rstest]
fn test_book_get_quantity_for_price() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask3 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.011"),
        Quantity::from("3.0"),
        0, // order_id not applicable
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.010"),
        Quantity::from("2.0"),
        0, // order_id not applicable
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("1.0"),
        0, // order_id not applicable
    );

    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        0, // order_id not applicable
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("0.990"),
        Quantity::from("2.0"),
        0, // order_id not applicable
    );

    let bid3 = BookOrder::new(
        OrderSide::Buy,
        Price::from("0.989"),
        Quantity::from("3.0"),
        0, // order_id not applicable
    );

    book.add(bid1, 0, 0, 1.into());
    book.add(bid2, 0, 1, 2.into());
    book.add(bid3, 0, 2, 3.into());
    book.add(ask1, 0, 3, 4.into());
    book.add(ask2, 0, 4, 5.into());
    book.add(ask3, 0, 5, 6.into());

    assert_eq!(
        book.get_quantity_for_price(Price::from("2.010"), OrderSide::Buy),
        3.0
    );
    assert_eq!(
        book.get_quantity_for_price(Price::from("0.990"), OrderSide::Sell),
        3.0
    );
}

#[rstest]
fn test_book_get_quantity_at_level_empty_book() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let price = Price::from("1.0");

    assert_eq!(
        book.get_quantity_at_level(price, OrderSide::Buy, 1),
        Quantity::zero(1)
    );
    assert_eq!(
        book.get_quantity_at_level(price, OrderSide::Sell, 1),
        Quantity::zero(1)
    );
}

#[rstest]
fn test_book_get_quantity_at_level_single_level() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("100.0"),
        1,
    );

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("50.0"),
        2,
    );

    book.add(ask, 0, 1, 1.into());
    book.add(bid, 0, 2, 2.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.000"), OrderSide::Buy, 1),
        Quantity::from("100.0")
    );
    assert_eq!(
        book.get_quantity_at_level(Price::from("1.000"), OrderSide::Sell, 1),
        Quantity::from("50.0")
    );
}

#[rstest]
fn test_book_get_quantity_at_level_multiple_levels() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("100.0"),
        1,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.010"),
        Quantity::from("200.0"),
        2,
    );

    let ask3 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.020"),
        Quantity::from("300.0"),
        3,
    );

    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("50.0"),
        4,
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("0.990"),
        Quantity::from("75.0"),
        5,
    );

    let bid3 = BookOrder::new(
        OrderSide::Buy,
        Price::from("0.980"),
        Quantity::from("125.0"),
        6,
    );

    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());
    book.add(ask3, 0, 3, 3.into());
    book.add(bid1, 0, 4, 4.into());
    book.add(bid2, 0, 5, 5.into());
    book.add(bid3, 0, 6, 6.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.000"), OrderSide::Buy, 1),
        Quantity::from("100.0")
    );
    assert_eq!(
        book.get_quantity_at_level(Price::from("2.010"), OrderSide::Buy, 1),
        Quantity::from("200.0")
    );
    assert_eq!(
        book.get_quantity_at_level(Price::from("2.020"), OrderSide::Buy, 1),
        Quantity::from("300.0")
    );

    assert_eq!(
        book.get_quantity_at_level(Price::from("1.000"), OrderSide::Sell, 1),
        Quantity::from("50.0")
    );
    assert_eq!(
        book.get_quantity_at_level(Price::from("0.990"), OrderSide::Sell, 1),
        Quantity::from("75.0")
    );
    assert_eq!(
        book.get_quantity_at_level(Price::from("0.980"), OrderSide::Sell, 1),
        Quantity::from("125.0")
    );
}

#[rstest]
fn test_book_get_quantity_at_level_nonexistent_price() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("100.0"),
        1,
    );

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("50.0"),
        2,
    );

    book.add(ask, 0, 1, 1.into());
    book.add(bid, 0, 2, 2.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.005"), OrderSide::Buy, 1),
        Quantity::zero(1)
    );
    assert_eq!(
        book.get_quantity_at_level(Price::from("0.995"), OrderSide::Sell, 1),
        Quantity::zero(1)
    );
}

#[rstest]
fn test_book_get_quantity_at_level_vs_cumulative() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("100.0"),
        1,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.010"),
        Quantity::from("200.0"),
        2,
    );

    let ask3 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.020"),
        Quantity::from("300.0"),
        3,
    );

    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());
    book.add(ask3, 0, 3, 3.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.010"), OrderSide::Buy, 1),
        Quantity::from("200.0")
    );

    // Cumulative: 100 + 200 = 300
    assert_eq!(
        book.get_quantity_for_price(Price::from("2.010"), OrderSide::Buy),
        300.0
    );
}

#[rstest]
fn test_book_get_quantity_at_level_after_update() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("100.0"),
        1,
    );

    book.add(ask, 0, 1, 1.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.000"), OrderSide::Buy, 1),
        Quantity::from("100.0")
    );

    let ask_updated = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("150.0"),
        1,
    );

    book.update(ask_updated, 0, 2, 2.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.000"), OrderSide::Buy, 1),
        Quantity::from("150.0")
    );
}

#[rstest]
fn test_book_get_quantity_at_level_after_delete() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("100.0"),
        1,
    );

    book.add(ask, 0, 1, 1.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.000"), OrderSide::Buy, 1),
        Quantity::from("100.0")
    );

    let ask_delete = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("0.0"),
        1,
    );

    book.delete(ask_delete, 0, 2, 2.into());

    assert_eq!(
        book.get_quantity_at_level(Price::from("2.000"), OrderSide::Buy, 1),
        Quantity::zero(1)
    );
}

#[rstest]
fn test_book_get_orders_at_level_fifo_and_side_convention() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("100.0"),
        1,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("200.0"),
        2,
    );

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("50.0"),
        3,
    );

    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());
    book.add(bid, 0, 3, 3.into());

    // BUY reads the asks, in FIFO insertion order
    let asks = book.get_orders_at_level(Price::from("2.000"), OrderSide::Buy);
    assert_eq!(asks, vec![ask1, ask2]);

    // SELL reads the bids
    let bids = book.get_orders_at_level(Price::from("1.000"), OrderSide::Sell);
    assert_eq!(bids, vec![bid]);

    // No level at this price
    let missing = book.get_orders_at_level(Price::from("1.500"), OrderSide::Buy);
    assert!(missing.is_empty());
}

#[rstest]
fn test_book_get_price_for_exposure_no_market() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let qty = Quantity::from(1);

    assert_eq!(
        book.get_avg_px_qty_for_exposure(qty, OrderSide::Buy),
        (0.0, 0.0, 0.0)
    );
    assert_eq!(
        book.get_avg_px_qty_for_exposure(qty, OrderSide::Sell),
        (0.0, 0.0, 0.0)
    );
}

#[rstest]
fn test_book_get_price_for_exposure(stub_depth10: OrderBookDepth) {
    let depth = stub_depth10;
    let instrument_id = InstrumentId::from("AAPL.XNAS"); // Must match stub_depth10's instrument_id
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    book.apply_depth(&depth).unwrap();

    let qty = Quantity::from(1);

    assert_eq!(
        book.get_avg_px_qty_for_exposure(qty, OrderSide::Buy),
        (100.0, 0.01, 100.0)
    );
    #[cfg(not(feature = "high-precision"))]
    let expected_sell = (99.0, 0.010_101_01, 99.0);
    #[cfg(feature = "high-precision")]
    let expected_sell = (99.000_000_000_000_01, 0.010_101_010_101_010_1, 99.0);

    assert_eq!(
        book.get_avg_px_qty_for_exposure(qty, OrderSide::Sell),
        expected_sell
    );
}

#[rstest]
fn test_book_get_avg_px_qty_for_exposure_spans_levels() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let ask1 = BookOrder::new(OrderSide::Sell, Price::from("100.00"), Quantity::from(1), 1);
    let ask2 = BookOrder::new(OrderSide::Sell, Price::from("200.00"), Quantity::from(1), 2);
    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());

    // 100 of exposure fills the first level, the remaining 100 buys 0.5 at 200
    let result = book.get_avg_px_qty_for_exposure(Quantity::from(200), OrderSide::Buy);

    assert_eq!(result, (200.0 / 1.5, 1.5, 200.0));
}

#[rstest]
fn test_get_levels_for_price_returns_crossed_levels() {
    let book = create_book_with_levels(
        &[],
        &[("100.00", 10, 1), ("101.00", 20, 2), ("102.00", 30, 3)],
    );

    let levels = get_levels_for_price(Price::from("101.00"), OrderSide::Buy, &book.asks.levels, 0);

    assert_eq!(
        levels,
        vec![
            (Price::from("100.00"), Quantity::from(10)),
            (Price::from("101.00"), Quantity::from(20)),
        ]
    );
}

#[rstest]
#[case::buy(
    OrderSide::Buy,
    "102.00",
    "4",
    vec![("101.00", "2"), ("102.00", "2")],
)]
#[case::sell(
    OrderSide::Sell,
    "98.00",
    "6",
    vec![("99.00", "4"), ("98.00", "2")],
)]
fn test_book_simulate_fills_routes_to_opposite_ladder(
    #[case] side: OrderSide,
    #[case] limit: &str,
    #[case] size: &str,
    #[case] expected: Vec<(&str, &str)>,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let resting = [
        (OrderSide::Buy, "99.00", "4", 1),
        (OrderSide::Buy, "98.00", "5", 2),
        (OrderSide::Sell, "101.00", "2", 3),
        (OrderSide::Sell, "102.00", "3", 4),
    ];

    for (resting_side, price, size, order_id) in resting {
        let order = BookOrder::new(
            resting_side,
            Price::from(price),
            Quantity::from(size),
            order_id,
        );

        book.add(order, 0, order_id, order_id.into());
    }

    let order = BookOrder::new(side, Price::from(limit), Quantity::from(size), 5);
    let fills = book.simulate_fills(&order);
    let expected = expected
        .into_iter()
        .map(|(price, size)| (Price::from(price), Quantity::from(size)))
        .collect::<Vec<_>>();

    assert_eq!(fills, expected);
}

#[rstest]
#[case::buy(OrderSide::Buy, OrderSide::Sell, "101.00", "102.00")]
#[case::sell(OrderSide::Sell, OrderSide::Buy, "99.00", "98.00")]
fn test_book_simulate_fills_caps_large_liquidity_to_remainder(
    #[case] order_side: OrderSide,
    #[case] resting_side: OrderSide,
    #[case] first_price: &str,
    #[case] second_price: &str,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    let maximum = Quantity::from_raw_checked(QUANTITY_RAW_MAX, 0).unwrap();

    let resting = [
        BookOrder::new(resting_side, Price::from(first_price), Quantity::from(1), 1),
        BookOrder::new(resting_side, Price::from(second_price), maximum, 2),
    ];

    for order in resting {
        book.add(order, 0, order.order_id, order.order_id.into());
    }

    let order = BookOrder::new(order_side, Price::from(second_price), Quantity::from(2), 3);
    let fills = book.simulate_fills(&order);
    let expected = vec![
        (Price::from(first_price), Quantity::from(1)),
        (Price::from(second_price), Quantity::from(1)),
    ];

    assert_eq!(fills, expected);
}

#[rstest]
fn test_book_apply_depth(stub_depth10: OrderBookDepth) {
    let depth = stub_depth10;
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    book.apply_depth(&depth).unwrap();

    assert_eq!(book.best_bid_price().unwrap(), Price::from("99.00"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("100.00"));
    assert_eq!(book.best_bid_size().unwrap(), Quantity::from("100.0"));
    assert_eq!(book.best_ask_size().unwrap(), Quantity::from("100.0"));
}

#[rstest]
#[case(0)]
#[case(RecordFlag::F_MBP as u8)]
#[case(RecordFlag::F_SNAPSHOT as u8)]
#[case(RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8)]
fn test_l1_book_apply_depth_keeps_best_of_descending_levels(#[case] flags: u8) {
    use crate::data::depth::DEPTH10_LEN;

    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let zero_bid = BookOrder::new(OrderSide::Buy, Price::from("0"), Quantity::zero(0), 0);
    let zero_ask = BookOrder::new(OrderSide::Sell, Price::from("0"), Quantity::zero(0), 0);
    let mut bids = [zero_bid; DEPTH10_LEN];
    let mut asks = [zero_ask; DEPTH10_LEN];

    for (i, price) in ["100.00", "99.00", "98.00"].iter().enumerate() {
        bids[i] = BookOrder::new(OrderSide::Buy, Price::from(*price), Quantity::from("10"), 0);
    }

    for (i, price) in ["102.00", "101.00", "103.00"].iter().enumerate() {
        asks[i] = BookOrder::new(
            OrderSide::Sell,
            Price::from(*price),
            Quantity::from("10"),
            0,
        );
    }

    let depth = OrderBookDepth::new(
        instrument_id,
        bids,
        asks,
        [0; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        flags,
        1,
        0.into(),
        0.into(),
    );

    book.apply_depth(&depth).unwrap();

    assert_eq!(book.update_count, 1);
    assert_eq!(book.asks(None).count(), 1);
    assert_eq!(book.best_bid_price().unwrap(), Price::from("100.00"));
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.best_ask_price().unwrap(), Price::from("101.00"));
}

#[rstest]
fn test_l1_book_apply_depth_skips_padding_levels() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let mut depth = OrderBookDepth::new(
        instrument_id,
        [BookOrder::new(
            OrderSide::Buy,
            Price::from("100.00"),
            Quantity::from("10"),
            0,
        )],
        [BookOrder::new(
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from("10"),
            0,
        )],
        [1],
        [1],
        RecordFlag::F_SNAPSHOT as u8,
        1,
        0.into(),
        0.into(),
    );

    // `OrderBookDepth::new` drops padding, so append it afterwards to reach the book's own guard
    depth.bids.push(BookOrder::new(
        OrderSide::Buy,
        Price::from("99.00"),
        Quantity::zero(2),
        0,
    ));
    depth.asks.push(BookOrder::new(
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::zero(2),
        0,
    ));

    book.apply_depth(&depth).unwrap();

    assert_eq!(book.best_bid_price(), Some(Price::from("100.00")));
    assert_eq!(book.best_bid_size(), Some(Quantity::from("10")));
    assert_eq!(book.best_ask_price(), Some(Price::from("101.00")));
    assert_eq!(book.best_ask_size(), Some(Quantity::from("10")));
}

#[rstest]
#[case::l2_mbp(BookType::L2_MBP)]
#[case::l3_mbo(BookType::L3_MBO)]
fn test_book_add_zero_size_order_leaves_no_empty_level(#[case] book_type: BookType) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, book_type);
    let bid = BookOrder::new(OrderSide::Buy, Price::from("100.00"), Quantity::from(10), 1);
    let zero_bid = BookOrder::new(OrderSide::Buy, Price::from("101.00"), Quantity::zero(0), 2);

    book.add(bid, 0, 1, 1.into());
    book.add(zero_bid, 0, 2, 2.into());

    assert_eq!(book.best_bid_price(), Some(Price::from("100.00")));
    assert_eq!(book.best_bid_size(), Some(Quantity::from(10)));
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.bids.cache.len(), 1);
    assert_eq!(book.update_count, 2);
}

#[rstest]
#[case::no_flags(0)]
#[case::snapshot(RecordFlag::F_SNAPSHOT as u8)]
fn test_l3_zero_order_id_deltas_keep_all_levels(#[case] flags: u8) {
    // MBP-style delta streams carry order_id=0 (e.g. Tardis L2 data): an L3 book
    // must key them by price hash and keep every level, not collapse to one.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let mut deltas = vec![OrderBookDelta::clear(instrument_id, 0, 0.into(), 0.into())];
    for (i, price) in ["100.00", "99.00", "98.00"].iter().enumerate() {
        deltas.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(OrderSide::Buy, Price::from(*price), Quantity::from("10"), 0),
            flags,
            (i + 1) as u64,
            0.into(),
            0.into(),
        ));
    }

    for (i, price) in ["101.00", "102.00"].iter().enumerate() {
        deltas.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from(*price),
                Quantity::from("20"),
                0,
            ),
            flags,
            (i + 4) as u64,
            0.into(),
            0.into(),
        ));
    }

    book.apply_deltas(&OrderBookDeltas::new(instrument_id, deltas))
        .unwrap();

    assert_eq!(
        book.bids(None).count(),
        3,
        "L3 book must keep all bid levels"
    );
    assert_eq!(
        book.asks(None).count(),
        2,
        "L3 book must keep all ask levels"
    );
    assert_eq!(book.best_bid_price().unwrap(), Price::from("100.00"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("101.00"));
}

#[rstest]
fn test_l3_book_apply_depth_keeps_all_levels() {
    // Depth orders carry no venue order IDs (all zero): L3 books must still
    // retain every level, keyed by price hash.
    use crate::data::depth::DEPTH10_LEN;

    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let zero_bid = BookOrder::new(OrderSide::Buy, Price::from("0"), Quantity::zero(0), 0);
    let zero_ask = BookOrder::new(OrderSide::Sell, Price::from("0"), Quantity::zero(0), 0);
    let mut bids = [zero_bid; DEPTH10_LEN];
    let mut asks = [zero_ask; DEPTH10_LEN];

    for (i, price) in ["100.00", "99.00", "98.00"].iter().enumerate() {
        bids[i] = BookOrder::new(OrderSide::Buy, Price::from(*price), Quantity::from("10"), 0);
    }

    for (i, price) in ["101.00", "102.00"].iter().enumerate() {
        asks[i] = BookOrder::new(
            OrderSide::Sell,
            Price::from(*price),
            Quantity::from("20"),
            0,
        );
    }

    let depth = OrderBookDepth::new(
        instrument_id,
        bids,
        asks,
        [0; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        RecordFlag::F_SNAPSHOT as u8,
        1,
        0.into(),
        0.into(),
    );

    book.apply_depth(&depth).unwrap();

    assert_eq!(
        book.bids(None).count(),
        3,
        "L3 book must keep all bid levels"
    );
    assert_eq!(
        book.asks(None).count(),
        2,
        "L3 book must keep all ask levels"
    );
    assert_eq!(book.best_bid_price().unwrap(), Price::from("100.00"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("101.00"));
}

#[rstest]
fn test_book_apply_depth_all_levels(stub_depth10: OrderBookDepth) {
    let depth = stub_depth10;
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    book.apply_depth(&depth).unwrap();

    // Verify exactly 10 bid levels
    let bid_levels: Vec<_> = book.bids(None).collect();
    assert_eq!(bid_levels.len(), 10, "Should have exactly 10 bid levels");

    // Verify exactly 10 ask levels
    let ask_levels: Vec<_> = book.asks(None).collect();
    assert_eq!(ask_levels.len(), 10, "Should have exactly 10 ask levels");

    // Verify bid prices in descending order (99, 98, 97, ..., 90)
    let expected_bid_prices = vec![
        Price::from("99.0"),
        Price::from("98.0"),
        Price::from("97.0"),
        Price::from("96.0"),
        Price::from("95.0"),
        Price::from("94.0"),
        Price::from("93.0"),
        Price::from("92.0"),
        Price::from("91.0"),
        Price::from("90.0"),
    ];

    for (i, level) in bid_levels.iter().enumerate() {
        assert_eq!(
            level.price.value, expected_bid_prices[i],
            "Bid level {i} price mismatch"
        );
    }

    // Verify ask prices in ascending order (100, 101, 102, ..., 109)
    let expected_ask_prices = vec![
        Price::from("100.0"),
        Price::from("101.0"),
        Price::from("102.0"),
        Price::from("103.0"),
        Price::from("104.0"),
        Price::from("105.0"),
        Price::from("106.0"),
        Price::from("107.0"),
        Price::from("108.0"),
        Price::from("109.0"),
    ];

    for (i, level) in ask_levels.iter().enumerate() {
        assert_eq!(
            level.price.value, expected_ask_prices[i],
            "Ask level {i} price mismatch"
        );
    }

    // Verify sizes increase with each level (100, 200, 300, ..., 1000)
    let expected_sizes = [
        100.0, 200.0, 300.0, 400.0, 500.0, 600.0, 700.0, 800.0, 900.0, 1000.0,
    ];

    for (i, level) in bid_levels.iter().enumerate() {
        assert_eq!(
            level.size(),
            expected_sizes[i],
            "Bid level {i} size mismatch"
        );
    }

    for (i, level) in ask_levels.iter().enumerate() {
        assert_eq!(
            level.size(),
            expected_sizes[i],
            "Ask level {i} size mismatch"
        );
    }
}

#[rstest]
#[case::moved_prices(&[("101.5", "3"), ("101.4", "4")], &[("102.0", "5"), ("102.1", "6")], &["3"])]
#[case::equal_price_at_new_precision(&[("101.50", "3"), ("101.500", "4.25")], &[("102.0", "5")], &["4.25"])]
#[cfg_attr(feature = "defi", case::equal_price_at_new_raw_scale(
    &[("101.5000000000000000", "3"), ("101.50000000000000000", "4")], &[("102.0", "5")], &["3", "4"]
))]
#[case::empty_side(&[("101.5", "3")], &[], &["3"])]
fn test_l2_book_apply_depth_refresh_matches_new_book(
    stub_depth10: OrderBookDepth,
    #[case] bids: &[(&str, &str)],
    #[case] asks: &[(&str, &str)],
    #[case] best_bid_sizes: &[&str],
) {
    // Debug output shows the price and size precision that equality ignores
    let ladder_state = |ladder: &BookLadder| {
        let cache: BTreeMap<_, _> = ladder.cache.iter().collect();
        format!("{:?} {cache:?}", ladder.levels)
    };

    let rows = |side: OrderSide, rows: &[(&str, &str)]| -> Vec<BookOrder> {
        rows.iter()
            .map(|(price, size)| {
                BookOrder::new(side, Price::from(*price), Quantity::from(*size), 0)
            })
            .collect()
    };

    let depth = OrderBookDepth::new(
        stub_depth10.instrument_id,
        rows(OrderSide::Buy, bids),
        rows(OrderSide::Sell, asks),
        vec![1; bids.len()],
        vec![1; asks.len()],
        0,
        9,
        17.into(),
        18.into(),
    );

    let mut book = OrderBook::new(stub_depth10.instrument_id, BookType::L2_MBP);
    book.apply_depth(&stub_depth10).unwrap();

    let mut last = stub_depth10.clone();
    last.sequence = 10;
    last.ts_event = 19.into();

    for (snapshot, update_count, best_bid_sizes) in
        [(&depth, 2, best_bid_sizes), (&last, 3, &["100"])]
    {
        let mut new_book = OrderBook::new(stub_depth10.instrument_id, BookType::L2_MBP);
        new_book.apply_depth(snapshot).unwrap();
        book.apply_depth(snapshot).unwrap();

        let best_bids = book.bids.top().unwrap().get_orders();
        let sizes: Vec<_> = best_bids.iter().map(|order| order.size).collect();
        let expected_sizes: Vec<_> = best_bid_sizes
            .iter()
            .map(|size| Quantity::from(*size))
            .collect();
        assert_eq!(sizes, expected_sizes);
        assert_eq!(ladder_state(&book.bids), ladder_state(&new_book.bids));
        assert_eq!(ladder_state(&book.asks), ladder_state(&new_book.asks));
        assert_eq!(book.sequence, snapshot.sequence);
        assert_eq!(book.ts_last, snapshot.ts_event);
        assert_eq!(book.update_count, update_count);
    }
}

#[rstest]
fn test_l2_book_apply_depth_refresh_trims_order_maps(stub_depth10: OrderBookDepth) {
    let mut new_book = OrderBook::new(stub_depth10.instrument_id, BookType::L2_MBP);
    new_book.apply_depth(&stub_depth10).unwrap();

    // Changing the public book type lets long L3 queues reach an L2 refresh
    let mut book = new_book.clone();
    book.book_type = BookType::L3_MBO;
    let best = *book.bids.top().unwrap().first().unwrap();
    for order_id in 1_000..1_064 {
        let order = BookOrder::new(OrderSide::Buy, best.price, best.size, order_id);
        book.add(order, 0, order_id, order_id.into());
    }

    book.book_type = BookType::L2_MBP;
    book.apply_depth(&stub_depth10).unwrap();

    let capacity = |book: &OrderBook| book.bids.top().unwrap().orders.capacity();
    assert_eq!(capacity(&book), capacity(&new_book));
}

#[rstest]
fn test_ladder_add_reusing_repeated_id_frees_old_levels() {
    let order = |price: &str, order_id| {
        BookOrder::new(
            OrderSide::Buy,
            Price::from(price),
            Quantity::from("3"),
            order_id,
        )
    };

    let mut old_ladder = BookLadder::new(OrderSide::Buy, BookType::L2_MBP);
    for (price, order_id) in [("100.1", 1), ("100.2", 2), ("100.3", 3)] {
        old_ladder.add(order(price, order_id), 0);
    }

    let mut old_levels = old_ladder.take_levels(3);
    let mut ladder = BookLadder::new(OrderSide::Buy, BookType::L2_MBP);

    ladder.add_reusing(order("101.5", 4), 0, &mut old_levels);
    assert_eq!(old_levels.len(), 2);

    ladder.add_reusing(order("101.4", 4), 0, &mut old_levels);
    ladder.add_reusing(order("101.3", 5), 0, &mut old_levels);
    assert_eq!(old_levels.len(), 0);

    let prices: Vec<_> = ladder.levels.keys().map(|price| price.value).collect();
    assert_eq!(prices, [Price::from("101.4"), Price::from("101.3")]);
}

#[rstest]
fn test_book_apply_depth_empty_snapshot() {
    use crate::data::depth::DEPTH10_LEN;

    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Create empty depth with all padding entries (no side, zero size)
    let empty_order = BookOrder::new(None, Price::from("0.0"), Quantity::from("0"), 0);

    let depth = OrderBookDepth::new(
        instrument_id,
        [empty_order; DEPTH10_LEN],
        [empty_order; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        [0; DEPTH10_LEN],
        0,
        12345,
        UnixNanos::from(1000),
        UnixNanos::from(2000),
    );

    book.apply_depth(&depth).unwrap();

    // Verify no phantom levels at price 0
    assert_eq!(
        book.best_bid_price(),
        None,
        "Empty snapshot should have no bids"
    );
    assert_eq!(
        book.best_ask_price(),
        None,
        "Empty snapshot should have no asks"
    );
    assert!(!book.has_bid(), "Empty snapshot should not have bid");
    assert!(!book.has_ask(), "Empty snapshot should not have ask");

    assert_eq!(book.bids(None).count(), 0, "Should have 0 bid levels");
    assert_eq!(book.asks(None).count(), 0, "Should have 0 ask levels");

    // Verify metadata was still updated
    assert_eq!(book.sequence, 12345);
    assert_eq!(book.ts_last, UnixNanos::from(1000));
    assert_eq!(book.update_count, 1);
}

#[rstest]
fn test_book_apply_depth_partial_snapshot() {
    use crate::data::depth::DEPTH10_LEN;

    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Create depth with only 3 valid levels, rest are padding
    let mut bids = [BookOrder::new(None, Price::from("0.0"), Quantity::from("0"), 0); DEPTH10_LEN];
    let mut asks = [BookOrder::new(None, Price::from("0.0"), Quantity::from("0"), 0); DEPTH10_LEN];

    // Add 3 valid bids
    bids[0] = BookOrder::new(
        OrderSide::Buy,
        Price::from("99.0"),
        Quantity::from("100"),
        1,
    );

    bids[1] = BookOrder::new(
        OrderSide::Buy,
        Price::from("98.0"),
        Quantity::from("200"),
        2,
    );

    bids[2] = BookOrder::new(
        OrderSide::Buy,
        Price::from("97.0"),
        Quantity::from("300"),
        3,
    );

    // Add 3 valid asks
    asks[0] = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.0"),
        Quantity::from("100"),
        11,
    );

    asks[1] = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.0"),
        Quantity::from("200"),
        12,
    );

    asks[2] = BookOrder::new(
        OrderSide::Sell,
        Price::from("102.0"),
        Quantity::from("300"),
        13,
    );

    let depth = OrderBookDepth::new(
        instrument_id,
        bids,
        asks,
        [1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
        [1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
        0,
        54321,
        UnixNanos::from(3000),
        UnixNanos::from(4000),
    );

    book.apply_depth(&depth).unwrap();

    // Verify exactly 3 levels on each side
    let bid_levels: Vec<_> = book.bids(None).collect();
    let ask_levels: Vec<_> = book.asks(None).collect();
    assert_eq!(bid_levels.len(), 3, "Should have exactly 3 bid levels");
    assert_eq!(ask_levels.len(), 3, "Should have exactly 3 ask levels");

    // Verify no zero-price levels
    for level in &bid_levels {
        assert!(
            level.price.value > Price::from("0.0"),
            "No zero-price bid levels"
        );
        assert!(level.size() > 0.0, "No zero-size bid levels");
    }

    for level in &ask_levels {
        assert!(
            level.price.value > Price::from("0.0"),
            "No zero-price ask levels"
        );
        assert!(level.size() > 0.0, "No zero-size ask levels");
    }

    // Verify metadata updated
    assert_eq!(book.sequence, 54321);
    assert_eq!(book.ts_last, UnixNanos::from(3000));
    assert_eq!(book.update_count, 1);
}

#[rstest]
fn test_book_apply_depth_updates_metadata_once(stub_depth10: OrderBookDepth) {
    let depth = stub_depth10;
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    book.apply_depth(&depth).unwrap();

    // Verify metadata updated exactly once (not 20 times for 20 orders)
    assert_eq!(book.sequence, depth.sequence);
    assert_eq!(book.ts_last, depth.ts_event);
    assert_eq!(
        book.update_count, 1,
        "Should increment update_count exactly once"
    );
}

#[rstest]
fn test_book_apply_depth_instrument_mismatch(stub_depth10: OrderBookDepth) {
    let depth = stub_depth10; // Uses AAPL.XNAS
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE"); // Different instrument
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let result = book.apply_depth(&depth);

    assert_eq!(
        result,
        Err(BookIntegrityError::InstrumentMismatch(
            instrument_id,
            depth.instrument_id
        ))
    );

    assert_eq!(book.update_count, 0);
    assert!(!book.has_bid());
    assert!(!book.has_ask());
}

#[rstest]
fn test_book_apply_delta_rejects_instrument_mismatch() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let other_id = InstrumentId::from("MSFT.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    let delta = OrderBookDelta::clear(other_id, 7, 8.into(), 9.into());

    assert_eq!(
        book.apply_delta(&delta),
        Err(BookIntegrityError::InstrumentMismatch(
            instrument_id,
            other_id
        ))
    );
    assert_eq!(book.sequence, 0);
    assert_eq!(book.ts_last, 0);
    assert_eq!(book.update_count, 0);
    assert!(!book.has_bid());
    assert!(!book.has_ask());
}

#[rstest]
fn test_book_apply_deltas_rejects_instrument_mismatch() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let other_id = InstrumentId::from("MSFT.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let deltas = OrderBookDeltas::new(
        other_id,
        vec![OrderBookDelta::clear(other_id, 7, 8.into(), 9.into())],
    );

    assert_eq!(
        book.apply_deltas(&deltas),
        Err(BookIntegrityError::InstrumentMismatch(
            instrument_id,
            other_id
        ))
    );
    assert_eq!(book.sequence, 0);
    assert_eq!(book.ts_last, 0);
    assert_eq!(book.update_count, 0);
    assert!(!book.has_bid());
    assert!(!book.has_ask());
}

#[rstest]
fn test_book_orderbook_creation() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    assert_eq!(book.instrument_id, instrument_id);
    assert_eq!(book.book_type, BookType::L2_MBP);
    assert_eq!(book.sequence, 0);
    assert_eq!(book.ts_last, 0);
    assert_eq!(book.update_count, 0);
}

#[rstest]
fn test_book_orderbook_reset() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);
    let bid = BookOrder::new(OrderSide::Buy, Price::from("100.00"), Quantity::from(10), 1);

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(20),
        2,
    );

    book.add(bid, 0, 1, 10.into());
    book.add(ask, 0, 2, 20.into());

    book.reset();

    assert_eq!(book.instrument_id, instrument_id);
    assert_eq!(book.book_type, BookType::L1_MBP);
    assert_eq!(book.sequence, 0);
    assert_eq!(book.ts_last, 0);
    assert_eq!(book.update_count, 0);
    assert!(!book.has_bid());
    assert!(!book.has_ask());
    assert!(book.bids.cache.is_empty());
    assert!(book.asks.cache.is_empty());
}

#[rstest]
fn test_book_update_quote_tick_l1() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let quote = QuoteTick::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        Price::from("5000.000"),
        Price::from("5100.000"),
        Quantity::from("100.00000000"),
        Quantity::from("99.00000000"),
        0.into(),
        0.into(),
    );

    book.update_quote_tick(&quote).unwrap();

    assert_eq!(book.best_bid_price().unwrap(), quote.bid_price);
    assert_eq!(book.best_ask_price().unwrap(), quote.ask_price);
    assert_eq!(book.best_bid_size().unwrap(), quote.bid_size);
    assert_eq!(book.best_ask_size().unwrap(), quote.ask_size);
}

#[rstest]
fn test_book_update_quote_tick_replaces_and_resets_incomplete_l1_batch() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);
    let batch_flags = RecordFlag::F_MBP as u8;

    for (side, price, size, id) in [
        (OrderSide::Buy, "100.000", "10.00000000", 1),
        (OrderSide::Sell, "110.000", "20.00000000", 2),
    ] {
        book.add(
            BookOrder::new(side, Price::from(price), Quantity::from(size), id),
            batch_flags,
            id,
            UnixNanos::from(id),
        );
    }

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("90.000"),
        Price::from("120.000"),
        Quantity::from("30.00000000"),
        Quantity::from("40.00000000"),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    book.update_quote_tick(&quote).unwrap();

    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.asks(None).count(), 1);
    assert_eq!(book.best_bid_price().unwrap(), quote.bid_price);
    assert_eq!(book.best_ask_price().unwrap(), quote.ask_price);
    assert_eq!(book.best_bid_size().unwrap(), quote.bid_size);
    assert_eq!(book.best_ask_size().unwrap(), quote.ask_size);
    assert_eq!(book.sequence, 3);
    assert_eq!(book.ts_last, UnixNanos::from(3));
    assert_eq!(book.update_count, 3);

    let final_batch_flags = batch_flags | RecordFlag::F_LAST as u8;

    for (side, price, size, id) in [
        (OrderSide::Buy, "80.000", "50.00000000", 5),
        (OrderSide::Sell, "130.000", "60.00000000", 6),
    ] {
        book.add(
            BookOrder::new(side, Price::from(price), Quantity::from(size), id),
            final_batch_flags,
            id,
            UnixNanos::from(id),
        );
    }

    assert_eq!(book.best_bid_price().unwrap(), Price::from("80.000"));
    assert_eq!(book.best_bid_size().unwrap(), Quantity::from("50.00000000"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("130.000"));
    assert_eq!(book.best_ask_size().unwrap(), Quantity::from("60.00000000"));
    assert_eq!(book.sequence, 6);
    assert_eq!(book.ts_last, UnixNanos::from(6));
    assert_eq!(book.update_count, 5);
}

#[rstest]
fn test_book_update_quote_tick_zero_size_clears_l1_sides() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("100.000"),
        Price::from("110.000"),
        Quantity::from("10.00000000"),
        Quantity::from("20.00000000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    book.update_quote_tick(&quote).unwrap();

    assert_eq!(book.best_bid_price().unwrap(), quote.bid_price);
    assert_eq!(book.best_bid_size().unwrap(), quote.bid_size);
    assert_eq!(book.best_ask_price().unwrap(), quote.ask_price);
    assert_eq!(book.best_ask_size().unwrap(), quote.ask_size);

    let zero_bid = QuoteTick::new(
        instrument_id,
        Price::from("90.000"),
        Price::from("120.000"),
        Quantity::zero(8),
        Quantity::from("30.00000000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    book.update_quote_tick(&zero_bid).unwrap();

    assert_eq!(book.best_bid_price(), None);
    assert_eq!(book.best_bid_size(), None);
    assert_eq!(book.best_ask_price().unwrap(), zero_bid.ask_price);
    assert_eq!(book.best_ask_size().unwrap(), zero_bid.ask_size);

    let zero_ask = QuoteTick::new(
        instrument_id,
        Price::from("80.000"),
        Price::from("130.000"),
        Quantity::from("40.00000000"),
        Quantity::zero(8),
        UnixNanos::from(3),
        UnixNanos::from(3),
    );

    book.update_quote_tick(&zero_ask).unwrap();

    assert_eq!(book.best_bid_price().unwrap(), zero_ask.bid_price);
    assert_eq!(book.best_bid_size().unwrap(), zero_ask.bid_size);
    assert_eq!(book.best_ask_price(), None);
    assert_eq!(book.best_ask_size(), None);
    assert_eq!(book.sequence, 3);
    assert_eq!(book.ts_last, UnixNanos::from(3));
    assert_eq!(book.update_count, 3);
}

#[rstest]
fn test_book_update_quote_tick_preserves_l1_delete() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("100.000"),
        Price::from("110.000"),
        Quantity::from("10.00000000"),
        Quantity::from("20.00000000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    book.update_quote_tick(&quote).unwrap();

    let replacement = QuoteTick::new(
        instrument_id,
        Price::from("90.000"),
        Price::from("120.000"),
        Quantity::from("30.00000000"),
        Quantity::from("40.00000000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    book.update_quote_tick(&replacement).unwrap();

    book.delete(
        BookOrder::new(
            OrderSide::Buy,
            replacement.bid_price,
            replacement.bid_size,
            OrderSide::Buy as u64,
        ),
        0,
        3,
        UnixNanos::from(3),
    );

    assert_eq!(book.best_bid_price(), None);
    assert_eq!(book.best_bid_size(), None);
    assert_eq!(book.best_ask_price().unwrap(), replacement.ask_price);
    assert_eq!(book.best_ask_size().unwrap(), replacement.ask_size);
    assert_eq!(book.sequence, 3);
    assert_eq!(book.ts_last, UnixNanos::from(3));
    assert_eq!(book.update_count, 3);
}

#[rstest]
fn test_book_update_trade_tick_l1() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let price = Price::from("15000.000");
    let size = Quantity::from("10.00000000");

    let trade = TradeTick::new(
        instrument_id,
        price,
        size,
        AggressorSide::Buy,
        TradeId::new("123456789"),
        0.into(),
        0.into(),
    );

    book.update_trade_tick(&trade).unwrap();

    assert_eq!(book.best_bid_price().unwrap(), price);
    assert_eq!(book.best_ask_price().unwrap(), price);
    assert_eq!(book.best_bid_size().unwrap(), size);
    assert_eq!(book.best_ask_size().unwrap(), size);
}

#[rstest]
#[case::zero_size(
    Price::from("11.000"),
    Quantity::zero(3),
    "invalid `Quantity` for 'size' not positive, was 0.000"
)]
#[case::sentinel_price(ERROR_PRICE, Quantity::from("2.000"), "trade price must be valid")]
fn test_book_update_trade_rejects_invalid_input(
    #[case] price: Price,
    #[case] size: Quantity,
    #[case] expected_error: &str,
) {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);
    let initial_price = Price::from("10.000");
    let initial_size = Quantity::from("1.000");
    let initial_ts = UnixNanos::from(9);
    book.update_trade(initial_price, initial_size, initial_ts)
        .unwrap();

    let result = book.update_trade(price, size, 10.into());

    assert_eq!(result.unwrap_err().to_string(), expected_error);
    assert_eq!(book.best_bid_price(), Some(initial_price));
    assert_eq!(book.best_ask_price(), Some(initial_price));
    assert_eq!(book.best_bid_size(), Some(initial_size));
    assert_eq!(book.best_ask_size(), Some(initial_size));
    assert_eq!(book.ts_last, initial_ts);
    assert_eq!(book.sequence, 1);
    assert_eq!(book.update_count, 1);
}

#[rstest]
#[case::l2_mbp(BookType::L2_MBP)]
#[case::l3_mbo(BookType::L3_MBO)]
fn test_book_update_ticks_reject_non_l1_book(#[case] book_type: BookType) {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, book_type);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("5000.000"),
        Price::from("5100.000"),
        Quantity::from("100.00000000"),
        Quantity::from("99.00000000"),
        1.into(),
        2.into(),
    );

    let trade = TradeTick::new(
        instrument_id,
        Price::from("5050.000"),
        Quantity::from("10.00000000"),
        AggressorSide::Buy,
        TradeId::new("123456789"),
        3.into(),
        4.into(),
    );

    assert_eq!(
        book.update_quote_tick(&quote),
        Err(InvalidBookOperation::Update(book_type))
    );
    assert_eq!(
        book.update_trade_tick(&trade),
        Err(InvalidBookOperation::Update(book_type))
    );
    assert_eq!(
        book.update_trade(trade.price, trade.size, trade.ts_event),
        Err(CorrectnessError::PredicateViolation {
            message: format!(
                "Invalid book operation: cannot update with tick for {book_type} book"
            ),
        })
    );
    assert_eq!(book.sequence, 0);
    assert_eq!(book.ts_last, 0);
    assert_eq!(book.update_count, 0);
    assert!(!book.has_bid());
    assert!(!book.has_ask());
}

#[rstest]
fn test_book_update_quote_tick_advances_sequence() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    // Initial state
    assert_eq!(book.sequence, 0);
    assert_eq!(book.update_count, 0);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("5000.000"),
        Price::from("5100.000"),
        Quantity::from("100.00000000"),
        Quantity::from("99.00000000"),
        UnixNanos::from(1000),
        UnixNanos::from(2000),
    );

    book.update_quote_tick(&quote).unwrap();

    // Verify sequence advanced
    assert_eq!(book.sequence, 1, "Sequence should increment to 1");
    assert_eq!(book.ts_last, UnixNanos::from(1000), "ts_last should update");
    assert_eq!(book.update_count, 1, "update_count should increment");

    // Apply another quote tick
    let quote2 = QuoteTick::new(
        instrument_id,
        Price::from("5050.000"),
        Price::from("5150.000"),
        Quantity::from("110.00000000"),
        Quantity::from("89.00000000"),
        UnixNanos::from(2000),
        UnixNanos::from(3000),
    );

    book.update_quote_tick(&quote2).unwrap();

    // Verify sequence continues to advance
    assert_eq!(book.sequence, 2, "Sequence should increment to 2");
    assert_eq!(
        book.ts_last,
        UnixNanos::from(2000),
        "ts_last should update again"
    );
    assert_eq!(book.update_count, 2, "update_count should increment to 2");
}

#[rstest]
fn test_book_update_trade_tick_advances_sequence() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    // Initial state
    assert_eq!(book.sequence, 0);
    assert_eq!(book.update_count, 0);

    let trade = TradeTick::new(
        instrument_id,
        Price::from("15000.000"),
        Quantity::from("10.00000000"),
        AggressorSide::Buy,
        TradeId::new("123456789"),
        UnixNanos::from(5000),
        UnixNanos::from(6000),
    );

    book.update_trade_tick(&trade).unwrap();

    // Verify sequence advanced
    assert_eq!(book.sequence, 1, "Sequence should increment to 1");
    assert_eq!(book.ts_last, UnixNanos::from(5000), "ts_last should update");
    assert_eq!(book.update_count, 1, "update_count should increment");

    // Apply another trade tick
    let trade2 = TradeTick::new(
        instrument_id,
        Price::from("15100.000"),
        Quantity::from("20.00000000"),
        AggressorSide::Sell,
        TradeId::new("987654321"),
        UnixNanos::from(7000),
        UnixNanos::from(8000),
    );

    book.update_trade_tick(&trade2).unwrap();

    // Verify sequence continues to advance
    assert_eq!(book.sequence, 2, "Sequence should increment to 2");
    assert_eq!(
        book.ts_last,
        UnixNanos::from(7000),
        "ts_last should update again"
    );
    assert_eq!(book.update_count, 2, "update_count should increment to 2");
}

#[rstest]
fn test_book_update_stale_trade_tick_does_not_mutate_l1() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("10.000"),
        Price::from("10.000"),
        Quantity::from("1.00000000"),
        Quantity::from("1.00000000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    book.update_quote_tick(&quote).unwrap();

    assert_eq!(book.ts_last, UnixNanos::from(2));
    assert_eq!(book.best_bid_price().unwrap(), Price::from("10.000"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("10.000"));

    // Stale trade with older ts_event should not mutate the book
    let stale_trade = TradeTick::new(
        instrument_id,
        Price::from("11.000"),
        Quantity::from("1.00000000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    book.update_trade_tick(&stale_trade).unwrap();

    assert_eq!(book.ts_last, UnixNanos::from(2));
    assert_eq!(book.best_bid_price().unwrap(), Price::from("10.000"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("10.000"));
}

#[rstest]
fn test_book_update_stale_quote_tick_does_not_mutate_l1() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let trade = TradeTick::new(
        instrument_id,
        Price::from("10.000"),
        Quantity::from("1.00000000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    book.update_trade_tick(&trade).unwrap();

    assert_eq!(book.ts_last, UnixNanos::from(2));
    assert_eq!(book.best_bid_price().unwrap(), Price::from("10.000"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("10.000"));

    // Stale quote with older ts_event should not mutate the book
    let stale_quote = QuoteTick::new(
        instrument_id,
        Price::from("11.000"),
        Price::from("12.000"),
        Quantity::from("1.00000000"),
        Quantity::from("1.00000000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    book.update_quote_tick(&stale_quote).unwrap();

    assert_eq!(book.ts_last, UnixNanos::from(2));
    assert_eq!(book.best_bid_price().unwrap(), Price::from("10.000"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("10.000"));
}

#[rstest]
#[case::zero(0, 2000, 2000)]
#[case::nonzero(5, 2000, 2000)]
#[case::earlier_timestamp(5, 500, 1000)]
fn test_apply_delta_non_snapshot_clear_resets_sequence_high_water(
    #[case] sequence: u64,
    #[case] ts_event: u64,
    #[case] expected_ts_last: u64,
) {
    let instrument_id = InstrumentId::from("ES.GLBX");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    book.add(
        BookOrder::new(OrderSide::Buy, Price::from("99.00"), Quantity::from(100), 1),
        0,
        50,
        UnixNanos::from(1000),
    );

    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Clear,
        NULL_ORDER,
        0,
        sequence,
        UnixNanos::from(ts_event),
        UnixNanos::from(2000),
    ))
    .unwrap();

    assert_eq!(book.sequence, sequence);
    assert_eq!(book.ts_last, UnixNanos::from(expected_ts_last));
    assert_eq!(book.update_count, 2);
    assert_eq!(book.bids(None).count(), 0);
    assert_eq!(book.asks(None).count(), 0);

    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from(50),
            2,
        ),
        0,
        sequence + 1,
        UnixNanos::from(3000),
    );

    assert_eq!(book.sequence, sequence + 1);
    assert_eq!(book.ts_last, UnixNanos::from(3000));
    assert_eq!(book.update_count, 3);
    assert_eq!(book.bids(None).count(), 0);
    assert_eq!(book.asks(None).count(), 1);
    assert_eq!(book.best_ask_price(), Some(Price::from("101.00")));
    assert_eq!(book.best_ask_size(), Some(Quantity::from(50)));
}

#[rstest]
#[case::zero(0, 50)]
#[case::earlier(20, 50)]
#[case::equal(50, 50)]
#[case::later(60, 60)]
fn test_apply_delta_incremental_preserves_metadata_high_water(
    #[case] sequence: u64,
    #[case] expected_sequence: u64,
) {
    let instrument_id = InstrumentId::from("ES.GLBX");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    book.add(
        BookOrder::new(OrderSide::Buy, Price::from("99.00"), Quantity::from(100), 1),
        0,
        50,
        UnixNanos::from(1000),
    );

    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Update,
        BookOrder::new(OrderSide::Buy, Price::from("98.00"), Quantity::from(75), 1),
        0,
        sequence,
        UnixNanos::from(500),
        UnixNanos::from(2000),
    ))
    .unwrap();

    assert_eq!(book.sequence, expected_sequence);
    assert_eq!(book.ts_last, UnixNanos::from(1000));
    assert_eq!(book.update_count, 2);
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.asks(None).count(), 0);
    assert_eq!(book.best_bid_price(), Some(Price::from("98.00")));
    assert_eq!(book.best_bid_size(), Some(Quantity::from(75)));
}

struct BookWarnCapture {
    records: Mutex<Vec<(Level, String)>>,
}

impl BookWarnCapture {
    // Other book tests log warnings on the same target, and `cargo test` runs them as threads in
    // one process, so drain only the messages naming this test's instrument
    fn take_for(&self, instrument_id: InstrumentId) -> Vec<String> {
        let marker = format!("instrument_id={instrument_id})");
        self.take_matching(|message| message.ends_with(&marker))
    }

    fn take_matching(&self, predicate: impl Fn(&str) -> bool) -> Vec<String> {
        self.take_records_matching(predicate)
            .into_iter()
            .map(|(_, message)| message)
            .collect()
    }

    fn take_records_matching(&self, predicate: impl Fn(&str) -> bool) -> Vec<(Level, String)> {
        let mut records = self.records.lock();
        let (mine, rest) = records
            .drain(..)
            .partition(|(_, message)| predicate(message));
        *records = rest;
        mine
    }
}

impl Log for BookWarnCapture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Warn
            && matches!(
                metadata.target(),
                "nautilus_model::orderbook::book" | "nautilus_model::orderbook::own"
            )
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            self.records
                .lock()
                .push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

static BOOK_WARN_CAPTURE: BookWarnCapture = BookWarnCapture {
    records: Mutex::new(Vec::new()),
};
static BOOK_WARN_TEST_LOCK: Mutex<()> = Mutex::new(());

fn start_book_warn_capture() -> MutexGuard<'static, ()> {
    let guard = BOOK_WARN_TEST_LOCK.lock();
    let _ = log::set_logger(&BOOK_WARN_CAPTURE);
    log::set_max_level(LevelFilter::Warn);
    guard
}

// Seeds an L2 book with one bid of 100 at 99.00, applied at ts_event 2000. The stale updates
// under test arrive at ts_event 1000, so every regression these tests assert reads `1000 < 2000`.
fn seed_book_with_bid(instrument_id: InstrumentId) -> OrderBook {
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let delta = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Buy,
            Price::from("99.00"),
            Quantity::from("100"),
            0,
        ),
        0,
        0,
        UnixNanos::from(2000),
        UnixNanos::from(2000),
    );

    book.apply_delta(&delta).unwrap();
    book
}

fn bid_add_delta(
    instrument_id: InstrumentId,
    price: &str,
    sequence: u64,
    ts: u64,
) -> OrderBookDelta {
    OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(OrderSide::Buy, Price::from(price), Quantity::from("10"), 0),
        0,
        sequence,
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    )
}

#[rstest]
#[case::stale_sequence(3, 2000, vec!["Out-of-order update: sequence 3 < 5 (instrument_id=INCRSEQ.TEST)"])]
#[case::unsequenced(0, 2000, vec![])]
#[case::equal_sequence(5, 2000, vec![])]
#[case::advancing(6, 3000, vec![])]
fn test_apply_delta_incremental_out_of_order_warning_boundaries(
    #[case] sequence: u64,
    #[case] ts_event: u64,
    #[case] expected: Vec<&str>,
) {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("INCRSEQ.TEST");
    let mut book = seed_book_with_bid(instrument_id);
    book.apply_delta(&bid_add_delta(instrument_id, "98.00", 5, 2000))
        .unwrap();
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    book.apply_delta(&bid_add_delta(instrument_id, "97.00", sequence, ts_event))
        .unwrap();

    assert_eq!(BOOK_WARN_CAPTURE.take_for(instrument_id), expected);
    assert_eq!(book.sequence, sequence.max(5));
    assert_eq!(book.ts_last, UnixNanos::from(ts_event.max(2000)));
}

#[rstest]
#[case::equal_metadata(5, 2000)]
#[case::unsequenced(0, 2000)]
#[case::advancing(6, 3000)]
fn test_apply_deltas_in_order_snapshot_does_not_warn(#[case] sequence: u64, #[case] ts_event: u64) {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("SNAPSEQ.TEST");
    let mut book = seed_book_with_bid(instrument_id);
    book.apply_delta(&bid_add_delta(instrument_id, "98.00", 5, 2000))
        .unwrap();
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    let snapshot = OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::clear(
                instrument_id,
                sequence,
                UnixNanos::from(ts_event),
                UnixNanos::from(ts_event),
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Buy,
                    Price::from("96.00"),
                    Quantity::from("50"),
                    0,
                ),
                RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
                sequence,
                UnixNanos::from(ts_event),
                UnixNanos::from(ts_event),
            ),
        ],
    );

    book.apply_deltas(&snapshot).unwrap();

    assert_eq!(
        BOOK_WARN_CAPTURE.take_for(instrument_id),
        Vec::<String>::new()
    );
    assert_eq!(book.best_bid_price(), Some(Price::from("96.00")));
    assert_eq!(book.bids(None).count(), 1);
}

// The crossed-quote warning fires only with debug assertions
#[cfg(debug_assertions)]
#[rstest]
#[case::crossed("101.00", "100.00", vec!["Quote has crossed prices: bid=101.00, ask=100.00 for CROSSQ.TEST"])]
#[case::locked("100.00", "100.00", vec![])]
#[case::normal("99.00", "100.00", vec![])]
fn test_update_quote_tick_warns_only_when_crossed(
    #[case] bid: &str,
    #[case] ask: &str,
    #[case] expected: Vec<&str>,
) {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("CROSSQ.TEST");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    let quote = QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from(10),
        Quantity::from(20),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    book.update_quote_tick(&quote).unwrap();

    assert_eq!(
        BOOK_WARN_CAPTURE.take_matching(|message| message.contains("CROSSQ.TEST")),
        expected
    );
    assert_eq!(book.best_bid_price(), Some(Price::from(bid)));
    assert_eq!(book.best_ask_price(), Some(Price::from(ask)));
}

#[rstest]
fn test_apply_deltas_snapshot_rebuild_with_earlier_ts_event_warns_once() {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("SNAPTS.TEST");
    let mut book = seed_book_with_bid(instrument_id);
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    // Venue snapshot stamped behind the last applied update, as Polymarket emits when its
    // book and price-change producers skew by a millisecond
    let snapshot_flag = RecordFlag::F_SNAPSHOT as u8;

    let snapshot = OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::clear(
                instrument_id,
                0,
                UnixNanos::from(1000),
                UnixNanos::from(1000),
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Buy,
                    Price::from("98.00"),
                    Quantity::from("50"),
                    0,
                ),
                snapshot_flag,
                0,
                UnixNanos::from(1000),
                UnixNanos::from(1000),
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from("101.00"),
                    Quantity::from("75"),
                    0,
                ),
                snapshot_flag | RecordFlag::F_LAST as u8,
                0,
                UnixNanos::from(1000),
                UnixNanos::from(1000),
            ),
        ],
    );

    book.apply_deltas(&snapshot).unwrap();

    let messages = BOOK_WARN_CAPTURE.take_for(instrument_id);

    assert_eq!(
        messages,
        vec![
            "Out-of-order snapshot: ts_event 1000 < 2000 (deltas=3, \
             instrument_id=SNAPTS.TEST)"
                .to_string()
        ],
    );
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.asks(None).count(), 1);
    assert_eq!(book.best_bid_price().unwrap(), Price::from("98.00"));
    assert_eq!(book.best_bid_size().unwrap(), Quantity::from("50"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("101.00"));
    assert_eq!(book.best_ask_size().unwrap(), Quantity::from("75"));
    assert_eq!(book.ts_last, UnixNanos::from(2000));
    assert_eq!(book.sequence, 0);
    assert_eq!(book.update_count, 4);
}

#[rstest]
fn test_apply_deltas_snapshot_rebuild_with_earlier_sequence_warns_once() {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("SNAPSEQ.TEST");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Buy,
            Price::from("99.00"),
            Quantity::from("100"),
            0,
        ),
        0,
        50,
        UnixNanos::from(1000),
        UnixNanos::from(1000),
    ))
    .unwrap();
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    // Venues such as Betfair stamp the snapshot CLEAR with a real sequence, so a snapshot
    // batch can regress on sequence while its timestamp advances
    let snapshot_flag = RecordFlag::F_SNAPSHOT as u8;

    let snapshot = OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::clear(
                instrument_id,
                20,
                UnixNanos::from(2000),
                UnixNanos::from(2000),
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Buy,
                    Price::from("98.00"),
                    Quantity::from("50"),
                    0,
                ),
                snapshot_flag | RecordFlag::F_LAST as u8,
                20,
                UnixNanos::from(2000),
                UnixNanos::from(2000),
            ),
        ],
    );

    book.apply_deltas(&snapshot).unwrap();

    assert_eq!(
        BOOK_WARN_CAPTURE.take_for(instrument_id),
        vec![
            "Out-of-order snapshot: sequence 20 < 50 (deltas=2, \
             instrument_id=SNAPSEQ.TEST)"
                .to_string()
        ],
    );
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.best_bid_price().unwrap(), Price::from("98.00"));
    assert_eq!(book.sequence, 50);
    assert_eq!(book.ts_last, UnixNanos::from(2000));
    assert_eq!(book.update_count, 3);
}

#[rstest]
fn test_apply_delta_standalone_snapshot_with_earlier_ts_event_still_reports() {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("SNAPONE.TEST");
    let mut book = seed_book_with_bid(instrument_id);
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    // Callers such as the Kraken shadow book, the data engine, PyO3 `OrderBook.apply_delta`, and
    // the C FFI apply snapshot deltas one at a time, so no batch wraps them
    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Buy,
            Price::from("98.00"),
            Quantity::from("50"),
            0,
        ),
        RecordFlag::F_SNAPSHOT as u8,
        0,
        UnixNanos::from(1000),
        UnixNanos::from(1000),
    ))
    .unwrap();

    assert_eq!(
        BOOK_WARN_CAPTURE.take_for(instrument_id),
        vec![
            "Out-of-order snapshot: ts_event 1000 < 2000 (deltas=1, \
             instrument_id=SNAPONE.TEST)"
                .to_string()
        ],
    );
    assert_eq!(book.bids(None).count(), 2);
    assert_eq!(book.ts_last, UnixNanos::from(2000));
    assert_eq!(book.update_count, 2);
}

#[rstest]
fn test_apply_delta_skipped_snapshot_delta_still_reports() {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("SNAPSKIP.TEST");
    let mut book = seed_book_with_bid(instrument_id);
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    // The report describes the incoming snapshot, so an unknown order ID that is skipped without
    // touching the book still reports the venue's stale metadata
    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Update,
        BookOrder::new(None, Price::from("98.00"), Quantity::from("50"), 999),
        RecordFlag::F_SNAPSHOT as u8,
        0,
        UnixNanos::from(1000),
        UnixNanos::from(1000),
    ))
    .unwrap();

    assert_eq!(
        BOOK_WARN_CAPTURE.take_for(instrument_id),
        vec![
            "Out-of-order snapshot: ts_event 1000 < 2000 (deltas=1, \
             instrument_id=SNAPSKIP.TEST)"
                .to_string()
        ],
    );
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.best_bid_price().unwrap(), Price::from("99.00"));
    assert_eq!(book.ts_last, UnixNanos::from(2000));
    assert_eq!(book.update_count, 1);
}

#[rstest]
fn test_apply_depth_with_earlier_ts_event_warns_once(stub_depth10: OrderBookDepth) {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("SNAPDEPTH.TEST");
    let mut book = seed_book_with_bid(instrument_id);
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    // Adapters such as Hyperliquid stamp depth snapshots with F_SNAPSHOT. Depth increments once per
    // snapshot, so it must keep its single warning rather than fall under batch suppression.
    let mut depth = stub_depth10;
    depth.instrument_id = instrument_id;
    depth.flags = RecordFlag::F_SNAPSHOT as u8;
    depth.sequence = 0;
    depth.ts_event = UnixNanos::from(1000);

    book.apply_depth(&depth).unwrap();

    assert_eq!(
        BOOK_WARN_CAPTURE.take_for(instrument_id),
        vec![
            "Out-of-order update: ts_event 1000 < 2000 (instrument_id=SNAPDEPTH.TEST)".to_string()
        ],
    );
    assert_eq!(book.ts_last, UnixNanos::from(2000));
    assert_eq!(book.update_count, 2);
}

#[rstest]
fn test_apply_deltas_incremental_with_earlier_ts_event_warns_per_delta() {
    let _guard = start_book_warn_capture();

    let instrument_id = InstrumentId::from("INCRTS.TEST");
    let mut book = seed_book_with_bid(instrument_id);
    BOOK_WARN_CAPTURE.take_for(instrument_id);

    let stale = OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Buy,
                    Price::from("98.00"),
                    Quantity::from("50"),
                    0,
                ),
                0,
                0,
                UnixNanos::from(1000),
                UnixNanos::from(1000),
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from("101.00"),
                    Quantity::from("75"),
                    0,
                ),
                0,
                0,
                UnixNanos::from(1000),
                UnixNanos::from(1000),
            ),
        ],
    );

    book.apply_deltas(&stale).unwrap();

    let messages = BOOK_WARN_CAPTURE.take_for(instrument_id);

    assert_eq!(
        messages,
        vec![
            "Out-of-order update: ts_event 1000 < 2000 (instrument_id=INCRTS.TEST)".to_string(),
            "Out-of-order update: ts_event 1000 < 2000 (instrument_id=INCRTS.TEST)".to_string(),
        ],
    );
    assert_eq!(book.bids(None).count(), 2);
    assert_eq!(book.asks(None).count(), 1);
    assert_eq!(book.ts_last, UnixNanos::from(2000));
    assert_eq!(book.update_count, 3);
}

#[rstest]
fn test_book_pprint() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        1,
    );

    let order2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.500"),
        Quantity::from("2.0"),
        2,
    );

    let order3 = BookOrder::new(
        OrderSide::Buy,
        Price::from("2.000"),
        Quantity::from("3.0"),
        3,
    );

    let order4 = BookOrder::new(
        OrderSide::Sell,
        Price::from("3.000"),
        Quantity::from("3.0"),
        4,
    );

    let order5 = BookOrder::new(
        OrderSide::Sell,
        Price::from("4.000"),
        Quantity::from("4.0"),
        5,
    );

    let order6 = BookOrder::new(
        OrderSide::Sell,
        Price::from("5.000"),
        Quantity::from("8.0"),
        6,
    );

    book.add(order1, 0, 1, 100.into());
    book.add(order2, 0, 2, 200.into());
    book.add(order3, 0, 3, 300.into());
    book.add(order4, 0, 4, 400.into());
    book.add(order5, 0, 5, 500.into());
    book.add(order6, 0, 6, 600.into());

    let pprint_output = book.pprint(3, None);

    let expected_output = "bid_levels: 3\n\
ask_levels: 3\n\
sequence: 6\n\
update_count: 6\n\
ts_last: 600\n\
╭───────┬───────┬───────╮\n\
│ bids  │ price │ asks  │\n\
├───────┼───────┼───────┤\n\
│       │ 5.000 │ [8.0] │\n\
│       │ 4.000 │ [4.0] │\n\
│       │ 3.000 │ [3.0] │\n\
│ [3.0] │ 2.000 │       │\n\
│ [2.0] │ 1.500 │       │\n\
│ [1.0] │ 1.000 │       │\n\
╰───────┴───────┴───────╯";

    assert_eq!(pprint_output, expected_output);
}

#[rstest]
fn test_book_group_empty_book() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let grouped_bids = book.group_bids(dec!(1), None);
    let grouped_asks = book.group_asks(dec!(1), None);

    assert!(grouped_bids.is_empty());
    assert!(grouped_asks.is_empty());
}

#[rstest]
#[case::zero(Decimal::ZERO)]
#[case::negative(dec!(-1))]
fn test_book_group_rejects_non_positive_group_size(#[case] group_size: Decimal) {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let bid = BookOrder::new(OrderSide::Buy, Price::from("1.0"), Quantity::from(1), 1);
    let ask = BookOrder::new(OrderSide::Sell, Price::from("2.0"), Quantity::from(2), 2);
    book.add(bid, 0, 1, 1.into());
    book.add(ask, 0, 2, 2.into());

    assert_eq!(book.group_bids(group_size, None), IndexMap::new());
    assert_eq!(book.group_asks(group_size, None), IndexMap::new());
}

#[rstest]
fn test_book_group_price_levels() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let orders = vec![
        BookOrder::new(OrderSide::Buy, Price::from("1.1"), Quantity::from(1), 1),
        BookOrder::new(OrderSide::Buy, Price::from("1.2"), Quantity::from(2), 2),
        BookOrder::new(OrderSide::Buy, Price::from("1.8"), Quantity::from(3), 3),
        BookOrder::new(OrderSide::Sell, Price::from("2.1"), Quantity::from(1), 4),
        BookOrder::new(OrderSide::Sell, Price::from("2.2"), Quantity::from(2), 5),
        BookOrder::new(OrderSide::Sell, Price::from("2.8"), Quantity::from(3), 6),
    ];

    for (i, order) in orders.into_iter().enumerate() {
        book.add(order, 0, i as u64, 100.into());
    }

    let grouped_bids = book.group_bids(dec!(0.5), Some(10));
    let grouped_asks = book.group_asks(dec!(0.5), Some(10));

    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(1.0)), Some(&dec!(3))); // 1.1, 1.2 group to 1.0
    assert_eq!(grouped_bids.get(&dec!(1.5)), Some(&dec!(3))); // 1.8 groups to 1.5
    assert_eq!(grouped_asks.get(&dec!(2.5)), Some(&dec!(3))); // 2.1, 2.2 group to 2.5
    assert_eq!(grouped_asks.get(&dec!(3.0)), Some(&dec!(3))); // 2.8 groups to 3.0
}

#[rstest]
fn test_book_group_with_depth_limit() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let orders = vec![
        BookOrder::new(OrderSide::Buy, Price::from("1.0"), Quantity::from(1), 1),
        BookOrder::new(OrderSide::Buy, Price::from("2.0"), Quantity::from(2), 2),
        BookOrder::new(OrderSide::Buy, Price::from("3.0"), Quantity::from(3), 3),
        BookOrder::new(OrderSide::Sell, Price::from("4.0"), Quantity::from(1), 4),
        BookOrder::new(OrderSide::Sell, Price::from("5.0"), Quantity::from(2), 5),
        BookOrder::new(OrderSide::Sell, Price::from("6.0"), Quantity::from(3), 6),
    ];

    for (i, order) in orders.into_iter().enumerate() {
        book.add(order, 0, i as u64, 100.into());
    }

    let grouped_bids = book.group_bids(dec!(1), Some(2));
    let grouped_asks = book.group_asks(dec!(1), Some(2));

    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(3)), Some(&dec!(3)));
    assert_eq!(grouped_bids.get(&dec!(2)), Some(&dec!(2)));
    assert_eq!(grouped_asks.get(&dec!(4)), Some(&dec!(1)));
    assert_eq!(grouped_asks.get(&dec!(5)), Some(&dec!(2)));
}

#[rstest]
fn test_book_group_completes_last_bucket_with_depth_limit() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    for (side, price, size) in [
        (OrderSide::Buy, "100.90", 3),
        (OrderSide::Buy, "100.40", 5),
        (OrderSide::Buy, "99.90", 7),
        (OrderSide::Sell, "101.10", 11),
        (OrderSide::Sell, "101.80", 13),
        (OrderSide::Sell, "102.10", 17),
    ] {
        let price = Price::from(price);
        let size = Quantity::from(size);
        let sequence = book.sequence + 1;
        let order = BookOrder::new(side, price, size, sequence);
        book.add(order, 0, sequence, sequence.into());
    }

    assert_eq!(book.group_bids(dec!(1), Some(0)), IndexMap::new());
    assert_eq!(book.group_asks(dec!(1), Some(0)), IndexMap::new());
    assert_eq!(
        book.group_bids(dec!(1), Some(1)),
        IndexMap::from([(dec!(100), dec!(8))])
    );
    assert_eq!(
        book.group_asks(dec!(1), Some(1)),
        IndexMap::from([(dec!(102), dec!(24))])
    );
}

#[rstest]
fn test_book_group_price_realistic() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let orders = vec![
        BookOrder::new(
            OrderSide::Buy,
            Price::from("100.00000"),
            Quantity::from(1000),
            1,
        ),
        BookOrder::new(
            OrderSide::Buy,
            Price::from("99.00000"),
            Quantity::from(2000),
            2,
        ),
        BookOrder::new(
            OrderSide::Buy,
            Price::from("98.00000"),
            Quantity::from(3000),
            3,
        ),
        BookOrder::new(
            OrderSide::Sell,
            Price::from("101.00000"),
            Quantity::from(1000),
            4,
        ),
        BookOrder::new(
            OrderSide::Sell,
            Price::from("102.00000"),
            Quantity::from(2000),
            5,
        ),
        BookOrder::new(
            OrderSide::Sell,
            Price::from("103.00000"),
            Quantity::from(3000),
            6,
        ),
    ];

    for (i, order) in orders.into_iter().enumerate() {
        book.add(order, 0, i as u64, 100.into());
    }

    let grouped_bids = book.group_bids(dec!(2), Some(10));
    let grouped_asks = book.group_asks(dec!(2), Some(10));

    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(100.0)), Some(&dec!(1000)));
    assert_eq!(grouped_bids.get(&dec!(98.0)), Some(&dec!(5000))); // 2000 + 3000 grouped
    assert_eq!(grouped_asks.get(&dec!(102.0)), Some(&dec!(3000))); // 1000 + 2000 grouped
    assert_eq!(grouped_asks.get(&dec!(104.0)), Some(&dec!(3000)));
}

#[rstest]
fn test_book_filtered_book_empty_own_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Add some orders to the public book
    let bid_order = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let ask_order = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        2,
    );

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    // No own book provided, filtered map should be identical to regular map
    let bids_filtered = book.bids_filtered_as_map(None, None, None, None, None);
    let asks_filtered = book.asks_filtered_as_map(None, None, None, None, None);

    let bids_regular = book.bids_as_map(None);
    let asks_regular = book.asks_as_map(None);

    assert_eq!(bids_filtered, bids_regular);
    assert_eq!(asks_filtered, asks_regular);
}

#[rstest]
fn test_book_filtered_book_with_own_orders() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let bid_order2 = BookOrder::new(OrderSide::Buy, Price::from("99.00"), Quantity::from(200), 2);

    let ask_order1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        3,
    );

    let ask_order2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from(200),
        4,
    );

    book.add(bid_order1, 0, 1, 1.into());
    book.add(bid_order2, 0, 2, 2.into());
    book.add(ask_order1, 0, 3, 3.into());
    book.add(ask_order2, 0, 4, 4.into());

    // Add own orders - half the size of public orders at the same levels
    let own_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(50),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let own_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(50),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    own_book.add(own_bid_order);
    own_book.add(own_ask_order);

    // Get filtered maps
    let bids_filtered = book.bids_filtered_as_map(None, Some(&own_book), None, None, None);
    let asks_filtered = book.asks_filtered_as_map(None, Some(&own_book), None, None, None);

    // Check that own order sizes are subtracted
    assert_eq!(bids_filtered.get(&dec!(100.00)), Some(&dec!(50))); // 100 - 50 = 50
    assert_eq!(bids_filtered.get(&dec!(99.00)), Some(&dec!(200))); // unchanged
    assert_eq!(asks_filtered.get(&dec!(101.00)), Some(&dec!(50))); // 100 - 50 = 50
    assert_eq!(asks_filtered.get(&dec!(102.00)), Some(&dec!(200))); // unchanged
}

#[rstest]
fn test_book_filtered_with_own_orders_exact_size() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let ask_order = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        2,
    );

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    // Add own orders with exact same size as public orders
    let own_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let own_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    own_book.add(own_bid_order);
    own_book.add(own_ask_order);

    // Get filtered maps
    let bids_filtered = book.bids_filtered_as_map(None, Some(&own_book), None, None, None);
    let asks_filtered = book.asks_filtered_as_map(None, Some(&own_book), None, None, None);

    // Price levels should be removed as resulting size is zero
    assert!(!bids_filtered.contains_key(&dec!(100.00)));
    assert!(!asks_filtered.contains_key(&dec!(101.00)));
}

#[rstest]
fn test_book_filtered_with_own_orders_larger_size() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let ask_order = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        2,
    );

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    // Add own orders with larger size than public orders
    let own_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(150),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let own_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(150),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    own_book.add(own_bid_order);
    own_book.add(own_ask_order);

    // Get filtered maps
    let bids_filtered = book.bids_filtered_as_map(None, Some(&own_book), None, None, None);
    let asks_filtered = book.asks_filtered_as_map(None, Some(&own_book), None, None, None);

    // Price levels should be removed as resulting size is zero or negative
    assert!(!bids_filtered.contains_key(&dec!(100.00)));
    assert!(!asks_filtered.contains_key(&dec!(101.00)));
}

#[rstest]
fn test_book_get_worst_price_for_quantity() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.010"),
        Quantity::from("2.0"),
        1,
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("2.000"),
        Quantity::from("1.0"),
        2,
    );

    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        3,
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("0.990"),
        Quantity::from("2.0"),
        4,
    );

    book.add(bid1, 0, 1, 2.into());
    book.add(bid2, 0, 1, 2.into());
    book.add(ask1, 0, 1, 2.into());
    book.add(ask2, 0, 1, 2.into());

    let qty = Quantity::from("1.5");

    assert_eq!(
        book.get_worst_px_for_quantity(qty, OrderSide::Buy),
        Some(Price::from("2.010"))
    );
    assert_eq!(
        book.get_worst_px_for_quantity(qty, OrderSide::Sell),
        Some(Price::from("0.990"))
    );
}

#[rstest]
fn test_book_get_worst_price_for_quantity_no_market() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let qty = Quantity::from(1);

    assert_eq!(book.get_worst_px_for_quantity(qty, OrderSide::Buy), None);
    assert_eq!(book.get_worst_px_for_quantity(qty, OrderSide::Sell), None);
}

#[rstest]
fn test_book_filtered_with_own_orders_different_level() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book at certain levels
    let bid_order = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let ask_order = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        2,
    );

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    // Add own orders at different price levels
    let own_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("99.00"),
        Quantity::from(50),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let own_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from(50),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    own_book.add(own_bid_order);
    own_book.add(own_ask_order);

    // Get filtered maps
    let bids_filtered = book.bids_filtered_as_map(None, Some(&own_book), None, None, None);
    let asks_filtered = book.asks_filtered_as_map(None, Some(&own_book), None, None, None);

    // Public book levels should be unchanged as own orders are at different levels
    assert_eq!(bids_filtered.get(&dec!(100.00)), Some(&dec!(100)));
    assert_eq!(asks_filtered.get(&dec!(101.00)), Some(&dec!(100)));
}

#[rstest]
fn test_book_filtered_with_synthetic_orders() {
    let instrument_yes_id = InstrumentId::from("YES.XNAS");
    let instrument_no_id = InstrumentId::from("NO.XNAS");
    let mut book = OrderBook::new(instrument_yes_id, BookType::L2_MBP);
    let mut synthetic_book = OwnOrderBook::new(instrument_no_id);
    let own_book = OwnOrderBook::new(instrument_yes_id);

    let bid_order = BookOrder::new(OrderSide::Buy, Price::from("0.40"), Quantity::from(100), 1);
    let ask_order = BookOrder::new(OrderSide::Sell, Price::from("0.60"), Quantity::from(100), 2);

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    let synthetic_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("SYN-ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("0.60"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let synthetic_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("SYN-BID-1"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("0.40"),
        Quantity::from(20),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    synthetic_book.add(synthetic_ask_order);
    synthetic_book.add(synthetic_bid_order);

    let combined_own = own_book.combined_with_opposite(&synthetic_book).unwrap();
    let bids_filtered = book.bids_filtered_as_map(Some(10), Some(&combined_own), None, None, None);
    let asks_filtered = book.asks_filtered_as_map(Some(10), Some(&combined_own), None, None, None);

    assert_eq!(bids_filtered.get(&dec!(0.40)), Some(&dec!(70))); // 100 - 30
    assert_eq!(asks_filtered.get(&dec!(0.60)), Some(&dec!(80))); // 100 - 20
}

#[rstest]
fn test_book_filtered_with_own_and_synthetic_orders() {
    let instrument_id = InstrumentId::from("YES.XNAS");
    let instrument_no_id = InstrumentId::from("NO.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);
    let mut synthetic_book = OwnOrderBook::new(instrument_no_id);

    // Public book levels
    let bid_order = BookOrder::new(OrderSide::Buy, Price::from("0.40"), Quantity::from(100), 1);
    let ask_order = BookOrder::new(OrderSide::Sell, Price::from("0.60"), Quantity::from(100), 2);

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    let own_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("OWN-BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("0.40"),
        Quantity::from(10),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let own_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("OWN-ASK-1"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("0.60"),
        Quantity::from(5),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    own_book.add(own_bid_order);
    own_book.add(own_ask_order);

    // Opposite side orders (parity transformed: ask@0.60 -> bid@0.40, bid@0.40 -> ask@0.60)
    let synthetic_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("SYN-ASK-1"),
        Some(VenueOrderId::from("3")),
        OrderSide::Sell,
        Price::from("0.60"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        3.into(),
        3.into(),
        3.into(),
        3.into(),
    );

    let synthetic_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("SYN-BID-1"),
        Some(VenueOrderId::from("4")),
        OrderSide::Buy,
        Price::from("0.40"),
        Quantity::from(20),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        4.into(),
        4.into(),
        4.into(),
        4.into(),
    );

    synthetic_book.add(synthetic_ask_order);
    synthetic_book.add(synthetic_bid_order);

    let combined_own = own_book.combined_with_opposite(&synthetic_book).unwrap();
    let bids_filtered = book.bids_filtered_as_map(Some(10), Some(&combined_own), None, None, None);
    let asks_filtered = book.asks_filtered_as_map(Some(10), Some(&combined_own), None, None, None);

    assert_eq!(bids_filtered.get(&dec!(0.40)), Some(&dec!(60))); // 100 - 10 - 30
    assert_eq!(asks_filtered.get(&dec!(0.60)), Some(&dec!(75))); // 100 - 5 - 20
}

#[rstest]
fn test_order_book_filtered_view_with_combined_own_orders() {
    let instrument_yes_id = InstrumentId::from("YES.XNAS");
    let instrument_no_id = InstrumentId::from("NO.XNAS");
    let mut public_book = OrderBook::new(instrument_yes_id, BookType::L2_MBP);
    let mut own_yes = OwnOrderBook::new(instrument_yes_id);
    let mut own_no = OwnOrderBook::new(instrument_no_id);

    public_book.add(
        BookOrder::new(OrderSide::Buy, Price::from("0.40"), Quantity::from(100), 1),
        0,
        1,
        1.into(),
    );
    public_book.add(
        BookOrder::new(OrderSide::Sell, Price::from("0.60"), Quantity::from(100), 2),
        0,
        2,
        2.into(),
    );

    own_yes.add(OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("OWN-BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("0.40"),
        Quantity::from(10),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    ));
    own_yes.add(OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("OWN-ASK-1"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("0.60"),
        Quantity::from(5),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    ));

    own_no.add(OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("NO-ASK-1"),
        Some(VenueOrderId::from("3")),
        OrderSide::Sell,
        Price::from("0.60"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        3.into(),
        3.into(),
        3.into(),
        3.into(),
    ));
    own_no.add(OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("NO-BID-1"),
        Some(VenueOrderId::from("4")),
        OrderSide::Buy,
        Price::from("0.40"),
        Quantity::from(20),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        4.into(),
        4.into(),
        4.into(),
        4.into(),
    ));

    let combined_own = own_yes.combined_with_opposite(&own_no).unwrap();
    let filtered = public_book.filtered_view(Some(&combined_own), Some(10), None, None, None);
    let bids = filtered.bids_as_map(None);
    let asks = filtered.asks_as_map(None);

    assert_eq!(bids.get(&dec!(0.40)), Some(&dec!(60))); // 100 - 10 - 30
    assert_eq!(asks.get(&dec!(0.60)), Some(&dec!(75))); // 100 - 5 - 20
}

#[rstest]
fn test_order_book_filtered_view_book_and_own_book_instrument_mismatch() {
    let instrument_yes_id = InstrumentId::from("YES.XNAS");
    let instrument_no_id = InstrumentId::from("NO.XNAS");
    let book = OrderBook::new(instrument_yes_id, BookType::L2_MBP);
    let own_book = OwnOrderBook::new(instrument_no_id);

    let result = book.filtered_view_checked(Some(&own_book), Some(10), None, None, None);

    assert_eq!(
        result,
        Err(BookViewError::InstrumentMismatch(
            instrument_yes_id,
            instrument_no_id
        ))
    );
}

#[rstest]
fn test_own_order_book_combined_with_opposite_instrument_must_differ() {
    let instrument_yes_id = InstrumentId::from("YES.XNAS");
    let own_book = OwnOrderBook::new(instrument_yes_id);
    let synthetic_book = OwnOrderBook::new(instrument_yes_id);

    let result = own_book.combined_with_opposite(&synthetic_book);

    assert_eq!(
        result,
        Err(BookViewError::OppositeInstrumentMatch(
            instrument_yes_id,
            instrument_yes_id
        ))
    );
}

#[rstest]
fn test_order_book_filtered_view_optional_books() {
    let instrument_id = InstrumentId::from("YES.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let bid_order = BookOrder::new(OrderSide::Buy, Price::from("0.40"), Quantity::from(100), 1);
    let ask_order = BookOrder::new(OrderSide::Sell, Price::from("0.60"), Quantity::from(200), 2);

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    let filtered = book
        .filtered_view_checked(None, None, None, None, None)
        .unwrap();

    assert_eq!(filtered.best_bid_size(), Some(Quantity::from(100)));
    assert_eq!(filtered.best_ask_size(), Some(Quantity::from(200)));
}

#[rstest]
fn test_order_book_filtered_view_keeps_all_l3_levels() {
    let instrument_id = InstrumentId::from("YES.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let orders = [
        (OrderSide::Buy, "0.40", 100),
        (OrderSide::Buy, "0.40", 50),
        (OrderSide::Buy, "0.39", 30),
        (OrderSide::Sell, "0.60", 200),
        (OrderSide::Sell, "0.61", 20),
        (OrderSide::Sell, "0.61", 10),
        (OrderSide::Sell, "0.62", 40),
        (OrderSide::Sell, "0.63", 15),
    ];

    for (order_id, (side, price, size)) in (1..).zip(orders) {
        let order = BookOrder::new(side, Price::from(price), Quantity::from(size), order_id);
        book.add(order, 0, order_id, order_id.into());
    }

    let filtered = book.filtered_view(None, None, None, None, None);

    assert_eq!(filtered.book_type, BookType::L3_MBO);
    assert_eq!(
        filtered.bids_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![(dec!(0.40), dec!(150)), (dec!(0.39), dec!(30))],
    );
    assert_eq!(
        filtered.asks_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![
            (dec!(0.60), dec!(200)),
            (dec!(0.61), dec!(30)),
            (dec!(0.62), dec!(40)),
            (dec!(0.63), dec!(15)),
        ],
    );
}

#[rstest]
fn test_order_book_filtered_view_preserves_metadata_when_empty() {
    let instrument_id = InstrumentId::from("YES.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    let bid_order = BookOrder::new(OrderSide::Buy, Price::from("0.40"), Quantity::from(100), 1);
    book.add(bid_order, 0, 42, 999.into());

    // Own order fully offsets the public level
    own_book.add(OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("OWN-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("0.40"),
        Quantity::from(100),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    ));

    let filtered = book.filtered_view(Some(&own_book), None, None, None, None);

    assert!(filtered.best_bid_price().is_none());
    assert_eq!(filtered.sequence, 42);
    assert_eq!(filtered.ts_last, UnixNanos::from(999));
}

#[rstest]
fn test_book_filtered_with_status_filter() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let ask_order = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        2,
    );

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    // Add multiple own orders with different statuses at same price
    let own_bid_accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let own_bid_submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(40),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    let own_ask_accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        3.into(),
        3.into(),
        3.into(),
        3.into(),
    );

    let own_ask_submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(40),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        4.into(),
        4.into(),
        4.into(),
        4.into(),
    );

    own_book.add(own_bid_accepted);
    own_book.add(own_bid_submitted);
    own_book.add(own_ask_accepted);
    own_book.add(own_ask_submitted);

    // Create a status filter for only ACCEPTED orders
    let mut status_filter = AHashSet::new();
    status_filter.insert(OrderStatus::Accepted);

    // Get filtered maps with status filter
    let bids_filtered =
        book.bids_filtered_as_map(None, Some(&own_book), Some(&status_filter), None, None);
    let asks_filtered =
        book.asks_filtered_as_map(None, Some(&own_book), Some(&status_filter), None, None);
    // Check that only ACCEPTED own orders are subtracted
    assert_eq!(bids_filtered.get(&dec!(100.00)), Some(&dec!(70))); // 100 - 30 = 70
    assert_eq!(asks_filtered.get(&dec!(101.00)), Some(&dec!(70))); // 100 - 30 = 70

    // Get filtered maps without status filter (should subtract all own orders)
    let bids_all_filtered = book.bids_filtered_as_map(None, Some(&own_book), None, None, None);
    let asks_all_filtered = book.asks_filtered_as_map(None, Some(&own_book), None, None, None);

    assert_eq!(bids_all_filtered.get(&dec!(100.00)), Some(&dec!(30))); // 100 - 30 - 40 = 30
    assert_eq!(asks_all_filtered.get(&dec!(101.00)), Some(&dec!(30))); // 100 - 30 - 40 = 30
}

#[rstest]
fn test_book_filtered_with_depth_limit() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book at multiple levels
    let bid_orders = [
        BookOrder::new(
            OrderSide::Buy,
            Price::from("100.00"),
            Quantity::from(100),
            1,
        ),
        BookOrder::new(OrderSide::Buy, Price::from("99.00"), Quantity::from(200), 2),
        BookOrder::new(OrderSide::Buy, Price::from("98.00"), Quantity::from(300), 3),
    ];

    let ask_orders = [
        BookOrder::new(
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from(100),
            4,
        ),
        BookOrder::new(
            OrderSide::Sell,
            Price::from("102.00"),
            Quantity::from(200),
            5,
        ),
        BookOrder::new(
            OrderSide::Sell,
            Price::from("103.00"),
            Quantity::from(300),
            6,
        ),
    ];

    for (i, order) in bid_orders.iter().enumerate() {
        book.add(*order, 0, i as u64, (i as u64).into());
    }

    for (i, order) in ask_orders.iter().enumerate() {
        book.add(
            *order,
            0,
            (i + bid_orders.len()) as u64,
            UnixNanos::from((i + bid_orders.len()) as u64),
        );
    }

    // Add own orders at some levels
    let own_bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(50),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        1.into(),
        1.into(),
        1.into(),
    );

    let own_ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(50),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        2.into(),
        2.into(),
        2.into(),
        2.into(),
    );

    own_book.add(own_bid_order);
    own_book.add(own_ask_order);

    // Get filtered maps with depth limit
    let bids_filtered = book.bids_filtered_as_map(Some(2), Some(&own_book), None, None, None);
    let asks_filtered = book.asks_filtered_as_map(Some(2), Some(&own_book), None, None, None);

    // Check that depth limit is respected and filtering still works
    assert_eq!(bids_filtered.len(), 2);
    assert_eq!(asks_filtered.len(), 2);

    assert_eq!(bids_filtered.get(&dec!(100.00)), Some(&dec!(50))); // 100 - 50 = 50
    assert_eq!(bids_filtered.get(&dec!(99.00)), Some(&dec!(200))); // unchanged
    assert_eq!(asks_filtered.get(&dec!(101.00)), Some(&dec!(50))); // 100 - 50 = 50
    assert_eq!(asks_filtered.get(&dec!(102.00)), Some(&dec!(200))); // unchanged

    // Third level should not be present due to depth limit
    assert!(!bids_filtered.contains_key(&dec!(98.00)));
    assert!(!asks_filtered.contains_key(&dec!(103.00)));
}

#[rstest]
fn test_book_filtered_with_accepted_buffer() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let ask_order = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        2,
    );

    book.add(bid_order, 0, 1, 1.into());
    book.add(ask_order, 0, 2, 2.into());

    // Current time is 1000 ns
    let now = UnixNanos::from(1000);

    // Add own orders with ACCEPTED status at different times
    // This order was accepted at time 900 ns (100 ns ago)
    let own_bid_recent = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-RECENT"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        900.into(), // ts_last is 100 ns ago
        900.into(), // ts_last is 100 ns ago
        800.into(),
        800.into(),
    );

    // This order was accepted at time 500 ns (500 ns ago)
    let own_bid_older = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-OLDER"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(40),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        500.into(), // ts_last is 500 ns ago
        500.into(), // ts_last is 500 ns ago
        400.into(),
        400.into(),
    );

    // This order was accepted at time 900 ns (100 ns ago)
    let own_ask_recent = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-RECENT"),
        Some(VenueOrderId::from("3")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        900.into(), // ts_last is 100 ns ago
        900.into(), // ts_last is 100 ns ago
        800.into(),
        800.into(),
    );

    // This order was accepted at time 500 ns (500 ns ago)
    let own_ask_older = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-OLDER"),
        Some(VenueOrderId::from("4")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(40),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        500.into(), // ts_last is 500 ns ago
        500.into(), // ts_last is 500 ns ago
        400.into(),
        400.into(),
    );

    own_book.add(own_bid_recent);
    own_book.add(own_bid_older);
    own_book.add(own_ask_recent);
    own_book.add(own_ask_older);

    // Status filter for ACCEPTED orders only
    let mut status_filter = AHashSet::new();
    status_filter.insert(OrderStatus::Accepted);

    // Test with a 200 ns buffer - only orders accepted before 800 ns should be filtered
    let accepted_buffer = 200;

    // Get filtered maps with accepted_buffer
    let bids_filtered = book.bids_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter),
        Some(accepted_buffer),
        Some(now.into()),
    );

    let asks_filtered = book.asks_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter),
        Some(accepted_buffer),
        Some(now.into()),
    );

    // Only older orders should be filtered out, recent orders should still be included
    // 100 - 40 = 60 (only older order subtracted)
    assert_eq!(bids_filtered.get(&dec!(100.00)), Some(&dec!(60)));
    assert_eq!(asks_filtered.get(&dec!(101.00)), Some(&dec!(60)));

    // Test with a 50 ns buffer - all orders should be filtered
    let short_buffer = 50;

    let bids_short_buffer = book.bids_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter),
        Some(short_buffer),
        Some(now.into()),
    );

    let asks_short_buffer = book.asks_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter),
        Some(short_buffer),
        Some(now.into()),
    );

    // All orders should be filtered out
    // 100 - 30 - 40 = 30
    assert_eq!(bids_short_buffer.get(&dec!(100.00)), Some(&dec!(30)));
    assert_eq!(asks_short_buffer.get(&dec!(101.00)), Some(&dec!(30)));

    // Test with a 600 ns buffer - no orders should be filtered
    let long_buffer = 600;

    let bids_long_buffer = book.bids_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter),
        Some(long_buffer),
        Some(now.into()),
    );

    let asks_long_buffer = book.asks_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter),
        Some(long_buffer),
        Some(now.into()),
    );

    // No orders should be filtered out (all too recent)
    assert_eq!(bids_long_buffer.get(&dec!(100.00)), Some(&dec!(100)));
    assert_eq!(asks_long_buffer.get(&dec!(101.00)), Some(&dec!(100)));
}

#[rstest]
fn test_book_filtered_with_accepted_buffer_mixed_statuses() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    book.add(bid_order, 0, 1, 1.into());

    // Current time is 1000 ns
    let now = UnixNanos::from(1000);

    // Add own orders with different statuses
    let own_bid_accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-ACCEPTED"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(20),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        500.into(), // ts_last is 500 ns ago
        500.into(), // ts_last is 500 ns ago
        400.into(),
        400.into(),
    );

    let own_bid_submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-SUBMITTED"),
        None,
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(30),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        500.into(),
        500.into(),
        400.into(),
        400.into(),
    );

    own_book.add(own_bid_accepted);
    own_book.add(own_bid_submitted);

    // Test with no status filter but with accepted buffer
    // Buffer of 300 ns means orders accepted before 700 ns should be filtered
    let accepted_buffer = 300;

    let bids_filtered = book.bids_filtered_as_map(
        None,
        Some(&own_book),
        None,
        Some(accepted_buffer),
        Some(now.into()),
    );

    // ACCEPTED order should be filtered (500 + 300 = 800 < 1000)
    // SUBMITTED order is always filtered when no status filter
    // 100 - 20 - 30 = 50
    assert_eq!(bids_filtered.get(&dec!(100.00)), Some(&dec!(50)));

    // Now test with a status filter for SUBMITTED only
    let mut status_filter = AHashSet::new();
    status_filter.insert(OrderStatus::Submitted);

    let bids_filtered_submitted = book.bids_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter),
        Some(accepted_buffer),
        Some(now.into()),
    );

    // Only the SUBMITTED order matches the status filter and acceptance buffer.
    // 100 - 30 = 70
    assert_eq!(bids_filtered_submitted.get(&dec!(100.00)), Some(&dec!(70)));

    // Now test with a status filter for both SUBMITTED and ACCEPTED
    let mut status_filter_both = AHashSet::new();
    status_filter_both.insert(OrderStatus::Submitted);
    status_filter_both.insert(OrderStatus::Accepted);

    let bids_filtered_both = book.bids_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter_both),
        Some(accepted_buffer),
        Some(now.into()),
    );

    // Both orders match the status filter and acceptance buffer.
    // 100 - 20 - 30 = 50
    assert_eq!(bids_filtered_both.get(&dec!(100.00)), Some(&dec!(50)));

    // Test with a longer buffer that excludes both orders.
    let long_buffer = 600;

    let bids_filtered_long_buffer = book.bids_filtered_as_map(
        None,
        Some(&own_book),
        Some(&status_filter_both),
        Some(long_buffer),
        Some(now.into()),
    );

    assert_eq!(
        bids_filtered_long_buffer.get(&dec!(100.00)),
        Some(&dec!(100))
    );
}

#[rstest]
fn test_book_group_bids_filtered_empty_own_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Add some orders to the public book
    let bid_order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let bid_order2 = BookOrder::new(OrderSide::Buy, Price::from("99.50"), Quantity::from(200), 2);
    let bid_order3 = BookOrder::new(OrderSide::Buy, Price::from("99.00"), Quantity::from(300), 3);

    book.add(bid_order1, 0, 1, 1.into());
    book.add(bid_order2, 0, 2, 2.into());
    book.add(bid_order3, 0, 3, 3.into());

    // Group bids with no own book
    let grouped_bids = book.group_bids_filtered(dec!(1.0), None, None, None, None, None);

    // Manually group the expected result
    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(100.0)), Some(&dec!(100)));
    assert_eq!(grouped_bids.get(&dec!(99.0)), Some(&dec!(500))); // 200 + 300 = 500
}

#[rstest]
fn test_book_group_asks_filtered_empty_own_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Add some orders to the public book
    let ask_order1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        1,
    );

    let ask_order2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.50"),
        Quantity::from(200),
        2,
    );

    let ask_order3 = BookOrder::new(
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from(300),
        3,
    );

    book.add(ask_order1, 0, 1, 1.into());
    book.add(ask_order2, 0, 2, 2.into());
    book.add(ask_order3, 0, 3, 3.into());

    // Group asks with no own book - check that is_bid flag is correctly set to false
    let grouped_asks = book.group_asks_filtered(dec!(1.0), None, None, None, None, None);

    // Manually group the expected result
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_asks.get(&dec!(101.0)), Some(&dec!(100)));
    assert_eq!(grouped_asks.get(&dec!(102.0)), Some(&dec!(500)));
}

#[rstest]
fn test_book_group_bids_filtered_with_own_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let bid_order2 = BookOrder::new(OrderSide::Buy, Price::from("99.00"), Quantity::from(200), 2);

    book.add(bid_order1, 0, 1, 1.into());
    book.add(bid_order2, 0, 2, 2.into());

    // Add own orders
    let own_bid_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("40"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let own_bid_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("99.00"),
        Quantity::from("50"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    own_book.add(own_bid_order1);
    own_book.add(own_bid_order2);

    // Group bids with own book
    let grouped_bids = book.group_bids_filtered(dec!(1.0), None, Some(&own_book), None, None, None);

    // Verify that own orders are correctly filtered from the grouped results
    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(100.0)), Some(&dec!(60))); // 100 - 40 = 60
    assert_eq!(grouped_bids.get(&dec!(99.0)), Some(&dec!(150))); // 200 - 50 = 150
}

#[rstest]
fn test_book_group_asks_filtered_with_own_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let ask_order1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(100),
        1,
    );

    let ask_order2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from(200),
        2,
    );

    book.add(ask_order1, 0, 1, 1.into());
    book.add(ask_order2, 0, 2, 2.into());

    // Add own orders
    let own_ask_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("40"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let own_ask_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from("50"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    own_book.add(own_ask_order1);
    own_book.add(own_ask_order2);

    // Group asks with own book
    let grouped_asks = book.group_asks_filtered(dec!(1.0), None, Some(&own_book), None, None, None);

    // Verify that own orders are correctly filtered from the grouped results
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_asks.get(&dec!(101.0)), Some(&dec!(60))); // 100 - 40 = 60
    assert_eq!(grouped_asks.get(&dec!(102.0)), Some(&dec!(150))); // 200 - 50 = 150
}

#[rstest]
fn test_book_group_filtered_with_depth_subtracts_own_orders_within_depth() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    for (order_id, side, price) in [
        (1, OrderSide::Buy, "100.00"),
        (2, OrderSide::Buy, "99.00"),
        (3, OrderSide::Sell, "103.00"),
        (4, OrderSide::Sell, "104.00"),
    ] {
        let order = BookOrder::new(side, Price::from(price), Quantity::from(10), order_id);
        book.add(order, 0, order_id, order_id.into());
    }

    // Better-priced own orders not yet in the public book sit beside resting ones
    for (client_order_id, side, price, size) in [
        ("BID-NEW", OrderSide::Buy, "101.00", 1),
        ("BID-REST", OrderSide::Buy, "100.00", 5),
        ("ASK-NEW", OrderSide::Sell, "102.00", 1),
        ("ASK-REST", OrderSide::Sell, "103.00", 4),
    ] {
        own_book.add(OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from(client_order_id),
            None,
            side,
            Price::from(price),
            Quantity::from(size),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ));
    }

    let grouped_bids =
        book.group_bids_filtered(dec!(1.0), Some(1), Some(&own_book), None, None, None);
    let grouped_asks =
        book.group_asks_filtered(dec!(1.0), Some(1), Some(&own_book), None, None, None);

    assert_eq!(grouped_bids, IndexMap::from([(dec!(100), dec!(5))]));
    assert_eq!(grouped_asks, IndexMap::from([(dec!(103), dec!(6))]));
}

#[rstest]
fn test_book_group_with_status_filter() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Add orders to the public book
    let bid_order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    book.add(bid_order1, 0, 1, 1.into());

    // Add own orders with different statuses
    let own_accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("40"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let own_submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("30"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    own_book.add(own_accepted);
    own_book.add(own_submitted);

    // Create a status filter for ACCEPTED orders only
    let mut status_filter = AHashSet::new();
    status_filter.insert(OrderStatus::Accepted);

    // Group with status filter
    let grouped_bids = book.group_bids_filtered(
        dec!(1.0),
        None,
        Some(&own_book),
        Some(&status_filter),
        None,
        None,
    );

    // Verify that only ACCEPTED own orders are filtered out
    assert_eq!(grouped_bids.len(), 1);
    assert_eq!(grouped_bids.get(&dec!(100.0)), Some(&dec!(60))); // 100 - 40 = 60 (only ACCEPTED is filtered)
}

#[rstest]
#[case(None)]
#[case(Some(OrderSide::Buy))]
#[case(Some(OrderSide::Sell))]
fn test_book_clear_stale_levels_not_crossed(#[case] side: Option<OrderSide>) {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Add normal, non-crossed levels
    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("99.00"),
        Quantity::from("10.0"),
        1,
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("98.00"),
        Quantity::from("20.0"),
        2,
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("10.0"),
        3,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from("20.0"),
        4,
    );

    book.add(bid1, 0, 1, 100.into());
    book.add(bid2, 0, 2, 200.into());
    book.add(ask1, 0, 3, 300.into());
    book.add(ask2, 0, 4, 400.into());

    let initial_update_count = book.update_count;
    let removed = book.clear_stale_levels(side);

    assert!(removed.is_none());
    assert_eq!(book.update_count, initial_update_count); // no increment when nothing removed
    assert_eq!(book.best_bid_price(), Some(Price::from("99.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("101.00")));
    assert_eq!(book.bids(None).count(), 2);
    assert_eq!(book.asks(None).count(), 2);
}

#[rstest]
#[case(None)]
fn test_book_clear_stale_levels_simple_crossed(#[case] side: Option<OrderSide>) {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Create a crossed book: best bid > best ask
    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("105.00"),
        Quantity::from("10.0"),
        1,
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("20.0"),
        2,
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("95.00"),
        Quantity::from("10.0"),
        3,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("110.00"),
        Quantity::from("20.0"),
        4,
    );

    book.add(bid1, 0, 1, 100.into());
    book.add(bid2, 0, 2, 200.into());
    book.add(ask1, 0, 3, 300.into());
    book.add(ask2, 0, 4, 400.into());

    let initial_update_count = book.update_count;
    let removed = book.clear_stale_levels(side);

    // Should remove:
    // - Bids with price >= 95 (original best ask): 105, 100
    // - Asks with price <= 105 (original best bid): 95
    assert!(removed.is_some());
    let removed_levels = removed.unwrap();
    assert_eq!(removed_levels.len(), 3); // 2 bid levels + 1 ask level
    assert_eq!(book.update_count, initial_update_count + 1); // Should increment once
    assert_eq!(book.best_bid_price(), None); // Both bids removed
    assert_eq!(book.best_ask_price(), Some(Price::from("110.00"))); // ask1 removed
    assert_eq!(book.bids(None).count(), 0);
    assert_eq!(book.asks(None).count(), 1);

    // Idempotence: second call should return None and not change counters
    let removed2 = book.clear_stale_levels(side);
    assert!(removed2.is_none());
    assert_eq!(book.update_count, initial_update_count + 1);
}

#[rstest]
fn test_book_clear_stale_levels_multiple_overlapping() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    // Create deeply crossed book with multiple overlapping levels
    // Bids: 110, 108, 105, 90
    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("110.00"),
        Quantity::from("10.0"),
        1,
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("108.00"),
        Quantity::from("20.0"),
        2,
    );

    let bid3 = BookOrder::new(
        OrderSide::Buy,
        Price::from("105.00"),
        Quantity::from("30.0"),
        3,
    );

    let bid4 = BookOrder::new(
        OrderSide::Buy,
        Price::from("90.00"),
        Quantity::from("40.0"),
        4,
    );

    // Asks: 95, 100, 103, 115
    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("95.00"),
        Quantity::from("10.0"),
        5,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.00"),
        Quantity::from("20.0"),
        6,
    );

    let ask3 = BookOrder::new(
        OrderSide::Sell,
        Price::from("103.00"),
        Quantity::from("30.0"),
        7,
    );

    let ask4 = BookOrder::new(
        OrderSide::Sell,
        Price::from("115.00"),
        Quantity::from("40.0"),
        8,
    );

    book.add(bid1, 0, 1, 100.into());
    book.add(bid2, 0, 2, 200.into());
    book.add(bid3, 0, 3, 300.into());
    book.add(bid4, 0, 4, 400.into());
    book.add(ask1, 0, 5, 500.into());
    book.add(ask2, 0, 6, 600.into());
    book.add(ask3, 0, 7, 700.into());
    book.add(ask4, 0, 8, 800.into());

    let removed = book.clear_stale_levels(None);

    // Should remove:
    // - Bids with price >= 95 (original best ask): 110, 108, 105
    // - Asks with price <= 110 (original best bid): 95, 100, 103
    assert!(removed.is_some());
    let removed_levels = removed.unwrap();
    assert_eq!(removed_levels.len(), 6); // 3 bid levels + 3 ask levels
    assert_eq!(book.best_bid_price(), Some(Price::from("90.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("115.00")));
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.asks(None).count(), 1);
}

#[rstest]
fn test_book_clear_stale_levels_with_multiple_orders_per_level() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Add orders at crossed price levels - in L2_MBP, later orders replace earlier ones at same price
    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("105.00"),
        Quantity::from("30.0"),
        1,
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("90.00"),
        Quantity::from("20.0"),
        2,
    );

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("95.00"),
        Quantity::from("25.0"),
        3,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("110.00"),
        Quantity::from("20.0"),
        4,
    );

    book.add(bid1, 0, 1, 100.into());
    book.add(bid2, 0, 2, 200.into());
    book.add(ask1, 0, 3, 300.into());
    book.add(ask2, 0, 4, 400.into());

    assert_eq!(book.best_bid_size(), Some(Quantity::from("30.0")));

    let removed = book.clear_stale_levels(None);

    // Should remove 1 bid level at 105 + 1 ask level at 95
    assert!(removed.is_some());
    let removed_levels = removed.unwrap();
    assert_eq!(removed_levels.len(), 2); // Count of price levels
    assert_eq!(book.best_bid_price(), Some(Price::from("90.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("110.00")));
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.asks(None).count(), 1);
}

#[rstest]
fn test_book_clear_stale_levels_side_sell_clears_asks_only() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Bids: 105, 100; Asks: 95, 110 (crossed)
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("105.00"),
            Quantity::from("10.0"),
            1,
        ),
        0,
        1,
        100.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("100.00"),
            Quantity::from("20.0"),
            2,
        ),
        0,
        2,
        200.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("95.00"),
            Quantity::from("10.0"),
            3,
        ),
        0,
        3,
        300.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("110.00"),
            Quantity::from("20.0"),
            4,
        ),
        0,
        4,
        400.into(),
    );

    let initial_update_count = book.update_count;

    let removed = book.clear_stale_levels(Some(OrderSide::Sell));
    assert!(removed.is_some());
    let removed_levels = removed.unwrap();
    assert_eq!(removed_levels.len(), 1); // removed ask at 95

    assert_eq!(book.update_count, initial_update_count + 1);
    assert_eq!(book.best_bid_price(), Some(Price::from("105.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("110.00")));
    assert_eq!(book.bids(None).count(), 2);
    assert_eq!(book.asks(None).count(), 1);
}

#[rstest]
fn test_book_clear_stale_levels_side_buy_clears_bids_only() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Bids: 110, 90; Asks: 100, 115 (crossed)
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("110.00"),
            Quantity::from("10.0"),
            1,
        ),
        0,
        1,
        100.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("90.00"),
            Quantity::from("20.0"),
            2,
        ),
        0,
        2,
        200.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("10.0"),
            3,
        ),
        0,
        3,
        300.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("115.00"),
            Quantity::from("20.0"),
            4,
        ),
        0,
        4,
        400.into(),
    );

    let initial_update_count = book.update_count;

    let removed = book.clear_stale_levels(Some(OrderSide::Buy));
    assert!(removed.is_some());
    let removed_levels = removed.unwrap();
    assert_eq!(removed_levels.len(), 1); // removed bid at 110

    assert_eq!(book.update_count, initial_update_count + 1);
    assert_eq!(book.best_bid_price(), Some(Price::from("90.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("100.00")));
    assert_eq!(book.bids(None).count(), 1);
    assert_eq!(book.asks(None).count(), 2);
}

#[rstest]
fn test_book_clear_stale_levels_multiple_crossed_each_side() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Bids: 110, 105, 102, 99, 95, 90
    // Asks: 100, 103, 106, 109, 112, 115

    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("110.00"),
            Quantity::from("10.0"),
            1,
        ),
        0,
        1,
        100.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("105.00"),
            Quantity::from("20.0"),
            2,
        ),
        0,
        2,
        200.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("102.00"),
            Quantity::from("30.0"),
            3,
        ),
        0,
        3,
        300.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("99.00"),
            Quantity::from("40.0"),
            4,
        ),
        0,
        4,
        400.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("95.00"),
            Quantity::from("50.0"),
            5,
        ),
        0,
        5,
        500.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("90.00"),
            Quantity::from("60.0"),
            6,
        ),
        0,
        6,
        600.into(),
    );

    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("15.0"),
            7,
        ),
        0,
        7,
        700.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("103.00"),
            Quantity::from("25.0"),
            8,
        ),
        0,
        8,
        800.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("106.00"),
            Quantity::from("35.0"),
            9,
        ),
        0,
        9,
        900.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("109.00"),
            Quantity::from("45.0"),
            10,
        ),
        0,
        10,
        1000.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("112.00"),
            Quantity::from("55.0"),
            11,
        ),
        0,
        11,
        1100.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("115.00"),
            Quantity::from("65.0"),
            12,
        ),
        0,
        12,
        1200.into(),
    );

    assert_eq!(book.best_bid_price(), Some(Price::from("110.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("100.00")));

    let removed = book.clear_stale_levels(None);
    assert!(removed.is_some());
    let removed_levels = removed.unwrap();

    // 3 bids >= 100 (best ask): 110, 105, 102
    // 4 asks <= 110 (best bid): 100, 103, 106, 109
    assert_eq!(removed_levels.len(), 7);

    // Verify order: bids first, then asks
    assert_eq!(removed_levels[0].price.value, Price::from("110.00"));
    assert_eq!(
        removed_levels[0].size_decimal(),
        rust_decimal::Decimal::from(10)
    );
    assert_eq!(removed_levels[1].price.value, Price::from("105.00"));
    assert_eq!(removed_levels[2].price.value, Price::from("102.00"));

    assert_eq!(removed_levels[3].price.value, Price::from("100.00"));
    assert_eq!(
        removed_levels[3].size_decimal(),
        rust_decimal::Decimal::from(15)
    );
    assert_eq!(removed_levels[4].price.value, Price::from("103.00"));
    assert_eq!(removed_levels[5].price.value, Price::from("106.00"));
    assert_eq!(removed_levels[6].price.value, Price::from("109.00"));

    assert_eq!(book.best_bid_price(), Some(Price::from("99.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("112.00")));
    assert_eq!(book.bids(None).count(), 3);
    assert_eq!(book.asks(None).count(), 2);

    // Test idempotence: calling clear_stale_levels again should return None
    // and not change the update count since the book is no longer crossed
    let update_count_before = book.update_count;
    let removed_again = book.clear_stale_levels(None);
    assert!(removed_again.is_none());
    assert_eq!(book.update_count, update_count_before);
}

#[rstest]
fn test_book_clear_stale_levels_multiple_crossed_side_specific() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Bids: 110, 105, 102, 99, 95, 90
    // Asks: 100, 103, 106, 109, 112, 115

    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("110.00"),
            Quantity::from("10.0"),
            1,
        ),
        0,
        1,
        100.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("105.00"),
            Quantity::from("20.0"),
            2,
        ),
        0,
        2,
        200.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("102.00"),
            Quantity::from("30.0"),
            3,
        ),
        0,
        3,
        300.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("99.00"),
            Quantity::from("40.0"),
            4,
        ),
        0,
        4,
        400.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("95.00"),
            Quantity::from("50.0"),
            5,
        ),
        0,
        5,
        500.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("90.00"),
            Quantity::from("60.0"),
            6,
        ),
        0,
        6,
        600.into(),
    );

    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("15.0"),
            7,
        ),
        0,
        7,
        700.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("103.00"),
            Quantity::from("25.0"),
            8,
        ),
        0,
        8,
        800.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("106.00"),
            Quantity::from("35.0"),
            9,
        ),
        0,
        9,
        900.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("109.00"),
            Quantity::from("45.0"),
            10,
        ),
        0,
        10,
        1000.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("112.00"),
            Quantity::from("55.0"),
            11,
        ),
        0,
        11,
        1100.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("115.00"),
            Quantity::from("65.0"),
            12,
        ),
        0,
        12,
        1200.into(),
    );

    // Test clearing only bids
    let removed = book.clear_stale_levels(Some(OrderSide::Buy));
    assert!(removed.is_some());
    let removed_levels = removed.unwrap();

    // Should remove only 3 bid levels
    assert_eq!(removed_levels.len(), 3);
    assert_eq!(removed_levels[0].price.value, Price::from("110.00"));
    assert_eq!(removed_levels[1].price.value, Price::from("105.00"));
    assert_eq!(removed_levels[2].price.value, Price::from("102.00"));

    // Asks remain untouched, bids cleaned
    assert_eq!(book.best_bid_price(), Some(Price::from("99.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("100.00")));
    assert_eq!(book.bids(None).count(), 3);
    assert_eq!(book.asks(None).count(), 6);
}

#[rstest]
fn test_book_clear_stale_levels_l1_mbp() {
    // Test that L1_MBP books are skipped
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    // Add some L1 data (note: in real L1_MBP, we'd use update_quote_tick)
    // But for this test, we just want to verify clear_stale_levels behavior

    let initial_update_count = book.update_count;

    // Even if we somehow had a crossed L1 book, it should return None
    let removed = book.clear_stale_levels(None);

    assert!(removed.is_none());
    // Verify update_count is unchanged (mirroring non-crossed test style)
    assert_eq!(book.update_count, initial_update_count);
}

#[rstest]
#[case::priced_gtc_limit(OrderType::Limit, TimeInForce::Gtc, Some("100.00"), None, false, true)]
#[case::market_without_price(OrderType::Market, TimeInForce::Gtc, None, None, false, false)]
#[case::priced_ioc_limit(OrderType::Limit, TimeInForce::Ioc, Some("100.00"), None, false, false)]
#[case::priced_fok_limit(OrderType::Limit, TimeInForce::Fok, Some("100.00"), None, false, false)]
#[case::emulated_limit(
    OrderType::Limit,
    TimeInForce::Gtc,
    Some("100.00"),
    Some(TriggerType::BidAsk),
    false,
    false
)]
#[case::quote_quantity_limit(OrderType::Limit, TimeInForce::Gtc, Some("100.00"), None, true, false)]
fn test_should_handle_own_book_order(
    #[case] order_type: OrderType,
    #[case] time_in_force: TimeInForce,
    #[case] price: Option<&str>,
    #[case] emulation_trigger: Option<TriggerType>,
    #[case] quote_quantity: bool,
    #[case] expected: bool,
) {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(InstrumentId::from("AAPL.XNAS"))
        .quantity(Quantity::from(10))
        .time_in_force(time_in_force)
        .quote_quantity(quote_quantity);

    if let Some(price) = price {
        builder.price(Price::from(price));
    }

    if let Some(trigger) = emulation_trigger {
        builder.emulation_trigger(trigger);
    }

    let order = builder.build();

    assert_eq!(should_handle_own_book_order(&order), expected);
}

#[fixture]
fn own_order() -> OwnBookOrder {
    let trader_id = TraderId::test_default();
    let client_order_id = ClientOrderId::from("O-123456789");
    let venue_order_id = None;
    let side = OrderSide::Buy;
    let price = Price::from("100.00");
    let size = Quantity::from("10");
    let order_type = OrderType::Limit;
    let time_in_force = TimeInForce::Gtc;
    let status = OrderStatus::Submitted;
    let ts_last = UnixNanos::from(2);
    let ts_accepted = UnixNanos::from(0);
    let ts_submitted = UnixNanos::from(2);
    let ts_init = UnixNanos::from(1);

    OwnBookOrder::new(
        trader_id,
        client_order_id,
        venue_order_id,
        side,
        price,
        size,
        order_type,
        time_in_force,
        status,
        ts_last,
        ts_accepted,
        ts_submitted,
        ts_init,
    )
}

#[rstest]
fn test_own_order_ordering_laws(own_order: OwnBookOrder) {
    let mut updated = own_order;
    updated.price = Price::from("101.00");
    updated.size = Quantity::from("5");
    updated.status = OrderStatus::Accepted;
    updated.ts_last = 20.into();
    updated.ts_accepted = 15.into();
    updated.ts_init = 10.into();

    assert_eq!(own_order, updated);
    assert_eq!(own_order.cmp(&updated), std::cmp::Ordering::Equal);

    let mut original_hasher = DefaultHasher::new();
    own_order.hash(&mut original_hasher);
    let mut updated_hasher = DefaultHasher::new();
    updated.hash(&mut updated_hasher);
    assert_eq!(original_hasher.finish(), updated_hasher.finish());

    let mut lower_id_later_timestamp = own_order;
    lower_id_later_timestamp.client_order_id = ClientOrderId::from("O-100");
    lower_id_later_timestamp.ts_init = 200.into();
    let mut higher_id_earlier_timestamp = own_order;
    higher_id_earlier_timestamp.client_order_id = ClientOrderId::from("O-200");
    higher_id_earlier_timestamp.ts_init = 100.into();

    assert!(lower_id_later_timestamp < higher_id_earlier_timestamp);

    let variants = [
        own_order,
        updated,
        lower_id_later_timestamp,
        higher_id_earlier_timestamp,
    ];

    for a in &variants {
        for b in &variants {
            assert_eq!(a == b, a.cmp(b).is_eq());
            assert_eq!(a.partial_cmp(b), Some(a.cmp(b)));
            assert_eq!(a.cmp(b), b.cmp(a).reverse());
        }
    }
}

#[rstest]
fn test_own_order_to_book_price(own_order: OwnBookOrder) {
    let book_price = own_order.to_book_price();
    assert_eq!(book_price.value, Price::from("100.00"));
    assert_eq!(book_price.side, OrderSide::Buy);
}

#[rstest]
fn test_own_order_exposure(own_order: OwnBookOrder) {
    let exposure = own_order.exposure();
    assert_eq!(exposure, 1000.0);
}

#[rstest]
fn test_own_order_signed_size(own_order: OwnBookOrder) {
    let own_order_buy = own_order;

    let own_order_sell = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-123456789"),
        Some(VenueOrderId::from("1")),
        OrderSide::Sell,
        Price::from("101.0"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::from(2),
        UnixNanos::from(0),
        UnixNanos::from(2),
        UnixNanos::from(1),
    );

    assert_eq!(own_order_buy.signed_size(), 10.0);
    assert_eq!(own_order_sell.signed_size(), -10.0);
}

#[rstest]
fn test_own_order_debug(own_order: OwnBookOrder) {
    assert_eq!(
        format!("{own_order:?}"),
        "OwnBookOrder(trader_id=TRADER-001, client_order_id=O-123456789, venue_order_id=None, side=BUY, price=100.00, size=10, order_type=LIMIT, time_in_force=GTC, status=SUBMITTED, ts_last=2, ts_accepted=0, ts_submitted=2, ts_init=1)"
    );
}

#[rstest]
fn test_own_order_display(own_order: OwnBookOrder) {
    assert_eq!(
        own_order.to_string(),
        "TRADER-001,O-123456789,None,BUY,100.00,10,LIMIT,GTC,SUBMITTED,2,0,2,1".to_string()
    );
}

#[rstest]
fn test_client_order_ids_empty_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let book = OwnOrderBook::new(instrument_id);

    let bid_ids = book.bid_client_order_ids();
    let ask_ids = book.ask_client_order_ids();

    assert!(bid_ids.is_empty());
    assert!(ask_ids.is_empty());

    let client_order_id = ClientOrderId::from("O-NONEXISTENT");
    assert!(!book.is_order_in_book(&client_order_id));
}

#[rstest]
fn test_client_order_ids_with_orders() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let bid_id1 = ClientOrderId::from("O-BID-1");
    let bid_id2 = ClientOrderId::from("O-BID-2");
    let ask_id1 = ClientOrderId::from("O-ASK-1");
    let ask_id2 = ClientOrderId::from("O-ASK-2");

    let bid_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        bid_id1,
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let bid_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        bid_id2,
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("99.00"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ask_id1,
        Some(VenueOrderId::from("3")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ask_id2,
        Some(VenueOrderId::from("4")),
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(bid_order1);
    book.add(bid_order2);
    book.add(ask_order1);
    book.add(ask_order2);

    let bid_ids = book.bid_client_order_ids();
    assert_eq!(bid_ids.len(), 2);
    assert!(bid_ids.contains(&bid_id1));
    assert!(bid_ids.contains(&bid_id2));
    assert!(!bid_ids.contains(&ask_id1));
    assert!(!bid_ids.contains(&ask_id2));

    let ask_ids = book.ask_client_order_ids();
    assert_eq!(ask_ids.len(), 2);
    assert!(ask_ids.contains(&ask_id1));
    assert!(ask_ids.contains(&ask_id2));
    assert!(!ask_ids.contains(&bid_id1));
    assert!(!ask_ids.contains(&bid_id2));

    assert!(book.is_order_in_book(&bid_id1));
    assert!(book.is_order_in_book(&bid_id2));
    assert!(book.is_order_in_book(&ask_id1));
    assert!(book.is_order_in_book(&ask_id2));
    assert!(!book.is_order_in_book(&ClientOrderId::from("O-NON-EXISTENT")));
}

#[rstest]
fn test_client_order_ids_after_operations() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let client_order_id = ClientOrderId::from("O-BID-1");

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        client_order_id,
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(order);

    assert!(book.is_order_in_book(&client_order_id));
    assert_eq!(book.bid_client_order_ids().len(), 1);

    book.delete(order).unwrap();

    assert!(!book.is_order_in_book(&client_order_id));
    assert!(book.bid_client_order_ids().is_empty());
}

#[rstest]
fn test_own_book_update_missing_order_errors() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let missing_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-MISSING"),
        None,
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("1"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        UnixNanos::from(1_u64),
        UnixNanos::default(),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );

    let error = book.update(missing_order).unwrap_err();

    assert_eq!(
        error,
        OwnBookError::OrderNotFoundInCache {
            client_order_id: ClientOrderId::from("O-MISSING"),
        }
    );
    assert_eq!(
        error.to_string(),
        "Own book order not found in cache: client_order_id=O-MISSING"
    );
}

#[rstest]
fn test_own_book_delete_missing_order_errors() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let missing_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-MISSING"),
        None,
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("1"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        UnixNanos::from(1_u64),
        UnixNanos::default(),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );

    let error = book.delete(missing_order).unwrap_err();

    assert_eq!(
        error,
        OwnBookError::OrderNotFoundInCache {
            client_order_id: ClientOrderId::from("O-MISSING"),
        }
    );
    assert_eq!(
        error.to_string(),
        "Own book order not found in cache: client_order_id=O-MISSING"
    );
}

#[rstest]
fn test_own_book_display() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OwnOrderBook::new(instrument_id);
    assert_eq!(
        book.to_string(),
        "OwnOrderBook(instrument_id=ETHUSDT-PERP.BINANCE, orders=0, update_count=0)"
    );
}

#[rstest]
fn test_own_order_book_equality_uses_instrument(own_order: OwnBookOrder) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);
    book.add(own_order);

    assert_eq!(book, OwnOrderBook::new(instrument_id));
    assert_ne!(book, OwnOrderBook::new(InstrumentId::from("MSFT.XNAS")));
}

#[rstest]
fn test_own_book_pprint() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OwnOrderBook::new(instrument_id);

    let order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("1.000"),
        Quantity::from("1.0"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("1.500"),
        Quantity::from("2.0"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order3 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-3"),
        Some(VenueOrderId::from("3")),
        OrderSide::Buy,
        Price::from("2.000"),
        Quantity::from("3.0"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order4 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-4"),
        Some(VenueOrderId::from("4")),
        OrderSide::Sell,
        Price::from("3.000"),
        Quantity::from("3.0"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order5 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-5"),
        Some(VenueOrderId::from("5")),
        OrderSide::Sell,
        Price::from("4.000"),
        Quantity::from("4.0"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order6 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-6"),
        Some(VenueOrderId::from("6")),
        OrderSide::Sell,
        Price::from("5.000"),
        Quantity::from("8.0"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(order1);
    book.add(order2);
    book.add(order3);
    book.add(order4);
    book.add(order5);
    book.add(order6);

    let pprint_output = book.pprint(3, None);
    let expected_output = "bid_levels: 3\n\
ask_levels: 3\n\
update_count: 6\n\
ts_last: 0\n\
╭───────┬───────┬───────╮\n\
│ bids  │ price │ asks  │\n\
├───────┼───────┼───────┤\n\
│       │ 5.000 │ [8.0] │\n\
│       │ 4.000 │ [4.0] │\n\
│       │ 3.000 │ [3.0] │\n\
│ [3.0] │ 2.000 │       │\n\
│ [2.0] │ 1.500 │       │\n\
│ [1.0] │ 1.000 │       │\n\
╰───────┴───────┴───────╯";

    assert_eq!(pprint_output, expected_output);
}

#[rstest]
fn test_own_book_level_size_and_exposure() {
    let mut level = OwnBookLevel::new(BookPrice::new(Price::from("100.00"), OrderSide::Buy));

    let order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    level.add(order1);
    level.add(order2);

    assert_eq!(level.len(), 2);
    assert_eq!(level.size(), 30.0);
    assert_eq!(level.exposure(), 3000.0);
}

#[rstest]
fn test_own_book_level_add_update_delete() {
    let mut level = OwnBookLevel::new(BookPrice::new(Price::from("100.00"), OrderSide::Buy));

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    level.add(order);
    assert_eq!(level.len(), 1);

    // Update the order to a new size
    let updated = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    level.update(updated);
    let orders = level.get_orders();
    assert_eq!(orders[0].size, Quantity::from("15"));

    // Delete the order
    level.delete(&ClientOrderId::from("O-1")).unwrap();
    assert!(level.is_empty());
}

#[rstest]
#[case::bid(OrderSide::Buy, std::cmp::Ordering::Greater)]
#[case::ask(OrderSide::Sell, std::cmp::Ordering::Less)]
fn test_own_book_level_comparisons(#[case] side: OrderSide, #[case] expected: std::cmp::Ordering) {
    let level0 = OwnBookLevel::new(BookPrice::new(Price::from("1.00"), side));
    let same = OwnBookLevel::new(BookPrice::new(Price::from("1.00"), side));
    let level1 = OwnBookLevel::new(BookPrice::new(Price::from("1.01"), side));

    assert_eq!(level0, same);
    assert_ne!(level0, level1);
    assert_eq!(level0.partial_cmp(&level1), Some(expected));
}

#[rstest]
fn test_own_book_level_add_bulk_preserves_fifo(own_order: OwnBookOrder) {
    let mut level = OwnBookLevel::new(own_order.to_book_price());
    let mut second = own_order;
    second.client_order_id = ClientOrderId::from("O-2");

    level.add_bulk(&[own_order, second]);

    assert_eq!(
        level
            .iter()
            .map(|order| order.client_order_id)
            .collect::<Vec<_>>(),
        vec![own_order.client_order_id, second.client_order_id]
    );
}

#[rstest]
fn test_own_book_level_update_inserts_missing_order() {
    let mut level = OwnBookLevel::new(BookPrice::new(Price::from("100.00"), OrderSide::Buy));

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        1.into(),
        2.into(),
        3.into(),
        4.into(),
    );

    level.update(order);

    assert_eq!(level.len(), 1);
    let inserted = level.first().unwrap();
    assert_eq!(inserted.trader_id, order.trader_id);
    assert_eq!(inserted.client_order_id, order.client_order_id);
    assert_eq!(inserted.venue_order_id, order.venue_order_id);
    assert_eq!(inserted.side, order.side);
    assert_eq!(inserted.price, order.price);
    assert_eq!(inserted.size, order.size);
    assert_eq!(inserted.order_type, order.order_type);
    assert_eq!(inserted.time_in_force, order.time_in_force);
    assert_eq!(inserted.status, order.status);
    assert_eq!(inserted.ts_last, order.ts_last);
    assert_eq!(inserted.ts_accepted, order.ts_accepted);
    assert_eq!(inserted.ts_submitted, order.ts_submitted);
    assert_eq!(inserted.ts_init, order.ts_init);
}

#[rstest]
fn test_own_book_level_delete_missing_order_errors() {
    let price = BookPrice::new(Price::from("100.00"), OrderSide::Buy);
    let mut level = OwnBookLevel::new(price);

    let error = level.delete(&ClientOrderId::from("O-MISSING")).unwrap_err();

    assert_eq!(
        error,
        OwnBookError::OrderNotFoundAtLevel {
            client_order_id: ClientOrderId::from("O-MISSING"),
            price,
        }
    );
    assert_eq!(
        error.to_string(),
        format!("Own book order not found at level: client_order_id=O-MISSING, price={price:?}")
    );
}

#[rstest]
fn test_own_book_ladder_display_and_debug(own_order: OwnBookOrder) {
    let empty = OwnBookLadder::new(OrderSide::Buy);
    let mut ladder = OwnBookLadder::new(OrderSide::Buy);
    ladder.add(own_order);

    assert_eq!(
        ladder.to_string(),
        "OwnBookLadder(side=BUY)\n  100.00 -> 1 orders\n"
    );
    assert_eq!(
        format!("{empty:?}"),
        "OwnBookLadder { side: Buy, levels: {}, cache: {} }"
    );
}

#[rstest]
fn test_own_book_audit_open_orders_logs_removed_order(own_order: OwnBookOrder) {
    let _guard = start_book_warn_capture();

    let mut book = OwnOrderBook::new(InstrumentId::from("AAPL.XNAS"));
    let mut stale = own_order;
    stale.client_order_id = ClientOrderId::from("O-AUDIT-STALE");
    book.add(own_order);
    book.add(stale);

    book.audit_open_orders(&AHashSet::from([own_order.client_order_id]));

    assert_eq!(
        BOOK_WARN_CAPTURE.take_records_matching(|message| message.contains("O-AUDIT-STALE")),
        vec![(
            Level::Warn,
            "Audit removing O-AUDIT-STALE from own book, absent from valid order IDs".to_string()
        )]
    );
    assert_eq!(book.bid_client_order_ids(), vec![own_order.client_order_id]);
}

#[rstest]
fn test_own_book_ladder_add_update_delete() {
    let mut ladder = OwnBookLadder::new(OrderSide::Buy);

    let order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    ladder.add(order1);
    ladder.add(order2);
    assert_eq!(ladder.len(), 1);
    assert_eq!(ladder.sizes(), 30.0);

    // Update order2 to a larger size
    let order2_updated = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("25"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    ladder.update(order2_updated).unwrap();
    assert_eq!(ladder.sizes(), 35.0);

    // Delete order1
    ladder.delete(order1).unwrap();
    assert_eq!(ladder.sizes(), 25.0);
}

#[rstest]
fn test_own_book_ladder_update_cached_level_missing_errors() {
    let mut ladder = OwnBookLadder::new(OrderSide::Buy);

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let price = order.to_book_price();
    ladder.add(order);
    ladder.levels.clear();

    let error = ladder.update(order).unwrap_err();

    assert_eq!(
        error,
        OwnBookError::CachedLevelMissing {
            client_order_id: ClientOrderId::from("O-1"),
            price,
        }
    );
    assert_eq!(
        error.to_string(),
        format!("Own book cached level missing: client_order_id=O-1, price={price:?}")
    );
}

#[rstest]
fn test_own_book_ladder_remove_cached_level_missing_errors() {
    let mut ladder = OwnBookLadder::new(OrderSide::Buy);
    let client_order_id = ClientOrderId::from("O-1");

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        client_order_id,
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let price = order.to_book_price();
    ladder.add(order);
    ladder.levels.clear();

    let error = ladder.remove(&client_order_id).unwrap_err();

    assert_eq!(
        error,
        OwnBookError::CachedLevelMissing {
            client_order_id,
            price,
        }
    );
    assert_eq!(
        error.to_string(),
        format!("Own book cached level missing: client_order_id=O-1, price={price:?}")
    );
}

#[rstest]
fn test_own_order_book_add_update_delete_clear() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let order_buy = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order_sell = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    // Add orders to respective ladders
    book.add(order_buy);
    book.add(order_sell);
    assert!(!book.bids.is_empty());
    assert!(!book.asks.is_empty());

    // Update buy order
    let order_buy_updated = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.update(order_buy_updated).unwrap();
    book.delete(order_sell).unwrap();

    assert_eq!(book.bids.sizes(), 15.0);
    assert!(book.asks.is_empty());

    // Clear the book
    book.clear();
    assert!(book.bids.is_empty());
    assert!(book.asks.is_empty());
}

#[rstest]
fn test_own_order_book_reset_clears_orders_and_metadata(own_order: OwnBookOrder) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);
    let mut ask = own_order;
    ask.client_order_id = ClientOrderId::from("O-ASK");
    ask.venue_order_id = Some(VenueOrderId::from("2"));
    ask.side = OrderSide::Sell;
    ask.price = Price::from("101.00");
    ask.ts_last = 3.into();

    book.add(own_order);
    book.add(ask);
    book.reset();

    assert_eq!(book.instrument_id, instrument_id);
    assert_eq!(book.ts_last, 0);
    assert_eq!(book.update_count, 0);
    assert!(book.bid_client_order_ids().is_empty());
    assert!(book.ask_client_order_ids().is_empty());
    assert!(book.bids.is_empty());
    assert!(book.asks.is_empty());
}

#[rstest]
#[case::same_price("100.00")]
#[case::new_price("101.00")]
fn test_own_order_book_zero_size_update_removes_order(
    own_order: OwnBookOrder,
    #[case] price: &str,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);
    book.add(own_order);

    let mut update = own_order;
    update.price = Price::from(price);
    update.size = Quantity::zero(own_order.size.precision);
    update.ts_last = 10.into();
    book.update(update).unwrap();

    assert_eq!(book.ts_last, 10);
    assert_eq!(book.update_count, 2);
    assert!(book.bid_client_order_ids().is_empty());
    assert!(book.bids.is_empty());
    assert!(book.asks.is_empty());
}

#[rstest]
fn test_own_order_book_add_existing_order_at_new_price_moves_order(own_order: OwnBookOrder) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);
    let mut other = own_order;
    other.client_order_id = ClientOrderId::from("O-OTHER");
    let mut moved = own_order;
    moved.price = Price::from("101.00");

    book.add(own_order);
    book.add(other);
    book.add(moved);

    let levels = book
        .bids()
        .map(|level| {
            let orders = level
                .iter()
                .map(|order| (order.client_order_id, order.price))
                .collect::<Vec<_>>();
            (level.price.value, orders)
        })
        .collect::<Vec<_>>();

    assert_eq!(
        levels,
        vec![
            (
                Price::from("101.00"),
                vec![(own_order.client_order_id, Price::from("101.00"))],
            ),
            (
                Price::from("100.00"),
                vec![(other.client_order_id, Price::from("100.00"))],
            ),
        ],
    );
    assert_eq!(
        book.bid_client_order_ids(),
        vec![other.client_order_id, own_order.client_order_id],
    );
    assert_eq!(book.update_count, 3);
}

#[rstest]
fn test_own_order_book_bids_and_asks_as_map() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(order1);
    book.add(order2);
    let bids_map = book.bids_as_map(None, None, None);
    let asks_map = book.asks_as_map(None, None, None);

    assert_eq!(bids_map.len(), 1);
    let bid_price = Price::from("100.00").as_decimal();
    let bid_orders = bids_map.get(&bid_price).unwrap();
    assert_eq!(bid_orders.len(), 1);
    assert_eq!(bid_orders[0], order1);

    assert_eq!(asks_map.len(), 1);
    let ask_price = Price::from("101.00").as_decimal();
    let ask_orders = asks_map.get(&ask_price).unwrap();
    assert_eq!(ask_orders.len(), 1);
    assert_eq!(ask_orders[0], order2);
}

#[rstest]
fn test_own_order_book_missing_ts_now_skips_acceptance_filter() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::max(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(order);

    // `ts_accepted` is deliberately `UnixNanos::max()` rather than a value derived from
    // the current wall clock, so the assertion cannot pass by accident of when it runs.
    let unfiltered = book.bids_as_map(None, None, None);
    let filtered = book.bids_as_map(None, None, Some(0));

    assert_eq!(unfiltered.get(&dec!(100.00)), Some(&vec![order]));
    assert!(filtered.is_empty());
}

#[rstest]
fn test_own_order_book_acceptance_buffer_overflow_excludes_order() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::max(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(order);

    // `ts_accepted + accepted_buffer_ns` overflows, so the order can never become
    // eligible and is excluded rather than panicking on the addition.
    let overflowed = book.bids_as_map(None, Some(1), Some(u64::MAX));

    assert!(overflowed.is_empty());
}

#[rstest]
#[should_panic(expected = "ts_now must be provided when accepted_buffer_ns > 0")]
fn test_own_order_book_positive_accepted_buffer_without_ts_now_panics() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let book = OwnOrderBook::new(instrument_id);

    let _ = book.bids_as_map(None, Some(1), None);
}

#[rstest]
fn test_own_order_book_zero_accepted_buffer_without_ts_now_skips_acceptance_filter(
    own_order: OwnBookOrder,
) {
    let mut book = OwnOrderBook::new(InstrumentId::from("AAPL.XNAS"));
    book.add(own_order);

    let quantities = book.bid_quantity(None, None, None, Some(0), None);

    assert_eq!(
        quantities.into_iter().collect::<Vec<_>>(),
        vec![(dec!(100.00), dec!(10))],
    );
}

#[rstest]
#[case::bids(OrderSide::Buy)]
#[case::asks(OrderSide::Sell)]
fn test_own_order_book_quantity_omits_zero_size_levels(
    own_order: OwnBookOrder,
    #[case] side: OrderSide,
) {
    let mut book = OwnOrderBook::new(InstrumentId::from("AAPL.XNAS"));
    let mut order = own_order;
    order.side = side;
    let mut zero_order = order;
    zero_order.client_order_id = ClientOrderId::from("O-ZERO");
    zero_order.price = Price::from("101.00");
    zero_order.size = Quantity::zero(0);
    book.add(order);
    book.add(zero_order);
    let quantities = match side {
        OrderSide::Buy => book.bid_quantity(None, None, None, None, None),
        OrderSide::Sell => book.ask_quantity(None, None, None, None, None),
    };

    assert_eq!(
        quantities.into_iter().collect::<Vec<_>>(),
        vec![(dec!(100.00), dec!(10))],
    );
}

#[rstest]
fn test_own_book_grouped_pprint_includes_future_accepted_order() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("123.45"),
        Quantity::from("17"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::max(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(order);

    let output = book.pprint(3, Some(dec!(0.01)));

    assert!(output.contains("123.45"));
    assert!(output.contains("17"));
}

#[rstest]
fn test_own_order_book_quantity_empty_levels() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let book = OwnOrderBook::new(instrument_id);

    let bid_quantities = book.bid_quantity(None, None, None, None, None);
    let ask_quantities = book.ask_quantity(None, None, None, None, None);

    assert!(bid_quantities.is_empty());
    assert!(ask_quantities.is_empty());
}

#[rstest]
fn test_own_order_book_bid_ask_quantity() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    // Add multiple orders at the same price level (bids)
    let bid_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let bid_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    // Add an order at a different price level (bids)
    let bid_order3 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-3"),
        Some(VenueOrderId::from("3")),
        OrderSide::Buy,
        Price::from("99.50"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    // Add orders at different price levels (asks)
    let ask_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-4"),
        Some(VenueOrderId::from("4")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("12"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-5"),
        Some(VenueOrderId::from("5")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("8"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(bid_order1);
    book.add(bid_order2);
    book.add(bid_order3);
    book.add(ask_order1);
    book.add(ask_order2);

    let bid_quantities = book.bid_quantity(None, None, None, None, None);
    assert_eq!(bid_quantities.len(), 2);
    assert_eq!(bid_quantities.get(&dec!(100.00)), Some(&dec!(25)));
    assert_eq!(bid_quantities.get(&dec!(99.50)), Some(&dec!(20)));

    let ask_quantities = book.ask_quantity(None, None, None, None, None);
    assert_eq!(ask_quantities.len(), 1);
    assert_eq!(ask_quantities.get(&dec!(101.00)), Some(&dec!(20)));
}

#[rstest]
fn test_own_order_book_ungrouped_quantity_respects_depth() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    let specs = [
        (1, OrderSide::Buy, 10_000, 1_000),
        (2, OrderSide::Buy, 9_900, 2_000),
        (3, OrderSide::Buy, 9_800, 3_000),
        (4, OrderSide::Sell, 10_100, 1_100),
        (5, OrderSide::Sell, 10_200, 2_200),
        (6, OrderSide::Sell, 10_300, 3_300),
    ];

    for (sequence, side, price_cents, size_cents) in specs {
        book.add(
            OwnBookOrderSpec {
                id: sequence,
                side,
                price_cents,
                size_cents,
                status: OrderStatus::Accepted,
                ts_accepted: 0,
            }
            .to_order(u64::from(sequence)),
        );
    }

    assert_eq!(
        book.bid_quantity(None, Some(2), None, None, None),
        IndexMap::from([(dec!(100.00), dec!(10.00)), (dec!(99.00), dec!(20.00))])
    );
    assert_eq!(
        book.ask_quantity(None, Some(2), None, None, None),
        IndexMap::from([(dec!(101.00), dec!(11.00)), (dec!(102.00), dec!(22.00))])
    );
}

#[rstest]
#[case::zero(Decimal::ZERO)]
#[case::negative(dec!(-1))]
fn test_own_order_book_quantity_rejects_non_positive_group_size(
    own_order: OwnBookOrder,
    #[case] group_size: Decimal,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);
    let mut ask = own_order;
    ask.client_order_id = ClientOrderId::from("O-ASK");
    ask.side = OrderSide::Sell;
    ask.price = Price::from("101.00");
    book.add(own_order);
    book.add(ask);

    assert_eq!(
        book.bid_quantity(None, None, Some(group_size), None, None),
        IndexMap::new()
    );
    assert_eq!(
        book.ask_quantity(None, None, Some(group_size), None, None),
        IndexMap::new()
    );
}

#[rstest]
fn test_status_filtering_bids_as_map() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    // Create orders with different statuses
    let submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        None,
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let canceled = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-3"),
        Some(VenueOrderId::from("3")),
        OrderSide::Buy,
        Price::from("99.50"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Canceled,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(submitted);
    book.add(accepted);
    book.add(canceled);

    // Test with no filter (should include all orders)
    let all_orders = book.bids_as_map(None, None, None);
    assert_eq!(all_orders.len(), 2); // Two price levels
    assert_eq!(all_orders.get(&dec!(100.00)).unwrap().len(), 2); // Two orders at 100.00
    assert_eq!(all_orders.get(&dec!(99.50)).unwrap().len(), 1); // One order at 99.50

    // Filter for just SUBMITTED status
    let mut filter_submitted = AHashSet::new();
    filter_submitted.insert(OrderStatus::Submitted);
    let submitted_orders = book.bids_as_map(Some(&filter_submitted), None, None);
    assert_eq!(submitted_orders.len(), 1); // One price level
    assert_eq!(submitted_orders.get(&dec!(100.00)).unwrap().len(), 1); // One order at 100.00
    assert_eq!(
        submitted_orders.get(&dec!(100.00)).unwrap()[0].status,
        OrderStatus::Submitted
    );
    assert!(submitted_orders.get(&dec!(99.50)).is_none()); // No SUBMITTED orders at 99.50

    // Filter for ACCEPTED and CANCELED statuses
    let mut filter_accepted_canceled = AHashSet::new();
    filter_accepted_canceled.insert(OrderStatus::Accepted);
    filter_accepted_canceled.insert(OrderStatus::Canceled);
    let accepted_canceled_orders = book.bids_as_map(Some(&filter_accepted_canceled), None, None);
    assert_eq!(accepted_canceled_orders.len(), 2); // Two price levels
    assert_eq!(
        accepted_canceled_orders.get(&dec!(100.00)).unwrap().len(),
        1
    ); // One ACCEPTED at 100.00
    assert_eq!(accepted_canceled_orders.get(&dec!(99.50)).unwrap().len(), 1); // One CANCELED at 99.50

    // Filter for non-existent status
    let mut filter_filled = AHashSet::new();
    filter_filled.insert(OrderStatus::Filled);
    let filled_orders = book.bids_as_map(Some(&filter_filled), None, None);
    assert_eq!(filled_orders.len(), 0); // No orders match
}

#[rstest]
fn test_status_filtering_asks_as_map() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    // Create orders with different statuses
    let submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        None,
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(submitted);
    book.add(accepted);

    // Test with no filter (should include all orders)
    let all_orders = book.asks_as_map(None, None, None);
    assert_eq!(all_orders.len(), 1); // One price level
    assert_eq!(all_orders.get(&dec!(101.00)).unwrap().len(), 2); // Two orders at 101.00

    // Filter for just SUBMITTED status
    let mut filter_submitted = AHashSet::new();
    filter_submitted.insert(OrderStatus::Submitted);
    let submitted_orders = book.asks_as_map(Some(&filter_submitted), None, None);
    assert_eq!(submitted_orders.len(), 1); // One price level
    assert_eq!(submitted_orders.get(&dec!(101.00)).unwrap().len(), 1); // One order at 101.00
    assert_eq!(
        submitted_orders.get(&dec!(101.00)).unwrap()[0].status,
        OrderStatus::Submitted
    );
}

#[rstest]
fn test_status_filtering_bid_quantity() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    // Create orders with different statuses at same price
    let submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        None,
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let canceled = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-3"),
        Some(VenueOrderId::from("3")),
        OrderSide::Buy,
        Price::from("99.50"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Canceled,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(submitted);
    book.add(accepted);
    book.add(canceled);

    // Test with no filter (should include all orders)
    let all_quantities = book.bid_quantity(None, None, None, None, None);
    assert_eq!(all_quantities.len(), 2); // Two price levels
    assert_eq!(all_quantities.get(&dec!(100.00)), Some(&dec!(25))); // 10 + 15 = 25
    assert_eq!(all_quantities.get(&dec!(99.50)), Some(&dec!(20))); // 20

    // Filter for just SUBMITTED status
    let mut filter_submitted = AHashSet::new();
    filter_submitted.insert(OrderStatus::Submitted);
    let submitted_quantities = book.bid_quantity(Some(&filter_submitted), None, None, None, None);
    assert_eq!(submitted_quantities.len(), 1); // One price level
    assert_eq!(submitted_quantities.get(&dec!(100.00)), Some(&dec!(10))); // 10
    assert!(submitted_quantities.get(&dec!(99.50)).is_none()); // No SUBMITTED orders at 99.50

    // Filter for ACCEPTED and CANCELED statuses
    let mut filter_accepted_canceled = AHashSet::new();
    filter_accepted_canceled.insert(OrderStatus::Accepted);
    filter_accepted_canceled.insert(OrderStatus::Canceled);
    let accepted_canceled_quantities =
        book.bid_quantity(Some(&filter_accepted_canceled), None, None, None, None);
    assert_eq!(accepted_canceled_quantities.len(), 2); // Two price levels
    assert_eq!(
        accepted_canceled_quantities.get(&dec!(100.00)),
        Some(&dec!(15))
    ); // 15
    assert_eq!(
        accepted_canceled_quantities.get(&dec!(99.50)),
        Some(&dec!(20))
    ); // 20
}

#[rstest]
fn test_status_filtering_ask_quantity() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    // Create orders with different statuses
    let submitted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-1"),
        None,
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Submitted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let accepted = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let canceled = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("O-3"),
        Some(VenueOrderId::from("3")),
        OrderSide::Sell,
        Price::from("102.00"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Canceled,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(submitted);
    book.add(accepted);
    book.add(canceled);

    // Test with no filter (should include all orders)
    let all_quantities = book.ask_quantity(None, None, None, None, None);
    assert_eq!(all_quantities.len(), 2); // Two price levels
    assert_eq!(all_quantities.get(&dec!(101.00)), Some(&dec!(25))); // 10 + 15 = 25
    assert_eq!(all_quantities.get(&dec!(102.00)), Some(&dec!(20))); // 20

    // Filter for just SUBMITTED status
    let mut filter_submitted = AHashSet::new();
    filter_submitted.insert(OrderStatus::Submitted);
    let submitted_quantities = book.ask_quantity(Some(&filter_submitted), None, None, None, None);
    assert_eq!(submitted_quantities.len(), 1); // One price level
    assert_eq!(submitted_quantities.get(&dec!(101.00)), Some(&dec!(10))); // 10
    assert!(submitted_quantities.get(&dec!(102.00)).is_none()); // No SUBMITTED orders at 102.00

    // Filter for multiple statuses
    let mut filter_multiple = AHashSet::new();
    filter_multiple.insert(OrderStatus::Submitted);
    filter_multiple.insert(OrderStatus::Canceled);
    let multiple_quantities = book.ask_quantity(Some(&filter_multiple), None, None, None, None);
    assert_eq!(multiple_quantities.len(), 2); // Two price levels
    assert_eq!(multiple_quantities.get(&dec!(101.00)), Some(&dec!(10))); // 10 (Submitted only)
    assert_eq!(multiple_quantities.get(&dec!(102.00)), Some(&dec!(20))); // 20 (Canceled only)

    // Check empty price levels are filtered out
    let mut filter_filled = AHashSet::new();
    filter_filled.insert(OrderStatus::Filled);
    let filled_quantities = book.ask_quantity(Some(&filter_filled), None, None, None, None);
    assert_eq!(filled_quantities.len(), 0); // No orders match
}

#[rstest]
fn test_own_book_group_empty_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let book = OwnOrderBook::new(instrument_id);

    let grouped_bids = book.bid_quantity(None, None, Some(dec!(1)), None, None);
    let grouped_asks = book.ask_quantity(None, None, Some(dec!(1)), None, None);

    assert!(grouped_bids.is_empty());
    assert!(grouped_asks.is_empty());
}

#[rstest]
fn test_own_book_group_price_levels() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OwnOrderBook::new(instrument_id);

    // Add several orders at different price levels on the bid side
    let bid_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("1.1"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let bid_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("1.2"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let bid_order3 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-3"),
        Some(VenueOrderId::from("3")),
        OrderSide::Buy,
        Price::from("1.8"),
        Quantity::from("30"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    // Add several orders at different price levels on the ask side
    let ask_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("4")),
        OrderSide::Sell,
        Price::from("2.1"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-2"),
        Some(VenueOrderId::from("5")),
        OrderSide::Sell,
        Price::from("2.2"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order3 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-3"),
        Some(VenueOrderId::from("6")),
        OrderSide::Sell,
        Price::from("2.8"),
        Quantity::from("30"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(bid_order1);
    book.add(bid_order2);
    book.add(bid_order3);
    book.add(ask_order1);
    book.add(ask_order2);
    book.add(ask_order3);

    // Group with a 0.5 increment
    let grouped_bids = book.bid_quantity(None, None, Some(dec!(0.5)), None, None);
    let grouped_asks = book.ask_quantity(None, None, Some(dec!(0.5)), None, None);

    // Check bid grouping
    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(1.0)), Some(&dec!(30))); // 1.1, 1.2 group to 1.0
    assert_eq!(grouped_bids.get(&dec!(1.5)), Some(&dec!(30))); // 1.8 groups to 1.5

    // Check ask grouping
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_asks.get(&dec!(2.5)), Some(&dec!(30))); // 2.1, 2.2 group to 2.5
    assert_eq!(grouped_asks.get(&dec!(3.0)), Some(&dec!(30))); // 2.8 groups to 3.0
}

#[rstest]
fn test_own_book_group_with_depth_limit() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OwnOrderBook::new(instrument_id);

    // Add several orders at different price levels on both sides
    let orders = [
        // Bid orders
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-1"),
            Some(VenueOrderId::from("1")),
            OrderSide::Buy,
            Price::from("1.0"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-2"),
            Some(VenueOrderId::from("2")),
            OrderSide::Buy,
            Price::from("2.0"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-3"),
            Some(VenueOrderId::from("3")),
            OrderSide::Buy,
            Price::from("3.0"),
            Quantity::from("30"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        // Ask orders
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-1"),
            Some(VenueOrderId::from("4")),
            OrderSide::Sell,
            Price::from("4.0"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-2"),
            Some(VenueOrderId::from("5")),
            OrderSide::Sell,
            Price::from("5.0"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-3"),
            Some(VenueOrderId::from("6")),
            OrderSide::Sell,
            Price::from("6.0"),
            Quantity::from("30"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
    ];

    for order in &orders {
        book.add(*order);
    }

    // Group with depth=2 to limit number of levels returned
    let grouped_bids = book.bid_quantity(None, Some(2), Some(dec!(1.0)), None, None);
    let grouped_asks = book.ask_quantity(None, Some(2), Some(dec!(1.0)), None, None);

    // Check bid grouping
    assert_eq!(grouped_bids.len(), 2); // Should only have 2 levels
    assert_eq!(grouped_bids.get(&dec!(3.0)), Some(&dec!(30))); // Highest bid first
    assert_eq!(grouped_bids.get(&dec!(2.0)), Some(&dec!(20)));
    assert!(grouped_bids.get(&dec!(1.0)).is_none()); // Should be excluded due to depth limit

    // Check ask grouping
    assert_eq!(grouped_asks.len(), 2); // Should only have 2 levels
    assert_eq!(grouped_asks.get(&dec!(4.0)), Some(&dec!(10))); // Lowest ask first
    assert_eq!(grouped_asks.get(&dec!(5.0)), Some(&dec!(20)));
    assert!(grouped_asks.get(&dec!(6.0)).is_none()); // Should be excluded due to depth limit
}

#[rstest]
fn test_own_book_group_with_multiple_orders_at_same_level() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OwnOrderBook::new(instrument_id);

    // Add multiple orders at the same price level
    let bid_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("1.0"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let bid_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("1.0"),
        Quantity::from("20"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order1 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("3")),
        OrderSide::Sell,
        Price::from("2.0"),
        Quantity::from("15"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order2 = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-2"),
        Some(VenueOrderId::from("4")),
        OrderSide::Sell,
        Price::from("2.0"),
        Quantity::from("25"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    book.add(bid_order1);
    book.add(bid_order2);
    book.add(ask_order1);
    book.add(ask_order2);

    // Group with a 1.0 increment (same as the price differences)
    let grouped_bids = book.bid_quantity(None, None, Some(dec!(1.0)), None, None);
    let grouped_asks = book.ask_quantity(None, None, Some(dec!(1.0)), None, None);

    // Check that orders at the same price level are aggregated correctly
    assert_eq!(grouped_bids.len(), 1);
    assert_eq!(grouped_bids.get(&dec!(1.0)), Some(&dec!(30))); // 10 + 20 = 30

    assert_eq!(grouped_asks.len(), 1);
    assert_eq!(grouped_asks.get(&dec!(2.0)), Some(&dec!(40))); // 15 + 25 = 40
}

#[rstest]
fn test_own_book_group_with_larger_group_size() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OwnOrderBook::new(instrument_id);

    // Add orders at different price levels
    let bid_orders = [
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-1"),
            Some(VenueOrderId::from("1")),
            OrderSide::Buy,
            Price::from("100.00"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-2"),
            Some(VenueOrderId::from("2")),
            OrderSide::Buy,
            Price::from("99.00"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-3"),
            Some(VenueOrderId::from("3")),
            OrderSide::Buy,
            Price::from("98.00"),
            Quantity::from("30"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
    ];

    let ask_orders = [
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-1"),
            Some(VenueOrderId::from("4")),
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-2"),
            Some(VenueOrderId::from("5")),
            OrderSide::Sell,
            Price::from("102.00"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-3"),
            Some(VenueOrderId::from("6")),
            OrderSide::Sell,
            Price::from("103.00"),
            Quantity::from("30"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
    ];

    for order in &bid_orders {
        book.add(*order);
    }

    for order in &ask_orders {
        book.add(*order);
    }

    // Group with a larger increment: 2.0
    let grouped_bids = book.bid_quantity(None, None, Some(dec!(2)), None, None);
    let grouped_asks = book.ask_quantity(None, None, Some(dec!(2)), None, None);

    // Check bid grouping with larger group size
    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(100.0)), Some(&dec!(10))); // 100.00 alone
    assert_eq!(grouped_bids.get(&dec!(98.0)), Some(&dec!(50))); // 99.00 + 98.00 = 50

    // Check ask grouping with larger group size
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_asks.get(&dec!(102.0)), Some(&dec!(30))); // 101.00 + 102.00 = 30
    assert_eq!(grouped_asks.get(&dec!(104.0)), Some(&dec!(30))); // 103.00 alone, rounded up to 104.00
}

#[rstest]
fn test_own_book_group_with_fractional_group_size() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OwnOrderBook::new(instrument_id);

    // Add orders at various precise price levels
    let bid_orders = [
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-1"),
            Some(VenueOrderId::from("1")),
            OrderSide::Buy,
            Price::from("1.23"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-2"),
            Some(VenueOrderId::from("2")),
            OrderSide::Buy,
            Price::from("1.27"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-3"),
            Some(VenueOrderId::from("3")),
            OrderSide::Buy,
            Price::from("1.43"),
            Quantity::from("30"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
    ];

    let ask_orders = [
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-1"),
            Some(VenueOrderId::from("4")),
            OrderSide::Sell,
            Price::from("1.53"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-2"),
            Some(VenueOrderId::from("5")),
            OrderSide::Sell,
            Price::from("1.57"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-3"),
            Some(VenueOrderId::from("6")),
            OrderSide::Sell,
            Price::from("1.73"),
            Quantity::from("30"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
    ];

    for order in &bid_orders {
        book.add(*order);
    }

    for order in &ask_orders {
        book.add(*order);
    }

    // Group with a fractional increment: 0.1
    let grouped_bids = book.bid_quantity(None, None, Some(dec!(0.1)), None, None);
    let grouped_asks = book.ask_quantity(None, None, Some(dec!(0.1)), None, None);

    // Check bid grouping with fractional group size
    assert_eq!(grouped_bids.len(), 2);
    assert_eq!(grouped_bids.get(&dec!(1.2)), Some(&dec!(30))); // 1.23 + 1.27 -> 1.2
    assert_eq!(grouped_bids.get(&dec!(1.4)), Some(&dec!(30))); // 1.43 -> 1.4

    // Check ask grouping with fractional group size
    assert_eq!(grouped_asks.len(), 2);
    assert_eq!(grouped_asks.get(&dec!(1.6)), Some(&dec!(30))); // 1.53 + 1.57 -> 1.6
    assert_eq!(grouped_asks.get(&dec!(1.8)), Some(&dec!(30))); // 1.73 -> 1.8
}

#[rstest]
fn test_own_book_group_with_status_and_buffer() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut own_book = OwnOrderBook::new(instrument_id);

    // Current time is 1000 ns
    let now = 1000_u64;

    // Add orders with different acceptance times
    let own_recent = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("40"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::from(900), // ts_last is 100 ns ago
        UnixNanos::from(900), // ts_accepted is 100 ns ago
        UnixNanos::from(800),
        UnixNanos::from(800),
    );

    let own_older = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-2"),
        Some(VenueOrderId::from("2")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("30"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::from(500), // ts_last is 500 ns ago
        UnixNanos::from(500), // ts_accepted is 500 ns ago
        UnixNanos::from(400),
        UnixNanos::from(400),
    );

    own_book.add(own_recent);
    own_book.add(own_older);

    // Create a status filter for ACCEPTED orders
    let mut status_filter = AHashSet::new();
    status_filter.insert(OrderStatus::Accepted);

    // Group with a buffer of 300 ns - only orders accepted before 700 ns should be included
    let grouped_bids = own_book.bid_quantity(
        Some(&status_filter),
        None,
        Some(dec!(1.0)),
        Some(300),
        Some(now),
    );

    // Only the older order (ts_accepted = 500) should be included in the grouping
    assert_eq!(grouped_bids.len(), 1);
    assert_eq!(grouped_bids.get(&dec!(100.0)), Some(&dec!(30))); // Only older order is included

    // Test with a smaller buffer of 50 ns - all orders should be included
    let grouped_all = own_book.bid_quantity(
        Some(&status_filter),
        None,
        Some(dec!(1.0)),
        Some(50),
        Some(now),
    );

    // Both orders should be included
    assert_eq!(grouped_all.len(), 1);
    assert_eq!(grouped_all.get(&dec!(100.0)), Some(&dec!(70))); // 40 + 30 = 70
}

#[rstest]
fn test_own_book_audit_open_orders_no_removals() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut own_book = OwnOrderBook::new(instrument_id);

    let bid_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("BID-1"),
        Some(VenueOrderId::from("1")),
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let ask_order = OwnBookOrder::new(
        TraderId::test_default(),
        ClientOrderId::from("ASK-1"),
        Some(VenueOrderId::from("2")),
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("10"),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    own_book.add(bid_order);
    own_book.add(ask_order);

    // Create a set of open order IDs that includes both orders
    let mut open_order_ids = AHashSet::new();
    open_order_ids.insert(ClientOrderId::from("BID-1"));
    open_order_ids.insert(ClientOrderId::from("ASK-1"));

    // Audit the book with these IDs
    own_book.audit_open_orders(&open_order_ids);

    // Verify no orders were removed
    assert!(own_book.is_order_in_book(&ClientOrderId::from("BID-1")));
    assert!(own_book.is_order_in_book(&ClientOrderId::from("ASK-1")));
    assert_eq!(own_book.bid_client_order_ids().len(), 1);
    assert_eq!(own_book.ask_client_order_ids().len(), 1);
}

#[rstest]
fn test_own_book_audit_open_orders_with_removals() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut own_book = OwnOrderBook::new(instrument_id);

    let orders = [
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-1"),
            Some(VenueOrderId::from("1")),
            OrderSide::Buy,
            Price::from("100.00"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-2"),
            Some(VenueOrderId::from("2")),
            OrderSide::Buy,
            Price::from("99.00"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-1"),
            Some(VenueOrderId::from("3")),
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
        OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("ASK-2"),
            Some(VenueOrderId::from("4")),
            OrderSide::Sell,
            Price::from("102.00"),
            Quantity::from("20"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ),
    ];

    for order in &orders {
        own_book.add(*order);
    }

    assert_eq!(own_book.bid_client_order_ids().len(), 2);
    assert_eq!(own_book.ask_client_order_ids().len(), 2);

    // Create a set of open order IDs that only includes one bid and one ask
    let mut open_order_ids = AHashSet::new();
    open_order_ids.insert(ClientOrderId::from("BID-1"));
    open_order_ids.insert(ClientOrderId::from("ASK-1"));

    // Audit the book with these IDs
    own_book.audit_open_orders(&open_order_ids);

    // Verify the missing orders were removed
    assert!(own_book.is_order_in_book(&ClientOrderId::from("BID-1")));
    assert!(!own_book.is_order_in_book(&ClientOrderId::from("BID-2")));
    assert!(own_book.is_order_in_book(&ClientOrderId::from("ASK-1")));
    assert!(!own_book.is_order_in_book(&ClientOrderId::from("ASK-2")));

    // Check the final counts
    assert_eq!(own_book.bid_client_order_ids().len(), 1);
    assert_eq!(own_book.ask_client_order_ids().len(), 1);
}

#[rstest]
fn test_own_book_client_order_ids_insertion_order() {
    // Locks in IndexMap iteration order for OwnBookLadder.cache: keys
    // appear in the Vec in the order they were added, irrespective of
    // their alphabetical ordering or price level.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut own_book = OwnOrderBook::new(instrument_id);

    let bid_ids = ["BID-A", "BID-C", "BID-B"];
    let bid_prices = ["100.00", "99.00", "98.00"];
    for (i, (id, px)) in bid_ids.iter().zip(bid_prices.iter()).enumerate() {
        own_book.add(OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from(*id),
            Some(VenueOrderId::from((i as u64 + 1).to_string().as_str())),
            OrderSide::Buy,
            Price::from(*px),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ));
    }

    let ask_ids = ["ASK-Z", "ASK-X", "ASK-Y"];
    let ask_prices = ["101.00", "102.00", "103.00"];
    for (i, (id, px)) in ask_ids.iter().zip(ask_prices.iter()).enumerate() {
        own_book.add(OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from(*id),
            Some(VenueOrderId::from((i as u64 + 100).to_string().as_str())),
            OrderSide::Sell,
            Price::from(*px),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ));
    }

    assert_eq!(
        own_book.bid_client_order_ids(),
        vec![
            ClientOrderId::from("BID-A"),
            ClientOrderId::from("BID-C"),
            ClientOrderId::from("BID-B"),
        ]
    );
    assert_eq!(
        own_book.ask_client_order_ids(),
        vec![
            ClientOrderId::from("ASK-Z"),
            ClientOrderId::from("ASK-X"),
            ClientOrderId::from("ASK-Y"),
        ]
    );
}

#[rstest]
fn test_own_book_client_order_ids_preserved_across_remove() {
    // Verifies OwnBookLadder uses shift_remove (not swap_remove): the
    // remaining keys keep their relative insertion order after a middle
    // entry is removed.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut own_book = OwnOrderBook::new(instrument_id);

    let ids = ["BID-1", "BID-2", "BID-3", "BID-4"];
    for (i, id) in ids.iter().enumerate() {
        own_book.add(OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from(*id),
            Some(VenueOrderId::from((i as u64 + 1).to_string().as_str())),
            OrderSide::Buy,
            Price::from(format!("{}.00", 100 - i)),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ));
    }

    own_book
        .delete(OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-2"),
            Some(VenueOrderId::from("2")),
            OrderSide::Buy,
            Price::from("99.00"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ))
        .unwrap();

    assert_eq!(
        own_book.bid_client_order_ids(),
        vec![
            ClientOrderId::from("BID-1"),
            ClientOrderId::from("BID-3"),
            ClientOrderId::from("BID-4"),
        ]
    );
}

#[rstest]
fn test_own_book_client_order_ids_after_update_with_price_change() {
    // Documents the order semantics of OwnBookLadder::update when the
    // price changes: shift_remove + add re-appends the order at the end
    // of the cache. Locks in this behavior so a future swap to
    // swap_remove or a different update path would surface in tests.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut own_book = OwnOrderBook::new(instrument_id);

    let ids = ["BID-1", "BID-2", "BID-3"];
    let prices = ["100.00", "99.00", "98.00"];
    for (i, (id, px)) in ids.iter().zip(prices.iter()).enumerate() {
        own_book.add(OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from(*id),
            Some(VenueOrderId::from((i as u64 + 1).to_string().as_str())),
            OrderSide::Buy,
            Price::from(*px),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ));
    }

    // Update BID-2 to a new price level (97.00). update -> shift_remove +
    // add, so BID-2 should land at the end of the iteration order
    own_book
        .update(OwnBookOrder::new(
            TraderId::test_default(),
            ClientOrderId::from("BID-2"),
            Some(VenueOrderId::from("2")),
            OrderSide::Buy,
            Price::from("97.00"),
            Quantity::from("10"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
        ))
        .unwrap();

    assert_eq!(
        own_book.bid_client_order_ids(),
        vec![
            ClientOrderId::from("BID-1"),
            ClientOrderId::from("BID-3"),
            ClientOrderId::from("BID-2"),
        ]
    );
}

use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
struct OwnBookOrderSpec {
    id: u8,
    side: OrderSide,
    price_cents: u16,
    size_cents: u16,
    status: OrderStatus,
    ts_accepted: u16,
}

impl OwnBookOrderSpec {
    fn client_order_id(self) -> ClientOrderId {
        ClientOrderId::from(format!("O-{}", self.id))
    }

    fn client_order_id_with_prefix(self, prefix: &str) -> ClientOrderId {
        ClientOrderId::from(format!("{prefix}-{}", self.id))
    }

    fn to_order(self, sequence: u64) -> OwnBookOrder {
        self.to_order_with_prefix("O", sequence)
    }

    fn to_order_with_prefix(self, prefix: &str, sequence: u64) -> OwnBookOrder {
        let ts_accepted = match self.status {
            OrderStatus::Accepted | OrderStatus::PartiallyFilled => {
                UnixNanos::from(u64::from(self.ts_accepted))
            }
            _ => UnixNanos::default(),
        };

        OwnBookOrder::new(
            TraderId::test_default(),
            self.client_order_id_with_prefix(prefix),
            Some(VenueOrderId::from(format!("V-{prefix}-{}", self.id))),
            self.side,
            price_from_cents(self.price_cents),
            quantity_from_cents(self.size_cents),
            OrderType::Limit,
            TimeInForce::Gtc,
            self.status,
            UnixNanos::from(sequence),
            ts_accepted,
            UnixNanos::from(sequence.saturating_sub(1)),
            UnixNanos::from(u64::from(self.id)),
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct OwnBookOrderKey {
    id: u8,
    side: OrderSide,
}

impl OwnBookOrderKey {
    fn client_order_id(self) -> ClientOrderId {
        ClientOrderId::from(format!("O-{}", self.id))
    }

    fn missing_order(self, sequence: u64) -> OwnBookOrder {
        OwnBookOrder::new(
            TraderId::test_default(),
            self.client_order_id(),
            Some(VenueOrderId::from(format!("V-MISSING-{}", self.id))),
            self.side,
            Price::from("1.00"),
            Quantity::from("1.00"),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            UnixNanos::from(sequence),
            UnixNanos::from(sequence),
            UnixNanos::from(sequence),
            UnixNanos::from(sequence),
        )
    }
}

#[derive(Clone, Debug)]
enum OwnBookOperation {
    Add(OwnBookOrderSpec),
    Update(OwnBookOrderSpec),
    Delete(OwnBookOrderKey),
    Audit(Vec<u8>),
    Clear,
}

#[derive(Clone, Debug, Default)]
struct OwnBookReference {
    bids: IndexMap<ClientOrderId, OwnBookOrder>,
    asks: IndexMap<ClientOrderId, OwnBookOrder>,
    update_count: u64,
}

impl OwnBookReference {
    fn side_mut(&mut self, side: OrderSide) -> &mut IndexMap<ClientOrderId, OwnBookOrder> {
        match side {
            OrderSide::Buy => &mut self.bids,
            OrderSide::Sell => &mut self.asks,
        }
    }

    fn contains(&self, client_order_id: &ClientOrderId) -> bool {
        self.bids.contains_key(client_order_id) || self.asks.contains_key(client_order_id)
    }

    fn clear_orders(&mut self) {
        self.bids.clear();
        self.asks.clear();
    }

    fn retain_open_ids(&mut self, open_order_ids: &AHashSet<ClientOrderId>) {
        self.bids
            .retain(|client_order_id, _| open_order_ids.contains(client_order_id));
        self.asks
            .retain(|client_order_id, _| open_order_ids.contains(client_order_id));
    }
}

fn price_from_cents(cents: u16) -> Price {
    Price::from(format!("{}.{:02}", cents / 100, cents % 100))
}

fn quantity_from_cents(cents: u16) -> Quantity {
    Quantity::from(format!("{}.{:02}", cents / 100, cents % 100))
}

fn own_order_side_strategy() -> impl Strategy<Value = OrderSide> {
    prop::sample::select(vec![OrderSide::Buy, OrderSide::Sell])
}

const OWN_ORDER_STATUSES: [OrderStatus; 6] = [
    OrderStatus::Submitted,
    OrderStatus::Accepted,
    OrderStatus::Triggered,
    OrderStatus::PendingUpdate,
    OrderStatus::PendingCancel,
    OrderStatus::PartiallyFilled,
];

fn own_order_status_strategy() -> impl Strategy<Value = OrderStatus> {
    prop::sample::select(OWN_ORDER_STATUSES.to_vec())
}

fn own_book_order_spec_strategy(
    min_size_cents: u16,
    max_price_cents: u16,
) -> impl Strategy<Value = OwnBookOrderSpec> {
    // Weight the minimum so zero-size removals are not left to a 1-in-5001 draw
    let size_cents = prop_oneof![
        1 => Just(min_size_cents),
        9 => min_size_cents..=5_000_u16,
    ];

    (
        0_u8..32,
        own_order_side_strategy(),
        1_u16..=max_price_cents,
        size_cents,
        own_order_status_strategy(),
        0_u16..=2_000_u16,
    )
        .prop_map(|(id, side, price_cents, size_cents, status, ts_accepted)| {
            OwnBookOrderSpec {
                id,
                side,
                price_cents,
                size_cents,
                status,
                ts_accepted,
            }
        })
}

fn own_book_order_key_strategy() -> impl Strategy<Value = OwnBookOrderKey> {
    (0_u8..32, own_order_side_strategy()).prop_map(|(id, side)| OwnBookOrderKey { id, side })
}

fn own_book_operation_strategy() -> impl Strategy<Value = OwnBookOperation> {
    prop_oneof![
        6 => own_book_order_spec_strategy(1, 10_000).prop_map(OwnBookOperation::Add),
        5 => own_book_order_spec_strategy(0, 10_000).prop_map(OwnBookOperation::Update),
        4 => own_book_order_key_strategy().prop_map(OwnBookOperation::Delete),
        2 => prop::collection::vec(0_u8..32, 0..32).prop_map(OwnBookOperation::Audit),
        1 => Just(OwnBookOperation::Clear),
    ]
}

fn add_unique_own_order(
    book: &mut OwnOrderBook,
    reference: &mut OwnBookReference,
    order: OwnBookOrder,
) -> bool {
    if reference.contains(&order.client_order_id) {
        return false;
    }

    book.add(order);
    add_unique_reference_order(reference, order);
    true
}

fn add_unique_reference_order(reference: &mut OwnBookReference, order: OwnBookOrder) -> bool {
    if reference.contains(&order.client_order_id) {
        return false;
    }

    reference
        .side_mut(order.side)
        .insert(order.client_order_id, order);
    reference.update_count += 1;
    true
}

fn apply_own_book_operation(
    book: &mut OwnOrderBook,
    reference: &mut OwnBookReference,
    operation: OwnBookOperation,
    sequence: u64,
) {
    match operation {
        OwnBookOperation::Add(spec) => {
            let order = spec.to_order(sequence);
            let client_order_id = order.client_order_id;

            // An order never changes side, so a re-add is only valid on its resting side
            if reference.contains(&client_order_id)
                && !reference
                    .side_mut(order.side)
                    .contains_key(&client_order_id)
            {
                return;
            }

            book.add(order);

            let side_orders = reference.side_mut(order.side);
            if side_orders
                .get(&client_order_id)
                .is_some_and(|current| current.price != order.price)
            {
                side_orders.shift_remove(&client_order_id);
            }

            side_orders.insert(client_order_id, order);
            reference.update_count += 1;
        }
        OwnBookOperation::Update(spec) => {
            let client_order_id = spec.client_order_id();
            let side_orders = reference.side_mut(spec.side);
            let order = spec.to_order(sequence);
            if let Some(current) = side_orders.get(&client_order_id).copied() {
                book.update(order).unwrap();

                if order.size.is_zero() {
                    side_orders.shift_remove(&client_order_id);
                } else if order.price == current.price {
                    side_orders.insert(client_order_id, order);
                } else {
                    side_orders.shift_remove(&client_order_id);
                    side_orders.insert(client_order_id, order);
                }

                reference.update_count += 1;
            } else {
                assert!(book.update(order).is_err());
            }
        }
        OwnBookOperation::Delete(key) => {
            let client_order_id = key.client_order_id();
            let side_orders = reference.side_mut(key.side);
            if let Some(order) = side_orders.get(&client_order_id).copied() {
                book.delete(order).unwrap();
                side_orders.shift_remove(&client_order_id);
                reference.update_count += 1;
            } else {
                assert!(book.delete(key.missing_order(sequence)).is_err());
            }
        }
        OwnBookOperation::Audit(ids) => {
            let open_order_ids = ids
                .into_iter()
                .map(|id| ClientOrderId::from(format!("O-{id}")))
                .collect::<AHashSet<_>>();
            book.audit_open_orders(&open_order_ids);
            reference.retain_open_ids(&open_order_ids);
        }
        OwnBookOperation::Clear => {
            book.clear();
            reference.clear_orders();
        }
    }
}

fn assert_own_book_matches_reference(book: &OwnOrderBook, reference: &OwnBookReference) {
    let expected_bid_ids = reference.bids.keys().copied().collect::<Vec<_>>();
    let expected_ask_ids = reference.asks.keys().copied().collect::<Vec<_>>();

    assert_eq!(book.update_count, reference.update_count);
    assert_eq!(book.bid_client_order_ids(), expected_bid_ids);
    assert_eq!(book.ask_client_order_ids(), expected_ask_ids);

    for id in 0..32 {
        let client_order_id = ClientOrderId::from(format!("O-{id}"));
        assert_eq!(
            book.is_order_in_book(&client_order_id),
            reference.contains(&client_order_id)
        );
    }

    assert_own_book_levels_match_reference(book.bids(), &reference.bids, OrderSide::Buy);
    assert_own_book_levels_match_reference(book.asks(), &reference.asks, OrderSide::Sell);
    assert_own_book_quantities_match_reference(book, reference);
}

fn assert_own_book_levels_match_reference<'a>(
    levels: impl Iterator<Item = &'a OwnBookLevel>,
    expected_orders: &IndexMap<ClientOrderId, OwnBookOrder>,
    side: OrderSide,
) {
    let mut seen_ids = AHashSet::new();

    for level in levels {
        assert_eq!(level.price.side, side);
        assert!(!level.is_empty());
        assert!(level.size_decimal() > Decimal::ZERO);

        for order in level.iter() {
            assert_eq!(order.side, side);
            assert_eq!(order.price, level.price.value);

            let expected = expected_orders
                .get(&order.client_order_id)
                .expect("own book level contains unexpected order");
            assert_own_book_order_eq(order, expected);
            assert!(seen_ids.insert(order.client_order_id));
        }
    }

    assert_eq!(seen_ids.len(), expected_orders.len());

    for client_order_id in expected_orders.keys() {
        assert!(seen_ids.contains(client_order_id));
    }
}

fn assert_own_book_order_eq(actual: &OwnBookOrder, expected: &OwnBookOrder) {
    assert_eq!(actual.trader_id, expected.trader_id);
    assert_eq!(actual.client_order_id, expected.client_order_id);
    assert_eq!(actual.venue_order_id, expected.venue_order_id);
    assert_eq!(actual.side, expected.side);
    assert_eq!(actual.price, expected.price);
    assert_eq!(actual.size, expected.size);
    assert_eq!(actual.order_type, expected.order_type);
    assert_eq!(actual.time_in_force, expected.time_in_force);
    assert_eq!(actual.status, expected.status);
    assert_eq!(actual.ts_last, expected.ts_last);
    assert_eq!(actual.ts_accepted, expected.ts_accepted);
    assert_eq!(actual.ts_submitted, expected.ts_submitted);
    assert_eq!(actual.ts_init, expected.ts_init);
}

fn assert_own_book_quantities_match_reference(book: &OwnOrderBook, reference: &OwnBookReference) {
    let mut accepted_statuses = AHashSet::new();
    accepted_statuses.insert(OrderStatus::Accepted);
    accepted_statuses.insert(OrderStatus::PartiallyFilled);

    assert_eq!(
        decimal_map_to_btree(book.bid_quantity(None, None, None, None, None)),
        reference_quantity(&reference.bids, None, None, None, None, true),
    );
    assert_eq!(
        decimal_map_to_btree(book.ask_quantity(None, None, None, None, None)),
        reference_quantity(&reference.asks, None, None, None, None, false),
    );

    assert_eq!(
        decimal_map_to_btree(book.bid_quantity(
            Some(&accepted_statuses),
            None,
            None,
            Some(500),
            Some(1_500),
        )),
        reference_quantity(
            &reference.bids,
            Some(&accepted_statuses),
            None,
            Some(500),
            Some(1_500),
            true,
        ),
    );
    assert_eq!(
        decimal_map_to_btree(book.ask_quantity(
            Some(&accepted_statuses),
            None,
            None,
            Some(500),
            Some(1_500),
        )),
        reference_quantity(
            &reference.asks,
            Some(&accepted_statuses),
            None,
            Some(500),
            Some(1_500),
            false,
        ),
    );

    assert_eq!(
        decimal_map_to_btree(book.bid_quantity(None, None, Some(dec!(1.0)), None, None)),
        reference_quantity(&reference.bids, None, Some(dec!(1.0)), None, None, true),
    );
    assert_eq!(
        decimal_map_to_btree(book.ask_quantity(None, None, Some(dec!(1.0)), None, None)),
        reference_quantity(&reference.asks, None, Some(dec!(1.0)), None, None, false),
    );

    assert_eq!(
        price_order_ids_to_btree(book.bids_as_map(
            Some(&accepted_statuses),
            Some(500),
            Some(1_500),
        )),
        reference_price_order_ids(
            &reference.bids,
            Some(&accepted_statuses),
            Some(500),
            Some(1_500),
        ),
    );
    assert_eq!(
        price_order_ids_to_btree(book.asks_as_map(
            Some(&accepted_statuses),
            Some(500),
            Some(1_500),
        )),
        reference_price_order_ids(
            &reference.asks,
            Some(&accepted_statuses),
            Some(500),
            Some(1_500),
        ),
    );
}

fn decimal_map_to_btree(map: IndexMap<Decimal, Decimal>) -> BTreeMap<Decimal, Decimal> {
    map.into_iter().collect()
}

fn price_order_ids_to_btree(
    map: IndexMap<Decimal, Vec<OwnBookOrder>>,
) -> BTreeMap<Decimal, Vec<ClientOrderId>> {
    map.into_iter()
        .map(|(price, orders)| {
            (
                price,
                orders
                    .into_iter()
                    .map(|order| order.client_order_id)
                    .collect(),
            )
        })
        .collect()
}

fn reference_quantity(
    orders: &IndexMap<ClientOrderId, OwnBookOrder>,
    status: Option<&AHashSet<OrderStatus>>,
    group_size: Option<Decimal>,
    accepted_buffer_ns: Option<u64>,
    ts_now: Option<u64>,
    is_bid: bool,
) -> BTreeMap<Decimal, Decimal> {
    let mut quantities = BTreeMap::new();

    for order in orders.values() {
        if !own_order_passes_filter(order, status, accepted_buffer_ns, ts_now) {
            continue;
        }

        let price = reference_group_price(order.price.as_decimal(), group_size, is_bid);
        *quantities.entry(price).or_insert(Decimal::ZERO) += order.size.as_decimal();
    }

    quantities
        .into_iter()
        .filter(|(_, quantity)| *quantity > Decimal::ZERO)
        .collect()
}

// Truncates public buckets to depth before subtracting own size, so views never refill depth
fn reference_filtered_levels(
    public_levels: &BTreeMap<u16, u16>,
    own_quantities: &BTreeMap<Decimal, Decimal>,
    group_size: Option<Decimal>,
    depth: Option<usize>,
    is_bid: bool,
) -> Vec<(Decimal, Decimal)> {
    let mut levels = public_levels
        .iter()
        .map(|(&price_cents, &size_cents)| {
            (
                price_from_cents(price_cents).as_decimal(),
                quantity_from_cents(size_cents).as_decimal(),
            )
        })
        .collect::<Vec<_>>();

    if is_bid {
        levels.reverse();
    }

    let mut buckets = IndexMap::<Decimal, Decimal>::new();
    for (price, size) in levels {
        *buckets
            .entry(reference_group_price(price, group_size, is_bid))
            .or_insert(Decimal::ZERO) += size;
    }

    buckets
        .into_iter()
        .take(depth.unwrap_or(usize::MAX))
        .filter_map(|(price, size)| {
            let net = size - own_quantities.get(&price).copied().unwrap_or(Decimal::ZERO);
            (net > Decimal::ZERO).then_some((price, net))
        })
        .collect()
}

fn reference_group_price(price: Decimal, group_size: Option<Decimal>, is_bid: bool) -> Decimal {
    match group_size {
        Some(group_size) if is_bid => (price / group_size).floor() * group_size,
        Some(group_size) => (price / group_size).ceil() * group_size,
        None => price,
    }
}

fn reference_price_order_ids(
    orders: &IndexMap<ClientOrderId, OwnBookOrder>,
    status: Option<&AHashSet<OrderStatus>>,
    accepted_buffer_ns: Option<u64>,
    ts_now: Option<u64>,
) -> BTreeMap<Decimal, Vec<ClientOrderId>> {
    let mut price_orders = BTreeMap::<Decimal, Vec<ClientOrderId>>::new();

    for order in orders.values() {
        if own_order_passes_filter(order, status, accepted_buffer_ns, ts_now) {
            price_orders
                .entry(order.price.as_decimal())
                .or_default()
                .push(order.client_order_id);
        }
    }

    price_orders
}

fn own_order_passes_filter(
    order: &OwnBookOrder,
    status: Option<&AHashSet<OrderStatus>>,
    accepted_buffer_ns: Option<u64>,
    ts_now: Option<u64>,
) -> bool {
    let accepted_buffer_ns = accepted_buffer_ns.unwrap_or(0);

    status.is_none_or(|filter| filter.contains(&order.status))
        && ts_now.is_none_or(|ts_now| {
            order
                .ts_accepted
                .checked_add(DurationNanos::new(accepted_buffer_ns))
                .is_some_and(|eligible_at| eligible_at.as_u64() <= ts_now)
        })
}

fn test_own_book_with_operations(operations: Vec<OwnBookOperation>) {
    let instrument_id = InstrumentId::from("TEST.VENUE");
    let mut book = OwnOrderBook::new(instrument_id);
    let mut reference = OwnBookReference::default();
    for (sequence, operation) in operations.into_iter().enumerate() {
        apply_own_book_operation(&mut book, &mut reference, operation, sequence as u64 + 1);
        assert_own_book_matches_reference(&book, &reference);
    }
}

#[rstest]
fn prop_test_own_book_operations_preserve_indexes_and_quantities() {
    let max_operations = book_proptest_max_len(80);
    proptest!(|(operations in prop::collection::vec(own_book_operation_strategy(), 1..=max_operations))| {
        test_own_book_with_operations(operations);
    });
}

#[rstest]
fn prop_test_own_book_audit_open_orders_keeps_only_valid_ids() {
    let max_orders = book_proptest_max_len(64);
    proptest!(|(
        specs in prop::collection::vec(own_book_order_spec_strategy(1, 10_000), 1..=max_orders),
        open_ids in prop::collection::vec(0_u8..32, 0..32),
    )| {
        let instrument_id = InstrumentId::from("TEST.VENUE");
        let mut book = OwnOrderBook::new(instrument_id);
        let mut reference = OwnBookReference::default();

        for (sequence, spec) in specs.into_iter().enumerate() {
            add_unique_own_order(&mut book, &mut reference, spec.to_order(sequence as u64 + 1));
        }

        let open_order_ids = open_ids
            .into_iter()
            .map(|id| ClientOrderId::from(format!("O-{id}")))
            .collect::<AHashSet<_>>();
        book.audit_open_orders(&open_order_ids);
        reference.retain_open_ids(&open_order_ids);

        assert_own_book_matches_reference(&book, &reference);
    });
}

#[rstest]
fn prop_test_own_book_grouped_filtered_quantities_match_reference() {
    let max_orders = book_proptest_max_len(64);
    proptest!(|(
        specs in prop::collection::vec(own_book_order_spec_strategy(1, 10_000), 1..=max_orders),
    )| {
        let instrument_id = InstrumentId::from("TEST.VENUE");
        let mut book = OwnOrderBook::new(instrument_id);
        let mut reference = OwnBookReference::default();

        for (sequence, spec) in specs.into_iter().enumerate() {
            add_unique_own_order(&mut book, &mut reference, spec.to_order(sequence as u64 + 1));
        }

        assert_own_book_quantities_match_reference(&book, &reference);
    });
}

#[rstest]
fn prop_test_order_book_filtered_views_match_reference() {
    let max_levels = book_proptest_max_len(24);
    let max_orders = book_proptest_max_len(48);
    proptest!(|(
        public_bids in prop::collection::btree_map(1_u16..=200, 1_u16..=5_000, 0..=max_levels),
        public_asks in prop::collection::btree_map(1_u16..=200, 1_u16..=5_000, 0..=max_levels),
        specs in prop::collection::vec(own_book_order_spec_strategy(1, 200), 0..=max_orders),
        depth in prop::option::of(1_usize..=12),
        group_size in prop::sample::select(vec![
            dec!(0.01),
            dec!(0.05),
            dec!(0.10),
            dec!(0.25),
            dec!(1.00),
        ]),
        status in prop::option::of(
            prop::sample::subsequence(OWN_ORDER_STATUSES.to_vec(), 0..=OWN_ORDER_STATUSES.len())
                .prop_map(|statuses| statuses.into_iter().collect::<AHashSet<_>>()),
        ),
        time_filter in prop_oneof![
            Just((None, None)),
            (prop::option::of(0_u64..=1_000), 0_u64..=3_000)
                .prop_map(|(buffer_ns, now)| (buffer_ns, Some(now))),
        ],
    )| {
        let instrument_id = InstrumentId::from("TEST.VENUE");
        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

        for (side, levels) in [(OrderSide::Buy, &public_bids), (OrderSide::Sell, &public_asks)] {
            for (&price_cents, &size_cents) in levels {
                let order = BookOrder::new(
                    side,
                    price_from_cents(price_cents),
                    quantity_from_cents(size_cents),
                    0,
                );
                book.add(order, 0, 0, UnixNanos::default());
            }
        }

        let mut own_book = OwnOrderBook::new(instrument_id);
        let mut reference = OwnBookReference::default();

        for (sequence, spec) in specs.into_iter().enumerate() {
            add_unique_own_order(&mut own_book, &mut reference, spec.to_order(sequence as u64 + 1));
        }

        let (buffer_ns, now) = time_filter;
        let status = status.as_ref();
        let expected = |public, orders, group_size, is_bid| {
            let own = reference_quantity(orders, status, group_size, buffer_ns, now, is_bid);
            reference_filtered_levels(public, &own, group_size, depth, is_bid)
        };
        let expected_bids = expected(&public_bids, &reference.bids, None, true);
        let expected_asks = expected(&public_asks, &reference.asks, None, false);
        let expected_grouped_bids = expected(&public_bids, &reference.bids, Some(group_size), true);
        let expected_grouped_asks =
            expected(&public_asks, &reference.asks, Some(group_size), false);

        let bids = book
            .bids_filtered_as_map(depth, Some(&own_book), status, buffer_ns, now)
            .into_iter()
            .collect::<Vec<_>>();
        let asks = book
            .asks_filtered_as_map(depth, Some(&own_book), status, buffer_ns, now)
            .into_iter()
            .collect::<Vec<_>>();
        let grouped_bids = book
            .group_bids_filtered(group_size, depth, Some(&own_book), status, buffer_ns, now)
            .into_iter()
            .collect::<Vec<_>>();
        let grouped_asks = book
            .group_asks_filtered(group_size, depth, Some(&own_book), status, buffer_ns, now)
            .into_iter()
            .collect::<Vec<_>>();
        let view = book.filtered_view(Some(&own_book), depth, status, buffer_ns, now);
        let view_bids = view.bids_as_map(None).into_iter().collect::<Vec<_>>();
        let view_asks = view.asks_as_map(None).into_iter().collect::<Vec<_>>();

        prop_assert_eq!(&bids, &expected_bids);
        prop_assert_eq!(&asks, &expected_asks);
        prop_assert_eq!(&grouped_bids, &expected_grouped_bids);
        prop_assert_eq!(&grouped_asks, &expected_grouped_asks);
        prop_assert_eq!(&view_bids, &expected_bids);
        prop_assert_eq!(&view_asks, &expected_asks);
    });
}

#[rstest]
fn prop_test_own_book_combined_with_opposite_transforms_orders() {
    let max_orders = book_proptest_max_len(32);
    proptest!(|(
        own_specs in prop::collection::vec(own_book_order_spec_strategy(1, 99), 0..=max_orders),
        opposite_specs in prop::collection::vec(own_book_order_spec_strategy(1, 99), 0..=max_orders),
    )| {
        let instrument_id = InstrumentId::from("YES.TEST");
        let opposite_instrument_id = InstrumentId::from("NO.TEST");
        let mut own_book = OwnOrderBook::new(instrument_id);
        let mut opposite_book = OwnOrderBook::new(opposite_instrument_id);
        let mut expected = OwnBookReference::default();
        let mut opposite_reference = OwnBookReference::default();

        for (sequence, spec) in own_specs.into_iter().enumerate() {
            add_unique_own_order(
                &mut own_book,
                &mut expected,
                spec.to_order_with_prefix("OWN", sequence as u64 + 1),
            );
        }

        for (sequence, spec) in opposite_specs.into_iter().enumerate() {
            add_unique_own_order(
                &mut opposite_book,
                &mut opposite_reference,
                spec.to_order_with_prefix("OPP", sequence as u64 + 1),
            );
        }

        for level in opposite_book.asks() {
            for order in level.iter() {
                add_unique_reference_order(
                    &mut expected,
                    transform_expected_opposite_order(*order, OrderSide::Buy),
                );
            }
        }

        for level in opposite_book.bids() {
            for order in level.iter() {
                add_unique_reference_order(
                    &mut expected,
                    transform_expected_opposite_order(*order, OrderSide::Sell),
                );
            }
        }

        let combined = own_book.combined_with_opposite(&opposite_book).unwrap();

        assert_eq!(combined.instrument_id, instrument_id);
        assert_own_book_matches_reference(&combined, &expected);
    });
}

fn transform_expected_opposite_order(order: OwnBookOrder, side: OrderSide) -> OwnBookOrder {
    OwnBookOrder::new(
        order.trader_id,
        order.client_order_id,
        order.venue_order_id,
        side,
        Price::from_decimal(Decimal::ONE - order.price.as_decimal()).unwrap(),
        order.size,
        order.order_type,
        order.time_in_force,
        order.status,
        order.ts_last,
        order.ts_accepted,
        order.ts_submitted,
        order.ts_init,
    )
}

#[derive(Clone, Debug)]
enum OrderBookOperation {
    Add(BookOrder, u8, u64),
    Update(BookOrder, u8, u64),
    Delete(BookOrder, u8, u64),
    Clear(u64),
    ClearBids(u64),
    ClearAsks(u64),
}

fn price_strategy() -> impl Strategy<Value = Price> {
    use crate::types::{fixed::FIXED_PRECISION, price::PriceRaw};

    // For precision P, raw values must be multiples of 10^(FIXED_PRECISION - P)
    // Generate a base value and multiply by the scale to ensure valid raw values
    let scale_prec2 = PriceRaw::from(10_i64.pow(u32::from(FIXED_PRECISION - 2))); // 10^7
    let scale_prec8 = PriceRaw::from(10_i64.pow(u32::from(FIXED_PRECISION - 8))); // 10^1

    prop_oneof![
        // Normal positive prices (precision 2): 0.01 to 100.00
        (1_i64..=10000_i64)
            .prop_map(move |base| Price::from_raw(PriceRaw::from(base) * scale_prec2, 2)),
        // Very small prices (precision 8): 0.00000001 to 0.00000100
        (1_i64..=100_i64)
            .prop_map(move |base| Price::from_raw(PriceRaw::from(base) * scale_prec8, 8)),
        // Large prices (precision 2): 100.00 to 10000.00
        (10000_i64..=1_000_000_i64)
            .prop_map(move |base| Price::from_raw(PriceRaw::from(base) * scale_prec2, 2)),
        // Negative prices for options/spreads (precision 2)
        (-10000_i64..=-1_i64)
            .prop_map(move |base| Price::from_raw(PriceRaw::from(base) * scale_prec2, 2)),
    ]
}

fn quantity_strategy() -> impl Strategy<Value = Quantity> {
    use crate::types::{fixed::FIXED_PRECISION, quantity::QuantityRaw};

    // For precision P, raw values must be multiples of 10^(FIXED_PRECISION - P)
    let scale_prec2 = QuantityRaw::from(10_u64.pow(u32::from(FIXED_PRECISION - 2))); // 10^7
    let scale_prec8 = QuantityRaw::from(10_u64.pow(u32::from(FIXED_PRECISION - 8))); // 10^1

    prop_oneof![
        // Normal quantities (precision 2): 0.01 to 100.00
        (1_u64..=10000_u64)
            .prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * scale_prec2, 2)),
        // Small quantities (precision 8): 0.00000001 to 0.00000100
        (1_u64..=100_u64)
            .prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * scale_prec8, 8)),
        // Large quantities (precision 2): 100.00 to 10000.00
        (10000_u64..=1_000_000_u64)
            .prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * scale_prec2, 2)),
    ]
}

fn book_order_strategy() -> impl Strategy<Value = BookOrder> {
    (
        prop::sample::select(vec![OrderSide::Buy, OrderSide::Sell]),
        price_strategy(),
        quantity_strategy(),
        // Generate order IDs that are more likely to be unique to avoid cache conflicts
        prop::num::u64::ANY.prop_filter("non-zero order id", |&id| id > 0),
    )
        .prop_map(|(side, price, size, order_id)| BookOrder::new(side, price, size, order_id))
}

fn positive_book_order_strategy() -> impl Strategy<Value = BookOrder> {
    (
        prop::sample::select(vec![OrderSide::Buy, OrderSide::Sell]),
        price_strategy(),
        positive_quantity_strategy(),
        // Generate order IDs that are more likely to be unique to avoid cache conflicts
        prop::num::u64::ANY.prop_filter("non-zero order id", |&id| id > 0),
    )
        .prop_map(|(side, price, size, order_id)| BookOrder::new(side, price, size, order_id))
        .prop_filter("order must have positive size and valid price", |order| {
            order.size.is_positive() && order.price.is_positive()
        })
}

fn positive_quantity_strategy() -> impl Strategy<Value = Quantity> {
    use crate::types::{fixed::FIXED_PRECISION, quantity::QuantityRaw};

    // For precision P, raw values must be multiples of 10^(FIXED_PRECISION - P)
    let scale_prec2 = QuantityRaw::from(10_u64.pow(u32::from(FIXED_PRECISION - 2)));
    let scale_prec3 = QuantityRaw::from(10_u64.pow(u32::from(FIXED_PRECISION - 3)));

    prop_oneof![
        // Small positive quantities (precision 2): 0.01 to 10.00
        (1_u64..=1000_u64)
            .prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * scale_prec2, 2))
            .prop_filter("quantity must be positive", Quantity::is_positive),
        // Medium positive quantities (precision 3): 1.000 to 100.000
        (1000_u64..=100_000_u64)
            .prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * scale_prec3, 3))
            .prop_filter("quantity must be positive", Quantity::is_positive),
        // Large positive quantities (precision 2): 100.00 to 10000.00
        (10000_u64..=1_000_000_u64)
            .prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * scale_prec2, 2))
            .prop_filter("quantity must be positive", Quantity::is_positive),
    ]
}

fn orderbook_operation_strategy() -> impl Strategy<Value = OrderBookOperation> {
    prop_oneof![
        // Higher probability for add/update operations to build book state
        6 => (positive_book_order_strategy(), prop::num::u8::ANY, prop::num::u64::ANY)
            .prop_map(|(order, flags, seq)| OrderBookOperation::Add(order, flags, seq)),
        4 => (book_order_strategy(), prop::num::u8::ANY, prop::num::u64::ANY)
            .prop_map(|(order, flags, seq)| OrderBookOperation::Update(order, flags, seq)),
        3 => (book_order_strategy(), prop::num::u8::ANY, prop::num::u64::ANY)
            .prop_map(|(order, flags, seq)| OrderBookOperation::Delete(order, flags, seq)),
        1 => prop::num::u64::ANY.prop_map(OrderBookOperation::Clear),
        1 => prop::num::u64::ANY.prop_map(OrderBookOperation::ClearBids),
        1 => prop::num::u64::ANY.prop_map(OrderBookOperation::ClearAsks),
    ]
}

fn orderbook_test_strategy() -> impl Strategy<Value = (BookType, Vec<OrderBookOperation>)> {
    let max_operations = book_proptest_max_len(100);

    (
        prop::sample::select(vec![BookType::L1_MBP, BookType::L2_MBP, BookType::L3_MBO]),
        prop::collection::vec(orderbook_operation_strategy(), 10..=max_operations),
    )
}

/// Ensures order book operations form a semantically valid sequence.
///
/// Tracks live order IDs and filters operations to maintain consistency:
/// - Add: Skips if order ID already exists (except `L1_MBP` which allows reuse)
/// - Update/Delete: Only applies to existing orders
/// - Clear: Resets tracked state
/// - `L1_MBP`: Normalizes all order IDs to side constants (1 for Buy, 2 for Sell)
///
/// Duplicate Adds are skipped (except L1) because we cannot disambiguate which
/// occurrence subsequent Update/Delete operations should target.
fn sanitize_operations(
    operations: Vec<OrderBookOperation>,
    book_type: BookType,
) -> Vec<OrderBookOperation> {
    use ahash::{AHashMap, AHashSet};

    let mut live_order_ids: AHashMap<Option<OrderSide>, AHashSet<u64>> = AHashMap::new();
    live_order_ids.insert(Some(OrderSide::Buy), AHashSet::new());
    live_order_ids.insert(Some(OrderSide::Sell), AHashSet::new());

    let mut sanitized = Vec::new();

    for operation in operations {
        match operation {
            OrderBookOperation::Add(order, flags, seq) => {
                // Skip invalid prices/sizes
                if !order.price.is_positive()
                    || order.price.is_undefined()
                    || order.price.raw() == crate::types::price::PRICE_ERROR
                    || !order.size.is_positive()
                {
                    continue;
                }

                let side_set = live_order_ids.get_mut(&order.side).unwrap();

                // For L1_MBP, allow reusing the same order_id (side constant behavior)
                if book_type == BookType::L1_MBP {
                    // L1 uses order_id = side as u64, legitimate reuse
                    let mut l1_order = order;
                    l1_order.order_id = l1_order.side.map_or(0, |side| side as u64);
                    side_set.insert(l1_order.order_id);
                    sanitized.push(OrderBookOperation::Add(l1_order, flags, seq));
                } else {
                    // For L2/L3, skip duplicate order IDs
                    // We cannot disambiguate which order subsequent operations should target
                    if side_set.contains(&order.order_id) {
                        continue; // Skip duplicate Add
                    }

                    side_set.insert(order.order_id);
                    sanitized.push(OrderBookOperation::Add(order, flags, seq));
                }
            }
            OrderBookOperation::Update(mut order, flags, seq) => {
                // Skip invalid prices
                if !order.price.is_positive()
                    || order.price.is_undefined()
                    || order.price.raw() == crate::types::price::PRICE_ERROR
                {
                    continue;
                }

                // For L1_MBP, normalize order_id to side constant
                if book_type == BookType::L1_MBP {
                    order.order_id = order.side.map_or(0, |side| side as u64);
                }

                let side_set = live_order_ids.get_mut(&order.side).unwrap();

                // Only update if order exists in book
                if side_set.contains(&order.order_id) {
                    // If size is zero, this is effectively a delete
                    if order.size.is_zero() {
                        side_set.remove(&order.order_id);
                    }

                    sanitized.push(OrderBookOperation::Update(order, flags, seq));
                }
                // If order doesn't exist, skip the update
            }
            OrderBookOperation::Delete(mut order, flags, seq) => {
                // For L1_MBP, normalize order_id to side constant
                if book_type == BookType::L1_MBP {
                    order.order_id = order.side.map_or(0, |side| side as u64);
                }

                let side_set = live_order_ids.get_mut(&order.side).unwrap();

                // Only delete if order exists in book
                if side_set.contains(&order.order_id) {
                    side_set.remove(&order.order_id);
                    sanitized.push(OrderBookOperation::Delete(order, flags, seq));
                }
                // If order doesn't exist, skip the delete
            }
            OrderBookOperation::Clear(seq) => {
                // Clear all orders
                live_order_ids
                    .get_mut(&Some(OrderSide::Buy))
                    .unwrap()
                    .clear();
                live_order_ids
                    .get_mut(&Some(OrderSide::Sell))
                    .unwrap()
                    .clear();
                sanitized.push(OrderBookOperation::Clear(seq));
            }
            OrderBookOperation::ClearBids(seq) => {
                live_order_ids
                    .get_mut(&Some(OrderSide::Buy))
                    .unwrap()
                    .clear();
                sanitized.push(OrderBookOperation::ClearBids(seq));
            }
            OrderBookOperation::ClearAsks(seq) => {
                live_order_ids
                    .get_mut(&Some(OrderSide::Sell))
                    .unwrap()
                    .clear();
                sanitized.push(OrderBookOperation::ClearAsks(seq));
            }
        }
    }

    sanitized
}

fn test_orderbook_with_operations(book_type: BookType, operations: Vec<OrderBookOperation>) {
    let instrument_id = InstrumentId::from("TEST.VENUE");
    let mut book = OrderBook::new(instrument_id, book_type);
    let mut last_sequence = 0_u64;

    // Sanitize operations to ensure semantic validity
    let operations = sanitize_operations(operations, book_type);
    for operation in operations {
        // Ensure monotonic sequence numbers
        let sequence = match &operation {
            OrderBookOperation::Add(_, _, seq)
            | OrderBookOperation::Update(_, _, seq)
            | OrderBookOperation::Delete(_, _, seq)
            | OrderBookOperation::Clear(seq)
            | OrderBookOperation::ClearBids(seq)
            | OrderBookOperation::ClearAsks(seq) => {
                last_sequence = last_sequence.max(*seq);
                last_sequence
            }
        };

        let ts_event = UnixNanos::from(sequence);

        match operation {
            OrderBookOperation::Add(order, flags, _) => {
                book.add(order, flags, sequence, ts_event);
            }
            OrderBookOperation::Update(order, flags, _) => {
                book.update(order, flags, sequence, ts_event);
            }
            OrderBookOperation::Delete(order, flags, _) => {
                book.delete(order, flags, sequence, ts_event);
            }
            OrderBookOperation::Clear(_) => {
                book.clear(sequence, ts_event);
            }
            OrderBookOperation::ClearBids(_) => {
                book.clear_bids(sequence, ts_event);
            }
            OrderBookOperation::ClearAsks(_) => {
                book.clear_asks(sequence, ts_event);
            }
        }

        // Invariant checks after each operation

        // 1. Sequence and timestamp should be monotonic
        assert!(
            book.sequence >= last_sequence,
            "Sequence should be monotonic: {} >= {}",
            book.sequence,
            last_sequence
        );

        // 2. Update count should increase monotonically
        assert!(
            book.update_count > 0,
            "Update count should be positive after operations"
        );

        // 3. If book has bids/asks, they should have valid prices
        if let Some(best_bid) = book.best_bid_price() {
            assert!(
                best_bid.raw() != crate::types::price::PRICE_UNDEF
                    && best_bid.raw() != crate::types::price::PRICE_ERROR,
                "Best bid should have valid price"
            );
        }

        if let Some(best_ask) = book.best_ask_price() {
            assert!(
                best_ask.raw() != crate::types::price::PRICE_UNDEF
                    && best_ask.raw() != crate::types::price::PRICE_ERROR,
                "Best ask should have valid price"
            );
        }

        // 4. Spread should be non-negative (when both sides exist)
        if let Some(spread) = book.spread() {
            // Note: spread can be negative for crossed markets temporarily
            assert!(spread.is_finite(), "Spread should be finite");
        }

        // 5. Midpoint should be between bid and ask (when both exist)
        if let (Some(bid), Some(ask)) = (book.best_bid_price(), book.best_ask_price())
            && let Some(mid) = book.midpoint()
        {
            assert!(mid.is_finite(), "Midpoint should be finite");

            // Only check ordering for non-crossed markets
            if bid <= ask {
                assert!(
                    mid >= bid.as_f64() && mid <= ask.as_f64(),
                    "Midpoint {mid} should be between bid {bid} and ask {ask}"
                );
            }
        }

        // 6. Book levels should maintain proper ordering
        let bid_prices: Vec<_> = book.bids(None).map(|level| level.price.value).collect();
        for i in 1..bid_prices.len() {
            assert!(
                bid_prices[i - 1] >= bid_prices[i],
                "Bid prices should be in descending order: {} >= {}",
                bid_prices[i - 1],
                bid_prices[i]
            );
        }

        let ask_prices: Vec<_> = book.asks(None).map(|level| level.price.value).collect();
        for i in 1..ask_prices.len() {
            assert!(
                ask_prices[i - 1] <= ask_prices[i],
                "Ask prices should be in ascending order: {} <= {}",
                ask_prices[i - 1],
                ask_prices[i]
            );
        }

        // 7. All levels should have positive size
        for level in book.bids(None) {
            assert!(
                level.size() > 0.0,
                "Bid level should have positive size: {}",
                level.size()
            );
        }

        for level in book.asks(None) {
            assert!(
                level.size() > 0.0,
                "Ask level should have positive size: {}",
                level.size()
            );
        }

        last_sequence = sequence;
    }
}

// Property test verifying order book consistency across random operation sequences.
//
// Tests comprehensive invariants including cache consistency, price ordering, positive sizes,
// and monotonic sequences. Uses sanitize_operations() to ensure valid operation semantics.
#[rstest]
fn prop_test_orderbook_operations() {
    proptest!(|(config in orderbook_test_strategy())| {
        let (book_type, operations) = config;
        test_orderbook_with_operations(book_type, operations);
    });
}

// Test that sanitize_operations correctly skips duplicate Adds
#[rstest]
fn test_sanitize_operations_skips_duplicate_adds() {
    // Create a sequence where the same order ID is added twice, then deleted twice
    let operations = vec![
        OrderBookOperation::Add(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("100.00"),
                Quantity::from(10),
                42,
            ),
            0,
            1,
        ),
        OrderBookOperation::Add(
            BookOrder::new(OrderSide::Buy, Price::from("99.00"), Quantity::from(20), 42),
            0,
            2,
        ),
        OrderBookOperation::Delete(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("100.00"),
                Quantity::from(10),
                42,
            ),
            0,
            3,
        ),
        OrderBookOperation::Delete(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("100.00"),
                Quantity::from(10),
                42,
            ),
            0,
            4,
        ),
    ];

    let sanitized = sanitize_operations(operations, BookType::L3_MBO);

    // After sanitization:
    // - First Add(id=42) is kept
    // - Second Add(id=42) is SKIPPED (duplicate)
    // - First Delete(id=42) removes the order
    // - Second Delete(id=42) is skipped (order doesn't exist)
    assert_eq!(sanitized.len(), 2, "Should have 1 Add + 1 Delete");

    let OrderBookOperation::Add(order, flags, sequence) = &sanitized[0] else {
        panic!("Expected first sanitized operation to be Add");
    };

    assert_eq!(
        *order,
        BookOrder::new(
            OrderSide::Buy,
            Price::from("100.00"),
            Quantity::from(10),
            42,
        )
    );
    assert_eq!(*flags, 0);
    assert_eq!(*sequence, 1);

    // Apply to order book and verify final state
    let instrument_id = InstrumentId::from("TEST.VENUE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    for operation in sanitized {
        match operation {
            OrderBookOperation::Add(order, flags, seq) => {
                book.add(order, flags, seq, UnixNanos::from(seq));
            }
            OrderBookOperation::Delete(order, flags, seq) => {
                book.delete(order, flags, seq, UnixNanos::from(seq));
            }
            _ => {}
        }
    }

    // After the delete, book should be empty
    assert_eq!(book.bids(None).count(), 0, "Book should be empty");
}

// Test that L1_MBP normalizes order IDs for all operations
#[rstest]
fn test_sanitize_operations_l1_id_normalization() {
    // Create L1 operations with random order IDs
    let operations = vec![
        OrderBookOperation::Add(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("100.00"),
                Quantity::from(10),
                999,
            ),
            0,
            1,
        ),
        OrderBookOperation::Update(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("100.50"),
                Quantity::from(15),
                888,
            ),
            0,
            2,
        ),
        OrderBookOperation::Delete(
            BookOrder::new(
                OrderSide::Buy,
                Price::from("100.50"),
                Quantity::from(15),
                777,
            ),
            0,
            3,
        ),
    ];

    let sanitized = sanitize_operations(operations, BookType::L1_MBP);

    // All operations should be normalized to order_id = 1 (Buy as u64)
    assert_eq!(sanitized.len(), 3, "All L1 operations should be kept");

    let OrderBookOperation::Add(order, flags, sequence) = &sanitized[0] else {
        panic!("Expected first sanitized operation to be Add");
    };

    assert_eq!(order.order_id, 1);
    assert_eq!((*flags, *sequence), (0, 1));

    let OrderBookOperation::Update(order, flags, sequence) = &sanitized[1] else {
        panic!("Expected second sanitized operation to be Update");
    };

    assert_eq!(order.order_id, 1);
    assert_eq!((*flags, *sequence), (0, 2));

    let OrderBookOperation::Delete(order, flags, sequence) = &sanitized[2] else {
        panic!("Expected third sanitized operation to be Delete");
    };

    assert_eq!(order.order_id, 1);
    assert_eq!((*flags, *sequence), (0, 3));

    // Apply to order book and verify
    let instrument_id = InstrumentId::from("TEST.VENUE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    for operation in sanitized {
        match operation {
            OrderBookOperation::Add(order, flags, seq) => {
                book.add(order, flags, seq, UnixNanos::from(seq));
            }
            OrderBookOperation::Update(order, flags, seq) => {
                book.update(order, flags, seq, UnixNanos::from(seq));
            }
            OrderBookOperation::Delete(order, flags, seq) => {
                book.delete(order, flags, seq, UnixNanos::from(seq));
            }
            _ => {}
        }
    }

    // After add, update, delete sequence, book should be empty
    assert_eq!(book.bids(None).count(), 0, "L1 book should be empty");
}

// Additional property test focusing on L1 quote/trade tick updates
#[derive(Clone, Debug)]
enum L1Operation {
    QuoteUpdate(Price, Quantity, Price, Quantity),
    TradeUpdate(Price, Quantity, AggressorSide),
}

fn l1_operation_strategy() -> impl Strategy<Value = L1Operation> {
    use crate::types::{fixed::FIXED_PRECISION, price::PriceRaw, quantity::QuantityRaw};

    // For precision 2, raw values must be multiples of 10^(FIXED_PRECISION - 2)
    let price_scale = PriceRaw::from(10_i64.pow(u32::from(FIXED_PRECISION - 2)));
    let qty_scale = QuantityRaw::from(10_u64.pow(u32::from(FIXED_PRECISION - 2)));

    prop_oneof![
        7 => {
            // Use consistent precision for quotes: 0.01 to 100.00
            (
                (1_i64..=10000_i64).prop_map(move |base| Price::from_raw(PriceRaw::from(base) * price_scale, 2)),
                (1_u64..=10000_u64).prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * qty_scale, 2)),
                (1_i64..=10000_i64).prop_map(move |base| Price::from_raw(PriceRaw::from(base) * price_scale, 2)),
                (1_u64..=10000_u64).prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * qty_scale, 2)),
            ).prop_map(|(bid_price, bid_size, ask_price, ask_size)| {
                L1Operation::QuoteUpdate(bid_price, bid_size, ask_price, ask_size)
            })
        },
        3 => (
            (1_i64..=10000_i64).prop_map(move |base| Price::from_raw(PriceRaw::from(base) * price_scale, 2)),
            (1_u64..=10000_u64).prop_map(move |base| Quantity::from_raw(QuantityRaw::from(base) * qty_scale, 2)),
            prop::sample::select(vec![AggressorSide::Buy, AggressorSide::Sell])
        ).prop_map(|(price, size, aggressor)| {
            L1Operation::TradeUpdate(price, size, aggressor)
        }),
    ]
}

fn test_l1_book_with_operations(operations: Vec<L1Operation>) {
    let instrument_id = InstrumentId::from("TEST.VENUE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    for operation in operations {
        match operation {
            L1Operation::QuoteUpdate(bid_price, bid_size, ask_price, ask_size) => {
                // Skip invalid quotes
                if bid_price.raw() == crate::types::price::PRICE_UNDEF
                    || bid_price.raw() == crate::types::price::PRICE_ERROR
                    || ask_price.raw() == crate::types::price::PRICE_UNDEF
                    || ask_price.raw() == crate::types::price::PRICE_ERROR
                    || bid_size.is_zero()
                    || ask_size.is_zero()
                {
                    continue;
                }

                let quote = QuoteTick::new(
                    instrument_id,
                    bid_price,
                    ask_price,
                    bid_size,
                    ask_size,
                    UnixNanos::default(),
                    UnixNanos::default(),
                );

                if book.update_quote_tick(&quote).is_err() {
                    continue; // Skip invalid operations
                }
            }
            L1Operation::TradeUpdate(price, size, aggressor_side) => {
                // Skip invalid trades
                if price.raw() == crate::types::price::PRICE_UNDEF
                    || price.raw() == crate::types::price::PRICE_ERROR
                    || size.is_zero()
                {
                    continue;
                }

                let trade = TradeTick::new(
                    instrument_id,
                    price,
                    size,
                    aggressor_side,
                    TradeId::from("1"),
                    UnixNanos::default(),
                    UnixNanos::default(),
                );

                if book.update_trade_tick(&trade).is_err() {
                    continue; // Skip invalid operations
                }
            }
        }

        // L1 book should always have at most one bid and one ask level
        assert!(
            book.bids(None).count() <= 1,
            "L1 book should have at most one bid level"
        );
        assert!(
            book.asks(None).count() <= 1,
            "L1 book should have at most one ask level"
        );
    }
}

#[rstest]
fn prop_test_l1_book_operations() {
    let max_operations = book_proptest_max_len(50);
    proptest!(|(operations in prop::collection::vec(l1_operation_strategy(), 5..=max_operations))| {
        test_l1_book_with_operations(operations);
    });
}

fn book_proptest_max_len(native: usize) -> usize {
    if cfg!(miri) { native.min(16) } else { native }
}

#[rstest]
fn test_apply_deltas_single_clear_no_f_last() {
    // Test that applying a single CLEAR delta without F_LAST flag doesn't crash
    let instrument_id = InstrumentId::from("TEST.SIM");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Add some initial data to the book
    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.0"),
        Quantity::from("10.0"),
        1,
    );

    book.add(bid, 0, 0, 0.into());

    assert_eq!(book.bids(None).count(), 1);

    // Create a CLEAR delta without F_LAST flag (only F_SNAPSHOT)
    let clear_delta = OrderBookDelta::clear(instrument_id, 0, 0.into(), 0.into());

    // Verify it doesn't have F_LAST
    assert!(!RecordFlag::F_LAST.matches(clear_delta.flags));
    assert!(RecordFlag::F_SNAPSHOT.matches(clear_delta.flags));

    // Create OrderBookDeltas with only the clear delta
    let deltas = OrderBookDeltas::new(instrument_id, vec![clear_delta]);

    // Apply it - should not crash
    book.apply_deltas(&deltas).unwrap();

    // Book should be cleared
    assert_eq!(book.bids(None).count(), 0);
    assert_eq!(book.asks(None).count(), 0);
}

#[rstest]
fn test_apply_deltas_empty_clear_to_empty_book() {
    // Test applying CLEAR to an already empty book
    let instrument_id = InstrumentId::from("TEST.SIM");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Book is already empty
    assert_eq!(book.bids(None).count(), 0);
    assert_eq!(book.asks(None).count(), 0);

    // Create a CLEAR delta
    let clear_delta = OrderBookDelta::clear(instrument_id, 0, 0.into(), 0.into());

    let deltas = OrderBookDeltas::new(instrument_id, vec![clear_delta]);

    // Apply it - should not crash
    book.apply_deltas(&deltas).unwrap();

    // Book should still be empty
    assert_eq!(book.bids(None).count(), 0);
    assert_eq!(book.asks(None).count(), 0);
}

#[rstest]
fn test_apply_delta_resolves_side_from_bids_cache() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    // Add a bid order first
    let order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        123,
    );

    let delta1 = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        order1,
        0,
        1,
        0.into(),
        0.into(),
    );

    book.apply_delta(&delta1).unwrap();

    // Send an update without a side so the bids cache resolves it
    let order2 = BookOrder::new(None, Price::from("100.00"), Quantity::from("5"), 123);

    let delta2 = OrderBookDelta::new(
        instrument_id,
        BookAction::Update,
        order2,
        0,
        2,
        0.into(),
        0.into(),
    );

    // Should successfully resolve side from cache
    book.apply_delta(&delta2).unwrap();

    // Verify the order was updated
    let top_bid = book.bids(Some(1)).next().unwrap();
    assert_eq!(top_bid.price.value, Price::from("100.00"));
    assert_eq!(top_bid.first().unwrap().size, Quantity::from("5"));
}

#[rstest]
fn test_apply_delta_resolves_side_from_asks_cache() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    // Add an ask order first
    let order1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.00"),
        Quantity::from("10"),
        456,
    );

    let delta1 = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        order1,
        0,
        1,
        0.into(),
        0.into(),
    );

    book.apply_delta(&delta1).unwrap();

    // Send a delete without a side so the asks cache resolves it
    let order2 = BookOrder::new(None, Price::from("100.00"), Quantity::from("10"), 456);

    let delta2 = OrderBookDelta::new(
        instrument_id,
        BookAction::Delete,
        order2,
        0,
        2,
        0.into(),
        0.into(),
    );

    // Should successfully resolve side from cache
    book.apply_delta(&delta2).unwrap();

    // Verify the order was deleted
    assert_eq!(book.asks(None).count(), 0);
}

#[rstest]
fn test_apply_delta_error_when_order_not_found_for_side_resolution() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    // An add without a side should error
    let order = BookOrder::new(
        None,
        Price::from("100.00"),
        Quantity::from("10"),
        999, // Non-existent order_id
    );

    let delta = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        order,
        0,
        1,
        0.into(),
        0.into(),
    );

    // Should return error (can't add without knowing side)
    let result = book.apply_delta(&delta);
    assert_eq!(result, Err(BookIntegrityError::NoOrderSide));
}

#[rstest]
fn test_apply_deltas_does_not_validate_children_constructed_literally() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let other_id = InstrumentId::from("MSFT.XNAS");

    let good_delta = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Buy,
            Price::from("100.00"),
            Quantity::from("10"),
            1,
        ),
        0,
        1,
        1.into(),
        1.into(),
    );

    let foreign_delta = OrderBookDelta::new(
        other_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from("5"),
            2,
        ),
        0,
        2,
        2.into(),
        2.into(),
    );

    let deltas = OrderBookDeltas {
        instrument_id,
        deltas: vec![good_delta, foreign_delta],
        flags: 0,
        sequence: 2,
        ts_event: 2.into(),
        ts_init: 2.into(),
    };

    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    // A literal struct bypasses `new_checked`, so the foreign child still reaches
    // the book: `apply_deltas` validates the wrapper only.
    let result = book.apply_deltas(&deltas);

    assert!(result.is_ok());
    assert_eq!(book.best_bid_price(), Some(Price::from("100.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("101.00")));
    assert_eq!(book.update_count, 2);

    // Priced inside the resting ask so it becomes the best, making its arrival
    // observable rather than hidden behind the level from the first batch.
    let mismatched_delta = OrderBookDelta::new(
        other_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.50"),
            Quantity::from("7"),
            3,
        ),
        0,
        3,
        3.into(),
        3.into(),
    );

    // The unchecked form is a documented FFI accommodation; pin that it still
    // accepts a foreign child rather than preserving that by omission.
    let mismatched_deltas = OrderBookDeltas {
        instrument_id,
        deltas: vec![mismatched_delta],
        flags: 0,
        sequence: 3,
        ts_event: 3.into(),
        ts_init: 3.into(),
    };

    book.apply_deltas_unchecked(&mismatched_deltas).unwrap();

    assert_eq!(book.best_ask_price(), Some(Price::from("100.50")));
    assert_eq!(book.update_count, 3);
}

#[rstest]
fn test_apply_delta_skips_update_delete_when_order_not_found() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    // An update without a side for an unknown order should be skipped
    let order = BookOrder::new(
        None,
        Price::from("100.00"),
        Quantity::from("10"),
        999, // Non-existent order_id
    );

    let delta = OrderBookDelta::new(
        instrument_id,
        BookAction::Update,
        order,
        0,
        1,
        0.into(),
        0.into(),
    );

    // Should silently skip (book already consistent)
    book.apply_delta(&delta).unwrap();

    // Try delete as well - should also skip
    let delta2 = OrderBookDelta::new(
        instrument_id,
        BookAction::Delete,
        order,
        0,
        2,
        0.into(),
        0.into(),
    );

    book.apply_delta(&delta2).unwrap();

    assert_eq!(book.sequence, 0);
    assert_eq!(book.ts_last, 0);
    assert_eq!(book.update_count, 0);
    assert!(!book.has_bid());
    assert!(!book.has_ask());
}

#[rstest]
fn test_apply_delta_skips_ambiguous_no_side_update_on_locked_l2_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        0,
    );

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.00"),
        Quantity::from("20"),
        0,
    );

    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        bid,
        0,
        1,
        0.into(),
        0.into(),
    ))
    .unwrap();
    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        ask,
        0,
        2,
        0.into(),
        0.into(),
    ))
    .unwrap();

    // Recover the price-hash order ID shared by both sides via a snapshot round trip
    let snapshot = book.to_deltas(3.into(), 3.into());
    let hash_order_id = snapshot.deltas[1].order.order_id;

    let noside_update = BookOrder::new(
        None,
        Price::from("100.00"),
        Quantity::from("55"),
        hash_order_id,
    );

    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Update,
        noside_update,
        0,
        4,
        0.into(),
        0.into(),
    ))
    .unwrap();
    assert_eq!(
        book.best_bid_size().unwrap(),
        Quantity::from("10"),
        "Ambiguous update must not mutate the bid side"
    );
    assert_eq!(
        book.best_ask_size().unwrap(),
        Quantity::from("20"),
        "Ambiguous update must not mutate the ask side"
    );

    let noside_delete = BookOrder::new(
        None,
        Price::from("100.00"),
        Quantity::from("10"),
        hash_order_id,
    );

    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Delete,
        noside_delete,
        0,
        5,
        0.into(),
        0.into(),
    ))
    .unwrap();
    assert_eq!(
        book.best_bid_size().unwrap(),
        Quantity::from("10"),
        "Ambiguous delete must not mutate the bid side"
    );
    assert_eq!(
        book.best_ask_size().unwrap(),
        Quantity::from("20"),
        "Ambiguous delete must not mutate the ask side"
    );
}

#[rstest]
fn test_apply_delta_errors_on_ambiguous_no_side_add_on_locked_l2_book() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    for side in [OrderSide::Buy, OrderSide::Sell] {
        let order = BookOrder::new(side, Price::from("100.00"), Quantity::from("10"), 0);
        book.apply_delta(&OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            0,
            1,
            0.into(),
            0.into(),
        ))
        .unwrap();
    }

    let snapshot = book.to_deltas(2.into(), 2.into());
    let hash_order_id = snapshot.deltas[1].order.order_id;

    let noside_add = BookOrder::new(
        None,
        Price::from("100.00"),
        Quantity::from("55"),
        hash_order_id,
    );

    let result = book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        noside_add,
        0,
        3,
        0.into(),
        0.into(),
    ));

    assert_eq!(
        result.unwrap_err(),
        BookIntegrityError::AmbiguousOrderSide(hash_order_id)
    );
}

#[rstest]
fn test_l3_ftob_add_only_flow_replaces_top_of_book() {
    // F_TOB add-only top-of-book updates on an L3 book map to the side-constant
    // order ID: each add must move that order (replace the top), not accumulate
    // orphan levels that deletes can never reach.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    let ftob = RecordFlag::F_TOB as u8;

    for (i, price) in ["100.00", "101.00"].iter().enumerate() {
        let order = BookOrder::new(
            OrderSide::Buy,
            Price::from(*price),
            Quantity::from("10"),
            (i + 1) as u64, // Venue order ID, normalized by pre_process_order
        );

        book.apply_delta(&OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            ftob,
            (i + 1) as u64,
            0.into(),
            0.into(),
        ))
        .unwrap();
    }

    assert_eq!(
        book.bids(None).count(),
        1,
        "F_TOB add-only flow must replace the top, not accumulate levels"
    );
    assert_eq!(book.best_bid_price().unwrap(), Price::from("101.00"));

    let delete = BookOrder::new(
        OrderSide::Buy,
        Price::from("101.00"),
        Quantity::from("10"),
        2,
    );

    book.apply_delta(&OrderBookDelta::new(
        instrument_id,
        BookAction::Delete,
        delete,
        ftob,
        3,
        0.into(),
        0.into(),
    ))
    .unwrap();

    assert_eq!(
        book.bids(None).count(),
        0,
        "Delete must not leave a ghost level at the stale price"
    );
}

#[rstest]
fn test_apply_delta_no_order_side_with_zero_order_id_for_clear() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    // Add some orders
    let order1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("10"),
        123,
    );

    let delta1 = OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        order1,
        0,
        1,
        0.into(),
        0.into(),
    );

    book.apply_delta(&delta1).unwrap();

    // Clear with no side and order_id=0 should work
    let delta_clear = OrderBookDelta::clear(instrument_id, 2, 0.into(), 0.into());

    // Should work (no side resolution needed for Clear)
    book.apply_delta(&delta_clear).unwrap();

    // Book should be cleared
    assert_eq!(book.bids(None).count(), 0);
    assert_eq!(book.asks(None).count(), 0);
}

#[rstest]
#[case::add(BookAction::Add)]
#[case::update(BookAction::Update)]
#[case::delete(BookAction::Delete)]
fn test_apply_delta_no_order_side_with_zero_order_id_errors(
    #[case] action: BookAction,
    #[values(BookType::L1_MBP, BookType::L2_MBP, BookType::L3_MBO)] book_type: BookType,
) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, book_type);
    let order = BookOrder::new(None, Price::from("100.00"), Quantity::from("10"), 0);
    let delta = OrderBookDelta::new(instrument_id, action, order, 0, 1, 1.into(), 1.into());

    let result = book.apply_delta(&delta);

    assert_eq!(result, Err(BookIntegrityError::NoOrderSide));
    assert_eq!(book.sequence, 0);
    assert_eq!(book.update_count, 0);
}

#[rstest]
fn test_l1_snapshot_tardis_style_selects_best_prices() {
    // Simulates Tardis snapshot format: Clear + bids + asks with F_LAST only on last ask
    // Verifies L1_MBP correctly accumulates all levels and selects best prices
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    // Tardis snapshot format:
    // 1. Clear delta (F_SNAPSHOT)
    // 2. Bid deltas (F_SNAPSHOT)
    // 3. Ask deltas (F_SNAPSHOT, last one has F_LAST)

    let mut deltas = Vec::new();

    // Clear delta
    deltas.push(OrderBookDelta::clear(instrument_id, 0, 0.into(), 0.into()));

    // Bid levels: 99, 100, 101 (best bid should be 101)
    for price in ["99.00", "100.00", "101.00"] {
        let order = BookOrder::new(
            OrderSide::Buy,
            Price::from(price),
            Quantity::from("10"),
            0, // order_id will be normalized by pre_process_order
        );

        deltas.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            RecordFlag::F_SNAPSHOT as u8,
            0,
            0.into(),
            0.into(),
        ));
    }

    // Ask levels: 105, 104, 103, 102 (best ask should be 102)
    let ask_prices = ["105.00", "104.00", "103.00", "102.00"];
    for (i, price) in ask_prices.iter().enumerate() {
        let order = BookOrder::new(
            OrderSide::Sell,
            Price::from(*price),
            Quantity::from("10"),
            0,
        );

        // Last ask gets F_LAST
        let flags = if i == ask_prices.len() - 1 {
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        } else {
            RecordFlag::F_SNAPSHOT as u8
        };

        deltas.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            flags,
            0,
            0.into(),
            0.into(),
        ));
    }

    // Apply all deltas
    let order_book_deltas = OrderBookDeltas::new(instrument_id, deltas);
    book.apply_deltas(&order_book_deltas).unwrap();

    // Verify best prices
    assert_eq!(
        book.best_bid_price(),
        Some(Price::from("101.00")),
        "L1 snapshot should select best bid (101) from all bid levels"
    );
    assert_eq!(
        book.best_ask_price(),
        Some(Price::from("102.00")),
        "L1 snapshot should select best ask (102) from all ask levels"
    );
}

#[rstest]
fn test_l1_consecutive_snapshots_clear_between() {
    // Verifies that consecutive Tardis-style snapshots correctly clear previous state
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    // First snapshot: bids at 100, 101; asks at 102, 103
    let mut deltas1 = Vec::new();
    deltas1.push(OrderBookDelta::clear(instrument_id, 0, 0.into(), 0.into()));
    for price in ["100.00", "101.00"] {
        deltas1.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(OrderSide::Buy, Price::from(price), Quantity::from("10"), 0),
            RecordFlag::F_SNAPSHOT as u8,
            0,
            0.into(),
            0.into(),
        ));
    }

    for (i, price) in ["103.00", "102.00"].iter().enumerate() {
        let flags = if i == 1 {
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        } else {
            RecordFlag::F_SNAPSHOT as u8
        };

        deltas1.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from(*price),
                Quantity::from("10"),
                0,
            ),
            flags,
            0,
            0.into(),
            0.into(),
        ));
    }

    book.apply_deltas(&OrderBookDeltas::new(instrument_id, deltas1))
        .unwrap();
    assert_eq!(book.best_bid_price(), Some(Price::from("101.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("102.00")));

    // Second snapshot: worse prices - bids at 95, 96; asks at 108, 107
    let mut deltas2 = Vec::new();
    deltas2.push(OrderBookDelta::clear(instrument_id, 0, 1.into(), 1.into()));
    for price in ["95.00", "96.00"] {
        deltas2.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(OrderSide::Buy, Price::from(price), Quantity::from("10"), 0),
            RecordFlag::F_SNAPSHOT as u8,
            0,
            1.into(),
            1.into(),
        ));
    }

    for (i, price) in ["108.00", "107.00"].iter().enumerate() {
        let flags = if i == 1 {
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        } else {
            RecordFlag::F_SNAPSHOT as u8
        };

        deltas2.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from(*price),
                Quantity::from("10"),
                0,
            ),
            flags,
            0,
            1.into(),
            1.into(),
        ));
    }

    book.apply_deltas(&OrderBookDeltas::new(instrument_id, deltas2))
        .unwrap();

    // Should have new (worse) prices, not old prices
    assert_eq!(
        book.best_bid_price(),
        Some(Price::from("96.00")),
        "Second snapshot should clear first, best bid is 96"
    );
    assert_eq!(
        book.best_ask_price(),
        Some(Price::from("107.00")),
        "Second snapshot should clear first, best ask is 107"
    );
}

#[rstest]
#[case::buy_crosses_all_asks(
    OrderSide::Buy,
    "2.020",  // price above all asks
    vec![("2.000", 1.0), ("2.010", 2.0), ("2.011", 3.0)],  // expected: all 3 ask levels
)]
#[case::buy_crosses_some_asks(
    OrderSide::Buy,
    "2.010",  // price at middle ask
    vec![("2.000", 1.0), ("2.010", 2.0)],  // expected: 2 ask levels
)]
#[case::buy_crosses_one_ask(
    OrderSide::Buy,
    "2.005",  // price between first and second ask
    vec![("2.000", 1.0)],  // expected: 1 ask level
)]
#[case::buy_crosses_no_asks(
    OrderSide::Buy,
    "1.999",  // price below all asks
    vec![],  // expected: no levels
)]
#[case::sell_crosses_all_bids(
    OrderSide::Sell,
    "0.980",  // price below all bids
    vec![("1.000", 1.0), ("0.990", 2.0), ("0.989", 3.0)],  // expected: all 3 bid levels
)]
#[case::sell_crosses_some_bids(
    OrderSide::Sell,
    "0.990",  // price at middle bid
    vec![("1.000", 1.0), ("0.990", 2.0)],  // expected: 2 bid levels
)]
#[case::sell_crosses_one_bid(
    OrderSide::Sell,
    "0.995",  // price between first and second bid
    vec![("1.000", 1.0)],  // expected: 1 bid level
)]
#[case::sell_crosses_no_bids(
    OrderSide::Sell,
    "1.001",  // price above all bids
    vec![],  // expected: no levels
)]
fn test_get_all_crossed_levels(
    #[case] order_side: OrderSide,
    #[case] price_str: &str,
    #[case] expected: Vec<(&str, f64)>,
) {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    // Add asks
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("2.011"),
            Quantity::from("3.0"),
            0,
        ),
        0,
        0,
        1.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("2.010"),
            Quantity::from("2.0"),
            0,
        ),
        0,
        1,
        2.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Sell,
            Price::from("2.000"),
            Quantity::from("1.0"),
            0,
        ),
        0,
        2,
        3.into(),
    );

    // Add bids
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("1.000"),
            Quantity::from("1.0"),
            0,
        ),
        0,
        3,
        4.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("0.990"),
            Quantity::from("2.0"),
            0,
        ),
        0,
        4,
        5.into(),
    );
    book.add(
        BookOrder::new(
            OrderSide::Buy,
            Price::from("0.989"),
            Quantity::from("3.0"),
            0,
        ),
        0,
        5,
        6.into(),
    );

    let price = Price::from(price_str);
    let size_precision = 1;
    let levels = book.get_all_crossed_levels(order_side, price, size_precision);

    assert_eq!(
        levels.len(),
        expected.len(),
        "Expected {} levels, was {}",
        expected.len(),
        levels.len()
    );

    for (i, (exp_price, exp_size)) in expected.iter().enumerate() {
        assert_eq!(
            levels[i].0,
            Price::from(*exp_price),
            "Level {i} price mismatch"
        );
        assert_eq!(levels[i].1.as_f64(), *exp_size, "Level {i} size mismatch");
    }
}

#[rstest]
fn test_to_deltas_empty_book_has_f_last_on_clear() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let deltas = book.to_deltas(0.into(), 0.into());

    assert_eq!(deltas.deltas.len(), 1);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert!(RecordFlag::F_LAST.matches(deltas.deltas[0].flags));
    assert!(RecordFlag::F_SNAPSHOT.matches(deltas.deltas[0].flags));
}

#[rstest]
#[case::bid(OrderSide::Buy, "100.00")]
#[case::ask(OrderSide::Sell, "101.00")]
fn test_to_deltas_one_sided_book_marks_order_as_last(#[case] side: OrderSide, #[case] price: &str) {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    let order = BookOrder::new(side, Price::from(price), Quantity::from(10), 1);
    book.add(order, 0, 7, 8.into());

    let deltas = book.to_deltas(9.into(), 10.into());
    let expected = vec![
        OrderBookDelta::clear(instrument_id, 7, 9.into(), 10.into()),
        OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
            7,
            9.into(),
            10.into(),
        ),
    ];

    assert_eq!(deltas.deltas, expected);
}

#[rstest]
fn test_to_deltas_non_empty_book_has_f_last_on_last_order() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let bid = BookOrder::new(OrderSide::Buy, Price::from("100.00"), Quantity::from(10), 1);

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from(20),
        2,
    );

    book.add(bid, 0, 1, 1.into());
    book.add(ask, 0, 2, 2.into());

    let deltas = book.to_deltas(0.into(), 0.into());

    assert_eq!(deltas.deltas.len(), 3);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert!(!RecordFlag::F_LAST.matches(deltas.deltas[0].flags));

    assert_eq!(deltas.deltas[1].action, BookAction::Add);
    assert!(!RecordFlag::F_LAST.matches(deltas.deltas[1].flags));
    assert!(RecordFlag::F_SNAPSHOT.matches(deltas.deltas[1].flags));

    assert_eq!(deltas.deltas[2].action, BookAction::Add);
    assert!(RecordFlag::F_LAST.matches(deltas.deltas[2].flags));
    assert!(RecordFlag::F_SNAPSHOT.matches(deltas.deltas[2].flags));
}

#[rstest]
fn test_to_deltas_preserves_price_time_priority_and_metadata() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);

    let orders = [
        (OrderSide::Sell, "101.00", "4.0", 77),
        (OrderSide::Buy, "99.99", "3.25", 12),
        (OrderSide::Sell, "101.00", "6.25", 5),
        (OrderSide::Buy, "100.25", "2.5", 91),
        (OrderSide::Sell, "101.75", "7.0", 2),
    ]
    .map(|(side, price, size, id)| {
        let price = Price::from(price);
        let size = Quantity::from(size);
        BookOrder::new(side, price, size, id)
    });

    for (index, order) in orders.into_iter().enumerate() {
        let sequence = 8 + index as u64;
        book.add(order, 0, sequence, 20.into());
    }

    let sequence = 12;
    let ts_event = 40.into();
    let ts_init = 41.into();
    let snapshot = book.to_deltas(ts_event, ts_init);
    let snapshot_flag = RecordFlag::F_SNAPSHOT as u8;
    let last_flag = snapshot_flag | RecordFlag::F_LAST as u8;

    let expected = [
        (orders[3], snapshot_flag),
        (orders[1], snapshot_flag),
        (orders[0], snapshot_flag),
        (orders[2], snapshot_flag),
        (orders[4], last_flag),
    ];

    assert_eq!(snapshot.instrument_id, instrument_id);
    assert_eq!(snapshot.sequence, sequence);
    assert_eq!(snapshot.ts_event, ts_event);
    assert_eq!(snapshot.ts_init, ts_init);
    assert_eq!(snapshot.flags, last_flag);
    assert_eq!(snapshot.deltas.len(), 1 + expected.len());
    let clear = OrderBookDelta::clear(instrument_id, sequence, ts_event, ts_init);
    assert_eq!(snapshot.deltas[0], clear);

    for (delta, (order, flags)) in snapshot.deltas[1..].iter().zip(expected) {
        let expected = OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            flags,
            sequence,
            ts_event,
            ts_init,
        );

        assert_eq!(*delta, expected);
        assert_eq!(delta.order.side, order.side);
        assert_eq!(delta.order.price, order.price);
        assert_eq!(delta.order.price.precision, order.price.precision);
        assert_eq!(delta.order.size, order.size);
        assert_eq!(delta.order.size.precision, order.size.precision);
    }
}

fn make_delta(
    instrument_id: InstrumentId,
    action: BookAction,
    side: impl Into<Option<OrderSide>>,
    price: &str,
    size: &str,
    order_id: u64,
    ts: u64,
) -> OrderBookDelta {
    OrderBookDelta::new(
        instrument_id,
        action,
        BookOrder::new(side, Price::from(price), Quantity::from(size), order_id),
        0,
        0,
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    )
}

#[rstest]
#[should_panic(expected = "must not be empty")]
fn test_deltas_to_quotes_panics_on_empty() {
    let _ = OrderBook::deltas_to_quotes(BookType::L3_MBO, &[]);
}

#[rstest]
fn test_deltas_to_quotes_no_quotes_from_single_side() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![make_delta(
        id,
        BookAction::Add,
        OrderSide::Buy,
        "100.00",
        "10",
        1,
        1000,
    )];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert!(quotes.is_empty());
}

#[rstest]
fn test_deltas_to_quotes_emits_on_two_sided_book() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            2,
            2000,
        ),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].bid_price, Price::from("99.00"));
    assert_eq!(quotes[0].ask_price, Price::from("101.00"));
    assert_eq!(quotes[0].ts_event, UnixNanos::from(2000_u64));
}

#[rstest]
#[case("1", "0.5", "1.0", "0.5")]
#[case("0.25", "1", "0.25", "1.00")]
#[case("1", "0.500", "1.000", "0.500")]
#[cfg_attr(
    feature = "defi",
    case(
        "400000000000",
        "1.000000000000000010",
        "400000000000.00000000000000000",
        "1.00000000000000001"
    )
)]
fn test_deltas_to_quotes_preserves_mixed_size_precision(
    #[case] bid_size: &str,
    #[case] ask_size: &str,
    #[case] expected_bid: &str,
    #[case] expected_ask: &str,
    #[values(BookType::L2_MBP, BookType::L3_MBO)] book_type: BookType,
) {
    let id = InstrumentId::from("TEST.VENUE");
    let mut deltas = vec![
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Buy,
            "99.00",
            bid_size,
            1,
            1000,
        ),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            ask_size,
            2,
            2000,
        ),
    ];
    deltas[1].ts_init = 2007.into();
    let bid_size = Quantity::from(expected_bid);
    let ask_size = Quantity::from(expected_ask);
    let bid_price = Price::from("99.00");
    let ask_price = Price::from("101.00");
    let ts_event = UnixNanos::from(2000);
    let ts_init = UnixNanos::from(2007);

    let expected = QuoteTick::new(
        id, bid_price, ask_price, bid_size, ask_size, ts_event, ts_init,
    );

    let quotes = OrderBook::deltas_to_quotes(book_type, &deltas);

    assert_eq!(quotes, vec![expected]);
    assert_eq!(quotes[0].bid_size.raw(), bid_size.raw());
    assert_eq!(quotes[0].ask_size.raw(), ask_size.raw());
    assert_eq!(quotes[0].bid_size.precision, bid_size.precision);
    assert_eq!(quotes[0].ask_size.precision, ask_size.precision);
}

#[rstest]
#[case(OrderSide::Buy, "1.25", "0.50")]
#[case(OrderSide::Sell, "0.50", "1.25")]
fn test_deltas_to_quotes_preserves_mixed_precision_within_level(
    #[case] side: OrderSide,
    #[case] expected_bid: &str,
    #[case] expected_ask: &str,
) {
    let id = InstrumentId::from("TEST.VENUE");

    let (price, other_side, other_price) = match side {
        OrderSide::Buy => ("99.00", OrderSide::Sell, "101.00"),
        OrderSide::Sell => ("101.00", OrderSide::Buy, "99.00"),
    };

    let mut deltas = vec![
        make_delta(id, BookAction::Add, side, price, "1", 1, 1000),
        make_delta(id, BookAction::Add, side, price, "0.25", 2, 2000),
        make_delta(id, BookAction::Add, other_side, other_price, "0.5", 3, 3000),
    ];
    deltas[2].ts_init = 3007.into();
    let bid_size = Quantity::from(expected_bid);
    let ask_size = Quantity::from(expected_ask);
    let bid_price = Price::from("99.00");
    let ask_price = Price::from("101.00");
    let ts_event = UnixNanos::from(3000);
    let ts_init = UnixNanos::from(3007);

    let expected = QuoteTick::new(
        id, bid_price, ask_price, bid_size, ask_size, ts_event, ts_init,
    );

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes, vec![expected]);
    assert_eq!(quotes[0].bid_size.raw(), bid_size.raw());
    assert_eq!(quotes[0].ask_size.raw(), ask_size.raw());
    assert_eq!(quotes[0].bid_size.precision, bid_size.precision);
    assert_eq!(quotes[0].ask_size.precision, ask_size.precision);
}

#[cfg(feature = "defi")]
#[rstest]
#[case("1", "1.000000000000000000")]
#[case("0.25000000000000001", "0.250000000000000010")]
fn test_deltas_to_quotes_rescales_native_sizes(
    #[case] bid_size: &str,
    #[case] expected_bid: &str,
    #[values(BookType::L2_MBP, BookType::L3_MBO)] book_type: BookType,
) {
    let id = InstrumentId::from("TEST.VENUE");
    let ask_size = "0.500000000000000001";
    let deltas = vec![
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Buy,
            "99.00",
            bid_size,
            1,
            1000,
        ),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            ask_size,
            2,
            2000,
        ),
    ];
    let bid_size = Quantity::from(expected_bid);
    let ask_size = Quantity::from(ask_size);
    let bid_price = Price::from("99.00");
    let ask_price = Price::from("101.00");
    let ts_event = UnixNanos::from(2000);
    let ts_init = UnixNanos::from(2000);

    let expected = QuoteTick::new(
        id, bid_price, ask_price, bid_size, ask_size, ts_event, ts_init,
    );

    let quotes = OrderBook::deltas_to_quotes(book_type, &deltas);

    assert_eq!(quotes, vec![expected]);
    assert_eq!(quotes[0].bid_size.raw(), bid_size.raw());
    assert_eq!(quotes[0].ask_size.raw(), ask_size.raw());
    assert_eq!(quotes[0].bid_size.precision, bid_size.precision);
    assert_eq!(quotes[0].ask_size.precision, ask_size.precision);
}

#[rstest]
fn test_deltas_to_quotes_suppresses_duplicate_bbo() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            2,
            2000,
        ),
        // Add deeper bid - BBO unchanged
        make_delta(id, BookAction::Add, OrderSide::Buy, "98.00", "5", 3, 3000),
        // Add deeper ask - BBO unchanged
        make_delta(id, BookAction::Add, OrderSide::Sell, "102.00", "5", 4, 4000),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes.len(), 1, "Non-BBO changes should not produce quotes");
}

#[rstest]
fn test_deltas_to_quotes_emits_on_bid_improve() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            2,
            2000,
        ),
        // Better bid
        make_delta(id, BookAction::Add, OrderSide::Buy, "100.00", "5", 3, 3000),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0].bid_price, Price::from("99.00"));
    assert_eq!(quotes[1].bid_price, Price::from("100.00"));
    assert_eq!(quotes[1].ask_price, Price::from("101.00"));
}

#[rstest]
fn test_deltas_to_quotes_emits_on_ask_improve() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            2,
            2000,
        ),
        // Better ask
        make_delta(id, BookAction::Add, OrderSide::Sell, "100.50", "5", 3, 3000),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[1].ask_price, Price::from("100.50"));
}

#[rstest]
fn test_deltas_to_quotes_emits_on_cancel_changes_bbo() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(id, BookAction::Add, OrderSide::Buy, "98.00", "10", 2, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            3,
            2000,
        ),
        // Cancel best bid - BBO changes to 98.00
        make_delta(
            id,
            BookAction::Delete,
            OrderSide::Buy,
            "99.00",
            "0",
            1,
            3000,
        ),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0].bid_price, Price::from("99.00"));
    assert_eq!(quotes[1].bid_price, Price::from("98.00"));
    assert_eq!(quotes[1].ask_price, Price::from("101.00"));
}

#[rstest]
fn test_deltas_to_quotes_preserves_timestamps() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Buy,
            "99.00",
            "10",
            1,
            100_000,
        ),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            2,
            200_000,
        ),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Buy,
            "100.00",
            "5",
            3,
            300_000,
        ),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes[0].ts_event, UnixNanos::from(200_000_u64));
    assert_eq!(quotes[0].ts_init, UnixNanos::from(200_000_u64));
    assert_eq!(quotes[1].ts_event, UnixNanos::from(300_000_u64));
    assert_eq!(quotes[1].ts_init, UnixNanos::from(300_000_u64));
}

#[rstest]
fn test_deltas_to_quotes_preserves_instrument_id() {
    let id = InstrumentId::from("AAPL.XNAS");
    let deltas = vec![
        make_delta(id, BookAction::Add, OrderSide::Buy, "150.00", "10", 1, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "151.00",
            "10",
            2,
            2000,
        ),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes[0].instrument_id, id);
}

#[rstest]
fn test_deltas_to_quotes_works_with_l2_book() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 0, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            0,
            2000,
        ),
        make_delta(id, BookAction::Add, OrderSide::Buy, "100.00", "5", 0, 3000),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L2_MBP, &deltas);

    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[1].bid_price, Price::from("100.00"));
}

#[rstest]
fn test_deltas_to_quotes_multiple_bbo_changes() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        // Initial book
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            2,
            2000,
        ),
        // Bid improves
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.50", "5", 3, 3000),
        // Ask improves
        make_delta(id, BookAction::Add, OrderSide::Sell, "100.50", "5", 4, 4000),
        // Both change via cancels
        make_delta(
            id,
            BookAction::Delete,
            OrderSide::Buy,
            "99.50",
            "0",
            3,
            5000,
        ),
        make_delta(
            id,
            BookAction::Delete,
            OrderSide::Sell,
            "100.50",
            "0",
            4,
            6000,
        ),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes.len(), 5);

    assert_eq!(quotes[0].bid_price, Price::from("99.00"));
    assert_eq!(quotes[0].ask_price, Price::from("101.00"));

    assert_eq!(quotes[1].bid_price, Price::from("99.50"));
    assert_eq!(quotes[1].ask_price, Price::from("101.00"));

    assert_eq!(quotes[2].bid_price, Price::from("99.50"));
    assert_eq!(quotes[2].ask_price, Price::from("100.50"));

    assert_eq!(quotes[3].bid_price, Price::from("99.00"));
    assert_eq!(quotes[3].ask_price, Price::from("100.50"));

    assert_eq!(quotes[4].bid_price, Price::from("99.00"));
    assert_eq!(quotes[4].ask_price, Price::from("101.00"));
}

#[rstest]
fn test_deltas_to_quotes_emits_after_clear_with_same_prices() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        // Build two-sided book at 99/101
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            2,
            2000,
        ),
        // Clear wipes the book
        OrderBookDelta::clear(id, 0, 3000.into(), 3000.into()),
        // Rebuild at the same prices
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 3, 4000),
        make_delta(
            id,
            BookAction::Add,
            OrderSide::Sell,
            "101.00",
            "10",
            4,
            5000,
        ),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    // Must get two quotes: one before clear, one after rebuild
    assert_eq!(quotes.len(), 2);
    assert_eq!(quotes[0].ts_event, UnixNanos::from(2000));
    assert_eq!(quotes[1].ts_event, UnixNanos::from(5000));
}

#[rstest]
fn test_deltas_to_quotes_aggregates_level_sizes_for_l3() {
    let id = InstrumentId::from("TEST.VENUE");
    let deltas = vec![
        // Multiple bid orders at same price (one-sided, no quote yet)
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "10", 1, 1000),
        make_delta(id, BookAction::Add, OrderSide::Buy, "99.00", "20", 2, 2000),
        // First ask completes two-sided book, emits quote with
        // aggregate bid size (30) and single ask size (5)
        make_delta(id, BookAction::Add, OrderSide::Sell, "101.00", "5", 3, 3000),
    ];

    let quotes = OrderBook::deltas_to_quotes(BookType::L3_MBO, &deltas);

    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].bid_size, Quantity::from("30"));
    assert_eq!(quotes[0].ask_size, Quantity::from("5"));
}

fn create_book_with_levels(bids: &[(&str, i64, u64)], asks: &[(&str, i64, u64)]) -> OrderBook {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    for &(price, size, id) in bids {
        let order = BookOrder::new(OrderSide::Buy, Price::from(price), Quantity::from(size), id);
        book.add(order, 0, id, id.into());
    }

    for &(price, size, id) in asks {
        let order = BookOrder::new(
            OrderSide::Sell,
            Price::from(price),
            Quantity::from(size),
            id,
        );

        book.add(order, 0, id, id.into());
    }

    book
}

#[rstest]
fn test_bids_range_down_to_returns_levels_at_or_above_price() {
    let book = create_book_with_levels(
        &[
            ("100.00", 10, 1),
            ("99.00", 20, 2),
            ("98.00", 30, 3),
            ("97.00", 40, 4),
        ],
        &[],
    );

    let bound = BookPrice::new(Price::from("98.00"), OrderSide::Buy);

    assert_eq!(book.bids.levels.range(..=bound).count(), 3);
}

#[rstest]
fn test_asks_range_up_to_returns_levels_at_or_below_price() {
    let book = create_book_with_levels(
        &[],
        &[
            ("101.00", 10, 1),
            ("102.00", 20, 2),
            ("103.00", 30, 3),
            ("104.00", 40, 4),
        ],
    );

    let bound = BookPrice::new(Price::from("103.00"), OrderSide::Sell);

    assert_eq!(book.asks.levels.range(..=bound).count(), 3);
}

#[rstest]
fn test_bids_range_down_to_empty_when_price_above_all_bids() {
    let book = create_book_with_levels(&[("100.00", 10, 1), ("99.00", 20, 2)], &[]);

    // Buy-side BTreeMap sorts descending, so BookPrice(101, Buy) sorts
    // before all existing entries making the range empty
    let bound = BookPrice::new(Price::from("101.00"), OrderSide::Buy);

    assert_eq!(book.bids.levels.range(..=bound).count(), 0);
}

#[rstest]
fn test_asks_range_up_to_empty_when_price_below_all_asks() {
    let book = create_book_with_levels(&[], &[("101.00", 10, 1), ("102.00", 20, 2)]);

    let bound = BookPrice::new(Price::from("100.00"), OrderSide::Sell);

    assert_eq!(book.asks.levels.range(..=bound).count(), 0);
}

#[rstest]
fn test_bids_range_down_to_returns_all_at_lowest_bid() {
    let book = create_book_with_levels(
        &[("100.00", 10, 1), ("99.00", 20, 2), ("98.00", 30, 3)],
        &[],
    );

    let bound = BookPrice::new(Price::from("98.00"), OrderSide::Buy);

    assert_eq!(book.bids.levels.range(..=bound).count(), 3);
}

#[rstest]
fn test_asks_range_up_to_returns_all_at_highest_ask() {
    let book = create_book_with_levels(
        &[],
        &[("101.00", 10, 1), ("102.00", 20, 2), ("103.00", 30, 3)],
    );

    let bound = BookPrice::new(Price::from("103.00"), OrderSide::Sell);

    assert_eq!(book.asks.levels.range(..=bound).count(), 3);
}

#[rstest]
fn test_bids_range_down_to_single_exact_top() {
    let book = create_book_with_levels(
        &[("100.00", 10, 1), ("99.00", 20, 2), ("98.00", 30, 3)],
        &[],
    );

    let bound = BookPrice::new(Price::from("100.00"), OrderSide::Buy);
    let levels: Vec<_> = book.bids.levels.range(..=bound).collect();

    assert_eq!(levels.len(), 1);
    assert_eq!(levels[0].0.value, Price::from("100.00"));
}

#[rstest]
fn test_asks_range_up_to_single_exact_bottom() {
    let book = create_book_with_levels(
        &[],
        &[("101.00", 10, 1), ("102.00", 20, 2), ("103.00", 30, 3)],
    );

    let bound = BookPrice::new(Price::from("101.00"), OrderSide::Sell);
    let levels: Vec<_> = book.asks.levels.range(..=bound).collect();

    assert_eq!(levels.len(), 1);
    assert_eq!(levels[0].0.value, Price::from("101.00"));
}

#[rstest]
fn test_book_get_levels_for_price_buy_crosses_two_levels() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.001"),
        Quantity::from("10.0"),
        0,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.002"),
        Quantity::from("20.0"),
        0,
    );

    let ask3 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.003"),
        Quantity::from("30.0"),
        0,
    );

    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());
    book.add(ask3, 0, 3, 3.into());

    let result = book.get_all_crossed_levels(OrderSide::Buy, Price::from("1.002"), 1);

    assert_eq!(
        result,
        vec![
            (Price::from("1.001"), Quantity::from("10.0")),
            (Price::from("1.002"), Quantity::from("20.0")),
        ]
    );
}

#[rstest]
fn test_l3_best_sizes_sum_all_orders() {
    let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L3_MBO);
    for (id, side, price, size) in [
        (1, OrderSide::Buy, "100", "2"),
        (2, OrderSide::Buy, "100", "3.5"),
        (3, OrderSide::Sell, "101", "5"),
        (4, OrderSide::Sell, "101", "7.25"),
    ] {
        book.add(
            BookOrder::new(side, Price::from(price), Quantity::from(size), id),
            0,
            id,
            id.into(),
        );
    }

    assert_eq!(book.best_bid_size().unwrap().to_string(), "5.5");
    assert_eq!(book.best_ask_size().unwrap().to_string(), "12.25");
}

#[cfg(feature = "defi")]
#[rstest]
#[case(
    "400000000000",
    "1.000000000000000010",
    Some("400000000001.00000000000000001")
)]
#[case(
    "4000000000000",
    "1.000000000000000000",
    Some("4000000000001.0000000000000000")
)]
#[case("400000000000", "1.000000000000000001", None)]
fn test_l3_best_size_downscales_only_when_exact(
    #[case] large: &str,
    #[case] native: &str,
    #[case] expected: Option<&str>,
) {
    let mut book = OrderBook::new(InstrumentId::from("ETHUSDT.BINANCE"), BookType::L3_MBO);
    for (id, size) in [(1, large), (2, native)] {
        book.add(
            BookOrder::new(OrderSide::Buy, Price::from("100"), Quantity::from(size), id),
            0,
            id,
            id.into(),
        );
    }

    assert_eq!(
        book.best_bid_size().map(|size| size.to_string()).as_deref(),
        expected
    );
}

#[cfg(feature = "defi")]
#[rstest]
fn test_l3_best_sizes_preserve_independent_scales() {
    let mut book = OrderBook::new(InstrumentId::from("ETHUSDT.BINANCE"), BookType::L3_MBO);
    let bid = Quantity::from("400000000000");
    let ask = Quantity::from("0.000000000000000001");
    book.add(
        BookOrder::new(OrderSide::Buy, Price::from("100"), bid, 1),
        0,
        1,
        1.into(),
    );
    book.add(
        BookOrder::new(OrderSide::Sell, Price::from("101"), ask, 2),
        0,
        2,
        2.into(),
    );

    assert_eq!(book.best_bid_size(), Some(bid));
    assert_eq!(book.best_ask_size(), Some(ask));
    assert_eq!(book.best_sizes(Some(0)), None);
}

#[cfg(feature = "defi")]
#[rstest]
#[case(18, "3.000000000000000000")]
#[case(2, "3.00")]
fn test_l3_level_mixed_scales(#[case] precision: u8, #[case] expected: &str) {
    let mut book = OrderBook::new(InstrumentId::from("ETHUSDT.BINANCE"), BookType::L3_MBO);
    let price = Price::from("101");

    for (id, size) in [(1, "1"), (2, "2.000000000000000000")] {
        book.add(
            BookOrder::new(OrderSide::Sell, price, Quantity::from(size), id),
            0,
            id,
            id.into(),
        );
    }

    let size = book.get_quantity_at_level(price, OrderSide::Buy, precision);
    let crossed = book.get_all_crossed_levels(OrderSide::Buy, price, precision);
    assert_eq!(size.to_string(), expected);
    assert_eq!(crossed, vec![(price, Quantity::from(expected))]);
    assert_eq!(crossed[0].1.precision, precision);
    assert_eq!(
        book.best_ask_size().unwrap().to_string(),
        "3.000000000000000000"
    );
}

#[rstest]
#[cfg(feature = "defi")]
fn test_mixed_level_rejects_inexact_downscale() {
    let mut book = OrderBook::new(InstrumentId::from("ETHUSDT.BINANCE"), BookType::L3_MBO);
    let price = Price::from("101");
    let size = Quantity::from("0.000000000000000001");
    book.add(
        BookOrder::new(OrderSide::Sell, price, size, 1),
        0,
        1,
        1.into(),
    );

    assert!(
        book.get_quantity_at_level_checked(price, OrderSide::Buy, 17)
            .is_err()
    );
    assert!(
        book.get_all_crossed_levels_checked(OrderSide::Buy, price, 17)
            .is_err()
    );
}

#[rstest]
fn test_book_get_levels_for_price_preserves_raw_size() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let price = Price::from("1.001");
    let size = Quantity::from_raw(9_007_199_253_999_999_999 as QuantityRaw, FIXED_PRECISION);
    let ask = BookOrder::new(OrderSide::Sell, price, size, 0);
    book.add(ask, 0, 1, 1.into());

    let result = book.get_all_crossed_levels(OrderSide::Buy, price, FIXED_PRECISION);

    assert_eq!(result, vec![(price, size)]);
}

#[cfg(not(feature = "high-precision"))]
#[rstest]
#[should_panic(expected = "Overflow occurred when summing `BookLevel` raw size")]
fn test_book_get_levels_for_price_panics_on_raw_size_overflow() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    let price = Price::from("1.001");
    let size = Quantity::from_raw(QUANTITY_RAW_MAX, FIXED_PRECISION);
    let ask1 = BookOrder::new(OrderSide::Sell, price, size, 1);
    let ask2 = BookOrder::new(OrderSide::Sell, price, size, 2);
    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());

    let _ = book.get_all_crossed_levels(OrderSide::Buy, price, FIXED_PRECISION);
}

#[rstest]
fn test_book_get_levels_for_price_checked_returns_error_on_aggregate_overflow() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
    let price = Price::from("1.001");
    let size = Quantity::from_raw(QUANTITY_RAW_MAX, FIXED_PRECISION);
    let ask1 = BookOrder::new(OrderSide::Sell, price, size, 1);
    let ask2 = BookOrder::new(OrderSide::Sell, price, size, 2);
    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());

    let error = book
        .get_all_crossed_levels_checked(OrderSide::Buy, price, FIXED_PRECISION)
        .unwrap_err();

    assert_eq!(book.best_ask_size(), None);

    #[cfg(not(feature = "high-precision"))]
    let message = "Overflow occurred when summing `BookLevel` raw size".to_string();
    #[cfg(feature = "high-precision")]
    let message = format!(
        "raw value {} exceeds QUANTITY_RAW_MAX={QUANTITY_RAW_MAX}",
        QUANTITY_RAW_MAX * 2
    );

    assert_eq!(error, CorrectnessError::PredicateViolation { message });
}

#[rstest]
fn test_book_get_levels_for_price_sell_crosses_two_levels() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let bid1 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.003"),
        Quantity::from("10.0"),
        0,
    );

    let bid2 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.002"),
        Quantity::from("20.0"),
        0,
    );

    let bid3 = BookOrder::new(
        OrderSide::Buy,
        Price::from("1.001"),
        Quantity::from("30.0"),
        0,
    );

    book.add(bid1, 0, 1, 1.into());
    book.add(bid2, 0, 2, 2.into());
    book.add(bid3, 0, 3, 3.into());

    let result = book.get_all_crossed_levels(OrderSide::Sell, Price::from("1.002"), 1);

    assert_eq!(
        result,
        vec![
            (Price::from("1.003"), Quantity::from("10.0")),
            (Price::from("1.002"), Quantity::from("20.0")),
        ]
    );
}

#[rstest]
fn test_book_get_levels_for_price_no_levels_crossed() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.001"),
        Quantity::from("10.0"),
        0,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.002"),
        Quantity::from("20.0"),
        0,
    );

    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());

    let result = book.get_all_crossed_levels(OrderSide::Buy, Price::from("0.999"), 1);

    assert!(result.is_empty());
}

#[rstest]
fn test_book_get_levels_for_price_all_levels_crossed() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let ask1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.001"),
        Quantity::from("10.0"),
        0,
    );

    let ask2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.002"),
        Quantity::from("20.0"),
        0,
    );

    let ask3 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1.003"),
        Quantity::from("30.0"),
        0,
    );

    book.add(ask1, 0, 1, 1.into());
    book.add(ask2, 0, 2, 2.into());
    book.add(ask3, 0, 3, 3.into());

    let result = book.get_all_crossed_levels(OrderSide::Buy, Price::from("2.000"), 1);

    assert_eq!(
        result,
        vec![
            (Price::from("1.001"), Quantity::from("10.0")),
            (Price::from("1.002"), Quantity::from("20.0")),
            (Price::from("1.003"), Quantity::from("30.0")),
        ]
    );
}

#[rstest]
fn test_book_get_levels_for_price_empty_book() {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let result = book.get_all_crossed_levels(OrderSide::Buy, Price::from("1.000"), 1);

    assert!(result.is_empty());
}

#[rstest]
fn test_book_integrity_locked_market_is_valid() {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let bid = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from(100),
        1,
    );

    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.00"),
        Quantity::from(100),
        2,
    );

    book.add(bid, 0, 1, 1.into());
    book.add(ask, 0, 2, 2.into());

    assert_eq!(book_check_integrity(&book), Ok(()));
}
