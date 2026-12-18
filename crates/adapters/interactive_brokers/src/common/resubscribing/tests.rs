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

//! Each stream kind reopens after a 1101, and every kind reopens after a lag of the notice stream.
//! A 1102, a reconnect, and a 10182 leave the reopen to the library. The rows are in the module
//! doc of [`super`].

use std::{
    fmt::Debug,
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use ibapi::{
    Client, Error,
    accounts::{AccountId, PnL},
    contracts::Contract,
    market_data::{
        IgnoreSize, SmartDepth, TradingHours,
        historical::{
            BarSize, HistoricalDataFrame, ToDuration, WhatToShow as HistoricalWhatToShow,
        },
        realtime::{
            Bar, MarketDepths, TickBidAsk, TickLast, TickTypes, WhatToShow as RealtimeWhatToShow,
        },
    },
    notices::NoticeEvent,
    subscriptions::{Gap, Resubscribable, Subscription, SubscriptionItem},
};
use parking_lot::Mutex;
use rstest::rstest;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::oneshot,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::resubscribing;
use crate::stubs::{
    accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_double_field,
    proto_frame, proto_varint_field, proto_varint_value, read_ib_frame,
};

const DATA_LOST: &str = "Connectivity between IB and TWS has been restored- data lost.";
const DATA_MAINTAINED: &str = "Connectivity between IB and TWS has been restored- data maintained.";

fn contract() -> Contract {
    Contract::forex("EUR", "USD").build()
}

fn tick_price_frame(request_id: i32) -> Vec<u8> {
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as u64);
    proto_varint_field(&mut body, 2, 1);
    proto_double_field(&mut body, 3, 1.0950);
    proto_bytes_field(&mut body, 4, b"1000000");
    proto_frame(201, &body)
}

// A frame of the client, by message ID and request ID
type Request = (i32, i32);

fn request_of(frame: &[u8]) -> Request {
    (frame_message_id(frame), proto_varint_value(&frame[5..]))
}

// Reads the stream's request and writes the frames `notice` gives for its request ID, then `data`
// for that request, then reads `later` more requests. Sends the requests read to `seen` once it has
// read them, and returns them when the client disconnects.
async fn serve_notice(
    listener: tokio::net::TcpListener,
    notice: impl FnOnce(i32) -> Vec<u8>,
    data: Option<fn(i32) -> Vec<u8>>,
    later: usize,
    seen: tokio::sync::oneshot::Sender<Vec<Request>>,
) -> Vec<Request> {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    let mut requests = vec![request_of(&request)];
    socket.write_all(&notice(requests[0].1)).await.unwrap();
    if let Some(data) = data {
        socket.write_all(&data(requests[0].1)).await.unwrap();
    }

    while requests.len() <= later {
        let frame = read_ib_frame(&mut socket).await.unwrap();
        requests.push(request_of(&frame));
    }
    seen.send(requests.clone()).unwrap();
    while let Some(frame) = read_ib_frame(&mut socket).await {
        requests.push(request_of(&frame));
    }
    requests
}

fn message_ids(requests: &[Request]) -> Vec<i32> {
    requests.iter().map(|request| request.0).collect()
}

// A 1101 after the request: the stream yields it as a notice, cancels the request, and sends the
// request again on the next poll
async fn check_reopens_after_data_lost<T, F, Fut>(open: F, request: i32, cancel: i32)
where
    T: Resubscribable + Send + Sync + 'static,
    F: Fn(Arc<Client>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Subscription<T>, Error>> + Send,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(serve_notice(
        listener,
        |_| error_frame(-1, 1101, DATA_LOST),
        None,
        2,
        seen_tx,
    ));
    let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
    let opened = Mutex::new(None);
    let mut items = resubscribing(&client, &opened, || open(Arc::clone(&client)));

    let marker = futures_util::StreamExt::next(&mut items).await;
    // The reopened request goes out when the stream is polled again, and no item follows
    let requests = tokio::select! {
        item = futures_util::StreamExt::next(&mut items) => panic!("unexpected item {:?}", item.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))),
        requests = seen_rx => requests.unwrap(),
    };
    drop(items);
    client.disconnect().await;
    let all_requests = server.await.unwrap();

    assert!(
        matches!(&marker, Some(Ok(SubscriptionItem::Notice(notice))) if notice.code == 1101 && notice.message == DATA_LOST),
        "{:?}",
        marker.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))
    );
    assert_eq!(message_ids(&requests), vec![request, cancel, request]);
    // The cancel names the first request, and the replacement is a new one
    assert_eq!(requests[1].1, requests[0].1);
    assert_ne!(requests[2].1, requests[0].1);
    assert_eq!(all_requests, requests);
}

#[rstest]
#[case::writer_released(false)]
#[case::client_disconnects(true)]
#[tokio::test]
async fn test_unsubscribe_during_depth_recovery_cancel(#[case] disconnect: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (blocked_tx, blocked_rx) = oneshot::channel();
    let (mut release_tx, release_rx) = oneshot::channel();
    let gate = Arc::new(Mutex::new(Some((blocked_tx, release_rx))));
    let (client, mut socket) = tokio::join!(
        Client::builder()
            .client_id(7)
            .connector(move || {
                let (blocked, release) = gate.lock().take().unwrap();
                async move {
                    Ok(DepthCancelWriteGate {
                        socket: TcpStream::connect(address).await?,
                        blocked: Some(blocked),
                        release: Some(release),
                    })
                }
            })
            .connect(),
        accept_fake_tws(&listener),
    );
    let client = Arc::new(client.unwrap());
    let unsubscribe = CancellationToken::new();

    let stream_task = tokio::spawn({
        let client = Arc::clone(&client);
        let unsubscribe = unsubscribe.clone();
        async move {
            let opened = Mutex::new(None);
            let contract = contract();
            let mut items = resubscribing(&client, &opened, || {
                client.market_depth(&contract, 5).subscribe()
            });
            tokio::select! {
                biased;
                () = unsubscribe.cancelled() => {}
                _ = futures_util::StreamExt::next(&mut items) => panic!("Recovery finished before unsubscribe"),
            }
        }
    });

    let first = read_ib_frame(&mut socket).await.unwrap();
    let (request_type, request_id) = request_of(&first);
    socket
        .write_all(&error_frame(-1, 1101, DATA_LOST))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), blocked_rx)
        .await
        .expect("recovery must start writing the depth cancel")
        .unwrap();
    unsubscribe.cancel();
    timeout(Duration::from_secs(5), stream_task)
        .await
        .expect("unsubscribe must finish while the cancel writer is held")
        .unwrap();

    let mut requests = Vec::new();

    if disconnect {
        timeout(Duration::from_secs(5), client.disconnect())
            .await
            .expect("shutdown must finish while the cancel writer is held");
        timeout(Duration::from_secs(5), release_tx.closed())
            .await
            .expect("shutdown must release the blocked writer");
    } else {
        release_tx.send(()).unwrap();

        if let Ok(Some(frame)) = timeout(Duration::from_secs(2), read_ib_frame(&mut socket)).await {
            requests.push(request_of(&frame));
        }
        client.disconnect().await;
    }

    while let Some(frame) = read_ib_frame(&mut socket).await {
        requests.push(request_of(&frame));
    }

    assert_eq!(request_type, 210);
    let expected = if disconnect {
        vec![]
    } else {
        vec![(211, request_id)]
    };
    assert_eq!(requests, expected);
}

struct DepthCancelWriteGate {
    socket: TcpStream,
    blocked: Option<oneshot::Sender<()>>,
    release: Option<oneshot::Receiver<()>>,
}

impl AsyncRead for DepthCancelWriteGate {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for DepthCancelWriteGate {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.len() >= 8
            && frame_message_id(&buf[4..]) == 211
            && let Some(release) = &mut self.release
        {
            let released = Pin::new(release).poll(cx);

            if let Some(blocked) = self.blocked.take() {
                blocked.send(()).unwrap();
            }
            ready!(released).unwrap();
            self.release = None;
        }
        Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    MarketData,
    TickLast,
    TickBidAsk,
    RealtimeBars,
    HistoricalBars,
    MarketDepth,
    Pnl,
}

#[rstest]
#[case::market_data(Kind::MarketData, 201, 202)]
#[case::tick_by_tick_last(Kind::TickLast, 297, 298)]
#[case::tick_by_tick_bid_ask(Kind::TickBidAsk, 297, 298)]
#[case::realtime_bars(Kind::RealtimeBars, 250, 251)]
#[case::historical_bars_with_updates(Kind::HistoricalBars, 220, 225)]
#[case::market_depth(Kind::MarketDepth, 210, 211)]
#[case::pnl(Kind::Pnl, 292, 293)]
#[tokio::test]
async fn test_stream_reopens_after_data_lost(
    #[case] kind: Kind,
    #[case] request: i32,
    #[case] cancel: i32,
) {
    let check = async {
        match kind {
            Kind::MarketData => {
                check_reopens_after_data_lost::<TickTypes, _, _>(
                    |client| async move {
                        client
                            .market_data(&contract())
                            .streaming()
                            .subscribe()
                            .await
                    },
                    request,
                    cancel,
                )
                .await;
            }
            Kind::TickLast => {
                check_reopens_after_data_lost::<TickLast, _, _>(
                    |client| async move { client.tick_by_tick(&contract()).last().await },
                    request,
                    cancel,
                )
                .await;
            }
            Kind::TickBidAsk => {
                check_reopens_after_data_lost::<TickBidAsk, _, _>(
                    |client| async move {
                        client
                            .tick_by_tick(&contract())
                            .bid_ask(IgnoreSize::No)
                            .await
                    },
                    request,
                    cancel,
                )
                .await;
            }
            Kind::RealtimeBars => {
                check_reopens_after_data_lost::<Bar, _, _>(
                    |client| async move {
                        client
                            .realtime_bars(&contract())
                            .what_to_show(RealtimeWhatToShow::MidPoint)
                            .trading_hours(TradingHours::Extended)
                            .subscribe()
                            .await
                    },
                    request,
                    cancel,
                )
                .await;
            }
            Kind::HistoricalBars => {
                check_reopens_after_data_lost::<
                    ibapi::market_data::historical::HistoricalDataFrame,
                    _,
                    _,
                >(
                    |client| async move {
                        client
                            .historical_data(&contract(), BarSize::Min)
                            .duration(3600.seconds())
                            .what_to_show(HistoricalWhatToShow::MidPoint)
                            .trading_hours(TradingHours::Extended)
                            .subscribe_with_updates()
                            .await
                    },
                    request,
                    cancel,
                )
                .await;
            }
            Kind::MarketDepth => {
                check_reopens_after_data_lost::<MarketDepths, _, _>(
                    |client| async move {
                        client
                            .market_depth(&contract(), 5)
                            .smart_depth(SmartDepth::No)
                            .subscribe()
                            .await
                    },
                    request,
                    cancel,
                )
                .await;
            }
            Kind::Pnl => {
                check_reopens_after_data_lost::<PnL, _, _>(
                        |client| async move {
                            client.pnl(AccountId("DU123".to_string())).subscribe().await
                        },
                        request,
                        cancel,
                    )
                    .await;
            }
        }
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must reopen");
}

// A 1102 leaves the request open: the item after it is the data of the first request, and the
// client writes no cancel or second request
#[tokio::test]
async fn test_stream_stays_open_after_data_maintained() {
    let check = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen_tx, _seen_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(serve_notice(
            listener,
            |_| error_frame(-1, 1102, DATA_MAINTAINED),
            Some(tick_price_frame),
            0,
            seen_tx,
        ));
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || {
            let client = Arc::clone(&client);
            async move {
                client
                    .market_data(&contract())
                    .streaming()
                    .subscribe()
                    .await
            }
        });

        let item = futures_util::StreamExt::next(&mut items).await;
        drop(items);
        client.disconnect().await;
        let requests = server.await.unwrap();

        assert!(
            matches!(
                &item,
                Some(Ok(SubscriptionItem::Data(TickTypes::PriceSize(_))))
            ),
            "{:?}",
            item.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))
        );
        assert_eq!(message_ids(&requests), vec![201]);
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must yield the data");
}

async fn market_data(client: Arc<Client>) -> Result<Subscription<TickTypes>, Error> {
    client
        .market_data(&contract())
        .streaming()
        .subscribe()
        .await
}

// A lag of the notice stream may have evicted a 1101: the stream yields the lag as its marker,
// cancels the request, and sends it again
#[tokio::test]
async fn test_stream_reopens_after_notice_lag() {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    const NOTICES: usize = 1_100;
    // ibapi's capacity of the notice fan-out, whatever the client's channel capacity
    const NOTICE_CAPACITY: usize = 1_024;
    const SENT: &str = "Test notices sent";

    let check = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (consumed_tx, consumed_rx) = tokio::sync::oneshot::channel::<()>();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            let mut requests = vec![request_of(&request)];
            socket
                .write_all(&tick_price_frame(requests[0].1))
                .await
                .unwrap();
            consumed_rx.await.unwrap();

            for _ in 0..NOTICES {
                socket
                    .write_all(&error_frame(
                        -1,
                        2104,
                        "Market data farm connection is OK:usfarm",
                    ))
                    .await
                    .unwrap();
            }
            socket
                .write_all(&error_frame(-1, 2104, SENT))
                .await
                .unwrap();
            while requests.len() < 3 {
                let frame = read_ib_frame(&mut socket).await.unwrap();
                requests.push(request_of(&frame));
            }
            seen_tx.send(requests.clone()).unwrap();
            while let Some(frame) = read_ib_frame(&mut socket).await {
                requests.push(request_of(&frame));
            }
            requests
        });
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || market_data(Arc::clone(&client)));
        let mut observer = client.notice_stream();

        let first = items.next().await;
        consumed_tx.send(()).unwrap();

        while let Some(event) = observer.next().await {
            if matches!(&event, NoticeEvent::Notice(notice) if notice.message == SENT) {
                break;
            }
        }
        let marker = items.next().await;
        let requests = tokio::select! {
            item = items.next() => panic!("unexpected item {:?}", item.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))),
            requests = seen_rx => requests.unwrap(),
        };
        drop(items);
        client.disconnect().await;
        server.await.unwrap();

        assert!(matches!(
            first,
            Some(Ok(SubscriptionItem::Data(TickTypes::PriceSize(_))))
        ));
        assert!(
            matches!(
                &marker,
                Some(Ok(SubscriptionItem::Gap(Gap::Lagged { skipped })))
                    if *skipped == (NOTICES + 1 - NOTICE_CAPACITY) as u64
            ),
            "{:?}",
            marker.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))
        );
        assert_eq!(message_ids(&requests), vec![201, 202, 201]);
        assert_eq!(requests[1].1, requests[0].1);
        assert_ne!(requests[2].1, requests[0].1);
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must reopen");
}

// After a reconnect the library reopens the request and yields `Gap::Reconnected`: one marker, one
// request on the new session, and no cancel
#[tokio::test]
async fn test_stream_leaves_a_reconnect_to_the_library() {
    use futures_util::StreamExt;

    let check = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let first = read_ib_frame(&mut socket).await.unwrap();
            drop(socket);

            let mut socket = accept_fake_tws(&listener).await;
            let mut requests = vec![request_of(&first)];
            let reopened = read_ib_frame(&mut socket).await.unwrap();
            requests.push(request_of(&reopened));
            seen_tx.send(()).unwrap();

            while let Some(frame) = read_ib_frame(&mut socket).await {
                requests.push(request_of(&frame));
            }
            requests
        });
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || market_data(Arc::clone(&client)));

        let marker = items.next().await;
        tokio::select! {
            biased;
            item = items.next() => panic!("unexpected item {:?}", item.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))),
            seen = seen_rx => seen.unwrap(),
        }
        drop(items);
        client.disconnect().await;
        let requests = server.await.unwrap();

        assert!(
            matches!(&marker, Some(Ok(SubscriptionItem::Gap(Gap::Reconnected)))),
            "{:?}",
            marker.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))
        );
        assert_eq!(message_ids(&requests), vec![201, 201]);
        assert_ne!(requests[1].1, requests[0].1);
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must reopen");
}

// Notices that are not a 1101 leave the request open: the item after them is the data of the first
// request, and the client writes no cancel or second request
#[rstest]
#[case::connectivity_lost(1100, "Connectivity between IB and TWS has been lost.")]
#[case::market_data_farm_lost(
    2110,
    "Connectivity between TWS and server is broken. It will be restored automatically."
)]
#[tokio::test]
async fn test_stream_stays_open_after_other_notices(
    #[case] code: i32,
    #[case] message: &'static str,
) {
    let check = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen_tx, _seen_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(serve_notice(
            listener,
            move |_| error_frame(-1, code, message),
            Some(tick_price_frame),
            0,
            seen_tx,
        ));
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || market_data(Arc::clone(&client)));

        let item = futures_util::StreamExt::next(&mut items).await;
        drop(items);
        client.disconnect().await;
        let requests = server.await.unwrap();

        assert!(
            matches!(
                &item,
                Some(Ok(SubscriptionItem::Data(TickTypes::PriceSize(_))))
            ),
            "{:?}",
            item.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))
        );
        assert_eq!(message_ids(&requests), vec![201]);
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must yield the data");
}

const LIVE_UPDATES_ENDED: &str = "Failed to request live updates (disconnected).";

async fn keep_up_to_date_bars(
    client: Arc<Client>,
) -> Result<Subscription<HistoricalDataFrame>, Error> {
    client
        .historical_data(&contract(), BarSize::Min)
        .duration(3600.seconds())
        .what_to_show(HistoricalWhatToShow::MidPoint)
        .trading_hours(TradingHours::Extended)
        .subscribe_with_updates()
        .await
}

fn notice_code<T>(item: &Option<Result<SubscriptionItem<T>, Error>>) -> Option<i32> {
    match item {
        Some(Ok(SubscriptionItem::Notice(notice))) => Some(notice.code),
        _ => None,
    }
}

// A 10182 ends a keep-up-to-date bar request: the stream yields it at once and keeps the ended
// clone, which holds the request while the library waits for the farms. A 1101 then reopens the
// request once: the clone's cancel goes out first, and no second cancel follows
#[rstest]
#[tokio::test]
async fn test_stream_yields_10182_then_reopens_once_after_data_lost() {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let check = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (ended_tx, ended_rx) = tokio::sync::oneshot::channel::<()>();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let first = read_ib_frame(&mut socket).await.unwrap();
            let mut requests = vec![request_of(&first)];
            socket
                .write_all(
                    &[
                        error_frame(-1, 2105, "HMDS data farm connection is broken:cashhmds"),
                        error_frame(requests[0].1, 10182, LIVE_UPDATES_ENDED),
                    ]
                    .concat(),
                )
                .await
                .unwrap();
            ended_rx.await.unwrap();
            socket
                .write_all(&error_frame(-1, 1101, DATA_LOST))
                .await
                .unwrap();
            while requests.len() < 3 {
                let frame = read_ib_frame(&mut socket).await.unwrap();
                requests.push(request_of(&frame));
            }
            seen_tx.send(requests.clone()).unwrap();
            while let Some(frame) = read_ib_frame(&mut socket).await {
                requests.push(request_of(&frame));
            }
            requests
        });
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || {
            keep_up_to_date_bars(Arc::clone(&client))
        });

        let ended = items.next().await;
        let held = opened.lock().is_some();
        ended_tx.send(()).unwrap();
        let data_lost = items.next().await;
        let requests = tokio::select! {
            item = items.next() => panic!("unexpected item {:?}", item.map(|item| item.map(|item| matches!(item, SubscriptionItem::Data(_))))),
            requests = seen_rx => requests.unwrap(),
        };
        drop(items);
        client.disconnect().await;
        let all_requests = server.await.unwrap();

        assert_eq!(
            (notice_code(&ended), notice_code(&data_lost)),
            (Some(10182), Some(1101))
        );
        assert!(held, "the clone of the request the 10182 ended was dropped");
        assert_eq!(message_ids(&requests), vec![220, 225, 220]);
        assert_eq!(requests[1].1, requests[0].1);
        assert_ne!(requests[2].1, requests[0].1);
        assert_eq!(all_requests, requests);
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must reopen");
}

// Reads the stream's request, writes the frames `frames` gives for its request ID in one write,
// then reads requests until it has `count`, and returns them
async fn serve_one_write(
    listener: tokio::net::TcpListener,
    frames: impl FnOnce(i32) -> Vec<Vec<u8>>,
    count: usize,
) -> Vec<Request> {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    let mut requests = vec![request_of(&request)];
    socket
        .write_all(&frames(requests[0].1).concat())
        .await
        .unwrap();
    while requests.len() < count {
        let frame = read_ib_frame(&mut socket).await.unwrap();
        requests.push(request_of(&frame));
    }
    requests
}

// Polls `items` until `server` returns the requests it read, and returns the notice codes of the
// items read meanwhile, with the requests
async fn read_until_served<T>(
    items: &mut super::ItemStream<'_, Result<SubscriptionItem<T>, Error>>,
    server: tokio::task::JoinHandle<Vec<Request>>,
) -> (Vec<Option<i32>>, Vec<Request>) {
    use futures_util::StreamExt;

    tokio::pin!(server);
    let mut codes = Vec::new();

    loop {
        tokio::select! {
            item = items.next() => codes.push(notice_code(&item)),
            requests = &mut server => return (codes, requests.unwrap()),
        }
    }
}

// A 2106 before the 10182 counts as the farm back, so the library reopens the request as soon as
// it reads the 10182, in the same poll when the 10182 lands after the clone's read. Either way
// the cancel of the ended request goes out before the reopened request
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_stream_cancels_ended_request_before_immediate_reopen() {
    let check = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_one_write(
            listener,
            |request_id| {
                vec![
                    error_frame(-1, 2106, "HMDS data farm connection is OK:cashhmds"),
                    error_frame(request_id, 10182, LIVE_UPDATES_ENDED),
                ]
            },
            3,
        ));
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || {
            keep_up_to_date_bars(Arc::clone(&client))
        });

        let (codes, requests) = read_until_served(&mut items, server).await;
        drop(items);
        client.disconnect().await;

        // The clone's marker comes only when the clone reads the 10182 before the library does
        let notice_codes: Vec<i32> = codes.into_iter().flatten().collect();
        assert!(
            notice_codes.is_empty() || notice_codes == [10182],
            "unexpected notices: {notice_codes:?}"
        );
        assert_eq!(message_ids(&requests), vec![220, 225, 220]);
        assert_eq!(requests[1].1, requests[0].1);
        assert_ne!(requests[2].1, requests[0].1);
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must reopen");
}

#[rstest]
#[tokio::test]
async fn test_stream_yields_10182_if_queued_before_subscription_open_returns() {
    use futures_util::StreamExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = async {
        let mut socket = accept_fake_tws(&listener).await;
        let request = read_ib_frame(&mut socket).await.unwrap();
        let (kind, id) = request_of(&request);
        assert_eq!(kind, 220);
        socket
            .write_all(
                &[
                    error_frame(-1, 2105, "HMDS data farm connection is broken:cashhmds"),
                    error_frame(id, 10182, LIVE_UPDATES_ENDED),
                    error_frame(-1, 2106, "HMDS data farm connection is OK:cashhmds"),
                    error_frame(-1, 2104, "Farm notice fence"),
                ]
                .concat(),
            )
            .await
            .unwrap();

        while read_ib_frame(&mut socket).await.is_some() {}
    };
    let run = async {
        let client = Arc::new(Client::connect(&address, 7).await.unwrap());
        let mut fence = Some(client.notice_stream());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || {
            let client = Arc::clone(&client);
            let fence = fence.take();
            async move {
                let subscription = keep_up_to_date_bars(client).await?;
                // Delay handing back the subscription until the dispatcher has queued the 10182
                if let Some(mut notices) = fence {
                    loop {
                        if matches!(notices.next().await.unwrap(), NoticeEvent::Notice(notice)
                            if notice.message == "Farm notice fence")
                        {
                            break;
                        }
                    }
                }
                Ok(subscription)
            }
        });
        let first = items.next().await;
        drop(items);
        client.disconnect().await;
        first
    };

    let (first, ()) = timeout(Duration::from_secs(5), async { tokio::join!(run, server) })
        .await
        .unwrap();
    assert_eq!(
        notice_code(&first),
        Some(10182),
        "first stream item: {first:?}"
    );
}

// A 10182 and a 1101 in one write: the 1101 is read first, so the stream cancels the request and
// opens it again, and the 10182 of the cancelled request never shows
#[rstest]
#[tokio::test]
async fn test_stream_reopens_once_after_10182_and_data_lost_together() {
    let check = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_one_write(
            listener,
            |request_id| {
                vec![
                    error_frame(request_id, 10182, LIVE_UPDATES_ENDED),
                    error_frame(-1, 1101, DATA_LOST),
                ]
            },
            3,
        ));
        let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
        let opened = Mutex::new(None);
        let mut items = resubscribing(&client, &opened, || {
            keep_up_to_date_bars(Arc::clone(&client))
        });

        let (codes, requests) = read_until_served(&mut items, server).await;
        drop(items);
        client.disconnect().await;

        assert_eq!(codes, vec![Some(1101)]);
        assert_eq!(message_ids(&requests), vec![220, 225, 220]);
        assert_eq!(requests[1].1, requests[0].1);
        assert_ne!(requests[2].1, requests[0].1);
    };

    tokio::time::timeout(Duration::from_secs(30), check)
        .await
        .expect("the stream must reopen");
}
