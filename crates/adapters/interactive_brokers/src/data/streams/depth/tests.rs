// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

use std::{
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use ibapi::{
    Error,
    market_data::realtime::{DepthOperation, DepthSide, MarketDepth, MarketDepthL2, MarketDepths},
    subscriptions::{Gap, SubscriptionItem},
};
use nautilus_common::messages::DataEvent;
use nautilus_core::time::get_atomic_clock_realtime;
use nautilus_model::{
    data::Data,
    enums::{BookAction, BookType, OrderSide},
    identifiers::InstrumentId,
    orderbook::OrderBook,
};
use parking_lot::Mutex;
use rstest::rstest;
use tokio_util::sync::CancellationToken;

use super::{DepthRecovery, DepthSideUpdates, StreamAction, process_market_depth_stream};
use crate::{
    data::{
        convert::IbPriceConverter,
        streams::tests::{
            disabled_monitor, instrument_id, notice, serve_data_lost, stream_context,
        },
    },
    stubs::{ChannelSubscription, currency_pair, depth_frame},
};

fn no_recovery() -> DepthRecovery {
    DepthRecovery::new(Duration::ZERO, || true)
}

fn bid_row() -> SubscriptionItem<MarketDepths> {
    SubscriptionItem::Data(MarketDepths::MarketDepth(MarketDepth {
        position: 0,
        operation: DepthOperation::Insert,
        side: DepthSide::Bid,
        price: 100.0,
        size: 5.0,
    }))
}

// Runs the requests of one depth subscription as `run_stream` does, without its delay, and
// returns when each one went out within `window`. `items` gives what the request at an index
// receives before it falls silent
async fn depth_request_times(
    recovery: &DepthRecovery,
    items: fn(usize) -> Vec<Result<SubscriptionItem<MarketDepths>, Error>>,
    window: Duration,
) -> Vec<Duration> {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let sender: super::EventSender<DataEvent> = sender.into();
    let lag_resubscribed = Mutex::new(None);
    let sequence = AtomicU64::default();
    let cancellation_token = CancellationToken::new();
    let started = tokio::time::Instant::now();
    let mut times = Vec::new();
    let requests = async {
        loop {
            let mut subscription = Box::pin(futures_util::StreamExt::chain(
                futures_util::stream::iter(items(times.len())),
                futures_util::stream::pending(),
            ));
            times.push(started.elapsed());
            let action = process_market_depth_stream(
                &mut subscription,
                instrument_id(),
                IbPriceConverter::new(2),
                0,
                &sender,
                get_atomic_clock_realtime(),
                &cancellation_token,
                disabled_monitor(),
                &lag_resubscribed,
                &sequence,
                recovery,
            )
            .await
            .unwrap();
            assert!(matches!(action, StreamAction::Resubscribe));
        }
    };

    tokio::select! {
        () = requests => {}
        never = recovery.run(instrument_id()) => match never {},
        () = tokio::time::sleep(window) => {}
    }

    times
}

#[rstest]
#[case::no_rows(|_| Vec::new(), 10, true, 15, &[0, 10])]
#[case::rows_on_the_first_request(|_| vec![Ok(bid_row())], 10, true, 300, &[0])]
#[case::rows_on_the_replacement(
    |request| if request == 0 { Vec::new() } else { vec![Ok(bid_row())] },
    10,
    true,
    300,
    &[0, 10]
)]
#[case::reset_before_rows(
    |_| vec![Ok(SubscriptionItem::Data(MarketDepths::Reset))],
    10,
    true,
    300,
    &[0]
)]
#[case::reopen_without_rows(
    |request| {
        if request == 0 {
            vec![Ok(bid_row()), Ok(SubscriptionItem::Gap(Gap::Reconnected))]
        } else {
            vec![Ok(bid_row())]
        }
    },
    10,
    true,
    300,
    &[0, 10]
)]
#[case::link_lost(|_| Vec::new(), 10, false, 300, &[0])]
#[case::disabled(|_| Vec::new(), 0, true, 300, &[0])]
#[tokio::test(start_paused = true)]
async fn test_depth_requests_without_rows(
    #[case] items: fn(usize) -> Vec<Result<SubscriptionItem<MarketDepths>, Error>>,
    #[case] timeout: u64,
    #[case] link_up: bool,
    #[case] window: u64,
    #[case] expected: &[u64],
) {
    let recovery = DepthRecovery::new(Duration::from_secs(timeout), move || link_up);

    let times = depth_request_times(&recovery, items, Duration::from_secs(window)).await;

    let expected: Vec<_> = expected.iter().copied().map(Duration::from_secs).collect();
    assert_eq!(times, expected);
}

// The replacement of a request that stays without rows is replaced in turn, once its own wait
// and the retry delay have passed
#[tokio::test(start_paused = true)]
async fn test_depth_requests_keep_going_without_rows() {
    let recovery = DepthRecovery::new(Duration::from_secs(10), || true);

    let times = depth_request_times(&recovery, |_| Vec::new(), Duration::from_secs(25)).await;

    assert_eq!(times, [0, 10, 20].map(Duration::from_secs));
}

// A request with no rows is cancelled and sent again, unless TWS reports its link to IB lost.
// Unsubscribing ends the retries with one cancel
#[rstest]
#[case::link_up(false, &[211, 210, 211])]
#[case::link_lost(true, &[211])]
#[tokio::test]
async fn test_depth_subscription_without_rows(#[case] link_lost: bool, #[case] expected: &[i32]) {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{accept_fake_tws, error_frame, frame_message_id, read_ib_frame};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, mut socket) = tokio::join!(
        ibapi::Client::connect(&address, 7),
        accept_fake_tws(&listener)
    );
    let client = Arc::new(client.unwrap());
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let mut context = stream_context(
        &client,
        sender,
        &cancellation_token,
        InstrumentId::from("EUR/USD.IDEALPRO"),
        IbPriceConverter::new(5),
        0,
    );
    context.stream_config.book_snapshot_timeout = Duration::from_secs(1);

    let task = tokio::spawn(super::handle_market_depth_subscription(
        context,
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        5,
        false,
        Arc::default(),
    ));
    let first = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&first), 210);

    if link_lost {
        let lost = error_frame(-1, 1100, "Connectivity between IB and TWS has been lost.");
        socket.write_all(&lost).await.unwrap();
    }

    // Past the first wait, the reopen delay, and short of the second wait's end
    let mut requests = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(2_500), async {
        loop {
            let frame = read_ib_frame(&mut socket).await.unwrap();
            requests.push(frame_message_id(&frame));
        }
    })
    .await;
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    while let Some(frame) = read_ib_frame(&mut socket).await {
        requests.push(frame_message_id(&frame));
    }

    assert_eq!(requests, expected);
}

// The wait for a replacement's rows starts when it is requested, after the reopen delay, which
// the 1 s wait does not exceed. A book keeps the highest sequence it applied, so the replacement
// continues the sequence of the request before it
#[tokio::test]
async fn test_depth_sequence_carries_over_to_replacement_request() {
    use tokio::io::AsyncWriteExt;

    use crate::stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_varint_value, read_ib_frame,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, mut socket) = tokio::join!(
        ibapi::Client::connect(&address, 7),
        accept_fake_tws(&listener)
    );
    let client = Arc::new(client.unwrap());
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let mut context = stream_context(
        &client,
        sender,
        &cancellation_token,
        InstrumentId::from("EUR/USD.IDEALPRO"),
        IbPriceConverter::new(5),
        0,
    );
    context.stream_config.book_snapshot_timeout = Duration::from_secs(1);

    let task = tokio::spawn(super::handle_market_depth_subscription(
        context,
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        5,
        false,
        Arc::default(),
    ));
    let mut deltas = Vec::new();

    // The request reopened after a 1101 gets no rows, so the adapter replaces it
    let server = async {
        let first = read_ib_frame(&mut socket).await.unwrap();
        let row = depth_frame(proto_varint_value(&first[5..]), 1, 1.0950, "1000000");
        socket.write_all(&row).await.unwrap();

        while deltas.len() < 2 {
            if let Some(DataEvent::Data(Data::BookDelta(delta))) = receiver.recv().await {
                deltas.push((delta.action, delta.sequence));
            }
        }

        for (code, message) in [
            (1100, "Connectivity between IB and TWS has been lost."),
            (
                1101,
                "Connectivity between IB and TWS has been restored- data lost.",
            ),
        ] {
            let notice = error_frame(-1, code, message);
            socket.write_all(&notice).await.unwrap();
        }

        let mut requests = 0;
        let replacement = loop {
            let frame = read_ib_frame(&mut socket).await.unwrap();
            requests += usize::from(frame_message_id(&frame) == 210);

            if requests == 2 {
                break frame;
            }
        };
        let row = depth_frame(proto_varint_value(&replacement[5..]), 1, 1.0960, "2000000");
        socket.write_all(&row).await.unwrap();

        while deltas.len() < 5 {
            if let Some(DataEvent::Data(Data::BookDelta(delta))) = receiver.recv().await {
                deltas.push((delta.action, delta.sequence));
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    assert_eq!(
        deltas,
        vec![
            (BookAction::Clear, 0),
            (BookAction::Add, 1),
            (BookAction::Clear, 2),
            (BookAction::Clear, 2),
            (BookAction::Add, 3),
        ]
    );
}

// After 1101 the depth stream cancels its request, requests the depth again, and clears the
// book before the new request's rows. A 1102 sends nothing
#[tokio::test]
async fn test_depth_stream_requests_again_after_data_lost() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(serve_data_lost(
        listener,
        210,
        |id| vec![depth_frame(id, 1, 1.0950, "1000000")],
        |id| vec![depth_frame(id, 1, 1.0960, "2000000")],
        done_rx,
    ));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();

    let task = tokio::spawn(super::handle_market_depth_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            InstrumentId::from("EUR/USD.IDEALPRO"),
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        5,
        false,
        Arc::default(),
    ));

    let deltas = tokio::time::timeout(Duration::from_secs(10), async {
        let mut deltas = Vec::new();
        while deltas.len() < 4 {
            if let Some(DataEvent::Data(Data::BookDelta(delta))) = receiver.recv().await {
                deltas.push((delta.action, delta.order.price.as_f64(), delta.sequence));
            }
        }
        deltas
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    done_tx.send(()).unwrap();
    let later_requests = server.await.unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    assert_eq!(
        deltas,
        vec![
            (BookAction::Clear, 0.0, 0),
            (BookAction::Add, 1.0950, 1),
            (BookAction::Clear, 0.0, 2),
            (BookAction::Add, 1.0960, 3),
        ]
    );
    assert_eq!(later_requests, vec![211, 210]);
}

#[rstest]
#[tokio::test]
async fn test_regression_depth_notice_overflow_repairs_pending_row_lag_once() {
    use futures_util::StreamExt;
    use ibapi::notices::NoticeEvent;
    use tokio::io::AsyncWriteExt;

    use crate::{
        common::resubscribing::{ResubscriptionItem, resubscribing_items},
        stubs::{
            accept_fake_tws, error_frame, frame_message_id, proto_varint_value, read_ib_frame,
        },
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, mut socket) = tokio::join!(
        ibapi::Client::connect(&address, 7),
        accept_fake_tws(&listener)
    );
    let client = client.unwrap();
    let opened = Mutex::new(None);
    let contract = ibapi::contracts::Contract::forex("EUR", "USD").build();
    let items = resubscribing_items(&client, &opened, || {
        client.market_depth(&contract, 5).subscribe()
    });
    let row_lag = ResubscriptionItem::from(Ok(SubscriptionItem::Gap(Gap::Lagged { skipped: 3 })));
    let mut items = futures_util::stream::iter([row_lag]).chain(items);
    let lag_resubscribed = Mutex::new(Some(tokio::time::Instant::now()));
    let sequence = AtomicU64::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sender = tx.into();
    let cancellation = CancellationToken::new();
    let recovery = no_recovery();
    let process = process_market_depth_stream(
        &mut items,
        InstrumentId::from("EUR/USD.IDEALPRO"),
        IbPriceConverter::new(5),
        0,
        &sender,
        get_atomic_clock_realtime(),
        &cancellation,
        disabled_monitor(),
        &lag_resubscribed,
        &sequence,
        &recovery,
    );
    tokio::pin!(process);

    let (first_id, mut actions) = tokio::select! {
        _ = &mut process => panic!("The depth processor ended before its initial row"),
        id = tokio::time::timeout(Duration::from_secs(5), async {
            let first = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&first), 210);
            let id = proto_varint_value(&first[5..]);
            socket.write_all(&depth_frame(id, 1, 1.095, "100")).await.unwrap();
            let mut actions = Vec::new();
            for _ in 0..2 {
                let Some(DataEvent::Data(Data::BookDelta(delta))) = rx.recv().await else {
                    panic!("Expected initial book clear and row");
                };
                actions.push((delta.action, delta.order.price.as_f64()));
            }
            (id, actions)
        }) => id.unwrap(),
    };
    let mut observer = client.notice_stream();
    let mut notices =
        error_frame(-1, 2104, "Market data farm connection is OK:usfarm").repeat(1_100);
    notices.extend(error_frame(-1, 2104, "Test notices sent"));
    socket.write_all(&notices).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = observer.next().await {
            if matches!(event, NoticeEvent::Notice(notice) if notice.message == "Test notices sent")
            {
                return;
            }
        }
        panic!("The notice stream closed before the overflow");
    })
    .await
    .unwrap();

    let requests = tokio::select! {
        _ = &mut process => panic!("The depth processor ended before its replacement row"),
        result = tokio::time::timeout(Duration::from_secs(5), async {
            let cancel = read_ib_frame(&mut socket).await.unwrap();
            let replacement = read_ib_frame(&mut socket).await.unwrap();
            let replacement_id = proto_varint_value(&replacement[5..]);
            assert_eq!(proto_varint_value(&cancel[5..]), first_id);
            assert_ne!(replacement_id, first_id);
            socket.write_all(&depth_frame(replacement_id, 1, 1.096, "200")).await.unwrap();
            while let Some(DataEvent::Data(Data::BookDelta(delta))) = rx.recv().await {
                actions.push((delta.action, delta.order.price.as_f64()));
                if delta.order.price.as_f64() == 1.096 {
                    break;
                }
            }
            [frame_message_id(&cancel), frame_message_id(&replacement)]
        }) => result.unwrap(),
    };

    tokio::time::pause();
    tokio::time::advance(super::DEPTH_LAG_RESUBSCRIBE_INTERVAL).await;
    assert!(
        futures_util::poll!(&mut process).is_pending(),
        "a second depth reopen was requested after the cooldown"
    );
    assert_eq!(requests, [211, 210]);
    assert_eq!(
        actions,
        [
            (BookAction::Clear, 0.0),
            (BookAction::Add, 1.095),
            (BookAction::Clear, 0.0),
            (BookAction::Add, 1.096),
        ]
    );
    cancellation.cancel();
    assert!(matches!(process.await.unwrap(), StreamAction::Stop));
}

#[rstest]
#[case::both_live(Some(0), Some(0), 5, None)]
#[case::ask_silent(Some(300), Some(0), 300, Some(OrderSide::Sell))]
#[case::bid_silent(Some(0), Some(300), 300, Some(OrderSide::Buy))]
#[case::both_quiet(Some(20), Some(300), 320, None)]
#[case::ask_silent_below_timeout(Some(299), Some(0), 299, None)]
#[case::ask_never_updated(Some(300), None, 300, None)]
fn test_depth_side_updates_stalled_side(
    #[case] bid_at: Option<u64>,
    #[case] ask_at: Option<u64>,
    #[case] now: u64,
    #[case] expected: Option<OrderSide>,
) {
    let origin = tokio::time::Instant::now();
    let at = |secs: u64| origin + Duration::from_secs(secs);
    let mut updates = DepthSideUpdates::default();
    if let Some(secs) = bid_at {
        updates.record(OrderSide::Buy, at(secs));
    }

    if let Some(secs) = ask_at {
        updates.record(OrderSide::Sell, at(secs));
    }

    assert_eq!(updates.stalled_side(at(now)), expected);
}

// The library's lag gap means depth rows were dropped, so the ladder and the engine book
// diverge: the stream asks to resubscribe, which clears the book and requests it again, at
// most once per interval, so a consumer that stays slow does not cycle requests
#[tokio::test]
async fn test_process_market_depth_stream_resubscribes_on_lag_gap() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let sender: super::EventSender<DataEvent> = sender.into();
    let lag_resubscribed = parking_lot::Mutex::new(None);
    let mut actions = Vec::new();

    // The second stream lags again within the interval, then ends
    for then_pending in [true, false] {
        let items = futures_util::stream::iter(vec![
            Ok::<_, Error>(SubscriptionItem::Data(MarketDepths::MarketDepth(
                MarketDepth {
                    position: 0,
                    operation: DepthOperation::Insert,
                    side: DepthSide::Bid,
                    price: 100.0,
                    size: 5.0,
                },
            ))),
            Ok(SubscriptionItem::Gap(Gap::Lagged { skipped: 3 })),
        ]);
        let mut subscription: super::Pin<Box<dyn super::Stream<Item = _> + Send>> = if then_pending
        {
            Box::pin(futures_util::StreamExt::chain(
                items,
                futures_util::stream::pending(),
            ))
        } else {
            Box::pin(items)
        };
        let action = tokio::time::timeout(
            Duration::from_secs(2),
            process_market_depth_stream(
                &mut subscription,
                instrument_id(),
                IbPriceConverter::new(2),
                0,
                &sender,
                get_atomic_clock_realtime(),
                &CancellationToken::new(),
                disabled_monitor(),
                &lag_resubscribed,
                &AtomicU64::default(),
                &no_recovery(),
            ),
        )
        .await
        .expect("the stream's processing must end")
        .unwrap();
        actions.push(matches!(action, StreamAction::Resubscribe));
    }

    assert_eq!(actions, vec![true, false]);
}

// A lag within the interval after a resubscribe leaves the book wrong, so the book is
// requested again once when the interval ends
#[tokio::test(start_paused = true)]
async fn test_process_market_depth_stream_resubscribes_after_lag_within_interval() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let sender: super::EventSender<DataEvent> = sender.into();
    let lag_resubscribed = parking_lot::Mutex::new(None);
    let mut outcomes = Vec::new();

    for _ in 0..2 {
        let started = tokio::time::Instant::now();
        let mut subscription = Box::pin(futures_util::StreamExt::chain(
            futures_util::stream::iter(vec![Ok::<_, Error>(SubscriptionItem::Gap(Gap::Lagged {
                skipped: 3,
            }))]),
            futures_util::stream::pending(),
        ));
        let action = tokio::time::timeout(
            Duration::from_secs(120),
            process_market_depth_stream(
                &mut subscription,
                instrument_id(),
                IbPriceConverter::new(2),
                0,
                &sender,
                get_atomic_clock_realtime(),
                &CancellationToken::new(),
                disabled_monitor(),
                &lag_resubscribed,
                &AtomicU64::default(),
                &no_recovery(),
            ),
        )
        .await
        .expect("the stream's processing must end")
        .unwrap();
        outcomes.push((
            matches!(action, StreamAction::Resubscribe),
            started.elapsed(),
        ));
    }

    assert_eq!(
        outcomes,
        vec![
            (true, Duration::ZERO),
            (true, super::DEPTH_LAG_RESUBSCRIBE_INTERVAL)
        ]
    );
}

#[tokio::test]
async fn test_process_market_depth_stream_emits_deltas_with_sequence() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    let cancellation_token = CancellationToken::new();
    let clock = get_atomic_clock_realtime();

    depth_sender
        .send(Ok(MarketDepths::MarketDepth(MarketDepth {
            position: 1,
            operation: DepthOperation::Insert,
            side: DepthSide::Bid,
            price: 100.0,
            size: 5.0,
        })))
        .unwrap();

    depth_sender
        .send(Ok(MarketDepths::MarketDepthL2(MarketDepthL2 {
            position: 2,
            market_maker: String::from("MM1"),
            operation: DepthOperation::Update,
            side: DepthSide::Ask,
            price: 101.0,
            size: 7.0,
            is_smart_depth: true,
        })))
        .unwrap();

    depth_sender
        .send(Ok(MarketDepths::MarketDepthL2(MarketDepthL2 {
            position: 2,
            market_maker: String::from("M1M"),
            operation: DepthOperation::Insert,
            side: DepthSide::Ask,
            price: 101.5,
            size: 8.0,
            is_smart_depth: true,
        })))
        .unwrap();

    drop(depth_sender);

    process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        clock,
        &cancellation_token,
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut deltas = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::BookDelta(delta)) => deltas.push((
                delta.action,
                delta.sequence,
                delta.order.side,
                delta.order.price.as_f64(),
                delta.order.size.as_f64(),
            )),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    // The insert at ask row 2 replaces the row, so its level moves from 101.0 to 101.5
    assert_eq!(
        deltas,
        vec![
            (BookAction::Clear, 0, None, 0.0, 0.0),
            (BookAction::Add, 1, Some(OrderSide::Buy), 100.0, 5.0),
            (BookAction::Add, 2, Some(OrderSide::Sell), 101.0, 7.0),
            (BookAction::Delete, 3, Some(OrderSide::Sell), 101.0, 0.0),
            (BookAction::Add, 4, Some(OrderSide::Sell), 101.5, 8.0),
        ]
    );
}

// EUR.USD depth rows from paper TWS: IB re-prices a row in place, here moving bid row 5 onto
// the price row 6 holds, then deletes row 6 with price 0
#[tokio::test]
async fn test_process_market_depth_stream_builds_book_from_rows() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    let cancellation_token = CancellationToken::new();
    let rows = [
        (
            DepthSide::Bid,
            DepthOperation::Insert,
            0,
            1.09391,
            1_000_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Insert,
            1,
            1.0939,
            8_500_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Insert,
            2,
            1.09389,
            8_500_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Insert,
            3,
            1.09388,
            3_000_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Insert,
            4,
            1.09387,
            2_000_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Insert,
            5,
            1.09386,
            1_000_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Insert,
            6,
            1.09385,
            1_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Insert,
            0,
            1.09392,
            1_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Insert,
            1,
            1.09393,
            3_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Insert,
            2,
            1.09394,
            5_500_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Insert,
            3,
            1.09395,
            3_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Insert,
            4,
            1.09396,
            4_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Insert,
            5,
            1.09397,
            2_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Insert,
            6,
            1.09398,
            1_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Update,
            1,
            1.09393,
            4_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Update,
            2,
            1.09394,
            4_500_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Update,
            3,
            1.09388,
            4_000_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Update,
            5,
            1.09385,
            1_000_000.0,
        ),
        (DepthSide::Bid, DepthOperation::Delete, 6, 0.0, 0.0),
        (
            DepthSide::Bid,
            DepthOperation::Update,
            0,
            1.09391,
            2_000_000.0,
        ),
        (
            DepthSide::Bid,
            DepthOperation::Update,
            2,
            1.09389,
            7_500_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Update,
            1,
            1.09393,
            3_000_000.0,
        ),
        (
            DepthSide::Ask,
            DepthOperation::Update,
            0,
            1.09393,
            1_000_000.0,
        ),
    ];

    for (side, operation, position, price, size) in rows {
        depth_sender
            .send(Ok(MarketDepths::MarketDepth(MarketDepth {
                position,
                operation,
                side,
                price,
                size,
            })))
            .unwrap();
    }
    drop(depth_sender);

    process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(5),
        0,
        &sender.clone().into(),
        get_atomic_clock_realtime(),
        &cancellation_token,
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut crossed = false;

    while let Ok(event) = receiver.try_recv() {
        let DataEvent::Data(Data::BookDelta(delta)) = event else {
            panic!("unexpected event: {event:?}");
        };
        book.apply_delta(&delta).unwrap();
        crossed |= book
            .best_bid_price()
            .zip(book.best_ask_price())
            .is_some_and(|(bid, ask)| bid >= ask);
    }

    let bids: Vec<_> = book
        .bids(None)
        .map(|level| (level.price.value.as_f64(), level.size()))
        .collect();
    let asks: Vec<_> = book
        .asks(None)
        .map(|level| (level.price.value.as_f64(), level.size()))
        .collect();
    assert!(!crossed);
    assert_eq!(
        bids,
        vec![
            (1.09391, 2_000_000.0),
            (1.0939, 8_500_000.0),
            (1.09389, 7_500_000.0),
            (1.09388, 4_000_000.0),
            (1.09387, 2_000_000.0),
            (1.09385, 1_000_000.0),
        ]
    );
    // Ask rows 0 and 1 share 1.09393, so that level holds both sizes
    assert_eq!(
        asks,
        vec![
            (1.09393, 4_000_000.0),
            (1.09394, 4_500_000.0),
            (1.09395, 3_000_000.0),
            (1.09396, 4_000_000.0),
            (1.09397, 2_000_000.0),
            (1.09398, 1_000_000.0),
        ]
    );
}

// IB can remove a level with an insert or update of size 0, and a size that is negative or not
// finite holds no information about the level
#[tokio::test]
async fn test_process_market_depth_stream_takes_zero_size_rows_as_removals() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    let cancellation_token = CancellationToken::new();
    let bid_rows = [
        (DepthOperation::Insert, 0, 100.00, 5.0),
        (DepthOperation::Insert, 1, 99.99, 7.0),
        (DepthOperation::Insert, 2, 99.98, 3.0),
        (DepthOperation::Update, 1, 99.99, 0.0),
        (DepthOperation::Insert, 3, 99.97, 0.0),
        (DepthOperation::Update, 0, 100.00, -1.0),
        (DepthOperation::Update, 0, 100.00, f64::NAN),
        (DepthOperation::Insert, 4, 99.96, f64::INFINITY),
        // Below one unit at size precision 0
        (DepthOperation::Update, 2, 99.98, 0.4),
        // A delete takes no size
        (DepthOperation::Delete, 4, 0.0, -1.0),
    ];

    for (operation, position, price, size) in bid_rows {
        depth_sender
            .send(Ok(MarketDepths::MarketDepth(MarketDepth {
                position,
                operation,
                side: DepthSide::Bid,
                price,
                size,
            })))
            .unwrap();
    }

    for (operation, size) in [
        (DepthOperation::Insert, 4.0),
        (DepthOperation::Update, -2.0),
        (DepthOperation::Update, 0.0),
    ] {
        depth_sender
            .send(Ok(MarketDepths::MarketDepthL2(MarketDepthL2 {
                position: 0,
                market_maker: String::from("MM1"),
                operation,
                side: DepthSide::Ask,
                price: 100.01,
                size,
                is_smart_depth: true,
            })))
            .unwrap();
    }
    drop(depth_sender);

    process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        get_atomic_clock_realtime(),
        &cancellation_token,
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut deltas = Vec::new();
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    while let Ok(event) = receiver.try_recv() {
        let DataEvent::Data(Data::BookDelta(delta)) = event else {
            panic!("unexpected event: {event:?}");
        };
        book.apply_delta(&delta).unwrap();

        if delta.action != BookAction::Clear {
            deltas.push((
                delta.action,
                delta.order.side,
                delta.order.price.as_f64(),
                delta.order.size.as_f64(),
            ));
        }
    }

    assert_eq!(
        deltas,
        vec![
            (BookAction::Add, Some(OrderSide::Buy), 100.00, 5.0),
            (BookAction::Add, Some(OrderSide::Buy), 99.99, 7.0),
            (BookAction::Add, Some(OrderSide::Buy), 99.98, 3.0),
            (BookAction::Delete, Some(OrderSide::Buy), 99.99, 0.0),
            (BookAction::Delete, Some(OrderSide::Buy), 99.98, 0.0),
            (BookAction::Add, Some(OrderSide::Sell), 100.01, 4.0),
            (BookAction::Delete, Some(OrderSide::Sell), 100.01, 0.0),
        ]
    );
    let bids: Vec<_> = book
        .bids(None)
        .map(|level| (level.price.value.as_f64(), level.size()))
        .collect();
    assert_eq!(bids, vec![(100.00, 5.0)]);
    assert!(book.asks(None).next().is_none());
}

// EUR.USD bid rows from a 10-row paper TWS recording: IB moves levels by re-pricing rows, adds
// a row only at the end and removes the last rows in ascending position order, so a row keeps
// its position; shifting rows on a delete would remove row 8 for the delete of row 7
#[tokio::test]
async fn test_process_market_depth_stream_keeps_row_positions_on_tail_deletes() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    let cancellation_token = CancellationToken::new();
    let rows = [
        (DepthOperation::Insert, 0, 1.09419, 2_000_000.0),
        (DepthOperation::Insert, 1, 1.09418, 2_000_000.0),
        (DepthOperation::Insert, 2, 1.09417, 5_000_000.0),
        (DepthOperation::Insert, 3, 1.09416, 3_000_000.0),
        (DepthOperation::Insert, 4, 1.09414, 6_500_000.0),
        (DepthOperation::Insert, 5, 1.09413, 1_000_000.0),
        (DepthOperation::Insert, 6, 1.09412, 6_000_000.0),
        (DepthOperation::Update, 3, 1.09416, 4_000_000.0),
        (DepthOperation::Update, 2, 1.09417, 4_000_000.0),
        (DepthOperation::Update, 4, 1.09414, 7_500_000.0),
        (DepthOperation::Update, 0, 1.0942, 2_000_000.0),
        (DepthOperation::Update, 1, 1.09419, 2_000_000.0),
        (DepthOperation::Update, 2, 1.09418, 2_000_000.0),
        (DepthOperation::Update, 3, 1.09417, 4_000_000.0),
        (DepthOperation::Update, 4, 1.09416, 4_000_000.0),
        (DepthOperation::Update, 5, 1.09414, 7_500_000.0),
        (DepthOperation::Update, 6, 1.09413, 1_000_000.0),
        (DepthOperation::Insert, 7, 1.09412, 6_000_000.0),
        (DepthOperation::Update, 0, 1.09418, 2_000_000.0),
        (DepthOperation::Update, 1, 1.09417, 4_000_000.0),
        (DepthOperation::Update, 2, 1.09416, 4_000_000.0),
        (DepthOperation::Update, 3, 1.09414, 7_500_000.0),
        (DepthOperation::Update, 4, 1.09413, 1_000_000.0),
        (DepthOperation::Update, 5, 1.09412, 6_000_000.0),
        (DepthOperation::Delete, 6, 0.0, 0.0),
        (DepthOperation::Delete, 7, 0.0, 0.0),
    ];

    for (operation, position, price, size) in rows {
        depth_sender
            .send(Ok(MarketDepths::MarketDepth(MarketDepth {
                position,
                operation,
                side: DepthSide::Bid,
                price,
                size,
            })))
            .unwrap();
    }
    drop(depth_sender);

    process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(5),
        0,
        &sender.clone().into(),
        get_atomic_clock_realtime(),
        &cancellation_token,
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    while let Ok(event) = receiver.try_recv() {
        let DataEvent::Data(Data::BookDelta(delta)) = event else {
            panic!("unexpected event: {event:?}");
        };
        book.apply_delta(&delta).unwrap();
    }

    let bids: Vec<_> = book
        .bids(None)
        .map(|level| (level.price.value.as_f64(), level.size()))
        .collect();
    assert_eq!(
        bids,
        vec![
            (1.09418, 2_000_000.0),
            (1.09417, 4_000_000.0),
            (1.09416, 4_000_000.0),
            (1.09414, 7_500_000.0),
            (1.09413, 1_000_000.0),
            (1.09412, 6_000_000.0),
        ]
    );
}

// IDEALPRO depth reports EUR.USD in steps finer than its 0.00005 order tick: levels round as
// quotes do, a bid down and an ask up, and rows meeting at one rounded price add up
#[tokio::test]
async fn test_process_market_depth_stream_rounds_fx_levels_as_quotes() {
    let instrument = currency_pair("EUR", "USD", 5, "0.00005");
    let instrument_id = InstrumentId::from("EUR/USD.IDEALPRO");
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    let cancellation_token = CancellationToken::new();
    let rows = [
        (DepthSide::Bid, 0, 1.09394, 1_000_000.0),
        (DepthSide::Bid, 1, 1.09391, 2_000_000.0),
        (DepthSide::Bid, 2, 1.09389, 3_000_000.0),
        (DepthSide::Ask, 0, 1.09396, 4_000_000.0),
        (DepthSide::Ask, 1, 1.09399, 5_000_000.0),
    ];

    for (side, position, price, size) in rows {
        depth_sender
            .send(Ok(MarketDepths::MarketDepth(MarketDepth {
                position,
                operation: DepthOperation::Insert,
                side,
                price,
                size,
            })))
            .unwrap();
    }
    drop(depth_sender);

    process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::for_instrument(&instrument, 1),
        0,
        &sender.clone().into(),
        get_atomic_clock_realtime(),
        &cancellation_token,
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    while let Ok(event) = receiver.try_recv() {
        let DataEvent::Data(Data::BookDelta(delta)) = event else {
            panic!("unexpected event: {event:?}");
        };
        book.apply_delta(&delta).unwrap();
    }

    let bids: Vec<_> = book
        .bids(None)
        .map(|level| (level.price.value.to_string(), level.size()))
        .collect();
    let asks: Vec<_> = book
        .asks(None)
        .map(|level| (level.price.value.to_string(), level.size()))
        .collect();
    assert_eq!(
        bids,
        vec![
            ("1.09390".to_string(), 3_000_000.0),
            ("1.09385".to_string(), 3_000_000.0),
        ]
    );
    assert_eq!(asks, vec![("1.09400".to_string(), 9_000_000.0)]);
}

// An L1_MBP subscription requests one row per side, which IB re-prices and deletes in place
#[tokio::test]
async fn test_process_market_depth_stream_builds_top_of_book_from_first_row() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    let cancellation_token = CancellationToken::new();
    let rows = [
        (DepthSide::Bid, DepthOperation::Insert, 1.09390, 1_000_000.0),
        (DepthSide::Ask, DepthOperation::Insert, 1.09393, 2_000_000.0),
        (DepthSide::Bid, DepthOperation::Update, 1.09391, 3_000_000.0),
        (DepthSide::Ask, DepthOperation::Update, 1.09393, 4_000_000.0),
        (DepthSide::Bid, DepthOperation::Update, 1.09389, 5_000_000.0),
        (DepthSide::Ask, DepthOperation::Delete, 0.0, 0.0),
    ];

    for (side, operation, price, size) in rows {
        depth_sender
            .send(Ok(MarketDepths::MarketDepth(MarketDepth {
                position: 0,
                operation,
                side,
                price,
                size,
            })))
            .unwrap();
    }
    drop(depth_sender);

    process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(5),
        0,
        &sender.clone().into(),
        get_atomic_clock_realtime(),
        &cancellation_token,
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut book = OrderBook::new(instrument_id, BookType::L1_MBP);

    while let Ok(event) = receiver.try_recv() {
        let DataEvent::Data(Data::BookDelta(delta)) = event else {
            panic!("unexpected event: {event:?}");
        };
        book.apply_delta(&delta).unwrap();
    }

    let bids: Vec<_> = book
        .bids(None)
        .map(|level| (level.price.value.as_f64(), level.size()))
        .collect();
    assert_eq!(bids, vec![(1.09389, 5_000_000.0)]);
    assert_eq!(book.asks(None).count(), 0);
}

// The stream reopens after a reconnect or a 1101 and sends the whole book again
#[rstest]
#[case::reconnect(Ok(SubscriptionItem::Gap(Gap::Reconnected)))]
#[case::data_lost(Ok(SubscriptionItem::Notice(notice(1101, "data lost"))))]
#[tokio::test]
async fn test_process_market_depth_stream_clears_before_reopened_deltas(
    #[case] reopen: Result<SubscriptionItem<MarketDepths>, Error>,
) {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let bid = |price: f64| {
        Ok(SubscriptionItem::Data(MarketDepths::MarketDepth(
            MarketDepth {
                position: 0,
                operation: DepthOperation::Insert,
                side: DepthSide::Bid,
                price,
                size: 5.0,
            },
        )))
    };
    let mut subscription = futures_util::stream::iter(vec![bid(100.0), reopen, bid(101.0)]);

    let action = process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.into(),
        get_atomic_clock_realtime(),
        &CancellationToken::new(),
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut deltas = Vec::new();
    while let Ok(DataEvent::Data(Data::BookDelta(delta))) = receiver.try_recv() {
        deltas.push((delta.action, delta.sequence, delta.order.price.as_f64()));
    }
    assert!(matches!(action, StreamAction::Ended));
    assert_eq!(
        deltas,
        vec![
            (BookAction::Clear, 0, 0.0),
            (BookAction::Add, 1, 100.0),
            (BookAction::Clear, 2, 0.0),
            (BookAction::Add, 3, 101.0),
        ]
    );
}

#[tokio::test]
async fn test_process_market_depth_stream_clears_book_on_reset() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let clock = get_atomic_clock_realtime();
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    depth_sender
        .send(Ok(MarketDepths::MarketDepth(MarketDepth {
            position: 1,
            operation: DepthOperation::Insert,
            side: DepthSide::Bid,
            price: 100.0,
            size: 5.0,
        })))
        .unwrap();

    depth_sender.send(Ok(MarketDepths::Reset)).unwrap();
    depth_sender
        .send(Ok(MarketDepths::MarketDepth(MarketDepth {
            position: 1,
            operation: DepthOperation::Insert,
            side: DepthSide::Bid,
            price: 101.0,
            size: 6.0,
        })))
        .unwrap();

    drop(depth_sender);

    let action = process_market_depth_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        clock,
        &cancellation_token,
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();
    assert!(matches!(action, StreamAction::Ended));

    let mut deltas = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::BookDelta(delta)) => deltas.push(delta),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    let observed: Vec<_> = deltas
        .iter()
        .map(|delta| (delta.action, delta.sequence, delta.order.price.as_f64()))
        .collect();
    assert_eq!(
        observed,
        vec![
            (BookAction::Clear, 0, 0.0),
            (BookAction::Add, 1, 100.0),
            (BookAction::Clear, 2, 0.0),
            (BookAction::Add, 3, 101.0),
        ]
    );
}

// IB stops sending one side while the other keeps updating: the depth is requested again, and
// the new request's clear and rows continue the sequence, so the engine book takes them in order
#[tokio::test(start_paused = true)]
async fn test_process_market_depth_stream_resubscribes_after_one_side_stalls() {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let sender: super::EventSender<DataEvent> = sender.into();
    let lag_resubscribed = Mutex::new(None);
    let sequence = AtomicU64::default();
    let cancellation = CancellationToken::new();
    let row = |side, operation, price| {
        Ok(MarketDepths::MarketDepth(MarketDepth {
            position: 0,
            operation,
            side,
            price,
            size: 5.0,
        }))
    };
    let (depth_sender, depth_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(depth_receiver);
    depth_sender
        .send(row(DepthSide::Ask, DepthOperation::Insert, 101.0))
        .unwrap();
    depth_sender
        .send(row(DepthSide::Bid, DepthOperation::Insert, 100.0))
        .unwrap();
    let bids_keep_updating = async {
        for price in [99.0, 100.0].into_iter().cycle().take(200) {
            tokio::time::sleep(Duration::from_secs(5)).await;
            depth_sender
                .send(row(DepthSide::Bid, DepthOperation::Update, price))
                .unwrap();
        }
    };
    let started = tokio::time::Instant::now();

    let recovery = no_recovery();
    let action = tokio::select! {
        action = process_market_depth_stream(
            &mut subscription,
            instrument_id(),
            IbPriceConverter::new(2),
            0,
            &sender,
            get_atomic_clock_realtime(),
            &cancellation,
            disabled_monitor(),
            &lag_resubscribed,
            &sequence,
            &recovery,
        ) => action.unwrap(),
        () = bids_keep_updating => panic!("The stalled ask side did not end the stream"),
    };
    let stalled_after = started.elapsed();

    let (replacement_sender, replacement_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut replacement = ChannelSubscription::new(replacement_receiver);
    replacement_sender
        .send(row(DepthSide::Bid, DepthOperation::Insert, 102.0))
        .unwrap();
    drop(replacement_sender);
    process_market_depth_stream(
        &mut replacement,
        instrument_id(),
        IbPriceConverter::new(2),
        0,
        &sender,
        get_atomic_clock_realtime(),
        &cancellation,
        disabled_monitor(),
        &lag_resubscribed,
        &sequence,
        &no_recovery(),
    )
    .await
    .unwrap();

    let mut book = OrderBook::new(instrument_id(), BookType::L2_MBP);
    let mut sequences = Vec::new();

    while let Ok(DataEvent::Data(Data::BookDelta(delta))) = receiver.try_recv() {
        sequences.push(delta.sequence);
        book.apply_delta(&delta).unwrap();
    }

    assert!(matches!(action, StreamAction::Resubscribe));
    assert_eq!(stalled_after, super::DEPTH_SIDE_STALL_TIMEOUT);
    assert_eq!(
        book.best_bid_price().map(|price| price.as_f64()),
        Some(102.0)
    );
    assert_eq!(book.best_ask_price(), None);
    assert!(sequences.is_sorted(), "{sequences:?}");
}

struct NoticeCapture(Mutex<Vec<(log::Level, String)>>);

impl log::Log for NoticeCapture {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        let message = record.args().to_string();
        if self.enabled(record.metadata()) && message.starts_with("IB market depth notice") {
            self.0.lock().push((record.level(), message));
        }
    }

    fn flush(&self) {}
}

static NOTICES: NoticeCapture = NoticeCapture(Mutex::new(Vec::new()));

// A notice can explain why a side stops, so it is logged with its code at the default level
#[tokio::test]
async fn test_process_market_depth_stream_logs_notices_with_their_code() {
    log::set_logger(&NOTICES).expect("no other test installs a logger");
    log::set_max_level(log::LevelFilter::Info);
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let mut subscription =
        futures_util::stream::iter([Ok::<_, Error>(SubscriptionItem::<MarketDepths>::Notice(
            notice(2152, "Exchanges - Depth: ISLAND"),
        ))]);

    process_market_depth_stream(
        &mut subscription,
        instrument_id(),
        IbPriceConverter::new(2),
        0,
        &sender.into(),
        get_atomic_clock_realtime(),
        &CancellationToken::new(),
        disabled_monitor(),
        &Mutex::default(),
        &AtomicU64::default(),
        &no_recovery(),
    )
    .await
    .unwrap();

    assert_eq!(
        *NOTICES.0.lock(),
        [(
            log::Level::Info,
            format!(
                "IB market depth notice for {}: 2152 - Exchanges - Depth: ISLAND",
                instrument_id()
            )
        )]
    );
}
