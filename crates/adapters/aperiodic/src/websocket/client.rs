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

//! Session ownership, reconnects, and acknowledged subscription filters.

mod rows;

use std::{
    collections::{BTreeMap, BTreeSet},
    mem,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use nautilus_common::{
    live::{
        dst::time::{self, Instant},
        sender::EventSender,
    },
    messages::DataEvent,
};
use nautilus_core::{
    UnixNanos, datetime::nanos_to_millis, string::secret::SecretString,
    time::get_atomic_clock_realtime,
};
use nautilus_live::task::TaskGroup;
use nautilus_model::data::CustomData;
use nautilus_network::{
    backoff::ExponentialBackoff,
    http::create_standard_nautilus_headers,
    ratelimiter::quota::Quota,
    transport::{Message, TransportError},
    websocket::{MessageReader, TransportBackend, WebSocketClient, WebSocketConfig},
};
use parking_lot::Mutex;
use url::Url;

use self::rows::{handle_rows, publish, publish_wide_replay};
use super::{
    messages::{ChannelFilter, Command, Filter, Frame, Operation, ReplayCoverage, ServerOp},
    replay::{
        BufferedRow, ChannelReplay, ChannelRows, MAX_PENDING_REPLAYS, MissingIntervals,
        RemoteReplay, Replay, recover,
    },
};
use crate::{
    common::{
        data_types::interval_close,
        series::{AperiodicChannel, AperiodicSeries},
    },
    config::{API_KEY_HEADER, is_loopback},
    loaders::AperiodicDataLoader,
};

const MAX_FILTERS: usize = 200;
const MAX_SERIES: usize = 5_000;
const MAX_SOCKET_BURST: usize = 32;
const ACK_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(85);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const CONTROL_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_ATTEMPTS: usize = 5;

pub(crate) struct StreamSession {
    url: String,
    api_key: SecretString,
    history: Arc<AperiodicDataLoader>,
    tasks: TaskGroup,
    control: Arc<Control>,
}

impl StreamSession {
    pub(crate) fn new(
        url: String,
        api_key: SecretString,
        history: Arc<AperiodicDataLoader>,
    ) -> Self {
        Self {
            url,
            api_key,
            history,
            tasks: TaskGroup::new(),
            control: Arc::new(Control::default()),
        }
    }

    pub(crate) async fn start(&self, sender: EventSender<DataEvent>) -> anyhow::Result<()> {
        if !self.tasks.is_open() {
            self.finish_shutdown().await?;
            self.tasks.start_generation()?;
        }

        let control = Arc::clone(&self.control);
        let url = self.url.clone();
        let api_key = self.api_key.clone();
        let history = Arc::clone(&self.history);
        let mut demand = self.control.demand.lock();

        self.tasks.spawn(async move {
            run(&control, &url, &api_key, &sender, &history).await;
        })?;

        demand.running = true;
        demand.failed = false;
        drop(demand);
        self.control.changed.notify_one();
        Ok(())
    }

    pub(crate) fn stop(&self) {
        self.control.demand.lock().running = false;
        self.control.changed.notify_one();
        self.tasks.begin_shutdown();
    }

    pub(crate) fn clear(&self) {
        *self.control.demand.lock() = Demand::default();
    }

    pub(crate) async fn finish_shutdown(&self) -> anyhow::Result<()> {
        self.tasks
            .finish_shutdown(SHUTDOWN_GRACE, SHUTDOWN_GRACE)
            .await?;
        Ok(())
    }

    pub(crate) fn set_demand(
        &self,
        series: AperiodicSeries,
        options: Option<StreamOptions>,
    ) -> anyhow::Result<()> {
        let mut demand = self.control.demand.lock();
        anyhow::ensure!(
            options.is_none() || (demand.running && !demand.failed),
            "Aperiodic WebSocket session is unavailable",
        );

        if demand.set(series, options)? {
            self.control.changed.notify_one();
        }

        Ok(())
    }

    pub(crate) fn set_channel_demand(
        &self,
        channel: AperiodicChannel,
        options: Option<StreamOptions>,
    ) -> anyhow::Result<()> {
        let mut demand = self.control.demand.lock();
        anyhow::ensure!(
            options.is_none() || (demand.running && !demand.failed),
            "Aperiodic WebSocket session is unavailable",
        );

        if demand.set_channel(channel, options)? {
            self.control.changed.notify_one();
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StreamOptions {
    pub since: Option<UnixNanos>,
    pub snapshot: bool,
}

#[derive(Default)]
struct Control {
    demand: Mutex<Demand>,
    changed: tokio::sync::Notify,
    generation: AtomicU64,
}

impl Control {
    async fn stopped(&self) {
        while self.demand.lock().running {
            self.changed.notified().await;
        }
    }
}

#[derive(Default)]
struct Demand {
    subscriptions: BTreeMap<AperiodicSeries, Subscription>,
    channels: BTreeMap<AperiodicChannel, ChannelSubscription>,
    revision: u64,
    running: bool,
    failed: bool,
}

#[derive(Default)]
struct Subscription {
    references: usize,
    revision: u64,
    options: StreamOptions,
    last_open: Option<(UnixNanos, u64)>,
    gap: Option<Gap>,
}

struct Gap {
    start: UnixNanos,
    since: Option<UnixNanos>,
    rows: BTreeMap<UnixNanos, BufferedRow>,
}

#[derive(Default)]
struct ChannelSubscription {
    references: usize,
    revision: u64,
    options: StreamOptions,
    grant: ChannelGrant,
    since: Option<UnixNanos>,
    last_opens: BTreeMap<AperiodicSeries, UnixNanos>,
    rows: ChannelRows,
}

#[derive(Default, PartialEq, Eq)]
enum ChannelGrant {
    #[default]
    Unconfirmed,
    Active,
    Recovering,
}

impl Demand {
    fn set(
        &mut self,
        series: AperiodicSeries,
        options: Option<StreamOptions>,
    ) -> anyhow::Result<bool> {
        let Some(options) = options else {
            return Ok(self.release(&series));
        };

        anyhow::ensure!(
            self.subscriptions.contains_key(&series) || self.subscriptions.len() < MAX_SERIES,
            "Aperiodic WebSocket series limit exceeded",
        );
        let wide = self
            .channels
            .get(&series.live_channel())
            .filter(|entry| entry.grant != ChannelGrant::Unconfirmed);
        let covered = wide.is_some_and(|entry| entry.grant == ChannelGrant::Active);
        let inherited_open = wide.and_then(|entry| entry.last_opens.get(&series).copied());

        let options = if covered {
            covered_options(options)
        } else {
            options
        };

        let entry = self.subscriptions.entry(series).or_default();
        if entry.references > 0 {
            anyhow::ensure!(
                covered || entry.options == options,
                "Conflicting options for an active Aperiodic series"
            );
            entry.references += 1;
            return Ok(false);
        }

        self.revision += 1;
        entry.references = 1;
        entry.revision = self.revision;
        entry.options = options;
        if let Some(open) = inherited_open {
            entry.last_open = Some((open, entry.revision));
        } else if options.since.is_some() || options.snapshot {
            entry.last_open = None;
        }

        Ok(true)
    }

    fn release(&mut self, series: &AperiodicSeries) -> bool {
        let Some(entry) = self
            .subscriptions
            .get_mut(series)
            .filter(|entry| entry.references > 0)
        else {
            return false;
        };

        entry.references -= 1;
        if entry.references != 0 {
            return false;
        }

        if series.legacy_instrument().is_some() {
            entry.gap = None;
        } else {
            self.subscriptions.remove(series);
        }

        true
    }

    fn revision(&self, series: &AperiodicSeries) -> Option<u64> {
        let entry = self.subscriptions.get(series)?;
        (entry.references > 0).then_some(entry.revision)
    }

    fn set_channel(
        &mut self,
        channel: AperiodicChannel,
        options: Option<StreamOptions>,
    ) -> anyhow::Result<bool> {
        if let Some(options) = options {
            anyhow::ensure!(
                self.channels.contains_key(&channel) || self.channels.len() < MAX_SERIES,
                "Aperiodic WebSocket channel limit exceeded",
            );
            let entry = self.channels.entry(channel).or_default();
            anyhow::ensure!(
                entry.references == 0 || entry.options == options,
                "Conflicting options for an active Aperiodic channel"
            );
            entry.references += 1;
            if entry.references == 1 {
                self.revision += 1;
                entry.revision = self.revision;
                entry.options = options;
                entry.since = options.since;
                return Ok(true);
            }
        } else if let Some(entry) = self.channels.get_mut(&channel) {
            entry.references -= 1;
            if entry.references == 0 {
                self.channels.remove(&channel);
                return Ok(true);
            }
        }

        Ok(false)
    }
}

fn covered_options(options: StreamOptions) -> StreamOptions {
    if options != StreamOptions::default() {
        log::warn!("Aperiodic exact demand joins an all-symbol grant without independent catch-up");
    }

    StreamOptions::default()
}

#[derive(Default)]
struct Connection {
    active: BTreeMap<AperiodicSeries, ActiveSubscription>,
    rejected: BTreeMap<AperiodicSeries, u64>,
    wide: BTreeMap<AperiodicChannel, ActiveSubscription>,
    wide_rejected: BTreeMap<AperiodicChannel, u64>,
    pending: Option<Pending>,
    replaying: BTreeMap<String, Replay>,
    wide_replaying: BTreeMap<String, ChannelReplay>,
    replay_blocked_until: Option<Instant>,
    recoveries: FuturesUnordered<BoxFuture<'static, RecoveryResult>>,
    sequence: u64,
    progressed: bool,
    malformed_warned_minute: Option<u64>,
}

struct ActiveSubscription {
    revision: u64,
    acknowledged_at: UnixNanos,
}

struct Pending {
    op: Operation,
    id: String,
    filters: Vec<PendingFilter>,
    limit_retry: ControlRetry,
    continuation: bool,
}

enum Acknowledgement {
    Other,
    Subscribed,
    ReplayRejected { channel: String, id: String },
}

enum ControlRetry {
    Available,
    Waiting(Instant),
    Used,
}

struct PendingFilter {
    selection: Selection,
    revision: u64,
    since: Option<UnixNanos>,
    gap_start: Option<UnixNanos>,
}

enum Selection {
    Series(AperiodicSeries),
    Channel(AperiodicChannel),
}

impl PendingFilter {
    fn needs_handoff(&self) -> bool {
        self.since.is_some() || self.gap_start.is_some()
    }

    fn channel(&self) -> AperiodicChannel {
        match &self.selection {
            Selection::Series(series) => series.live_channel(),
            Selection::Channel(channel) => *channel,
        }
    }

    fn wire(&self, op: Operation) -> ChannelFilter<'_> {
        let channel = self.channel();

        let symbol = match &self.selection {
            Selection::Series(series) => Some(series.symbol.as_ref()),
            Selection::Channel(_) if op == Operation::Unsubscribe => {
                return ChannelFilter::Name(channel.name());
            }
            Selection::Channel(_) => None,
        };

        let since = self.since.map(|open| nanos_to_millis(open.as_u64()));
        ChannelFilter::Filter(Filter::new(channel, symbol, since))
    }
}

impl Connection {
    fn next_request(&mut self, demand: &Demand, generation: u64) -> Option<Pending> {
        self.replay_blocked_until = None;

        if self.pending.is_some() {
            let retry = self.retry_pending(demand);
            if retry.is_some() || self.pending.is_some() {
                return retry;
            }
        }

        if let Some(filter) = self.leaving_wide_filter(demand) {
            return Some(Pending::new(
                &mut self.sequence,
                generation,
                Operation::Unsubscribe,
                vec![filter],
            ));
        }

        self.rejected.retain(|series, revision| {
            demand.revision(series) == Some(*revision)
                || self
                    .active
                    .get(series)
                    .is_some_and(|entry| entry.revision == *revision)
        });

        let mut channels = BTreeSet::new();

        let leaving: Vec<_> = self
            .active
            .iter()
            .filter(|(series, entry)| {
                demand.revision(series) != Some(entry.revision)
                    || self.rejected.get(series) == Some(&entry.revision)
            })
            .filter(|(series, _)| channels.insert(series.channel()))
            .take(MAX_FILTERS)
            .map(|(series, entry)| PendingFilter {
                selection: Selection::Series(series.clone()),
                revision: entry.revision,
                since: None,
                gap_start: None,
            })
            .collect();

        if !leaving.is_empty() {
            return Some(Pending::new(
                &mut self.sequence,
                generation,
                Operation::Unsubscribe,
                leaving,
            ));
        }

        if let Some(pending) = self.next_continuation(demand, generation) {
            return Some(pending);
        }

        if let Some(filter) = self.joining_wide_filter(demand) {
            return Some(Pending::new(
                &mut self.sequence,
                generation,
                Operation::Subscribe,
                vec![filter],
            ));
        }

        let joining = self.joining_filters(demand);
        (!joining.is_empty()).then(|| {
            Pending::new(
                &mut self.sequence,
                generation,
                Operation::Subscribe,
                joining,
            )
        })
    }

    fn next_continuation(&mut self, demand: &Demand, generation: u64) -> Option<Pending> {
        let exact = self.replaying.values_mut().find_map(|replay| {
            let remote = replay.remote.as_mut()?;
            (!replay.retired
                && remote.id.is_none()
                && demand.revision(&replay.series) == Some(replay.revision))
            .then(|| {
                (
                    remote,
                    Selection::Series(replay.series.clone()),
                    replay.revision,
                )
            })
        });

        let (remote, selection, revision) = exact.or_else(|| {
            self.wide_replaying.values_mut().find_map(|replay| {
                let entry = demand.channels.get(&replay.channel)?;
                (!replay.retired && replay.remote.id.is_none() && entry.revision == replay.revision)
                    .then_some((
                        &mut replay.remote,
                        Selection::Channel(replay.channel),
                        replay.revision,
                    ))
            })
        })?;

        let filter = PendingFilter {
            selection,
            revision,
            since: Some(remote.since),
            gap_start: None,
        };

        let mut pending = Pending::new(
            &mut self.sequence,
            generation,
            Operation::Subscribe,
            vec![filter],
        );

        pending.continuation = true;
        remote.id = Some(pending.id.clone());
        Some(pending)
    }

    fn retry_pending(&mut self, demand: &Demand) -> Option<Pending> {
        let at = self.pending.as_ref()?.retry_at()?;
        if Instant::now() < at {
            return None;
        }

        let mut pending = self.pending.take().expect("pending control retry");
        pending.filters.retain(|filter| {
            let revision = match (pending.op, &filter.selection) {
                (Operation::Subscribe, Selection::Series(series)) => demand
                    .revision(series)
                    .filter(|revision| self.rejected.get(series) != Some(revision)),
                (Operation::Subscribe, Selection::Channel(channel)) => demand
                    .channels
                    .get(channel)
                    .map(|entry| entry.revision)
                    .filter(|revision| self.wide_rejected.get(channel) != Some(revision)),
                (Operation::Unsubscribe, Selection::Series(series)) => {
                    self.active.get(series).map(|entry| entry.revision)
                }
                (Operation::Unsubscribe, Selection::Channel(channel)) => {
                    self.wide.get(channel).map(|entry| entry.revision)
                }
            };

            revision == Some(filter.revision)
        });

        pending.limit_retry = ControlRetry::Used;
        if pending.filters.is_empty() {
            return None;
        }

        if let Some(channel) = pending.continuation_channel() {
            let remote = self.remote_for_channel(&channel)?;
            remote.id = Some(pending.id.clone());
        }

        Some(pending)
    }

    fn leaving_wide_filter(&self, demand: &Demand) -> Option<PendingFilter> {
        for (&channel, active) in &self.wide {
            if demand
                .channels
                .get(&channel)
                .is_none_or(|entry| entry.revision != active.revision)
                || self.wide_rejected.get(&channel) == Some(&active.revision)
            {
                return Some(PendingFilter {
                    selection: Selection::Channel(channel),
                    revision: active.revision,
                    since: None,
                    gap_start: None,
                });
            }
        }

        None
    }

    fn joining_wide_filter(&mut self, demand: &Demand) -> Option<PendingFilter> {
        self.wide_rejected.retain(|channel, revision| {
            demand
                .channels
                .get(channel)
                .is_some_and(|entry| entry.revision == *revision)
        });

        for (&channel, entry) in &demand.channels {
            if self.wide.contains_key(&channel)
                || self.wide_rejected.contains_key(&channel)
                || demand.subscriptions.iter().any(|(series, exact)| {
                    exact.references > 0
                        && (exact.gap.is_some() || exact.options != StreamOptions::default())
                        && series.live_channel() == channel
                        && self
                            .active
                            .get(series)
                            .is_none_or(|active| active.revision != exact.revision)
                        && self.rejected.get(series) != Some(&exact.revision)
                })
                || self.replay_blocks(&channel.name())
            {
                continue;
            }

            if entry.since.is_some() && self.replays_pending() >= MAX_PENDING_REPLAYS {
                self.wait_for_replay_slot();
                continue;
            }

            return Some(PendingFilter {
                selection: Selection::Channel(channel),
                revision: entry.revision,
                since: entry.since,
                gap_start: None,
            });
        }

        None
    }

    fn joining_filters(&mut self, demand: &Demand) -> Vec<PendingFilter> {
        let available = MAX_PENDING_REPLAYS.saturating_sub(self.replays_pending());
        let mut remaining = available;
        let mut joining = Vec::new();
        let mut channels = BTreeSet::new();

        for (series, entry) in &demand.subscriptions {
            if entry.references == 0
                || self.active.contains_key(series)
                || self.rejected.contains_key(series)
                || self.wide.contains_key(&series.live_channel())
            {
                continue;
            }

            let channel = series.channel();
            if channels.contains(&channel) || self.replay_blocks(&channel) {
                continue;
            }

            let filter = entry.join_filter(series);

            let Some(slots) = remaining.checked_sub(usize::from(filter.needs_handoff())) else {
                if available == 0 {
                    self.wait_for_replay_slot();
                }

                continue;
            };

            remaining = slots;

            channels.insert(channel);
            joining.push(filter);
            if joining.len() == MAX_FILTERS {
                break;
            }
        }

        joining
    }

    fn replays_pending(&self) -> usize {
        self.recoveries.len() + self.remote_replays().count()
    }

    fn wait_for_replay_slot(&mut self) {
        self.replay_blocked_until = self
            .remote_replays()
            .filter(|(_, retired)| *retired)
            .map(|(remote, _)| remote.deadline)
            .chain(self.replay_blocked_until)
            .min();
    }

    fn replay_blocks(&mut self, channel: &str) -> bool {
        let (remote, retired) = if let Some(replay) = self.wide_replaying.get(channel) {
            (Some(&replay.remote), replay.retired)
        } else if let Some(replay) = self.replaying.get(channel) {
            (replay.remote.as_ref(), replay.retired)
        } else {
            return false;
        };

        if retired && let Some(remote) = remote {
            self.replay_blocked_until = Some(
                self.replay_blocked_until
                    .map_or(remote.deadline, |deadline| deadline.min(remote.deadline)),
            );
        }

        true
    }

    fn revoke(&mut self, channel: &str, control: &Control) {
        if let Some((&key, active)) = self.wide.iter().find(|(key, _)| key.name() == channel) {
            self.wide_rejected.insert(key, active.revision);
            self.remove_wide(key, control);
            log::warn!("Aperiodic revoked {channel}");
            return;
        }

        self.retire_replay(channel, control);
        self.active.retain(|series, entry| {
            if series.channel() == channel {
                self.rejected.insert(series.clone(), entry.revision);
                false
            } else {
                true
            }
        });

        if let Some(pending) = &self.pending
            && pending.op == Operation::Subscribe
            && let Some(filter) = pending
                .filters
                .iter()
                .find(|filter| filter.channel().name() == channel)
        {
            match &filter.selection {
                Selection::Series(series) => {
                    self.rejected.insert(series.clone(), filter.revision);
                }
                Selection::Channel(channel) => {
                    self.wide_rejected.insert(*channel, filter.revision);
                }
            }
        }

        log::warn!("Aperiodic revoked {channel}");
    }

    fn acknowledge(
        &mut self,
        frame: &Frame<'_>,
        op: ServerOp,
        control: &Control,
        receipt: UnixNanos,
    ) -> Result<Acknowledgement, End> {
        let Some(pending) = self.pending.as_mut() else {
            return Ok(Acknowledgement::Other);
        };

        if pending.retry_at().is_some() {
            return Ok(Acknowledgement::Other);
        }

        let expected = match pending.op {
            Operation::Subscribe => ServerOp::Subscribed,
            Operation::Unsubscribe => ServerOp::Unsubscribed,
        };

        let correlated = frame.id == Some(pending.id.as_str());
        let limit = op == ServerOp::Error
            && frame.code == Some("limit_exceeded")
            && (correlated || frame.id.is_none());

        if limit && pending.handle_control_limit()? {
            if let Some(channel) = pending.continuation_channel() {
                self.clear_unapplied_replay(&channel);
            }

            return Ok(Acknowledgement::Other);
        }

        if !(correlated || limit) || (op != expected && op != ServerOp::Error) {
            return Ok(Acknowledgement::Other);
        }

        if op == expected && !pending.matches_channels(frame) {
            return Err(End::retry("invalid subscription acknowledgement"));
        }

        let pending = self.pending.take().expect("correlated request");
        self.apply_acknowledged(frame, op, pending, control, receipt)
    }

    fn remote_for_channel(&mut self, channel: &str) -> Option<&mut RemoteReplay> {
        if let Some(replay) = self.wide_replaying.get_mut(channel) {
            Some(&mut replay.remote)
        } else {
            self.replaying.get_mut(channel)?.remote.as_mut()
        }
    }

    fn clear_unapplied_replay(&mut self, channel: &str) {
        if let Some(replay) = self.wide_replaying.get_mut(channel) {
            if replay.retired {
                self.wide_replaying.remove(channel);
            } else {
                replay.remote.id = None;
            }
        } else if let Some(replay) = self.replaying.get_mut(channel) {
            if replay.retired {
                self.replaying.remove(channel);
            } else if let Some(remote) = &mut replay.remote {
                remote.id = None;
            }
        }
    }

    fn apply_acknowledged(
        &mut self,
        frame: &Frame<'_>,
        op: ServerOp,
        pending: Pending,
        control: &Control,
        receipt: UnixNanos,
    ) -> Result<Acknowledgement, End> {
        if let Some(channel) = pending.continuation_channel() {
            return if subscribe_granted(frame, &channel, "replay continuation") {
                let filter = pending
                    .filters
                    .into_iter()
                    .next()
                    .expect("one continuation filter");
                // A grant confirmed after revocation still needs an unsubscribe
                self.record_continuation_grant(filter, receipt);
                Ok(Acknowledgement::Other)
            } else {
                Ok(Acknowledgement::ReplayRejected {
                    channel,
                    id: pending.id,
                })
            };
        }

        for filter in pending.filters {
            self.apply_acknowledgement(frame, pending.op, &pending.id, filter, control, receipt)?;
        }

        if op == ServerOp::Subscribed {
            Ok(Acknowledgement::Subscribed)
        } else {
            Ok(Acknowledgement::Other)
        }
    }

    fn record_continuation_grant(&mut self, filter: PendingFilter, receipt: UnixNanos) {
        let active = ActiveSubscription {
            revision: filter.revision,
            acknowledged_at: receipt,
        };

        match filter.selection {
            Selection::Series(series) => {
                self.active.entry(series).or_insert(active);
            }
            Selection::Channel(channel) => {
                self.wide.entry(channel).or_insert(active);
            }
        }
    }

    fn apply_acknowledgement(
        &mut self,
        frame: &Frame<'_>,
        op: Operation,
        id: &str,
        filter: PendingFilter,
        control: &Control,
        receipt: UnixNanos,
    ) -> Result<(), End> {
        match (&filter.selection, op) {
            (Selection::Channel(channel), Operation::Subscribe) => {
                self.apply_wide_subscribe(*channel, frame, id, &filter, control, receipt);
            }
            (Selection::Channel(channel), Operation::Unsubscribe) => {
                let name = channel.name();

                if frame.op != Some(ServerOp::Unsubscribed)
                    || !frame.channels.contains(&name.as_str())
                {
                    return Err(End::retry("all-symbol unsubscribe rejected"));
                }

                self.remove_wide(*channel, control);
            }
            (Selection::Series(_), Operation::Subscribe) => {
                self.apply_subscribe(frame, id, filter, receipt);
            }
            (Selection::Series(series), Operation::Unsubscribe) => {
                self.apply_unsubscribe(frame, series, filter.revision, control)?;
            }
        }

        Ok(())
    }

    fn apply_subscribe(
        &mut self,
        frame: &Frame<'_>,
        id: &str,
        filter: PendingFilter,
        receipt: UnixNanos,
    ) {
        let needs_handoff = filter.needs_handoff();

        let Selection::Series(series) = filter.selection else {
            unreachable!("exact subscription");
        };

        let channel = series.channel();
        if !subscribe_granted(frame, &channel, "subscribe") {
            self.rejected.insert(series, filter.revision);
            return;
        }

        if needs_handoff {
            let mut replay = Replay::new(
                series.clone(),
                filter.revision,
                id,
                filter.since,
                filter.gap_start,
                receipt,
            );

            if self.rejected.get(&series) == Some(&filter.revision) {
                replay.retire();
            }

            self.replaying.insert(channel, replay);
        }

        self.active.insert(
            series,
            ActiveSubscription {
                revision: filter.revision,
                acknowledged_at: receipt,
            },
        );
    }

    fn apply_unsubscribe(
        &mut self,
        frame: &Frame<'_>,
        series: &AperiodicSeries,
        revision: u64,
        control: &Control,
    ) -> Result<(), End> {
        let channel = series.channel();
        if frame.op != Some(ServerOp::Unsubscribed) || !frame.channels.contains(&channel.as_str()) {
            return Err(End::retry("unsubscribe rejected"));
        }

        self.active.remove(series);

        if self
            .replaying
            .get(&channel)
            .is_some_and(|replay| replay.series == *series && replay.revision == revision)
        {
            self.retire_replay(&channel, control);
        }

        Ok(())
    }

    fn apply_wide_subscribe(
        &mut self,
        channel: AperiodicChannel,
        frame: &Frame<'_>,
        id: &str,
        filter: &PendingFilter,
        control: &Control,
        receipt: UnixNanos,
    ) {
        let name = channel.name();
        if !subscribe_granted(frame, &name, "all-symbol subscribe") {
            self.wide_rejected.insert(channel, filter.revision);
            if let Some(entry) = control.demand.lock().channels.get_mut(&channel)
                && entry.revision == filter.revision
            {
                entry.grant = ChannelGrant::Unconfirmed;
            }

            return;
        }

        let revoked = self.wide_rejected.get(&channel) == Some(&filter.revision);
        let rows = if revoked {
            BTreeMap::new()
        } else {
            self.cover_exact_demand(channel, filter.revision, &mut control.demand.lock())
        };

        self.active
            .retain(|series, _| series.live_channel() != channel);
        self.rejected
            .retain(|series, _| series.live_channel() != channel);

        if !revoked {
            self.wide.insert(
                channel,
                ActiveSubscription {
                    revision: filter.revision,
                    acknowledged_at: receipt,
                },
            );
        }

        if let Some(since) = filter.since {
            let mut replay = ChannelReplay::new(channel, filter.revision, id, since, rows);
            if revoked {
                replay.retire();
            }

            self.wide_replaying.insert(name, replay);
        }
    }

    fn cover_exact_demand(
        &self,
        channel: AperiodicChannel,
        revision: u64,
        demand: &mut Demand,
    ) -> ChannelRows {
        let Some(entry) = demand
            .channels
            .get_mut(&channel)
            .filter(|entry| entry.revision == revision)
        else {
            return BTreeMap::new();
        };

        entry.grant = ChannelGrant::Active;

        for (series, exact) in &mut demand.subscriptions {
            if exact.references == 0 || series.live_channel() != channel {
                continue;
            }

            if let Some((open, _)) = exact.last_open {
                entry
                    .last_opens
                    .entry(series.clone())
                    .and_modify(|last| *last = (*last).max(open))
                    .or_insert(open);
            }

            if !self.active.contains_key(series) && exact.gap.is_none() {
                exact.options = covered_options(exact.options);
            }
        }

        let mut rows = mem::take(&mut entry.rows);
        rows.retain(|(open, series), _| {
            entry.last_opens.get(series).is_none_or(|last| open > last)
        });

        rows
    }

    fn remove_wide(&mut self, channel: AperiodicChannel, control: &Control) {
        let Some(active) = self.wide.remove(&channel) else {
            return;
        };

        let mut demand = control.demand.lock();
        if let Some(entry) = demand.channels.get_mut(&channel)
            && entry.revision == active.revision
        {
            entry.grant = ChannelGrant::Unconfirmed;
        }

        let replay = self.wide_replaying.get_mut(&channel.name());
        record_covered_gaps(&mut demand, channel, active.acknowledged_at, replay);
        let name = channel.name();
        if let Some(replay) = self.wide_replaying.get_mut(&name) {
            if replay.remote.id.is_some() {
                replay.retire();
            } else {
                self.wide_replaying.remove(&name);
            }
        }
    }

    fn retire_replay(&mut self, channel: &str, control: &Control) {
        let Some(replay) = self.replaying.get_mut(channel) else {
            return;
        };

        if !replay.retired
            && let Some(gap) = control
                .demand
                .lock()
                .subscriptions
                .get_mut(&replay.series)
                .filter(|entry| entry.revision == replay.revision)
                .and_then(|entry| entry.gap.as_mut())
        {
            // The resume cursor is valid only while its covered rows are retained
            gap.since = None;
        }

        if replay
            .remote
            .as_ref()
            .is_some_and(|remote| remote.id.is_some())
        {
            // Old replay chunks have no request ID, so retain the channel fence until completion
            replay.retire();
        } else {
            self.replaying.remove(channel);
        }
    }

    fn replay_deadline(&self) -> Option<Instant> {
        self.remote_replays()
            .filter(|(_, retired)| !retired)
            .map(|(remote, _)| remote.deadline)
            .chain(self.replay_blocked_until)
            .min()
    }

    fn wide_revision(&self, channel: AperiodicChannel) -> Option<u64> {
        let active = self.wide.get(&channel)?;
        (self.wide_rejected.get(&channel) != Some(&active.revision)).then_some(active.revision)
    }

    fn remote_replays(&self) -> impl Iterator<Item = (&RemoteReplay, bool)> {
        self.replaying
            .values()
            .filter_map(|replay| Some((replay.remote.as_ref()?, replay.retired)))
            .chain(
                self.wide_replaying
                    .values()
                    .map(|replay| (&replay.remote, replay.retired)),
            )
    }

    fn receive_deadline(
        &self,
        idle_deadline: Instant,
        ack_deadline: Instant,
    ) -> (Instant, &'static str) {
        let mut deadline = (idle_deadline, "heartbeat timeout");
        if let Some(pending) = &self.pending
            && pending.retry_at().is_none()
            && ack_deadline < deadline.0
        {
            deadline = (ack_deadline, "subscription acknowledgement timeout");
        }

        if let Some(replay_deadline) = self.replay_deadline()
            && replay_deadline < deadline.0
        {
            deadline = (replay_deadline, "replay completion timeout");
        }

        deadline
    }
}

fn subscribe_granted(frame: &Frame<'_>, channel: &str, action: &str) -> bool {
    if frame.op == Some(ServerOp::Subscribed) && frame.channels.contains(&channel) {
        if let Some(delay) = frame.delay_ms.get(channel) {
            log::info!("Aperiodic granted {channel} with delay_ms={delay}");
        }

        return true;
    }

    let code = frame
        .rejected
        .iter()
        .find(|item| item.channel == channel)
        .and_then(|item| item.code)
        .or(frame.code)
        .unwrap_or("unspecified");
    log::warn!("Aperiodic {action} rejected for {channel} ({code})");
    false
}

impl Subscription {
    fn join_filter(&self, series: &AperiodicSeries) -> PendingFilter {
        let gap_start = self.gap.as_ref().map(|gap| gap.start);
        let since = gap_start
            .filter(|_| series.interval.seconds() >= 60)
            .map(|start| self.replay_since(series, start))
            .or(self.options.since);

        PendingFilter {
            selection: Selection::Series(series.clone()),
            revision: self.revision,
            since,
            gap_start,
        }
    }

    fn replay_since(&self, series: &AperiodicSeries, gap_start: UnixNanos) -> UnixNanos {
        self.gap
            .as_ref()
            .and_then(|gap| gap.since)
            .or_else(|| {
                self.last_open
                    .filter(|(_, revision)| *revision == self.revision)
                    .map(|(open, _)| open)
            })
            .or(self.options.since)
            .unwrap_or_else(|| {
                let interval = series.interval.nanoseconds();
                UnixNanos::from(gap_start.as_u64() / interval * interval)
            })
    }
}

struct RecoveryResult {
    series: AperiodicSeries,
    revision: u64,
    missing: Vec<UnixNanos>,
    rows: anyhow::Result<Vec<CustomData>>,
}

impl Pending {
    fn new(
        sequence: &mut u64,
        generation: u64,
        op: Operation,
        filters: Vec<PendingFilter>,
    ) -> Self {
        *sequence += 1;

        Self {
            op,
            id: format!("{generation}-{sequence}"),
            filters,
            limit_retry: ControlRetry::Available,
            continuation: false,
        }
    }

    fn continuation_channel(&self) -> Option<String> {
        self.continuation.then(|| self.filters[0].channel().name())
    }

    fn handle_control_limit(&mut self) -> Result<bool, End> {
        match self.limit_retry {
            ControlRetry::Available => {
                // The venue uses the same code for control throttling and permanent plan limits
                self.limit_retry = ControlRetry::Waiting(Instant::now() + CONTROL_RETRY_DELAY);
                Ok(true)
            }
            ControlRetry::Used if self.filters.iter().any(|filter| filter.gap_start.is_some()) => {
                Err(End::retry(
                    "stream control limit exceeded during gap recovery",
                ))
            }
            _ => Ok(false),
        }
    }

    fn retry_at(&self) -> Option<Instant> {
        match self.limit_retry {
            ControlRetry::Waiting(at) => Some(at),
            _ => None,
        }
    }

    fn matches_channels(&self, frame: &Frame<'_>) -> bool {
        if frame.channels.len() + frame.rejected.len() != self.filters.len() {
            return false;
        }

        self.filters.iter().all(|filter| {
            let channel = filter.channel().name();
            frame
                .channels
                .iter()
                .copied()
                .chain(frame.rejected.iter().map(|item| item.channel))
                .filter(|name| *name == channel)
                .count()
                == 1
        })
    }
}

#[derive(Debug)]
enum End {
    Stop,
    Failed {
        reason: String,
        retry: bool,
        delay: Duration,
    },
}

impl End {
    fn retry(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
            retry: true,
            delay: Duration::ZERO,
        }
    }

    fn terminal(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
            retry: false,
            delay: Duration::ZERO,
        }
    }
}

async fn run(
    control: &Control,
    url: &str,
    api_key: &SecretString,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
) {
    let mut attempts = 0;
    let mut backoff = ExponentialBackoff::new(
        Duration::from_secs(1),
        Duration::from_secs(60),
        2.0,
        500,
        false,
    )
    .expect("valid Aperiodic reconnect backoff");

    loop {
        let (running, needed) = {
            let demand = control.demand.lock();

            (
                demand.running,
                !demand.channels.is_empty()
                    || demand
                        .subscriptions
                        .values()
                        .any(|entry| entry.references > 0),
            )
        };

        if !running {
            return;
        }

        if !needed {
            control.changed.notified().await;
            attempts = 0;
            backoff.reset();
            continue;
        }

        let opened = tokio::select! {
            biased;
            () = control.stopped() => return,
            result = Box::pin(open(url, api_key)) => result,
        };

        let end = match opened {
            Ok((mut reader, socket)) => {
                let generation = control.generation.fetch_add(1, Ordering::Relaxed) + 1;
                let mut state = Connection::default();
                let end = drive(
                    control,
                    sender,
                    history,
                    &mut reader,
                    &socket,
                    generation,
                    &mut state,
                )
                .await;

                if state.progressed {
                    attempts = 0;
                    backoff.reset();
                }

                if let End::Failed { reason, .. } = &end {
                    record_gap(control, &mut state, reason);
                }

                socket.disconnect().await;
                end
            }
            Err(end) => end,
        };

        let End::Failed {
            reason,
            retry,
            delay,
        } = end
        else {
            return;
        };

        {
            let mut demand = control.demand.lock();
            if !demand.running {
                return;
            }

            if !retry || attempts == MAX_RECONNECT_ATTEMPTS {
                demand.failed = true;
                log::error!("Aperiodic WebSocket session ended: {reason}");
                return;
            }
        }

        log::warn!("Aperiodic WebSocket interrupted: {reason}");
        tokio::select! {
            biased;
            () = control.stopped() => return,
            () = time::sleep(backoff.next_duration().max(delay)) => {}
        }
        attempts += 1;
    }
}

fn record_gap(control: &Control, state: &mut Connection, reason: &str) {
    let receipt = get_atomic_clock_realtime().get_time_ns();
    let mut demand = control.demand.lock();
    record_wide_gaps(&mut demand, state, receipt, reason);
    for (series, active) in &state.active {
        if demand.revision(series) != Some(active.revision) {
            continue;
        }

        let entry = demand.subscriptions.get_mut(series).expect("active demand");

        let start = entry
            .last_open
            .filter(|(_, revision)| *revision == active.revision)
            .and_then(|(open, _)| interval_close(open, series.interval).ok())
            .unwrap_or_else(|| {
                let interval = series.interval.nanoseconds();
                UnixNanos::from(active.acknowledged_at.as_u64() / interval * interval)
            });

        let gap = entry.gap.get_or_insert_with(|| Gap {
            start,
            since: None,
            rows: BTreeMap::new(),
        });

        let channel = series.channel();
        if let Some(replay) = state.replaying.get_mut(&channel)
            && !replay.retired
            && replay.series == *series
            && replay.revision == active.revision
        {
            if let Some(remote) = &replay.remote {
                remote.warn_unresolved(
                    format_args!("{channel} {}", series.symbol),
                    series.interval,
                    receipt,
                    reason,
                );

                if remote.is_continuation() {
                    gap.since = Some(remote.since);
                }
            }

            gap.rows = mem::take(&mut replay.rows);
        }
    }
}

fn record_wide_gaps(demand: &mut Demand, state: &mut Connection, receipt: UnixNanos, reason: &str) {
    for (&channel, active) in &state.wide {
        let name = channel.name();
        let replay = state
            .wide_replaying
            .get_mut(&name)
            .filter(|replay| replay.revision == active.revision && !replay.retired);
        record_covered_gaps(demand, channel, active.acknowledged_at, replay);

        let Some(entry) = demand
            .channels
            .get_mut(&channel)
            .filter(|entry| entry.revision == active.revision)
        else {
            continue;
        };

        entry.grant = ChannelGrant::Recovering;

        if channel.interval.seconds() < 60 {
            log::warn!(
                "Aperiodic all-symbol reconnect cannot replay {}",
                channel.name()
            );
            continue;
        }

        if let Some(replay) = state
            .wide_replaying
            .get_mut(&name)
            .filter(|replay| replay.revision == active.revision && !replay.retired)
        {
            replay
                .remote
                .warn_unresolved(&name, channel.interval, receipt, reason);

            entry.since = Some(replay.remote.since);
            entry.rows = mem::take(&mut replay.rows);
        } else {
            entry.since = entry.last_opens.values().copied().min().or_else(|| {
                let interval = channel.interval.nanoseconds();
                Some(UnixNanos::from(
                    active.acknowledged_at.as_u64() / interval * interval,
                ))
            });
        }
    }
}

fn record_covered_gaps(
    demand: &mut Demand,
    channel: AperiodicChannel,
    acknowledged_at: UnixNanos,
    replay: Option<&mut ChannelReplay>,
) {
    for (series, entry) in &mut demand.subscriptions {
        if entry.references == 0 || series.live_channel() != channel {
            continue;
        }

        let interval = channel.interval.nanoseconds();
        let start = entry
            .last_open
            .filter(|(_, revision)| *revision == entry.revision)
            .and_then(|(open, _)| interval_close(open, channel.interval).ok())
            .or_else(|| replay.as_ref().map(|replay| replay.remote.since))
            .unwrap_or_else(|| UnixNanos::from(acknowledged_at.as_u64() / interval * interval));
        entry.gap.get_or_insert_with(|| Gap {
            start,
            since: None,
            rows: BTreeMap::new(),
        });
    }

    if let Some(replay) = replay {
        for ((open, series), row) in &replay.rows {
            let gap = demand
                .subscriptions
                .get_mut(series)
                .filter(|entry| entry.references > 0)
                .and_then(|entry| entry.gap.as_mut());

            if let Some(gap) = gap {
                gap.rows.entry(*open).or_insert_with(|| row.clone());
            }
        }
    }
}

async fn open(url: &str, api_key: &SecretString) -> Result<(MessageReader, WebSocketClient), End> {
    let url = stream_url(url)?;

    let backend = if cfg!(all(feature = "simulation", madsim)) {
        // Tungstenite traces the serialized upgrade request, including custom headers
        if log::log_enabled!(target: "tungstenite::handshake::client", log::Level::Trace) {
            return Err(End::terminal(
                "disable Tungstenite handshake tracing for Aperiodic simulation",
            ));
        }

        TransportBackend::Tungstenite
    } else {
        TransportBackend::Sockudo
    };

    let mut headers = create_standard_nautilus_headers();
    headers.push((API_KEY_HEADER.into(), api_key.expose_secret().into()));
    let config = WebSocketConfig::builder()
        .url(url.to_string())
        .headers(headers)
        .backend(backend)
        .max_message_size_bytes(64 * 1024)
        .max_frame_size_bytes(64 * 1024)
        .writer_capacity(8)
        .build()
        .map_err(|_| End::terminal("invalid WebSocket configuration"))?;
    let quota = Quota::per_second(NonZeroU32::new(5).expect("nonzero rate limit"))
        .expect("valid rate limit");
    WebSocketClient::stream_builder()
        .config(config)
        .default_quota(quota)
        .connect()
        .await
        .map_err(|e| match e {
            TransportError::UpgradeRejected(401 | 403 | 426) | TransportError::InvalidUrl(_) => {
                End::terminal(e.redacted_message())
            }
            TransportError::UpgradeRejected(429) => End::Failed {
                reason: e.redacted_message(),
                retry: true,
                delay: Duration::from_secs(30),
            },
            _ => End::retry(e.redacted_message()),
        })
}

fn stream_url(value: &str) -> Result<Url, End> {
    let url = Url::parse(value).map_err(|_| End::terminal("invalid WebSocket URL"))?;
    if !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "wss" || (url.scheme() == "ws" && is_loopback(&url)))
    {
        return Err(End::terminal("invalid WebSocket URL"));
    }

    Ok(url)
}

async fn drive(
    control: &Control,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
    reader: &mut MessageReader,
    socket: &WebSocketClient,
    generation: u64,
    state: &mut Connection,
) -> End {
    let mut idle_deadline = Instant::now() + IDLE_TIMEOUT;
    let mut ack_deadline = idle_deadline;
    let mut socket_burst = 0;
    loop {
        if socket_burst == MAX_SOCKET_BURST {
            socket_burst = 0;

            if let Some(Some(result)) = state.recoveries.next().now_or_never()
                && let Err(end) = finish_recovery(result, control, sender, state)
            {
                return end;
            }
        }

        let request = {
            let demand = control.demand.lock();
            if !demand.running {
                return End::Stop;
            }

            state.next_request(&demand, generation)
        };

        if let Some(request) = request {
            let text = serde_json::to_string(&Command {
                op: request.op,
                id: &request.id,
                channels: request
                    .filters
                    .iter()
                    .map(|filter| filter.wire(request.op))
                    .collect(),
            })
            .expect("stream command is serializable");

            let send_deadline = Instant::now() + ACK_TIMEOUT;
            let send_deadline = state
                .replay_deadline()
                .map_or(send_deadline, |deadline| send_deadline.min(deadline));
            if send_deadline <= Instant::now() {
                return End::retry("replay completion timeout");
            }

            let sent = tokio::select! {
            biased;
                () = control.stopped() => return End::Stop,
                () = time::sleep_until(send_deadline) => return End::retry("subscription send timed out"),
                sent = socket.send_text_on_connection(text, None, 0) => sent,
            };

            if sent.is_err() {
                return End::retry("subscription send failed");
            }

            ack_deadline = Instant::now() + ACK_TIMEOUT;
            state.pending = Some(request);
        }

        let control_retry_at = state.pending.as_ref().and_then(Pending::retry_at);
        let deadline = state.receive_deadline(idle_deadline, ack_deadline);

        tokio::select! {
            biased;
            () = time::sleep_until(deadline.0) => return End::retry(deadline.1),
            () = time::sleep_until(control_retry_at.unwrap_or(idle_deadline)), if control_retry_at.is_some() => {}
            incoming = reader.next() => {
                socket_burst += 1;
                let receipt = get_atomic_clock_realtime().get_time_ns();
                match handle_message(incoming, control, sender, history, socket, state, receipt) {
                    Ok(true) => idle_deadline = Instant::now() + IDLE_TIMEOUT,
                    Ok(false) => {},
                    Err(end) => return end,
                }
            }
            Some(result) = state.recoveries.next(), if !state.recoveries.is_empty() => {
                socket_burst = 0;
                if let Err(end) = finish_recovery(result, control, sender, state) {
                    return end;
                }
            }
            () = control.changed.notified() => {}
        }
    }
}

fn handle_message(
    incoming: Option<Result<Message, TransportError>>,
    control: &Control,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
    socket: &WebSocketClient,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<bool, End> {
    match incoming {
        Some(Ok(Message::Text(text))) => {
            handle_text(&text, control, sender, history, state, receipt)
        }
        Some(Ok(Message::Close(Some(frame))) | Err(TransportError::ClosedByPeer(Some(frame))))
            if frame.code == 4001 =>
        {
            Err(End::terminal("stream authorization expired"))
        }
        Some(Ok(Message::Close(_))) => Err(End::retry("peer closed the stream")),
        Some(Ok(_)) => Ok(false),
        Some(Err(e)) => {
            socket.notify_closed();
            Err(End::retry(e.redacted_message()))
        }
        None => {
            socket.notify_closed();
            Err(End::retry("end of stream"))
        }
    }
}

fn handle_text(
    text: &[u8],
    control: &Control,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<bool, End> {
    let Ok(frame) = serde_json::from_slice::<Frame<'_>>(text) else {
        log::debug!("Ignoring malformed Aperiodic WebSocket frame");
        return Ok(false);
    };

    match frame.op {
        Some(ServerOp::Error) if frame.code == Some("auth_expired") => {
            return Err(End::terminal("stream authorization expired"));
        }
        Some(ServerOp::Unsubscribed) if frame.id.is_none() => {
            for channel in frame.channels {
                state.revoke(channel, control);
            }
        }
        Some(op @ (ServerOp::Subscribed | ServerOp::Unsubscribed | ServerOp::Error)) => {
            match state.acknowledge(&frame, op, control, receipt)? {
                Acknowledgement::Other => {}
                Acknowledgement::Subscribed => {
                    restore_handoffs(&frame.channels, control, sender, history, state, receipt)?;
                }
                Acknowledgement::ReplayRejected { channel, id } => {
                    return finish_remote_replay(
                        &channel, &id, None, control, sender, history, state, receipt,
                    );
                }
            }
        }
        Some(ServerOp::Heartbeat) => return Ok(frame.time.is_some()),
        Some(ServerOp::Replayed) => {
            if let (Some(channel), Some(id)) = (frame.channel, frame.id) {
                return finish_remote_replay(
                    channel,
                    id,
                    Some(text),
                    control,
                    sender,
                    history,
                    state,
                    receipt,
                );
            }
        }
        Some(ServerOp::Other) => {}
        None => return handle_rows(&frame, control, sender, state, receipt),
    }

    Ok(false)
}

#[expect(clippy::too_many_arguments)]
fn finish_remote_replay(
    channel: &str,
    id: &str,
    report: Option<&[u8]>,
    control: &Control,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<bool, End> {
    if state
        .pending
        .as_ref()
        .is_some_and(|pending| pending.id == id)
    {
        return Ok(false);
    }

    if state.wide_replaying.contains_key(channel) {
        finish_wide_replay(channel, id, report, control, sender, state, receipt)
    } else {
        finish_replay(
            channel, id, report, control, sender, history, state, receipt,
        )
    }
}

fn finish_wide_replay(
    channel: &str,
    id: &str,
    report: Option<&[u8]>,
    control: &Control,
    sender: &EventSender<DataEvent>,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<bool, End> {
    let replay = state.wide_replaying.get_mut(channel).expect("wide replay");
    if replay.remote.id.as_deref() != Some(id) {
        return Ok(false);
    }

    if replay.retired {
        state.wide_replaying.remove(channel);
        return Ok(true);
    }

    let coverage = replay_coverage(report)?;
    let continuing = replay
        .remote
        .advance(channel, replay.channel.interval, &coverage, receipt);
    if continuing {
        let until = replay.remote.since;
        state.progressed |= publish_wide_replay(control, sender, replay, Some(until))?;
    } else {
        let mut replay = state.wide_replaying.remove(channel).expect("wide replay");
        state.progressed |= publish_wide_replay(control, sender, &mut replay, None)?;
    }

    Ok(true)
}

fn replay_coverage(report: Option<&[u8]>) -> Result<ReplayCoverage, End> {
    match report {
        Some(text) => {
            serde_json::from_slice(text).map_err(|_| End::retry("invalid replay completion"))
        }
        None => Ok(ReplayCoverage {
            unavailable: true,
            ..ReplayCoverage::default()
        }),
    }
}

fn restore_handoffs(
    channels: &[&str],
    control: &Control,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<(), End> {
    for &channel in channels {
        let Some(replay) = state.replaying.get_mut(channel) else {
            continue;
        };

        if !replay.retired
            && let Some(gap) = control
                .demand
                .lock()
                .subscriptions
                .get_mut(&replay.series)
                .filter(|entry| entry.revision == replay.revision && entry.references > 0)
                .and_then(|entry| entry.gap.as_mut())
        {
            replay.rows = mem::take(&mut gap.rows);
        }

        if replay.remote.is_none() {
            let missing = replay.missing(receipt);
            start_recovery(channel, control, sender, history, state, missing)?;
        }
    }

    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn finish_replay(
    channel: &str,
    id: &str,
    report: Option<&[u8]>,
    control: &Control,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
    state: &mut Connection,
    receipt: UnixNanos,
) -> Result<bool, End> {
    let Some(replay) = state.replaying.get_mut(channel) else {
        return Ok(false);
    };

    if replay
        .remote
        .as_ref()
        .and_then(|remote| remote.id.as_deref())
        != Some(id)
    {
        return Ok(false);
    }

    if replay.retired {
        state.replaying.remove(channel);
        return Ok(true);
    }

    let coverage = replay_coverage(report)?;

    log::debug!(
        "Aperiodic replay completed for {channel}: from={:?}, to={:?}, bars={:?}, rows={:?}, truncated={}",
        coverage.from,
        coverage.to,
        coverage.bars,
        coverage.rows,
        coverage.truncated
    );

    if replay.gap_start.is_some() {
        replay.record_missing(&coverage.missing, receipt);
    }

    let remote = replay.remote.as_mut().expect("correlated replay");
    let symbol = &replay.series.symbol;

    if remote.advance(
        format_args!("{channel} {symbol}"),
        replay.series.interval,
        &coverage,
        receipt,
    ) {
        return Ok(true);
    }

    replay.remote = None;
    let missing = replay.missing(receipt);
    start_recovery(channel, control, sender, history, state, missing)?;
    Ok(true)
}

fn start_recovery(
    channel: &str,
    control: &Control,
    sender: &EventSender<DataEvent>,
    history: &Arc<AperiodicDataLoader>,
    state: &mut Connection,
    missing: Option<MissingIntervals>,
) -> Result<(), End> {
    let replay = &state.replaying[channel];
    if !current_replay(control, state, replay) {
        state.replaying.remove(channel);
        return Ok(());
    }

    match missing {
        Some(MissingIntervals::WithinBudget(missing)) => {
            let history = Arc::clone(history);
            let series = replay.series.clone();
            let revision = replay.revision;
            state.recoveries.push(Box::pin(async move {
                let rows = recover(&history, &series, &missing).await;

                RecoveryResult {
                    series,
                    revision,
                    missing,
                    rows,
                }
            }));
        }
        Some(MissingIntervals::OutsideBudget { start, end }) => {
            log::warn!(
                "Aperiodic unresolved gap for {channel} {} with missing opens between {start} and {end}: recovery window exceeds budget",
                replay.series.symbol
            );
            flush_replay(channel, control, sender, state)?;
        }
        None => flush_replay(channel, control, sender, state)?,
    }

    Ok(())
}

fn finish_recovery(
    result: RecoveryResult,
    control: &Control,
    sender: &EventSender<DataEvent>,
    state: &mut Connection,
) -> Result<(), End> {
    let channel = result.series.channel();

    let Some(replay) = state.replaying.get(&channel) else {
        return Ok(());
    };

    if replay.revision != result.revision || replay.series != result.series {
        return Ok(());
    }

    if !current_replay(control, state, replay) {
        state.replaying.remove(&channel);
        return Ok(());
    }

    let replay = state.replaying.get_mut(&channel).expect("current replay");

    let failure = match result.rows {
        Ok(rows) => {
            replay.merge_recovered(rows, &result.missing);
            None
        }
        Err(e) => Some(e),
    };

    let unresolved: Vec<_> = result
        .missing
        .into_iter()
        .filter(|open| !replay.rows.contains_key(open))
        .collect();

    if !unresolved.is_empty() {
        log::warn!(
            "Aperiodic unresolved gap for {channel} {} at interval opens {unresolved:?}, REST error: {failure:?}",
            replay.series.symbol
        );
    }

    flush_replay(&channel, control, sender, state)
}

fn current_replay(control: &Control, state: &Connection, replay: &Replay) -> bool {
    !replay.retired
        && state
            .active
            .get(&replay.series)
            .is_some_and(|entry| entry.revision == replay.revision)
        && control.demand.lock().revision(&replay.series) == Some(replay.revision)
}

fn flush_replay(
    channel: &str,
    control: &Control,
    sender: &EventSender<DataEvent>,
    state: &mut Connection,
) -> Result<(), End> {
    let replay = state.replaying.remove(channel).expect("current replay");
    for (open, row) in replay.rows {
        state.progressed |= publish(
            control,
            sender,
            &replay.series,
            replay.revision,
            open,
            row.data,
        )?;
    }

    if let Some(entry) = control.demand.lock().subscriptions.get_mut(&replay.series)
        && entry.revision == replay.revision
    {
        entry.gap = None;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use nautilus_core::datetime::NANOSECONDS_IN_MINUTE;
    use rstest::rstest;
    use serde_json::value::RawValue;

    use super::{
        super::{
            messages::{RowIdentity, parse_row},
            replay::MAX_BUFFERED_ROWS,
        },
        *,
    };
    use crate::common::data_types::AperiodicRowSource;

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test(start_paused = true)]
    async fn test_control_limit_delays_resend() {
        use crate::{data_types::AperiodicDataset, series::AperiodicInterval};

        let control = Control::default();
        let mut demand = Demand::default();
        let channel = AperiodicChannel::new(
            AperiodicDataset::Ohlcv,
            "binance-futures",
            AperiodicInterval::Minute1,
        )
        .unwrap();
        demand
            .set_channel(channel, Some(StreamOptions::default()))
            .unwrap();
        let mut state = Connection::default();
        let request = state.next_request(&demand, 1).unwrap();
        let id = request.id.clone();
        state.pending = Some(request);
        let frame = serde_json::from_str(r#"{"op":"error","code":"limit_exceeded"}"#).unwrap();
        state
            .acknowledge(&frame, ServerOp::Error, &control, UnixNanos::default())
            .unwrap();

        let tick = Duration::from_millis(1);
        tokio::time::advance(CONTROL_RETRY_DELAY.checked_sub(tick).unwrap()).await;
        assert!(state.next_request(&demand, 1).is_none());
        tokio::time::advance(tick).await;
        assert_eq!(state.next_request(&demand, 1).unwrap().id, id);
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test(start_paused = true)]
    async fn test_replay_continuation_precedes_joins_and_retries_control_limit() {
        use crate::{data_types::AperiodicDataset, series::AperiodicInterval};

        let interval = AperiodicInterval::Minute1;
        let channel =
            AperiodicChannel::new(AperiodicDataset::Ohlcv, "binance-futures", interval).unwrap();
        let join =
            AperiodicChannel::new(AperiodicDataset::Flow, "binance-futures", interval).unwrap();
        let control = Control::default();
        let mut demand = Demand::default();
        demand
            .set_channel(channel, Some(StreamOptions::default()))
            .unwrap();
        demand
            .set_channel(join, Some(StreamOptions::default()))
            .unwrap();

        let step = interval.nanoseconds();
        let open = UnixNanos::from(step);
        let revision = demand.channels[&channel].revision;
        let name = channel.name();
        let mut replay = ChannelReplay::new(channel, revision, "first", open, BTreeMap::new());

        let coverage = ReplayCoverage {
            to: Some(nanos_to_millis(open.as_u64())),
            truncated: true,
            ..ReplayCoverage::default()
        };

        let receipt = UnixNanos::from(3 * step);
        assert!(replay.remote.advance(&name, interval, &coverage, receipt));
        let deadline = replay.remote.deadline;
        let expected_since = UnixNanos::from(2 * step);

        let mut state = Connection {
            wide_replaying: BTreeMap::from([(name.clone(), replay)]),
            ..Connection::default()
        };

        let first = state.next_request(&demand, 1).unwrap();
        assert_eq!(first.filters[0].channel(), channel);
        assert_eq!(first.filters[0].since, Some(expected_since));
        let id = first.id.clone();
        state.pending = Some(first);

        let response = serde_json::json!({"op": "error", "id": id, "code": "limit_exceeded"});
        let response = response.to_string();
        let response = serde_json::from_str(&response).unwrap();
        state
            .acknowledge(&response, ServerOp::Error, &control, receipt)
            .unwrap();
        assert!(state.next_request(&demand, 1).is_none());
        assert_eq!(state.wide_replaying[&name].remote.id, None);

        tokio::time::advance(CONTROL_RETRY_DELAY).await;
        let retry = state.next_request(&demand, 1).unwrap();
        assert_eq!(retry.id, id);
        assert_eq!(retry.filters[0].channel(), channel);
        assert_eq!(retry.filters[0].since, Some(expected_since));
        assert_eq!(
            state.wide_replaying[&name].remote.id.as_deref(),
            Some(id.as_str())
        );
        assert_eq!(state.wide_replaying[&name].remote.deadline, deadline);
    }

    #[rstest]
    fn test_throttled_continuation_releases_revoked_replay_fence() {
        use crate::{data_types::AperiodicDataset, series::AperiodicInterval};

        let interval = AperiodicInterval::Minute1;
        let channel =
            AperiodicChannel::new(AperiodicDataset::Ohlcv, "binance-futures", interval).unwrap();
        let name = channel.name();
        let since = UnixNanos::from(interval.nanoseconds());
        let revision = 1;

        let filter = PendingFilter {
            selection: Selection::Channel(channel),
            revision,
            since: Some(since),
            gap_start: None,
        };

        let mut sequence = 0;
        let mut pending = Pending::new(&mut sequence, 1, Operation::Subscribe, vec![filter]);
        pending.continuation = true;
        let id = pending.id.clone();
        let replay = ChannelReplay::new(channel, revision, &id, since, BTreeMap::new());

        let mut state = Connection {
            wide: BTreeMap::from([(
                channel,
                ActiveSubscription {
                    revision,
                    acknowledged_at: since,
                },
            )]),
            pending: Some(pending),
            wide_replaying: BTreeMap::from([(name.clone(), replay)]),
            ..Connection::default()
        };

        let control = Control::default();
        state.revoke(&name, &control);
        assert!(state.replay_blocks(&name));

        let response = serde_json::json!({"op": "error", "id": id, "code": "limit_exceeded"});
        let response = response.to_string();
        let response = serde_json::from_str(&response).unwrap();
        state
            .acknowledge(&response, ServerOp::Error, &control, since)
            .unwrap();

        assert!(!state.replay_blocks(&name));
        assert_eq!(state.replays_pending(), 0);
    }

    #[rstest]
    #[case::exact(false)]
    #[case::wide(true)]
    fn test_replay_slot_deadline_requires_waiting_demand(#[case] wide: bool) {
        use crate::{
            data_types::AperiodicDataset::{Flow, Impact, Ohlcv, Range, TradeSize},
            instruments::AperiodicInstrument::BinanceBtcUsdt,
        };

        let mut state = Connection::default();
        let mut demand = Demand::default();
        let since = UnixNanos::from(NANOSECONDS_IN_MINUTE);

        let options = StreamOptions {
            since: Some(since),
            snapshot: false,
        };

        let expired = Instant::now();

        for dataset in [Ohlcv, Flow, Range, TradeSize] {
            let series = AperiodicSeries::from_instrument(dataset, BinanceBtcUsdt);
            let name = series.channel();
            demand.set(series.clone(), Some(options)).unwrap();
            let revision = demand.revision(&series).unwrap();
            let replay = Replay::new(series.clone(), revision, "batch", Some(since), None, since);
            state.replaying.insert(name, replay);
            state.active.insert(
                series,
                ActiveSubscription {
                    revision,
                    acknowledged_at: since,
                },
            );
        }

        let retired = AperiodicSeries::from_instrument(Ohlcv, BinanceBtcUsdt).channel();
        state.revoke(&retired, &Control::default());
        state
            .replaying
            .get_mut(&retired)
            .unwrap()
            .remote
            .as_mut()
            .unwrap()
            .deadline = expired;

        assert_eq!(state.replays_pending(), MAX_PENDING_REPLAYS);
        assert!(state.next_request(&demand, 1).is_none());
        assert!(
            state
                .replay_deadline()
                .is_some_and(|deadline| deadline > expired)
        );

        let joining = AperiodicSeries::from_instrument(Impact, BinanceBtcUsdt);

        if wide {
            demand
                .set_channel(joining.live_channel(), Some(options))
                .unwrap();
        } else {
            demand.set(joining, Some(options)).unwrap();
        }

        assert!(state.next_request(&demand, 1).is_none());
        assert_eq!(state.replay_deadline(), Some(expired));
    }

    #[rstest]
    fn test_all_symbols_buffer_limit_releases_live_rows_without_retrying() {
        let frames: Vec<&RawValue> =
            serde_json::from_str(include_str!("../../test_data/stream.json")).unwrap();
        let frame: Frame<'_> = serde_json::from_str(frames[4].get()).unwrap();
        let name = frame.channel.unwrap();
        let raw = frame.data.unwrap();
        let identity: RowIdentity<'_> = serde_json::from_str(raw.get()).unwrap();
        let series = identity.series(name).unwrap().unwrap();
        let receipt = get_atomic_clock_realtime().get_time_ns();
        let (open, live) =
            parse_row(&series, &identity, raw, receipt, AperiodicRowSource::Live).unwrap();
        let channel = series.live_channel();
        let control = Control::default();

        let revision = {
            let mut demand = control.demand.lock();
            demand.running = true;
            demand
                .set_channel(channel, Some(StreamOptions::default()))
                .unwrap();
            let entry = demand.channels.get_mut(&channel).unwrap();
            entry.grant = ChannelGrant::Active;
            entry.revision
        };

        let first = open.as_u64() - MAX_BUFFERED_ROWS as u64 * NANOSECONDS_IN_MINUTE;
        let mut replay =
            ChannelReplay::new(channel, revision, "wide", first.into(), BTreeMap::new());
        for index in 0..MAX_BUFFERED_ROWS as u64 {
            let buffered_open = (first + index * NANOSECONDS_IN_MINUTE).into();
            assert!(
                replay
                    .buffer(
                        &series,
                        buffered_open,
                        live.clone(),
                        AperiodicRowSource::Live
                    )
                    .is_none()
            );
        }

        let mut state = Connection {
            wide: BTreeMap::from([(
                channel,
                ActiveSubscription {
                    revision,
                    acknowledged_at: receipt,
                },
            )]),
            wide_replaying: BTreeMap::from([(name.to_owned(), replay)]),
            ..Connection::default()
        };

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();

        assert!(handle_rows(&frame, &control, &sender, &mut state, receipt).unwrap());

        assert_eq!(receiver.len(), MAX_BUFFERED_ROWS + 1);
        assert_eq!(
            control.demand.lock().channels[&channel].last_opens[&series],
            open
        );
        assert_eq!(state.replays_pending(), 1);
        assert_eq!(state.replay_deadline(), None);
        assert!(state.replay_blocks(name));
        assert!(
            finish_wide_replay(
                name,
                "wide",
                Some(&[]),
                &control,
                &sender,
                &mut state,
                receipt
            )
            .unwrap()
        );
        assert!(!state.replay_blocks(name));
    }

    #[rstest]
    fn test_exact_demand_inherits_wide_cursor_during_reconnect() {
        let series = AperiodicSeries::new(
            "ohlcv".parse().unwrap(),
            "binance-futures",
            "perpetual-ETH-USDT:USDT",
            "1m".parse().unwrap(),
            "true".parse().unwrap(),
        )
        .unwrap();
        let channel = series.live_channel();
        let mut demand = Demand::default();
        let last = UnixNanos::from(120_000_000_000);
        let since = UnixNanos::from(60_000_000_000);
        demand
            .set_channel(channel, Some(StreamOptions::default()))
            .unwrap();
        let wide = demand.channels.get_mut(&channel).unwrap();
        wide.grant = ChannelGrant::Recovering;
        wide.last_opens.insert(series.clone(), last);

        let options = StreamOptions {
            since: Some(since),
            snapshot: false,
        };

        demand.set(series.clone(), Some(options)).unwrap();
        let entry = &demand.subscriptions[&series];
        assert_eq!(entry.last_open, Some((last, entry.revision)));
        assert_eq!(entry.options, options);
    }

    #[rstest]
    fn test_all_symbols_invalid_completion_keeps_replay_for_reconnect() {
        let frames: Vec<&RawValue> =
            serde_json::from_str(include_str!("../../test_data/stream.json")).unwrap();
        let frame: Frame<'_> = serde_json::from_str(frames[4].get()).unwrap();
        let name = frame.channel.unwrap();
        let raw = frame.data.unwrap();
        let identity: RowIdentity<'_> = serde_json::from_str(raw.get()).unwrap();
        let series = identity.series(name).unwrap().unwrap();
        let receipt = get_atomic_clock_realtime().get_time_ns();
        let (open, data) =
            parse_row(&series, &identity, raw, receipt, AperiodicRowSource::Replay).unwrap();
        let channel = series.live_channel();
        let control = Control::default();

        let revision = {
            let mut demand = control.demand.lock();
            demand.running = true;
            demand
                .set_channel(channel, Some(StreamOptions::default()))
                .unwrap();
            let entry = demand.channels.get_mut(&channel).unwrap();
            entry.grant = ChannelGrant::Active;
            let revision = entry.revision;
            demand
                .set(series.clone(), Some(StreamOptions::default()))
                .unwrap();
            revision
        };

        let expected = data.clone();
        let mut replay = ChannelReplay::new(channel, revision, "wide", open, BTreeMap::new());
        assert!(
            replay
                .buffer(&series, open, data, AperiodicRowSource::Replay)
                .is_none()
        );

        let mut state = Connection {
            wide_replaying: BTreeMap::from([(name.to_owned(), replay)]),
            wide: BTreeMap::from([(
                channel,
                ActiveSubscription {
                    revision,
                    acknowledged_at: receipt,
                },
            )]),
            ..Connection::default()
        };

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let sender = sender.into();
        let invalid = serde_json::to_vec(&serde_json::json!({"missing": false})).unwrap();
        assert!(
            finish_wide_replay(
                name,
                "wide",
                Some(&invalid),
                &control,
                &sender,
                &mut state,
                receipt,
            )
            .is_err()
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        record_gap(&control, &mut state, "test disconnect");
        let demand = control.demand.lock();
        let entry = &demand.channels[&channel];
        assert_eq!(entry.since, Some(open));
        let gap = demand.subscriptions[&series].gap.as_ref().unwrap();
        assert_eq!(gap.start, open);
        assert_eq!(gap.rows[&open].data, expected);
        let exact_revision = demand.revision(&series).unwrap();
        drop(demand);
        assert!(
            publish(
                &control,
                &sender,
                &series,
                exact_revision,
                open,
                expected.clone()
            )
            .unwrap()
        );
        let mut demand = control.demand.lock();
        demand.set(series.clone(), None).unwrap();
        assert_eq!(demand.channels[&channel].last_opens[&series], open);
        assert_eq!(
            demand.channels[&channel].rows[&(open, series)].data,
            expected
        );
        assert!(
            state
                .cover_exact_demand(channel, revision, &mut demand)
                .is_empty()
        );
    }

    #[rstest]
    #[case("wss://stream.aperiodic.io/v1/stream", true)]
    #[case("ws://127.0.0.1:1234/v1/stream", true)]
    #[case("ws://[::1]:1234/v1/stream", true)]
    #[case("ws://localhost:1234/v1/stream", false)]
    #[case("ws://stream.aperiodic.io/v1/stream", false)]
    #[case("wss://user:password@stream.aperiodic.io/v1/stream", false)]
    fn test_stream_url_authentication_transport(#[case] url: &str, #[case] accepted: bool) {
        assert_eq!(stream_url(url).is_ok(), accepted);
    }
}
