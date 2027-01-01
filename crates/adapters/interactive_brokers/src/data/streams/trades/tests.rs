// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

use std::time::Duration;

use ibapi::{
    Error,
    market_data::realtime::{TickAttributeLast, TickLast},
    subscriptions::{Gap, SubscriptionItem},
};
use nautilus_common::messages::DataEvent;
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::{Data, QuoteTick},
    types::Price,
};
use tokio_util::sync::CancellationToken;

use super::{
    ClientId, InteractiveBrokersSubscriptionIdle, StreamAction, process_tick_by_tick_quote_stream,
    process_trade_stream,
};
use crate::{
    data::{
        convert::IbPriceConverter,
        streams::tests::{disabled_monitor, idle_monitor, instrument_id, notice, receive_idle},
    },
    stubs::{ChannelSubscription, currency_pair},
};

#[tokio::test]
async fn test_process_trade_stream_emits_trade_tick() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (trade_sender, trade_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(trade_receiver);
    let cancellation_token = CancellationToken::new();
    let clock = get_atomic_clock_realtime();

    trade_sender
        .send(Ok(TickLast {
            time: time::OffsetDateTime::UNIX_EPOCH,
            price: 4500.25,
            size: 3.0,
            attributes: TickAttributeLast {
                past_limit: false,
                unreported: false,
            },
            exchange: String::from("CBOE"),
            special_conditions: String::new(),
        }))
        .unwrap();

    drop(trade_sender);

    process_trade_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        clock,
        &cancellation_token,
        disabled_monitor(),
    )
    .await
    .unwrap();

    match receiver.recv().await.unwrap() {
        DataEvent::Data(Data::Trade(trade)) => {
            assert_eq!(trade.price.as_f64(), 4500.25);
            assert_eq!(trade.size.as_f64(), 3.0);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn test_process_trade_stream_numbers_equal_trades_until_a_marker() {
    let trade = || {
        Ok(SubscriptionItem::Data(TickLast {
            time: time::OffsetDateTime::UNIX_EPOCH,
            price: 4500.25,
            size: 3.0,
            attributes: TickAttributeLast {
                past_limit: false,
                unreported: false,
            },
            exchange: String::from("CBOE"),
            special_conditions: String::new(),
        }))
    };
    let mut subscription = futures_util::stream::iter([
        trade(),
        trade(),
        Ok(SubscriptionItem::Gap(Gap::Reconnected)),
        trade(),
    ]);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();

    process_trade_stream(
        &mut subscription,
        instrument_id(),
        IbPriceConverter::new(2),
        0,
        &sender.into(),
        get_atomic_clock_realtime(),
        &CancellationToken::new(),
        disabled_monitor(),
    )
    .await
    .unwrap();

    let mut trade_ids = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::Trade(trade)) => trade_ids.push(trade.trade_id.to_string()),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    assert_eq!(trade_ids, ["0-4500.25-3", "0-4500.25-3-1", "0-4500.25-3"]);
}

async fn quote_from_tick_by_tick_stream(
    prices: IbPriceConverter,
    bid_price: f64,
    ask_price: f64,
) -> QuoteTick {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (quote_sender, quote_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(quote_receiver);
    let cancellation_token = CancellationToken::new();
    let clock = get_atomic_clock_realtime();

    quote_sender
        .send(Ok(ibapi::market_data::realtime::TickBidAsk {
            time: time::OffsetDateTime::UNIX_EPOCH,
            price_bid: bid_price,
            price_ask: ask_price,
            size_bid: 10.0,
            size_ask: 20.0,
            attributes: ibapi::market_data::realtime::TickAttributeBidAsk {
                bid_past_low: false,
                ask_past_high: false,
            },
        }))
        .unwrap();

    drop(quote_sender);

    process_tick_by_tick_quote_stream(
        &mut subscription,
        instrument_id,
        prices,
        0,
        &sender.clone().into(),
        clock,
        &cancellation_token,
        disabled_monitor(),
    )
    .await
    .unwrap();

    match receiver.recv().await.unwrap() {
        DataEvent::Data(Data::Quote(quote)) => quote,
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn test_process_tick_by_tick_quote_stream_divides_magnified_quote() {
    let quote = quote_from_tick_by_tick_stream(
        IbPriceConverter::new(4).with_price_magnifier(100),
        486.25,
        486.5,
    )
    .await;

    assert_eq!(quote.bid_price, Price::from("4.8625"));
    assert_eq!(quote.ask_price, Price::from("4.8650"));
    assert_eq!(quote.bid_size.as_f64(), 10.0);
    assert_eq!(quote.ask_size.as_f64(), 20.0);
}

#[tokio::test]
async fn test_process_tick_by_tick_quote_stream_rounds_fx_bid_down_and_ask_up() {
    let instrument = currency_pair("EUR", "USD", 5, "0.00005");

    let quote = quote_from_tick_by_tick_stream(
        IbPriceConverter::for_instrument(&instrument, 1),
        1.12098,
        1.12099,
    )
    .await;

    assert_eq!(quote.bid_price, Price::from("1.12095"));
    assert_eq!(quote.ask_price, Price::from("1.12100"));
}

#[tokio::test]
async fn test_process_trade_stream_10089_ends_with_ib_text() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (trade_sender, trade_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(trade_receiver);

    trade_sender
        .send(Err(Error::Notice(notice(
            10089,
            "Requested market data requires additional subscription for API.",
        ))))
        .unwrap();

    let result = process_trade_stream(
        &mut subscription,
        instrument_id(),
        IbPriceConverter::new(2),
        0,
        &sender.into(),
        get_atomic_clock_realtime(),
        &CancellationToken::new(),
        disabled_monitor(),
    )
    .await;

    assert_eq!(
        result.err().unwrap().to_string(),
        "Subscription error: [10089] Requested market data requires additional subscription for API.",
    );
}

#[tokio::test]
async fn test_process_trade_stream_emits_negative_price_and_skips_sentinel() {
    let instrument_id = instrument_id();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    let (trade_sender, trade_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut subscription = ChannelSubscription::new(trade_receiver);
    let cancellation_token = CancellationToken::new();
    let clock = get_atomic_clock_realtime();

    for (price, size) in [(-1.0, 0.0), (-1.0, 3.0), (-1.25, 2.0)] {
        trade_sender
            .send(Ok(TickLast {
                time: time::OffsetDateTime::UNIX_EPOCH,
                price,
                size,
                attributes: TickAttributeLast {
                    past_limit: false,
                    unreported: false,
                },
                exchange: String::from("CBOE"),
                special_conditions: String::new(),
            }))
            .unwrap();
    }

    drop(trade_sender);

    process_trade_stream(
        &mut subscription,
        instrument_id,
        IbPriceConverter::new(2),
        0,
        &sender.clone().into(),
        clock,
        &cancellation_token,
        disabled_monitor(),
    )
    .await
    .unwrap();

    let mut trades = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        match event {
            DataEvent::Data(Data::Trade(trade)) => {
                trades.push((trade.price.as_f64(), trade.size.as_f64()));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    assert_eq!(trades, vec![(-1.0, 3.0), (-1.25, 2.0)]);
}

#[tokio::test(start_paused = true)]
async fn trade_farm_notices_do_not_hide_idle_subscription() {
    let (monitor, mut receiver) = idle_monitor(Some(5));
    let notices = (0..1000).map(|_| {
        Ok(SubscriptionItem::Notice(notice(
            2108,
            "Market data farm is inactive",
        )))
    });
    let mut subscription = futures_util::StreamExt::chain(
        futures_util::stream::iter(notices),
        futures_util::stream::pending::<Result<SubscriptionItem<TickLast>, Error>>(),
    );
    let cancellation = monitor.cancellation_token.clone();
    let task_cancellation = cancellation.clone();
    let sender = monitor.data_sender.clone();
    let clock = monitor.clock;

    let task = tokio::spawn(async move {
        process_trade_stream(
            &mut subscription,
            instrument_id(),
            IbPriceConverter::new(2),
            0,
            &sender,
            clock,
            &task_cancellation,
            monitor,
        )
        .await
        .unwrap()
    });

    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    let event = receive_idle(&mut receiver);
    cancellation.cancel();
    let action = task.await.unwrap();
    assert_eq!(
        event,
        InteractiveBrokersSubscriptionIdle {
            client_id: ClientId::from("IB-DATA-17"),
            instrument_id: instrument_id(),
            subscription: "trades".to_string(),
            idle_timeout_secs: 5,
            last_data_received_ns: None,
            ts_event: UnixNanos::from(101_u64),
            ts_init: UnixNanos::from(101_u64),
        }
    );
    assert!(matches!(action, StreamAction::Stop));
    assert!(receiver.is_empty());
}
