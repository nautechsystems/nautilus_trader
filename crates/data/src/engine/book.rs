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

use std::{cell::RefCell, num::NonZeroUsize, rc::Rc};

use indexmap::IndexMap;
use nautilus_common::{
    cache::Cache,
    messages::data::{SubscribeBookSnapshots, SubscribeCommand},
    msgbus::{self, Handler, MStr, Topic, switchboard},
    timer::TimeEvent,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{OrderBookDeltas, OrderBookDepth, QuoteTick},
    enums::{BookAction, BookType, InstrumentClass},
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::Instrument,
    orderbook::OrderBook,
    types::{Price, fixed::FIXED_PRECISION, price::PriceRaw},
};
use ustr::Ustr;

use super::{
    BookDeltasResponse, BookDepthResponse, DataEngine, DataResponse, DataResponseEnvelope,
    DurationNanos, FAILED, OrderBookDelta, PARAMS_IS_PARENT, Params, RecordFlag,
    SubscribeBookDeltas, SubscribeBookDepth, SubscriptionKey, TimeEventCallback, TypedHandler,
    UUID4, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeBookSnapshots,
    UnsubscribeCommand, is_parent_subscription, log_error_on_cache_insert, log_if_empty_response,
};

// Bounds the deltas held per request and instrument for a source that sets no `F_LAST`
const REQUEST_BOOK_EVENT_OPEN_LIMIT: usize = 10_000;

impl DataEngine {
    /// Returns all instrument IDs for which book delta subscriptions exist.
    #[must_use]
    pub fn subscribed_book_deltas(&self) -> Vec<InstrumentId> {
        self.collect_subscriptions(|client| &client.subscriptions_book_deltas)
    }

    /// Returns all instrument IDs for which book depth subscriptions exist.
    #[must_use]
    pub fn subscribed_book_depth(&self) -> Vec<InstrumentId> {
        self.collect_subscriptions(|client| &client.subscriptions_book_depth)
    }

    /// Returns all instrument IDs for which book snapshot subscriptions exist.
    #[must_use]
    pub fn subscribed_book_snapshots(&self) -> Vec<InstrumentId> {
        self.book_snapshot_counts
            .keys()
            .map(|(instrument_id, _)| *instrument_id)
            .collect()
    }

    /// Returns whether a retained book subscription names or covers `instrument_id`.
    ///
    /// Includes resolved parent targets and ownership retained after a client subscription failure.
    /// Does not indicate that an upstream feed is active or a book is complete.
    #[must_use]
    pub fn has_book_subscription(&self, instrument_id: &InstrumentId) -> bool {
        self.book_subscription_owners.contains_key(instrument_id)
            || self.book_subscriptions.contains_key(instrument_id)
            || self.subscriptions_external.iter().any(|((_, key), _)| {
                matches!(
                    key,
                    SubscriptionKey::BookDeltas(id)
                        | SubscriptionKey::BookDepth(id)
                        | SubscriptionKey::BookSnapshots(id, _)
                        if id == instrument_id
                )
            })
    }

    pub(super) fn subscribe_book_deltas(
        &mut self,
        cmd: &SubscribeBookDeltas,
    ) -> anyhow::Result<bool> {
        let instrument_id = cmd.single_instrument_id()?;
        if instrument_id.is_synthetic()
            && !cmd.client_id.is_some_and(|id| self.is_external_client(id))
        {
            anyhow::bail!("Cannot subscribe for synthetic instrument `OrderBookDelta` data");
        }

        let had_deltas =
            self.has_book_delta_subscription_key(instrument_id, cmd.client_id, cmd.venue);

        self.retain_book_subscription(SubscribeCommand::BookDeltas(cmd.clone()))?;

        self.increment_book_delta_subscription(instrument_id, cmd.client_id, cmd.venue);

        Ok(!had_deltas)
    }

    pub(super) fn subscribe_book_depth(
        &mut self,
        cmd: &SubscribeBookDepth,
    ) -> anyhow::Result<bool> {
        let instrument_id = cmd.single_instrument_id()?;
        if instrument_id.is_synthetic()
            && !cmd.client_id.is_some_and(|id| self.is_external_client(id))
        {
            anyhow::bail!("Cannot subscribe for synthetic instrument `OrderBookDepth` data");
        }

        let had_depth =
            self.has_book_depth_subscription_key(instrument_id, cmd.client_id, cmd.venue);

        self.retain_book_subscription(SubscribeCommand::BookDepth(cmd.clone()))?;

        self.increment_book_depth_subscription(instrument_id, cmd.client_id, cmd.venue);

        Ok(!had_depth)
    }

    pub(super) fn subscribe_book_snapshots(
        &mut self,
        cmd: &SubscribeBookSnapshots,
    ) -> anyhow::Result<()> {
        let instrument_id = cmd.single_instrument_id()?;
        if instrument_id.is_synthetic() {
            anyhow::bail!("Cannot subscribe for synthetic instrument `OrderBookDelta` data");
        }

        let parent = resolve_parent_components(&instrument_id, cmd.params.as_ref())?;

        let had_snapshots = self.has_book_snapshot_subscriptions(&instrument_id);

        self.retain_book_subscription(SubscribeCommand::BookSnapshots(cmd.clone()))?;

        self.increment_book_snapshot_subscription(cmd, parent);

        if !had_snapshots {
            self.book_snapshot_sources.insert(
                instrument_id,
                BookSnapshotSource {
                    command: cmd.clone(),
                    client_command: SubscribeCommand::BookDeltas(SubscribeBookDeltas::new(
                        instrument_id,
                        cmd.book_type,
                        cmd.client_id,
                        cmd.venue,
                        UUID4::new(),
                        cmd.ts_init,
                        cmd.depth,
                        true, // managed
                        Some(cmd.command_id),
                        cmd.params.clone(),
                    )),
                },
            );
        }

        let source = self
            .book_snapshot_sources
            .get(&instrument_id)
            .cloned()
            .expect("snapshot source command must exist after increment");
        self.subscribe_book_snapshot_source(&source.command, source.client_command);

        Ok(())
    }

    fn subscribe_book_snapshot_source(
        &mut self,
        cmd: &SubscribeBookSnapshots,
        client_command: SubscribeCommand,
    ) {
        let instrument_id = cmd
            .single_instrument_id()
            .expect("instrument command has one member at this boundary");

        if let Some(client_id) = cmd.client_id.as_ref()
            && self.is_external_client(*client_id)
        {
            if self.config.debug {
                log::debug!("Skipping subscribe command for external client {client_id}: {cmd:?}");
            }

            return;
        }

        log::debug!(
            "Forwarding BookSnapshots as BookDeltas for {}, client_id={:?}, venue={:?}",
            instrument_id,
            cmd.client_id,
            cmd.venue,
        );

        if let Some(client) = self.get_command_client(cmd.client_id.as_ref(), cmd.venue.as_ref()) {
            log::debug!("Calling client.execute_subscribe for BookDeltas: {instrument_id}");
            client.execute_subscribe(client_command);
        } else {
            log::error!(
                "Cannot handle command: no client found for client_id={:?}, venue={:?}",
                cmd.client_id,
                cmd.venue,
            );
        }
    }

    pub(super) fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> bool {
        let instrument_id = cmd
            .single_instrument_id()
            .expect("instrument command has one member at this boundary");

        match self.decrement_book_delta_subscription(instrument_id, cmd.client_id, cmd.venue) {
            BookDeltasUnsubscribeResult::NotSubscribed => {
                log::warn!("Cannot unsubscribe from `OrderBookDeltas` data: not subscribed");
                return false;
            }
            BookDeltasUnsubscribeResult::Decremented => return false,
            BookDeltasUnsubscribeResult::Removed => {}
        }

        true
    }

    pub(super) fn unsubscribe_book_depth(&mut self, cmd: &UnsubscribeBookDepth) -> bool {
        let instrument_id = cmd
            .single_instrument_id()
            .expect("instrument command has one member at this boundary");

        match self.decrement_book_depth_subscription(instrument_id, cmd.client_id, cmd.venue) {
            BookDeltasUnsubscribeResult::NotSubscribed => {
                log::warn!("Cannot unsubscribe from `OrderBookDepth` data: not subscribed");
                return false;
            }
            BookDeltasUnsubscribeResult::Decremented => return false,
            BookDeltasUnsubscribeResult::Removed => {}
        }

        true
    }

    pub(super) fn unsubscribe_book_snapshots(&mut self, cmd: &UnsubscribeBookSnapshots) {
        let instrument_id = cmd
            .single_instrument_id()
            .expect("instrument command has one member at this boundary");

        match self.decrement_book_snapshot_subscription(instrument_id, cmd.interval_ms) {
            BookSnapshotUnsubscribeResult::NotSubscribed => {
                log::warn!("Cannot unsubscribe from `OrderBook` snapshots: not subscribed");
                return;
            }
            BookSnapshotUnsubscribeResult::Decremented => return,
            BookSnapshotUnsubscribeResult::Removed => {}
        }

        if self.has_book_snapshot_subscriptions(&instrument_id) {
            return;
        }

        let Some(source) = self.book_snapshot_sources.remove(&instrument_id) else {
            log::error!(
                "Cannot release order book snapshot source for {instrument_id}: command not retained",
            );
            return;
        };

        if let Some(client_id) = source.command.client_id.as_ref()
            && self.is_external_client(*client_id)
        {
            return;
        }

        if let Some(client) = self.get_command_client(
            source.command.client_id.as_ref(),
            source.command.venue.as_ref(),
        ) {
            let deltas_cmd = UnsubscribeBookDeltas::new(
                source
                    .command
                    .single_instrument_id()
                    .expect("book commands are projected onto one instrument"),
                source.command.client_id,
                source.command.venue,
                UUID4::new(),
                cmd.ts_init,
                Some(source.command.command_id),
                source.command.params,
            );
            client.execute_unsubscribe(&UnsubscribeCommand::BookDeltas(deltas_cmd));
        }
    }

    fn retain_book_subscription(&mut self, command: SubscribeCommand) -> anyhow::Result<()> {
        let instrument_id = match &command {
            SubscribeCommand::BookDeltas(cmd) => cmd
                .single_instrument_id()
                .expect("book commands are projected onto one instrument"),
            SubscribeCommand::BookDepth(cmd) => cmd
                .single_instrument_id()
                .expect("book commands are projected onto one instrument"),
            SubscribeCommand::BookSnapshots(cmd) => cmd
                .single_instrument_id()
                .expect("book commands are projected onto one instrument"),
            _ => unreachable!("only book subscriptions are retained"),
        };

        let parent = resolve_parent_components(&instrument_id, command.params())?;

        let targets = if let Some((root, class)) = parent {
            self.cache
                .borrow()
                .instruments_by_parent(&instrument_id.venue, &root, class)
                .iter()
                .map(|instrument| instrument.id())
                .collect()
        } else {
            vec![instrument_id]
        };

        let client_id = if let Some(client_id) = command.client_id()
            && self.is_external_client(*client_id)
        {
            Some(*client_id)
        } else {
            self.get_command_client(command.client_id(), command.venue())
                .map(|client| client.client_id)
        };

        let subscription = Rc::new(BookSubscriptionOwner {
            command,
            client_id,
            targets,
        });

        let mut params = subscription
            .command
            .params()
            .map_or_default(|params| IndexMap::clone(params));
        params.shift_remove(PARAMS_IS_PARENT);

        for active in subscription
            .targets
            .iter()
            .filter_map(|id| self.book_subscriptions.get(id))
            .flat_map(|book| &book.owners)
        {
            if !subscription.managed()
                && !active.managed()
                && subscription.client_id != active.client_id
            {
                continue;
            }

            if subscription.is_depth() != active.is_depth() {
                anyhow::ensure!(
                    !subscription.managed() || !active.managed(),
                    "Conflicting managed book source for {instrument_id}: deltas and depth cannot both manage the same book; use managed=false for the other subscription"
                );
                continue;
            }

            let mut active_params = active
                .command
                .params()
                .map_or_default(|params| IndexMap::clone(params));
            active_params.shift_remove(PARAMS_IS_PARENT);
            anyhow::ensure!(
                subscription.client_id == active.client_id
                    && subscription.config() == active.config()
                    && params == active_params,
                "Conflicting book subscription for {instrument_id}: shared book sources must use the same client, book type, depth, and parameters"
            );
        }

        if subscription.managed() {
            self.setup_book_updater(
                &subscription.targets,
                subscription.config().0,
                subscription.is_depth(),
            )?;
        }

        for target_id in &subscription.targets {
            self.book_subscriptions
                .entry(*target_id)
                .or_default()
                .owners
                .push(Rc::clone(&subscription));
        }

        self.book_subscription_owners
            .entry(instrument_id)
            .or_default()
            .push(subscription);
        Ok(())
    }

    pub(super) fn clear_book_state(&mut self) {
        let book_updaters: Vec<_> = self.book_updaters.drain().collect();
        for (instrument_id, updater) in book_updaters {
            Self::unsubscribe_book_updater(instrument_id, updater);
        }

        self.book_subscriptions.clear();
        self.book_subscription_owners.clear();

        self.book_deltas_counts.clear();
        self.book_depth_counts.clear();
        self.book_intervals.clear();
        self.book_snapshot_counts.clear();
        self.book_snapshot_sources.clear();
        self.book_snapshotters.clear();
        self.buffered_deltas_map.clear();
        self.deltas_frame.clear();
    }

    pub(super) fn release_book_subscription(&mut self, command: &UnsubscribeCommand) -> bool {
        let key = SubscriptionKey::from_unsubscribe(command);

        let instrument_id = match command {
            UnsubscribeCommand::BookDeltas(cmd) => cmd
                .single_instrument_id()
                .expect("book commands are projected onto one instrument"),
            UnsubscribeCommand::BookDepth(cmd) => cmd
                .single_instrument_id()
                .expect("book commands are projected onto one instrument"),
            UnsubscribeCommand::BookSnapshots(cmd) => cmd
                .single_instrument_id()
                .expect("book commands are projected onto one instrument"),
            _ => unreachable!("only book subscriptions are released"),
        };

        let Some(owners) = self.book_subscription_owners.get_mut(&instrument_id) else {
            return false;
        };

        let index = owners.iter().position(|subscription| {
            SubscriptionKey::from_subscribe(&subscription.command) == key
                && subscription.command.client_id() == command.client_id()
                && subscription.command.venue() == command.venue()
                && command
                    .correlation_id()
                    .is_none_or(|id| subscription.command.command_id() == id)
        });

        let Some(index) = index else {
            return false;
        };

        let subscription = owners.remove(index);
        if owners.is_empty() {
            self.book_subscription_owners.remove(&instrument_id);
        }

        for &target_id in &subscription.targets {
            let book = self
                .book_subscriptions
                .get_mut(&target_id)
                .expect("retained book subscription");
            book.owners
                .retain(|owner| !Rc::ptr_eq(owner, &subscription));
            let managed = book.owners.iter().any(|owner| owner.managed());
            if book.owners.is_empty() {
                self.book_subscriptions.remove(&target_id);
            }

            if managed {
                continue;
            }

            let Some(updater) = self.book_updaters.remove(&target_id) else {
                continue;
            };

            Self::unsubscribe_book_updater(target_id, updater);
        }

        true
    }

    fn unsubscribe_book_updater(instrument_id: InstrumentId, updater: Rc<BookUpdater>) {
        // Updaters use per-underlying topics; release router ownership before dropping them
        let deltas_handler: TypedHandler<OrderBookDeltas> = TypedHandler::new(Rc::clone(&updater));
        let depth_handler: TypedHandler<OrderBookDepth> = TypedHandler::new(updater);
        msgbus::unsubscribe_book_deltas(
            switchboard::get_book_deltas_topic(instrument_id).into(),
            &deltas_handler,
        );
        msgbus::unsubscribe_book_depth(
            switchboard::get_book_depth_topic(instrument_id).into(),
            &depth_handler,
        );
    }

    fn has_book_snapshot_subscriptions(&self, instrument_id: &InstrumentId) -> bool {
        self.book_snapshot_counts
            .keys()
            .any(|(id, _)| id == instrument_id)
    }

    fn has_book_delta_subscription_key(
        &self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
    ) -> bool {
        self.book_deltas_counts
            .contains_key(&(instrument_id, client_id, venue))
    }

    fn has_book_depth_subscription_key(
        &self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
    ) -> bool {
        self.book_depth_counts
            .contains_key(&(instrument_id, client_id, venue))
    }

    fn increment_book_delta_subscription(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
    ) {
        let key = (instrument_id, client_id, venue);

        if let Some(count) = self.book_deltas_counts.get_mut(&key) {
            *count += 1;
        } else {
            self.book_deltas_counts.insert(key, 1);
        }
    }

    fn decrement_book_delta_subscription(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
    ) -> BookDeltasUnsubscribeResult {
        let key = (instrument_id, client_id, venue);

        let Some(count) = self.book_deltas_counts.get_mut(&key) else {
            return BookDeltasUnsubscribeResult::NotSubscribed;
        };

        if *count > 1 {
            *count -= 1;
            return BookDeltasUnsubscribeResult::Decremented;
        }

        self.book_deltas_counts.shift_remove(&key);
        BookDeltasUnsubscribeResult::Removed
    }

    fn increment_book_depth_subscription(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
    ) {
        let key = (instrument_id, client_id, venue);
        *self.book_depth_counts.entry(key).or_insert(0) += 1;
    }

    fn decrement_book_depth_subscription(
        &mut self,
        instrument_id: InstrumentId,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
    ) -> BookDeltasUnsubscribeResult {
        let key = (instrument_id, client_id, venue);

        let Some(count) = self.book_depth_counts.get_mut(&key) else {
            return BookDeltasUnsubscribeResult::NotSubscribed;
        };

        if *count > 1 {
            *count -= 1;
            return BookDeltasUnsubscribeResult::Decremented;
        }

        self.book_depth_counts.shift_remove(&key);
        BookDeltasUnsubscribeResult::Removed
    }

    fn increment_book_snapshot_subscription(
        &mut self,
        cmd: &SubscribeBookSnapshots,
        parent: Option<(Ustr, InstrumentClass)>,
    ) -> bool {
        let instrument_id = cmd
            .single_instrument_id()
            .expect("instrument command has one member at this boundary");
        let key = (instrument_id, cmd.interval_ms);

        if let Some(count) = self.book_snapshot_counts.get_mut(&key) {
            *count += 1;
            return false;
        }

        self.book_snapshot_counts.insert(key, 1);

        let snapshot_infos = if let Some(snapshot_infos) = self.book_intervals.get(&cmd.interval_ms)
        {
            Rc::clone(snapshot_infos)
        } else {
            let snapshot_infos = Rc::new(RefCell::new(IndexMap::new()));
            self.book_intervals
                .insert(cmd.interval_ms, Rc::clone(&snapshot_infos));
            self.schedule_book_snapshotter(cmd.interval_ms, Rc::clone(&snapshot_infos));
            snapshot_infos
        };

        let topic = switchboard::get_book_snapshots_topic(instrument_id, cmd.interval_ms);

        let snap_info = BookSnapshotInfo {
            instrument_id,
            venue: instrument_id.venue,
            parent,
            topic,
            interval_ms: cmd.interval_ms,
        };

        snapshot_infos.borrow_mut().insert(instrument_id, snap_info);

        true
    }

    fn decrement_book_snapshot_subscription(
        &mut self,
        instrument_id: InstrumentId,
        interval_ms: NonZeroUsize,
    ) -> BookSnapshotUnsubscribeResult {
        let key = (instrument_id, interval_ms);

        let Some(count) = self.book_snapshot_counts.get_mut(&key) else {
            return BookSnapshotUnsubscribeResult::NotSubscribed;
        };

        if *count > 1 {
            *count -= 1;
            return BookSnapshotUnsubscribeResult::Decremented;
        }

        self.book_snapshot_counts.shift_remove(&key);

        let remove_interval = if let Some(snapshot_infos) = self.book_intervals.get(&interval_ms) {
            let mut snapshot_infos = snapshot_infos.borrow_mut();
            snapshot_infos.shift_remove(&instrument_id);
            snapshot_infos.is_empty()
        } else {
            false
        };

        if remove_interval {
            self.book_intervals.remove(&interval_ms);

            if let Some(snapshotter) = self.book_snapshotters.remove(&interval_ms) {
                let timer_name = snapshotter.timer_name;
                let mut clock = self.clock.borrow_mut();
                if clock.timer_exists(&timer_name) {
                    clock.cancel_timer(&timer_name);
                }
            }
        }

        BookSnapshotUnsubscribeResult::Removed
    }

    fn schedule_book_snapshotter(
        &mut self,
        interval_ms: NonZeroUsize,
        snapshot_infos: BookSnapshotInfos,
    ) {
        let interval_ms_u64 =
            u64::try_from(interval_ms.get()).expect("Snapshot interval exceeds u64");
        let interval_ns = DurationNanos::from_millis(interval_ms_u64);
        let now_ns = self.clock.borrow().timestamp_ns();
        let start_time_ns = now_ns
            .floor(interval_ns)
            .checked_add(interval_ns)
            .expect("Book snapshot timer start exceeds UnixNanos range");

        let snapshotter = Rc::new(BookSnapshotter::new(
            interval_ms,
            snapshot_infos,
            Rc::clone(&self.cache),
        ));
        let timer_name = snapshotter.timer_name;
        let snapshotter_callback = Rc::clone(&snapshotter);
        let callback_fn: Rc<dyn Fn(TimeEvent)> =
            Rc::new(move |event| snapshotter_callback.snapshot(event));
        let callback = TimeEventCallback::from(callback_fn);

        self.clock
            .borrow_mut()
            .set_timer_ns(
                &timer_name,
                interval_ns,
                Some(start_time_ns),
                None,
                Some(callback),
                None,
                None,
            )
            .expect(FAILED);

        self.book_snapshotters.insert(interval_ms, snapshotter);
    }

    // Skip cache writes that would regress a book a `BookUpdater` is maintaining.
    // Unmanaged subscriptions don't install a `BookUpdater`, so they don't gate writes.
    fn cache_is_owned_by_live_subscription(&self, instrument_id: &InstrumentId) -> bool {
        self.book_updaters.contains_key(instrument_id)
    }

    pub(super) fn handle_book_response(&self, book: &OrderBook) {
        if self.cache_is_owned_by_live_subscription(&book.instrument_id) {
            log::debug!(
                "Skipping cache write for order book {}: live subscription owns the book",
                book.instrument_id,
            );
            return;
        }

        log::debug!("Adding order book {} to cache", book.instrument_id);

        if let Err(e) = self
            .cache
            .as_ref()
            .borrow_mut()
            .add_order_book(book.clone())
        {
            log_error_on_cache_insert(&e);
        }
    }

    // Cuts the envelope's book deltas to the events they complete, then applies and publishes
    // those events. Returns whether the envelope still needs delivery.
    pub(super) fn handle_book_deltas_envelope(
        &mut self,
        envelope: &mut DataResponseEnvelope,
    ) -> bool {
        let request_id = *envelope.correlation_id();
        let completed = envelope.completed();
        let sub_correlation_id = envelope.sub_correlation_id();

        let Some(DataResponse::BookDeltas(resp)) = envelope.response_mut() else {
            return true;
        };

        if log_if_empty_response(&resp.data, &resp.instrument_id, &request_id) {
            return true;
        }

        let key = (request_id, resp.instrument_id);
        let mut events = self.request_book_events.remove(&key).unwrap_or_default();
        let held = events.open_len();
        let withheld = events.withheld.len();
        let batches = events.take_ready(resp, request_id, sub_correlation_id, completed);
        resp.data = if held == 0 && events.withheld.len() == withheld {
            resp.data.slice(0, resp.data.len() - events.open_len())
        } else {
            let deltas: Vec<OrderBookDelta> = batches
                .iter()
                .flat_map(|batch| batch.deltas.iter().copied())
                .collect();
            deltas.into()
        };

        // The request's next envelope may close the open event, and its completion reads the flag
        if events.seen_f_last || events.open.is_some() {
            self.request_book_events.insert(key, events);
        }

        if batches.is_empty() {
            return completed;
        }

        self.apply_book_deltas_to_cache(resp);

        let topic = switchboard::get_pipeline_book_deltas_topic(resp.instrument_id);
        for batch in &batches {
            msgbus::publish_deltas(topic, batch);
        }

        true
    }

    fn apply_book_deltas_to_cache(&self, resp: &BookDeltasResponse) {
        if self.cache_is_owned_by_live_subscription(&resp.instrument_id) {
            return;
        }

        let mut cache = self.cache.as_ref().borrow_mut();

        let Some(book) = cache.order_book_mut(&resp.instrument_id) else {
            log::debug!(
                "Skipping cache write for {} historical deltas on {}: no cache book yet",
                resp.data.len(),
                resp.instrument_id,
            );
            return;
        };

        for delta in resp.data.iter() {
            if let Err(e) = book.apply_delta(delta) {
                log::error!("Failed to apply historical delta to cache: {e}");
            }
        }
    }

    // Returns a failure reason when a source that sets `F_LAST` left an event open at a snapshot
    // or at the end, which stays undelivered. A source that sets no `F_LAST` has its open event
    // delivered in its own envelope.
    pub(super) fn complete_request_book_events(&mut self, request_id: &UUID4) -> Option<String> {
        let mut completed: Vec<(InstrumentId, RequestBookEvents)> = self
            .request_book_events
            .extract_if(|(id, _), _| id == request_id)
            .map(|((_, instrument_id), events)| (instrument_id, events))
            .collect();
        completed.sort_by_key(|(instrument_id, _)| *instrument_id);

        let mut interrupted = Vec::new();
        let mut unterminated = Vec::new();

        for (instrument_id, events) in completed {
            for pending in &events.withheld {
                interrupted.push(format!("{instrument_id} ({pending})"));
            }

            let Some(open) = events.open else {
                continue;
            };

            if events.seen_f_last {
                let pending = pending_details(&open.deltas);
                unterminated.push(format!("{instrument_id} ({pending})"));
                continue;
            }

            log::warn!(
                "Publishing open book event for {instrument_id} with {} deltas without F_LAST, completed request={request_id}",
                open.deltas.len(),
            );

            let batch = OrderBookDeltas::new(instrument_id, open.deltas);

            let response = BookDeltasResponse {
                data: batch.deltas.clone().into(),
                ..open.response
            };

            self.apply_book_deltas_to_cache(&response);

            let topic = switchboard::get_pipeline_book_deltas_topic(instrument_id);
            msgbus::publish_deltas(topic, &batch);

            let response = DataResponse::BookDeltas(response);
            let envelope = DataResponseEnvelope::new(response, false, open.sub_correlation_id)
                .with_correlation_id(*request_id);
            msgbus::send_response_envelope(&envelope);
        }

        let mut reasons = Vec::new();

        if !interrupted.is_empty() {
            let details = interrupted.join(", ");
            reasons.push(format!(
                "Order book deltas reach a snapshot without an `F_LAST` delta for {details}"
            ));
        }

        if !unterminated.is_empty() {
            let details = unterminated.join(", ");
            reasons.push(format!(
                "Order book deltas end without an `F_LAST` delta for {details}"
            ));
        }

        if reasons.is_empty() {
            return None;
        }

        Some(reasons.join("; "))
    }

    pub(super) fn handle_book_depth_response(&self, resp: &BookDepthResponse) {
        let topic = switchboard::get_pipeline_book_depth_topic(resp.instrument_id);
        for depth in resp.data.iter() {
            msgbus::publish_depth(topic, depth);
        }
    }

    fn setup_book_updater(
        &mut self,
        target_ids: &[InstrumentId],
        book_type: BookType,
        depth: bool,
    ) -> anyhow::Result<()> {
        {
            let mut cache = self.cache.borrow_mut();
            for target_id in target_ids {
                if cache
                    .order_book(target_id)
                    .is_none_or(|book| book.book_type != book_type)
                {
                    cache.add_order_book(OrderBook::new(*target_id, book_type))?;
                }
            }
        }

        for target_id in target_ids {
            let updater = Rc::clone(self.book_updaters.entry(*target_id).or_insert_with(|| {
                Rc::new(BookUpdater::new(
                    target_id,
                    Rc::clone(&self.cache),
                    self.config.emit_quotes_from_book,
                ))
            }));

            if depth {
                msgbus::subscribe_book_depth(
                    switchboard::get_book_depth_topic(*target_id).into(),
                    TypedHandler::new(updater),
                    Some(self.msgbus_priority),
                );
            } else {
                msgbus::subscribe_book_deltas(
                    switchboard::get_book_deltas_topic(*target_id).into(),
                    TypedHandler::new(updater),
                    Some(self.msgbus_priority),
                );
            }
        }

        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct RequestBookEvents {
    open: Option<OpenBookEvent>,
    seen_f_last: bool,
    withheld: Vec<String>,
}

// `response` and `sub_correlation_id` rebuild the envelope the held deltas arrived in
#[derive(Debug)]
struct OpenBookEvent {
    deltas: Vec<OrderBookDelta>,
    response: BookDeltasResponse,
    sub_correlation_id: Option<UUID4>,
}

impl RequestBookEvents {
    fn open_len(&self) -> usize {
        self.open.as_ref().map_or(0, |event| event.deltas.len())
    }

    // Returns the events `resp` completes, led by the deltas held from the request's earlier
    // envelopes, and holds the open remainder for its next envelope
    fn take_ready(
        &mut self,
        resp: &BookDeltasResponse,
        request_id: UUID4,
        sub_correlation_id: Option<UUID4>,
        completed: bool,
    ) -> Vec<OrderBookDeltas> {
        let instrument_id = resp.instrument_id;
        let mut open = self.open.take().map_or_default(|event| event.deltas);
        let mut batches = Vec::new();

        // Group deltas by `F_LAST` so each published batch preserves the original event
        // boundary and metadata (timestamps and sequence from the closing delta), matching
        // the live `handle_delta` buffering semantic.
        for delta in resp.data.iter() {
            let starts_snapshot =
                delta.action == BookAction::Clear && RecordFlag::F_SNAPSHOT.matches(delta.flags);

            if starts_snapshot && !open.is_empty() {
                let deltas = std::mem::take(&mut open);
                batches.extend(self.end_before_snapshot(instrument_id, deltas, request_id));
            }

            open.push(*delta);
            if RecordFlag::F_LAST.matches(delta.flags) {
                // A snapshot or book clear sets `F_LAST` even when the source marks no other event
                self.seen_f_last |= !RecordFlag::F_SNAPSHOT.matches(delta.flags)
                    && delta.action != BookAction::Clear;

                let batch = OrderBookDeltas::new(instrument_id, std::mem::take(&mut open));
                batches.push(batch);
            }
        }

        // A source that sets no `F_LAST` closes no event, so its deltas go out at the limit and
        // with the request's final payload
        let releases = completed || open.len() >= REQUEST_BOOK_EVENT_OPEN_LIMIT;
        if !self.seen_f_last && !open.is_empty() && releases {
            log::warn!(
                "Publishing open book event for {instrument_id} with {} deltas without F_LAST, request={request_id}",
                open.len(),
            );

            let batch = OrderBookDeltas::new(instrument_id, std::mem::take(&mut open));
            batches.push(batch);
        }

        if !open.is_empty() {
            let response = BookDeltasResponse {
                data: Vec::new().into(),
                ..resp.clone()
            };

            self.open = Some(OpenBookEvent {
                deltas: open,
                response,
                sub_correlation_id,
            });
        }

        batches
    }

    // A snapshot starts a new event, so the event open before it can no longer close. A source
    // that sets `F_LAST` has it withheld, and any other source has it released as its own event.
    fn end_before_snapshot(
        &mut self,
        instrument_id: InstrumentId,
        deltas: Vec<OrderBookDelta>,
        request_id: UUID4,
    ) -> Option<OrderBookDeltas> {
        if self.seen_f_last {
            log::warn!(
                "Withholding open book event for {instrument_id} with {} deltas before a snapshot, request={request_id}",
                deltas.len(),
            );

            let pending = pending_details(&deltas);
            self.withheld.push(pending);
            return None;
        }

        log::warn!(
            "Publishing open book event for {instrument_id} with {} deltas before a snapshot, request={request_id}",
            deltas.len(),
        );

        Some(OrderBookDeltas::new(instrument_id, deltas))
    }
}

fn pending_details(deltas: &[OrderBookDelta]) -> String {
    format!(
        "{} pending, ts_init {} to {}",
        deltas.len(),
        deltas[0].ts_init,
        deltas[deltas.len() - 1].ts_init,
    )
}

#[derive(Debug, Default)]
pub(super) struct BookSubscription {
    pub(super) owners: Vec<Rc<BookSubscriptionOwner>>,
}

#[derive(Debug)]
pub(super) struct BookSubscriptionOwner {
    pub(super) command: SubscribeCommand,
    pub(super) client_id: Option<ClientId>,
    pub(super) targets: Vec<InstrumentId>,
}

impl BookSubscriptionOwner {
    pub(super) fn managed(&self) -> bool {
        match &self.command {
            SubscribeCommand::BookDeltas(cmd) => cmd.managed,
            SubscribeCommand::BookDepth(cmd) => cmd.managed,
            SubscribeCommand::BookSnapshots(_) => true,
            _ => unreachable!("only book subscriptions are retained"),
        }
    }

    pub(super) fn is_depth(&self) -> bool {
        matches!(self.command, SubscribeCommand::BookDepth(_))
    }

    pub(super) fn config(&self) -> (BookType, Option<NonZeroUsize>) {
        match &self.command {
            SubscribeCommand::BookDeltas(cmd) => (cmd.book_type, cmd.depth),
            SubscribeCommand::BookDepth(cmd) => (cmd.book_type, cmd.depth),
            SubscribeCommand::BookSnapshots(cmd) => (cmd.book_type, cmd.depth),
            _ => unreachable!("only book subscriptions are retained"),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct BookSnapshotSource {
    pub(super) command: SubscribeBookSnapshots,
    pub(super) client_command: SubscribeCommand,
}

/// Contains information for creating snapshots of specific order books.
#[derive(Clone, Debug)]
pub struct BookSnapshotInfo {
    pub instrument_id: InstrumentId,
    pub venue: Venue,
    /// Parent expansion components `(root, class)` when this snapshot subscription
    /// targets a parent symbol. `None` for concrete (exact-instrument) subscriptions.
    pub parent: Option<(Ustr, InstrumentClass)>,
    pub topic: MStr<Topic>,
    pub interval_ms: NonZeroUsize,
}

/// Reference-counted map of per-instrument book snapshot descriptors.
///
/// Shared between the engine (which populates it on subscribe) and the
/// [`BookSnapshotter`] timer callback (which iterates it on each tick).
pub(crate) type BookSnapshotInfos = Rc<RefCell<IndexMap<InstrumentId, BookSnapshotInfo>>>;

/// Reference count key for a book snapshot subscription.
pub(crate) type BookSnapshotKey = (InstrumentId, NonZeroUsize);

/// Outcome of decrementing a book snapshot subscription.
pub(crate) enum BookSnapshotUnsubscribeResult {
    /// No matching subscription was found.
    NotSubscribed,
    /// The reference count was decremented but other consumers remain.
    Decremented,
    /// The last consumer was removed; tear down associated state.
    Removed,
}

/// Reference count key for a book deltas subscription.
pub(crate) type BookDeltasKey = (InstrumentId, Option<ClientId>, Option<Venue>);

/// Outcome of decrementing a book deltas subscription.
pub(crate) enum BookDeltasUnsubscribeResult {
    /// No matching subscription was found.
    NotSubscribed,
    /// The reference count was decremented but other consumers remain.
    Decremented,
    /// The last consumer was removed; tear down associated state.
    Removed,
}

/// Handles order book updates and delta processing for a specific instrument.
///
/// The `BookUpdater` processes incoming order book deltas and maintains
/// the current state of an order book. It can handle both incremental
/// updates and full snapshots for the instrument it's assigned to.
/// When `emit_quotes_from_book` is enabled, derived quotes use the book's last
/// event time for `ts_event` and the incoming update's `ts_init`.
#[derive(Debug)]
pub struct BookUpdater {
    pub id: Ustr,
    pub instrument_id: InstrumentId,
    pub cache: Rc<RefCell<Cache>>,
    pub emit_quotes_from_book: bool,
}

impl BookUpdater {
    /// Creates a new [`BookUpdater`] instance.
    pub fn new(
        instrument_id: &InstrumentId,
        cache: Rc<RefCell<Cache>>,
        emit_quotes_from_book: bool,
    ) -> Self {
        Self {
            id: Ustr::from(&format!("{}-{}", stringify!(BookUpdater), instrument_id)),
            instrument_id: *instrument_id,
            cache,
            emit_quotes_from_book,
        }
    }

    fn quote_size_precision(&self, cache: &Cache) -> Option<u8> {
        if self.emit_quotes_from_book {
            cache
                .instrument(&self.instrument_id)
                .map(Instrument::size_precision)
        } else {
            None
        }
    }
}

impl Handler<OrderBookDeltas> for BookUpdater {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, deltas: &OrderBookDeltas) {
        let mut emit: Option<QuoteTick> = None;
        {
            let mut cache = self.cache.borrow_mut();
            let size_precision = self.quote_size_precision(&cache);

            if let Some(book) = cache.order_book_mut(&deltas.instrument_id) {
                if let Err(e) = book.apply_deltas(deltas) {
                    log::error!("Failed to apply deltas: {e}");
                    return;
                }

                if self.emit_quotes_from_book {
                    emit = derive_quote_from_book(book, deltas.ts_init, size_precision);
                }
            }
        }

        if let Some(quote) = emit {
            publish_quote_if_changed(&self.cache, quote);
        }
    }
}

impl Handler<OrderBookDepth> for BookUpdater {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, depth: &OrderBookDepth) {
        let mut emit: Option<QuoteTick> = None;
        {
            let mut cache = self.cache.borrow_mut();
            let size_precision = self.quote_size_precision(&cache);

            if let Some(book) = cache.order_book_mut(&depth.instrument_id) {
                if let Err(e) = book.apply_depth(depth) {
                    log::error!("Failed to apply depth: {e}");
                    return;
                }

                if self.emit_quotes_from_book {
                    emit = derive_quote_from_book(book, depth.ts_init, size_precision);
                }
            }
        }

        if let Some(quote) = emit {
            publish_quote_if_changed(&self.cache, quote);
        }
    }
}

fn derive_quote_from_book(
    book: &OrderBook,
    ts_init: UnixNanos,
    size_precision: Option<u8>,
) -> Option<QuoteTick> {
    let mut bid_price = book.best_bid_price()?;
    let mut ask_price = book.best_ask_price()?;
    if bid_price.precision != ask_price.precision {
        let precision = bid_price.precision.max(ask_price.precision);
        let lower = if bid_price.precision < ask_price.precision {
            &mut bid_price
        } else {
            &mut ask_price
        };

        let shift = precision.max(FIXED_PRECISION) - lower.precision.max(FIXED_PRECISION);
        let raw = lower
            .raw()
            .checked_mul(PriceRaw::checked_pow(10, u32::from(shift))?)?;
        *lower = Price::from_raw_checked(raw, precision).ok()?;
    }

    let (bid_size, ask_size) = book.best_sizes(size_precision)?;
    if bid_size.is_zero() || ask_size.is_zero() {
        return None;
    }

    Some(QuoteTick::new(
        book.instrument_id,
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        book.ts_last,
        ts_init,
    ))
}

/// Publishes the derived `QuoteTick` if top-of-book changed.
///
/// Writes to cache and republishes only when bid/ask price or size differs
/// from the cached quote.
pub(crate) fn publish_quote_if_changed(cache: &Rc<RefCell<Cache>>, quote: QuoteTick) {
    let publish = {
        let cache_ref = cache.borrow();
        match cache_ref.quote(&quote.instrument_id) {
            None => true,
            Some(last) => {
                last.bid_price != quote.bid_price
                    || last.ask_price != quote.ask_price
                    || last.bid_size != quote.bid_size
                    || last.ask_size != quote.ask_size
            }
        }
    };

    if !publish {
        return;
    }

    if let Err(e) = cache.borrow_mut().add_quote(quote) {
        log::error!("Error on cache insert: {e}");
    }

    let topic = switchboard::get_quotes_topic(quote.instrument_id);
    msgbus::publish_quote(topic, &quote);
}

/// Creates periodic snapshots of order books at configured intervals.
///
/// The `BookSnapshotter` generates order book snapshots on timer events,
/// publishing them as market data. This is useful for providing periodic
/// full order book state updates in addition to incremental delta updates.
#[derive(Debug)]
pub struct BookSnapshotter {
    pub timer_name: Ustr,
    pub interval_ms: NonZeroUsize,
    pub snapshot_infos: Rc<RefCell<IndexMap<InstrumentId, BookSnapshotInfo>>>,
    pub cache: Rc<RefCell<Cache>>,
}

impl BookSnapshotter {
    /// Creates a new [`BookSnapshotter`] instance.
    pub fn new(
        interval_ms: NonZeroUsize,
        snapshot_infos: Rc<RefCell<IndexMap<InstrumentId, BookSnapshotInfo>>>,
        cache: Rc<RefCell<Cache>>,
    ) -> Self {
        let timer_name = format!("OrderBookSnapshots|{interval_ms}");

        Self {
            timer_name: Ustr::from(&timer_name),
            interval_ms,
            snapshot_infos,
            cache,
        }
    }

    /// Publishes a snapshot for each subscribed book.
    ///
    /// Books are cloned out of the cache inside a scoped borrow before publishing,
    /// so subscribers can mutably borrow the cache (e.g. a strategy submitting an
    /// order from `on_book`).
    pub fn snapshot(&self, _event: TimeEvent) {
        let snapshot_infos: Vec<BookSnapshotInfo> =
            self.snapshot_infos.borrow().values().cloned().collect();

        log::debug!(
            "BookSnapshotter.snapshot called for {} subscriptions at {}ms",
            snapshot_infos.len(),
            self.interval_ms,
        );

        let books: Vec<(MStr<Topic>, OrderBook)> = {
            let cache = self.cache.borrow();
            let mut books = Vec::new();

            for snap_info in &snapshot_infos {
                self.collect_snapshot(snap_info, &cache, &mut books);
            }

            books
        };

        for (topic, book) in books {
            msgbus::publish_book(topic, &book);
        }
    }

    fn collect_snapshot(
        &self,
        snap_info: &BookSnapshotInfo,
        cache: &Cache,
        books: &mut Vec<(MStr<Topic>, OrderBook)>,
    ) {
        if let Some((root, class)) = snap_info.parent {
            let topic = snap_info.topic;
            for instrument in cache.instruments_by_parent(&snap_info.venue, &root, class) {
                self.collect_order_book(&instrument.id(), topic, cache, books);
            }
        } else {
            self.collect_order_book(&snap_info.instrument_id, snap_info.topic, cache, books);
        }
    }

    fn collect_order_book(
        &self,
        instrument_id: &InstrumentId,
        topic: MStr<Topic>,
        cache: &Cache,
        books: &mut Vec<(MStr<Topic>, OrderBook)>,
    ) {
        let book = match cache.try_order_book(instrument_id) {
            Ok(book) => book,
            Err(e) => {
                log::error!("Cannot publish OrderBook snapshot: {e}");
                return;
            }
        };

        if book.update_count == 0 {
            log::debug!("OrderBook not yet updated for snapshot: {instrument_id}");
            return;
        }
        log::debug!(
            "Publishing OrderBook snapshot for {instrument_id} (update_count={})",
            book.update_count
        );

        books.push((topic, book.clone()));
    }
}

// Resolves parent expansion components for a book subscription command.
//
// Returns Ok(Some((root, class))) when params carries PARAMS_IS_PARENT=true and
// the instrument_id parses as a recognized <root>.<class> shape; Ok(None) for
// concrete (non-parent) subscriptions; Err when the caller asserts a parent
// subscription but the id cannot be parsed, so subscribe entries can reject up
// front before touching state.
fn resolve_parent_components(
    instrument_id: &InstrumentId,
    params: Option<&Params>,
) -> anyhow::Result<Option<(Ustr, InstrumentClass)>> {
    if !is_parent_subscription(params) {
        return Ok(None);
    }

    let Some((root, class)) = instrument_id.parse_parent_components() else {
        anyhow::bail!(
            "Cannot expand parent subscription for {instrument_id}: \
             symbol does not parse as `<root>.<class>` with a recognized class suffix"
        );
    };

    Ok(Some((Ustr::from(root), class)))
}

#[cfg(test)]
mod tests {
    use nautilus_common::msgbus::TypedHandler;
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        data::BookOrder,
        enums::{BookType, OrderSide},
        types::Quantity,
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("100.00", "101.0", "100.00", "101.00")]
    #[case("100", "101.25", "100.00", "101.25")]
    #[cfg_attr(
        feature = "defi",
        case(
            "100.00000000000000001",
            "101.000000000000000002",
            "100.000000000000000010",
            "101.000000000000000002"
        )
    )]
    fn book_updater_aligns_l1_depth_prices(
        #[case] bid: &str,
        #[case] ask: &str,
        #[case] expected_bid: &str,
        #[case] expected_ask: &str,
    ) {
        let id = InstrumentId::from("AAPL.XNAS");
        let mut cache = Cache::default();
        cache
            .add_order_book(OrderBook::new(id, BookType::L1_MBP))
            .unwrap();
        let cache = Rc::new(RefCell::new(cache));
        let updater = BookUpdater::new(&id, Rc::clone(&cache), true);

        let depth = OrderBookDepth::new(
            id,
            [BookOrder::new(
                OrderSide::Buy,
                Price::from(bid),
                Quantity::from(2),
                1,
            )],
            [
                BookOrder::new(OrderSide::Sell, Price::from(ask), Quantity::from(3), 2),
                BookOrder::new(OrderSide::Sell, Price::from("102.00"), Quantity::from(4), 3),
            ],
            [1],
            [1, 1],
            0,
            5,
            6.into(),
            7.into(),
        );

        updater.handle(&depth);
        let quote = *cache.borrow().quote(&id).unwrap();
        assert_eq!(quote.bid_price.to_string(), expected_bid);
        assert_eq!(quote.ask_price.to_string(), expected_ask);
        assert_eq!(
            (quote.bid_size, quote.ask_size),
            (Quantity::from(2), Quantity::from(3))
        );
        assert_eq!(quote.instrument_id, id);
        assert_eq!((quote.ts_event, quote.ts_init), (6.into(), 7.into()));
    }

    #[rstest]
    #[case(None, "3.5", "7.25", "5.50", "7.25")]
    #[cfg_attr(
        feature = "defi",
        case(
            Some(0),
            "3.000000000000000001",
            "7",
            "5.000000000000000001",
            "7.000000000000000000"
        )
    )]
    #[cfg_attr(
        feature = "defi",
        case(
            None,
            "3.000000000000000000",
            "400000000000",
            "5.00000000000000000",
            "400000000000.00000000000000000"
        )
    )]
    fn derive_quote_from_book_aligns_l3_sizes(
        #[case] size_precision: Option<u8>,
        #[case] second_bid: &str,
        #[case] ask: &str,
        #[case] expected_bid: &str,
        #[case] expected_ask: &str,
    ) {
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let mut book = OrderBook::new(instrument_id, BookType::L3_MBO);
        for (id, side, price, size) in [
            (1, OrderSide::Buy, "100", "2"),
            (2, OrderSide::Buy, "100", second_bid),
            (3, OrderSide::Sell, "101", ask),
        ] {
            book.add(
                BookOrder::new(side, Price::from(price), Quantity::from(size), id),
                0,
                id,
                id.into(),
            );
        }

        let quote = derive_quote_from_book(&book, 4.into(), size_precision).unwrap();
        assert_eq!(quote.bid_size.to_string(), expected_bid);
        assert_eq!(quote.ask_size.to_string(), expected_ask);
    }

    #[rstest]
    #[case("BID", "100.00", "3")]
    #[case("ASK", "102.00", "7")]
    #[case("MID", "101.000", "5.0")]
    fn book_updater_preserves_bar_size_precision(
        #[case] price_type: &str,
        #[case] price: &str,
        #[case] volume: &str,
        #[values(true, false)] split_bid: bool,
    ) {
        use nautilus_model::{
            data::BarType,
            instruments::{InstrumentAny, stubs::equity_aapl},
            types::fixed::check_fixed_precision,
        };

        use crate::aggregation::{BarAggregator, TickBarAggregator};

        let instrument = equity_aapl();
        let id = instrument.id();
        let bar_type = BarType::from(format!("{id}-2-TICK-{price_type}-INTERNAL").as_str());

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            |_| {},
        );

        let mut cache = Cache::default();
        cache
            .add_instrument(InstrumentAny::Equity(instrument))
            .unwrap();
        cache
            .add_order_book(OrderBook::new(id, BookType::L3_MBO))
            .unwrap();
        let cache = Rc::new(RefCell::new(cache));
        let updater = BookUpdater::new(&id, Rc::clone(&cache), true);

        let precision = if check_fixed_precision(18).is_ok() {
            18
        } else {
            0
        };

        let size = |value: i32| Quantity::from_decimal_dp(value.into(), precision).unwrap();

        let orders = if split_bid {
            vec![
                (1, OrderSide::Buy, "100.00", Quantity::from(2)),
                (2, OrderSide::Sell, "102.00", Quantity::from(7)),
                (3, OrderSide::Buy, "100.00", size(1)),
            ]
        } else {
            vec![
                (1, OrderSide::Buy, "100.00", size(3)),
                (2, OrderSide::Sell, "102.00", size(7)),
            ]
        };

        let deltas = orders
            .into_iter()
            .map(|(seq, side, price, size)| {
                OrderBookDelta::new(
                    id,
                    BookAction::Add,
                    BookOrder::new(side, Price::from(price), size, seq),
                    0,
                    seq,
                    seq.into(),
                    seq.into(),
                )
            })
            .collect();

        updater.handle(&OrderBookDeltas::new(id, deltas));
        let quote = *cache.borrow().quote(&id).unwrap();
        aggregator.handle_quote(quote);

        let bar = aggregator.bar_forming().unwrap();
        assert_eq!(quote.bid_size.precision, 0);
        assert_eq!(quote.ask_size.precision, 0);
        assert_eq!(bar.close.to_string(), price);
        assert_eq!(bar.volume.to_string(), volume);
    }

    #[rstest]
    fn snapshot_skips_missing_order_book() {
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let interval_ms = NonZeroUsize::new(100).unwrap();
        let topic = switchboard::get_book_snapshots_topic(instrument_id, interval_ms);
        let snapshot_infos = Rc::new(RefCell::new(IndexMap::new()));

        snapshot_infos.borrow_mut().insert(
            instrument_id,
            BookSnapshotInfo {
                instrument_id,
                venue: Venue::new("SIM"),
                parent: None,
                topic,
                interval_ms,
            },
        );

        let snapshotter = BookSnapshotter::new(
            interval_ms,
            snapshot_infos,
            Rc::new(RefCell::new(Cache::default())),
        );
        let event = TimeEvent::new(
            Ustr::from("TEST"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        snapshotter.snapshot(event);
    }

    #[rstest]
    fn snapshot_allows_subscriber_to_mutably_borrow_cache() {
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let interval_ms = NonZeroUsize::new(100).unwrap();
        let topic = switchboard::get_book_snapshots_topic(instrument_id, interval_ms);
        let snapshot_infos = Rc::new(RefCell::new(IndexMap::new()));

        snapshot_infos.borrow_mut().insert(
            instrument_id,
            BookSnapshotInfo {
                instrument_id,
                venue: Venue::new("SIM"),
                parent: None,
                topic,
                interval_ms,
            },
        );

        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
        book.add(
            BookOrder::new(OrderSide::Buy, Price::from("100.00"), Quantity::from(10), 0),
            0,
            1,
            UnixNanos::default(),
        );
        cache.borrow_mut().add_order_book(book).unwrap();

        let received = Rc::new(RefCell::new(Vec::new()));
        let handler = CacheWritingBookHandler {
            id: Ustr::from("CacheWritingBookHandler"),
            cache: Rc::clone(&cache),
            received: Rc::clone(&received),
        };
        msgbus::subscribe_book_snapshots(topic.into(), TypedHandler::new(handler), None);

        let snapshotter = BookSnapshotter::new(interval_ms, snapshot_infos, cache);
        let event = TimeEvent::new(
            Ustr::from("TEST"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        snapshotter.snapshot(event);

        let received = received.borrow();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].instrument_id, instrument_id);
        assert_eq!(received[0].best_bid_price(), Some(Price::from("100.00")));
    }

    #[rstest]
    fn snapshot_skips_book_with_no_updates() {
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let interval_ms = NonZeroUsize::new(100).unwrap();
        let topic = switchboard::get_book_snapshots_topic(instrument_id, interval_ms);
        let snapshot_infos = Rc::new(RefCell::new(IndexMap::new()));

        snapshot_infos.borrow_mut().insert(
            instrument_id,
            BookSnapshotInfo {
                instrument_id,
                venue: Venue::new("SIM"),
                parent: None,
                topic,
                interval_ms,
            },
        );

        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_order_book(OrderBook::new(instrument_id, BookType::L2_MBP))
            .unwrap();

        let received = Rc::new(RefCell::new(Vec::new()));
        let handler = CacheWritingBookHandler {
            id: Ustr::from("CacheWritingBookHandler-NoUpdates"),
            cache: Rc::clone(&cache),
            received: Rc::clone(&received),
        };
        msgbus::subscribe_book_snapshots(topic.into(), TypedHandler::new(handler), None);

        let snapshotter = BookSnapshotter::new(interval_ms, snapshot_infos, cache);
        let event = TimeEvent::new(
            Ustr::from("TEST"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        snapshotter.snapshot(event);

        assert!(received.borrow().is_empty());
    }

    struct CacheWritingBookHandler {
        id: Ustr,
        cache: Rc<RefCell<Cache>>,
        received: Rc<RefCell<Vec<OrderBook>>>,
    }

    impl Handler<OrderBook> for CacheWritingBookHandler {
        fn id(&self) -> Ustr {
            self.id
        }

        fn handle(&self, book: &OrderBook) {
            // Mirrors a strategy writing to the cache from `on_book`
            let mut cache = self.cache.borrow_mut();
            let _ = cache.order_book_mut(&book.instrument_id);
            self.received.borrow_mut().push(book.clone());
        }
    }
}
