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

use std::ffi::c_char;

use ahash::AHashMap;
use databento::dbn;
use nautilus_model::{
    data::OrderBookDelta,
    enums::{BookAction, RecordFlag},
};

use super::primitives::decode_quantity;

#[derive(Debug)]
struct TrackedOrder {
    side: c_char,
    price: i64,
    size: u32,
}

#[derive(Debug, Default)]
struct InstrumentOrders {
    orders: AHashMap<u64, TrackedOrder>,
    fills: AHashMap<u64, u32>,
}

impl InstrumentOrders {
    fn add(&mut self, order_id: u64, order: TrackedOrder) {
        self.orders.insert(order_id, order);
    }

    fn cancel(&mut self, order_id: u64) {
        self.orders.remove(&order_id);
        self.fills.remove(&order_id);
    }

    fn fill(&mut self, order_id: u64, size: u32) {
        if self.orders.contains_key(&order_id) {
            let filled = self.fills.entry(order_id).or_insert(0);
            *filled = filled.saturating_add(size);
        }
    }

    /// Stores the modified order, returning its previous size if it lost its place in the queue.
    fn modify(&mut self, order_id: u64, mut new: TrackedOrder) -> Option<u32> {
        // A modify can arrive without a side, so keep the one we know
        if !matches!(new.side.to_ne_bytes()[0], b'B' | b'A')
            && let Some(old) = self.orders.get(&order_id)
        {
            new.side = old.side;
        }

        let loses = self.loses_place(order_id, &new);
        self.fills.remove(&order_id);
        let old = self.orders.insert(order_id, new)?;

        if loses { Some(old.size) } else { None }
    }

    /// Forgets the fills, as they only count within the event they arrived in.
    fn end_event(&mut self) {
        self.fills.clear();
    }

    fn clear(&mut self) {
        self.orders.clear();
        self.fills.clear();
    }

    /// Returns whether a modify at the same price sends the order to the back of the queue.
    ///
    /// On CME, an order loses its place when its new size is larger than what was left after the
    /// fills in the same event. This includes an iceberg refill, where nothing was left.
    ///
    /// A side or price change returns `false`, as the book already moves the order itself.
    fn loses_place(&self, order_id: u64, new: &TrackedOrder) -> bool {
        let Some(old) = self.orders.get(&order_id) else {
            return false;
        };

        if old.side != new.side || old.price != new.price {
            return false;
        }

        let filled = self.fills.get(&order_id).copied().unwrap_or(0);

        // An iceberg refill always loses its place: all it showed was filled, so nothing was left
        new.size > old.size.saturating_sub(filled)
    }
}

/// Tracks CME orders to find modifies that lose their place in the queue.
#[derive(Debug, Default)]
pub(crate) struct QueuePriorityTracker {
    instruments: AHashMap<u32, InstrumentOrders>,
}

impl QueuePriorityTracker {
    fn instrument(&mut self, instrument_id: u32) -> &mut InstrumentOrders {
        self.instruments.entry(instrument_id).or_default()
    }

    /// Records one MBO message, returning the order's previous size if it must be deleted and re-added.
    pub(crate) fn observe(&mut self, msg: &dbn::MboMsg) -> Option<u32> {
        if !is_glbx(msg) {
            return None;
        }
        let mut old_size = None;
        let orders = self.instrument(msg.hd.instrument_id);
        let order = TrackedOrder {
            side: msg.side,
            price: msg.price,
            size: msg.size,
        };

        match msg.action.to_ne_bytes()[0] {
            b'A' | b'M' if msg.size == 0 => orders.cancel(msg.order_id),
            b'A' if is_order(msg) => orders.add(msg.order_id, order),
            b'C' => orders.cancel(msg.order_id),
            b'F' => orders.fill(msg.order_id, msg.size),
            b'R' => orders.clear(),
            b'M' if is_order(msg) => {
                let lost = orders.modify(msg.order_id, order);
                if can_split(msg) {
                    old_size = lost;
                }
            }
            _ => {}
        }

        if msg.flags.is_last() {
            orders.end_event();
        }

        old_size
    }
}

fn is_glbx(msg: &dbn::MboMsg) -> bool {
    msg.hd
        .publisher()
        .is_ok_and(|p| p.dataset() == dbn::Dataset::GlbxMdp3)
}

fn is_order(msg: &dbn::MboMsg) -> bool {
    !msg.flags.is_tob() && !msg.flags.is_mbp() && msg.order_id != 0
}

/// Returns whether a modify may be sent to the book as a delete and an add.
fn can_split(msg: &dbn::MboMsg) -> bool {
    is_order(msg)
        && !msg.flags.is_snapshot()
        && msg.size != 0
        && matches!(msg.side.to_ne_bytes()[0], b'B' | b'A')
}

/// Splits a book update into a delete and an add, moving the order to the back of its level.
///
/// Only the add keeps `F_LAST`, so both belong to one event. They must be applied together, as the
/// order is missing from the book between the two.
pub(crate) fn split_update(
    update: OrderBookDelta,
    old_size: u32,
) -> (OrderBookDelta, OrderBookDelta) {
    let mut delete = update;
    delete.action = BookAction::Delete;
    delete.order.size = decode_quantity(old_size as u64);
    delete.flags &= !(RecordFlag::F_LAST as u8);

    let mut add = update;
    add.action = BookAction::Add;

    (delete, add)
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        enums::BookType, identifiers::InstrumentId, orderbook::OrderBook, types::Quantity,
    };
    use rstest::rstest;

    use super::*;
    use crate::decode::decode_mbo_msg;

    fn order(side: u8, price: i64, size: u32) -> TrackedOrder {
        TrackedOrder {
            side: side as c_char,
            price,
            size,
        }
    }

    fn mbo(publisher_id: u16, flags: u8, order_id: u64, size: u32, side: u8) -> dbn::MboMsg {
        dbn::MboMsg {
            hd: dbn::RecordHeader::new::<dbn::MboMsg>(dbn::rtype::MBO, publisher_id, 1, 0),
            action: b'M' as c_char,
            flags: dbn::FlagSet::new(flags),
            order_id,
            size,
            side: side as c_char,
            ..Default::default()
        }
    }

    fn record(instrument_id: u32, action: u8, flags: u8, size: u32) -> dbn::MboMsg {
        let mut msg = mbo(1, flags, 1, size, b'B');
        msg.hd.instrument_id = instrument_id;
        msg.action = action as c_char;
        msg
    }

    fn delta(action: u8, order_id: u64, size: u32) -> OrderBookDelta {
        let mut msg = record(1, action, dbn::flags::LAST, size);
        msg.order_id = order_id;
        msg.price = 100_000_000_000;
        let instrument_id = InstrumentId::from("ESZ6.GLBX");

        let (delta, _) = decode_mbo_msg(&msg, instrument_id, 2, None, false).unwrap();

        delta.unwrap()
    }

    #[rstest]
    fn test_fills_add_up() {
        let mut book = InstrumentOrders::default();

        book.add(1, order(b'B', 100, 5));
        book.fill(1, 2);
        book.fill(1, 3);

        assert_eq!(book.fills[&1], 5);
    }

    #[rstest]
    fn test_fill_total_saturates() {
        let mut book = InstrumentOrders::default();

        book.add(1, order(b'B', 100, 5));
        book.fill(1, u32::MAX);
        book.fill(1, 1);

        assert_eq!(book.fills[&1], u32::MAX);
    }

    #[rstest]
    #[case(0, b'B', 100, 10, true)] // got bigger
    #[case(0, b'B', 100, 3, false)] // got smaller
    #[case(0, b'B', 100, 5, false)] // same size, no fill
    #[case(2, b'B', 100, 3, false)] // partly filled, rest left
    #[case(5, b'B', 100, 5, true)] // refill, same size
    #[case(5, b'B', 100, 3, true)] // refill, smaller
    #[case(6, b'B', 100, 4, true)] // filled for more than showing
    #[case(0, b'B', 101, 10, false)] // price changed
    #[case(0, b'A', 100, 10, false)] // side changed
    #[case(4, b'B', 100, 5, true)] // grew from what was left
    fn test_loses_place(
        #[case] filled: u32,
        #[case] side: u8,
        #[case] price: i64,
        #[case] size: u32,
        #[case] expected: bool,
    ) {
        let mut book: InstrumentOrders = InstrumentOrders::default();
        let order1 = order(b'B', 100, 5);

        book.add(1, order1);

        if filled > 0 {
            book.fill(1, filled);
        }

        assert_eq!(book.loses_place(1, &order(side, price, size)), expected);
    }

    #[rstest]
    #[case(0, 3, None)] // smaller, keeps its place
    #[case(0, 10, Some(5))] // bigger, loses it
    #[case(5, 5, Some(5))] // refill, loses it
    fn test_modify(#[case] filled: u32, #[case] size: u32, #[case] expected: Option<u32>) {
        let mut book: InstrumentOrders = InstrumentOrders::default();
        let order1 = order(b'B', 100, 5);

        book.add(1, order1);

        if filled > 0 {
            book.fill(1, filled);
        }

        let result = book.modify(1, order(b'B', 100, size));

        assert_eq!(result, expected);
        assert_eq!(book.orders[&1].size, size);
        assert!(!book.fills.contains_key(&1));
    }

    #[rstest]
    #[case(1, true)] // CME Globex MDP 3.0
    #[case(2, false)] // Nasdaq TotalView-ITCH
    fn test_is_glbx(#[case] publisher_id: u16, #[case] expected: bool) {
        let record = mbo(publisher_id, 0, 1, 5, b'B');

        assert_eq!(is_glbx(&record), expected);
    }

    #[rstest]
    #[case(0, 1, 5, b'B', true)] // the good record
    #[case(0, 1, 5, b'A', true)] // the ask side works too
    #[case(dbn::flags::TOB, 1, 5, b'B', false)] // top-of-book record
    #[case(dbn::flags::MBP, 1, 5, b'B', false)] // price-level record
    #[case(dbn::flags::SNAPSHOT, 1, 5, b'B', false)] // snapshot
    #[case(0, 0, 5, b'B', false)] // no order ID
    #[case(0, 1, 0, b'B', false)] // size 0
    #[case(0, 1, 5, b'N', false)] // no side
    #[case(dbn::flags::LAST, 1, 5, b'B', true)] // last record of an event
    fn test_can_split(
        #[case] flags: u8,
        #[case] order_id: u64,
        #[case] size: u32,
        #[case] side: u8,
        #[case] expected: bool,
    ) {
        let record = mbo(1, flags, order_id, size, side);

        assert_eq!(can_split(&record), expected);
    }

    #[rstest]
    fn test_observe_refill_on_last_record() {
        let mut tracker = QueuePriorityTracker::default();

        assert_eq!(tracker.observe(&record(1, b'A', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'F', 0, 5)), None);
        // Iceberg refill: the shown size was filled, so the new part joins the back
        assert_eq!(
            tracker.observe(&record(1, b'M', dbn::flags::LAST, 5)),
            Some(5)
        );
    }

    #[rstest]
    fn test_observe_ignores_fill_from_earlier_event() {
        let mut tracker = QueuePriorityTracker::default();

        assert_eq!(tracker.observe(&record(1, b'A', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'F', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'M', dbn::flags::LAST, 5)), None);
    }

    #[rstest]
    fn test_observe_remembers_snapshot_modify() {
        let mut tracker = QueuePriorityTracker::default();

        assert_eq!(
            tracker.observe(&record(1, b'A', dbn::flags::SNAPSHOT, 5)),
            None
        );
        assert_eq!(
            tracker.observe(&record(1, b'M', dbn::flags::SNAPSHOT, 8)),
            None
        );
        assert_eq!(tracker.observe(&record(1, b'M', dbn::flags::LAST, 6)), None);
    }

    #[rstest]
    fn test_observe_keeps_side_when_modify_has_none() {
        let mut tracker = QueuePriorityTracker::default();

        let mut no_side = record(1, b'M', dbn::flags::LAST, 5);
        no_side.side = b'N' as c_char;

        assert_eq!(tracker.observe(&record(1, b'A', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&no_side), None);
        assert_eq!(
            tracker.observe(&record(1, b'M', dbn::flags::LAST, 8)),
            Some(5)
        );
    }

    #[rstest]
    fn test_observe_keeps_instruments_apart() {
        let mut tracker = QueuePriorityTracker::default();

        assert_eq!(tracker.observe(&record(1, b'A', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'F', 0, 5)), None);
        assert_eq!(tracker.observe(&record(2, b'R', dbn::flags::LAST, 0)), None);
        assert_eq!(
            tracker.observe(&record(1, b'M', dbn::flags::LAST, 5)),
            Some(5)
        );
    }

    #[rstest]
    fn test_observe_forgets_order_at_size_zero() {
        let mut tracker = QueuePriorityTracker::default();

        assert_eq!(tracker.observe(&record(1, b'A', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'M', dbn::flags::LAST, 0)), None);
        assert_eq!(tracker.observe(&record(1, b'M', dbn::flags::LAST, 5)), None);
    }

    #[rstest]
    fn test_observe_counts_fill_without_side() {
        let mut tracker = QueuePriorityTracker::default();

        // An opening auction fill has no side and a different price
        let mut fill = record(1, b'F', 0, 5);
        fill.side = b'N' as c_char;
        fill.price = 1;

        assert_eq!(tracker.observe(&record(1, b'A', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&fill), None);
        assert_eq!(
            tracker.observe(&record(1, b'M', dbn::flags::LAST, 5)),
            Some(5)
        );
    }

    #[rstest]
    fn test_observe_ignores_fill_of_unknown_order() {
        let mut tracker = QueuePriorityTracker::default();

        assert_eq!(tracker.observe(&record(1, b'F', 0, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'A', 0, 5)), None);
        // The fill came before the order was known, so it doesn't count
        assert_eq!(tracker.observe(&record(1, b'M', dbn::flags::LAST, 5)), None);
    }

    #[rstest]
    fn test_observe_clear_forgets_fills() {
        let mut tracker = QueuePriorityTracker::default();

        assert_eq!(tracker.observe(&record(1, b'A', dbn::flags::LAST, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'F', 0, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'R', 0, 5)), None);
        assert_eq!(tracker.observe(&record(1, b'A', 0, 5)), None);
        // The clear dropped the earlier fill
        assert_eq!(tracker.observe(&record(1, b'M', dbn::flags::LAST, 5)), None);
    }

    #[rstest]
    fn test_split_update() {
        let flags = dbn::flags::LAST | dbn::flags::BAD_TS_RECV;
        let msg = record(1, b'M', flags, 10);
        let instrument_id = InstrumentId::from("ESZ6.GLBX");
        let (delta, _) = decode_mbo_msg(&msg, instrument_id, 2, None, false).unwrap();
        let update = delta.unwrap();
        let (delete, add) = split_update(update, 5);

        assert_eq!(delete.action, BookAction::Delete);
        assert_eq!(delete.order.size, Quantity::from(5));
        assert_eq!(delete.order.order_id, 1);
        assert_eq!(delete.flags, dbn::flags::BAD_TS_RECV);

        assert_eq!(add.action, BookAction::Add);
        assert_eq!(add.order.size, Quantity::from(10));
        assert_eq!(add.order.order_id, 1);
        assert_eq!(add.flags, flags);
    }

    #[rstest]
    fn test_split_update_moves_order_to_back() {
        let mut book = OrderBook::new(InstrumentId::from("ESZ6.GLBX"), BookType::L3_MBO);
        book.apply_delta(&delta(b'A', 1, 5)).unwrap();
        book.apply_delta(&delta(b'A', 2, 5)).unwrap();

        let (delete, add) = split_update(delta(b'M', 1, 10), 5);

        book.apply_delta(&delete).unwrap();
        book.apply_delta(&add).unwrap();

        let level = book.bids(None).next().unwrap();
        let queue: Vec<u64> = level.iter().map(|order| order.order_id).collect();

        assert_eq!(queue, vec![2, 1]);
    }
}
