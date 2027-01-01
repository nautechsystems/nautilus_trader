// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers market data stream processing.

mod bars;
mod depth;
mod quotes;
mod trades;

#[cfg(test)]
mod tests;

use std::{
    fmt::Display,
    pin::Pin,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use ahash::AHashMap;
use futures_util::Stream;
use ibapi::{
    Error,
    contracts::{OptionRight, tick_types::TickType},
    market_data::{
        IgnoreSize, SmartDepth, TradingHours,
        historical::{
            Bar as HistoricalBar, BarCompletion, BarSize as HistoricalBarSize, HistoricalDataFrame,
            StreamedBar, WhatToShow as HistoricalWhatToShow,
        },
        realtime::{
            Bar as RealtimeBar, DepthOperation, DepthSide, GenericTick, MarketDepths, Reroute,
            TickGeneric, TickPrice, TickPriceSize, TickSize, TickTypes,
            WhatToShow as RealtimeWhatToShow,
        },
    },
    notices::LIVE_UPDATES_DISCONNECTED_CODE,
    prelude::StreamExt,
    subscriptions::{Gap, Resubscribable, Subscription, SubscriptionItem},
};
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::{UnixNanos, time::AtomicTime};
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, Data, InstrumentStatus, OrderBookDelta, QuoteTick,
        option_chain::OptionGreeks,
    },
    enums::{BookAction, MarketStatusAction, OrderSide},
    identifiers::{ClientId, InstrumentId},
    types::{Price, Quantity},
};
use tokio_util::sync::CancellationToken;

pub(super) use self::{
    bars::{handle_historical_bars_subscription, handle_realtime_bars_subscription},
    depth::handle_market_depth_subscription,
    quotes::{
        handle_index_price_subscription, handle_option_greeks_subscription,
        handle_quote_subscription,
    },
    trades::{handle_tick_by_tick_quote_subscription, handle_trade_subscription},
};
use crate::{
    common::{
        consts::CONNECTIVITY_RESTORED_DATA_LOST_CODE,
        resubscribing::{ItemStream, ResubscriptionItem, resubscribing_items},
    },
    config::InteractiveBrokersDataClientConfig,
    data::{
        cache::{OptionGreeksCache, QuoteCache},
        convert::{
            IbPriceConverter, bar_type_to_ib_bar_size, ib_bar_to_nautilus_bar,
            ib_timestamp_to_unix_nanos,
        },
        parse::{
            log_tick_parse_error, parse_index_price, parse_market_depth_operation,
            parse_option_open_interest, parse_quote_tick, parse_trade_tick,
        },
    },
    data_types::InteractiveBrokersSubscriptionIdle,
};

enum StreamAction {
    Continue,
    ContinueWithoutActivity,
    Stop,
    Resubscribe,
    PacingRefused(ibapi::notices::Notice),
    // The stream ended without an error
    Ended,
}

/// What one subscription's stream reads with and sends to.
pub(super) struct StreamContext {
    pub(super) stream_config: StreamConfig,
    // Set when a stream delivers market data, as its idle monitor counts it
    pub(super) delivered: Arc<AtomicBool>,
    pub(super) client: Arc<ibapi::Client>,
    pub(super) data_sender: EventSender<DataEvent>,
    pub(super) clock: &'static AtomicTime,
    pub(super) cancellation_token: CancellationToken,
    pub(super) instrument_id: InstrumentId,
    pub(super) prices: IbPriceConverter,
    pub(super) size_precision: u8,
}

type StreamFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug)]
pub(super) struct StreamConfig {
    client_id: ClientId,
    all_last_trades: bool,
    idle_timeout_secs: Option<u64>,
    request_timeout: Duration,
    book_snapshot_timeout: Duration,
}

impl StreamConfig {
    pub(super) fn new(client_id: ClientId, config: &InteractiveBrokersDataClientConfig) -> Self {
        Self {
            client_id,
            all_last_trades: config.all_last_trades,
            idle_timeout_secs: config.subscription_idle_timeout_secs,
            request_timeout: Duration::from_secs(config.request_timeout),
            book_snapshot_timeout: Duration::from_secs(config.book_snapshot_timeout_secs),
        }
    }
}

impl StreamContext {
    // A context for another stream of the same subscription, which starts with nothing delivered
    pub(super) fn restarted(&self) -> Self {
        Self {
            stream_config: self.stream_config,
            delivered: Arc::default(),
            client: Arc::clone(&self.client),
            data_sender: self.data_sender.clone(),
            clock: self.clock,
            cancellation_token: self.cancellation_token.clone(),
            instrument_id: self.instrument_id,
            prices: self.prices,
            size_precision: self.size_precision,
        }
    }

    fn monitor(&self, subscription: impl Into<String>) -> SubscriptionMonitor {
        let timeout = self
            .stream_config
            .idle_timeout_secs
            .map(Duration::from_secs);

        SubscriptionMonitor {
            delivered: Arc::clone(&self.delivered),
            client_id: self.stream_config.client_id,
            instrument_id: self.instrument_id,
            subscription: subscription.into(),
            timeout,
            deadline: timeout.and_then(|timeout| tokio::time::Instant::now().checked_add(timeout)),
            last_data_received_ns: None,
            data_sender: self.data_sender.clone(),
            clock: self.clock,
            cancellation_token: self.cancellation_token.clone(),
        }
    }
}

struct SubscriptionMonitor {
    delivered: Arc<AtomicBool>,
    client_id: ClientId,
    instrument_id: InstrumentId,
    subscription: String,
    timeout: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
    last_data_received_ns: Option<u64>,
    data_sender: EventSender<DataEvent>,
    clock: &'static AtomicTime,
    cancellation_token: CancellationToken,
}

impl SubscriptionMonitor {
    async fn wait_for_idle(&self) {
        match self.deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending::<()>().await,
        }
    }

    fn received_data(&mut self) {
        self.delivered
            .store(true, std::sync::atomic::Ordering::Relaxed);

        if let Some(timeout) = self.timeout {
            self.last_data_received_ns = Some(self.clock.get_time_ns().as_u64());
            self.deadline = tokio::time::Instant::now().checked_add(timeout);
        }
    }

    fn notify_idle(&mut self) -> bool {
        if self.deadline.take().is_none() || self.cancellation_token.is_cancelled() {
            return true;
        }

        let Some(timeout) = self.timeout else {
            return true;
        };

        let now = self.clock.get_time_ns();

        let event = InteractiveBrokersSubscriptionIdle {
            client_id: self.client_id,
            instrument_id: self.instrument_id,
            subscription: self.subscription.clone(),
            idle_timeout_secs: timeout.as_secs(),
            last_data_received_ns: self.last_data_received_ns,
            ts_event: now,
            ts_init: now,
        };

        log::warn!(
            "IB {} subscription for {} has received no market data for {}s",
            self.subscription,
            self.instrument_id,
            timeout.as_secs(),
        );
        self.data_sender
            .send(DataEvent::Data(Data::from(event)))
            .is_ok()
    }
}

// Streams the items of the subscriptions `open_fn` opens, reopening after a transport reconnect,
// a 10182 on a keep-up-to-date bar request, a 1101, or a lag of the notice stream. TWS resumes
// a stream on its request when its farm is back after a data farm outage, with a 1102 or without
// one, so only a stream `process_fn` asks to resubscribe, such as a depth stream stalled on one
// side, is opened again here: its request is cancelled first, and the new one goes out a second
// later.
async fn run_stream<T, I, Open, Process>(
    context: &StreamContext,
    open_fn: Open,
    mut process_fn: Process,
) -> anyhow::Result<()>
where
    T: Resubscribable + Send + Sync + 'static,
    I: From<ResubscriptionItem<T>> + 'static,
    Open:
        for<'a> FnMut(&'a StreamContext) -> StreamFuture<'a, Result<Subscription<T>, Error>> + Send,
    Process: for<'a, 'b> FnMut(
        &'a mut ItemStream<'b, I>,
        &'a StreamContext,
    ) -> StreamFuture<'a, anyhow::Result<StreamAction>>,
{
    // A clone of the open subscription, so a reopen can cancel it first
    let opened: parking_lot::Mutex<Option<Subscription<T>>> = parking_lot::Mutex::new(None);
    let open_fn = parking_lot::Mutex::new(open_fn);
    let mut reopened_after_end = false;
    let mut pacing_backoff = StreamBackoff::default();

    loop {
        // Data from a reopened stream shows it working again, so a later end reopens it once more
        context
            .delivered
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let items = resubscribing_items(&context.client, &opened, || {
            let open_fn = &open_fn;
            async move { open_with_retry(context, || (open_fn.lock())(context)).await }
        });
        let mut items: ItemStream<'_, I> = Box::pin(futures_util::StreamExt::map(items, |item| {
            if let ResubscriptionItem::Subscription(Ok(SubscriptionItem::Notice(notice))) = &item
                && notice.code == CONNECTIVITY_RESTORED_DATA_LOST_CODE
            {
                log::warn!(
                    "IB lost market data for {} (1101); requesting the stream again",
                    context.instrument_id,
                );
            }
            item.into()
        }));

        let action = process_fn(&mut items, context).await?;
        if context.delivered.load(std::sync::atomic::Ordering::Relaxed) {
            reopened_after_end = false;
            pacing_backoff = StreamBackoff::default();
        }

        let delay = match action {
            StreamAction::Stop | StreamAction::Continue | StreamAction::ContinueWithoutActivity => {
                return Ok(());
            }
            StreamAction::Ended if reopened_after_end => {
                log::error!(
                    "IB stream for {} ended again after its reopen; stopping",
                    context.instrument_id,
                );
                return Ok(());
            }
            StreamAction::Ended => {
                log::warn!(
                    "IB stream for {} ended without an error; reopening it once",
                    context.instrument_id,
                );
                reopened_after_end = true;
                STREAM_REOPEN_DELAY
            }
            StreamAction::Resubscribe => {
                reopened_after_end = false;
                STREAM_REOPEN_DELAY
            }
            StreamAction::PacingRefused(notice) => {
                let Some(delay) = pacing_backoff.next_delay() else {
                    anyhow::bail!(
                        "IB historical bar stream exhausted its pacing retries: {notice}"
                    );
                };
                log::warn!(
                    "IB historical bars for {} were paced: {notice}; retrying in {}s",
                    context.instrument_id,
                    delay.as_secs()
                );
                delay
            }
        };

        // The cancel goes out before the new request: at the account's depth line limit, a new
        // depth request ahead of it draws error 309 and ends the stream
        let subscription = opened.lock().take();
        if let Some(subscription) = subscription {
            subscription.cancel().await;
        }
        drop(items);

        tokio::select! {
            () = context.cancellation_token.cancelled() => return Ok(()),
            () = tokio::time::sleep(delay) => {}
        }
    }
}

// Opens a stream, retrying a request that failed to go out for a reason that can pass, such as
// a socket write error, with a doubling delay. A lost connection is left to `resubscribing`,
// which waits for the reconnect, and an error that would recur, such as an unsupported request
// or a client that shut down, fails at once
async fn open_with_retry<T, F>(
    context: &StreamContext,
    mut open: impl FnMut() -> F,
) -> Result<Subscription<T>, Error>
where
    T: Resubscribable,
    F: Future<Output = Result<Subscription<T>, Error>>,
{
    let mut backoff = StreamBackoff::default();

    loop {
        match open().await {
            Err(e @ (Error::Io(_) | Error::Timeout)) if !e.is_connection_lost() => {
                let Some(delay) = backoff.next_delay() else {
                    return Err(e);
                };
                log::warn!(
                    "Failed to open IB stream for {}: {e}; retrying in {}s",
                    context.instrument_id,
                    delay.as_secs(),
                );
                tokio::time::sleep(delay).await;
            }
            result => return result,
        }
    }
}

#[derive(Default)]
struct StreamBackoff {
    retries: u32,
}

impl StreamBackoff {
    fn next_delay(&mut self) -> Option<Duration> {
        if self.retries == STREAM_OPEN_RETRIES {
            return None;
        }

        let delay = STREAM_REOPEN_DELAY * (1 << self.retries);
        self.retries += 1;
        Some(delay)
    }
}

const STREAM_OPEN_RETRIES: u32 = 5;

// The wait between cancelling a stream's request and requesting it again
const STREAM_REOPEN_DELAY: Duration = Duration::from_secs(1);

pub(super) async fn monitor_notice_stream(
    client: Arc<ibapi::Client>,
    cancellation_token: CancellationToken,
    session_established: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    let mut notices = client.notice_stream();

    loop {
        tokio::select! {
            () = cancellation_token.cancelled() => return Ok(()),
            notice = notices.next() => {
                if notice.is_none() {
                    if !cancellation_token.is_cancelled() {
                        log::warn!(
                            "IB notice stream ended; data client is disconnected",
                        );
                        session_established.store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    return Ok(());
                }
            }
        }
    }
}

async fn process_market_data_stream<S, Process>(
    subscription: &mut S,
    context: &StreamContext,
    mut process_fn: Process,
    mut monitor: SubscriptionMonitor,
) -> anyhow::Result<StreamAction>
where
    S: Stream<Item = Result<SubscriptionItem<TickTypes>, Error>> + Unpin,
    Process: for<'a> FnMut(
        Result<SubscriptionItem<TickTypes>, Error>,
        &'a StreamContext,
    ) -> StreamFuture<'a, anyhow::Result<StreamAction>>,
{
    loop {
        tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => return Ok(StreamAction::Stop),
            () = monitor.wait_for_idle() => {
                if !monitor.notify_idle() {
                    return Ok(StreamAction::Stop);
                }
            }
            tick_result = subscription.next() => {
                let Some(tick_result) = tick_result else {
                    log::warn!(
                        "IB market data stream ended unexpectedly for {}",
                        context.instrument_id,
                    );
                    return Ok(StreamAction::Ended);
                };

                if let Ok(SubscriptionItem::Data(TickTypes::Reroute(reroute))) = &tick_result {
                    log_market_data_reroute(context.instrument_id, reroute);
                    return Ok(StreamAction::Stop);
                }

                let is_data = matches!(
                    &tick_result,
                    Ok(SubscriptionItem::Data(tick))
                        if !matches!(tick, TickTypes::SnapshotEnd | TickTypes::RequestParameters(_) | TickTypes::MarketDataType(_))
                );
                let action = process_fn(tick_result, context).await?;
                if is_data && !matches!(action, StreamAction::ContinueWithoutActivity) {
                    monitor.received_data();
                }

                match action {
                    StreamAction::Continue | StreamAction::ContinueWithoutActivity => {}
                    action => return Ok(action),
                }
            }
        }
    }
}

// Reads `subscription` until it is cancelled, ends, or fails, and hands each data item to
// `handle`, which returns whether to go on; `kind` and `label` name the stream in logs
async fn process_items<S, T>(
    subscription: &mut S,
    kind: &str,
    label: &(dyn Display + Sync),
    cancellation_token: &CancellationToken,
    mut monitor: SubscriptionMonitor,
    mut handle: impl FnMut(T) -> anyhow::Result<bool>,
) -> anyhow::Result<StreamAction>
where
    S: Stream<Item = Result<SubscriptionItem<T>, Error>> + Unpin,
{
    loop {
        tokio::select! {
            biased;
            () = cancellation_token.cancelled() => {
                log::debug!("IB {kind} subscription cancelled for {label}");
                return Ok(StreamAction::Stop);
            }
            () = monitor.wait_for_idle() => {
                if !monitor.notify_idle() {
                    return Ok(StreamAction::Stop);
                }
            }
            item = subscription.next() => match item {
                Some(Ok(SubscriptionItem::Data(data))) => {
                    monitor.received_data();
                    if !handle(data)? {
                        return Ok(StreamAction::Stop);
                    }
                }
                Some(Ok(SubscriptionItem::Gap(gap))) => {
                    log::debug!("IB {kind} gap for {label}: {gap}");
                }
                Some(Ok(SubscriptionItem::Notice(notice))) => {
                    log::debug!("IB {kind} notice for {label}: {} - {}", notice.code, notice.message);
                }
                Some(Err(e)) => anyhow::bail!("Subscription error: {e}"),
                None => {
                    log::warn!("IB {kind} stream ended unexpectedly for {label}");
                    return Ok(StreamAction::Ended);
                }
            },
        }
    }
}

// TWS ends a CFD request it answers with the underlying to request instead, so the
// subscription stays without data until it targets the underlying
fn log_market_data_reroute(instrument_id: InstrumentId, reroute: &Reroute) {
    log::error!(
        "IB rerouted the market data request for {instrument_id} to underlying contract ID {} on {}; subscribe to the underlying instead",
        reroute.contract_id,
        reroute.exchange,
    );
}
