// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

use std::{sync::Arc, time::Duration};

use ibapi::{
    Error, market_data::realtime::MarketDepths, notices::Notice, subscriptions::SubscriptionItem,
};
use nautilus_common::messages::DataEvent;
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::Data,
    identifiers::{InstrumentId, Symbol, Venue},
};
use rstest::rstest;
use tokio_util::sync::CancellationToken;

use super::{
    AtomicTime, ClientId, InteractiveBrokersSubscriptionIdle, StreamAction, StreamConfig,
    StreamContext, SubscriptionMonitor,
};
use crate::{
    config::InteractiveBrokersDataClientConfig,
    data::convert::IbPriceConverter,
    stubs::{
        accept_fake_tws, depth_frame, error_frame, frame_message_id, proto_bytes_field,
        proto_frame, proto_varint_field, proto_varint_value, read_ib_frame,
    },
};

pub(super) fn instrument_id() -> InstrumentId {
    InstrumentId::new(Symbol::from("SPX"), Venue::from("CBOE"))
}

pub(super) fn notice(code: i32, message: &str) -> Notice {
    Notice {
        request_id: None,
        code,
        message: message.to_string(),
        error_time: None,
        advanced_order_reject_json: None,
    }
}

pub(super) fn stream_context(
    client: &Arc<ibapi::Client>,
    data_sender: tokio::sync::mpsc::UnboundedSender<DataEvent>,
    cancellation_token: &CancellationToken,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    size_precision: u8,
) -> StreamContext {
    StreamContext {
        stream_config: StreamConfig::new(
            ClientId::new("IB"),
            &InteractiveBrokersDataClientConfig::default(),
        ),
        delivered: Arc::default(),
        client: Arc::clone(client),
        data_sender: data_sender.into(),
        clock: get_atomic_clock_realtime(),
        cancellation_token: cancellation_token.clone(),
        instrument_id,
        prices,
        size_precision,
    }
}

// Records the message ID and arrival time of each request after the handshake, until the
// client disconnects
async fn record_requests(listener: tokio::net::TcpListener) -> Vec<(i32, tokio::time::Instant)> {
    let mut socket = accept_fake_tws(&listener).await;
    let mut requests = Vec::new();
    while let Some(frame) = read_ib_frame(&mut socket).await {
        requests.push((frame_message_id(&frame), tokio::time::Instant::now()));
    }
    requests
}

// A depth stream asked to resubscribe cancels its request before it requests the depth
// again, a second later: at the depth line limit the new request would otherwise draw 309
#[tokio::test]
async fn test_run_stream_cancels_before_reopening() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(record_requests(listener));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let context = eur_usd_context(&client);
    let mut calls = 0;

    super::run_stream(&context, open_eur_usd_depth, |items, _| {
        calls += 1;
        let action = if calls == 1 {
            StreamAction::Resubscribe
        } else {
            StreamAction::Stop
        };
        Box::pin(async move {
            // Polling opens the request
            let _: Option<Result<SubscriptionItem<MarketDepths>, Error>> = tokio::time::timeout(
                Duration::from_millis(200),
                futures_util::StreamExt::next(items),
            )
            .await
            .unwrap_or_default();
            Ok(action)
        })
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    let ids: Vec<i32> = requests.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, vec![210, 211, 210, 211]);
    assert!(requests[2].1 - requests[1].1 >= Duration::from_secs(1));
}

#[rstest]
#[tokio::test]
async fn test_run_stream_waits_one_second_before_first_pacing_retry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, _socket) = tokio::join!(
        ibapi::Client::connect(&address, 7),
        accept_fake_tws(&listener),
    );
    let client = Arc::new(client.unwrap());
    let context = eur_usd_context(&client);
    let opens = std::sync::atomic::AtomicUsize::new(0);
    let mut first = true;
    tokio::time::pause();
    let retry_at = tokio::time::Instant::now() + Duration::from_secs(1);

    let retry = super::run_stream(
        &context,
        |_| {
            opens.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async {
                Err::<ibapi::subscriptions::Subscription<MarketDepths>, _>(Error::Shutdown)
            })
        },
        |items: &mut super::ItemStream<'_, Result<SubscriptionItem<MarketDepths>, Error>>, _| {
            let first = std::mem::take(&mut first);
            Box::pin(async move {
                if first {
                    Ok(StreamAction::PacingRefused(notice(162, "pacing violation")))
                } else {
                    assert!(matches!(
                        futures_util::StreamExt::next(items).await,
                        Some(Err(Error::Shutdown))
                    ));
                    Ok(StreamAction::Stop)
                }
            })
        },
    );
    tokio::pin!(retry);
    assert!(futures_util::poll!(&mut retry).is_pending());
    tokio::time::advance(Duration::from_millis(999)).await;
    assert!(futures_util::poll!(&mut retry).is_pending());
    assert_eq!(opens.load(std::sync::atomic::Ordering::Relaxed), 0);
    tokio::select! {
        biased;
        result = &mut retry => result.unwrap(),
        () = tokio::time::sleep_until(retry_at) => panic!("the stream did not retry after one second"),
    }
    assert_eq!(opens.load(std::sync::atomic::Ordering::Relaxed), 1);
    client.disconnect().await;
}

fn eur_usd_context(client: &Arc<ibapi::Client>) -> super::StreamContext {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    super::StreamContext {
        delivered: Arc::default(),
        stream_config: StreamConfig::new(
            ClientId::new("IB"),
            &InteractiveBrokersDataClientConfig::default(),
        ),
        client: Arc::clone(client),
        data_sender: sender.into(),
        clock: get_atomic_clock_realtime(),
        cancellation_token: CancellationToken::new(),
        instrument_id: InstrumentId::from("EUR/USD.IDEALPRO"),
        prices: IbPriceConverter::new(5),
        size_precision: 0,
    }
}

fn open_eur_usd_depth(
    context: &super::StreamContext,
) -> super::StreamFuture<'_, Result<ibapi::subscriptions::Subscription<MarketDepths>, Error>> {
    Box::pin(async move {
        context
            .client
            .market_depth(&ibapi::contracts::Contract::forex("EUR", "USD").build(), 5)
            .subscribe()
            .await
    })
}

// A stream that ends without an error is opened again once; when the reopened stream ends
// too, the stream stops
#[tokio::test]
async fn test_run_stream_reopens_an_ended_stream_once() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(record_requests(listener));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let context = eur_usd_context(&client);
    let mut calls = 0;

    super::run_stream(&context, open_eur_usd_depth, |items, _| {
        calls += 1;
        Box::pin(async move {
            // Polling opens the request
            let _: Option<Result<SubscriptionItem<MarketDepths>, Error>> = tokio::time::timeout(
                Duration::from_millis(200),
                futures_util::StreamExt::next(items),
            )
            .await
            .unwrap_or_default();
            Ok(StreamAction::Ended)
        })
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    let ids: Vec<i32> = requests.iter().map(|(id, _)| *id).collect();
    assert_eq!(calls, 2);
    assert_eq!(ids, vec![210, 211, 210, 211]);
}

// Answers the first `answered` depth requests with one row each and reads the rest
async fn serve_depth_rows(listener: tokio::net::TcpListener, answered: usize) -> usize {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let mut requests = 0;

    while let Some(frame) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame) != 210 {
            continue;
        }
        requests += 1;
        if requests <= answered {
            let request_id = proto_varint_value(&frame[5..]);
            socket
                .write_all(&depth_frame(request_id, 1, 1.1, "100000"))
                .await
                .unwrap();
        }
    }
    requests
}

// A reopened stream that delivers data counts as working again, so a later end reopens it
// once more; it stops when a reopened stream ends without delivering
#[tokio::test]
async fn test_run_stream_reopens_again_after_reopened_stream_delivered() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_depth_rows(listener, 2));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let context = eur_usd_context(&client);
    let mut calls = 0;

    super::run_stream(&context, open_eur_usd_depth, |items, context| {
        calls += 1;
        Box::pin(async move {
            let item = tokio::time::timeout(
                Duration::from_millis(300),
                futures_util::StreamExt::next(items),
            )
            .await;

            if let Ok(Some(Ok(SubscriptionItem::Data(_)))) = item {
                context.monitor("depth").received_data();
            }
            Ok(StreamAction::Ended)
        })
    })
    .await
    .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(calls, 3);
    assert_eq!(requests, 3);
}

// Answers each market data request with its request parameters (TickReqParams) only and
// returns how many requests it received
async fn serve_request_parameters(listener: tokio::net::TcpListener) -> usize {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let mut requests = 0;

    while let Some(frame) = read_ib_frame(&mut socket).await {
        if frame_message_id(&frame) != 201 {
            continue;
        }
        requests += 1;
        let mut body = Vec::new();
        proto_varint_field(&mut body, 1, proto_varint_value(&frame[5..]) as u64);
        proto_bytes_field(&mut body, 2, b"0.00005");
        proto_bytes_field(&mut body, 3, b"");
        proto_varint_field(&mut body, 4, 3);
        socket.write_all(&proto_frame(281, &body)).await.unwrap();
    }
    requests
}

// Request parameters, which a quote stream does not count as market data, do not show an
// ended stream working, so it is reopened once and then stops
#[tokio::test]
async fn test_run_stream_counts_only_market_data_as_delivery() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_request_parameters(listener));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let context = eur_usd_context(&client);
    let mut calls = 0;

    tokio::time::timeout(
        Duration::from_secs(10),
        super::run_stream(
            &context,
            |context| {
                Box::pin(async move {
                    context
                        .client
                        .market_data(&ibapi::contracts::Contract::forex("EUR", "USD").build())
                        .streaming()
                        .subscribe()
                        .await
                })
            },
            |items, context| {
                calls += 1;
                // The stream ends after its request parameters, as a request TWS drops does
                Box::pin(super::process_market_data_stream(
                    items,
                    context,
                    |_, _| Box::pin(async { Ok(StreamAction::Ended) }),
                    context.monitor("quotes"),
                ))
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    client.disconnect().await;
    let requests = server.await.unwrap();

    assert_eq!(calls, 2);
    assert_eq!(requests, 2);
}

// A request that failed to go out for a socket error is sent again after a delay, while an
// error that would recur ends the stream at once
#[rstest]
#[case::socket_error(
    Error::Io(std::io::Error::other("write failed")),
    2,
    vec![210, 211]
)]
#[case::invalid_request(Error::InvalidArgument("bad".to_string()), 1, vec![])]
#[tokio::test]
async fn test_run_stream_retries_a_failed_open(
    #[case] error: Error,
    #[case] expected_opens: usize,
    #[case] expected_requests: Vec<i32>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(record_requests(listener));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let context = eur_usd_context(&client);
    let mut error = Some(error);
    let mut opens = 0;

    let result = super::run_stream(
        &context,
        |context| {
            opens += 1;

            match error.take() {
                Some(e) => Box::pin(std::future::ready(Err(e))),
                None => open_eur_usd_depth(context),
            }
        },
        |items, _| {
            Box::pin(async move {
                // Past the 1 s retry delay
                let item = tokio::time::timeout(
                    Duration::from_millis(1_500),
                    futures_util::StreamExt::next(items),
                )
                .await;

                match item {
                    Ok(Some(Err(e))) => anyhow::bail!("Subscription error: {e}"),
                    _ => Ok(StreamAction::Stop),
                }
            })
        },
    );
    let result = tokio::time::timeout(Duration::from_secs(5), result)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    client.disconnect().await;
    let requests = server.await.unwrap();

    let ids: Vec<i32> = requests.iter().map(|(id, _)| *id).collect();
    assert_eq!(opens, expected_opens);
    assert_eq!(ids, expected_requests);
    assert_eq!(result.is_ok(), expected_opens == 2);
}

// Replays TWS losing and restoring its link to IB with data lost: 1100, then 1101. The
// first request gets `before` frames; after the 1101, the request the client sends again
// gets `after` frames, then 1102 follows. Returns the message IDs of the requests the client
// sent after its first request.
pub(super) async fn serve_data_lost(
    listener: tokio::net::TcpListener,
    request_message_id: i32,
    before: fn(i32) -> Vec<Vec<u8>>,
    after: fn(i32) -> Vec<Vec<u8>>,
    done: tokio::sync::oneshot::Receiver<()>,
) -> Vec<i32> {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), request_message_id);
    let first_id = proto_varint_value(&request[5..]);
    for frame in before(first_id) {
        socket.write_all(&frame).await.unwrap();
    }
    // A 1101 voids the items of the old request not yet read
    tokio::time::sleep(Duration::from_millis(200)).await;
    socket
        .write_all(&error_frame(
            -1,
            1100,
            "Connectivity between IB and TWS has been lost.",
        ))
        .await
        .unwrap();
    socket
        .write_all(&error_frame(
            -1,
            1101,
            "Connectivity between IB and TWS has been restored- data lost.",
        ))
        .await
        .unwrap();

    let mut later = Vec::new();
    let request = loop {
        let frame = read_ib_frame(&mut socket).await.unwrap();
        later.push(frame_message_id(&frame));
        if frame_message_id(&frame) == request_message_id {
            break frame;
        }
    };
    let second_id = proto_varint_value(&request[5..]);
    for frame in after(second_id) {
        socket.write_all(&frame).await.unwrap();
    }
    socket
        .write_all(&error_frame(
            -1,
            1102,
            "Connectivity between IB and TWS has been restored- data maintained.",
        ))
        .await
        .unwrap();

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

pub(super) fn idle_monitor(
    timeout_secs: Option<u64>,
) -> (
    SubscriptionMonitor,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (data_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let timeout = timeout_secs.map(Duration::from_secs);
    let clock = Box::leak(Box::new(AtomicTime::new(false, UnixNanos::from(101_u64))));

    let monitor = SubscriptionMonitor {
        delivered: Arc::default(),
        client_id: ClientId::from("IB-DATA-17"),
        instrument_id: instrument_id(),
        subscription: "trades".to_string(),
        timeout,
        deadline: timeout.and_then(|timeout| tokio::time::Instant::now().checked_add(timeout)),
        last_data_received_ns: None,
        data_sender: data_sender.into(),
        clock,
        cancellation_token: CancellationToken::new(),
    };

    (monitor, receiver)
}

pub(super) fn disabled_monitor() -> SubscriptionMonitor {
    idle_monitor(None).0
}

pub(super) fn receive_idle(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> InteractiveBrokersSubscriptionIdle {
    let DataEvent::Data(Data::Custom(custom)) = receiver.try_recv().unwrap() else {
        panic!("Expected a subscription idle custom event");
    };

    custom
        .data
        .as_any()
        .downcast_ref::<InteractiveBrokersSubscriptionIdle>()
        .unwrap()
        .clone()
}

#[tokio::test(start_paused = true)]
async fn idle_subscription_emits_once_and_rearms_after_data() {
    let (mut monitor, mut receiver) = idle_monitor(Some(5));
    let started = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(5)).await;
    monitor.clock.set_time(UnixNanos::from(501_u64));
    monitor.wait_for_idle().await;
    assert!(monitor.notify_idle());
    assert_eq!(
        receive_idle(&mut receiver),
        InteractiveBrokersSubscriptionIdle {
            client_id: ClientId::from("IB-DATA-17"),
            instrument_id: instrument_id(),
            subscription: "trades".to_string(),
            idle_timeout_secs: 5,
            last_data_received_ns: None,
            ts_event: UnixNanos::from(501_u64),
            ts_init: UnixNanos::from(501_u64),
        }
    );
    assert!(monitor.notify_idle());
    assert!(receiver.is_empty());
    monitor.clock.set_time(UnixNanos::from(601_u64));
    monitor.received_data();
    assert_eq!(monitor.deadline, Some(started + Duration::from_secs(10)));
    tokio::time::advance(Duration::from_secs(5)).await;
    monitor.clock.set_time(UnixNanos::from(1001_u64));
    monitor.wait_for_idle().await;
    assert!(monitor.notify_idle());
    assert_eq!(
        receive_idle(&mut receiver),
        InteractiveBrokersSubscriptionIdle {
            client_id: ClientId::from("IB-DATA-17"),
            instrument_id: instrument_id(),
            subscription: "trades".to_string(),
            idle_timeout_secs: 5,
            last_data_received_ns: Some(601),
            ts_event: UnixNanos::from(1001_u64),
            ts_init: UnixNanos::from(1001_u64),
        }
    );
    assert!(receiver.is_empty());
}

#[tokio::test(start_paused = true)]
async fn only_data_postpones_the_idle_deadline() {
    let (mut first, mut first_events) = idle_monitor(Some(5));
    let (mut second, mut second_events) = idle_monitor(Some(5));
    second.subscription = "quotes".to_string();
    let started = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(2)).await;
    first.received_data();
    assert_eq!(first.deadline, Some(started + Duration::from_secs(7)));
    assert_eq!(second.deadline, Some(started + Duration::from_secs(5)));
    tokio::time::advance(Duration::from_secs(3)).await;
    second.wait_for_idle().await;
    assert!(second.notify_idle());
    assert_eq!(receive_idle(&mut second_events).subscription, "quotes");
    assert!(first_events.try_recv().is_err());
    assert!(second_events.is_empty());
}

#[tokio::test(start_paused = true)]
async fn disabled_idle_detection_stays_disabled() {
    let (mut monitor, receiver) = idle_monitor(None);
    monitor.received_data();
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(monitor.notify_idle());
    assert_eq!(monitor.deadline, None);
    assert_eq!(monitor.last_data_received_ns, None);
    assert!(receiver.is_empty());
}

#[rstest]
#[case(true)]
#[case(false)]
fn stream_config_preserves_trade_selection_and_idle_interval(#[case] all_last_trades: bool) {
    let config = crate::config::InteractiveBrokersDataClientConfig {
        all_last_trades,
        subscription_idle_timeout_secs: Some(17),
        request_timeout: 23,
        ..Default::default()
    };

    let stream = StreamConfig::new(ClientId::from("IB-DATA-17"), &config);
    assert_eq!(stream.client_id, ClientId::from("IB-DATA-17"));
    assert_eq!(stream.all_last_trades, all_last_trades);
    assert_eq!(stream.idle_timeout_secs, Some(17));
    assert_eq!(stream.request_timeout, Duration::from_secs(23));
}
