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

use std::{rc::Rc, sync::Arc};

#[cfg(feature = "defi")]
use alloy_primitives::{Address, I256, U160};
use nautilus_core::UnixNanos;
use nautilus_data::replay::{DataIterator, ReplayBatch, ReplayKey, ReplayPoll};
#[cfg(feature = "defi")]
use nautilus_model::defi::{
    AmmType, Block, Chain, DefiData, Dex, DexType, Pool, PoolIdentifier, PoolSwap, Token,
};
use nautilus_model::{
    data::{
        Bar, BatchView, Data, DataBatch, DataRef, FundingRateUpdate, HasTsInit, IndexPriceUpdate,
        InstrumentClose, InstrumentStatus, MarkPriceUpdate, OptionGreeks, OrderBookDelta,
        OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        stubs::{
            stub_bar, stub_custom_data, stub_delta, stub_deltas, stub_depth10,
            stub_instrument_close, stub_instrument_status, stub_trade_ethusdt_buy,
        },
    },
    identifiers::InstrumentId,
    instruments::{InstrumentAny, stubs::equity_aapl},
    types::Price,
};
use rstest::rstest;

#[cfg(feature = "defi")]
use super::fixtures::{defi_pool_snapshot, defi_snapshot};
use super::{
    bar_at, collect_sequence, collect_ts,
    fixtures::{ScriptSource, quote, quote_tick, ready},
    pending_ts, trade,
};

#[rstest]
fn test_single_stream_peek_advance_and_exhaustion() {
    let mut it = DataIterator::new();
    it.add_data(
        "s",
        vec![quote("A.B", 100), quote("A.B", 200), quote("A.B", 300)],
        true,
    );

    assert!(!it.is_done());
    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(100));
    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(100));
    assert_eq!(ready(it.next()).ts_init(), UnixNanos::from(100));
    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(200));
    it.advance();
    assert_eq!(ready(it.next()).ts_init(), UnixNanos::from(300));
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
    assert!(it.is_done());
}

#[rstest]
fn test_single_stream_stably_sorts_unsorted_input() {
    let mut it = DataIterator::new();
    it.add_data(
        "s",
        vec![
            quote("C.D", 300),
            quote("A.B", 100),
            quote("E.F", 200),
            quote("G.H", 200),
        ],
        true,
    );

    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("A.B"), UnixNanos::from(100)),
            (InstrumentId::from("E.F"), UnixNanos::from(200)),
            (InstrumentId::from("G.H"), UnixNanos::from(200)),
            (InstrumentId::from("C.D"), UnixNanos::from(300)),
        ]
    );
    assert!(it.is_done());
}

#[rstest]
fn test_multi_stream_peek_and_chronological_merge() {
    let mut it = DataIterator::new();
    let d0: Vec<Data> = (0..5).map(|k| quote("A.B", 3 * k)).collect();
    let d1: Vec<Data> = (0..5).map(|k| quote("C.D", 3 * k + 1)).collect();
    let d2: Vec<Data> = (0..5).map(|k| quote("E.F", 3 * k + 2)).collect();
    it.add_data("d0", d0, true);
    it.add_data("d1", d1, true);
    it.add_data("d2", d2, false);

    assert!(!it.is_done());
    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(0));
    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(0));
    assert_eq!(ready(it.next()).ts_init(), UnixNanos::from(0));
    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(1));
    assert!(!it.is_done());

    let remaining = collect_ts(&mut it);
    assert_eq!(remaining, (1..15).collect::<Vec<_>>());
    assert!(it.is_done());

    let mut two = DataIterator::new();
    two.add_data("s1", vec![quote("A.B", 1)], true);
    two.add_data("s2", vec![quote("C.D", 2)], true);
    assert!(!two.is_done());
    assert_eq!(ready(two.next()), quote("A.B", 1));
    assert!(!two.is_done());
    assert_eq!(ready(two.next()), quote("C.D", 2));
    assert!(two.is_done());
}

#[rstest]
fn test_equal_key_priority_order_for_append_and_prepend() {
    let mut it = DataIterator::new();
    it.add_data("append_1", vec![quote("A.B", 100)], true);
    it.add_data("append_2", vec![quote("C.D", 100)], true);
    it.add_data("prepend_1", vec![quote("E.F", 100)], false);
    it.add_data("prepend_2", vec![quote("G.H", 100)], false);

    // Prepends win in LIFO order (-4, -3), followed by appends in FIFO order (+1, +2)
    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("G.H"), UnixNanos::from(100)),
            (InstrumentId::from("E.F"), UnixNanos::from(100)),
            (InstrumentId::from("A.B"), UnixNanos::from(100)),
            (InstrumentId::from("C.D"), UnixNanos::from(100)),
        ]
    );
}

#[rstest]
#[case::append_replaced_as_append(true, true)]
#[case::append_replaced_as_prepend(true, false)]
#[case::prepend_replaced_as_append(false, true)]
#[case::prepend_replaced_as_prepend(false, false)]
fn test_readding_stream_replaces_data_and_preserves_priority(
    #[case] initial_append: bool,
    #[case] replacement_append: bool,
) {
    let mut it = DataIterator::new();
    it.add_data(
        "first",
        vec![quote("A.B", 10), quote("A.B", 20)],
        initial_append,
    );
    it.add_data("second", vec![quote("C.D", 10)], true);
    it.add_data("front", vec![quote("F.F", 10)], false);
    it.add_data("first", vec![quote("E.F", 10)], replacement_append);

    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("F.F"), UnixNanos::from(10)),
            (InstrumentId::from("E.F"), UnixNanos::from(10)),
            (InstrumentId::from("C.D"), UnixNanos::from(10)),
        ]
    );

    let mut sole = DataIterator::new();
    sole.add_data("X", vec![quote("A.B", 1), quote("A.B", 2)], initial_append);
    sole.add_data("X", vec![quote("A.B", 10)], replacement_append);
    assert_eq!(collect_ts(&mut sole), vec![10]);
    assert!(sole.is_done());
}

#[rstest]
fn test_removing_and_readding_stream_assigns_fresh_priority() {
    let mut it = DataIterator::new();
    it.add_data("first", vec![quote("A.B", 10)], true);
    it.add_data("second", vec![quote("C.D", 10)], true);
    it.remove_data("first", true);
    it.add_data("first", vec![quote("E.F", 10)], true);

    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("C.D"), UnixNanos::from(10)),
            (InstrumentId::from("E.F"), UnixNanos::from(10)),
        ]
    );
}

#[rstest]
#[case::new_data(None, "data")]
#[case::existing_data(Some(10), "data")]
#[case::new_typed(None, "typed")]
#[case::existing_typed(Some(10), "typed")]
#[case::new_compat(None, "compat")]
#[case::existing_compat(Some(10), "compat")]
#[case::new_book(None, "book")]
#[case::existing_book(Some(10), "book")]
fn test_add_empty_stream_is_noop(#[case] existing_ts: Option<u64>, #[case] kind: &str) {
    let mut it = DataIterator::new();
    if let Some(ts) = existing_ts {
        it.add_data("stream", vec![quote("A.B", ts)], true);
    }

    match kind {
        "data" => it.add_data("stream", Vec::new(), false),
        "typed" => it.add_data_batch("stream", DataBatch::from(Vec::<QuoteTick>::new()), false),
        "compat" => it.add_batch(
            "stream",
            ReplayBatch::Compatibility(Vec::new().into()),
            false,
        ),
        "book" => it.add_batch(
            "stream",
            ReplayBatch::BookDeltas {
                data: None,
                ts_consumed: None,
            },
            false,
        ),
        _ => unreachable!(),
    }

    assert_eq!(it.is_done(), existing_ts.is_none());

    if let Some(ts) = existing_ts {
        assert_eq!(collect_ts(&mut it), [ts]);
    } else {
        assert!(matches!(it.peek(), Ok(ReplayPoll::Complete)));
    }
}

#[rstest]
fn test_typed_and_compatibility_streams_preserve_equal_key_order() {
    let mut single_batch = DataIterator::new();
    single_batch.add_data(
        "single",
        vec![quote("A.B", 10), trade("C.D", 10), quote("E.F", 20)],
        true,
    );

    let mut split_data = DataIterator::new();
    split_data.add_data("first", vec![quote("A.B", 10)], true);
    split_data.add_data("second", vec![trade("C.D", 10), quote("E.F", 20)], true);

    let mut split_typed = DataIterator::new();
    split_typed.add_data_batch(
        "typed",
        DataBatch::from(vec![quote_tick("A.B", 10), quote_tick("E.F", 20)]),
        true,
    );
    split_typed.add_data("legacy", vec![trade("C.D", 10)], true);

    let expected = collect_sequence(&mut single_batch);
    assert_eq!(collect_sequence(&mut split_data), expected);
    assert_eq!(collect_sequence(&mut split_typed), expected);
}

#[rstest]
fn test_add_data_batch_sorts_every_typed_family_by_replay_key() {
    let instrument_id = InstrumentId::from("A.B");
    let late = UnixNanos::from(200);
    let early = UnixNanos::from(100);

    let instrument = |ts| {
        let mut equity = equity_aapl();
        equity.ts_init = ts;
        InstrumentAny::Equity(equity)
    };

    let mark = |ts| MarkPriceUpdate::new(instrument_id, Price::from("1.0"), ts, ts);
    let index = |ts| IndexPriceUpdate::new(instrument_id, Price::from("1.0"), ts, ts);
    let funding =
        |ts| FundingRateUpdate::new(instrument_id, "0.0001".parse().unwrap(), None, None, ts, ts);

    let greeks = |ts| OptionGreeks {
        instrument_id,
        ts_init: ts,
        ..OptionGreeks::default()
    };

    let batches = vec![
        DataBatch::from(vec![instrument(late), instrument(early)]),
        DataBatch::from(vec![
            OrderBookDelta {
                ts_init: late,
                ..stub_delta()
            },
            OrderBookDelta {
                ts_init: early,
                ..stub_delta()
            },
        ]),
        DataBatch::from(vec![
            OrderBookDeltas {
                ts_init: late,
                ..stub_deltas()
            },
            OrderBookDeltas {
                ts_init: early,
                ..stub_deltas()
            },
        ]),
        DataBatch::from(vec![
            OrderBookDepth {
                ts_init: late,
                ..stub_depth10()
            },
            OrderBookDepth {
                ts_init: early,
                ..stub_depth10()
            },
        ]),
        DataBatch::from(vec![quote_tick("A.B", 200), quote_tick("A.B", 100)]),
        DataBatch::from(vec![
            TradeTick {
                ts_init: late,
                ..stub_trade_ethusdt_buy()
            },
            TradeTick {
                ts_init: early,
                ..stub_trade_ethusdt_buy()
            },
        ]),
        DataBatch::from(vec![
            Bar {
                ts_init: late,
                ..stub_bar()
            },
            Bar {
                ts_init: early,
                ..stub_bar()
            },
        ]),
        DataBatch::from(vec![mark(late), mark(early)]),
        DataBatch::from(vec![index(late), index(early)]),
        DataBatch::from(vec![funding(late), funding(early)]),
        DataBatch::from(vec![greeks(late), greeks(early)]),
        DataBatch::from(vec![
            InstrumentStatus {
                ts_init: late,
                ..stub_instrument_status()
            },
            InstrumentStatus {
                ts_init: early,
                ..stub_instrument_status()
            },
        ]),
        DataBatch::from(vec![
            InstrumentClose {
                ts_init: late,
                ..stub_instrument_close()
            },
            InstrumentClose {
                ts_init: early,
                ..stub_instrument_close()
            },
        ]),
        DataBatch::Custom(BatchView::from(vec![
            stub_custom_data(200, 2, None, Some("A.B".to_string())),
            stub_custom_data(100, 1, None, Some("A.B".to_string())),
        ])),
    ];
    assert_eq!(
        batches.len(),
        14,
        "every non-defi DataBatch variant needs a case"
    );

    for batch in batches {
        let mut it = DataIterator::new();
        it.add_data_batch("typed", batch, true);

        assert_eq!(collect_ts(&mut it), vec![100, 200]);
    }
}

#[rstest]
fn test_add_data_batch_shares_sorted_and_copies_unsorted_backing() {
    let sorted = Arc::new(vec![quote_tick("A.B", 100), quote_tick("A.B", 200)]);
    let mut it = DataIterator::new();
    it.add_data_batch(
        "sorted",
        DataBatch::Quote(BatchView::from(Arc::clone(&sorted))),
        true,
    );

    assert_eq!(Arc::strong_count(&sorted), 2);
    assert_eq!(collect_ts(&mut it), vec![100, 200]);

    let unsorted = Arc::new(vec![
        quote_tick("A.B", 50),
        quote_tick("A.B", 200),
        quote_tick("A.B", 100),
        quote_tick("A.B", 250),
    ]);

    let mut it = DataIterator::new();
    it.add_data_batch(
        "unsorted",
        DataBatch::Quote(BatchView::new(Arc::clone(&unsorted), 1..3)),
        true,
    );

    assert_eq!(Arc::strong_count(&unsorted), 1);
    assert_eq!(
        unsorted
            .iter()
            .map(|row| row.ts_init.as_u64())
            .collect::<Vec<_>>(),
        vec![50, 200, 100, 250]
    );
    assert_eq!(collect_ts(&mut it), vec![100, 200]);
}

#[rstest]
fn test_add_batch_compatibility_copies_unsorted_shared_backing_stably() {
    let backing = Arc::new(vec![quote("C.D", 30), trade("A.B", 20), quote("E.F", 20)]);
    let mut it = DataIterator::new();
    it.add_batch(
        "mixed",
        ReplayBatch::Compatibility(BatchView::from(Arc::clone(&backing))),
        true,
    );

    assert_eq!(Arc::strong_count(&backing), 1);
    assert_eq!(backing[0].ts_init(), UnixNanos::from(30));
    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("A.B"), UnixNanos::from(20)),
            (InstrumentId::from("E.F"), UnixNanos::from(20)),
            (InstrumentId::from("C.D"), UnixNanos::from(30)),
        ]
    );
}

#[rstest]
fn test_replay_key_lowest_and_of_compare_by_timestamp() {
    let early = quote("A.B", 10);
    let late = trade("C.D", 20);
    let early_key = ReplayKey::of(DataRef::from(&early));
    let late_key = ReplayKey::of(DataRef::from(&late));

    assert_eq!(early_key, ReplayKey::lowest(10.into()));
    assert_eq!(early_key.timestamp(), UnixNanos::from(10));
    assert_eq!(late_key.timestamp(), UnixNanos::from(20));
    assert!(early_key < late_key);
}

#[rstest]
fn test_buffered_bars_at_returns_unread_bars_from_typed_and_mixed_streams() {
    let bar_typed_10 = bar_at(10);
    let mut bar_typed_20 = bar_at(20);
    bar_typed_20.close = Price::from("101.00");
    let mut bar_mixed_10 = bar_at(10);
    bar_mixed_10.close = Price::from("102.00");
    let mut bar_mixed_10_second = bar_at(10);
    bar_mixed_10_second.close = Price::from("103.00");

    let mut it = DataIterator::new();
    it.add_data_batch("quotes", DataBatch::from(vec![quote_tick("A.B", 10)]), true);
    it.add_data_batch(
        "typed_bars",
        DataBatch::from(vec![bar_typed_10, bar_typed_20]),
        true,
    );
    it.add_data(
        "mixed",
        vec![
            quote("A.B", 5),
            Data::Bar(bar_mixed_10),
            trade("A.B", 10),
            Data::Bar(bar_mixed_10_second),
            Data::Bar(bar_at(30)),
        ],
        true,
    );

    let mut at_10: Vec<Price> = it
        .buffered_bars_at(10.into())
        .map(|bar| bar.close)
        .collect();
    at_10.sort();
    assert_eq!(
        at_10,
        vec![
            bar_typed_10.close,
            Price::from("102.00"),
            Price::from("103.00"),
        ]
    );
    assert_eq!(it.buffered_bars_at(15.into()).count(), 0);
    assert_eq!(
        it.buffered_bars_at(20.into())
            .map(|bar| bar.close)
            .collect::<Vec<_>>(),
        vec![Price::from("101.00")]
    );

    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(5));
    assert_eq!(ready(it.next()), quote("A.B", 5));
    assert_eq!(ready(it.next()), quote("A.B", 10));
    assert_eq!(ready(it.next()), Data::Bar(bar_typed_10));

    let remaining_at_10: Vec<Price> = it
        .buffered_bars_at(10.into())
        .map(|bar| bar.close)
        .collect();
    assert_eq!(
        remaining_at_10,
        vec![Price::from("102.00"), Price::from("103.00")]
    );
}

#[rstest]
fn test_buffered_bars_at_does_not_poll_sources() {
    let source = ScriptSource::new(vec![pending_ts(20)]);
    let polls = Rc::clone(&source.polls);
    let bar = bar_at(10);
    let mut it = DataIterator::new();
    it.add_data_batch("bars", DataBatch::from(vec![bar]), true);
    it.add_source("source", Box::new(source), true).unwrap();
    assert_eq!(polls.get(), 1);

    let found: Vec<&Bar> = it.buffered_bars_at(10.into()).collect();
    assert_eq!(found, vec![&bar]);
    assert_eq!(polls.get(), 1);

    it.reset_all_cursors().unwrap();
    let after_reset: Vec<&Bar> = it.buffered_bars_at(10.into()).collect();
    assert_eq!(after_reset, vec![&bar]);
    assert_eq!(polls.get(), 1);
}

#[cfg(feature = "defi")]
#[rstest]
#[case::data(false)]
#[case::typed_batch(true)]
fn test_defi_ordering_by_block_position(#[case] use_typed_batch: bool) {
    let mut it = DataIterator::new();
    if use_typed_batch {
        it.add_data_batch(
            "defi",
            DataBatch::from(vec![
                defi_pool_snapshot(100, 100, 12, "0x12a", 4, 1),
                defi_pool_snapshot(100, 100, 11, "0x11a", 9, 9),
                defi_pool_snapshot(100, 100, 12, "0x12b", 2, 7),
            ]),
            true,
        );
    } else {
        it.add_data(
            "defi",
            vec![
                defi_snapshot(100, 100, 12, "0x12a", 4, 1),
                defi_snapshot(100, 100, 11, "0x11a", 9, 9),
                defi_snapshot(100, 100, 12, "0x12b", 2, 7),
            ],
            true,
        );
    }

    let mut positions = Vec::new();
    while let ReplayPoll::Ready(Data::Defi(data)) = it.next().unwrap() {
        positions.push(data.block_position());
    }

    assert_eq!(positions, vec![(11, 9, 9), (12, 2, 7), (12, 4, 1)]);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_defi_ordering_by_replay_phase_at_equal_block_position() {
    let chain = Arc::new(Chain::from_chain_id(42161).unwrap().clone());

    let dex = Arc::new(Dex::new(
        (*chain).clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    ));

    let token0 = Token::new(
        Arc::clone(&chain),
        Address::with_last_byte(1),
        "Token Zero".to_string(),
        "TK0".to_string(),
        18,
    );

    let token1 = Token::new(
        Arc::clone(&chain),
        Address::with_last_byte(2),
        "Token One".to_string(),
        "TK1".to_string(),
        6,
    );

    let pool_address = Address::with_last_byte(3);

    let pool = Pool::new(
        Arc::clone(&chain),
        Arc::clone(&dex),
        pool_address,
        PoolIdentifier::from_address(pool_address),
        12,
        token0,
        token1,
        Some(100),
        Some(1),
        100.into(),
    );

    let block = DefiData::Block(Block::new(
        "0x12".to_string(),
        "0x11".to_string(),
        12,
        "0xminer".into(),
        1_000_000,
        500_000,
        100.into(),
        None,
    ));
    let swap = DefiData::PoolSwap(PoolSwap::new(
        chain,
        dex,
        pool.instrument_id,
        pool.pool_identifier,
        12,
        "0xtx".to_string(),
        0,
        0,
        100.into(),
        100.into(),
        Address::default(),
        Address::default(),
        I256::ZERO,
        I256::ZERO,
        U160::ZERO,
        0,
        0,
    ));
    let snapshot = defi_pool_snapshot(100, 100, 12, "0x12", 0, 0);
    let pool = DefiData::Pool(pool);

    assert!(ReplayKey::of(DataRef::Defi(&block)) < ReplayKey::of(DataRef::Defi(&pool)));
    assert!(ReplayKey::of(DataRef::Defi(&pool)) < ReplayKey::of(DataRef::Defi(&snapshot)));
    assert!(ReplayKey::of(DataRef::Defi(&snapshot)) < ReplayKey::of(DataRef::Defi(&swap)));

    let mut it = DataIterator::new();
    it.add_data_batch(
        "defi",
        DataBatch::from(vec![swap, snapshot, pool, block]),
        true,
    );

    let mut phases = Vec::new();

    while let ReplayPoll::Ready(Data::Defi(data)) = it.next().unwrap() {
        let label = match data.as_ref() {
            DefiData::Block(_) => "block",
            DefiData::Pool(_) => "pool",
            DefiData::PoolSnapshot(_) => "snapshot",
            DefiData::PoolSwap(_) => "swap",
            _ => unreachable!(),
        };

        phases.push(label);
    }

    assert_eq!(phases, vec!["block", "pool", "snapshot", "swap"]);
}
