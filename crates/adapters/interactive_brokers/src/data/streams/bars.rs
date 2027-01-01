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

use futures_util::FutureExt;
use ibapi::notices::{ConnectivityStatus, DataFarmKind, LinkState, RestoredOutages, TwsLink};
use jiff::Timestamp;
use time::OffsetDateTime;

use super::*;
use crate::data::{
    convert::{BarRequestRange, historical_bar_to_nautilus_bar},
    core::{HistoryCoverage, fetch_bar_window},
};

const HISTORICAL_BAR_MIN_COUNT: i64 = 300;

pub(super) fn resolve_historical_bar_start_ns(
    start_ns: Option<UnixNanos>,
    now_ns: UnixNanos,
) -> UnixNanos {
    start_ns.unwrap_or(now_ns)
}

pub(super) fn resolve_historical_bar_resume_ns(
    first_start_ns: UnixNanos,
    last_sent_ns: Option<UnixNanos>,
) -> UnixNanos {
    last_sent_ns.map_or(first_start_ns, |last_sent_ns| {
        last_sent_ns.max(first_start_ns)
    })
}

pub(super) fn calculate_historical_bar_subscription_duration(
    bar_type: BarType,
    start_ns: UnixNanos,
    now_ns: UnixNanos,
) -> ibapi::market_data::historical::Duration {
    use ibapi::market_data::historical::ToDuration;

    let bar_seconds = bar_type.spec().timedelta().as_secs().max(1);
    let requested_seconds =
        ((now_ns.as_u64().saturating_sub(start_ns.as_u64())) / 1_000_000_000) as i64;
    let minimum_seconds = bar_seconds.saturating_mul(HISTORICAL_BAR_MIN_COUNT);
    let duration_seconds = requested_seconds.max(minimum_seconds).max(bar_seconds);
    if duration_seconds >= 86_400 {
        let duration_days = ((duration_seconds + 86_399) / 86_400).min(i32::MAX as i64) as i32;
        duration_days.days()
    } else {
        let duration_seconds = duration_seconds.min(i32::MAX as i64) as i32;
        duration_seconds.seconds()
    }
}

fn should_emit_historical_bar(bar: &Bar, resume_ns: UnixNanos) -> bool {
    bar.ts_event >= resume_ns
}

#[derive(Debug)]
struct HistoricalBarStreamState {
    first_start_ns: UnixNanos,
    resume_ns: UnixNanos,
    last_sent_ns: Option<UnixNanos>,
    completion: BarCompletion,
    // The last bar published, when the grace completed it, as published
    expired: Option<Bar>,
    // The bar a gap rewound to, as published, until the replay has passed it
    rewound: Option<Bar>,
    link: RequestLink,
}

// What the client's link reported when the current request was last known to be current
#[derive(Debug, Default)]
struct RequestLink {
    // The restores the request is current with, one more than the client has counted once a
    // request sent during a loss is answered before the loss ends
    outages: Option<RestoredOutages>,
    // HMDS farms already broken then and since, which are not waited for, as in ibapi's
    // `farm_recovery`
    broken_farms: Vec<Option<String>>,
    // The request went out during a loss and has had no batch
    sent_in_loss: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestOutage {
    None,
    // An HMDS farm broke since and is still broken
    FarmBroken,
    LinkLost,
    // The link is back, and the request can miss bars or hold values from before the loss
    Ended,
}

impl RequestLink {
    fn of(client: &ibapi::Client) -> Self {
        let link = client.link_state();

        Self {
            outages: Some(client.restored_outages()),
            broken_farms: broken_history_farms(&link).collect(),
            sent_in_loss: matches!(link.tws, TwsLink::Lost { .. }),
        }
    }

    // Records a batch, which makes the request current. While the link is lost, only a request
    // sent during the loss is: an earlier one can be answered with values from before the cut
    fn answered(&mut self, client: &ibapi::Client) {
        if !matches!(client.link_state().tws, TwsLink::Lost { .. }) {
            *self = Self::of(client);
        } else if std::mem::take(&mut self.sent_in_loss)
            && let Some(outages) = &mut self.outages
        {
            outages.count += 1;
        }
    }

    fn outage(&mut self, client: &ibapi::Client) -> RequestOutage {
        let link = client.link_state();
        let broken: Vec<_> = broken_history_farms(&link).collect();
        // A farm that recovered is waited for when it breaks again
        self.broken_farms.retain(|farm| broken.contains(farm));

        // A changed socket reopens the request in the library
        let outages = client.restored_outages();
        let seen = self.outages.filter(|seen| seen.socket == outages.socket);
        let answered_in_loss = seen.is_some_and(|seen| seen.count > outages.count);

        if matches!(link.tws, TwsLink::Lost { .. }) && !answered_in_loss {
            RequestOutage::LinkLost
        } else if seen.is_some_and(|seen| seen.count < outages.count) {
            RequestOutage::Ended
        } else if broken.iter().any(|farm| !self.broken_farms.contains(farm)) {
            RequestOutage::FarmBroken
        } else {
            RequestOutage::None
        }
    }
}

fn broken_history_farms(link: &LinkState) -> impl Iterator<Item = Option<String>> {
    link.farms
        .iter()
        .filter(|farm| {
            farm.kind == DataFarmKind::HistoricalData && farm.status == ConnectivityStatus::Broken
        })
        .map(|farm| farm.name.clone())
}

impl HistoricalBarStreamState {
    /// Prepares a (re)subscribe and returns the historical request start.
    ///
    /// The replay resumes at the last sent bar, so bars lost during an outage are replayed
    /// however the outage ended. The request starts one bar earlier so the replay includes
    /// that bar, which is sent again with its replayed values when revised bars are enabled.
    ///
    /// Drops the forming bar from the previous stream so its pre-outage revision cannot expire
    /// before replay and suppress the final bar.
    fn begin_subscription(&mut self, bar_span_ns: u64) -> UnixNanos {
        self.completion.reset();
        self.resume_ns = resolve_historical_bar_resume_ns(self.first_start_ns, self.last_sent_ns);
        UnixNanos::from(self.resume_ns.as_u64().saturating_sub(bar_span_ns))
    }

    // How long until the forming bar expires, if one is forming
    fn forming_expiry_wait(&self, now: OffsetDateTime) -> Option<Duration> {
        let end = self.completion.forming_end()?;
        let wait = end + HISTORICAL_BAR_FORMING_GRACE - now;
        Some(Duration::try_from(wait).unwrap_or(Duration::ZERO))
    }

    // Takes the forming bar once the grace after its close has passed, unless it precedes the
    // replay point
    fn expire_forming(
        &mut self,
        now: OffsetDateTime,
        convert: impl Fn(&HistoricalBar) -> anyhow::Result<Bar>,
    ) -> anyhow::Result<Option<Bar>> {
        let Some(ib_bar) = self.completion.expire_at(HISTORICAL_BAR_FORMING_GRACE, now) else {
            return Ok(None);
        };
        let bar = convert(&ib_bar)?;
        if !should_emit_historical_bar(&bar, self.resume_ns) {
            return Ok(None);
        }
        // A replay ending with a rewound bar leaves it forming, as with the market closed after
        // a session's last bar, so the grace completes it again
        let repeats = self.repeats_published(&bar);
        self.expired = Some(bar);
        Ok((!repeats).then_some(bar))
    }

    // A gap can show after the grace completed a bar from values before it, as after an
    // internet cut that leaves the socket up until the 10182. Rewinds to that bar, so the replay
    // can correct it
    fn rewind_expired(&mut self, bar_size: HistoricalBarSize) {
        let Some(published) = self.expired.take() else {
            return;
        };
        self.last_sent_ns = Some(published.ts_event);
        self.completion = BarCompletion::new(bar_size);
        self.rewound = Some(published);
    }

    // Whether the replayed `bar` repeats the rewound bar as published, such as the last bar of a
    // session the grace completed with its final values, which is then not published again
    fn repeats_published(&mut self, bar: &Bar) -> bool {
        self.rewound
            .take_if(|published| published.ts_event == bar.ts_event)
            .is_some_and(|published| !corrects_published(&published, bar))
    }

    // IB can send a bar's last values after the grace published it, in an update queued ahead of a
    // 10182 or in a batch TWS sends again. Returns that bar when it corrects the published one
    fn correct_expired(
        &mut self,
        ib_bar: &HistoricalBar,
        convert: impl Fn(&HistoricalBar) -> anyhow::Result<Bar>,
    ) -> anyhow::Result<Option<Bar>> {
        let Some(published) = &mut self.expired else {
            return Ok(None);
        };
        let bar = convert(ib_bar)?;
        if bar.ts_event != published.ts_event || !corrects_published(published, &bar) {
            return Ok(None);
        }
        *published = bar;
        Ok(Some(bar))
    }
}

// Whether `bar` has other values than the same bar as published, warning of the correction
fn corrects_published(published: &Bar, bar: &Bar) -> bool {
    let corrects = (
        published.open,
        published.high,
        published.low,
        published.close,
        published.volume,
    ) != (bar.open, bar.high, bar.low, bar.close, bar.volume);

    if corrects {
        log::warn!(
            "IB {} bar closing at {} was published before IB sent newer values for it; they follow as a correction",
            bar.bar_type,
            bar.ts_event,
        );
    }
    corrects
}

/// How long after its close a forming keepUpToDate bar no update completes is published.
///
/// TWS sends a bar's last update within 2.6 seconds of its close, also for the last bar of a
/// session, whose update arrived about one second after the close on SEHK. It sends none for
/// the last bar before it stops sending for other reasons, such as without real-time permission.
const HISTORICAL_BAR_FORMING_GRACE: time::Duration = time::Duration::seconds(10);

/// How often a keepUpToDate bars stream reads the client's link state.
const HISTORICAL_BAR_LINK_CHECK: Duration = Duration::from_secs(1);

pub(crate) async fn handle_historical_bars_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
    bar_type: BarType,
    what_to_show: HistoricalWhatToShow,
    use_rth: bool,
    start_ns: Option<UnixNanos>,
    handle_revised_bars: bool,
) -> anyhow::Result<()> {
    log::debug!("Starting historical bars subscription for {bar_type}");
    let first_start_ns = resolve_historical_bar_start_ns(start_ns, context.clock.get_time_ns());

    let stream_state = Arc::new(tokio::sync::Mutex::new(HistoricalBarStreamState {
        first_start_ns,
        resume_ns: first_start_ns,
        last_sent_ns: None,
        completion: BarCompletion::new(bar_type_to_historical_bar_size(bar_type)?),
        expired: None,
        rewound: None,
        link: RequestLink::default(),
    }));

    let bar_span_ns = bar_span_ns(bar_type);

    let trading_hours = if use_rth {
        TradingHours::Regular
    } else {
        TradingHours::Extended
    };

    let bar_size = bar_type_to_historical_bar_size(bar_type)?;

    // Each open, the first and every reopen after a reconnect, a 10182, or an end, requests from
    // the last sent bar; the resume filter drops the bars the replay repeats
    // Signals each (re)open, which the library makes inside the stream's wait for its next item
    let opened = Arc::new(tokio::sync::Notify::new());

    run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            let stream_state = Arc::clone(&stream_state);
            let opened = Arc::clone(&opened);
            Box::pin(async move {
                let request_start_ns = {
                    let mut state = stream_state.lock().await;
                    state.link = RequestLink::of(&context.client);
                    state.begin_subscription(bar_span_ns)
                };
                let subscription = context
                    .client
                    .historical_data(&contract, bar_size)
                    .duration_at_send(|| {
                        calculate_historical_bar_subscription_duration(
                            bar_type,
                            request_start_ns,
                            context.clock.get_time_ns(),
                        )
                    })
                    .what_to_show(what_to_show)
                    .trading_hours(trading_hours)
                    .subscribe_with_updates()
                    .await?;
                opened.notify_one();
                Ok(subscription)
            })
        },
        |subscription, context| {
            Box::pin(process_historical_bar_stream(
                subscription,
                context,
                bar_type,
                handle_revised_bars,
                Arc::clone(&stream_state),
                Arc::clone(&opened),
                context.monitor(format!("bars:{bar_type}")),
            ))
        },
    )
    .await
}

// Reads a keep-up-to-date bars stream. A gap marker holds the forming bar, whose final the
// reopened request replays, and the reopen restarts the wait for a first batch:
//
// | Item                               | Comes                                                                                                             | Action                                                                    | Evidence                                                                      |
// | ---------------------------------- | ----------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
// | 10182 notice, from `resubscribing`  | after earlier buffered updates and before reopening                                                | hold the forming bar, stop the first-batch wait, rewind, await the reopen | LIBRARY: `resubscribe.rs` `read`; `common::resubscribing` module doc           |
// | 1101 notice, from `resubscribing`  | before the request it reopens                                                                                     | same                                                                      | `common::resubscribing` module doc                                            |
// | `Gap::Reconnected`                 | after the library reopened the request                                                                            | hold forming bar and rewind; the open signal controls the first-batch wait | LIBRARY: `resubscribe.rs` `read`, `opened`                                    |
// | `Gap::LiveUpdatesLost`             | after the library reopened a request a 10182 ended, on a 1102, 2106, 2107, or watch lag                           | same; after the 10182 marker it rewinds nothing more                      | LIBRARY: `resubscribe.rs` `waited`, `opened`; `farm_recovery.rs`              |
// | open (`opened` notified)           | once the request is sent; the signal can be read on either side of the gap marker                                 | start the first-batch wait                                                | ADAPTER: historical bar stream open function                                  |
// | the first batch                    | from the reopened request                                                                                         | release the hold; publish the replay past the resume point                | "Keep-up-to-date bars after an internet cut" in rust-ibapi's `market-data.md` |
// | nothing within `request_timeout`   | after the reopen; after a reopen on a 2107 or a lag of the library's farm watch, TWS holds it                     | warn that the request sent no bars and that TWS may hold it               | adapter policy; "Historical requests sent during an internet cut are held"    |
// | nothing while the library waits    | until TWS reports a recovery, with no time limit                                                                  | nothing; the idle monitor reports it when configured                      | LIBRARY: `farm_recovery.rs`                                                   |
// | link lost or HMDS farm broken      | read from the client, often with no item on the request                                                            | hold the forming bar; with the link lost, drop updates                    | ADAPTER: `RequestLink`                                                        |
// | a batch on the open request        | TWS can send one again as its farms return, before the 1102                                                       | correct a grace-completed bar first, then publish                         | seen on paper TWS                                                             |
// | link back                          | after a loss with or without a 10182, also with a farm still broken                                               | once a batch is in, rewind and request again; see `RequestLink::answered` | paper TWS sent no 10182 for a cut it ended with 1102                          |
//
// The adapter puts no bound on the library's wait: TWS holds a request sent before it reports the
// farm back and answers it then ("Historical requests sent during an internet cut are held" in
// rust-ibapi's `market-data.md`), so an earlier reopen would deliver no sooner. A reopen on a 2107
// (farm inactive) or a farm watch lag can come before the farm is back, so the warning after
// `request_timeout` can fire although nothing is wrong. A gap that comes after the reopen rewinds
// after `begin_subscription` fixes the resume point. The grace-completed bar is still the last
// bar sent because publishing a later bar forgets it, so the replay reaches it.
async fn process_historical_bar_stream<S>(
    subscription: &mut S,
    context: &StreamContext,
    bar_type: BarType,
    handle_revised_bars: bool,
    stream_state: Arc<tokio::sync::Mutex<HistoricalBarStreamState>>,
    opened: Arc<tokio::sync::Notify>,
    mut monitor: SubscriptionMonitor,
) -> anyhow::Result<StreamAction>
where
    S: Stream<Item = Result<SubscriptionItem<HistoricalDataFrame>, Error>> + Unpin,
{
    let first_batch_wait = tokio::time::sleep(context.stream_config.request_timeout);
    tokio::pin!(first_batch_wait);
    let mut awaiting_first_batch = false;
    // Until a (re)opened request sends its batch, the forming bar holds pre-gap values whose
    // final the batch replays, so it must not expire
    let mut awaiting_replay = true;
    let mut awaiting_reopen = false;
    // A restore can come with no item on the request
    let mut link_check = tokio::time::interval(HISTORICAL_BAR_LINK_CHECK);
    link_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let expiry_wait = if handle_revised_bars || awaiting_replay {
            None
        } else {
            let mut state = stream_state.lock().await;
            (state.link.outage(&context.client) == RequestOutage::None)
                .then(|| state.forming_expiry_wait(OffsetDateTime::now_utc()))
                .flatten()
        };
        let convert = |ib_bar: &HistoricalBar| {
            ib_bar_to_nautilus_bar(ib_bar, bar_type, context.prices, context.size_precision)
        };

        tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => return Ok(StreamAction::Stop),
            () = monitor.wait_for_idle() => {
                if !monitor.notify_idle() {
                    return Ok(StreamAction::Stop);
                }
            }
            () = &mut first_batch_wait, if awaiting_first_batch => {
                awaiting_first_batch = false;
                log::warn!(
                    "IB has sent no bars for the {bar_type} subscription within {}s of the request; TWS may hold the request until its historical data farm is back",
                    context.stream_config.request_timeout.as_secs(),
                );
            }
            () = opened.notified() => {
                awaiting_reopen = false;
                awaiting_first_batch = true;
                first_batch_wait.as_mut().reset(
                    tokio::time::Instant::now() + context.stream_config.request_timeout,
                );
            }
            update = subscription.next() => {
                let notice_code = match &update {
                    Some(Ok(SubscriptionItem::Notice(notice))) => Some(notice.code),
                    _ => None,
                };
                let before_reopen = matches!(
                    notice_code,
                    Some(LIVE_UPDATES_DISCONNECTED_CODE | CONNECTIVITY_RESTORED_DATA_LOST_CODE)
                );
                if before_reopen || matches!(
                    &update,
                    Some(Ok(SubscriptionItem::Gap(Gap::Reconnected | Gap::LiveUpdatesLost)))
                ) {
                    awaiting_reopen = notice_code == Some(LIVE_UPDATES_DISCONNECTED_CODE);
                    awaiting_replay = true;
                    if before_reopen {
                        let _ = opened.notified().now_or_never();
                        awaiting_first_batch = false;
                    }

                    let bar_size = bar_type_to_historical_bar_size(bar_type)?;
                    stream_state.lock().await.rewind_expired(bar_size);
                }

                match update {
                    Some(Ok(SubscriptionItem::Data(update @ (HistoricalDataFrame::Bars(_) | HistoricalDataFrame::Update(_))))) => {
                        // The stream can open and return its batch in the same poll
                        if opened.notified().now_or_never().is_some() {
                            awaiting_reopen = false;
                        }
                        awaiting_first_batch = false;

                        // Only the reopened request can release the grace hold
                        if !awaiting_reopen && matches!(update, HistoricalDataFrame::Bars(_)) {
                            awaiting_replay = false;
                        }

                        if !matches!(&update, HistoricalDataFrame::Bars(data) if data.is_empty()) {
                            monitor.received_data();
                        }

                        let mut state = stream_state.lock().await;
                        let outage = state.link.outage(&context.client);

                        if matches!(update, HistoricalDataFrame::Bars(_)) {
                            if !awaiting_reopen && outage != RequestOutage::FarmBroken {
                                state.link.answered(&context.client);
                            }
                        } else if matches!(outage, RequestOutage::LinkLost | RequestOutage::Ended) {
                            // It would complete a bar holding values from before the loss
                            continue;
                        }

                        let sent = dispatch_historical_update(
                            &mut state,
                            handle_revised_bars,
                            update,
                            convert,
                            |bar| send_bar(context, bar),
                        )?;

                        if !sent {
                            return Ok(StreamAction::Stop);
                        }
                    }
                    Some(Ok(SubscriptionItem::Data(HistoricalDataFrame::End { .. }))) => {}
                    Some(Ok(SubscriptionItem::Notice(notice))) => {
                        log::info!(
                            "IB historical bars notice for {bar_type}: {} - {}",
                            notice.code,
                            notice.message,
                        );
                    }
                    Some(Ok(SubscriptionItem::Gap(gap))) => {
                        if matches!(gap, Gap::Lagged { .. }) {
                            log::warn!(
                                "IB {bar_type} bars lost updates ({gap}); a bar can carry partial values",
                            );
                        }
                        log::info!("IB historical bars gap for {bar_type}: {gap}");
                    }
                    Some(Err(Error::Notice(notice)))
                        if notice.code == 162
                            && notice.message.to_ascii_lowercase().contains("pacing violation") =>
                    {
                        return Ok(StreamAction::PacingRefused(notice));
                    }
                    Some(Err(e)) => anyhow::bail!("Subscription error: {e}"),
                    None => {
                        log::warn!(
                            "Historical bars subscription ended unexpectedly for {bar_type}",
                        );
                        return Ok(StreamAction::Ended);
                    }
                }
            }
            // After the update arm, so a queued 10182 or 1101 reopens the request first
            _ = link_check.tick() => {
                let mut state = stream_state.lock().await;

                if state.link.outage(&context.client) == RequestOutage::Ended && !awaiting_replay {
                    log::info!("IB connectivity returned; requesting {bar_type} bars again");
                    state.rewind_expired(bar_type_to_historical_bar_size(bar_type)?);
                    return Ok(StreamAction::Resubscribe);
                }
            }
            // After the update arm, so a reconnect reopens the request, which drops the forming
            // bar, before the expiry can see the connection back
            () = sleep_or_pending(expiry_wait) => {
                // The request died with the connection and its replay will carry the final
                if !context.client.is_connected() {
                    awaiting_replay = true;
                    continue;
                }

                let mut state = stream_state.lock().await;

                // The link can have gone since the wait began
                if state.link.outage(&context.client) != RequestOutage::None {
                    continue;
                }
                let expired = state.expire_forming(OffsetDateTime::now_utc(), convert)?;

                if !send_bars(&mut state.last_sent_ns, expired, |bar| send_bar(context, bar)) {
                    return Ok(StreamAction::Stop);
                }
            }
        }
    }
}

// Sends the bars of `update` past the replay point: every bar with revised bars, otherwise a
// correction of a grace-completed bar, then each bar `BarCompletion` completes. Returns false
// when `sink` does
fn dispatch_historical_update(
    state: &mut HistoricalBarStreamState,
    handle_revised_bars: bool,
    update: HistoricalDataFrame,
    convert: impl Fn(&HistoricalBar) -> anyhow::Result<Bar>,
    sink: impl FnMut(Bar) -> bool,
) -> anyhow::Result<bool> {
    let resume_ns = state.resume_ns;

    if handle_revised_bars {
        let ib_bars = match update {
            HistoricalDataFrame::Bars(data) => data,
            HistoricalDataFrame::Update(ib_bar) => vec![ib_bar],
            HistoricalDataFrame::End { .. } => Vec::new(),
        };
        let bars = ib_bars
            .iter()
            .map(&convert)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let bars = bars
            .into_iter()
            .filter(|bar| should_emit_historical_bar(bar, resume_ns));
        return Ok(send_bars(&mut state.last_sent_ns, bars, sink));
    }

    let replay = matches!(update, HistoricalDataFrame::Bars(_));
    let mut completed = Vec::new();

    // `BarCompletion` returns nothing for a bar it has completed
    match &update {
        HistoricalDataFrame::Update(ib_bar) => {
            completed.extend(state.correct_expired(ib_bar, &convert)?);
        }
        HistoricalDataFrame::Bars(data) => {
            for ib_bar in data {
                completed.extend(state.correct_expired(ib_bar, &convert)?);
            }
        }
        HistoricalDataFrame::End { .. } => {}
    }
    let items = state.completion.apply(update);

    for item in items {
        if let StreamedBar::Completed(ib_bar) = item {
            let bar = convert(&ib_bar)?;
            if should_emit_historical_bar(&bar, resume_ns) && !state.repeats_published(&bar) {
                completed.push(bar);
            }
        }
    }
    // The replay has passed the rewound bar unless it leaves it forming
    if replay {
        let forming_close = state
            .completion
            .forming_end()
            .map(|end| UnixNanos::from(end.unix_timestamp_nanos() as u64));
        state
            .rewound
            .take_if(|published| Some(published.ts_event) != forming_close);
    }
    let sent = send_bars(&mut state.last_sent_ns, completed, sink);
    // A correction after a later bar would carry an older `ts_event` than the last bar
    state
        .expired
        .take_if(|published| Some(published.ts_event) < state.last_sent_ns);
    Ok(sent)
}

// Sends each bar through `sink`, recording the latest close sent on success.
// Returns false when `sink` does
fn send_bars(
    last_sent_ns: &mut Option<UnixNanos>,
    bars: impl IntoIterator<Item = Bar>,
    mut sink: impl FnMut(Bar) -> bool,
) -> bool {
    bars.into_iter().all(|bar| {
        let ts_event = bar.ts_event;
        if !sink(bar) {
            return false;
        }
        *last_sent_ns =
            Some(last_sent_ns.map_or(ts_event, |last_sent_ns| last_sent_ns.max(ts_event)));
        true
    })
}

// Returns false when the data channel is closed
fn send_bar(context: &StreamContext, bar: Bar) -> bool {
    context
        .data_sender
        .send(DataEvent::Data(Data::Bar(bar)))
        .is_ok()
}

async fn sleep_or_pending(duration: Option<Duration>) {
    match duration {
        Some(duration) => tokio::time::sleep(duration).await,
        None => std::future::pending().await,
    }
}

fn bar_span_ns(bar_type: BarType) -> u64 {
    (bar_type.spec().timedelta().as_secs().max(1) as u64) * 1_000_000_000
}

fn bar_type_to_historical_bar_size(bar_type: BarType) -> anyhow::Result<HistoricalBarSize> {
    bar_type_to_ib_bar_size(&bar_type)
}

#[derive(Clone)]
struct RealtimeBarBackfill {
    contract: ibapi::contracts::Contract,
    what_to_show: HistoricalWhatToShow,
    trading_hours: TradingHours,
}

type BackfillFuture<'a> =
    Pin<Box<dyn Future<Output = anyhow::Result<(Vec<Bar>, HistoryCoverage)>> + Send + 'a>>;

pub(crate) async fn handle_realtime_bars_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
    bar_type: BarType,
    what_to_show: RealtimeWhatToShow,
    use_rth: bool,
) -> anyhow::Result<()> {
    log::debug!("Starting bars subscription for {bar_type}");

    let trading_hours = if use_rth {
        TradingHours::Regular
    } else {
        TradingHours::Extended
    };
    let backfill = RealtimeBarBackfill {
        contract: contract.clone(),
        what_to_show: historical_what_to_show(what_to_show),
        trading_hours,
    };
    // Signals each open of the request, which the library makes inside the stream's wait for
    // its next item
    let opened = Arc::new(tokio::sync::Notify::new());

    run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            let opened = Arc::clone(&opened);
            Box::pin(async move {
                let subscription = context
                    .client
                    .realtime_bars(&contract)
                    .what_to_show(what_to_show)
                    .trading_hours(trading_hours)
                    .subscribe()
                    .await;

                if subscription.is_ok() {
                    opened.notify_one();
                }
                subscription
            })
        },
        |subscription, context| {
            Box::pin(process_realtime_bar_stream(
                subscription,
                context,
                bar_type,
                backfill.clone(),
                Arc::clone(&opened),
                context.monitor(format!("bars:{bar_type}")),
            ))
        },
    )
    .await
}

// The historical series of the same prices as the real-time one
fn historical_what_to_show(what_to_show: RealtimeWhatToShow) -> HistoricalWhatToShow {
    match what_to_show {
        RealtimeWhatToShow::Trades => HistoricalWhatToShow::Trades,
        RealtimeWhatToShow::MidPoint => HistoricalWhatToShow::MidPoint,
        RealtimeWhatToShow::Bid => HistoricalWhatToShow::Bid,
        RealtimeWhatToShow::Ask => HistoricalWhatToShow::Ask,
        RealtimeWhatToShow::AggTrades => HistoricalWhatToShow::AggTrades,
    }
}

// Publishes each bar once, in close order. TWS back-fills a request it kept on its own. OBSERVED,
// paper TWS 2026-11-30, cuts 15 s to 20 min: the 5-second bars of the outage window arrive in one
// burst on the old request once its HMDS farm is back, 0 missing in 3 to 241 slots. TWS does not
// back-fill one a 1101 or a reconnect reopened: after either, the bars between the last one
// published and the reopened request are requested as historical bars, and live bars wait for that
// request so the two merge into one sequence. A historical request sent during an outage is held
// and answered at the later of the 1102 and the historical data farm's return, not failed
// (observed with 1-minute bars; 0.2 to 1.0 s after the 1102 in the 2 and 6 minute cuts, 24.5 s
// after it in the 20 minute cut), so only `request_timeout` ends it.
async fn process_realtime_bar_stream<S>(
    subscription: &mut S,
    context: &StreamContext,
    bar_type: BarType,
    backfill: RealtimeBarBackfill,
    opened: Arc<tokio::sync::Notify>,
    mut monitor: SubscriptionMonitor,
) -> anyhow::Result<StreamAction>
where
    S: Stream<Item = Result<SubscriptionItem<RealtimeBar>, Error>> + Unpin,
{
    let bar_span_ns = bar_span_ns(bar_type);
    let mut last_sent_ns: Option<UnixNanos> = None;
    // A 1101 reopens the request after its notice, so the historical request waits for the open
    let mut awaiting_reopen = false;
    let mut missed: Option<BackfillFuture<'_>> = None;
    let mut waiting: Vec<Bar> = Vec::new();
    let mut empty_unverified_backfill = false;

    loop {
        tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => {
                log::debug!("IB realtime bar subscription cancelled for {bar_type}");
                return Ok(StreamAction::Stop);
            }
            () = monitor.wait_for_idle() => {
                if !monitor.notify_idle() {
                    return Ok(StreamAction::Stop);
                }
            }
            () = opened.notified() => {
                if std::mem::take(&mut awaiting_reopen)
                    && let Some(from_ns) = last_sent_ns
                {
                    missed = Some(Box::pin(fetch_missed_bars(context, &backfill, bar_type, from_ns)));
                }
            }
            result = await_missed_bars(&mut missed) => {
                missed = None;
                let (mut bars, empty_unverified) = match result {
                    Ok((bars, coverage)) => {
                        let empty_unverified = bars.is_empty() && matches!(coverage, HistoryCoverage::Unverified(_));
                        (bars, empty_unverified)
                    }
                    Err(e) => {
                        log::warn!(
                            "IB bars missed during the gap of the {bar_type} stream are not recovered: {e:#}",
                        );
                        (Vec::new(), false)
                    }
                };
                empty_unverified_backfill = empty_unverified;
                bars.append(&mut waiting);

                if !publish_bars(&mut last_sent_ns, bar_span_ns, bars, &mut empty_unverified_backfill, |bar| send_bar(context, bar)) {
                    return Ok(StreamAction::Stop);
                }
            }
            item = subscription.next() => {
                if let Some(reopened) = gap_reopened(&item) {
                    // A request in flight is void; its replacement starts from the same bar
                    missed = None;
                    awaiting_reopen = false;
                    empty_unverified_backfill = false;

                    if let Some(from_ns) = last_sent_ns {
                        if reopened {
                            missed = Some(Box::pin(fetch_missed_bars(context, &backfill, bar_type, from_ns)));
                        } else {
                            awaiting_reopen = true;
                        }
                    }
                }

                match item {
                    Some(Ok(SubscriptionItem::Data(ib_bar))) => {
                        monitor.received_data();
                        let bar = ib_bar_to_nautilus_bar(
                            &HistoricalBar {
                                date: ib_bar.date.into(),
                                open: ib_bar.open,
                                high: ib_bar.high,
                                low: ib_bar.low,
                                close: ib_bar.close,
                                volume: ib_bar.volume,
                                wap: ib_bar.wap,
                                count: ib_bar.count,
                            },
                            bar_type,
                            context.prices,
                            context.size_precision,
                        )?;

                        if missed.is_some() {
                            waiting.push(bar);
                        } else if !publish_bars(&mut last_sent_ns, bar_span_ns, vec![bar], &mut empty_unverified_backfill, |bar| send_bar(context, bar)) {
                            return Ok(StreamAction::Stop);
                        }
                    }
                    Some(Ok(SubscriptionItem::Gap(gap @ Gap::Lagged { .. }))) => {
                        log::warn!(
                            "IB realtime bars for {bar_type} lost updates ({gap}); bars are missing",
                        );
                    }
                    Some(Ok(SubscriptionItem::Gap(gap))) => {
                        log::debug!("IB realtime bar gap for {bar_type}: {gap}");
                    }
                    Some(Ok(SubscriptionItem::Notice(notice))) => {
                        log::debug!(
                            "IB realtime bar notice for {bar_type}: {} - {}",
                            notice.code,
                            notice.message,
                        );
                    }
                    Some(Err(e)) => anyhow::bail!("Subscription error: {e}"),
                    None => {
                        log::warn!("IB realtime bar stream ended unexpectedly for {bar_type}");
                        return Ok(StreamAction::Ended);
                    }
                }
            }
        }
    }
}

// Whether `item` marks a gap, and then whether the request is open again when the stream yields
// it: the library yields a reconnect after reopening, and a 1101 before. A lag is read as open:
// the library's own lag keeps the request, and the replacement of a notice stream lag opens on
// the next poll
fn gap_reopened(item: &Option<Result<SubscriptionItem<RealtimeBar>, Error>>) -> Option<bool> {
    match item {
        Some(Ok(SubscriptionItem::Notice(notice)))
            if notice.code == CONNECTIVITY_RESTORED_DATA_LOST_CODE =>
        {
            Some(false)
        }
        Some(Ok(SubscriptionItem::Gap(Gap::Reconnected | Gap::Lagged { .. }))) => Some(true),
        _ => None,
    }
}

async fn await_missed_bars(
    missed: &mut Option<BackfillFuture<'_>>,
) -> anyhow::Result<(Vec<Bar>, HistoryCoverage)> {
    match missed {
        Some(missed) => missed.await,
        None => std::future::pending().await,
    }
}

// Requests the bars from the one closing at `from_ns` to now, within the request timeout. IB
// also returns the bar still open at the request time, which the live stream sends when it
// closes, so it is not returned
async fn fetch_missed_bars(
    context: &StreamContext,
    backfill: &RealtimeBarBackfill,
    bar_type: BarType,
    from_ns: UnixNanos,
) -> anyhow::Result<(Vec<Bar>, HistoryCoverage)> {
    let requested_at = context.clock.get_time_ns();
    let range = BarRequestRange::Between(Timestamp::from(from_ns), None);
    let timeout = context.stream_config.request_timeout;
    let ib_bar_size = bar_type_to_historical_bar_size(bar_type)?;
    let request = || {
        context
            .client
            .historical_data(&backfill.contract, ib_bar_size)
            .what_to_show(backfill.what_to_show)
            .trading_hours(backfill.trading_hours)
    };
    Ok(fetch_bar_window(
        bar_type,
        range.requests(&bar_type.spec(), false),
        |page| page.download(&context.client, request, timeout),
        |ib_bar| {
            historical_bar_to_nautilus_bar(
                ib_bar,
                bar_type,
                context.prices,
                context.size_precision,
                backfill.what_to_show,
            )
            .map(|bar| {
                // Real-time bars are 5 seconds long, so none waits for a calendar period
                range.contains(bar.ts_event, requested_at).then_some(bar)
            })
        },
    )
    .await)
}

// Sends the bars closing after the last one sent, in close order, each once. A bar closes one
// span after the one before it. Returns false when `sink` does
fn publish_bars(
    last_sent_ns: &mut Option<UnixNanos>,
    bar_span_ns: u64,
    mut bars: Vec<Bar>,
    empty_unverified_backfill: &mut bool,
    sink: impl FnMut(Bar) -> bool,
) -> bool {
    bars.sort_by_key(|bar| bar.ts_event);
    bars.dedup_by_key(|bar| bar.ts_event);
    let next_ns = last_sent_ns
        .map(|last_sent_ns| UnixNanos::from(last_sent_ns.as_u64().saturating_add(bar_span_ns)));
    let first = next_ns.map_or(0, |next_ns| {
        bars.partition_point(|bar| !should_emit_historical_bar(bar, next_ns))
    });
    let bars = &bars[first..];
    if let Some(first) = bars.first()
        && std::mem::take(empty_unverified_backfill)
        && (next_ns.is_some_and(|next| first.ts_event > next)
            || bars
                .windows(2)
                .any(|pair| pair[1].ts_event.as_u64() - pair[0].ts_event.as_u64() > bar_span_ns))
    {
        log::warn!(
            "IB realtime bars backfill left a gap for {}",
            first.bar_type
        );
    }

    send_bars(last_sent_ns, bars.iter().copied(), sink)
}
