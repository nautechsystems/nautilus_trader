// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests;

use std::{
    convert::Infallible,
    sync::atomic::{AtomicU64, Ordering},
};

use ibapi::notices::TwsLink;
use nautilus_live::book::recovery::BookRecoveryState;

use super::*;

// One depth side silent this long while the other side updates means IB stopped sending it
const DEPTH_SIDE_STALL_TIMEOUT: Duration = Duration::from_secs(300);
const DEPTH_SIDE_LIVE_WINDOW: Duration = Duration::from_secs(10);
// The least time between two depth requests made again after the library dropped rows
const DEPTH_LAG_RESUBSCRIBE_INTERVAL: Duration = Duration::from_secs(60);

const DEPTH_STALL_CHECK_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, thiserror::Error)]
#[error("{0}")]
struct DepthRecoveryError(String);

/// Requests a depth book again while its requests deliver no rows.
struct DepthRecovery {
    // Zero disables recovery
    timeout: Duration,
    link_up: Box<dyn Fn() -> bool + Send + Sync>,
    state: parking_lot::Mutex<BookRecoveryState<DepthRecoveryError>>,
    overdue: tokio::sync::Notify,
    replace: tokio::sync::watch::Sender<()>,
    requested: tokio::sync::watch::Sender<()>,
}

impl DepthRecovery {
    fn new(timeout: Duration, link_up: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            timeout,
            link_up: Box::new(link_up),
            state: parking_lot::Mutex::default(),
            overdue: tokio::sync::Notify::new(),
            replace: tokio::sync::watch::Sender::new(()),
            requested: tokio::sync::watch::Sender::new(()),
        }
    }

    // When a request made now is overdue its first row
    fn deadline(&self) -> Option<tokio::time::Instant> {
        if self.timeout.is_zero() {
            return None;
        }

        tokio::time::Instant::now().checked_add(self.timeout)
    }

    // Lets the running episode accept the rows of the request just made
    fn request_made(&self) {
        if let Some(episode) = self.state.lock().current() {
            episode.gate.open();
        }

        self.requested.send_replace(());
    }

    fn accept(&self) {
        if let Some(episode) = self.state.lock().current()
            && episode.is_running()
        {
            episode.accept();
        }
    }

    // Runs an episode for each overdue request made while none is running
    async fn run(&self, instrument_id: InstrumentId) -> Infallible {
        loop {
            self.overdue.notified().await;
            let Some(episode) = self.state.lock().claim() else {
                continue;
            };
            episode
                .run(
                    format!("IB market depth for {instrument_id}"),
                    self.timeout,
                    |_, _| {
                        // The wait for rows starts at the replacement request, after the
                        // cancel and the reopen delay
                        let mut requested = self.requested.subscribe();
                        self.replace.send_replace(());

                        async move {
                            requested
                                .changed()
                                .await
                                .map_err(|e| DepthRecoveryError(e.to_string()))
                        }
                    },
                    |_| true,
                    DepthRecoveryError,
                    || DepthRecoveryError("no depth rows arrived".to_string()),
                )
                .await;
        }
    }
}

/// When each side of a depth subscription last updated.
#[derive(Debug, Default)]
struct DepthSideUpdates {
    bid: Option<tokio::time::Instant>,
    ask: Option<tokio::time::Instant>,
}

impl DepthSideUpdates {
    fn record(&mut self, side: OrderSide, at: tokio::time::Instant) {
        match side {
            OrderSide::Buy => self.bid = Some(at),
            _ => self.ask = Some(at),
        }
    }

    // Returns the side that has been silent past the stall timeout while the other side is live
    fn stalled_side(&self, now: tokio::time::Instant) -> Option<OrderSide> {
        let (bid, ask) = (self.bid?, self.ask?);
        let stalled = |silent: tokio::time::Instant, live: tokio::time::Instant| {
            now.duration_since(silent) >= DEPTH_SIDE_STALL_TIMEOUT
                && now.duration_since(live) <= DEPTH_SIDE_LIVE_WINDOW
        };

        if stalled(ask, bid) {
            Some(OrderSide::Sell)
        } else if stalled(bid, ask) {
            Some(OrderSide::Buy)
        } else {
            None
        }
    }
}

async fn process_market_depth_stream<S>(
    subscription: &mut S,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    size_precision: u8,
    data_sender: &EventSender<DataEvent>,
    clock: &'static AtomicTime,
    cancellation_token: &CancellationToken,
    mut monitor: SubscriptionMonitor,
    lag_resubscribed: &parking_lot::Mutex<Option<tokio::time::Instant>>,
    sequence: &AtomicU64,
    recovery: &DepthRecovery,
) -> anyhow::Result<StreamAction>
where
    S: Stream + Unpin,
    S::Item: Into<ResubscriptionItem<MarketDepths>>,
{
    let mut ladder = DepthLadder::default();
    let mut side_updates = DepthSideUpdates::default();
    let mut stall_check = tokio::time::interval(DEPTH_STALL_CHECK_INTERVAL);
    stall_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // When the interval after the last lag resubscribe ends, for a lag within it
    let mut lag_pending: Option<tokio::time::Instant> = None;
    // This request is a replacement for any asked before it
    let mut replace = recovery.replace.subscribe();
    let mut row_due = recovery.deadline();
    recovery.request_made();

    // Each (re)established stream re-sends the full depth, so clear any levels
    // left in the engine book by a previous stream before applying its deltas.
    if !send_depth_stream_clear(
        instrument_id,
        sequence.load(Ordering::Relaxed),
        data_sender,
        clock,
    ) {
        return Ok(StreamAction::Stop);
    }

    loop {
        tokio::select! {
            biased;
            () = cancellation_token.cancelled() => {
                return Ok(StreamAction::Stop);
            }
            Ok(()) = replace.changed() => {
                log::warn!(
                    "IB market depth for {instrument_id} delivered no rows within {}s; resubscribing",
                    recovery.timeout.as_secs()
                );
                return Ok(StreamAction::Resubscribe);
            }
            () = tokio::time::sleep_until(row_due.unwrap_or_else(tokio::time::Instant::now)),
                if row_due.is_some() =>
            {
                // IB sends no rows while its link is down, so the request is checked again later
                if (recovery.link_up)() {
                    row_due = None;

                    if !recovery.state.lock().is_running() {
                        recovery.overdue.notify_one();
                    }
                } else {
                    row_due = recovery.deadline();
                }
            }
            () = monitor.wait_for_idle() => {
                if !monitor.notify_idle() {
                    return Ok(StreamAction::Stop);
                }
            }
            () = tokio::time::sleep_until(lag_pending.unwrap_or_else(tokio::time::Instant::now)),
                if lag_pending.is_some() =>
            {
                *lag_resubscribed.lock() = Some(tokio::time::Instant::now());
                log::warn!(
                    "IB market depth for {instrument_id} lost rows within the resubscribe interval; resubscribing"
                );
                return Ok(StreamAction::Resubscribe);
            }
            _ = stall_check.tick() => {
                if let Some(side) = side_updates.stalled_side(tokio::time::Instant::now()) {
                    log::warn!(
                        "IB market depth for {instrument_id} stalled on the {side} side while the other side updates; resubscribing"
                    );
                    return Ok(StreamAction::Resubscribe);
                }
            }
            depth_result = subscription.next() => {
                let Some(item) = depth_result.map(Into::into) else {
                    log::warn!("IB market depth stream ended unexpectedly for {instrument_id}");
                    return Ok(StreamAction::Ended);
                };

                if let Some(cause) = reopen_cause(&item) {
                    log::info!("IB market depth for {instrument_id} reopens after {cause}");
                    side_updates = DepthSideUpdates::default();
                    ladder = DepthLadder::default();
                    lag_pending = None;
                    row_due = recovery.deadline();
                    recovery.state.lock().reset_on_reconnect();

                    if !send_depth_stream_clear(instrument_id, next_sequence(sequence), data_sender, clock) {
                        return Ok(StreamAction::Stop);
                    }
                    continue;
                }
                match Result::from(item) {
                    // OBSERVED, paper TWS 2026-11-30, cuts 15 s to 20 min: one 317 at the first
                    // farm break, no second one, and the whole book as inserts at the resume
                    Ok(SubscriptionItem::Data(MarketDepths::Reset)) => {
                        monitor.received_data();
                        side_updates = DepthSideUpdates::default();
                        ladder = DepthLadder::default();
                        lag_pending = None;
                        // TWS resends the book itself
                        row_due = None;

                        if !send_depth_stream_clear(instrument_id, next_sequence(sequence), data_sender, clock) {
                            return Ok(StreamAction::Stop);
                        }
                    }
                    Ok(SubscriptionItem::Data(MarketDepths::MarketDepth(depth))) => {
                        monitor.received_data();
                        row_due = None;
                        recovery.accept();
                        let row = DepthRow {
                            side: depth.side,
                            operation: depth.operation,
                            position: depth.position,
                            price: depth.price,
                            size: depth.size,
                        };
                        if !send_depth_row(&row, &mut ladder, &mut side_updates, sequence, instrument_id, prices, size_precision, data_sender, clock) {
                            return Ok(StreamAction::Stop);
                        }
                    }
                    Ok(SubscriptionItem::Data(MarketDepths::MarketDepthL2(depth))) => {
                        monitor.received_data();
                        row_due = None;
                        recovery.accept();
                        let row = DepthRow {
                            side: depth.side,
                            operation: depth.operation,
                            position: depth.position,
                            price: depth.price,
                            size: depth.size,
                        };
                        if !send_depth_row(&row, &mut ladder, &mut side_updates, sequence, instrument_id, prices, size_precision, data_sender, clock) {
                            return Ok(StreamAction::Stop);
                        }
                    }
                    Ok(SubscriptionItem::Data(MarketDepths::Reroute(reroute))) => {
                        log_market_data_reroute(instrument_id, &reroute);
                        return Ok(StreamAction::Stop);
                    }
                    // Rows were dropped, so the book no longer matches IB's. A consumer that
                    // stays too slow would lag again at once, so the book is requested again at
                    // most once per interval
                    Ok(SubscriptionItem::Gap(gap @ Gap::Lagged { .. })) => {
                        let now = tokio::time::Instant::now();
                        let mut last = lag_resubscribed.lock();
                        if let Some(next) = last
                            .map(|last| last + DEPTH_LAG_RESUBSCRIBE_INTERVAL)
                            .filter(|next| now < *next)
                        {
                            lag_pending = Some(next);
                            log::warn!(
                                "IB market depth for {instrument_id} lost rows again ({gap}); its book can differ from IB's until it is requested again in {}s",
                                next.duration_since(now).as_secs()
                            );
                        } else {
                            *last = Some(now);
                            log::warn!(
                                "IB market depth for {instrument_id} lost rows ({gap}); resubscribing"
                            );
                            return Ok(StreamAction::Resubscribe);
                        }
                    }
                    Ok(SubscriptionItem::Notice(notice)) => {
                        log::info!(
                            "IB market depth notice for {}: {} - {}",
                            instrument_id,
                            notice.code,
                            notice.message
                        );
                    }
                    Ok(SubscriptionItem::Gap(gap)) => {
                        log::info!("IB market depth gap for {instrument_id}: {gap}");
                    }
                    Err(e) => anyhow::bail!("Subscription error: {e}"),
                }
            }
        }
    }
}

fn reopen_cause(item: &ResubscriptionItem<MarketDepths>) -> Option<String> {
    match item {
        ResubscriptionItem::NoticeLagged(gap) => Some(format!("notice stream lag ({gap})")),
        ResubscriptionItem::Subscription(Ok(SubscriptionItem::Gap(gap @ Gap::Reconnected))) => {
            Some(gap.to_string())
        }
        ResubscriptionItem::Subscription(Ok(SubscriptionItem::Notice(notice)))
            if notice.code == CONNECTIVITY_RESTORED_DATA_LOST_CODE =>
        {
            Some(format!("notice {}", notice.code))
        }
        _ => None,
    }
}

/// One IB depth row operation, from a `MarketDepth` or `MarketDepthL2` message.
struct DepthRow {
    side: DepthSide,
    operation: DepthOperation,
    position: i32,
    price: f64,
    size: f64,
}

/// The depth rows of each side by IB row position.
///
/// IB keeps a fixed set of rows and moves a row by updating its price, and a delete carries no
/// price. A book keyed by price needs the level a row leaves as well as the one it joins, and
/// rows can share a price, for a moment or after rounding to the price increment, so each level
/// holds the sum of its rows.
#[derive(Debug, Default)]
struct DepthLadder {
    bids: AHashMap<i32, (Price, Quantity)>,
    asks: AHashMap<i32, (Price, Quantity)>,
}

impl DepthLadder {
    /// Applies a row operation and returns the level changes it makes, the level left first.
    fn apply(
        &mut self,
        side: OrderSide,
        position: i32,
        action: BookAction,
        price: Price,
        size: Quantity,
    ) -> Vec<BookOrderChange> {
        let rows = match side {
            OrderSide::Buy => &mut self.bids,
            _ => &mut self.asks,
        };
        let level = |rows: &AHashMap<i32, (Price, Quantity)>, price: Price| {
            rows.values()
                .filter(|(row_price, _)| *row_price == price)
                .map(|(_, row_size)| *row_size)
                .reduce(|total, row_size| total + row_size)
        };

        let mut prices: Vec<Price> = rows
            .get(&position)
            .map(|(price, _)| *price)
            .into_iter()
            .collect();

        if action != BookAction::Delete && !prices.contains(&price) {
            prices.push(price);
        }
        let before: Vec<_> = prices.iter().map(|price| level(rows, *price)).collect();

        if action == BookAction::Delete {
            rows.remove(&position);
        } else {
            rows.insert(position, (price, size));
        }

        prices
            .into_iter()
            .zip(before)
            .filter_map(|(price, before)| {
                let after = level(rows, price);
                let action = match (before, after) {
                    (None, Some(_)) => BookAction::Add,
                    (Some(before), Some(after)) if before != after => BookAction::Update,
                    (Some(_), None) => BookAction::Delete,
                    _ => return None,
                };
                let size = after.unwrap_or_else(|| Quantity::zero(size.precision));
                Some((action, BookOrder::new(side, price, size, 0)))
            })
            .collect()
    }
}

type BookOrderChange = (BookAction, BookOrder);

#[allow(clippy::too_many_arguments)]
fn send_depth_row(
    row: &DepthRow,
    ladder: &mut DepthLadder,
    side_updates: &mut DepthSideUpdates,
    sequence: &AtomicU64,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    size_precision: u8,
    data_sender: &EventSender<DataEvent>,
    clock: &'static AtomicTime,
) -> bool {
    let ts_event = clock.get_time_ns();
    let order_side = if row.side == DepthSide::Bid {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };
    side_updates.record(order_side, tokio::time::Instant::now());

    let Some(action) = parse_market_depth_operation(row.operation) else {
        log::warn!(
            "Ignoring unknown IB depth operation {:?} for {instrument_id}",
            row.operation
        );
        return true;
    };

    // A delete carries no price or size, and the ladder holds the row's
    let size = if action == BookAction::Delete {
        Quantity::zero(size_precision)
    } else {
        match Quantity::new_checked(row.size, size_precision) {
            Ok(size) => size,
            Err(e) => {
                log::warn!("Ignoring IB depth level for {instrument_id}: {e}");
                return true;
            }
        }
    };
    // IB can also remove a level with an insert or update of size 0
    let action = if size.is_zero() {
        BookAction::Delete
    } else {
        action
    };
    let price = if action == BookAction::Delete {
        Price::zero(prices.precision())
    } else {
        let price = if row.side == DepthSide::Bid {
            prices.bid_price(row.price)
        } else {
            prices.ask_price(row.price)
        };

        match price {
            Ok(price) => price,
            Err(e) => {
                log::warn!("Ignoring IB depth level for {instrument_id}: {e}");
                return true;
            }
        }
    };

    for (action, order) in ladder.apply(order_side, row.position, action, price, size) {
        let delta = OrderBookDelta::new(
            instrument_id,
            action,
            order,
            0,
            next_sequence(sequence),
            ts_event,
            ts_event,
        );

        if data_sender
            .send(DataEvent::Data(Data::BookDelta(delta)))
            .is_err()
        {
            return false;
        }
    }

    true
}

fn next_sequence(sequence: &AtomicU64) -> u64 {
    sequence.fetch_add(1, Ordering::Relaxed) + 1
}

fn send_depth_stream_clear(
    instrument_id: InstrumentId,
    sequence: u64,
    data_sender: &EventSender<DataEvent>,
    clock: &'static AtomicTime,
) -> bool {
    let ts_clear = clock.get_time_ns();
    let clear = OrderBookDelta::clear(instrument_id, sequence, ts_clear, ts_clear);
    data_sender
        .send(DataEvent::Data(Data::BookDelta(clear)))
        .is_ok()
}

pub(crate) async fn handle_market_depth_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
    depth_rows: u16,
    is_smart_depth: bool,
    sequence: Arc<AtomicU64>,
) -> anyhow::Result<()> {
    let lag_resubscribed = Arc::new(parking_lot::Mutex::new(None));
    let client = Arc::clone(&context.client);
    let recovery = Arc::new(DepthRecovery::new(
        context.stream_config.book_snapshot_timeout,
        move || !matches!(client.link_state().tws, TwsLink::Lost { .. }),
    ));

    let requests = run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            Box::pin(async move {
                context
                    .client
                    .market_depth(&contract, depth_rows)
                    .smart_depth(if is_smart_depth {
                        SmartDepth::Yes
                    } else {
                        SmartDepth::No
                    })
                    .subscribe()
                    .await
            })
        },
        |subscription: &mut ItemStream<'_, ResubscriptionItem<MarketDepths>>, context| {
            let lag_resubscribed = Arc::clone(&lag_resubscribed);
            let sequence = Arc::clone(&sequence);
            let recovery = Arc::clone(&recovery);
            Box::pin(async move {
                process_market_depth_stream(
                    subscription,
                    context.instrument_id,
                    context.prices,
                    context.size_precision,
                    &context.data_sender,
                    context.clock,
                    &context.cancellation_token,
                    context.monitor("order_book"),
                    &lag_resubscribed,
                    &sequence,
                    &recovery,
                )
                .await
            })
        },
    );

    // The recovery ends with the requests, on unsubscribe or shutdown
    tokio::select! {
        result = requests => result,
        never = recovery.run(context.instrument_id) => match never {},
    }
}
