// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

use std::{sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};
use ibapi::{
    Error,
    contracts::{OptionComputation, OptionRight, tick_types::TickType},
    market_data::realtime::{
        TickAttribute, TickGeneric, TickPrice, TickPriceSize, TickSize, TickTypes,
    },
    notices::Notice,
    subscriptions::{Gap, SubscriptionItem},
};
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::{Data, QuoteTick},
    enums::MarketStatusAction,
    identifiers::{ClientId, InstrumentId},
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal_macros::dec;
use tokio_util::sync::CancellationToken;

use super::{
    OptionGreeksCache, QuoteCache, StreamAction, process_index_price_tick_result,
    process_market_data_stream, process_option_greeks_tick_result, process_quote_tick_result,
    send_quote_tick, update_quote_from_price_size_tick, update_quote_from_price_tick,
};
use crate::{
    data::{
        convert::IbPriceConverter,
        streams::tests::{
            idle_monitor, instrument_id, receive_idle, serve_data_lost, stream_context,
        },
    },
    data_types::InteractiveBrokersSubscriptionIdle,
    stubs::{
        accept_fake_tws, error_frame, frame_message_id, proto_bytes_field, proto_double_field,
        proto_frame, proto_varint_field, proto_varint_value, read_ib_frame,
    },
};

fn tick_price_frame(request_id: i32, tick_type: u64, price: f64, size: &str) -> Vec<u8> {
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as u64);
    proto_varint_field(&mut body, 2, tick_type);
    proto_double_field(&mut body, 3, price);
    proto_bytes_field(&mut body, 4, size.as_bytes());
    proto_frame(201, &body)
}

// Replays the notices paper TWS sent EUR.USD market data streams in an internet outage: the
// cash farm breaks, the stream gets 10197, the farm reports OK, and TWS resumes the stream
// on its request. Returns the message IDs of the requests the client sent after the market
// data request.
async fn serve_market_data_outage(
    listener: tokio::net::TcpListener,
    done: tokio::sync::oneshot::Receiver<()>,
) -> Vec<i32> {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let request = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&request), 201);
    let request_id = proto_varint_value(&request[5..]);
    let frames = [
        tick_price_frame(request_id, 1, 1.0950, "1000000"),
        tick_price_frame(request_id, 2, 1.0951, "2000000"),
        tick_price_frame(request_id, 1, 1.0960, "3000000"),
        error_frame(-1, 2103, "Market data farm connection is broken:cashfarm"),
        error_frame(
            request_id,
            10197,
            "No market data during competing live session",
        ),
        error_frame(-1, 2104, "Market data farm connection is OK:cashfarm"),
        tick_price_frame(request_id, 2, 1.0955, "4000000"),
    ];

    for frame in frames {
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

// After 1101 TWS has dropped the request: the quote stream cancels it, requests the quotes
// again, and drops the sides cached from the old request. A 1102 sends nothing
#[tokio::test]
async fn test_quote_stream_requests_again_after_data_lost() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(serve_data_lost(
        listener,
        201,
        |id| {
            vec![
                tick_price_frame(id, 1, 1.0950, "1000000"),
                tick_price_frame(id, 2, 1.0951, "2000000"),
                tick_price_frame(id, 1, 1.0960, "3000000"),
            ]
        },
        |id| {
            vec![
                tick_price_frame(id, 2, 1.0952, "4000000"),
                tick_price_frame(id, 1, 1.0951, "5000000"),
            ]
        },
        done_rx,
    ));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();

    let task = tokio::spawn(super::handle_quote_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            InstrumentId::from("EUR/USD.IDEALPRO"),
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        Arc::new(tokio::sync::Mutex::new(QuoteCache::new())),
        false,
    ));

    let quotes = tokio::time::timeout(Duration::from_secs(10), async {
        let mut quotes = Vec::new();
        while quotes.len() < 2 {
            if let Some(DataEvent::Data(Data::Quote(quote))) = receiver.recv().await {
                quotes.push((
                    quote.bid_price.as_decimal(),
                    quote.ask_price.as_decimal(),
                    quote.bid_size.as_decimal(),
                    quote.ask_size.as_decimal(),
                ));
            }
        }
        quotes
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
        quotes,
        [
            (dec!(1.0950), dec!(1.0951), dec!(1000000), dec!(2000000)),
            (dec!(1.0951), dec!(1.0952), dec!(5000000), dec!(4000000)),
        ]
    );
    assert_eq!(later_requests, vec![202, 201]);
}

#[rstest]
#[tokio::test]
async fn test_held_cross_does_not_postpone_quote_idle_event() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { accept_fake_tws(&listener).await });
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let socket = server.await.unwrap();
    tokio::time::pause();

    let (mut monitor, mut receiver) = idle_monitor(Some(5));
    monitor.subscription = "quotes".to_string();
    let clock = monitor.clock;
    let instrument_id = monitor.instrument_id;
    let (sender, _) = tokio::sync::mpsc::unbounded_channel();
    let mut context = stream_context(
        &client,
        sender,
        &monitor.cancellation_token,
        instrument_id,
        IbPriceConverter::new(2),
        0,
    );
    context.clock = clock;
    context.data_sender = monitor.data_sender.clone();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
    let price = |price_tick_type, price, size_tick_type, size| {
        TickTypes::PriceSize(TickPriceSize {
            price_tick_type,
            price,
            size_tick_type,
            size,
            attributes: TickAttribute::default(),
        })
    };
    let ticks = [
        (0, price(TickType::Bid, 100.0, TickType::BidSize, 10.0)),
        (0, price(TickType::Ask, 101.0, TickType::AskSize, 11.0)),
        (2, price(TickType::Bid, 103.0, TickType::BidSize, 12.0)),
        (
            2,
            TickTypes::Size(TickSize {
                tick_type: TickType::BidSize,
                size: 13.0,
            }),
        ),
        (2, price(TickType::Ask, 104.0, TickType::AskSize, 14.0)),
    ];
    let mut items = Box::pin(stream::iter(ticks.into_iter().enumerate()).then(
        |(index, (delay, tick))| async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            clock.set_time(UnixNanos::new(index as u64 + 101));
            Ok(SubscriptionItem::Data(tick))
        },
    ));

    let action = process_market_data_stream(
        &mut items,
        &context,
        |tick, context| {
            let quote_cache = Arc::clone(&quote_cache);
            Box::pin(async move {
                process_quote_tick_result(
                    tick,
                    instrument_id,
                    context.prices,
                    context.size_precision,
                    &context.data_sender,
                    &quote_cache,
                    context.clock,
                    false,
                )
                .await
            })
        },
        monitor,
    )
    .await
    .unwrap();
    drop(socket);
    client.disconnect().await;

    let DataEvent::Data(Data::Quote(initial)) = receiver.try_recv().unwrap() else {
        panic!("Expected the initial quote");
    };
    let idle = receive_idle(&mut receiver);
    let DataEvent::Data(Data::Quote(resumed)) = receiver.try_recv().unwrap() else {
        panic!("Expected the quote after the hold");
    };
    assert!(matches!(action, StreamAction::Ended));
    assert_eq!(
        initial,
        QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from(10),
            Quantity::from(11),
            UnixNanos::new(102),
            UnixNanos::new(102),
        )
    );
    assert_eq!(
        idle,
        InteractiveBrokersSubscriptionIdle {
            client_id: ClientId::from("IB-DATA-17"),
            instrument_id,
            subscription: "quotes".to_string(),
            idle_timeout_secs: 5,
            last_data_received_ns: Some(102),
            ts_event: UnixNanos::new(104),
            ts_init: UnixNanos::new(104),
        }
    );
    assert_eq!(
        resumed,
        QuoteTick::new(
            instrument_id,
            Price::from("103.00"),
            Price::from("104.00"),
            Quantity::from(13),
            Quantity::from(14),
            UnixNanos::new(105),
            UnixNanos::new(105),
        )
    );
    assert!(receiver.is_empty());
}

fn model_option_frame(request_id: i32) -> Vec<u8> {
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as u64);
    proto_varint_field(&mut body, 2, 13);
    proto_double_field(&mut body, 4, 0.25);
    proto_double_field(&mut body, 5, 0.5);
    proto_double_field(&mut body, 8, 0.04);
    proto_double_field(&mut body, 9, 0.3);
    proto_double_field(&mut body, 10, -0.06);
    proto_double_field(&mut body, 11, 250.0);
    proto_frame(221, &body)
}

fn call_open_interest_frame(request_id: i32) -> Vec<u8> {
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as u64);
    proto_varint_field(&mut body, 2, 27);
    proto_bytes_field(&mut body, 3, b"1200");
    proto_frame(202, &body)
}

// Greeks cached from a stream TWS dropped do not merge into the ticks of the stream
// requested again: open interest alone publishes no greeks until IB computes them again
#[tokio::test]
async fn test_option_greeks_stream_drops_cached_greeks_on_reopen() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(serve_data_lost(
        listener,
        201,
        |id| vec![model_option_frame(id)],
        |id| vec![call_open_interest_frame(id)],
        done_rx,
    ));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let contract = ibapi::contracts::Contract {
        right: Some(OptionRight::Call),
        ..Default::default()
    };

    let task = tokio::spawn(super::handle_option_greeks_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            InstrumentId::from("AAPL  261218C00350000.OPRA"),
            IbPriceConverter::new(0),
            0,
        ),
        contract,
        Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new())),
    ));

    tokio::time::sleep(Duration::from_millis(800)).await;
    done_tx.send(()).unwrap();
    let later_requests = server.await.unwrap();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;
    let mut published = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        if let DataEvent::Data(Data::OptionGreeks(greeks)) = event {
            published.push((greeks.greeks.delta, greeks.open_interest));
        }
    }

    assert_eq!(later_requests, vec![202, 201]);
    assert_eq!(published, vec![(0.5, None)]);
}

// A market data stream keeps its request across broken and OK farm notices and a 10197:
// the client sends no cancel and no new request, and the quotes TWS resumes reach the engine
#[tokio::test]
async fn test_quote_stream_keeps_its_request_across_farm_outage() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_market_data_outage(listener, done_rx));
    let client = Arc::new(
        ibapi::Client::connect(&address.to_string(), 7)
            .await
            .unwrap(),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let cancellation_token = CancellationToken::new();
    let instrument_id = InstrumentId::from("EUR/USD.IDEALPRO");

    let task = tokio::spawn(super::handle_quote_subscription(
        stream_context(
            &client,
            sender,
            &cancellation_token,
            instrument_id,
            IbPriceConverter::new(5),
            0,
        ),
        ibapi::contracts::Contract::forex("EUR", "USD").build(),
        Arc::new(tokio::sync::Mutex::new(QuoteCache::new())),
        false,
    ));

    let quotes = tokio::time::timeout(Duration::from_secs(10), async {
        let mut quotes = Vec::new();
        while quotes.len() < 2 {
            match receiver.recv().await {
                Some(DataEvent::Data(Data::Quote(quote))) => {
                    quotes.push((
                        quote.bid_price.as_decimal(),
                        quote.ask_price.as_decimal(),
                        quote.bid_size.as_decimal(),
                        quote.ask_size.as_decimal(),
                    ));
                }
                Some(_) => {}
                None => break,
            }
        }
        quotes
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    done_tx.send(()).unwrap();
    let later_requests = server.await.unwrap();
    let still_running = !task.is_finished();
    cancellation_token.cancel();
    task.await.unwrap().unwrap();
    client.disconnect().await;

    assert_eq!(
        quotes,
        [
            (dec!(1.0950), dec!(1.0951), dec!(1000000), dec!(2000000)),
            (dec!(1.0960), dec!(1.0955), dec!(3000000), dec!(4000000)),
        ]
    );
    assert!(
        later_requests.is_empty(),
        "requests after the market data request: {later_requests:?}"
    );
    assert!(still_running);
}

// DelayedLast as paper TWS sent it for SPX on delayed data, with size 1
#[rstest]
#[case::last(TickTypes::Price(TickPrice {
    tick_type: TickType::Last,
    price: 452_525.0,
    attributes: TickAttribute::default(),
}))]
#[case::delayed_last(TickTypes::PriceSize(TickPriceSize {
    price_tick_type: TickType::DelayedLast,
    price: 452_525.0,
    size_tick_type: TickType::DelayedLastSize,
    size: 1.0,
    attributes: TickAttribute::default(),
}))]
#[tokio::test]
async fn test_process_index_price_tick_result_emits_index_update_from_last_price(
    #[case] tick: TickTypes,
) {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();

    let action = process_index_price_tick_result(
        Ok::<_, &'static str>(tick),
        instrument_id,
        IbPriceConverter::new(2).with_price_magnifier(100),
        &sender.clone().into(),
        clock,
    )
    .await
    .unwrap();

    assert!(matches!(action, StreamAction::Continue));

    match receiver.recv().await.unwrap() {
        DataEvent::Data(Data::IndexPrice(index)) => {
            assert_eq!(index.instrument_id, instrument_id);
            assert_eq!(index.value.as_f64(), 4525.25);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

// Delayed index ticks other than the last price: DelayedOpen is 0 during the session and the
// quote sides are placeholders
#[rstest]
#[case::delayed_open(TickTypes::Price(TickPrice {
    tick_type: TickType::DelayedOpen,
    price: 0.0,
    attributes: TickAttribute::default(),
}))]
#[case::delayed_bid(TickTypes::PriceSize(TickPriceSize {
    price_tick_type: TickType::DelayedBid,
    price: -1.0,
    size_tick_type: TickType::DelayedBidSize,
    size: 0.0,
    attributes: TickAttribute::default(),
}))]
#[case::delayed_close(TickTypes::Price(TickPrice {
    tick_type: TickType::DelayedClose,
    price: 7_236.85,
    attributes: TickAttribute::default(),
}))]
#[tokio::test]
async fn test_process_index_price_tick_result_ignores_ticks_other_than_last(
    #[case] tick: TickTypes,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();

    let action = process_index_price_tick_result(
        Ok::<_, &'static str>(tick),
        instrument_id(),
        IbPriceConverter::new(2),
        &sender.clone().into(),
        get_atomic_clock_realtime(),
    )
    .await
    .unwrap();

    assert!(matches!(action, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_process_quote_tick_result_publishes_pre_open_changes() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    for pre_open in [false, true, true, false] {
        let action = process_quote_tick_result(
            Ok::<_, &'static str>(TickTypes::Price(TickPrice {
                tick_type: TickType::Bid,
                price: 100.0,
                attributes: TickAttribute {
                    pre_open,
                    ..Default::default()
                },
            })),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender.clone().into(),
            &quote_cache,
            clock,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(action, StreamAction::Continue));
    }

    let mut statuses = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::InstrumentStatus(status)) => statuses.push(status),
            other => panic!("unexpected event: {other:?}"),
        }
    }
    let actions: Vec<_> = statuses
        .iter()
        .map(|status| (status.instrument_id, status.action, status.is_trading))
        .collect();
    assert_eq!(
        actions,
        vec![
            (instrument_id, MarketStatusAction::PreOpen, Some(false)),
            (instrument_id, MarketStatusAction::Trading, Some(true)),
        ]
    );
}

// Delayed SPX as paper TWS sent it during US hours: no-quote sides, then DelayedOpen 0,
// DelayedLast with size 1, and real high, low, and close
#[tokio::test]
async fn test_process_quote_tick_result_publishes_nothing_for_delayed_index_ticks() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
    let price_size = |price_tick_type, size_tick_type, price, size| {
        TickTypes::PriceSize(TickPriceSize {
            price_tick_type,
            price,
            size_tick_type,
            size,
            attributes: TickAttribute::default(),
        })
    };
    let price = |tick_type, price| {
        TickTypes::Price(TickPrice {
            tick_type,
            price,
            attributes: TickAttribute::default(),
        })
    };
    let ticks = [
        price_size(TickType::DelayedBid, TickType::DelayedBidSize, -1.0, 0.0),
        price_size(TickType::DelayedAsk, TickType::DelayedAskSize, -1.0, 0.0),
        price(TickType::DelayedOpen, 0.0),
        price(TickType::DelayedHigh, 7_181.27),
        price(TickType::DelayedLow, 7_140.12),
        price(TickType::DelayedClose, 7_236.85),
        price_size(
            TickType::DelayedLast,
            TickType::DelayedLastSize,
            7_158.43,
            1.0,
        ),
        TickTypes::Size(TickSize {
            tick_type: TickType::DelayedVolume,
            size: 4_535.0,
        }),
    ];

    for tick in ticks {
        let action = process_quote_tick_result(
            Ok::<_, &'static str>(tick),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender.clone().into(),
            &quote_cache,
            clock,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(action, StreamAction::Continue));
    }

    assert!(receiver.try_recv().is_err());
}

// TWS follows each bid or ask price with its size in a separate size tick, so a quote of
// USD.JPY on paper TWS arrived as two price ticks and two size ticks carrying the same values
#[tokio::test]
async fn test_process_quote_tick_result_publishes_repeated_values_once() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
    let price_size = |price_tick_type, size_tick_type, price, size| {
        TickTypes::PriceSize(TickPriceSize {
            price_tick_type,
            price,
            size_tick_type,
            size,
            attributes: TickAttribute::default(),
        })
    };
    let size = |tick_type, size| TickTypes::Size(TickSize { tick_type, size });
    let ticks = [
        price_size(TickType::Bid, TickType::BidSize, 159.25, 1_000_000.0),
        price_size(TickType::Ask, TickType::AskSize, 159.27, 1_000_000.0),
        size(TickType::BidSize, 1_000_000.0),
        size(TickType::AskSize, 1_000_000.0),
        size(TickType::BidSize, 2_000_000.0),
    ];

    for tick in ticks {
        process_quote_tick_result(
            Ok::<_, &'static str>(tick),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender.clone().into(),
            &quote_cache,
            clock,
            false,
        )
        .await
        .unwrap();
    }

    let mut quotes = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::Quote(quote)) => quotes.push((
                quote.bid_price.as_f64(),
                quote.ask_price.as_f64(),
                quote.bid_size.as_f64(),
                quote.ask_size.as_f64(),
            )),
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert_eq!(
        quotes,
        vec![
            (159.25, 159.27, 1_000_000.0, 1_000_000.0),
            (159.25, 159.27, 2_000_000.0, 1_000_000.0),
        ]
    );
}

#[tokio::test]
async fn test_process_quote_tick_result_publishes_price_change_once() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
    let price_size = |price_tick_type, size_tick_type, price, size| {
        TickTypes::PriceSize(TickPriceSize {
            price_tick_type,
            price,
            size_tick_type,
            size,
            attributes: TickAttribute::default(),
        })
    };
    let size = |tick_type, size| TickTypes::Size(TickSize { tick_type, size });
    let ticks = [
        price_size(TickType::Bid, TickType::BidSize, 159.25, 1_000_000.0),
        price_size(TickType::Ask, TickType::AskSize, 159.27, 1_000_000.0),
        size(TickType::BidSize, 1_000_000.0),
        size(TickType::AskSize, 1_000_000.0),
        price_size(TickType::Bid, TickType::BidSize, 159.26, 1_000_000.0),
        size(TickType::BidSize, 1_000_000.0),
        price_size(TickType::Ask, TickType::AskSize, 159.28, 3_000_000.0),
        size(TickType::AskSize, 3_000_000.0),
    ];

    for tick in ticks {
        process_quote_tick_result(
            Ok::<_, &'static str>(tick),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender.clone().into(),
            &quote_cache,
            clock,
            false,
        )
        .await
        .unwrap();
    }

    let mut quotes = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::Quote(quote)) => quotes.push((
                quote.bid_price.as_f64(),
                quote.ask_price.as_f64(),
                quote.bid_size.as_f64(),
                quote.ask_size.as_f64(),
            )),
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert_eq!(
        quotes,
        vec![
            (159.25, 159.27, 1_000_000.0, 1_000_000.0),
            (159.26, 159.27, 1_000_000.0, 1_000_000.0),
            (159.26, 159.28, 1_000_000.0, 3_000_000.0),
        ]
    );
}

#[tokio::test]
async fn test_process_quote_tick_result_waits_for_sizes_after_bid_and_ask_prices() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    let bid_action = process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::Bid,
            price: 100.0,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    let ask_action = process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::Ask,
            price: 101.0,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    assert!(matches!(bid_action, StreamAction::Continue));
    assert!(matches!(ask_action, StreamAction::Continue));

    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_process_quote_tick_result_waits_for_delayed_sizes() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    let bid_action = process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::DelayedBid,
            price: 312.44,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    let ask_action = process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::DelayedAsk,
            price: 312.45,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    assert!(matches!(bid_action, StreamAction::Continue));
    assert!(matches!(ask_action, StreamAction::Continue));

    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_process_quote_tick_result_emits_quote_from_delayed_size_ticks() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    for tick in [
        TickTypes::Price(TickPrice {
            tick_type: TickType::DelayedBid,
            price: 10.0,
            attributes: TickAttribute::default(),
        }),
        TickTypes::Price(TickPrice {
            tick_type: TickType::DelayedAsk,
            price: 11.0,
            attributes: TickAttribute::default(),
        }),
        TickTypes::Size(TickSize {
            tick_type: TickType::DelayedBidSize,
            size: 3.0,
        }),
        TickTypes::Size(TickSize {
            tick_type: TickType::DelayedAskSize,
            size: 4.0,
        }),
    ] {
        process_quote_tick_result(
            Ok::<_, &'static str>(tick),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender.clone().into(),
            &quote_cache,
            clock,
            false,
        )
        .await
        .unwrap();
    }

    let mut last_quote = None;

    while let Ok(event) = receiver.try_recv() {
        if let DataEvent::Data(Data::Quote(quote)) = event {
            last_quote = Some(quote);
        }
    }

    let quote = last_quote.expect("expected at least one quote from delayed ticks");
    assert_eq!(quote.bid_price.as_decimal(), dec!(10));
    assert_eq!(quote.ask_price.as_decimal(), dec!(11));
    assert_eq!(quote.bid_size.as_decimal(), dec!(3));
    assert_eq!(quote.ask_size.as_decimal(), dec!(4));
}

#[tokio::test]
async fn test_process_quote_tick_result_emits_quote_from_delayed_price_size_ticks() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    for tick in [
        TickPriceSize {
            price_tick_type: TickType::DelayedBid,
            price: 99.5,
            attributes: TickAttribute::default(),
            size_tick_type: TickType::DelayedBidSize,
            size: 7.0,
        },
        TickPriceSize {
            price_tick_type: TickType::DelayedAsk,
            price: 100.5,
            attributes: TickAttribute::default(),
            size_tick_type: TickType::DelayedAskSize,
            size: 9.0,
        },
    ] {
        let action = process_quote_tick_result(
            Ok::<_, &'static str>(TickTypes::PriceSize(tick)),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender.clone().into(),
            &quote_cache,
            clock,
            false,
        )
        .await
        .unwrap();

        assert!(matches!(action, StreamAction::Continue));
    }

    match receiver.recv().await.unwrap() {
        DataEvent::Data(Data::Quote(quote)) => {
            assert_eq!(quote.bid_price.as_decimal(), dec!(99.5));
            assert_eq!(quote.bid_size.as_decimal(), dec!(7));
            assert_eq!(quote.ask_price.as_decimal(), dec!(100.5));
            assert_eq!(quote.ask_size.as_decimal(), dec!(9));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn test_process_quote_tick_result_emits_quote_from_price_size_tick() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::PriceSize(TickPriceSize {
            price_tick_type: TickType::Bid,
            price: 99.5,
            attributes: TickAttribute::default(),
            size_tick_type: TickType::BidSize,
            size: 7.0,
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::PriceSize(TickPriceSize {
            price_tick_type: TickType::Ask,
            price: 100.5,
            attributes: TickAttribute::default(),
            size_tick_type: TickType::AskSize,
            size: 9.0,
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    match receiver.recv().await.unwrap() {
        DataEvent::Data(Data::Quote(quote)) => {
            assert_eq!(quote.bid_price.as_f64(), 99.5);
            assert_eq!(quote.bid_size.as_f64(), 7.0);
            assert_eq!(quote.ask_price.as_f64(), 100.5);
            assert_eq!(quote.ask_size.as_f64(), 9.0);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

// A combined quote tick with price 0 and size 0 clears its side, and price 0 with a size is a
// real spread price
#[rstest]
#[case::bid(true)]
#[case::ask(false)]
fn test_update_quote_from_price_size_tick_clears_side_on_zero_price_and_size(#[case] bid: bool) {
    let mut cache = QuoteCache::new();
    let mut update = |is_bid: bool, price: f64, size: f64| {
        let tick = TickPriceSize {
            price_tick_type: if is_bid { TickType::Bid } else { TickType::Ask },
            price,
            attributes: TickAttribute::default(),
            size_tick_type: if is_bid {
                TickType::BidSize
            } else {
                TickType::AskSize
            },
            size,
        };
        update_quote_from_price_size_tick(
            &mut cache,
            instrument_id(),
            &tick,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        )
    };

    assert!(update(true, -2.0, 7.0).is_none());
    assert!(update(false, 2.0, 9.0).is_some());
    assert!(update(bid, 0.0, 0.0).is_none());
    let other_price = if bid { 3.0 } else { -3.0 };
    assert!(update(!bid, other_price, 8.0).is_none());

    let quote = update(bid, 0.0, 4.0).unwrap();
    let (price, size, other) = if bid {
        (quote.bid_price, quote.bid_size, quote.ask_price)
    } else {
        (quote.ask_price, quote.ask_size, quote.bid_price)
    };
    assert_eq!(price, Price::from("0.00"));
    assert_eq!(size, Quantity::from("4"));
    assert_eq!(other.as_f64(), other_price);
}

#[tokio::test]
async fn test_quote_sentinel_clears_side_and_suppresses_emission() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    for (tick_type, size_type, price, size) in [
        (TickType::Bid, TickType::BidSize, 99.5, 7.0),
        (TickType::Ask, TickType::AskSize, 100.5, 9.0),
    ] {
        process_quote_tick_result(
            Ok::<_, &'static str>(TickTypes::PriceSize(TickPriceSize {
                price_tick_type: tick_type,
                price,
                attributes: TickAttribute::default(),
                size_tick_type: size_type,
                size,
            })),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender.clone().into(),
            &quote_cache,
            clock,
            false,
        )
        .await
        .unwrap();
    }

    assert!(matches!(
        receiver.try_recv().unwrap(),
        DataEvent::Data(Data::Quote(_))
    ));

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::PriceSize(TickPriceSize {
            price_tick_type: TickType::Bid,
            price: -1.0,
            attributes: TickAttribute::default(),
            size_tick_type: TickType::BidSize,
            size: 0.0,
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::Ask,
            price: 101.0,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();

    assert!(receiver.try_recv().is_err());
}

#[rstest]
#[case::bid(
    TickType::Ask,
    TickType::AskSize,
    99.0,
    TickType::Bid,
    TickType::BidSize
)]
#[case::ask(
    TickType::Bid,
    TickType::BidSize,
    102.0,
    TickType::Ask,
    TickType::AskSize
)]
#[tokio::test]
async fn test_split_quote_withdrawal_during_cross(
    #[case] crossed_side: TickType,
    #[case] crossed_size: TickType,
    #[case] crossed_price: f64,
    #[case] withdrawn_side: TickType,
    #[case] withdrawn_size: TickType,
) {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let sender = sender.into();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
    let combined = |price_tick_type, price, size_tick_type, size| {
        TickTypes::PriceSize(TickPriceSize {
            price_tick_type,
            price,
            attributes: TickAttribute::default(),
            size_tick_type,
            size,
        })
    };
    let process = |tick| {
        process_quote_tick_result(
            Ok::<_, &'static str>(tick),
            instrument_id,
            IbPriceConverter::new(2),
            0,
            &sender,
            &quote_cache,
            clock,
            false,
        )
    };

    process(combined(TickType::Bid, 100.0, TickType::BidSize, 10.0))
        .await
        .unwrap();
    process(combined(TickType::Ask, 101.0, TickType::AskSize, 11.0))
        .await
        .unwrap();
    let DataEvent::Data(Data::Quote(initial)) = receiver.try_recv().unwrap() else {
        panic!("Expected the initial quote");
    };

    let crossed = process(combined(crossed_side, crossed_price, crossed_size, 12.0))
        .await
        .unwrap();
    let pending = process(TickTypes::Price(TickPrice {
        tick_type: withdrawn_side,
        price: -100.0,
        attributes: TickAttribute::default(),
    }))
    .await
    .unwrap();
    let after_price = receiver.try_recv();
    let withdrawn = process(TickTypes::Size(TickSize {
        tick_type: withdrawn_size,
        size: 0.0,
    }))
    .await
    .unwrap();
    process(TickTypes::Size(TickSize {
        tick_type: withdrawn_size,
        size: 13.0,
    }))
    .await
    .unwrap();

    assert!(matches!(crossed, StreamAction::ContinueWithoutActivity));
    assert!(
        after_price.is_err(),
        "Placeholder published {after_price:?}"
    );
    assert!(matches!(pending, StreamAction::ContinueWithoutActivity));
    assert!(matches!(withdrawn, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());
    assert_eq!(
        quote_cache.lock().await.get_last_quote(&instrument_id),
        Some(&initial)
    );
}

#[tokio::test]
async fn test_process_quote_tick_result_size_only_update_respects_filter() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::Bid,
            price: 100.0,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        true,
    )
    .await
    .unwrap();

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::Ask,
            price: 101.0,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        true,
    )
    .await
    .unwrap();

    assert!(receiver.try_recv().is_err());

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Size(TickSize {
            tick_type: TickType::BidSize,
            size: 12.0,
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        true,
    )
    .await
    .unwrap();

    process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Size(TickSize {
            tick_type: TickType::AskSize,
            size: 13.0,
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        true,
    )
    .await
    .unwrap();

    match receiver.recv().await.unwrap() {
        DataEvent::Data(Data::Quote(quote)) => {
            assert_eq!(quote.bid_size.as_f64(), 12.0);
            assert_eq!(quote.ask_size.as_f64(), 13.0);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let action = process_quote_tick_result(
        Ok::<_, &'static str>(TickTypes::Size(TickSize {
            tick_type: TickType::BidSize,
            size: 14.0,
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        true,
    )
    .await
    .unwrap();

    assert!(matches!(action, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_process_quote_tick_result_fails_on_162_error() {
    let instrument_id = instrument_id();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    let result = process_quote_tick_result(
        // ibapi delivers a request-bound 162 as an error that ends the subscription
        Err::<SubscriptionItem<TickTypes>, _>(Error::Notice(Notice {
            request_id: None,
            code: 162,
            message: String::from("Market data subscription cancelled"),
            error_time: None,
            advanced_order_reject_json: None,
        })),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await;

    let Err(e) = result else {
        panic!("a 162 error should fail the stream");
    };
    assert_eq!(
        e.to_string(),
        "Subscription error: [162] Market data subscription cancelled"
    );
}

// A gap in a market data stream is logged and the stream goes on with the next tick
#[rstest]
#[case::reconnect(Gap::Reconnected)]
#[case::lag(Gap::Lagged { skipped: 3 })]
#[tokio::test]
async fn test_market_data_stream_continues_past_gap(#[case] gap: Gap) {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let sender: EventSender<DataEvent> = sender.into();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));
    let greeks_cache = Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new()));
    let item = || Ok::<_, &'static str>(SubscriptionItem::<TickTypes>::Gap(gap));

    let quote_action = process_quote_tick_result(
        item(),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender,
        &quote_cache,
        clock,
        false,
    )
    .await
    .unwrap();
    let greeks_action = process_option_greeks_tick_result(
        item(),
        instrument_id,
        Some(OptionRight::Call),
        &sender,
        &greeks_cache,
        clock,
    )
    .await
    .unwrap();
    let index_action = process_index_price_tick_result(
        item(),
        instrument_id,
        IbPriceConverter::new(2),
        &sender,
        clock,
    )
    .await
    .unwrap();

    assert!(matches!(quote_action, StreamAction::Continue));
    assert!(matches!(greeks_action, StreamAction::Continue));
    assert!(matches!(index_action, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_process_index_price_tick_result_ignores_non_last_ticks() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();

    let action = process_index_price_tick_result(
        Ok::<_, &'static str>(TickTypes::Price(TickPrice {
            tick_type: TickType::Bid,
            price: 4500.0,
            attributes: TickAttribute::default(),
        })),
        instrument_id,
        IbPriceConverter::new(2),
        &sender.clone().into(),
        clock,
    )
    .await
    .unwrap();

    assert!(matches!(action, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn test_process_quote_tick_result_bubbles_subscription_error() {
    let instrument_id = instrument_id();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let quote_cache = Arc::new(tokio::sync::Mutex::new(QuoteCache::new()));

    let result = process_quote_tick_result(
        Err::<TickTypes, _>("boom"),
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        &quote_cache,
        clock,
        false,
    )
    .await;

    let error = result.err().unwrap();
    assert_eq!(error.to_string(), "Subscription error: boom");
}

#[tokio::test]
async fn test_process_option_greeks_tick_result_merges_partial_ticks() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let greeks_cache = Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new()));

    let bid_action = process_option_greeks_tick_result(
        Ok::<_, &'static str>(TickTypes::OptionComputation(OptionComputation {
            tick_type: TickType::BidOption,
            implied_volatility: Some(0.24),
            underlying_price: Some(155.0),
            ..Default::default()
        })),
        instrument_id,
        Some(OptionRight::Call),
        &sender.clone().into(),
        &greeks_cache,
        clock,
    )
    .await
    .unwrap();

    assert!(matches!(bid_action, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());

    let ask_action = process_option_greeks_tick_result(
        Ok::<_, &'static str>(TickTypes::OptionComputation(OptionComputation {
            tick_type: TickType::AskOption,
            implied_volatility: Some(0.26),
            underlying_price: Some(155.0),
            ..Default::default()
        })),
        instrument_id,
        Some(OptionRight::Call),
        &sender.clone().into(),
        &greeks_cache,
        clock,
    )
    .await
    .unwrap();

    assert!(matches!(ask_action, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());

    let oi_action = process_option_greeks_tick_result(
        Ok::<_, &'static str>(TickTypes::Generic(TickGeneric {
            tick_type: TickType::OptionCallOpenInterest,
            value: 1000.0,
        })),
        instrument_id,
        Some(OptionRight::Call),
        &sender.clone().into(),
        &greeks_cache,
        clock,
    )
    .await
    .unwrap();

    assert!(matches!(oi_action, StreamAction::Continue));
    assert!(receiver.try_recv().is_err());

    let model_action = process_option_greeks_tick_result(
        Ok::<_, &'static str>(TickTypes::OptionComputation(OptionComputation {
            tick_type: TickType::ModelOption,
            implied_volatility: Some(0.25),
            delta: Some(0.55),
            gamma: Some(0.02),
            vega: Some(0.15),
            theta: Some(-0.05),
            underlying_price: Some(155.0),
            ..Default::default()
        })),
        instrument_id,
        Some(OptionRight::Call),
        &sender.clone().into(),
        &greeks_cache,
        clock,
    )
    .await
    .unwrap();

    assert!(matches!(model_action, StreamAction::Continue));

    match receiver.recv().await.unwrap() {
        DataEvent::Data(Data::OptionGreeks(greeks)) => {
            assert_eq!(greeks.delta, 0.55);
            assert_eq!(greeks.gamma, 0.02);
            assert_eq!(greeks.vega, 0.15);
            assert_eq!(greeks.theta, -0.05);
            assert_eq!(greeks.rho, 0.0);
            assert_eq!(greeks.mark_iv, Some(0.25));
            assert_eq!(greeks.bid_iv, Some(0.24));
            assert_eq!(greeks.ask_iv, Some(0.26));
            assert_eq!(greeks.underlying_price, Some(155.0));
            assert_eq!(greeks.open_interest, Some(1000.0));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

// IB sends a call's open interest on the call tick and 0 on the put tick (AAPL Dec 2026
// 350 call, delayed data)
#[tokio::test]
async fn test_process_option_greeks_tick_result_ignores_other_right_open_interest() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let greeks_cache = Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new()));
    let ticks = [
        TickTypes::Size(TickSize {
            tick_type: TickType::OptionCallOpenInterest,
            size: 30680.0,
        }),
        TickTypes::Size(TickSize {
            tick_type: TickType::OptionPutOpenInterest,
            size: 0.0,
        }),
        TickTypes::OptionComputation(OptionComputation {
            tick_type: TickType::ModelOption,
            implied_volatility: Some(0.25),
            delta: Some(0.55),
            gamma: Some(0.02),
            vega: Some(0.15),
            theta: Some(-0.05),
            underlying_price: Some(155.0),
            ..Default::default()
        }),
    ];

    for tick in ticks {
        process_option_greeks_tick_result(
            Ok::<_, &'static str>(tick),
            instrument_id,
            Some(OptionRight::Call),
            &sender.clone().into(),
            &greeks_cache,
            clock,
        )
        .await
        .unwrap();
    }

    let mut open_interest = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::OptionGreeks(greeks)) => {
                open_interest.push(greeks.open_interest);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert_eq!(open_interest.last(), Some(&Some(30680.0)));
}

#[tokio::test]
async fn test_process_option_greeks_tick_result_fails_on_162_error() {
    let instrument_id = instrument_id();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let clock = get_atomic_clock_realtime();
    let greeks_cache = Arc::new(tokio::sync::Mutex::new(OptionGreeksCache::new()));

    let result = process_option_greeks_tick_result(
        // ibapi delivers a request-bound 162 as an error that ends the subscription
        Err::<SubscriptionItem<TickTypes>, _>(Error::Notice(Notice {
            request_id: None,
            code: 162,
            message: String::from("Market data subscription cancelled"),
            error_time: None,
            advanced_order_reject_json: None,
        })),
        instrument_id,
        Some(OptionRight::Call),
        &sender.clone().into(),
        &greeks_cache,
        clock,
    )
    .await;

    let Err(e) = result else {
        panic!("a 162 error should fail the stream");
    };
    assert_eq!(
        e.to_string(),
        "Subscription error: [162] Market data subscription cancelled"
    );
}

#[rstest]
fn test_send_quote_tick_returns_continue_for_none() {
    let instrument_id = instrument_id();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    assert!(matches!(
        send_quote_tick(None, &sender.into(), instrument_id),
        StreamAction::Continue
    ));
}

#[rstest]
fn test_update_quote_from_price_tick_ignores_last() {
    let instrument_id = instrument_id();
    let mut cache = QuoteCache::new();

    let quote = update_quote_from_price_tick(
        &mut cache,
        instrument_id,
        &TickPrice {
            tick_type: TickType::Last,
            price: 100.0,
            attributes: TickAttribute::default(),
        },
        IbPriceConverter::new(2),
        0,
        nautilus_core::UnixNanos::new(1),
        nautilus_core::UnixNanos::new(1),
    );

    assert!(quote.is_none());
}
