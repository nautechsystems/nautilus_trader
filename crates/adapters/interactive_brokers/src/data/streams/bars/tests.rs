// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

use std::{sync::Arc, time::Duration};

use futures_util::{StreamExt, poll, stream};
use ibapi::{
    market_data::{
        historical::{
            BarSize, HistoricalDataFrame, HistoricalPacer, ToDuration,
            WhatToShow as HistoricalWhatToShow,
        },
        realtime::{Bar as RealtimeBar, WhatToShow as RealtimeWhatToShow},
    },
    notices::LIVE_UPDATES_DISCONNECTED_CODE,
    subscriptions::{Gap, SubscriptionItem},
};
use nautilus_common::messages::DataEvent;
use nautilus_core::{
    UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_model::{
    data::{Bar, BarType, Data},
    types::{Price, Quantity},
};
use rstest::rstest;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use super::{ClientId, StreamAction, StreamConfig, StreamContext, process_realtime_bar_stream};
use crate::{
    data::{
        convert::IbPriceConverter,
        streams::tests::{disabled_monitor, notice, stream_context},
    },
    stubs::{
        ChannelSubscription, WARNINGS, accept_fake_tws, error_frame, frame_message_id,
        historical_batch_frames, historical_update_frame, proto_varint_value, read_ib_frame,
    },
};

fn minute_bar_type() -> BarType {
    BarType::from("SPX.CBOE-1-MINUTE-LAST-EXTERNAL")
}

// A bar size IB does not serve ends the subscription with its error and sends no request; a
// retried subscription would still be waiting out its first retry delay
#[tokio::test]
async fn test_historical_bars_subscription_fails_on_unsupported_bar_size() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut socket = accept_fake_tws(&listener).await;
        let mut requests = Vec::new();
        while let Some(frame) = read_ib_frame(&mut socket).await {
            requests.push(frame_message_id(&frame));
        }
        requests
    });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let bar_type = BarType::from("AAPL.NASDAQ-6-MINUTE-LAST-EXTERNAL");

    let result = tokio::time::timeout(
        Duration::from_millis(500),
        super::handle_historical_bars_subscription(
            stream_context(
                &client,
                sender,
                &CancellationToken::new(),
                bar_type.instrument_id(),
                IbPriceConverter::new(2),
                0,
            ),
            ibapi::contracts::Contract::stock("AAPL").build(),
            bar_type,
            HistoricalWhatToShow::Trades,
            false,
            None,
            false,
        ),
    )
    .await;
    client.disconnect().await;

    assert_eq!(
        result.unwrap().unwrap_err().to_string(),
        "Unsupported bar aggregation/step combination: Minute/6"
    );
    assert_eq!(server.await.unwrap(), Vec::<i32>::new());
}

// Replays the outage sequence paper TWS sent a keepUpToDate bars request: the HMDS farm
// breaks and the request ends with 10182, then the farm reports OK. Returns the message IDs
// of the requests the client sent after the 10182 while the farm was broken, and after the
// farm OK.
async fn serve_bars_outage(
    listener: tokio::net::TcpListener,
    first_open: i64,
    done: tokio::sync::oneshot::Receiver<()>,
) -> (Vec<i32>, Vec<i32>) {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), 220);
    let first_id = proto_varint_value(&request[5..]);
    for frame in historical_batch_frames(first_id, &[(first_open, 1.1), (first_open + 60, 1.2)]) {
        socket.write_all(&frame).await.unwrap();
    }
    socket
        .write_all(&error_frame(
            -1,
            2105,
            "HMDS data farm connection is broken:cashhmds",
        ))
        .await
        .unwrap();
    socket
        .write_all(&error_frame(
            first_id,
            10182,
            "Failed to request live updates (disconnected).",
        ))
        .await
        .unwrap();

    let mut broken = Vec::new();
    let wait = tokio::time::sleep(Duration::from_millis(500));
    tokio::pin!(wait);

    loop {
        tokio::select! {
            () = &mut wait => break,
            frame = read_ib_frame(&mut socket) => broken.push(frame_message_id(&frame.unwrap())),
        }
    }
    socket
        .write_all(&error_frame(
            -1,
            2106,
            "HMDS data farm connection is OK:cashhmds",
        ))
        .await
        .unwrap();
    let mut later = Vec::new();
    let request = loop {
        let frame = read_ib_frame(&mut socket).await.unwrap();
        later.push(frame_message_id(&frame));
        if frame_message_id(&frame) == 220 {
            break frame;
        }
    };
    let second_id = proto_varint_value(&request[5..]);

    for frame in historical_batch_frames(
        second_id,
        &[
            (first_open, 1.1),
            (first_open + 60, 1.25),
            (first_open + 120, 1.3),
        ],
    ) {
        socket.write_all(&frame).await.unwrap();
    }

    // Requests until the test ends, such as the cancel when the stream stops
    let mut done = done;

    loop {
        tokio::select! {
            _ = &mut done => return (broken, later),
            frame = read_ib_frame(&mut socket) => match frame {
                Some(frame) => later.push(frame_message_id(&frame)),
                None => {
                    let _ = done.await;
                    return (broken, later);
                }
            },
        }
    }
}

// Unix seconds of the 5-second bar that closed before the current one
fn last_closed_five_second_bar() -> i64 {
    let now_secs = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000_000;
    (now_secs - now_secs % 5) as i64 - 10
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarsGap {
    // The socket drops and the client reconnects
    TransportDrop,
    // The HMDS farm breaks with 10182, then reports OK
    FarmOutage,
    // A 2106 and the 10182 in one write: the library counts the farm back and reopens as soon as
    // it reads the 10182
    FarmOkWith10182,
}

// Serves a keepUpToDate 5-second bars request whose forming bar, opened at `forming_open`,
// outlives its grace in `gap`. With `notice_late` the gap shows only after the grace, as
// after an internet cut that leaves the socket up, and the replay also carries the bar after
// it, 1.3. The reopened request replays the forming bar's final, `replayed_final`, and opens
// a current bar. Returns the message IDs of the requests the client sent on the reopened
// request's connection before it, and after it.
async fn serve_bars_gap(
    listener: tokio::net::TcpListener,
    forming_open: i64,
    gap: BarsGap,
    notice_late: bool,
    replayed_final: f64,
    first_bar: tokio::sync::oneshot::Receiver<()>,
    done: tokio::sync::oneshot::Receiver<()>,
) -> (Vec<i32>, Vec<i32>) {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), 220);
    let first_id = proto_varint_value(&request[5..]);
    for frame in historical_batch_frames(first_id, &[(forming_open - 5, 1.1), (forming_open, 1.2)])
    {
        socket.write_all(&frame).await.unwrap();
    }
    // The clone that reads 10182 only receives frames sent after it is installed
    first_bar.await.unwrap();

    // Past the forming bar's close and its 10 s grace
    let grace_end_ns = (forming_open as u64 + 5 + 11) * 1_000_000_000;
    let past_grace = || async {
        let now_ns = get_atomic_clock_realtime().get_time_ns().as_u64();
        tokio::time::sleep(Duration::from_nanos(grace_end_ns.saturating_sub(now_ns))).await;
    };

    if notice_late {
        past_grace().await;
    }
    let mut socket = if gap == BarsGap::TransportDrop {
        drop(socket);

        if !notice_late {
            past_grace().await;
        }
        accept_fake_tws(&listener).await
    } else if gap == BarsGap::FarmOkWith10182 {
        let frames = [
            error_frame(-1, 2106, "HMDS data farm connection is OK:cashhmds"),
            error_frame(
                first_id,
                10182,
                "Failed to request live updates (disconnected).",
            ),
        ];
        socket.write_all(&frames.concat()).await.unwrap();
        socket
    } else {
        socket
            .write_all(&error_frame(
                -1,
                2105,
                "HMDS data farm connection is broken:cashhmds",
            ))
            .await
            .unwrap();
        socket
            .write_all(&error_frame(
                first_id,
                10182,
                "Failed to request live updates (disconnected).",
            ))
            .await
            .unwrap();

        if !notice_late {
            past_grace().await;
        }
        socket
            .write_all(&error_frame(
                -1,
                2106,
                "HMDS data farm connection is OK:cashhmds",
            ))
            .await
            .unwrap();
        socket
    };
    // Reads up to the reopen's bars request
    let mut before = Vec::new();
    let request = loop {
        let frame = read_ib_frame(&mut socket).await.unwrap();
        if frame_message_id(&frame) == 220 {
            break frame;
        }
        before.push(frame_message_id(&frame));
    };
    let second_id = proto_varint_value(&request[5..]);
    let current_open = last_closed_five_second_bar() + 10;
    let mut replay = vec![(forming_open - 5, 1.1), (forming_open, replayed_final)];
    if notice_late {
        replay.push((forming_open + 5, 1.3));
    }
    replay.push((current_open, 1.4));
    for frame in historical_batch_frames(second_id, &replay) {
        socket.write_all(&frame).await.unwrap();
    }

    let mut later = Vec::new();
    let mut done = done;

    loop {
        tokio::select! {
            _ = &mut done => return (before, later),
            frame = read_ib_frame(&mut socket) => match frame {
                Some(frame) => later.push(frame_message_id(&frame)),
                None => {
                    let _ = done.await;
                    return (before, later);
                }
            },
        }
    }
}

// The HMDS farm breaking ends a keepUpToDate bars request with 10182. The stream reopens it
// once, after the farm reports OK, from the last sent bar, cancelling the ended request just
// before: the replay drops the bar before it, sends that bar again with its replayed values,
// then the bar after it
#[tokio::test]
async fn test_historical_bars_reopen_after_10182_from_last_sent_bar() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let now_secs = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000_000;
    let first_open = (now_secs - now_secs % 60) as i64;
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_bars_outage(listener, first_open, done_rx));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let bar_type = BarType::from("EUR/USD.IDEALPRO-1-MINUTE-MID-EXTERNAL");

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            bar_type.instrument_id(),
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        bar_type,
        ibapi::market_data::historical::WhatToShow::MidPoint,
        false,
        Some(UnixNanos::from(first_open as u64 * 1_000_000_000)),
        true,
    ));

    let closes = tokio::time::timeout(Duration::from_secs(10), async {
        let mut closes = Vec::new();
        while closes.len() < 4 {
            if let Some(DataEvent::Data(Data::Bar(bar))) = receiver.recv().await {
                closes.push(bar.close.as_f64());
            }
        }
        closes
    })
    .await
    .unwrap();
    // Give a second reopen time to show before the stream stops
    tokio::time::sleep(Duration::from_millis(300)).await;
    done_tx.send(()).unwrap();
    let (requests_while_broken, requests_after_ok) = server.await.unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    assert_eq!(closes, vec![1.1, 1.2, 1.25, 1.3]);
    assert_eq!(requests_while_broken, Vec::<i32>::new());
    assert_eq!(requests_after_ok, vec![225, 220]);
}

// What the fake TWS sends on the first bars request; bars open whole minutes from the current one
enum BarsStep {
    Notice(i32),
    Batch(&'static [(i64, f64)]),
    Update(i64, f64),
    // A 10182 that ends the request the step is sent on
    Interrupt,
    // Long enough for the stream to act on what it has read
    Wait,
}

async fn send_bars_step(
    socket: &mut tokio::net::TcpStream,
    step: &BarsStep,
    request_id: i32,
    minute: i64,
) {
    let frames = match step {
        BarsStep::Notice(code) => {
            let message = match code {
                2105 => "HMDS data farm connection is broken:cashhmds",
                2106 => "HMDS data farm connection is OK:cashhmds",
                _ => "Connectivity between IBKR and Trader Workstation changed",
            };
            vec![error_frame(-1, *code, message)]
        }
        BarsStep::Batch(bars) => {
            let bars: Vec<_> = bars
                .iter()
                .map(|(offset, close)| (minute + offset * 60, *close))
                .collect();
            historical_batch_frames(request_id, &bars)
        }
        BarsStep::Update(offset, close) => vec![historical_update_frame(
            request_id,
            minute + offset * 60,
            *close,
        )],
        BarsStep::Interrupt => vec![error_frame(
            request_id,
            10182,
            "Failed to request live updates (disconnected).",
        )],
        BarsStep::Wait => Vec::new(),
    };

    for frame in frames {
        socket.write_all(&frame).await.unwrap();
    }
}

// Sends `steps` on the open bars request, and `replay` on one the client sends after them.
// Returns the message IDs of the requests the client sent while the steps ran, and after them
async fn serve_bars_link_outage(
    mut socket: tokio::net::TcpStream,
    steps: &'static [BarsStep],
    replay: &'static [(i64, f64)],
    minute: i64,
    requested: Arc<tokio::sync::Notify>,
    mut done: tokio::sync::oneshot::Receiver<()>,
) -> (Vec<i32>, Vec<i32>) {
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), 220);
    let mut request_id = proto_varint_value(&request[5..]);
    let mut during = Vec::new();

    for step in steps {
        send_bars_step(&mut socket, step, request_id, minute).await;

        if matches!(step, BarsStep::Wait) {
            let wait = tokio::time::sleep(Duration::from_millis(1500));
            tokio::pin!(wait);

            loop {
                tokio::select! {
                    () = &mut wait => break,
                    frame = read_ib_frame(&mut socket) => {
                        let frame = frame.unwrap();
                        during.push(frame_message_id(&frame));

                        if frame_message_id(&frame) == 220 {
                            request_id = proto_varint_value(&frame[5..]);
                        }
                    }
                }
            }
        }
    }

    let mut after = Vec::new();

    loop {
        tokio::select! {
            _ = &mut done => return (during, after),
            frame = read_ib_frame(&mut socket) => {
                let frame = frame.unwrap();
                after.push(frame_message_id(&frame));

                if frame_message_id(&frame) == 220 {
                    let id = proto_varint_value(&frame[5..]);
                    send_bars_step(&mut socket, &BarsStep::Batch(replay), id, minute).await;
                    requested.notify_one();
                }
            }
        }
    }
}

// Runs a minute bars subscription against the steps and returns the closes of the bars published,
// with the requests sent while the steps ran and after them
async fn run_bars_link_outage(
    steps: &'static [BarsStep],
    replay: &'static [(i64, f64)],
    handle_revised_bars: bool,
    broken_at_open: bool,
    published: usize,
    reopens: bool,
) -> (Vec<f64>, Vec<i32>, Vec<i32>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let now_secs = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000_000;
    let minute = (now_secs - now_secs % 60) as i64;
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let requested = Arc::new(tokio::sync::Notify::new());
    let replayed = Arc::clone(&requested);

    let server = tokio::spawn(async move {
        let mut socket = accept_fake_tws(&listener).await;

        if broken_at_open {
            send_bars_step(&mut socket, &BarsStep::Notice(2105), 0, minute).await;
        }

        serve_bars_link_outage(socket, steps, replay, minute, replayed, done_rx).await
    });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );

    if broken_at_open {
        tokio::time::timeout(Duration::from_secs(5), async {
            while client.link_state().farms.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let bar_type = BarType::from("EUR/USD.IDEALPRO-1-MINUTE-MID-EXTERNAL");

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            bar_type.instrument_id(),
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        bar_type,
        ibapi::market_data::historical::WhatToShow::MidPoint,
        false,
        Some(UnixNanos::from((minute - 600) as u64 * 1_000_000_000)),
        handle_revised_bars,
    ));

    let mut closes = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while closes.len() < published {
            if let Some(DataEvent::Data(Data::Bar(bar))) = receiver.recv().await {
                closes.push(bar.close.as_f64());
            }
        }
    })
    .await;

    if reopens {
        tokio::time::timeout(Duration::from_secs(10), requested.notified())
            .await
            .unwrap();
    }
    // Time for a bar or a request too many to show
    tokio::time::sleep(Duration::from_millis(1500)).await;

    while let Ok(DataEvent::Data(Data::Bar(bar))) = receiver.try_recv() {
        closes.push(bar.close.as_f64());
    }
    done_tx.send(()).unwrap();
    let (during, after) = server.await.unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    (closes, during, after)
}

// An internet cut: TWS reports the link lost (1100) and restored (1102) and sends no 10182, so
// the adapter asks for the bars again itself. No bar goes out with values from before the cut
// once the loss is known, and one published before that is corrected before any later bar
#[rstest]
#[case::grace_during_loss(
    &[
        BarsStep::Notice(1100),
        BarsStep::Batch(&[(-3, 1.1), (-2, 1.2)]),
        BarsStep::Wait,
        BarsStep::Notice(1102),
    ],
    &[(-2, 1.25), (0, 1.3)],
    false,
    &[1.1, 1.25],
)]
#[case::outage_without_bar_close(
    &[
        BarsStep::Batch(&[(-3, 1.1), (0, 1.2)]),
        BarsStep::Notice(1100),
        BarsStep::Wait,
        BarsStep::Notice(1102),
    ],
    &[(0, 1.25), (1, 1.3)],
    false,
    &[1.1, 1.25],
)]
#[case::first_update_after_restore(
    &[
        BarsStep::Batch(&[(-3, 1.1), (0, 1.2)]),
        BarsStep::Wait,
        BarsStep::Notice(1100),
        BarsStep::Notice(1102),
        BarsStep::Update(1, 1.4),
    ],
    &[(0, 1.25), (1, 1.3)],
    false,
    &[1.1, 1.25],
)]
#[case::update_while_lost(
    &[
        BarsStep::Batch(&[(-3, 1.1), (0, 1.2)]),
        BarsStep::Notice(1100),
        BarsStep::Update(1, 1.4),
        BarsStep::Wait,
        BarsStep::Notice(1102),
    ],
    &[(0, 1.25), (1, 1.3)],
    false,
    &[1.1, 1.25],
)]
#[case::published_before_loss_known(
    &[
        BarsStep::Batch(&[(-3, 1.1), (-2, 1.2)]),
        BarsStep::Wait,
        BarsStep::Notice(1100),
        BarsStep::Wait,
        BarsStep::Notice(1102),
    ],
    &[(-2, 1.25), (0, 1.3)],
    false,
    &[1.1, 1.2, 1.25],
)]
#[case::batch_resent_during_loss(
    &[
        BarsStep::Batch(&[(-3, 1.1), (-2, 1.2)]),
        BarsStep::Wait,
        BarsStep::Notice(1100),
        BarsStep::Batch(&[(-3, 1.1), (-2, 1.25), (-1, 1.3), (0, 1.4)]),
        BarsStep::Wait,
        BarsStep::Notice(1102),
    ],
    &[(-1, 1.3), (0, 1.4)],
    false,
    &[1.1, 1.2, 1.25, 1.3],
)]
#[case::farm_still_broken_after_restore(
    &[
        BarsStep::Batch(&[(-3, 1.1), (0, 1.2)]),
        BarsStep::Notice(2105),
        BarsStep::Wait,
        BarsStep::Notice(1100),
        BarsStep::Notice(1102),
        BarsStep::Update(1, 1.4),
    ],
    &[(0, 1.25), (1, 1.3)],
    false,
    &[1.1, 1.25],
)]
#[case::revised_bars(
    &[
        BarsStep::Batch(&[(-3, 1.1), (0, 1.2)]),
        BarsStep::Wait,
        BarsStep::Notice(1100),
        BarsStep::Notice(1102),
        BarsStep::Update(0, 1.22),
    ],
    &[(0, 1.25), (1, 1.3)],
    true,
    &[1.1, 1.2, 1.25, 1.3],
)]
#[tokio::test]
async fn test_historical_bars_hold_and_replay_across_link_outage(
    #[case] steps: &'static [BarsStep],
    #[case] replay: &'static [(i64, f64)],
    #[case] handle_revised_bars: bool,
    #[case] expected: &[f64],
) {
    let (closes, during, after) = run_bars_link_outage(
        steps,
        replay,
        handle_revised_bars,
        false,
        expected.len(),
        true,
    )
    .await;

    assert_eq!(closes, expected);
    assert_eq!(during, Vec::<i32>::new());
    assert_eq!(after, vec![225, 220]);
}

// The library reopens the request a 10182 ended while the link is still lost, and IB's batch
// makes it current: its updates are applied, and the 1102 requests nothing more
#[rstest]
#[tokio::test]
async fn test_historical_bars_library_reopen_answered_during_loss_is_not_requested_again() {
    let (closes, during, after) = run_bars_link_outage(
        &[
            BarsStep::Batch(&[(-3, 1.1), (0, 1.2)]),
            BarsStep::Wait,
            BarsStep::Notice(1100),
            BarsStep::Notice(2105),
            BarsStep::Interrupt,
            BarsStep::Notice(2106),
            BarsStep::Wait,
            BarsStep::Batch(&[(0, 1.25)]),
            BarsStep::Update(1, 1.3),
            BarsStep::Wait,
            BarsStep::Notice(1102),
        ],
        &[(0, 1.25), (1, 1.3)],
        false,
        false,
        2,
        false,
    )
    .await;

    assert_eq!(closes, vec![1.1, 1.25]);
    assert_eq!(during, vec![225, 220]);
    assert_eq!(after, Vec::<i32>::new());
}

// A farm break holds the publication of the forming bar and requests nothing, also once the farm
// is back. A farm that was broken when the request went out is watched again once it recovered
#[rstest]
#[case::farm_break(
    &[
        BarsStep::Notice(2105),
        BarsStep::Batch(&[(-3, 1.1), (-2, 1.2)]),
        BarsStep::Wait,
        BarsStep::Update(-2, 1.25),
        BarsStep::Notice(2106),
        BarsStep::Wait,
    ],
    false,
)]
#[case::recovered_farm_breaks_again(
    &[
        BarsStep::Notice(2106),
        BarsStep::Wait,
        BarsStep::Notice(2105),
        BarsStep::Batch(&[(-3, 1.1), (-2, 1.2)]),
        BarsStep::Wait,
        BarsStep::Update(-2, 1.25),
    ],
    true,
)]
#[tokio::test]
async fn test_historical_bars_farm_break_only_holds_publication(
    #[case] steps: &'static [BarsStep],
    #[case] broken_at_open: bool,
) {
    let (closes, during, after) =
        run_bars_link_outage(steps, &[], false, broken_at_open, 2, false).await;

    assert_eq!(closes, vec![1.1, 1.25]);
    assert_eq!(during, Vec::<i32>::new());
    assert_eq!(after, Vec::<i32>::new());
}

// A farm already broken when the request went out is not waited for, as in the library's reopen
// after a 10182
#[rstest]
#[tokio::test]
async fn test_historical_bars_expire_with_farm_broken_before_request() {
    let (closes, during, after) = run_bars_link_outage(
        &[BarsStep::Batch(&[(-3, 1.1), (-2, 1.2)])],
        &[],
        false,
        true,
        2,
        false,
    )
    .await;

    assert_eq!(closes, vec![1.1, 1.2]);
    assert_eq!(during, Vec::<i32>::new());
    assert_eq!(after, Vec::<i32>::new());
}

// Serves a keepUpToDate 5-second bars request whose forming bar B, opened at `forming_open`,
// is the session's last: the grace publishes it, then `notices` times the HMDS farm breaks
// with 10182 and reports OK, and the reopened request replays B, with `replayed_final`, as
// the batch's last bar
async fn serve_bars_session_close(
    listener: tokio::net::TcpListener,
    forming_open: i64,
    replayed_final: f64,
    notices: usize,
    done: tokio::sync::oneshot::Receiver<()>,
) {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), 220);
    let mut request_id = proto_varint_value(&request[5..]);

    for frame in
        historical_batch_frames(request_id, &[(forming_open - 5, 1.1), (forming_open, 1.2)])
    {
        socket.write_all(&frame).await.unwrap();
    }
    let grace_end_ns = (forming_open as u64 + 5 + 11) * 1_000_000_000;
    let now_ns = get_atomic_clock_realtime().get_time_ns().as_u64();
    tokio::time::sleep(Duration::from_nanos(grace_end_ns.saturating_sub(now_ns))).await;

    for _ in 0..notices {
        for frame in [
            error_frame(-1, 2105, "HMDS data farm connection is broken:cashhmds"),
            error_frame(
                request_id,
                10182,
                "Failed to request live updates (disconnected).",
            ),
            error_frame(-1, 2106, "HMDS data farm connection is OK:cashhmds"),
        ] {
            socket.write_all(&frame).await.unwrap();
        }
        request_id = next_bars_request(&mut socket).await;
        for frame in historical_batch_frames(
            request_id,
            &[(forming_open - 5, 1.1), (forming_open, replayed_final)],
        ) {
            socket.write_all(&frame).await.unwrap();
        }
        // Past the replayed bar's grace again before the next notice
        tokio::time::sleep(Duration::from_millis(1_500)).await;
    }

    let mut done = done;

    loop {
        tokio::select! {
            _ = &mut done => return,
            frame = read_ib_frame(&mut socket) => if frame.is_none() {
                let _ = done.await;
                return;
            },
        }
    }
}

// After a session's last bar B was published by the grace, a gap whose replay ends with B,
// forming again with the market closed, publishes B again only when its replayed values
// differ, once, and a second gap publishes nothing more
#[rstest]
#[case::unchanged_one_notice(1.2, 1)]
#[case::unchanged_two_notices(1.2, 2)]
#[case::corrected_one_notice(1.25, 1)]
#[case::corrected_two_notices(1.25, 2)]
#[tokio::test]
async fn test_historical_bars_correct_session_last_bar_once(
    #[case] replayed_final: f64,
    #[case] notices: usize,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let forming_open = last_closed_five_second_bar();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(serve_bars_session_close(
        listener,
        forming_open,
        replayed_final,
        notices,
        done_rx,
    ));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let bar_type = BarType::from("EUR/USD.IDEALPRO-5-SECOND-MID-EXTERNAL");

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            bar_type.instrument_id(),
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        bar_type,
        ibapi::market_data::historical::WhatToShow::MidPoint,
        false,
        Some(UnixNanos::from((forming_open - 5) as u64 * 1_000_000_000)),
        false,
    ));

    // The window after the last replay is the behavior under test
    tokio::time::sleep(Duration::from_secs(20 + 2 * notices as u64)).await;
    done_tx.send(()).unwrap();
    server.await.unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;
    let mut bars = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        if let DataEvent::Data(Data::Bar(bar)) = event {
            bars.push((bar.ts_event.as_u64() / 1_000_000_000, bar.close.as_f64()));
        }
    }

    let close = (forming_open + 5) as u64;
    let mut expected = vec![(close - 5, 1.1), (close, 1.2)];
    if replayed_final != 1.2 {
        expected.push((close, replayed_final));
    }
    assert_eq!(bars, expected);
}

// Without revised bars, a bar forming when the request breaks must not expire with its
// pre-gap values while the stream waits: the replayed final goes out once, after the gap.
// When the gap shows only after the bar expired with its pre-gap values, the replayed final
// follows as a correction, then the bar after it, each once.
// A replayed final equal to the published bar, as for a bar completed at a session close, is
// not published again. The cancel of a request the 10182 ended goes out before its reopen, also
// when the library reopens as soon as it reads the 10182.
#[rstest]
#[case::farm_outage_10182(BarsGap::FarmOutage, false, 1.25)]
#[case::transport_reconnect(BarsGap::TransportDrop, false, 1.25)]
#[case::late_10182(BarsGap::FarmOutage, true, 1.25)]
#[case::late_transport_reconnect(BarsGap::TransportDrop, true, 1.25)]
#[case::late_10182_unchanged(BarsGap::FarmOutage, true, 1.2)]
#[case::late_transport_reconnect_unchanged(BarsGap::TransportDrop, true, 1.2)]
#[case::late_10182_after_farm_ok(BarsGap::FarmOkWith10182, true, 1.25)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_historical_bars_publish_replayed_final_after_gap(
    #[case] gap: BarsGap,
    #[case] notice_late: bool,
    #[case] replayed_final: f64,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let forming_open = last_closed_five_second_bar();
    let (first_bar_tx, first_bar_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(serve_bars_gap(
        listener,
        forming_open,
        gap,
        notice_late,
        replayed_final,
        first_bar_rx,
        done_rx,
    ));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let bar_type = BarType::from("EUR/USD.IDEALPRO-5-SECOND-MID-EXTERNAL");

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            bar_type.instrument_id(),
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        bar_type,
        ibapi::market_data::historical::WhatToShow::MidPoint,
        false,
        Some(UnixNanos::from((forming_open - 5) as u64 * 1_000_000_000)),
        false,
    ));

    let forming_close = (forming_open + 5) as u64;
    let expected = match (notice_late, replayed_final == 1.2) {
        (true, false) => vec![
            (forming_close - 5, 1.1),
            (forming_close, 1.2),
            (forming_close, 1.25),
            (forming_close + 5, 1.3),
        ],
        (true, true) => vec![
            (forming_close - 5, 1.1),
            (forming_close, 1.2),
            (forming_close + 5, 1.3),
        ],
        (false, _) => vec![(forming_close - 5, 1.1), (forming_close, replayed_final)],
    };
    let mut bars = tokio::time::timeout(Duration::from_secs(30), async {
        let mut bars = Vec::new();
        let mut first_bar_tx = Some(first_bar_tx);
        while bars.len() < expected.len() {
            if let Some(DataEvent::Data(Data::Bar(bar))) = receiver.recv().await {
                bars.push((bar.ts_event.as_u64() / 1_000_000_000, bar.close.as_f64()));

                if let Some(first_bar_tx) = first_bar_tx.take() {
                    first_bar_tx.send(()).unwrap();
                }
            }
        }
        bars
    })
    .await
    .unwrap();
    // Give a duplicate time to show before the stream stops
    tokio::time::sleep(Duration::from_millis(500)).await;

    while let Ok(event) = receiver.try_recv() {
        if let DataEvent::Data(Data::Bar(bar)) = event {
            bars.push((bar.ts_event.as_u64() / 1_000_000_000, bar.close.as_f64()));
        }
    }
    done_tx.send(()).unwrap();
    let (before_reopen, _) = server.await.unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    // A reconnect's reopen goes out on the new connection, which carries no cancel
    let cancels = if gap == BarsGap::TransportDrop {
        vec![]
    } else {
        vec![225]
    };
    assert_eq!(bars, expected);
    assert_eq!(before_reopen, cancels);
}

// Reads requests up to the next bars request and returns its request ID
async fn next_bars_request(socket: &mut tokio::net::TcpStream) -> i32 {
    loop {
        let frame = read_ib_frame(socket).await.unwrap();
        if frame_message_id(&frame) == 220 {
            return proto_varint_value(&frame[5..]);
        }
    }
}

// The HMDS farm breaks, ending the request with 10182, then goes inactive instead of
// reporting OK, which the library takes as back, so it reopens before TWS confirms the farm.
// TWS holds that request until the farm reports OK and then answers it with the bars, and the
// library sends no other. Returns the message IDs of the requests the client sent after the
// reopened bars request.
async fn serve_bars_unconfirmed_farm(
    listener: tokio::net::TcpListener,
    forming_open: i64,
    done: tokio::sync::oneshot::Receiver<()>,
) -> Vec<i32> {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), 220);
    let first_id = proto_varint_value(&request[5..]);
    let mut frames =
        historical_batch_frames(first_id, &[(forming_open - 5, 1.1), (forming_open, 1.2)]);
    frames.push(error_frame(
        -1,
        2105,
        "HMDS data farm connection is broken:cashhmds",
    ));
    frames.push(error_frame(
        first_id,
        10182,
        "Failed to request live updates (disconnected).",
    ));
    frames.push(error_frame(
        -1,
        2107,
        "HMDS data farm connection is inactive but should be available upon demand.cashhmds",
    ));

    for frame in frames {
        socket.write_all(&frame).await.unwrap();
    }

    let reopened_id = next_bars_request(&mut socket).await;
    socket
        .write_all(&error_frame(
            -1,
            2106,
            "HMDS data farm connection is OK:cashhmds",
        ))
        .await
        .unwrap();
    for frame in historical_batch_frames(
        reopened_id,
        &[
            (forming_open - 5, 1.1),
            (forming_open, 1.25),
            (forming_open + 5, 1.3),
        ],
    ) {
        socket.write_all(&frame).await.unwrap();
    }

    let mut later = Vec::new();
    let mut done = done;

    loop {
        tokio::select! {
            _ = &mut done => return later,
            frame = read_ib_frame(&mut socket) => match frame {
                Some(frame) => later.push(frame_message_id(&frame)),
                None => {
                    let _ = done.await;
                    return later;
                }
            },
        }
    }
}

// The batch of a reopen TWS held until the farm was confirmed back replays the forming bar's
// final once and repeats no bar
#[rstest]
#[tokio::test]
async fn test_historical_bars_take_batch_of_reopen_after_unconfirmed_farm() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let forming_open = last_closed_five_second_bar() + 5;
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_bars_unconfirmed_farm(listener, forming_open, done_rx));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let bar_type = BarType::from("EUR/USD.IDEALPRO-5-SECOND-MID-EXTERNAL");

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            bar_type.instrument_id(),
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        bar_type,
        ibapi::market_data::historical::WhatToShow::MidPoint,
        false,
        Some(UnixNanos::from((forming_open - 5) as u64 * 1_000_000_000)),
        false,
    ));

    let mut bars = tokio::time::timeout(Duration::from_secs(30), async {
        let mut bars = Vec::new();
        while bars.len() < 2 {
            if let Some(DataEvent::Data(Data::Bar(bar))) = receiver.recv().await {
                bars.push((bar.ts_event.as_u64() / 1_000_000_000, bar.close.as_f64()));
            }
        }
        bars
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    while let Ok(event) = receiver.try_recv() {
        if let DataEvent::Data(Data::Bar(bar)) = event {
            bars.push((bar.ts_event.as_u64() / 1_000_000_000, bar.close.as_f64()));
        }
    }
    done_tx.send(()).unwrap();
    let later = server.await.unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    let forming_close = (forming_open + 5) as u64;
    assert_eq!(bars, vec![(forming_close - 5, 1.1), (forming_close, 1.25)]);
    assert!(!later.contains(&220), "bars requested again: {later:?}");
}

// The HMDS farm breaks after the first batch, ending the request with 10182, and reports OK
// at once when `farm_ok`; the reopened request then gets no answer
async fn serve_bars_reopen_unanswered(
    listener: tokio::net::TcpListener,
    farm_ok: bool,
    done: tokio::sync::oneshot::Receiver<()>,
) {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), 220);
    let request_id = proto_varint_value(&request[5..]);
    let forming_open = last_closed_five_second_bar() + 5;
    let mut frames = historical_batch_frames(request_id, &[(forming_open, 1.1)]);
    frames.push(error_frame(
        -1,
        2105,
        "HMDS data farm connection is broken:cashhmds",
    ));
    frames.push(error_frame(
        request_id,
        10182,
        "Failed to request live updates (disconnected).",
    ));

    if farm_ok {
        frames.push(error_frame(
            -1,
            2106,
            "HMDS data farm connection is OK:cashhmds",
        ));
    }

    for frame in frames {
        socket.write_all(&frame).await.unwrap();
    }

    let mut done = done;

    loop {
        tokio::select! {
            _ = &mut done => return,
            frame = read_ib_frame(&mut socket) => if frame.is_none() {
                let _ = done.await;
                return;
            },
        }
    }
}

// A request reopened after a gap that sends no bars is warned about as the first request is,
// counting from the reopen: while the farm stays broken the library holds the reopen, and
// nothing is warned
#[rstest]
#[case::reopened(true)]
#[case::farm_still_broken(false)]
#[tokio::test]
async fn test_historical_bars_warn_when_reopened_request_sends_no_bars(#[case] farm_ok: bool) {
    log::set_logger(&WARNINGS).expect("no other test installs a logger");
    log::set_max_level(log::LevelFilter::Warn);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_bars_reopen_unanswered(listener, farm_ok, done_rx));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let bar_type = BarType::from("EUR/USD.IDEALPRO-5-SECOND-MID-EXTERNAL");
    let config = crate::config::InteractiveBrokersDataClientConfig {
        request_timeout: 1,
        ..Default::default()
    };

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        StreamContext {
            stream_config: StreamConfig::new(ClientId::new("IB"), &config),
            ..stream_context(
                &client,
                sender,
                &cancellation_token,
                bar_type.instrument_id(),
                IbPriceConverter::new(5),
                0,
            )
        },
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        bar_type,
        ibapi::market_data::historical::WhatToShow::MidPoint,
        false,
        None,
        false,
    ));

    let no_bars = || -> Vec<String> {
        WARNINGS
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message.contains("has sent no bars"))
            .cloned()
            .collect()
    };

    if farm_ok {
        tokio::time::timeout(Duration::from_secs(10), async {
            while no_bars().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    } else {
        // The window without a warning is the behavior under test
        tokio::time::sleep(Duration::from_millis(2_500)).await;
    }
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    done_tx.send(()).unwrap();
    server.await.unwrap();
    client.disconnect().await;

    let expected = if farm_ok {
        vec![format!(
            "IB has sent no bars for the {bar_type} subscription within 1s of the request; TWS may hold the request until its historical data farm is back"
        )]
    } else {
        Vec::new()
    };
    assert_eq!(no_bars(), expected);
}

#[rstest]
#[tokio::test]
async fn test_historical_bars_warn_when_reconnect_marker_follows_open_signal() {
    log::set_logger(&WARNINGS).expect("no other test installs a logger");
    log::set_max_level(log::LevelFilter::Warn);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let _socket = accept_fake_tws(&listener).await;
        let _ = done_rx.await;
    });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let bar_type = minute_bar_type();
    let mut context = stream_context(
        &client,
        sender,
        &cancellation_token,
        bar_type.instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let timeout = Duration::from_secs(1);
    context.stream_config.request_timeout = timeout;
    let opened = Arc::new(tokio::sync::Notify::new());
    let (gap_tx, gap_rx) = tokio::sync::oneshot::channel();
    let gap = stream::once(async {
        opened.notify_one();
        gap_rx.await.unwrap();
        Ok(SubscriptionItem::Gap(Gap::Reconnected))
    });
    let batch = Ok(SubscriptionItem::Data(
        HistoricalDataFrame::Bars(Vec::new()),
    ));
    let mut subscription = Box::pin(stream::iter([batch]).chain(gap).chain(stream::pending()));
    let stream_state = historical_bar_stream_state();
    let stream_state = Arc::new(tokio::sync::Mutex::new(stream_state));

    tokio::time::pause();
    let process = super::process_historical_bar_stream(
        &mut subscription,
        &context,
        bar_type,
        false,
        stream_state,
        Arc::clone(&opened),
        disabled_monitor(),
    );
    tokio::pin!(process);

    // Poll once to send the open signal and again to consume it before releasing the gap
    assert!(poll!(&mut process).is_pending());
    assert!(poll!(&mut process).is_pending());
    gap_tx.send(()).unwrap();
    assert!(poll!(&mut process).is_pending());
    tokio::time::advance(timeout).await;
    assert!(poll!(&mut process).is_pending());
    tokio::time::advance(timeout).await;
    assert!(poll!(&mut process).is_pending());

    cancellation_token.cancel();
    assert!(matches!(process.await.unwrap(), StreamAction::Stop));
    client.disconnect().await;
    done_tx.send(()).unwrap();
    server.await.unwrap();

    assert_eq!(
        *WARNINGS.0.lock().unwrap(),
        [format!(
            "IB has sent no bars for the {bar_type} subscription within 1s of the request; TWS may hold the request until its historical data farm is back"
        )]
    );
}

#[rstest]
fn test_resolve_historical_bar_start_ns_uses_current_time_when_missing() {
    let now_ns = UnixNanos::from(2_000);

    let start_ns = super::resolve_historical_bar_start_ns(None, now_ns);

    assert_eq!(start_ns, now_ns);
}

#[rstest]
#[case::nothing_sent(None, 1_000)]
#[case::sent_after_start(Some(1_500), 1_500)]
#[case::sent_before_start(Some(500), 1_000)]
fn test_resolve_historical_bar_resume_ns(
    #[case] last_sent_ns: Option<u64>,
    #[case] expected_ns: u64,
) {
    let resume_ns = super::resolve_historical_bar_resume_ns(
        UnixNanos::from(1_000),
        last_sent_ns.map(UnixNanos::from),
    );

    assert_eq!(resume_ns, UnixNanos::from(expected_ns));
}

#[rstest]
fn test_calculate_historical_bar_subscription_duration_requests_at_least_300_bars() {
    use ibapi::market_data::historical::ToDuration;

    let duration = super::calculate_historical_bar_subscription_duration(
        minute_bar_type(),
        UnixNanos::from(9_000_000_000),
        UnixNanos::from(10_000_000_000),
    );

    assert_eq!(duration, 18_000.seconds());
}

fn realtime_bar_type() -> BarType {
    BarType::from("EUR/USD.IDEALPRO-5-SECOND-MID-EXTERNAL")
}

fn realtime_backfill() -> super::RealtimeBarBackfill {
    super::RealtimeBarBackfill {
        contract: ibapi::contracts::Contract::forex("EUR", "USD").build(),
        what_to_show: ibapi::market_data::historical::WhatToShow::MidPoint,
        trading_hours: ibapi::market_data::TradingHours::Regular,
    }
}

type RealtimeItem = Result<SubscriptionItem<RealtimeBar>, ibapi::Error>;

fn realtime_data(open_secs: i64, close: f64) -> SubscriptionItem<RealtimeBar> {
    SubscriptionItem::Data(RealtimeBar {
        date: unix_time(open_secs),
        open: close - 0.5,
        high: close + 1.0,
        low: close - 1.0,
        close,
        volume: Some(close + 10.0),
        wap: Some(close),
        count: Some(2),
    })
}

#[tokio::test]
async fn test_process_realtime_bar_stream_emits_bar() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let _socket = accept_fake_tws(&listener).await;
        let _ = done_rx.await;
    });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (bar_sender, bar_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(bar_receiver);
    let cancellation_token = CancellationToken::new();
    let context = stream_context(
        &client,
        sender,
        &cancellation_token,
        realtime_bar_type().instrument_id(),
        IbPriceConverter::new(2),
        0,
    );

    bar_sender
        .send(Ok(RealtimeBar {
            date: time::OffsetDateTime::UNIX_EPOCH,
            open: 100.0,
            high: 101.0,
            low: 99.5,
            close: 100.5,
            volume: Some(10.0),
            wap: Some(100.25),
            count: Some(2),
        }))
        .unwrap();
    drop(bar_sender);

    let action = process_realtime_bar_stream(
        &mut subscription,
        &context,
        realtime_bar_type(),
        realtime_backfill(),
        Arc::default(),
        disabled_monitor(),
    )
    .await
    .unwrap();
    client.disconnect().await;
    done_tx.send(()).unwrap();
    server.await.unwrap();

    let Some(DataEvent::Data(Data::Bar(bar))) = receiver.recv().await else {
        panic!("expected a bar event");
    };
    assert!(matches!(action, StreamAction::Ended));
    assert_eq!(bar.open.as_f64(), 100.0);
    assert_eq!(bar.high.as_f64(), 101.0);
    assert_eq!(bar.low.as_f64(), 99.5);
    assert_eq!(bar.close.as_f64(), 100.5);
    assert_eq!(bar.volume.as_f64(), 10.0);
    assert_eq!(bar.ts_event, secs(5.0));
    assert!(receiver.try_recv().is_err());
}

#[rstest]
#[case::trades(RealtimeWhatToShow::Trades, HistoricalWhatToShow::Trades)]
#[case::midpoint(RealtimeWhatToShow::MidPoint, HistoricalWhatToShow::MidPoint)]
#[case::bid(RealtimeWhatToShow::Bid, HistoricalWhatToShow::Bid)]
#[case::ask(RealtimeWhatToShow::Ask, HistoricalWhatToShow::Ask)]
#[case::aggtrades(RealtimeWhatToShow::AggTrades, HistoricalWhatToShow::AggTrades)]
fn test_historical_what_to_show_matches_realtime_series(
    #[case] realtime: RealtimeWhatToShow,
    #[case] expected: HistoricalWhatToShow,
) {
    assert_eq!(super::historical_what_to_show(realtime), expected);
}

// What the fake TWS answers the historical bars request after a gap with. Each `Bars` entry is
// a slot of `slot_open_secs`.
#[derive(Clone, Copy, Debug)]
enum BackfillReply {
    Bars(&'static [i64]),
    Partial(&'static [i64]),
    NoData,
    Reject,
    Silent,
}

// Slot 0 opens ten minutes before the current 5-second bar, so slots 0 to 9 have closed.
// `FORMING_SLOT` opens after now, as the bar still forming at the request does.
const FORMING_SLOT: i64 = 200;

fn slot_open_secs(base_open_secs: i64, slot: i64) -> i64 {
    base_open_secs + 5 * slot
}

// The slot of a published bar, and `L` for a live bar or `H` for one of the historical reply
fn published_slot(bar: &Bar, base_open_secs: i64) -> (i64, char) {
    let open_secs = (bar.ts_event.as_u64() / 1_000_000_000) as i64 - 5;
    let source = if bar.close.as_f64() >= 1_000.0 {
        'H'
    } else {
        'L'
    };

    ((open_secs - base_open_secs) / 5, source)
}

fn varint(bytes: &[u8]) -> (u64, usize) {
    let mut value = 0_u64;
    for (index, byte) in bytes.iter().enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return (value, index + 1);
        }
    }
    panic!("unterminated varint");
}

// The fields of a historical bars request frame that the backfill sets
#[derive(Debug, PartialEq)]
struct HistoricalRequestFields {
    bar_size: String,
    what_to_show: String,
    use_rth: bool,
    end_date_time: String,
    duration: String,
}

fn historical_request_fields(frame: &[u8]) -> HistoricalRequestFields {
    let body = &frame[4..];
    let mut at = 0;
    let mut fields = HistoricalRequestFields {
        bar_size: String::new(),
        what_to_show: String::new(),
        use_rth: false,
        end_date_time: String::new(),
        duration: String::new(),
    };

    while at < body.len() {
        let (tag, used) = varint(&body[at..]);
        at += used;

        match tag & 7 {
            0 => {
                let (value, used) = varint(&body[at..]);
                at += used;

                if tag >> 3 == 6 {
                    fields.use_rth = value != 0;
                }
            }
            1 => at += 8,
            2 => {
                let (length, used) = varint(&body[at..]);
                at += used;
                let value = String::from_utf8_lossy(&body[at..at + length as usize]).to_string();
                at += length as usize;

                match tag >> 3 {
                    3 => fields.end_date_time = value,
                    4 => fields.bar_size = value,
                    5 => fields.duration = value,
                    7 => fields.what_to_show = value,
                    _ => {}
                }
            }
            5 => at += 4,
            wire => panic!("unexpected wire type {wire}"),
        }
    }
    fields
}

// The start and end of the request's window, in epoch seconds
fn historical_request_window(frame: &[u8]) -> (i64, i64) {
    let fields = historical_request_fields(frame);
    let end = jiff::fmt::strtime::parse(
        "%Y%m%d %H:%M:%S",
        fields.end_date_time.trim_end_matches(" UTC"),
    )
    .unwrap()
    .to_datetime()
    .unwrap()
    .to_zoned(jiff::tz::TimeZone::UTC)
    .unwrap()
    .timestamp()
    .as_second();
    let duration_secs = fields
        .duration
        .strip_suffix(" S")
        .unwrap()
        .parse::<i64>()
        .unwrap();

    (end - duration_secs, end)
}

#[rstest]
#[tokio::test]
async fn test_regression_historical_bars_retry_reconnect_pacing_refusal() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, mut socket) = tokio::join!(
        ibapi::Client::connect(&address, 7),
        accept_fake_tws(&listener)
    );
    let client = Arc::new(client.unwrap());
    let bar_type = minute_bar_type();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let cancellation_token = CancellationToken::new();
    let context = stream_context(
        &client,
        sender,
        &cancellation_token,
        bar_type.instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    // The last bar of the first batch opens in the next minute, so the grace cannot complete it
    // before the socket drops
    let open = now - now.rem_euclid(60);

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        context,
        ibapi::contracts::Contract::index("SPX")
            .on_exchange("CBOE")
            .build(),
        bar_type,
        HistoricalWhatToShow::Trades,
        false,
        Some(UnixNanos::new((open as u64) * 1_000_000_000)),
        false,
    ));

    let first = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&first), 220);
    let first_id = proto_varint_value(&first[5..]);
    for frame in historical_batch_frames(first_id, &[(open, 1.1), (open + 60, 1.2)]) {
        socket.write_all(&frame).await.unwrap();
    }
    let Some(DataEvent::Data(Data::Bar(initial))) = receiver.recv().await else {
        panic!("The initial bar was not published");
    };
    assert_eq!(initial.close, Price::from("1.10"));
    drop(socket);
    let mut socket = tokio::time::timeout(Duration::from_secs(10), accept_fake_tws(&listener))
        .await
        .unwrap();
    let first_replacement = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&first_replacement), 220);
    let rejected_id = proto_varint_value(&first_replacement[5..]);
    assert_ne!(first_id, rejected_id);

    socket
        .write_all(&error_frame(
            rejected_id,
            162,
            "Historical Market Data Service error message:Historical data request pacing violation",
        ))
        .await
        .unwrap();
    let cancel = tokio::time::timeout(Duration::from_secs(5), read_ib_frame(&mut socket))
        .await
        .expect("the paced-out replacement must be cancelled")
        .unwrap();
    assert_eq!(frame_message_id(&cancel), 225);
    assert_eq!(proto_varint_value(&cancel[5..]), rejected_id);

    let retry = tokio::time::timeout(Duration::from_secs(5), read_ib_frame(&mut socket))
        .await
        .expect("the paced-out replacement must retry")
        .unwrap();
    assert_eq!(frame_message_id(&retry), 220);
    let retry_id = proto_varint_value(&retry[5..]);
    assert_ne!(retry_id, rejected_id);
    for frame in historical_batch_frames(retry_id, &[(open + 60, 2.3), (open + 120, 2.4)]) {
        socket.write_all(&frame).await.unwrap();
    }
    let Some(DataEvent::Data(Data::Bar(replayed))) = receiver.recv().await else {
        panic!("The bar missed during reconnect was not published");
    };
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    assert_eq!(replayed.bar_type, bar_type);
    assert_eq!(
        replayed.ts_event,
        UnixNanos::new((open as u64 + 120) * 1_000_000_000)
    );
    assert_eq!(replayed.close, Price::from("2.30"));
}

#[rstest]
#[tokio::test]
async fn test_paced_reopen_replays_the_first_missed_bar() {
    let window = Duration::from_secs(3_000);
    let (client, mut socket) = connect_paced_tws(window).await;
    let bar_type = realtime_bar_type();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let cancellation_token = CancellationToken::new();
    let mut context = stream_context(
        &client,
        sender,
        &cancellation_token,
        bar_type.instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let open = last_closed_five_second_bar();
    let timestamp = |seconds: i64| UnixNanos::new(seconds as u64 * 1_000_000_000);
    let clock: &'static AtomicTime =
        Box::leak(Box::new(AtomicTime::new(false, timestamp(open + 10))));
    context.clock = clock;
    let backfill = realtime_backfill();

    let task = tokio::spawn(super::handle_historical_bars_subscription(
        context,
        backfill.contract,
        bar_type,
        backfill.what_to_show,
        false,
        Some(timestamp(open + 5)),
        true,
    ));
    let first = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&first), 220);
    for frame in historical_batch_frames(proto_varint_value(&first[5..]), &[(open, 1.1)]) {
        socket.write_all(&frame).await.unwrap();
    }
    let Some(DataEvent::Data(Data::Bar(initial))) = receiver.recv().await else {
        panic!("The initial bar was not published");
    };
    assert_eq!(initial.ts_event, timestamp(open + 5));

    clock.set_time(timestamp(open + 2_000));
    socket
        .write_all(&error_frame(-1, 1101, "Connectivity restored, data lost"))
        .await
        .unwrap();
    let cancel = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&cancel), 225);

    let send_at = open + 5_000;
    clock.set_time(timestamp(send_at));
    // The paused clock skips to the pacer's wait whenever the reopen starts it
    tokio::time::pause();
    let reopened = read_ib_frame(&mut socket).await.unwrap();
    tokio::time::resume();
    assert_eq!(frame_message_id(&reopened), 220);
    let duration = historical_request_fields(&reopened).duration;
    let lookback = duration.strip_suffix(" S").unwrap().parse::<i64>().unwrap();
    let reply: Vec<_> = [(open + 5, 1.2), (send_at - 5, 1.3)]
        .into_iter()
        .filter(|(start, _)| *start >= send_at - lookback)
        .collect();

    for frame in historical_batch_frames(proto_varint_value(&reopened[5..]), &reply) {
        socket.write_all(&frame).await.unwrap();
    }
    let replay = tokio::time::timeout(Duration::from_secs(5), async {
        let mut bars = Vec::new();
        while let Some(DataEvent::Data(Data::Bar(bar))) = receiver.recv().await {
            bars.push((bar.ts_event, bar.close));
            if bar.ts_event == timestamp(send_at) {
                break;
            }
        }
        bars
    })
    .await
    .unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    assert_eq!(
        replay,
        [
            (timestamp(open + 10), Price::from("1.20")),
            (timestamp(send_at), Price::from("1.30")),
        ],
    );
    assert_eq!(duration, "5000 S");
}

#[rstest]
#[tokio::test]
async fn test_paced_backfill_wait_does_not_consume_reply_timeout() {
    let window = Duration::from_secs(60);
    let (client, mut socket) = connect_paced_tws(window).await;
    let backfill = realtime_backfill();
    let active = client
        .historical_data(&backfill.contract, BarSize::Sec5)
        .duration(300.seconds())
        .what_to_show(backfill.what_to_show)
        .subscribe_with_updates()
        .await
        .unwrap();
    let first = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&first), 220);

    let bar_type = realtime_bar_type();
    let (sender, _) = tokio::sync::mpsc::unbounded_channel();
    let mut context = stream_context(
        &client,
        sender,
        &CancellationToken::new(),
        bar_type.instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let timeout = Duration::from_secs(2);
    context.stream_config.request_timeout = timeout;
    let open = last_closed_five_second_bar() - 10;
    let from = UnixNanos::new(open as u64 * 1_000_000_000);
    tokio::time::pause();
    let fetch = super::fetch_missed_bars(&context, &backfill, bar_type, from);
    tokio::pin!(fetch);
    assert!(poll!(fetch.as_mut()).is_pending());
    tokio::time::advance(timeout + Duration::from_secs(1)).await;
    let waiting = poll!(fetch.as_mut());
    assert!(
        waiting.is_pending(),
        "Backfill completed before send: {waiting:?}"
    );
    tokio::time::advance(window).await;
    tokio::time::resume();

    let (bars, ()) = tokio::join!(fetch, async {
        let request = read_ib_frame(&mut socket).await.unwrap();
        assert_eq!(frame_message_id(&request), 220);
        for frame in historical_batch_frames(proto_varint_value(&request[5..]), &[(open, 23.45)]) {
            socket.write_all(&frame).await.unwrap();
        }
    });
    let (bars, _) = bars.unwrap();
    drop(active);
    client.disconnect().await;
    assert_eq!(bars.len(), 1);
    assert_eq!(
        bars[0].ts_event,
        UnixNanos::new((open + 5) as u64 * 1_000_000_000)
    );
    assert_eq!(bars[0].close, Price::from("23.45"));
}

async fn connect_paced_tws(window: Duration) -> (Arc<ibapi::Client>, tokio::net::TcpStream) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (socket, client) = tokio::join!(
        accept_fake_tws(&listener),
        ibapi::Client::builder()
            .address(address.to_string())
            .client_id(7)
            .historical_pacer(HistoricalPacer::new(1, window))
            .connect(),
    );
    (Arc::new(client.unwrap()), socket)
}

// Records the historical bars requests until the client disconnects. Each is answered by
// `reply` once `release` fires, which the test fires after it has sent the live bars that
// arrive while the request is in flight.
async fn serve_realtime_bars_backfill(
    listener: tokio::net::TcpListener,
    base_open_secs: i64,
    reply: BackfillReply,
    release: tokio::sync::oneshot::Receiver<()>,
) -> Vec<Vec<u8>> {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let mut release = Some(release);
    let mut requests = Vec::new();

    while let Some(frame) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame) != 220 {
            continue;
        }
        let request_id = proto_varint_value(&frame[5..]);
        requests.push(frame);

        let frames = match reply {
            BackfillReply::Silent => continue,
            BackfillReply::Bars(slots) | BackfillReply::Partial(slots) => {
                let bars: Vec<(i64, f64)> = slots
                    .iter()
                    .map(|slot| {
                        (
                            slot_open_secs(base_open_secs, *slot),
                            1_000.0 + *slot as f64,
                        )
                    })
                    .collect();
                let mut frames = historical_batch_frames(request_id, &bars);
                if matches!(reply, BackfillReply::Partial(_)) {
                    frames.pop();
                }
                frames
            }
            BackfillReply::Reject => vec![error_frame(
                request_id,
                162,
                "Historical Market Data Service error message:No market data permissions",
            )],
            BackfillReply::NoData => vec![error_frame(
                request_id,
                162,
                "Historical Market Data Service error message:HMDS query returned no data",
            )],
        };

        if let Some(release) = release.take() {
            let _ = release.await;
        }

        for frame in frames {
            socket.write_all(&frame).await.unwrap();
        }

        if matches!(reply, BackfillReply::NoData) {
            socket
                .write_all(&error_frame(-1, 2104, "Backfill reply routed"))
                .await
                .unwrap();
        }
    }
    requests
}

// Runs the real-time bars stream through a gap marker: publishes `published`, sends `marker`,
// reopens the request (before the marker for a reconnect, which the library yields after
// reopening, and after it for a 1101) when `reopens`, sends `during` while the historical
// request is unanswered, sends a second 1101 with its reopen and the bars of `second_gap`
// while it still is, releases the reply, sends `after`, and returns the slot of each published
// bar, the historical requests the client sent, and the open time of slot 0.
#[allow(clippy::too_many_arguments)]
async fn run_realtime_bars_gap(
    marker: SubscriptionItem<RealtimeBar>,
    reopens_before_marker: Option<bool>,
    published: &[i64],
    reply: BackfillReply,
    during: &[i64],
    second_gap: Option<&[i64]>,
    after: &[i64],
    expected_len: usize,
    timeout_clock: Option<Duration>,
) -> (Vec<(i64, char)>, Vec<Vec<u8>>, i64) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base_open_secs = last_closed_five_second_bar() - 600;
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(serve_realtime_bars_backfill(
        listener,
        base_open_secs,
        reply,
        release_rx,
    ));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let mut notices = client.notice_stream();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let mut context = stream_context(
        &client,
        sender,
        &cancellation_token,
        realtime_bar_type().instrument_id(),
        IbPriceConverter::new(2),
        0,
    );

    if let Some(request_timeout) = timeout_clock {
        context.stream_config.request_timeout = request_timeout;

        if !matches!(reply, BackfillReply::Partial(_)) {
            tokio::time::pause();
        }
    }
    let (item_sender, item_receiver) = tokio::sync::mpsc::unbounded_channel::<RealtimeItem>();
    let (read_sender, mut reads) = tokio::sync::mpsc::unbounded_channel::<()>();
    // Signals each item the stream takes, so the test knows when the stream has handled it
    let subscription = Box::pin(futures_util::stream::unfold(
        item_receiver,
        move |mut items| {
            let read_sender = read_sender.clone();
            async move {
                let item = items.recv().await?;
                let _ = read_sender.send(());
                Some((item, items))
            }
        },
    ));
    let opened = Arc::new(tokio::sync::Notify::new());
    let task = tokio::spawn({
        let opened = Arc::clone(&opened);
        async move {
            let mut subscription = subscription;
            process_realtime_bar_stream(
                &mut subscription,
                &context,
                realtime_bar_type(),
                realtime_backfill(),
                opened,
                disabled_monitor(),
            )
            .await
        }
    });

    let send_slots = |slots: &[i64]| {
        for slot in slots {
            let open_secs = slot_open_secs(base_open_secs, *slot);
            item_sender
                .send(Ok(realtime_data(open_secs, 100.0 + *slot as f64)))
                .unwrap();
        }
    };
    send_slots(published);
    for _ in published {
        reads.recv().await.unwrap();
    }

    if reopens_before_marker == Some(true) {
        opened.notify_one();
    }
    item_sender.send(Ok(marker)).unwrap();
    reads.recv().await.unwrap();

    if reopens_before_marker == Some(false) {
        opened.notify_one();
    }

    send_slots(during);
    for _ in during {
        reads.recv().await.unwrap();
    }

    if let Some(slots) = second_gap {
        item_sender.send(Ok(data_lost())).unwrap();
        reads.recv().await.unwrap();
        opened.notify_one();
        send_slots(slots);
        for _ in slots {
            reads.recv().await.unwrap();
        }
    }
    release_tx.send(()).unwrap();

    if matches!(reply, BackfillReply::NoData) {
        // The backfill is polled before the live items and its reply precedes this notice.
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = notices.next().await {
                if matches!(event, ibapi::notices::NoticeEvent::Notice(notice) if notice.message == "Backfill reply routed") {
                    return;
                }
            }
            panic!("the notice stream ended before the no-data reply");
        })
        .await
        .expect("the fake server must send its notice after the no-data reply");
    }
    send_slots(after);

    let mut bars = Vec::new();
    let collected = tokio::time::timeout(Duration::from_secs(20), async {
        while bars.len() < expected_len {
            if let Some(DataEvent::Data(Data::Bar(bar))) = receiver.recv().await {
                bars.push(published_slot(&bar, base_open_secs));
            }
        }
    })
    .await;
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    collected.expect("the stream published fewer bars than expected");

    while let Ok(DataEvent::Data(Data::Bar(bar))) = receiver.try_recv() {
        bars.push(published_slot(&bar, base_open_secs));
    }
    (bars, requests, base_open_secs)
}

fn data_lost() -> SubscriptionItem<RealtimeBar> {
    SubscriptionItem::Notice(notice(1101, "data lost"))
}

// After a 1101 or a reconnect, the stream requests the bars from the last published one to
// now, and publishes them with the live bars that arrive meanwhile as one sequence: each bar
// once, in order, the reply's version where both hold a slot
#[rstest]
#[case::data_lost(
    data_lost(), Some(false), &[0, 1], BackfillReply::Bars(&[1, 2, 3, 4]), &[5], &[6],
    &[(0, 'L'), (1, 'L'), (2, 'H'), (3, 'H'), (4, 'H'), (5, 'L'), (6, 'L')]
)]
#[case::reconnected(
    SubscriptionItem::Gap(Gap::Reconnected), Some(true), &[0, 1], BackfillReply::Bars(&[1, 2, 3, 4]), &[5], &[6],
    &[(0, 'L'), (1, 'L'), (2, 'H'), (3, 'H'), (4, 'H'), (5, 'L'), (6, 'L')]
)]
#[case::lagged(
    SubscriptionItem::Gap(Gap::Lagged { skipped: 1 }), Some(true), &[0, 1], BackfillReply::Bars(&[1, 2, 3, 4]), &[5], &[6],
    &[(0, 'L'), (1, 'L'), (2, 'H'), (3, 'H'), (4, 'H'), (5, 'L'), (6, 'L')]
)]
#[case::reply_repeats_published_bars(
    data_lost(), Some(false), &[0, 1, 2], BackfillReply::Bars(&[0, 1, 2, 3]), &[], &[4],
    &[(0, 'L'), (1, 'L'), (2, 'L'), (3, 'H'), (4, 'L')]
)]
#[case::live_bar_fills_slot_missing_from_reply(
    data_lost(), Some(false), &[0, 1], BackfillReply::Bars(&[2, 4]), &[3], &[5],
    &[(0, 'L'), (1, 'L'), (2, 'H'), (3, 'L'), (4, 'H'), (5, 'L')]
)]
#[case::live_bars_repeat_reply(
    data_lost(), Some(false), &[0], BackfillReply::Bars(&[1, 2, 3]), &[2, 3], &[4],
    &[(0, 'L'), (1, 'H'), (2, 'H'), (3, 'H'), (4, 'L')]
)]
#[case::reply_holds_forming_bar(
    data_lost(), Some(false), &[0, 1], BackfillReply::Bars(&[2, FORMING_SLOT]), &[], &[3, FORMING_SLOT],
    &[(0, 'L'), (1, 'L'), (2, 'H'), (3, 'L'), (FORMING_SLOT, 'L')]
)]
#[case::market_closed_reply_empty(
    data_lost(), Some(false), &[0, 1], BackfillReply::Bars(&[]), &[2], &[3],
    &[(0, 'L'), (1, 'L'), (2, 'L'), (3, 'L')]
)]
#[case::request_fails(
    data_lost(), Some(false), &[0, 1], BackfillReply::Reject, &[5], &[6],
    &[(0, 'L'), (1, 'L'), (5, 'L'), (6, 'L')]
)]
#[tokio::test]
async fn test_realtime_bars_backfill_after_gap(
    #[case] marker: SubscriptionItem<RealtimeBar>,
    #[case] reopens_before_marker: Option<bool>,
    #[case] published: &[i64],
    #[case] reply: BackfillReply,
    #[case] during: &[i64],
    #[case] after: &[i64],
    #[case] expected: &[(i64, char)],
) {
    let before_secs = jiff::Timestamp::now().as_second();
    let (bars, requests, base_open_secs) = run_realtime_bars_gap(
        marker,
        reopens_before_marker,
        published,
        reply,
        during,
        None,
        after,
        expected.len(),
        None,
    )
    .await;
    let after_secs = jiff::Timestamp::now().as_second();

    assert_eq!(bars, expected);
    assert_eq!(requests.len(), 1);
    let fields = historical_request_fields(&requests[0]);
    let (start_secs, end_secs) = historical_request_window(&requests[0]);
    assert_eq!(
        (fields.bar_size, fields.what_to_show, fields.use_rth),
        ("5 secs".to_string(), "MIDPOINT".to_string(), true),
    );
    // The request starts at the open of the last bar published, one bar before its close
    assert_eq!(
        start_secs,
        slot_open_secs(base_open_secs, *published.last().unwrap())
    );
    assert!((before_secs..=after_secs).contains(&end_secs));
}

// A 1101 arrives while the first historical request is unanswered, and the request opens again.
// The second request starts from the same bar, and the live bars that
// waited for either are kept
#[tokio::test]
async fn test_realtime_bars_backfill_restarts_on_gap_while_requesting() {
    let (bars, requests, base_open_secs) = run_realtime_bars_gap(
        data_lost(),
        Some(false),
        &[0, 1],
        BackfillReply::Bars(&[1, 2, 3, 4]),
        &[5],
        Some(&[6]),
        &[7],
        8,
        None,
    )
    .await;

    assert_eq!(
        bars,
        [
            (0, 'L'),
            (1, 'L'),
            (2, 'H'),
            (3, 'H'),
            (4, 'H'),
            (5, 'L'),
            (6, 'L'),
            (7, 'L'),
        ]
    );
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests
            .iter()
            .map(|request| historical_request_window(request).0)
            .collect::<Vec<_>>(),
        [slot_open_secs(base_open_secs, 1); 2]
    );
}

// A request IB leaves unanswered ends at the request timeout, which a paused clock reaches
// without waiting; the waiting live bars then publish
#[tokio::test]
async fn test_realtime_bars_backfill_times_out_and_publishes_live_bars() {
    let (bars, requests, _) = run_realtime_bars_gap(
        data_lost(),
        Some(false),
        &[0, 1],
        BackfillReply::Silent,
        &[5],
        None,
        &[6],
        4,
        Some(Duration::from_secs(2)),
    )
    .await;

    assert_eq!(bars, [(0, 'L'), (1, 'L'), (5, 'L'), (6, 'L')]);
    assert_eq!(requests.len(), 1);
}

#[rstest]
#[case::live_first_gap(&[3], &[], 3, true)]
#[case::live_first_contiguous(&[1], &[], 1, false)]
#[case::reply_first_gap(&[], &[0, 3], 3, true)]
#[case::reply_first_contiguous(&[], &[0, 1], 1, false)]
#[tokio::test]
async fn test_regression_realtime_backfill_warns_when_no_data_leaves_gap(
    #[case] during: &[i64],
    #[case] after: &[i64],
    #[case] first_live_slot: i64,
    #[case] expected_warning: bool,
) {
    log::set_logger(&WARNINGS).unwrap();
    log::set_max_level(log::LevelFilter::Warn);

    let (bars, requests, _) = run_realtime_bars_gap(
        data_lost(),
        Some(false),
        &[0],
        BackfillReply::NoData,
        during,
        None,
        after,
        2,
        None,
    )
    .await;
    let warnings = WARNINGS.0.lock().unwrap();
    let recovery_warnings = warnings
        .iter()
        .filter(|warning| {
            warning.contains("IB realtime bars") && warning.contains("backfill left a gap")
        })
        .count();

    assert_eq!(requests.len(), 1);
    assert_eq!(bars, [(0, 'L'), (first_live_slot, 'L')]);
    assert_eq!(
        recovery_warnings,
        usize::from(expected_warning),
        "{warnings:?}"
    );
}

#[rstest]
#[tokio::test]
async fn test_regression_realtime_backfill_keeps_rows_without_end() {
    log::set_logger(&WARNINGS).unwrap();
    log::set_max_level(log::LevelFilter::Warn);

    let (bars, requests, _) = run_realtime_bars_gap(
        data_lost(),
        Some(false),
        &[0],
        BackfillReply::Partial(&[1, 2]),
        &[3],
        None,
        &[],
        2,
        Some(Duration::from_secs(2)),
    )
    .await;

    assert_eq!(requests.len(), 1);
    assert_eq!(bars, [(0, 'L'), (1, 'H'), (2, 'H'), (3, 'L')]);
    let warnings = WARNINGS.0.lock().unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("ended before IB sent HistoricalDataEnd")),
        "{warnings:?}"
    );
}

// With no gap marker, no reopen after a 1101, or no bar published, no historical request goes
// out: TWS back-fills a request it kept (1102) on that request, the request waits for the
// replacement of a 1101, and a stream that published nothing misses nothing
#[rstest]
#[case::request_not_open_after_1101(
    data_lost(), None, &[0, 1], &[2, 3], &[4],
    &[(0, 'L'), (1, 'L'), (2, 'L'), (3, 'L'), (4, 'L')]
)]
#[case::request_kept_after_1102(
    SubscriptionItem::Notice(notice(1102, "restored")), None, &[0, 1], &[2, 3], &[4],
    &[(0, 'L'), (1, 'L'), (2, 'L'), (3, 'L'), (4, 'L')]
)]
#[case::nothing_published_after_1101(data_lost(), Some(false), &[], &[5], &[6], &[(5, 'L'), (6, 'L')])]
#[case::nothing_published_after_reconnect(
    SubscriptionItem::Gap(Gap::Reconnected), Some(true), &[], &[5], &[6], &[(5, 'L'), (6, 'L')]
)]
#[tokio::test]
async fn test_realtime_bars_without_backfill_publish_live_bars_once(
    #[case] marker: SubscriptionItem<RealtimeBar>,
    #[case] reopens_before_marker: Option<bool>,
    #[case] published: &[i64],
    #[case] during: &[i64],
    #[case] after: &[i64],
    #[case] expected: &[(i64, char)],
) {
    let (bars, requests, _) = run_realtime_bars_gap(
        marker,
        reopens_before_marker,
        published,
        BackfillReply::Silent,
        during,
        None,
        after,
        expected.len(),
        None,
    )
    .await;

    assert_eq!(bars, expected);
    assert!(requests.is_empty());
}

// A live bar the stream already published, such as one TWS sends again after a kept request,
// is not published twice
#[tokio::test]
async fn test_realtime_bars_drop_bar_published_before() {
    let (bars, requests, _) = run_realtime_bars_gap(
        SubscriptionItem::Notice(notice(1102, "restored")),
        None,
        &[0, 1, 2],
        BackfillReply::Silent,
        &[1, 2, 3],
        None,
        &[3, 4],
        5,
        None,
    )
    .await;

    assert_eq!(bars, [(0, 'L'), (1, 'L'), (2, 'L'), (3, 'L'), (4, 'L')]);
    assert!(requests.is_empty());
}

fn minute_bar(close_secs: u64, close: &str) -> Bar {
    let ts = UnixNanos::from(close_secs * 1_000_000_000);

    Bar::new(
        minute_bar_type(),
        Price::from("100.00"),
        Price::from("101.00"),
        Price::from("99.00"),
        Price::from(close),
        Quantity::from(5),
        ts,
        ts,
    )
}

fn secs(value: f64) -> UnixNanos {
    UnixNanos::from((value * 1_000_000_000.0) as u64)
}

const MINUTE_NS: u64 = 60_000_000_000;

fn historical_bar_stream_state() -> super::HistoricalBarStreamState {
    super::HistoricalBarStreamState {
        first_start_ns: secs(0.0),
        resume_ns: secs(0.0),
        last_sent_ns: None,
        completion: super::BarCompletion::new(super::HistoricalBarSize::Min),
        expired: None,
        rewound: None,
        link: super::RequestLink::default(),
    }
}

// The IB bar that `minute_bar(close_secs, close)` converts from
fn ib_minute_bar(close_secs: u64, close: f64) -> super::HistoricalBar {
    super::HistoricalBar {
        date: ibapi::market_data::historical::BarTimestamp::DateTime(
            time::OffsetDateTime::from_unix_timestamp(close_secs as i64 - 60).unwrap(),
        ),
        open: 100.0,
        high: 101.0,
        low: 99.0,
        close,
        volume: Some(5.0),
        ..Default::default()
    }
}

fn unix_time(secs: i64) -> time::OffsetDateTime {
    time::OffsetDateTime::from_unix_timestamp(secs).unwrap()
}

fn convert(ib_bar: &super::HistoricalBar) -> anyhow::Result<Bar> {
    super::ib_bar_to_nautilus_bar(
        ib_bar,
        minute_bar_type(),
        super::IbPriceConverter::new(2),
        0,
    )
}

fn dispatch(
    state: &mut super::HistoricalBarStreamState,
    handle_revised_bars: bool,
    update: HistoricalDataFrame,
) -> Vec<Bar> {
    let mut published = Vec::new();
    let sent =
        super::dispatch_historical_update(state, handle_revised_bars, update, convert, |bar| {
            published.push(bar);
            true
        })
        .unwrap();
    assert!(sent);
    published
}

// Bars of 1970 have ended on the local clock, so each update completes its bar
#[rstest]
fn test_historical_bar_update_after_close_completes_forming_bar() {
    let mut state = historical_bar_stream_state();

    let batch = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(60, 100.1), ib_minute_bar(120, 100.2)]),
    );
    let forming_end = state.completion.forming_end();
    let finals = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(120, 100.3)),
    );

    assert_eq!(batch, vec![minute_bar(60, "100.10")]);
    assert_eq!(forming_end, Some(unix_time(120)));
    assert_eq!(finals, vec![minute_bar(120, "100.30")]);
    assert_eq!(state.completion.forming_end(), None);
    assert_eq!(state.last_sent_ns, Some(secs(120.0)));
}

#[rstest]
fn test_historical_bar_late_partial_completes_before_final_update() {
    let close_secs = time::OffsetDateTime::now_utc().unix_timestamp() as u64 - 1;
    let mut state = historical_bar_stream_state();
    let partial = ib_minute_bar(close_secs, 100.1);
    let mut final_bar = ib_minute_bar(close_secs, 100.3);
    final_bar.volume = Some(13.0);

    let batch = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(close_secs, 100.0)]),
    );
    // A partial processed after the close completes the bar and advances the watermark,
    // so a later update with the same timestamp cannot replace it.
    let partial = dispatch(&mut state, false, HistoricalDataFrame::Update(partial));
    let final_update = dispatch(&mut state, false, HistoricalDataFrame::Update(final_bar));

    // The synthetic close is just behind the clock, and conversion aligns it to the UTC minute.
    let expected = minute_bar(close_secs - close_secs % 60, "100.10");
    assert_eq!(batch, []);
    assert_eq!(partial, [expected]);
    assert_eq!(final_update, []);
    assert_eq!(state.completion.forming_end(), None);
    assert_eq!(state.last_sent_ns, Some(expected.ts_event));
}

#[rstest]
fn test_regression_historical_bar_reopen_skips_already_completed_bar() {
    let mut state = historical_bar_stream_state();
    let mut published = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(120, 100.2)]),
    );
    published.extend(dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(120, 100.3)),
    ));
    state.begin_subscription(MINUTE_NS);
    published.extend(dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![
            ib_minute_bar(120, 100.3),
            ib_minute_bar(180, 100.4),
            ib_minute_bar(240, 100.5),
        ]),
    ));

    assert_eq!(
        published,
        [minute_bar(120, "100.30"), minute_bar(180, "100.40")]
    );
}

#[rstest]
fn test_historical_bar_forming_fallback_publishes_once() {
    let mut state = historical_bar_stream_state();
    dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(60, 100.1), ib_minute_bar(120, 100.2)]),
    );

    let expired = state.expire_forming(unix_time(130), convert).unwrap();
    let repeated = state.expire_forming(unix_time(130), convert).unwrap();
    let mut published = Vec::new();
    super::send_bars(&mut state.last_sent_ns, expired, |bar| {
        published.push(bar);
        true
    });
    let late_final = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(120, 100.3)),
    );
    let next = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(180, 100.4)),
    );

    assert_eq!(repeated, None);
    assert_eq!(published, vec![minute_bar(120, "100.20")]);
    assert_eq!(late_final, vec![minute_bar(120, "100.30")]);
    assert_eq!(next, vec![minute_bar(180, "100.40")]);
    assert_eq!(state.last_sent_ns, Some(secs(180.0)));
}

#[rstest]
fn test_historical_bar_forming_before_its_grace_does_not_expire() {
    let mut state = historical_bar_stream_state();
    dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(120, 100.1)]),
    );

    let now = unix_time(129);
    let expired = state.expire_forming(now, convert).unwrap();
    let wait = state.forming_expiry_wait(now);

    assert_eq!(expired, None);
    assert_eq!(wait, Some(Duration::from_secs(1)));
}

#[rstest]
fn test_historical_bar_first_subscription_starts_one_bar_before_first_start() {
    let mut state = historical_bar_stream_state();
    state.first_start_ns = secs(120.0);

    let request_start_ns = state.begin_subscription(MINUTE_NS);

    assert_eq!(state.resume_ns, secs(120.0));
    assert_eq!(request_start_ns, secs(60.0));
}

#[rstest]
fn test_historical_bar_repeated_resubscribe_keeps_resume_point() {
    let mut state = historical_bar_stream_state();
    state.begin_subscription(MINUTE_NS);
    dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(60, 100.0)),
    );

    let first_retry = state.begin_subscription(MINUTE_NS);
    let second_retry = state.begin_subscription(MINUTE_NS);

    assert_eq!(first_retry, secs(0.0));
    assert_eq!(second_retry, secs(0.0));
    assert_eq!(state.resume_ns, secs(60.0));
}

// Holds a revision of the bar closing at 120 s, resubscribes, and replays a batch whose bar
// for it carries its final values
#[rstest]
fn test_historical_bar_resubscribe_publishes_replayed_final() {
    let mut state = historical_bar_stream_state();
    dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(60, 100.0), ib_minute_bar(120, 100.1)]),
    );

    let request_start_ns = state.begin_subscription(MINUTE_NS);
    let expired = state.expire_forming(unix_time(130), convert).unwrap();
    let replayed = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![
            ib_minute_bar(60, 100.0),
            ib_minute_bar(120, 100.2),
            ib_minute_bar(180, 100.3),
        ]),
    );

    assert_eq!(request_start_ns, secs(0.0));
    assert_eq!(expired, None);
    assert_eq!(replayed, vec![minute_bar(120, "100.20")]);
    assert_eq!(state.completion.forming_end(), Some(unix_time(180)));
}

#[rstest]
fn test_historical_bar_revised_resubscribe_resends_last_sent_bar() {
    let mut state = historical_bar_stream_state();
    state.begin_subscription(MINUTE_NS);
    dispatch(
        &mut state,
        true,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(180, 100.1), ib_minute_bar(240, 100.15)]),
    );

    let request_start_ns = state.begin_subscription(MINUTE_NS);
    let sent = dispatch(
        &mut state,
        true,
        HistoricalDataFrame::Bars(vec![
            ib_minute_bar(120, 100.0),
            ib_minute_bar(180, 100.1),
            ib_minute_bar(240, 100.2),
            ib_minute_bar(300, 100.3),
        ]),
    );

    assert_eq!(request_start_ns, secs(180.0));
    assert_eq!(
        sent,
        vec![minute_bar(240, "100.20"), minute_bar(300, "100.30")]
    );
    assert_eq!(state.last_sent_ns, Some(secs(300.0)));
}

// A 10182, a 1101, a reconnect, or the library's reopen after a 10182 marks a gap the reopened
// request replays, so a bar the grace completed from values before it is rewound for
// correction; a lag or another notice leaves it as published
#[rstest]
#[case::reconnect(Ok(SubscriptionItem::Gap(Gap::Reconnected)), true)]
#[case::live_updates_lost(Ok(SubscriptionItem::Gap(Gap::LiveUpdatesLost)), true)]
#[case::farm_break(
    Ok(SubscriptionItem::Notice(notice(LIVE_UPDATES_DISCONNECTED_CODE, "ended"))),
    true
)]
#[case::data_lost(Ok(SubscriptionItem::Notice(notice(1101, "data lost"))), true)]
#[case::lag(Ok(SubscriptionItem::Gap(Gap::Lagged { skipped: 3 })), false)]
#[case::farm_ok(
    Ok(SubscriptionItem::Notice(notice(2106, "HMDS data farm connection is OK"))),
    false
)]
#[tokio::test]
async fn test_historical_bar_stream_rewinds_expired_bars_after_gap(
    #[case] item: Result<SubscriptionItem<HistoricalDataFrame>, ibapi::Error>,
    #[case] rewinds: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let _socket = accept_fake_tws(&listener).await;
        let _ = done_rx.await;
    });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let context = stream_context(
        &client,
        sender,
        &cancellation_token,
        minute_bar_type().instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let mut state = historical_bar_stream_state();
    let expired = minute_bar(60, "100.00");
    state.expired = Some(expired);
    let stream_state = Arc::new(tokio::sync::Mutex::new(state));
    let mut subscription = futures_util::stream::iter([item]);

    let action = super::process_historical_bar_stream(
        &mut subscription,
        &context,
        minute_bar_type(),
        false,
        Arc::clone(&stream_state),
        Arc::default(),
        disabled_monitor(),
    )
    .await
    .unwrap();
    client.disconnect().await;
    done_tx.send(()).unwrap();
    server.await.unwrap();

    let state = stream_state.lock().await;
    assert!(matches!(action, StreamAction::Ended));
    assert_eq!(state.last_sent_ns, rewinds.then(|| secs(60.0)));
    assert_eq!(state.rewound, rewinds.then_some(expired));
    assert_eq!(state.expired, (!rewinds).then_some(expired));
}

#[rstest]
#[tokio::test]
async fn test_historical_bar_stream_holds_forming_bar_from_interrupted_batch() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let _socket = accept_fake_tws(&listener).await;
        let _ = done_rx.await;
    });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let cancellation = CancellationToken::new();
    let context = stream_context(
        &client,
        sender,
        &cancellation,
        minute_bar_type().instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let items = [
        Ok(SubscriptionItem::Notice(notice(
            LIVE_UPDATES_DISCONNECTED_CODE,
            "ended",
        ))),
        Ok(SubscriptionItem::Data(HistoricalDataFrame::Bars(vec![
            ib_minute_bar(120, 100.1),
            ib_minute_bar(180, 100.2),
        ]))),
    ];
    let mut subscription = stream::iter(items).chain(stream::pending());
    let opened = Arc::new(tokio::sync::Notify::new());
    opened.notify_one();
    let state = Arc::new(tokio::sync::Mutex::new(historical_bar_stream_state()));
    let process = super::process_historical_bar_stream(
        &mut subscription,
        &context,
        minute_bar_type(),
        false,
        Arc::clone(&state),
        Arc::clone(&opened),
        disabled_monitor(),
    );
    tokio::pin!(process);
    tokio::time::pause();
    assert!(poll!(&mut process).is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(poll!(&mut process).is_pending());
    cancellation.cancel();
    assert!(matches!(process.await.unwrap(), StreamAction::Stop));
    client.disconnect().await;
    done_tx.send(()).unwrap();
    server.await.unwrap();

    let DataEvent::Data(Data::Bar(bar)) = receiver.try_recv().unwrap() else {
        panic!("expected the completed bar from the interrupted batch");
    };
    assert_eq!(bar, minute_bar(120, "100.10"));
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(
        state.lock().await.completion.forming_end(),
        Some(unix_time(180))
    );
}

#[rstest]
#[case::late_correction(Some(0), false, false, &[(120, "100.10"), (120, "100.20"), (180, "100.30")])]
#[case::forming_update(Some(0), true, false, &[(120, "100.10"), (120, "100.20")])]
#[case::uninterrupted(None, false, false, &[(120, "100.10"), (120, "100.20"), (180, "100.30")])]
#[case::other_request(Some(1), false, false, &[(120, "100.10"), (120, "100.20"), (180, "100.30")])]
#[case::revised(Some(0), false, true, &[(120, "100.10"), (120, "100.20"), (180, "100.30"), (180, "100.30"), (240, "100.40")])]
#[tokio::test]
async fn test_historical_bar_stream_orders_buffered_updates(
    #[case] notice_offset: Option<i32>,
    #[case] forming: bool,
    #[case] revised: bool,
    #[case] expected: &[(u64, &str)],
) {
    use ibapi::{contracts::Contract, notices::NoticeEvent};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (queue_tx, queue_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let (recover_tx, recover_rx) = tokio::sync::oneshot::channel();
    let reopens = notice_offset == Some(0);
    let other_request = notice_offset == Some(1);
    let recover_after_close = reopens && !forming;
    let forming_open = time::OffsetDateTime::now_utc().unix_timestamp() + 120;

    let server = tokio::spawn(async move {
        let mut socket = accept_fake_tws(&listener).await;
        let request = read_ib_frame(&mut socket).await.unwrap();
        assert_eq!(frame_message_id(&request), 220);
        let id = proto_varint_value(&request[5..]);
        for frame in historical_batch_frames(id, &[(60, 100.1)]) {
            socket.write_all(&frame).await.unwrap();
        }

        queue_rx.await.unwrap();
        let notice_id = if other_request {
            let other = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&other), 220);
            Some(proto_varint_value(&other[5..]))
        } else {
            notice_offset.map(|_| id)
        };

        if reopens {
            socket
                .write_all(&error_frame(
                    -1,
                    2105,
                    "HMDS data farm connection is broken:cashhmds",
                ))
                .await
                .unwrap();
        }
        let updates = if forming {
            [(forming_open, 100.3), (forming_open, 100.4)]
        } else {
            [(60, 100.2), (120, 100.3)]
        };

        for (open, close) in updates {
            socket
                .write_all(&historical_update_frame(id, open, close))
                .await
                .unwrap();
        }

        if let Some(notice_id) = notice_id {
            socket
                .write_all(&error_frame(
                    notice_id,
                    10182,
                    "Failed to request live updates (disconnected).",
                ))
                .await
                .unwrap();
        }
        socket
            .write_all(&error_frame(
                -1,
                2104,
                "Market data farm connection is OK:cashfarm",
            ))
            .await
            .unwrap();

        if reopens {
            if recover_after_close {
                recover_rx.await.unwrap();
            }
            socket
                .write_all(&error_frame(
                    -1,
                    2106,
                    "HMDS data farm connection is OK:cashhmds",
                ))
                .await
                .unwrap();
            let cancel = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&cancel), 225);
            assert_eq!(proto_varint_value(&cancel[5..]), id);
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 220);
            let replay = if revised {
                vec![(60, 100.2), (120, 100.3), (180, 100.4)]
            } else if forming {
                vec![(60, 100.2), (forming_open, 100.4)]
            } else {
                vec![(60, 100.2), (120, 100.3), (forming_open, 100.4)]
            };

            for frame in historical_batch_frames(proto_varint_value(&request[5..]), &replay) {
                socket.write_all(&frame).await.unwrap();
            }
        }
        let _ = done_rx.await;
    });

    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let cancellation = CancellationToken::new();
    let context = stream_context(
        &client,
        sender,
        &cancellation,
        minute_bar_type().instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let state = Arc::new(tokio::sync::Mutex::new(historical_bar_stream_state()));
    let opened = parking_lot::Mutex::new(None);
    let contract = Contract::stock("SPX").build();
    let mut fence = Some(client.notice_stream());
    let items = crate::common::resubscribing::resubscribing(&client, &opened, || {
        let (client, contract, state) = (&client, &contract, &state);
        async move {
            state.lock().await.begin_subscription(MINUTE_NS);
            client.historical_data(contract, BarSize::Min).duration(1.days()).subscribe_with_updates().await
        }
    })
    .enumerate()
    .then(|(index, item)| {
        let fence = if index == 1 { fence.take() } else { None };
        async move {
            // Keep the consumer on the initial batch's End until all wire updates are routed.
            if let Some(mut notices) = fence {
                loop {
                    if matches!(notices.next().await.unwrap(), NoticeEvent::Notice(notice) if notice.code == 2104) {
                        break;
                    }
                }
            }
            item
        }
    });
    let mut subscription = Box::pin(items.take(if reopens { 8 } else { 4 }));
    let other_contract = Contract::stock("AAPL").build();
    let collect = async {
        let first = receiver.recv().await.unwrap();
        let _other = if other_request {
            Some(
                client
                    .historical_data(&other_contract, BarSize::Min)
                    .duration(1.days())
                    .subscribe_with_updates()
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        queue_tx.send(()).unwrap();
        let mut recover = recover_after_close.then_some(recover_tx);
        let mut event = Some(first);
        let mut published = Vec::new();

        while let Some(current) = event {
            let DataEvent::Data(Data::Bar(bar)) = current else {
                panic!("expected a bar, was {current:?}");
            };
            published.push(bar);
            // The correction must be published before farm recovery releases the reopen.
            if bar.ts_event == secs(180.0)
                && let Some(recover) = recover.take()
            {
                recover.send(()).unwrap();
            }
            event = receiver.recv().await;
        }
        published
    };
    let process_state = Arc::clone(&state);
    let process = async move {
        super::process_historical_bar_stream(
            &mut subscription,
            &context,
            minute_bar_type(),
            revised,
            Arc::clone(&process_state),
            Arc::default(),
            disabled_monitor(),
        )
        .await
        .unwrap()
    };
    let (published, action) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(collect, process)
    })
    .await
    .unwrap();
    done_tx.send(()).unwrap();
    client.disconnect().await;
    server.await.unwrap();

    assert!(matches!(action, StreamAction::Ended));
    let expected: Vec<_> = expected
        .iter()
        .map(|&(close_time, close)| {
            let mut bar = minute_bar(close_time, close);
            bar.open = bar.close;
            bar.high = bar.close;
            bar.low = bar.close;
            bar.volume = Quantity::from(100);
            bar
        })
        .collect();
    assert_eq!(published, expected);
}

// Publishes the bar the grace completes at `now_secs`, as the stream loop does
fn publish_expired(state: &mut super::HistoricalBarStreamState, now_secs: u64) -> Vec<Bar> {
    let expired = state
        .expire_forming(unix_time(now_secs as i64), convert)
        .unwrap();
    let mut published = Vec::new();
    let sent = super::send_bars(&mut state.last_sent_ns, expired, |bar| {
        published.push(bar);
        true
    });
    assert!(sent);
    published
}

#[rstest]
#[case::unchanged(&[100.2], &[])]
#[case::corrected(&[100.3], &["100.30"])]
#[case::several(&[100.3, 100.3, 100.2], &["100.30", "100.20"])]
fn test_historical_bar_late_updates_correct_grace_completed_bar(
    #[case] updates: &[f64],
    #[case] expected: &[&str],
) {
    let mut state = historical_bar_stream_state();
    dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(120, 100.2)]),
    );

    let grace = publish_expired(&mut state, 130);
    let corrections: Vec<Bar> = updates
        .iter()
        .flat_map(|&close| {
            let update = HistoricalDataFrame::Update(ib_minute_bar(120, close));
            dispatch(&mut state, false, update)
        })
        .collect();

    let expected: Vec<Bar> = expected
        .iter()
        .map(|close| minute_bar(120, close))
        .collect();
    assert_eq!(grace, [minute_bar(120, "100.20")]);
    assert_eq!(corrections, expected);
    assert_eq!(state.last_sent_ns, Some(secs(120.0)));
}

#[rstest]
fn test_historical_bar_only_latest_grace_completed_bar_stays_correctable() {
    // Closes far ahead of the local clock, so an update leaves its bar forming
    const CLOSE: u64 = 4_000_000_020;
    let mut state = historical_bar_stream_state();
    dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(CLOSE, 100.1)]),
    );

    let first = publish_expired(&mut state, CLOSE + 10);
    let forming = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(CLOSE + 60, 100.2)),
    );
    let second = publish_expired(&mut state, CLOSE + 70);
    let late_first = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(CLOSE, 100.3)),
    );
    let late_second = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(CLOSE + 60, 100.4)),
    );
    state.rewind_expired(super::HistoricalBarSize::Min);
    state.begin_subscription(MINUTE_NS);
    let replayed = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![
            ib_minute_bar(CLOSE, 100.3),
            ib_minute_bar(CLOSE + 60, 100.5),
            ib_minute_bar(CLOSE + 120, 100.6),
        ]),
    );

    assert_eq!(first, [minute_bar(CLOSE, "100.10")]);
    assert_eq!(forming, []);
    assert_eq!(second, [minute_bar(CLOSE + 60, "100.20")]);
    assert_eq!(late_first, []);
    assert_eq!(late_second, [minute_bar(CLOSE + 60, "100.40")]);
    assert_eq!(replayed, [minute_bar(CLOSE + 60, "100.50")]);
}

#[rstest]
fn test_historical_bar_later_bar_ends_correction_of_grace_completed_bar() {
    let mut state = historical_bar_stream_state();
    dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![ib_minute_bar(120, 100.1)]),
    );

    let grace = publish_expired(&mut state, 130);
    let later = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(180, 100.2)),
    );
    let late = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Update(ib_minute_bar(120, 100.3)),
    );
    state.rewind_expired(super::HistoricalBarSize::Min);
    state.begin_subscription(MINUTE_NS);
    let replayed = dispatch(
        &mut state,
        false,
        HistoricalDataFrame::Bars(vec![
            ib_minute_bar(120, 100.3),
            ib_minute_bar(180, 100.2),
            ib_minute_bar(240, 100.4),
        ]),
    );

    assert_eq!(grace, [minute_bar(120, "100.10")]);
    assert_eq!(later, [minute_bar(180, "100.20")]);
    assert_eq!(late, []);
    assert_eq!(replayed, []);
}

// An update that leaves a later bar forming publishes nothing, so the reconnect replay can still
// correct the grace-completed bar
#[rstest]
#[case::unchanged(100.1, &[])]
#[case::corrected(100.2, &["100.20"])]
#[tokio::test]
async fn test_historical_bar_stream_corrects_grace_completed_bar_after_reconnect(
    #[case] replayed_final: f64,
    #[case] expected: &[&str],
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let _socket = accept_fake_tws(&listener).await;
        let _ = done_rx.await;
    });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let cancellation = CancellationToken::new();
    let context = stream_context(
        &client,
        sender,
        &cancellation,
        minute_bar_type().instrument_id(),
        IbPriceConverter::new(2),
        0,
    );
    let (item_tx, item_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = Box::pin(stream::unfold(item_rx, |mut item_rx| async move {
        item_rx.recv().await.map(|item| (item, item_rx))
    }));
    let forming_close = (time::OffsetDateTime::now_utc().unix_timestamp() as u64 / 60 + 60) * 60;
    let state = Arc::new(tokio::sync::Mutex::new(historical_bar_stream_state()));
    let process = super::process_historical_bar_stream(
        &mut subscription,
        &context,
        minute_bar_type(),
        false,
        Arc::clone(&state),
        Arc::default(),
        disabled_monitor(),
    );
    let drive = async {
        let data = |frame| Ok::<_, ibapi::Error>(SubscriptionItem::Data(frame));
        item_tx
            .send(data(HistoricalDataFrame::Bars(vec![ib_minute_bar(
                120, 100.1,
            )])))
            .unwrap();
        let grace = receiver.recv().await.unwrap();
        item_tx
            .send(data(HistoricalDataFrame::Update(ib_minute_bar(
                forming_close,
                100.3,
            ))))
            .unwrap();
        state.lock().await.begin_subscription(MINUTE_NS);
        item_tx
            .send(Ok(SubscriptionItem::Gap(Gap::Reconnected)))
            .unwrap();
        item_tx
            .send(data(HistoricalDataFrame::Bars(vec![
                ib_minute_bar(120, replayed_final),
                ib_minute_bar(forming_close, 100.3),
            ])))
            .unwrap();
        drop(item_tx);
        grace
    };

    let (action, grace) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(process, drive)
    })
    .await
    .unwrap();
    client.disconnect().await;
    done_tx.send(()).unwrap();
    server.await.unwrap();

    let mut published = vec![grace];
    while let Ok(event) = receiver.try_recv() {
        published.push(event);
    }
    let published: Vec<Bar> = published
        .into_iter()
        .map(|event| match event {
            DataEvent::Data(Data::Bar(bar)) => bar,
            event => panic!("expected a bar, was {event:?}"),
        })
        .collect();
    let expected: Vec<Bar> = std::iter::once(&"100.10")
        .chain(expected)
        .map(|close| minute_bar(120, close))
        .collect();
    assert!(matches!(action.unwrap(), StreamAction::Ended));
    assert_eq!(published, expected);
}

#[rstest]
fn test_send_bars_records_latest_close() {
    let mut state = historical_bar_stream_state();

    let sent = super::send_bars(
        &mut state.last_sent_ns,
        [minute_bar(180, "100.10"), minute_bar(120, "100.00")],
        |_| true,
    );

    assert!(sent);
    assert_eq!(state.last_sent_ns, Some(secs(180.0)));
}
