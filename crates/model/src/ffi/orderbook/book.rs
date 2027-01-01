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

use std::ffi::c_char;

use nautilus_core::ffi::{abort_on_panic, cvec::CVec, string::str_to_cstr};

use crate::{
    data::{OrderBookDeltas, QuoteTick, TradeTick},
    enums::{BookType, OrderSide},
    ffi::{
        data::{delta::OrderBookDeltaFfi, depth::OrderBookDepth10Ffi, order::BookOrderFfi},
        enums::OrderSideOptional,
        orderbook::level::level_clone,
    },
    identifiers::InstrumentId,
    orderbook::{BookLevel, OrderBook, analysis::book_check_integrity, ladder::BookPrice},
    types::{ERROR_PRICE, Price, QUANTITY_UNDEF, Quantity, price::PriceRaw},
};

/// Returns an owning pointer to the heap-allocated `OrderBook` which the caller must
/// eventually pass to [`orderbook_drop`].
#[unsafe(no_mangle)]
pub extern "C" fn orderbook_new(
    instrument_id: InstrumentId,
    book_type: BookType,
) -> *mut OrderBook {
    Box::into_raw(Box::new(OrderBook::new(instrument_id, book_type)))
}

/// # Panics
///
/// Panics if `book` is null.
///
/// # Safety
///
/// `book` must be a live owning pointer returned by [`orderbook_new`], and must not
/// be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orderbook_drop(book: *mut OrderBook) {
    abort_on_panic(|| {
        assert!(!book.is_null(), "`book` was NULL");
        // SAFETY: Caller guarantees `book` was allocated by `orderbook_new`
        drop(unsafe { Box::from_raw(book) }); // Memory freed here
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_reset(book: &mut OrderBook) {
    book.reset();
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_instrument_id(book: &OrderBook) -> InstrumentId {
    book.instrument_id
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_book_type(book: &OrderBook) -> BookType {
    book.book_type
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_sequence(book: &OrderBook) -> u64 {
    book.sequence
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_ts_last(book: &OrderBook) -> u64 {
    book.ts_last.into()
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_update_count(book: &OrderBook) -> u64 {
    book.update_count
}

#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_add(
    book: &mut OrderBook,
    order: BookOrderFfi,
    flags: u8,
    sequence: u64,
    ts_event: u64,
) {
    book.add(order.into(), flags, sequence, ts_event.into());
}

#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_update(
    book: &mut OrderBook,
    order: BookOrderFfi,
    flags: u8,
    sequence: u64,
    ts_event: u64,
) {
    book.update(order.into(), flags, sequence, ts_event.into());
}

#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_delete(
    book: &mut OrderBook,
    order: BookOrderFfi,
    flags: u8,
    sequence: u64,
    ts_event: u64,
) {
    book.delete(order.into(), flags, sequence, ts_event.into());
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_clear(book: &mut OrderBook, sequence: u64, ts_event: u64) {
    book.clear(sequence, ts_event.into());
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_clear_bids(book: &mut OrderBook, sequence: u64, ts_event: u64) {
    book.clear_bids(sequence, ts_event.into());
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_clear_asks(book: &mut OrderBook, sequence: u64, ts_event: u64) {
    book.clear_asks(sequence, ts_event.into());
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_apply_delta(book: &mut OrderBook, delta: &OrderBookDeltaFfi) {
    if let Err(e) = book.apply_delta_unchecked(&(*delta).into()) {
        log::error!("Failed to apply order book delta: {e}");
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_apply_deltas(book: &mut OrderBook, deltas: &OrderBookDeltas) {
    // Clone will actually copy the contents of the `deltas` vec
    if let Err(e) = book.apply_deltas_unchecked(deltas) {
        log::error!("Failed to apply order book deltas: {e}");
    }
}

/// Creates an `OrderBookDeltas` snapshot from the current order book state.
///
/// This is the reverse operation of `orderbook_apply_deltas`: it converts the current book state
/// back into a snapshot format with a `Clear` delta followed by `Add` deltas for all orders.
///
/// # Parameters
///
/// - `book` - The order book to convert.
/// - `ts_event` - UNIX timestamp (nanoseconds) when the book event occurred.
/// - `ts_init` - UNIX timestamp (nanoseconds) when the instance was created.
///
/// # Returns
///
/// An owning pointer to an `OrderBookDeltas` containing a snapshot of the current order book
/// state, which the caller must eventually pass to [`crate::ffi::data::deltas::orderbook_deltas_drop`].
#[unsafe(no_mangle)]
pub extern "C" fn orderbook_to_snapshot_deltas(
    book: &OrderBook,
    ts_event: u64,
    ts_init: u64,
) -> *mut OrderBookDeltas {
    use nautilus_core::UnixNanos;
    Box::into_raw(Box::new(
        book.to_deltas(UnixNanos::from(ts_event), UnixNanos::from(ts_init)),
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_apply_depth(book: &mut OrderBook, depth: &OrderBookDepth10Ffi) {
    if let Err(e) = book.apply_depth_unchecked(&(*depth).into()) {
        log::error!("Failed to apply order book depth: {e}");
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_bids(book: &mut OrderBook) -> CVec {
    book.bids
        .levels
        .values()
        .map(level_clone)
        .collect::<Vec<*mut BookLevel>>()
        .into()
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_asks(book: &mut OrderBook) -> CVec {
    book.asks
        .levels
        .values()
        .map(level_clone)
        .collect::<Vec<*mut BookLevel>>()
        .into()
}

#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_bids_down_to(
    book: &mut OrderBook,
    price_raw: PriceRaw,
    price_prec: u8,
) -> CVec {
    let price = Price::from_raw(price_raw, price_prec);
    let bound = BookPrice::new(price, OrderSide::Buy);
    book.bids
        .levels
        .range(..=bound)
        .map(|(_, level)| level_clone(level))
        .collect::<Vec<*mut BookLevel>>()
        .into()
}

#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_asks_up_to(
    book: &mut OrderBook,
    price_raw: PriceRaw,
    price_prec: u8,
) -> CVec {
    let price = Price::from_raw(price_raw, price_prec);
    let bound = BookPrice::new(price, OrderSide::Sell);
    book.asks
        .levels
        .range(..=bound)
        .map(|(_, level)| level_clone(level))
        .collect::<Vec<*mut BookLevel>>()
        .into()
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_has_bid(book: &mut OrderBook) -> u8 {
    u8::from(book.has_bid())
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_has_ask(book: &mut OrderBook) -> u8 {
    u8::from(book.has_ask())
}

/// # Panics
///
/// Panics if there are no bid orders for best bid price.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_best_bid_price(book: &mut OrderBook) -> Price {
    abort_on_panic(|| {
        book.best_bid_price()
            .expect("Error: No bid orders for best bid price")
    })
}

/// # Panics
///
/// Panics if there are no ask orders for best ask price.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_best_ask_price(book: &mut OrderBook) -> Price {
    abort_on_panic(|| {
        book.best_ask_price()
            .expect("Error: No ask orders for best ask price")
    })
}

/// Returns the size of the first order at the best bid price.
///
/// # Panics
///
/// Panics if there are no bid orders for best bid size.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_best_bid_size(book: &mut OrderBook) -> Quantity {
    abort_on_panic(|| {
        book.bids(Some(1))
            .next()
            .and_then(BookLevel::first)
            .expect("Error: No bid orders for best bid size")
            .size
    })
}

/// Returns the size of the first order at the best ask price.
///
/// # Panics
///
/// Panics if there are no ask orders for best ask size.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_best_ask_size(book: &mut OrderBook) -> Quantity {
    abort_on_panic(|| {
        book.asks(Some(1))
            .next()
            .and_then(BookLevel::first)
            .expect("Error: No ask orders for best ask size")
            .size
    })
}

/// # Panics
///
/// Panics if unable to calculate spread (requires at least one bid and one ask).
#[unsafe(no_mangle)]
pub extern "C" fn orderbook_spread(book: &mut OrderBook) -> f64 {
    abort_on_panic(|| {
        book.spread()
            .expect("Error: Unable to calculate `spread` (no bid or ask)")
    })
}

/// # Panics
///
/// Panics if unable to calculate midpoint (requires at least one bid and one ask).
#[unsafe(no_mangle)]
pub extern "C" fn orderbook_midpoint(book: &mut OrderBook) -> f64 {
    abort_on_panic(|| {
        book.midpoint()
            .expect("Error: Unable to calculate `midpoint` (no bid or ask)")
    })
}

/// # Panics
///
/// Panics if `order_side` is `NoOrderSide`.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_get_avg_px_for_quantity(
    book: &mut OrderBook,
    qty: Quantity,
    order_side: OrderSideOptional,
) -> f64 {
    book.get_avg_px_for_quantity(
        qty,
        order_side
            .as_option()
            .expect("Order side must be Buy or Sell"),
    )
}

/// # Panics
///
/// Panics if `order_side` is `NoOrderSide`.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_get_worst_px_for_quantity(
    book: &mut OrderBook,
    qty: Quantity,
    order_side: OrderSideOptional,
) -> Price {
    book.get_worst_px_for_quantity(
        qty,
        order_side
            .as_option()
            .expect("Order side must be Buy or Sell"),
    )
    .unwrap_or(ERROR_PRICE)
}

/// # Panics
///
/// Panics if `order_side` is `NoOrderSide`.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_get_quantity_for_price(
    book: &mut OrderBook,
    price: Price,
    order_side: OrderSideOptional,
) -> f64 {
    book.get_quantity_for_price(
        price,
        order_side
            .as_option()
            .expect("Order side must be Buy or Sell"),
    )
}

/// Returns zero for an absent level and [`QUANTITY_UNDEF`] at precision zero for an
/// invalid side, unsupported precision, or a total that cannot be represented exactly.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_get_quantity_at_level(
    book: &OrderBook,
    price: Price,
    order_side: OrderSideOptional,
    size_precision: u8,
) -> Quantity {
    order_side
        .as_option()
        .and_then(|side| {
            book.get_quantity_at_level_checked(price, side, size_precision)
                .ok()
        })
        .unwrap_or_else(|| Quantity::from_raw(QUANTITY_UNDEF, 0))
}

/// Updates the order book with a quote tick.
///
/// # Panics
///
/// Panics if book type is not `L1_MBP`.
#[unsafe(no_mangle)]
pub extern "C" fn orderbook_update_quote_tick(book: &mut OrderBook, quote: &QuoteTick) {
    book.update_quote_tick(quote).unwrap();
}

/// Updates the order book with a trade tick.
///
/// # Panics
///
/// Panics if book type is not `L1_MBP`.
#[unsafe(no_mangle)]
pub extern "C" fn orderbook_update_trade_tick(book: &mut OrderBook, trade: &TradeTick) {
    book.update_trade_tick(trade).unwrap();
}

/// # Panics
///
/// Panics if `order.side` is `NoOrderSide`.
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_simulate_fills(book: &OrderBook, order: BookOrderFfi) -> CVec {
    book.simulate_fills(&order.into()).into()
}

/// Returns crossed levels with a non-null pointer, even when no levels cross.
///
/// An invalid side, unsupported precision, or inexact total returns a null pointer
/// with zero length and capacity. Both results can be passed to [`vec_drop_fills`].
#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn orderbook_get_all_crossed_levels(
    book: &OrderBook,
    order_side: OrderSideOptional,
    price: Price,
    size_precision: u8,
) -> CVec {
    order_side
        .as_option()
        .and_then(|side| {
            book.get_all_crossed_levels_checked(side, price, size_precision)
                .ok()
        })
        .map_or(
            CVec {
                ptr: std::ptr::null_mut(),
                len: 0,
                cap: 0,
            },
            CVec::from,
        )
}

#[unsafe(no_mangle)]
pub extern "C" fn orderbook_check_integrity(book: &OrderBook) -> u8 {
    u8::from(book_check_integrity(book).is_ok())
}

/// # Safety
///
/// `v` must uniquely own a valid `Vec<(Price, Quantity)>` allocation transferred from Rust.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vec_drop_fills(v: CVec) {
    let data = unsafe { v.into_vec::<(Price, Quantity)>() };
    drop(data); // Memory freed here
}

/// Returns a pretty printed `OrderBook` number of levels per side, as a C string pointer.
#[unsafe(no_mangle)]
pub extern "C" fn orderbook_pprint_to_cstr(book: &OrderBook, num_levels: usize) -> *const c_char {
    str_to_cstr(&book.pprint(num_levels, None))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::{data::BookOrder, types::quantity::QUANTITY_RAW_MAX};

    #[rstest]
    #[case(Quantity::from("3"))]
    #[case(Quantity::from_raw(QUANTITY_RAW_MAX, 0))]
    fn test_best_sizes_return_first_order(#[case] second: Quantity) {
        let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L3_MBO);
        let first = Quantity::from("2.50");

        for (id, side, price, size) in [
            (1, OrderSide::Buy, "100", first),
            (2, OrderSide::Buy, "100", second),
            (3, OrderSide::Sell, "101", second),
            (4, OrderSide::Sell, "101", first),
        ] {
            book.add(
                BookOrder::new(side, Price::from(price), size, id),
                0,
                id,
                id.into(),
            );
        }

        let bid = orderbook_best_bid_size(&mut book);
        let ask = orderbook_best_ask_size(&mut book);
        assert_eq!((bid, bid.precision), (first, first.precision));
        assert_eq!((ask, ask.precision), (second, second.precision));
    }

    #[rstest]
    #[case(OrderSideOptional::NoOrderSide, "1", 0)]
    #[case(OrderSideOptional::Buy, "1", u8::MAX)]
    #[case(OrderSideOptional::Buy, "1.5", 0)]
    #[cfg_attr(
        feature = "defi",
        case(OrderSideOptional::Buy, "0.000000000000000001", 17)
    )]
    fn test_level_queries_signal_errors(
        #[case] side: OrderSideOptional,
        #[case] size: &str,
        #[case] precision: u8,
    ) {
        let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L3_MBO);
        let price = Price::from("101");
        book.add(
            BookOrder::new(OrderSide::Sell, price, Quantity::from(size), 1),
            0,
            1,
            1.into(),
        );

        let qty = orderbook_get_quantity_at_level(&book, price, side, precision);
        let levels = orderbook_get_all_crossed_levels(&book, side, price, precision);
        assert_eq!((qty.raw(), qty.precision), (QUANTITY_UNDEF, 0));
        assert!(levels.ptr.is_null());
        assert_eq!((levels.len, levels.cap), (0, 0));
        unsafe { vec_drop_fills(levels) };
    }

    #[rstest]
    fn test_level_queries_distinguish_empty_and_exact_results() {
        let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L3_MBO);
        let side = OrderSideOptional::Buy;
        let price = Price::from("101");
        let missing = orderbook_get_quantity_at_level(&book, price, side, 2);
        let empty = orderbook_get_all_crossed_levels(&book, side, price, 2);
        assert_eq!((missing.raw(), missing.precision), (0, 2));
        assert!(!empty.ptr.is_null());
        assert_eq!((empty.len, empty.cap), (0, 0));
        unsafe { vec_drop_fills(empty) };

        let size = Quantity::from("1.25");
        book.add(
            BookOrder::new(OrderSide::Sell, price, size, 1),
            0,
            1,
            1.into(),
        );
        let qty = orderbook_get_quantity_at_level(&book, price, side, 2);
        let levels = orderbook_get_all_crossed_levels(&book, side, price, 2);
        let levels = unsafe { levels.into_vec::<(Price, Quantity)>() };
        assert_eq!((qty.raw(), qty.precision), (size.raw(), 2));
        assert_eq!(levels, vec![(price, size)]);
        assert_eq!(levels[0].1.precision, 2);
    }

    #[rstest]
    fn test_empty_fills_drop_returns_without_panic() {
        unsafe { vec_drop_fills(CVec::empty()) };
    }

    #[rstest]
    fn test_level_exports_return_owned_levels_in_book_order() {
        let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L3_MBO);
        for (id, side, price) in [
            (1, OrderSide::Buy, "98"),
            (2, OrderSide::Buy, "100"),
            (3, OrderSide::Buy, "99"),
            (4, OrderSide::Sell, "103"),
            (5, OrderSide::Sell, "101"),
            (6, OrderSide::Sell, "102"),
        ] {
            book.add(
                BookOrder::new(side, Price::from(price), Quantity::from(id), id),
                0,
                id,
                id.into(),
            );
        }

        let bid_bound = Price::from("99");
        let ask_bound = Price::from("102");

        let exports = [
            orderbook_bids(&mut book),
            orderbook_asks(&mut book),
            orderbook_bids_down_to(&mut book, bid_bound.raw(), bid_bound.precision),
            orderbook_asks_up_to(&mut book, ask_bound.raw(), ask_bound.precision),
        ];

        book.reset();

        let order_ids = exports.map(|levels| {
            // SAFETY: Each export transfers a vector of uniquely owned level pointers
            unsafe { levels.into_vec::<*mut BookLevel>() }
                .into_iter()
                .map(|level| {
                    // SAFETY: `level_clone` allocated the pointer and nothing else holds it
                    let level = unsafe { Box::from_raw(level) };
                    level.first().unwrap().order_id
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(
            order_ids,
            [vec![2, 3, 1], vec![5, 6, 4], vec![2, 3], vec![5, 6]]
        );
    }
}
