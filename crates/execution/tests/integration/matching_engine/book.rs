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

use nautilus_model::orderbook::BookIntegrityError;

use super::*;

#[rstest]
#[case::late_seller(OrderSide::Sell, "1499.00", OrderSide::Buy, "1498.00", "7.000")]
#[case::late_buyer(OrderSide::Buy, "1501.00", OrderSide::Buy, "1499.00", "7.000")]
#[case::bid_restatement(OrderSide::Sell, "1499.00", OrderSide::Buy, "1499.00", "10.000")]
#[case::ask_restatement(OrderSide::Buy, "1501.00", OrderSide::Sell, "1501.00", "10.000")]
#[case::deeper_print(OrderSide::Sell, "1498.00", OrderSide::Buy, "1498.00", "10.000")]
fn test_late_print_consumption_at_touch(
    #[case] side: OrderSide,
    #[case] price: &str,
    #[case] update_side: OrderSide,
    #[case] update_price: &str,
    #[case] expected_filled: &str,
) {
    // The book is bid 1499.00 x 10 and ask 1501.00 x 10 from ts 1, a level update at
    // ts 4 arrives before a 3.000 print with ts_event 3 that is received at ts 5
    let (mut engine, _) = custom_book_engine(BookType::L2_MBP, true, false);
    let id = engine.instrument.id();

    let (aggressor_side, touch) = match side {
        OrderSide::Buy => (AggressorSide::Buy, dec!(1501)),
        OrderSide::Sell => (AggressorSide::Sell, dec!(1499)),
    };

    let update = OrderBookDelta::new(
        id,
        BookAction::Update,
        BookOrder::new(
            update_side,
            Price::from(update_price),
            Quantity::from("10.000"),
            0,
        ),
        RecordFlag::F_LAST as u8,
        2,
        4.into(),
        4.into(),
    );

    engine
        .process_order_book_deltas(&OrderBookDeltas::new(id, vec![update]))
        .unwrap();

    engine.process_trade_tick(&TradeTick::new(
        id,
        Price::from(price),
        Quantity::from("3.000"),
        aggressor_side,
        TradeId::from("LATE-PRINT"),
        3.into(),
        5.into(),
    ));

    let mut ioc = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(id)
        .side(side)
        .price(Price::from(price))
        .quantity(Quantity::from("10.000"))
        .time_in_force(TimeInForce::Ioc)
        .submit(true)
        .build();
    engine.process_order(&mut ioc, AccountId::from("SIM-001"));

    let cache = engine.cache.borrow();
    let order = cache.order(&ioc.client_order_id()).unwrap();
    assert_eq!(order.filled_qty(), Quantity::from(expected_filled));
    assert_eq!(order.avg_px(), Some(touch));
}

#[rstest]
#[case::partially_applied(true, "7.000")]
#[case::no_mutation(false, "10.000")]
fn test_late_print_consumption_after_book_delta_error(
    #[case] restates_touch: bool,
    #[case] expected_book_size: &str,
) {
    let (mut engine, _) = custom_book_engine(BookType::L2_MBP, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1499.00");
    let deeper_price = Price::from("1498.00");

    // Advance the book timestamp without restating the best bid
    engine
        .process_order_book_delta(&OrderBookDelta::new(
            id,
            BookAction::Update,
            BookOrder::new(OrderSide::Buy, deeper_price, Quantity::from("5.000"), 0),
            RecordFlag::F_LAST as u8,
            2,
            4.into(),
            4.into(),
        ))
        .unwrap();

    let mut deltas = vec![
        OrderBookDelta::new(
            id,
            BookAction::Update,
            BookOrder::new(OrderSide::Buy, price, Quantity::from("7.000"), 0),
            0,
            3,
            4.into(),
            4.into(),
        ),
        OrderBookDelta::new(
            id,
            BookAction::Delete,
            BookOrder::new(None, deeper_price, Quantity::from("0.000"), 0),
            0,
            3,
            4.into(),
            4.into(),
        ),
    ];

    if !restates_touch {
        deltas.swap(0, 1);
    }

    deltas[1].flags = RecordFlag::F_LAST as u8;
    let error = engine
        .process_order_book_deltas(&OrderBookDeltas::new(id, deltas))
        .unwrap_err();

    engine.process_trade_tick(&TradeTick::new(
        id,
        price,
        Quantity::from("3.000"),
        AggressorSide::Sell,
        TradeId::from("LATE-PRINT"),
        3.into(),
        5.into(),
    ));

    let mut ioc = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(id)
        .side(OrderSide::Sell)
        .price(price)
        .quantity(Quantity::from("10.000"))
        .time_in_force(TimeInForce::Ioc)
        .submit(true)
        .build();
    engine.process_order(&mut ioc, AccountId::from("SIM-001"));

    assert_eq!(
        error.downcast_ref::<BookIntegrityError>(),
        Some(&BookIntegrityError::NoOrderSide)
    );
    assert_eq!(
        engine.get_book().best_bid_size(),
        Some(Quantity::from(expected_book_size))
    );
    let cache = engine.cache.borrow();
    let order = cache.order(&ioc.client_order_id()).unwrap();
    assert_eq!(order.filled_qty(), Quantity::from("7.000"));
    assert_eq!(order.avg_px(), Some(dec!(1499)));
}

#[rstest]
fn test_readded_l2_level_has_fresh_liquidity(#[values(false, true)] batched: bool) {
    let (mut engine, _) = custom_book_engine(BookType::L2_MBP, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1499.00");

    // The print takes the whole bid, which is then deleted and re-added at the same size
    engine.process_trade_tick(&TradeTick::new(
        id,
        price,
        Quantity::from("10.000"),
        AggressorSide::Sell,
        TradeId::from("PRIOR-LEVEL"),
        2.into(),
        2.into(),
    ));

    let deltas = [
        (3_u64, BookAction::Delete, "0.000"),
        (4, BookAction::Add, "10.000"),
    ]
    .map(|(ts, action, size)| {
        OrderBookDelta::new(
            id,
            action,
            BookOrder::new(OrderSide::Buy, price, Quantity::from(size), 0),
            RecordFlag::F_LAST as u8,
            ts,
            ts.into(),
            ts.into(),
        )
    });

    if batched {
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, deltas.to_vec()))
            .unwrap();
    } else {
        for delta in deltas {
            engine.process_order_book_delta(&delta).unwrap();
        }
    }

    let mut ioc = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(id)
        .side(OrderSide::Sell)
        .price(price)
        .quantity(Quantity::from("10.000"))
        .time_in_force(TimeInForce::Ioc)
        .submit(true)
        .build();
    engine.process_order(&mut ioc, AccountId::from("SIM-001"));

    let cache = engine.cache.borrow();
    assert_eq!(
        cache.order(&ioc.client_order_id()).unwrap().filled_qty(),
        Quantity::from("10.000")
    );
}

#[rstest]
#[case::add(L3BookChange::Add, "2.000", "52.000")]
#[case::replace(L3BookChange::Replace, "46.000", "8.000")]
#[case::replace_batched(L3BookChange::ReplaceBatched, "46.000", "8.000")]
#[case::reuse_id(L3BookChange::ReuseId, "46.000", "8.000")]
#[case::replace_resized(L3BookChange::ReplaceResized, "45.000", "9.000")]
#[case::failed_batch(L3BookChange::FailedBatch, "46.000", "8.000")]
#[case::snapshot(L3BookChange::Snapshot, "2.000", "52.000")]
#[case::snapshot_batched(L3BookChange::SnapshotBatched, "2.000", "52.000")]
#[case::snapshot_then_reuse_id(L3BookChange::SnapshotThenReuseId { last: true }, "46.000", "8.000")]
#[case::snapshot_then_live_event(L3BookChange::SnapshotThenReuseId { last: false }, "46.000", "8.000")]
#[case::snapshot_then_live_batch(L3BookChange::SnapshotThenLiveBatch, "46.000", "8.000")]
#[case::depth_reset(L3BookChange::DepthReset, "46.000", "8.000")]
#[case::aggregate_resize(L3BookChange::AggregateResize, "48.000", "6.000")]
fn test_l3_consumption_follows_order_identity(
    #[case] change: L3BookChange,
    #[case] new_size: &str,
    #[case] leaves: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let initial_size = Quantity::from("46.000");
    let new_size = Quantity::from(new_size);

    let delta = |ts: u64, action, order, flags| {
        OrderBookDelta::new(id, action, order, flags, ts, ts.into(), ts.into())
    };

    let ask = |order_id, size| BookOrder::new(OrderSide::Sell, price, size, order_id);
    let last = RecordFlag::F_LAST as u8;
    engine
        .process_order_book_delta(&delta(2, BookAction::Clear, BookOrder::default(), last))
        .unwrap();

    let initial_id = if change == L3BookChange::AggregateResize {
        0
    } else {
        11
    };

    let first_ask = ask(initial_id, initial_size);
    engine
        .process_order_book_delta(&delta(3, BookAction::Add, first_ask, last))
        .unwrap();
    let displayed_id = engine
        .get_book()
        .asks(None)
        .next()
        .unwrap()
        .first()
        .unwrap()
        .order_id;

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(id)
        .side(OrderSide::Buy)
        .price(price)
        .quantity(Quantity::from("100.000"))
        .time_in_force(TimeInForce::Gtc)
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));

    let next_id = match change {
        L3BookChange::AggregateResize => 0,
        L3BookChange::ReuseId
        | L3BookChange::ReplaceResized
        | L3BookChange::FailedBatch
        | L3BookChange::DepthReset
        | L3BookChange::SnapshotThenReuseId { .. }
        | L3BookChange::SnapshotThenLiveBatch => 11,
        _ => 13,
    };

    let second_ask = ask(next_id, new_size);
    let add = delta(5, BookAction::Add, second_ask, last);

    match change {
        L3BookChange::Replace => {
            let delete = delta(4, BookAction::Delete, first_ask, last);
            engine.process_order_book_delta(&delete).unwrap();
            engine.process_order_book_delta(&add).unwrap();
        }
        L3BookChange::ReplaceBatched | L3BookChange::ReplaceResized => {
            let delete = delta(5, BookAction::Delete, first_ask, 0);
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![delete, add]))
                .unwrap();
        }
        L3BookChange::ReuseId => {
            let delete = delta(4, BookAction::Delete, first_ask, last);
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![delete, add]))
                .unwrap();
        }
        L3BookChange::FailedBatch => {
            let mut order_without_side = first_ask;
            order_without_side.side = None;
            let delete = delta(4, BookAction::Delete, order_without_side, 0);
            order_without_side.order_id = 777;
            let invalid = delta(4, BookAction::Add, order_without_side, last);
            let error = engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![delete, invalid]))
                .unwrap_err();
            assert!(matches!(
                error.downcast_ref::<BookIntegrityError>(),
                Some(BookIntegrityError::NoOrderSide)
            ));
            engine.process_order_book_delta(&add).unwrap();
        }
        L3BookChange::Snapshot | L3BookChange::SnapshotBatched => {
            let clear = OrderBookDelta::clear(id, 5, 5.into(), 5.into());
            let snapshot = RecordFlag::F_SNAPSHOT as u8;
            let restate = delta(5, BookAction::Add, first_ask, snapshot);
            let add = delta(5, BookAction::Add, second_ask, snapshot | last);

            if change == L3BookChange::SnapshotBatched {
                engine
                    .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, restate, add]))
                    .unwrap();
            } else {
                for delta in [clear, restate, add] {
                    engine.process_order_book_delta(&delta).unwrap();
                }
            }
        }
        L3BookChange::SnapshotThenReuseId { last: is_last } => {
            let mut clear = OrderBookDelta::clear(id, 4, 4.into(), 4.into());
            if is_last {
                clear.flags |= last;
            }

            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
                .unwrap();
        }
        L3BookChange::SnapshotThenLiveBatch => {
            let clear = OrderBookDelta::clear(id, 4, 4.into(), 4.into());
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear]))
                .unwrap();
            engine
                .process_order_book_deltas(&OrderBookDeltas::new(id, vec![add]))
                .unwrap();
        }
        L3BookChange::DepthReset => {
            engine
                .process_order_book_depth(&OrderBookDepth::new(
                    id,
                    [BookOrder::default(); DEPTH10_LEN],
                    [BookOrder::default(); DEPTH10_LEN],
                    [0; DEPTH10_LEN],
                    [0; DEPTH10_LEN],
                    0,
                    4,
                    4.into(),
                    4.into(),
                ))
                .unwrap();
            engine.process_order_book_delta(&add).unwrap();
        }
        L3BookChange::Add | L3BookChange::AggregateResize => {
            engine.process_order_book_delta(&add).unwrap();
        }
    }

    let fills = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.last_px, fill.last_qty, fill.liquidity_side)),
            _ => None,
        })
        .collect::<Vec<_>>();

    let cache = engine.cache.borrow();
    let actual = cache.order(&order.client_order_id()).unwrap();

    let expected_book = match change {
        L3BookChange::Add | L3BookChange::Snapshot | L3BookChange::SnapshotBatched => {
            vec![(11, initial_size), (13, new_size)]
        }
        L3BookChange::AggregateResize => {
            vec![(displayed_id, new_size)]
        }
        _ => vec![(next_id, new_size)],
    };

    let displayed = engine
        .get_book()
        .get_orders_at_level(price, OrderSide::Buy)
        .into_iter()
        .map(|order| (order.order_id, order.size))
        .collect::<Vec<_>>();

    assert_eq!(
        fills,
        [
            (price, initial_size, LiquiditySide::Taker),
            (price, new_size, LiquiditySide::Maker),
        ],
    );
    assert_eq!(actual.leaves_qty(), Quantity::from(leaves));
    assert_eq!(displayed, expected_book);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum L3BookChange {
    Add,
    Replace,
    ReplaceBatched,
    ReuseId,
    ReplaceResized,
    FailedBatch,
    Snapshot,
    SnapshotBatched,
    SnapshotThenReuseId { last: bool },
    SnapshotThenLiveBatch,
    DepthReset,
    AggregateResize,
}

#[rstest]
#[case::live(false, false, "2.000", OrderStatus::Canceled)]
#[case::snapshot(true, false, "2.000", OrderStatus::Canceled)]
#[case::after_snapshot(true, true, "10.000", OrderStatus::Filled)]
fn test_l3_requeue_preserves_consumption(
    #[case] snapshot: bool,
    #[case] closes_snapshot: bool,
    #[case] expected_size: &str,
    #[case] expected_status: OrderStatus,
) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let consumed = Quantity::from("10.000");
    let fresh_size = Quantity::from("2.000");
    let original = BookOrder::new(OrderSide::Sell, price, consumed, 11);
    let fresh = BookOrder::new(OrderSide::Sell, price, fresh_size, 13);
    let last = RecordFlag::F_LAST as u8;

    let flags = if snapshot {
        RecordFlag::F_SNAPSHOT as u8
    } else {
        0
    };

    let delta = |action, order, flags, seq: u64| {
        OrderBookDelta::new(id, action, order, flags, seq, seq.into(), seq.into())
    };

    engine
        .process_order_book_depth(&l3_ask_depth(id, original, 2))
        .unwrap();
    let first = submit_l3_ioc(&mut engine, "L3-REQUEUE-FIRST", price, consumed);

    if snapshot {
        engine
            .process_order_book_delta(&OrderBookDelta::clear(id, 3, 3.into(), 3.into()))
            .unwrap();
        engine
            .process_order_book_delta(&delta(BookAction::Add, original, flags, 3))
            .unwrap();
    }

    let (seq, final_flags) = if closes_snapshot {
        (4, last)
    } else {
        (3, flags | last)
    };

    let updates = vec![
        delta(
            BookAction::Delete,
            BookOrder {
                size: Quantity::zero(3),
                ..original
            },
            flags,
            3,
        ),
        delta(BookAction::Add, fresh, flags, 3),
        delta(BookAction::Add, original, final_flags, seq),
    ];
    engine
        .process_order_book_deltas(&OrderBookDeltas::new(id, updates))
        .unwrap();
    let after = submit_l3_ioc(&mut engine, "L3-REQUEUE-AFTER", price, consumed);

    assert_eq!(first, (consumed, OrderStatus::Filled));
    assert_eq!(after, (Quantity::from(expected_size), expected_status));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [fresh, original]
    );
}

#[rstest]
fn test_l3_snapshot_requeue_preserves_debit_at_prior_price(#[values(false, true)] requeue: bool) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let deeper = Price::from("1502.00");
    let size = Quantity::from("10.000");
    let original = BookOrder::new(OrderSide::Sell, price, size, 11);
    let replacement = BookOrder::new(OrderSide::Sell, price, size, 13);

    let reused = BookOrder {
        price: deeper,
        ..original
    };

    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;

    let delta =
        |action, order, flags| OrderBookDelta::new(id, action, order, flags, 3, 3.into(), 3.into());

    engine
        .process_order_book_depth(&l3_ask_depth(id, original, 2))
        .unwrap();
    let first = submit_l3_ioc(&mut engine, "L3-REUSED-ID-BEFORE", price, size);

    let mut updates = vec![
        OrderBookDelta::clear(id, 3, 3.into(), 3.into()),
        delta(BookAction::Add, replacement, snapshot),
    ];

    if requeue {
        updates.push(delta(BookAction::Add, reused, snapshot));
        updates.push(delta(
            BookAction::Delete,
            BookOrder {
                size: Quantity::zero(3),
                ..reused
            },
            snapshot,
        ));
    }

    updates.push(delta(BookAction::Add, reused, snapshot | last));
    engine
        .process_order_book_deltas(&OrderBookDeltas::new(id, updates))
        .unwrap();

    let after = submit_l3_ioc(&mut engine, "L3-REUSED-ID-AFTER", price, size);
    let deeper_fill = submit_l3_ioc(&mut engine, "L3-REUSED-ID-DEEPER", deeper, size);
    assert_eq!(first, (size, OrderStatus::Filled));
    assert_eq!(after, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(deeper_fill, (size, OrderStatus::Filled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [replacement]
    );
    assert_eq!(
        engine
            .get_book()
            .get_orders_at_level(deeper, OrderSide::Buy),
        [reused]
    );
}

#[rstest]
#[case::inferred_side(None, 0)]
#[case::publisher_metadata(Some(OrderSide::Sell), 1 << 1)]
fn test_l3_price_update_releases_order_consumption(
    #[case] side: Option<OrderSide>,
    #[case] flags: u8,
    #[values(false, true)] batched: bool,
) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");
    let order = BookOrder::new(OrderSide::Sell, price, size, 11);
    let flags = flags | RecordFlag::F_LAST as u8;

    let update = |order, seq: u64| {
        OrderBookDelta::new(
            id,
            BookAction::Update,
            order,
            flags,
            seq,
            seq.into(),
            seq.into(),
        )
    };

    engine
        .process_order_book_depth(&l3_ask_depth(id, order, 2))
        .unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-PRICE-BEFORE", price, size);

    let moved = BookOrder {
        side,
        price: Price::from("1502.00"),
        ..order
    };

    let updates = [update(moved, 3), update(order, 4)];

    if batched {
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, updates.to_vec()))
            .unwrap();
    } else {
        for update in &updates {
            engine.process_order_book_delta(update).unwrap();
        }
    }

    let returned = submit_l3_ioc(&mut engine, "L3-PRICE-AFTER", price, size);

    assert_eq!(initial, (size, OrderStatus::Filled));
    assert_eq!(returned, (size, OrderStatus::Filled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [order]
    );
}

#[rstest]
#[case::mbp(RecordFlag::F_MBP)]
#[case::tob(RecordFlag::F_TOB)]
fn test_l3_normalized_size_update_releases_order_consumption(#[case] flag: RecordFlag) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");
    let original = BookOrder::new(OrderSide::Sell, price, size, 11);
    let mut depth = l3_ask_depth(id, original, 2);
    depth.flags |= flag as u8;
    engine.process_order_book_depth(&depth).unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-NORMALIZED-BEFORE", price, size);

    let update = |size, sequence: u64| {
        OrderBookDelta::new(
            id,
            BookAction::Update,
            BookOrder { size, ..original },
            flag as u8 | RecordFlag::F_LAST as u8,
            sequence,
            sequence.into(),
            sequence.into(),
        )
    };

    let deltas = vec![update(Quantity::from("5.000"), 3), update(size, 4)];
    engine
        .process_order_book_deltas(&OrderBookDeltas::new(id, deltas))
        .unwrap();
    let after = submit_l3_ioc(&mut engine, "L3-NORMALIZED-AFTER", price, size);

    assert_eq!(initial, (size, OrderStatus::Filled));
    assert_eq!(after, (size, OrderStatus::Filled));
    assert_eq!(
        engine
            .get_book()
            .get_quantity_at_level(price, OrderSide::Buy, 3),
        size
    );
}

#[rstest]
fn test_l3_replacement_snapshot_reconciles_fills_during_rebuild(
    #[values(false, true)] batched: bool,
    #[values(false, true)] depth: bool,
    #[values(false, true)] resize: bool,
) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");
    let original = BookOrder::new(OrderSide::Sell, price, size, 11);
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;

    let clear = OrderBookDelta::clear(id, 2, 2.into(), 2.into());

    let add = OrderBookDelta::new(
        id,
        BookAction::Add,
        original,
        snapshot,
        2,
        2.into(),
        2.into(),
    );

    if batched {
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
            .unwrap();
    } else {
        engine.process_order_book_delta(&clear).unwrap();
        engine.process_order_book_delta(&add).unwrap();
    }

    let initial = submit_l3_ioc(&mut engine, "L3-REBUILD-FIRST", price, size);

    let replacement_size = if resize {
        let resized = Quantity::from("5.000");

        let update = OrderBookDelta::new(
            id,
            BookAction::Update,
            BookOrder {
                size: resized,
                ..original
            },
            snapshot,
            2,
            2.into(),
            2.into(),
        );

        engine.process_order_book_delta(&update).unwrap();
        resized
    } else {
        size
    };

    let replacement = BookOrder::new(OrderSide::Sell, price, replacement_size, 13);

    if depth {
        engine
            .process_order_book_depth(&l3_ask_depth(id, replacement, 3))
            .unwrap();
    } else {
        let clear = OrderBookDelta::clear(id, 3, 3.into(), 3.into());

        let add = OrderBookDelta::new(
            id,
            BookAction::Add,
            replacement,
            snapshot | last,
            3,
            3.into(),
            3.into(),
        );

        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
            .unwrap();
    }

    let after = submit_l3_ioc(&mut engine, "L3-REBUILD-SECOND", price, replacement_size);

    assert_eq!(initial, (size, OrderStatus::Filled));
    assert_eq!(
        after,
        if resize {
            (Quantity::from("5.000"), OrderStatus::Filled)
        } else {
            (Quantity::zero(3), OrderStatus::Canceled)
        }
    );
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [replacement]
    );
    assert_eq!(
        engine
            .get_book()
            .get_quantity_at_level(price, OrderSide::Buy, 3),
        replacement_size
    );
}

#[rstest]
fn test_l3_rejected_live_delta_keeps_snapshot_open(#[values(false, true)] batched: bool) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");
    let original = BookOrder::new(OrderSide::Sell, price, size, 11);
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;

    let mut initial_clear = OrderBookDelta::clear(id, 1, 1.into(), 1.into());
    initial_clear.flags |= last;
    engine.process_order_book_delta(&initial_clear).unwrap();
    engine
        .process_order_book_delta(&OrderBookDelta::new(
            id,
            BookAction::Add,
            original,
            last,
            2,
            2.into(),
            2.into(),
        ))
        .unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-REJECTED-FIRST", price, size);
    let clear = OrderBookDelta::clear(id, 3, 3.into(), 3.into());
    let mut invalid = original;
    invalid.side = None;
    invalid.order_id = 777;
    let invalid = OrderBookDelta::new(id, BookAction::Add, invalid, last, 4, 4.into(), 4.into());

    let error = if batched {
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, invalid]))
            .unwrap_err()
    } else {
        engine.process_order_book_delta(&clear).unwrap();
        engine.process_order_book_delta(&invalid).unwrap_err()
    };

    let empty_after_error = engine.get_book().get_orders_at_level(price, OrderSide::Buy);
    let clear = OrderBookDelta::clear(id, 5, 5.into(), 5.into());

    let restate = OrderBookDelta::new(
        id,
        BookAction::Add,
        original,
        snapshot | last,
        5,
        5.into(),
        5.into(),
    );

    engine
        .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, restate]))
        .unwrap();
    let after = submit_l3_ioc(&mut engine, "L3-REJECTED-SECOND", price, size);

    assert_eq!(initial, (size, OrderStatus::Filled));
    assert!(matches!(
        error.downcast_ref::<BookIntegrityError>(),
        Some(BookIntegrityError::NoOrderSide)
    ));
    assert_eq!(empty_after_error, []);
    assert_eq!(after, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [original]
    );
    assert_eq!(
        engine
            .get_book()
            .get_quantity_at_level(price, OrderSide::Buy, 3),
        size
    );
}

#[rstest]
fn test_l3_skipped_delta_can_finish_snapshot(#[values(false, true)] batched: bool) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("2.000");
    let debit = Quantity::from("1.000");
    let order = BookOrder::new(OrderSide::Sell, price, size, 11);
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;

    engine
        .process_order_book_depth(&l3_ask_depth(id, order, 2))
        .unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-SKIP-FIRST", price, debit);
    engine
        .process_order_book_delta(&OrderBookDelta::clear(id, 3, 3.into(), 3.into()))
        .unwrap();
    let restate = OrderBookDelta::new(id, BookAction::Add, order, snapshot, 3, 3.into(), 3.into());

    let unknown = BookOrder {
        side: None,
        order_id: 777,
        ..order
    };

    let skip = OrderBookDelta::new(
        id,
        BookAction::Delete,
        unknown,
        snapshot | last,
        3,
        3.into(),
        3.into(),
    );

    if batched {
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, vec![restate, skip]))
            .unwrap();
    } else {
        for delta in [restate, skip] {
            engine.process_order_book_delta(&delta).unwrap();
        }
    }

    let after = submit_l3_ioc(&mut engine, "L3-SKIP-AFTER", price, size);

    assert_eq!(initial, (debit, OrderStatus::Filled));
    assert_eq!(after, (Quantity::from("1.000"), OrderStatus::Canceled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [order]
    );
}

#[rstest]
fn test_l3_live_clear_discards_unmatched_snapshot_consumption(
    #[values(false, true)] batched: bool,
) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");
    let ask = |order_id| BookOrder::new(OrderSide::Sell, price, size, order_id);

    engine
        .process_order_book_depth(&l3_ask_depth(id, ask(11), 2))
        .unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-LIVE-CLEAR-FIRST", price, size);
    engine
        .process_order_book_depth(&l3_ask_depth(id, ask(13), 3))
        .unwrap();
    let carried = submit_l3_ioc(&mut engine, "L3-LIVE-CLEAR-PRESERVED", price, size);

    let clear = OrderBookDelta::new(
        id,
        BookAction::Clear,
        BookOrder::default(),
        0,
        4,
        4.into(),
        4.into(),
    );

    let add = OrderBookDelta::new(
        id,
        BookAction::Add,
        ask(17),
        RecordFlag::F_LAST as u8,
        4,
        4.into(),
        4.into(),
    );

    if batched {
        engine
            .process_order_book_deltas(&OrderBookDeltas::new(id, vec![clear, add]))
            .unwrap();
    } else {
        engine.process_order_book_delta(&clear).unwrap();
        engine.process_order_book_delta(&add).unwrap();
    }

    let after = submit_l3_ioc(&mut engine, "L3-LIVE-CLEAR-AFTER", price, size);

    assert_eq!(initial, (size, OrderStatus::Filled));
    assert_eq!(carried, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(after, (size, OrderStatus::Filled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [ask(17)]
    );
    assert_eq!(
        engine
            .get_book()
            .get_quantity_at_level(price, OrderSide::Buy, 3),
        size
    );
}

#[rstest]
fn test_l3_replacement_snapshot_does_not_revive_deleted_price_carry() {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");
    let ask = |order_id| BookOrder::new(OrderSide::Sell, price, size, order_id);
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;

    let book_snapshot = |seq: u64, order, flags| {
        let clear = OrderBookDelta::clear(id, seq, seq.into(), seq.into());

        let add = OrderBookDelta::new(
            id,
            BookAction::Add,
            order,
            flags,
            seq,
            seq.into(),
            seq.into(),
        );

        OrderBookDeltas::new(id, vec![clear, add])
    };

    engine
        .process_order_book_deltas(&book_snapshot(2, ask(11), snapshot | last))
        .unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-DELETED-CARRY-FIRST", price, size);
    engine
        .process_order_book_deltas(&book_snapshot(3, ask(13), snapshot | last))
        .unwrap();
    let carried = submit_l3_ioc(&mut engine, "L3-DELETED-CARRY-PRESERVED", price, size);

    let delete = OrderBookDelta::new(id, BookAction::Delete, ask(13), last, 4, 4.into(), 4.into());
    engine.process_order_book_delta(&delete).unwrap();
    let empty = engine.get_book().get_orders_at_level(price, OrderSide::Buy);
    engine
        .process_order_book_deltas(&book_snapshot(5, ask(17), snapshot))
        .unwrap();
    engine
        .process_order_book_depth(&l3_ask_depth(id, ask(19), 6))
        .unwrap();
    let recovered = submit_l3_ioc(&mut engine, "L3-DELETED-CARRY-RECOVERED", price, size);

    assert_eq!(initial, (size, OrderStatus::Filled));
    assert_eq!(carried, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(empty, []);
    assert_eq!(recovered, (size, OrderStatus::Filled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [ask(19)]
    );
    assert_eq!(
        engine
            .get_book()
            .get_quantity_at_level(price, OrderSide::Buy, 3),
        size
    );
}

#[rstest]
fn test_l3_expired_carry_does_not_block_streamed_snapshot_fills() {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");
    let resized = Quantity::from("5.000");
    let ask = |order_id, size| BookOrder::new(OrderSide::Sell, price, size, order_id);
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;

    let delta = |seq: u64, action, order, flags| {
        OrderBookDelta::new(id, action, order, flags, seq, seq.into(), seq.into())
    };

    engine
        .process_order_book_depth(&l3_ask_depth(id, ask(11, size), 2))
        .unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-EXPIRED-FIRST", price, size);
    engine
        .process_order_book_depth(&l3_ask_depth(id, ask(13, size), 3))
        .unwrap();
    let carried = submit_l3_ioc(&mut engine, "L3-EXPIRED-CARRY", price, size);
    engine
        .process_order_book_delta(&delta(4, BookAction::Update, ask(13, resized), last))
        .unwrap();
    engine
        .process_order_book_delta(&OrderBookDelta::clear(id, 5, 5.into(), 5.into()))
        .unwrap();
    let restated = ask(17, resized);
    engine
        .process_order_book_delta(&delta(5, BookAction::Add, restated, snapshot))
        .unwrap();
    let fresh = submit_l3_ioc(&mut engine, "L3-EXPIRED-FRESH", price, resized);
    engine
        .process_order_book_delta(&delta(5, BookAction::Update, restated, snapshot | last))
        .unwrap();
    let after_close = submit_l3_ioc(&mut engine, "L3-EXPIRED-AFTER", price, resized);

    assert_eq!(initial, (size, OrderStatus::Filled));
    assert_eq!(carried, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(fresh, (resized, OrderStatus::Filled));
    assert_eq!(after_close, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [restated]
    );
}

#[cfg(not(feature = "high-precision"))]
#[rstest]
fn test_l3_snapshot_handles_raw_level_size_overflow(
    #[values(false, true)] overflow_before_clear: bool,
) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let consumed = Quantity::from("1.000");
    let displayed = Quantity::from("2.000");
    let order = BookOrder::new(OrderSide::Sell, price, displayed, 11);
    let large = Quantity::from("10000000000.000");
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = RecordFlag::F_LAST as u8;

    let add = |seq: u64, order, flags| {
        OrderBookDelta::new(
            id,
            BookAction::Add,
            order,
            flags,
            seq,
            seq.into(),
            seq.into(),
        )
    };

    let large_orders = |seq, flags| {
        let first = BookOrder::new(OrderSide::Sell, price, large, 13);
        let second = BookOrder::new(OrderSide::Sell, price, large, 17);

        OrderBookDeltas::new(
            id,
            vec![add(seq, first, flags), add(seq, second, flags | last)],
        )
    };

    engine
        .process_order_book_depth(&l3_ask_depth(id, order, 2))
        .unwrap();
    let initial = submit_l3_ioc(&mut engine, "L3-LARGE-FIRST", price, consumed);

    if overflow_before_clear {
        engine
            .process_order_book_deltas(&large_orders(3, 0))
            .unwrap();
    }

    engine
        .process_order_book_delta(&OrderBookDelta::clear(id, 4, 4.into(), 4.into()))
        .unwrap();
    engine
        .process_order_book_delta(&add(4, order, snapshot))
        .unwrap();
    let pending = submit_l3_ioc(&mut engine, "L3-LARGE-PENDING", price, displayed);

    if overflow_before_clear {
        engine
            .process_order_book_delta(&add(4, order, snapshot | last))
            .unwrap();
    } else {
        engine
            .process_order_book_deltas(&large_orders(4, snapshot))
            .unwrap();
        engine
            .process_order_book_depth(&l3_ask_depth(id, order, 5))
            .unwrap();
    }

    let after = submit_l3_ioc(&mut engine, "L3-LARGE-AFTER", price, displayed);

    assert_eq!(initial, (consumed, OrderStatus::Filled));
    assert_eq!(pending, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(after, (Quantity::from("1.000"), OrderStatus::Canceled));
    assert_eq!(
        engine.get_book().get_orders_at_level(price, OrderSide::Buy),
        [order]
    );
}

fn l3_ask_depth(id: InstrumentId, order: BookOrder, seq: u64) -> OrderBookDepth {
    let mut asks = [BookOrder::default(); DEPTH10_LEN];
    asks[0] = order;
    let mut ask_counts = [0; DEPTH10_LEN];
    ask_counts[0] = 1;

    OrderBookDepth::new(
        id,
        [BookOrder::default(); DEPTH10_LEN],
        asks,
        [0; DEPTH10_LEN],
        ask_counts,
        RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
        seq,
        seq.into(),
        seq.into(),
    )
}

fn submit_l3_ioc(
    engine: &mut CachingEngine,
    order_id: &str,
    price: Price,
    size: Quantity,
) -> (Quantity, OrderStatus) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::from(order_id))
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Buy)
        .price(price)
        .quantity(size)
        .time_in_force(TimeInForce::Ioc)
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));
    let cache = engine.cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    (cached.filled_qty(), cached.status())
}

#[rstest]
#[case::market(OrderType::Market)]
#[case::limit(OrderType::Limit)]
fn test_canceled_l3_fok_restores_consumption(#[case] order_type: OrderType) {
    let (mut engine, events) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");

    let submit = |engine: &mut CachingEngine, client_order_id, order_type, tif, size| {
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .client_order_id(ClientOrderId::from(client_order_id))
            .instrument_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(size))
            .time_in_force(tif)
            .submit(true);

        if order_type == OrderType::Limit {
            builder.price(price);
        }

        let mut order = builder.build();
        engine.process_order(&mut order, AccountId::from("SIM-001"));
        order.client_order_id()
    };

    engine
        .process_order_book_delta(&OrderBookDelta::new(
            id,
            BookAction::Add,
            BookOrder::new(OrderSide::Sell, price, Quantity::from("4.000"), 12),
            RecordFlag::F_LAST as u8,
            2,
            2.into(),
            2.into(),
        ))
        .unwrap();

    let first = submit(
        &mut engine,
        "L3-FIRST",
        OrderType::Limit,
        TimeInForce::Ioc,
        "4.000",
    );
    let fok = submit(
        &mut engine,
        "L3-FOK",
        order_type,
        TimeInForce::Fok,
        "11.000",
    );
    let subsequent = submit(
        &mut engine,
        "L3-IOC",
        OrderType::Limit,
        TimeInForce::Ioc,
        "10.000",
    );

    let cache = engine.cache.borrow();
    let fok = cache.order(&fok).unwrap();

    let fills = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(fok.status(), OrderStatus::Canceled);
    assert_eq!(
        fills,
        [
            (first, price, Quantity::from("4.000")),
            (subsequent, price, Quantity::from("10.000")),
        ],
    );
}

#[rstest]
fn test_l3_consumption_keeps_trade_reservations_at_price_levels() {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let deeper = Price::from("1502.00");

    let add = |engine: &mut CachingEngine, ts: u64, price, order_id, size| {
        engine
            .process_order_book_delta(&OrderBookDelta::new(
                id,
                BookAction::Add,
                BookOrder::new(OrderSide::Sell, price, Quantity::from(size), order_id),
                RecordFlag::F_LAST as u8,
                ts,
                ts.into(),
                ts.into(),
            ))
            .unwrap();
    };

    let consume = |engine: &mut CachingEngine, client_order_id, price, size| {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::from(client_order_id))
            .instrument_id(id)
            .side(OrderSide::Buy)
            .price(price)
            .quantity(Quantity::from(size))
            .time_in_force(TimeInForce::Ioc)
            .submit(true)
            .build();
        engine.process_order(&mut order, AccountId::from("SIM-001"));

        let cache = engine.cache.borrow();
        let cached = cache.order(&order.client_order_id()).unwrap();
        (cached.filled_qty(), cached.avg_px())
    };

    add(&mut engine, 2, deeper, 12, "10.000");
    let initial = consume(&mut engine, "L3-SIM", price, "4.000");
    engine.process_trade_tick(&TradeTick::new(
        id,
        deeper,
        Quantity::from("8.000"),
        AggressorSide::Buy,
        TradeId::from("L3-TRADE"),
        3.into(),
        3.into(),
    ));
    let before_delta = consume(&mut engine, "L3-BEFORE-DELTA", deeper, "10.000");
    add(&mut engine, 4, price, 13, "2.000");
    let after_delta = consume(&mut engine, "L3-AFTER-DELTA", price, "10.000");

    assert_eq!(initial, (Quantity::from("4.000"), Some(dec!(1501))));
    assert_eq!(before_delta, (Quantity::from("8.000"), Some(dec!(1502))));
    assert_eq!(after_delta, (Quantity::from("8.000"), Some(dec!(1501))));
}

#[rstest]
fn test_l3_consumption_skips_trade_reserved_orders() {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let size = Quantity::from("10.000");

    let submit = |engine: &mut CachingEngine, client_order_id| {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::from(client_order_id))
            .instrument_id(id)
            .side(OrderSide::Buy)
            .price(price)
            .quantity(size)
            .time_in_force(TimeInForce::Ioc)
            .submit(true)
            .build();
        engine.process_order(&mut order, AccountId::from("SIM-001"));
        let cache = engine.cache.borrow();
        cache.order(&order.client_order_id()).unwrap().filled_qty()
    };

    let delta = |ts: u64, action, order_id| {
        OrderBookDelta::new(
            id,
            action,
            BookOrder::new(OrderSide::Sell, price, size, order_id),
            RecordFlag::F_LAST as u8,
            ts,
            ts.into(),
            ts.into(),
        )
    };

    engine
        .process_order_book_delta(&delta(2, BookAction::Add, 12))
        .unwrap();
    engine.process_trade_tick(&TradeTick::new(
        id,
        price,
        size,
        AggressorSide::Buy,
        TradeId::from("L3-HEAD-TRADE"),
        3.into(),
        3.into(),
    ));
    let before_delete = submit(&mut engine, "L3-TRADE-FIRST");
    engine
        .process_order_book_delta(&delta(4, BookAction::Delete, 0))
        .unwrap();
    let after_delete = submit(&mut engine, "L3-TRADE-SECOND");

    assert_eq!(before_delete, size);
    assert_eq!(after_delete, Quantity::zero(3));
}

#[rstest]
#[case::ids_shift_up(
    3,
    "10.000",
    L3SnapshotTrade::None,
    "10.000",
    L3SnapshotDelivery::Batch
)]
#[case::ids_shift_down(
    0,
    "10.000",
    L3SnapshotTrade::None,
    "10.000",
    L3SnapshotDelivery::Batch
)]
#[case::level_size_changes(
    3,
    "15.000",
    L3SnapshotTrade::None,
    "25.000",
    L3SnapshotDelivery::Batch
)]
#[case::trade_before_snapshot(
    3,
    "10.000",
    L3SnapshotTrade::Before,
    "7.000",
    L3SnapshotDelivery::Batch
)]
#[case::trade_after_snapshot(
    3,
    "10.000",
    L3SnapshotTrade::After,
    "8.000",
    L3SnapshotDelivery::Batch
)]
#[case::streamed(
    3,
    "10.000",
    L3SnapshotTrade::None,
    "10.000",
    L3SnapshotDelivery::Streamed
)]
#[case::legacy(
    3,
    "10.000",
    L3SnapshotTrade::None,
    "10.000",
    L3SnapshotDelivery::Legacy
)]
#[case::untagged_last(
    3,
    "10.000",
    L3SnapshotTrade::None,
    "10.000",
    L3SnapshotDelivery::UntaggedLast
)]
#[case::trade_at_resized_level(
    3,
    "10.000",
    L3SnapshotTrade::AtResizedLevel,
    "20.000",
    L3SnapshotDelivery::Batch
)]
#[case::trade_during_snapshot(
    3,
    "10.000",
    L3SnapshotTrade::During,
    "8.000",
    L3SnapshotDelivery::Streamed
)]
#[case::streamed_reused_id(
    0,
    "10.000",
    L3SnapshotTrade::None,
    "10.000",
    L3SnapshotDelivery::StreamedReusedId
)]
fn test_l3_snapshot_consumption_with_positional_ids(
    #[case] next_bid_count: u64,
    #[case] next_ask_size: &str,
    #[case] trade: L3SnapshotTrade,
    #[case] fresh_size: &str,
    #[case] delivery: L3SnapshotDelivery,
) {
    let (mut engine, _) = custom_book_engine(BookType::L3_MBO, true, false);
    let id = engine.instrument.id();
    let price = Price::from("1501.00");
    let deeper = Price::from("1502.00");
    let ask_size = Quantity::from("10.000");

    let snapshot = |seq, bid_count, first_ask_size| {
        l3_positional_snapshot(
            id,
            seq,
            bid_count,
            [
                (price, first_ask_size),
                (price, ask_size),
                (deeper, ask_size),
            ],
            delivery == L3SnapshotDelivery::Legacy,
        )
    };

    let buy = |engine: &mut CachingEngine, order_id, limit, size, tif| {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::from(order_id))
            .instrument_id(id)
            .side(OrderSide::Buy)
            .price(limit)
            .quantity(size)
            .time_in_force(tif)
            .submit(true)
            .build();
        engine.process_order(&mut order, AccountId::from("SIM-001"));

        let cache = engine.cache.borrow();
        let cached = cache.order(&order.client_order_id()).unwrap();
        (cached.filled_qty(), cached.status())
    };

    engine
        .process_order_book_deltas(&snapshot(2, 2, ask_size))
        .unwrap();

    if trade == L3SnapshotTrade::Before {
        engine.process_trade_tick(&TradeTick::new(
            id,
            price,
            Quantity::from("3.000"),
            AggressorSide::Buy,
            TradeId::from("L3-BEFORE-SNAPSHOT"),
            3.into(),
            3.into(),
        ));
    }

    let initial = buy(
        &mut engine,
        "L3-SNAPSHOT-FIRST",
        price,
        ask_size,
        TimeInForce::Ioc,
    );
    let next_ask_size = Quantity::from(next_ask_size);
    let mut next = snapshot(4, next_bid_count, next_ask_size);
    if delivery == L3SnapshotDelivery::UntaggedLast {
        let last_index = next.deltas.len() - 1;
        next.deltas.swap(last_index - 1, last_index);
        next.deltas[last_index - 1].flags = RecordFlag::F_SNAPSHOT as u8;
        next.deltas[last_index].flags = RecordFlag::F_LAST as u8;
        next.deltas[last_index].ts_event = 3.into();
        next = OrderBookDeltas::new(id, next.deltas);
    }

    if delivery == L3SnapshotDelivery::StreamedReusedId {
        let (last, prior) = next.deltas.split_last().unwrap();
        for delta in prior {
            engine.process_order_book_delta(delta).unwrap();
        }

        let mut restate = *last;
        restate.flags = RecordFlag::F_SNAPSHOT as u8;
        engine.process_order_book_delta(&restate).unwrap();
        let pending = buy(
            &mut engine,
            "L3-SNAPSHOT-REUSED-ID",
            deeper,
            ask_size,
            TimeInForce::Ioc,
        );
        restate.action = BookAction::Update;
        restate.flags |= RecordFlag::F_LAST as u8;
        engine.process_order_book_delta(&restate).unwrap();
        let prior_price = buy(
            &mut engine,
            "L3-SNAPSHOT-PRIOR-PRICE",
            price,
            ask_size + ask_size,
            TimeInForce::Ioc,
        );
        let reused_id_after_close = buy(
            &mut engine,
            "L3-SNAPSHOT-REUSED-ID-AFTER-CLOSE",
            deeper,
            ask_size,
            TimeInForce::Ioc,
        );

        assert_eq!(prior_price, (ask_size, OrderStatus::Canceled));
        assert_eq!(pending, (Quantity::zero(3), OrderStatus::Canceled));
        assert_eq!(reused_id_after_close, (ask_size, OrderStatus::Filled));
        return;
    } else if delivery == L3SnapshotDelivery::Streamed {
        let (last, prior) = next.deltas.split_last().unwrap();
        for delta in prior {
            engine.process_order_book_delta(delta).unwrap();
        }

        let pending = buy(
            &mut engine,
            "L3-SNAPSHOT-PENDING",
            price,
            ask_size,
            TimeInForce::Ioc,
        );
        assert_eq!(pending, (Quantity::zero(3), OrderStatus::Canceled));

        if trade == L3SnapshotTrade::During {
            let mut restate = *last;
            restate.flags = RecordFlag::F_SNAPSHOT as u8;
            engine.process_order_book_delta(&restate).unwrap();
            engine.process_trade_tick(&TradeTick::new(
                id,
                deeper,
                Quantity::from("12.000"),
                AggressorSide::Buy,
                TradeId::from("L3-DURING-SNAPSHOT"),
                4.into(),
                4.into(),
            ));
            restate.action = BookAction::Update;
            restate.flags |= RecordFlag::F_LAST as u8;
            engine.process_order_book_delta(&restate).unwrap();
        } else {
            engine.process_order_book_delta(last).unwrap();
        }
    } else {
        engine.process_order_book_deltas(&next).unwrap();
    }

    if trade == L3SnapshotTrade::AtResizedLevel {
        let resize = |ts: u64, size: &str| {
            OrderBookDelta::new(
                id,
                BookAction::Update,
                BookOrder::new(
                    OrderSide::Sell,
                    price,
                    Quantity::from(size),
                    next_bid_count + 2,
                ),
                RecordFlag::F_LAST as u8,
                ts,
                ts.into(),
                ts.into(),
            )
        };

        engine
            .process_order_book_delta(&resize(5, "1.000"))
            .unwrap();
        engine.process_trade_tick(&TradeTick::new(
            id,
            price,
            Quantity::from("1.000"),
            AggressorSide::Buy,
            TradeId::from("L3-RESIZED-LEVEL"),
            5.into(),
            5.into(),
        ));
        engine
            .process_order_book_delta(&resize(5, "10.000"))
            .unwrap();
    }

    let limit = match trade {
        L3SnapshotTrade::After => {
            engine.process_trade_tick(&TradeTick::new(
                id,
                deeper,
                Quantity::from("12.000"),
                AggressorSide::Buy,
                TradeId::from("L3-AFTER-SNAPSHOT"),
                5.into(),
                5.into(),
            ));
            deeper
        }
        L3SnapshotTrade::During => deeper,
        _ => price,
    };

    let order_size = Quantity::from("30.000");
    let fok = buy(
        &mut engine,
        "L3-SNAPSHOT-FOK",
        limit,
        order_size,
        TimeInForce::Fok,
    );
    let subsequent = buy(
        &mut engine,
        "L3-SNAPSHOT-SECOND",
        limit,
        order_size,
        TimeInForce::Ioc,
    );

    engine
        .process_order_book_deltas(&snapshot(6, next_bid_count + 3, next_ask_size))
        .unwrap();
    let after_next = buy(
        &mut engine,
        "L3-SNAPSHOT-THIRD",
        limit,
        order_size,
        TimeInForce::Ioc,
    );

    assert_eq!(initial, (ask_size, OrderStatus::Filled));
    assert_eq!(fok, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(
        subsequent,
        (Quantity::from(fresh_size), OrderStatus::Canceled)
    );
    assert_eq!(after_next, (Quantity::zero(3), OrderStatus::Canceled));
    assert_eq!(
        engine
            .get_book()
            .get_quantity_at_level(price, OrderSide::Buy, 3),
        next_ask_size + ask_size,
    );
}

fn l3_positional_snapshot(
    id: InstrumentId,
    seq: u64,
    bid_count: u64,
    asks: [(Price, Quantity); 3],
    legacy: bool,
) -> OrderBookDeltas {
    let mut deltas = vec![OrderBookDelta::clear(id, seq, seq.into(), seq.into())];

    let flags = if legacy {
        0
    } else {
        RecordFlag::F_SNAPSHOT as u8
    };

    let bids = (0..bid_count).map(|_| (OrderSide::Buy, Price::from("1499.00"), asks[1].1));
    let asks = asks.map(|(price, size)| (OrderSide::Sell, price, size));
    for (index, (side, price, size)) in bids.chain(asks).enumerate() {
        deltas.push(OrderBookDelta::new(
            id,
            BookAction::Add,
            BookOrder::new(side, price, size, index as u64 + 1),
            flags,
            seq,
            seq.into(),
            seq.into(),
        ));
    }

    deltas.last_mut().unwrap().flags |= RecordFlag::F_LAST as u8;
    OrderBookDeltas::new(id, deltas)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum L3SnapshotTrade {
    None,
    Before,
    After,
    During,
    AtResizedLevel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum L3SnapshotDelivery {
    Batch,
    Streamed,
    StreamedReusedId,
    Legacy,
    UntaggedLast,
}

#[rstest]
fn test_l1_queue_trade_without_orders_skips_cache_borrow() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (mut engine, cache) = get_queue_engine(instrument, BookType::L1_MBP);

    let trade = TradeTick::new(
        engine.instrument.id(),
        Price::from("100.00"),
        Quantity::from("1.000"),
        AggressorSide::Sell,
        TradeId::from("EMPTY"),
        1.into(),
        1.into(),
    );

    let _cache = cache.borrow_mut();

    engine.process_trade_tick(&trade);

    assert_eq!(engine.get_core().last, Some(trade.price));
}

#[rstest]
#[case::buy(OrderSide::Buy, AggressorSide::Sell)]
#[case::sell(OrderSide::Sell, AggressorSide::Buy)]
fn test_queue_fill_preserves_fractional_trade_qty_for_coarse_order(
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[values(false, true)] liquidity_consumption: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let size_precision = instrument.size_precision();
    let (engine, cache) = get_queue_engine(instrument, BookType::L1_MBP);

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    engine.config.liquidity_consumption = liquidity_consumption;
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("5.000"),
        Quantity::from("5.000"),
        1.into(),
        1.into(),
    ));
    let price = Price::from("100.50");
    let client_order_id = ClientOrderId::from("QUEUE-COARSE");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .price(price)
        .quantity(Quantity::from(1))
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));

    engine.process_trade_tick(&TradeTick::new(
        instrument_id,
        price,
        Quantity::from("0.370"),
        aggressor,
        TradeId::from("QUEUE-FRACTIONAL"),
        2.into(),
        2.into(),
    ));

    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.quantity(), Quantity::from(1));
    assert_eq!(order.quantity().precision, 0);
    assert_eq!(order.filled_qty(), Quantity::from("0.370"));
    assert_eq!(order.filled_qty().precision, size_precision);
    assert_eq!(order.leaves_qty(), Quantity::from("0.630"));
    assert_eq!(order.leaves_qty().precision, size_precision);
}

#[rstest]
#[case::pause_open(MarketStatusAction::Pause, MarketStatus::Open, MarketStatus::Paused)]
#[case::pause_closed(MarketStatusAction::Pause, MarketStatus::Closed, MarketStatus::Closed)]
#[case::pause_paused(MarketStatusAction::Pause, MarketStatus::Paused, MarketStatus::Paused)]
#[case::pause_suspended(
    MarketStatusAction::Pause,
    MarketStatus::Suspended,
    MarketStatus::Suspended
)]
#[case::suspend_open(
    MarketStatusAction::Suspend,
    MarketStatus::Open,
    MarketStatus::Suspended
)]
#[case::suspend_closed(
    MarketStatusAction::Suspend,
    MarketStatus::Closed,
    MarketStatus::Closed
)]
#[case::suspend_paused(
    MarketStatusAction::Suspend,
    MarketStatus::Paused,
    MarketStatus::Paused
)]
#[case::suspend_suspended(
    MarketStatusAction::Suspend,
    MarketStatus::Suspended,
    MarketStatus::Suspended
)]
fn test_pause_and_suspend_only_change_open_market(
    #[case] action: MarketStatusAction,
    #[case] initial: MarketStatus,
    #[case] expected: MarketStatus,
) {
    let (mut engine, _) = custom_book_engine(BookType::L2_MBP, false, false);
    engine.market_status = initial;
    engine.process_status(action, UnixNanos::default());
    assert_eq!(engine.market_status, expected);
}
