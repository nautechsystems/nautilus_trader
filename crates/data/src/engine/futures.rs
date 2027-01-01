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

use nautilus_common::{
    clock::VirtualClock, messages::data::ensure_valid_quote_bar_params, timer::TimeEventHandler,
};

use super::{
    BAR_AGGREGATOR_PRIORITY, BarAggregatorSubscription, BarBarHandler, BarQuoteHandler,
    BarTradeHandler, BarType, BarsResponse, ClientId, Context, ContinuousFutureRequest,
    ContinuousFutureRequestState, ContinuousFutureSegment, ContinuousFutureSource, DataCommand,
    DataEngine, DataResponse, DataResponseEnvelope, Debug, InstrumentAny, InstrumentId, Params, Rc,
    RefCell, RequestBars, RequestCommand, RequestQuotes, RequestTrades, SubscribeBars,
    SubscribeCommand, SubscribeQuotes, SubscribeTrades, TimeBarAggregator, TimeEvent,
    TimeEventCallback, TypedHandler, UUID4, UnixNanos, UnsubscribeBars, Venue, WeakCell,
    bar_aggregator_key, continuous_future_request_from_bars,
    continuous_future_subscription_from_bars, log_error_on_cache_insert, msgbus,
    responses::{parent_response_params, response_data_count},
    switchboard,
};

const INITIAL_ROLL_TIMER_PREFIX: &str = "continuous-future-start:";

impl DataEngine {
    pub(super) fn execute_continuous_future_request(
        &mut self,
        req: RequestCommand,
    ) -> anyhow::Result<()> {
        let RequestCommand::Bars(parent) = req else {
            anyhow::bail!("Continuous future requests require `RequestBars`");
        };

        let request_id = parent.request_id;

        let Some(continuous_request) = continuous_future_request_from_bars(&parent)? else {
            return Ok(());
        };

        self.ensure_continuous_future_target_instrument(&continuous_request);
        self.prepare_request_bar_aggregators_from_state(
            request_id,
            &continuous_request.request_bar_aggregation,
        )?;

        let response_client_id = match self.resolve_request_client_id(
            parent.client_id.as_ref(),
            Some(&continuous_request.primary_bar_type.instrument_id().venue),
        ) {
            Ok(client_id) => client_id,
            Err(e) => {
                self.cleanup_request_bar_aggregators(&request_id);
                return Err(e);
            }
        };

        let (cursor_ns, end_ns) = match self.bound_continuous_future_dates(&parent) {
            Ok(bounds) => bounds,
            Err(e) => {
                self.cleanup_request_bar_aggregators(&request_id);
                return Err(e);
            }
        };

        self.continuous_future_requests.insert(
            request_id,
            ContinuousFutureRequestState {
                parent,
                request: continuous_request,
                start_ns: cursor_ns,
                cursor_ns,
                end_ns,
                response_client_id,
                data_count: 0,
            },
        );

        if let Err(e) = self.dispatch_next_continuous_future_segment(request_id) {
            self.continuous_future_requests.remove(&request_id);
            self.cleanup_request_bar_aggregators(&request_id);
            return Err(e);
        }

        Ok(())
    }

    fn resolve_request_client_id(
        &mut self,
        client_id: Option<&ClientId>,
        venue: Option<&Venue>,
    ) -> anyhow::Result<ClientId> {
        self.get_client(client_id, venue)
            .map(|client| client.client_id())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot handle request: no client found for {client_id:?} {venue:?}"
                )
            })
    }

    fn bound_continuous_future_dates(
        &self,
        request: &RequestBars,
    ) -> anyhow::Result<(UnixNanos, UnixNanos)> {
        let now = self.clock.borrow().timestamp_ns();
        let start = request
            .start
            .map(datetime_to_unix_nanos)
            .transpose()?
            .unwrap_or_default();
        let end = request
            .end
            .map(datetime_to_unix_nanos)
            .transpose()?
            .unwrap_or(now);

        Ok((start.min(now), end.min(now)))
    }

    fn ensure_continuous_future_target_instrument(&self, request: &ContinuousFutureRequest) {
        let target_id = request.primary_bar_type.instrument_id();
        if self.cache.borrow().instrument(&target_id).is_some() {
            return;
        }

        let segment_id = request.first_segment_instrument_id();
        let segment_instrument = self.cache.borrow().instrument(&segment_id).cloned();

        let Some(segment_instrument) = segment_instrument else {
            log::warn!(
                "Cannot synthesize continuous future instrument {target_id}: first segment {segment_id} not in cache"
            );
            return;
        };

        let InstrumentAny::FuturesContract(mut target) = segment_instrument else {
            log::warn!(
                "Cannot synthesize continuous future instrument {target_id}: segment {segment_id} is not a FuturesContract",
            );
            return;
        };

        target.id = target_id;
        target.raw_symbol = target_id.symbol;
        target.activation_ns = UnixNanos::default();
        target.expiration_ns = UnixNanos::default();

        if let Err(e) = self
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(target))
        {
            log_error_on_cache_insert(&e);
        }
    }

    fn dispatch_next_continuous_future_segment(&mut self, request_id: UUID4) -> anyhow::Result<()> {
        let Some(state) = self.continuous_future_requests.get(&request_id) else {
            anyhow::bail!("No active continuous future request for {request_id}");
        };

        let Some(segment) = state
            .request
            .next_segment(state.cursor_ns.as_u64(), state.end_ns.as_u64())
        else {
            self.emit_empty_continuous_future_response(request_id);
            return Ok(());
        };

        self.apply_continuous_future_adjustment(request_id, &state.request, segment.index)?;
        let source = state.request.source_for_segment(segment.instrument_id);
        let child = self.build_continuous_future_child_request(request_id, state, segment, source);

        if let Some(active) = self.continuous_future_requests.get_mut(&request_id) {
            active.cursor_ns = UnixNanos::from(segment.end_ns.saturating_add(1));
        }

        let child_id = *child.request_id();
        self.continuous_future_child_requests
            .insert(child_id, (request_id, source));
        if let Err(e) = self.execute_request_inner(child) {
            self.inflight_requests.remove(&child_id);
            self.continuous_future_child_requests.remove(&child_id);
            return Err(e);
        }

        Ok(())
    }

    fn apply_continuous_future_adjustment(
        &self,
        request_id: UUID4,
        request: &ContinuousFutureRequest,
        segment_index: usize,
    ) -> anyhow::Result<()> {
        let adjustment = request.adjustment_for_segment(segment_index);
        let key = bar_aggregator_key(request.primary_bar_type, Some(request_id));

        let aggregator = self.bar_aggregators.get(&key).ok_or_else(|| {
            anyhow::anyhow!("No aggregator for continuous future request {request_id}")
        })?;

        aggregator
            .borrow_mut()
            .set_adjustment(adjustment, request.adjustment_mode);

        Ok(())
    }

    fn build_continuous_future_child_request(
        &self,
        request_id: UUID4,
        state: &ContinuousFutureRequestState,
        segment: ContinuousFutureSegment,
        source: ContinuousFutureSource,
    ) -> RequestCommand {
        let start = Some(UnixNanos::from(segment.start_ns).to_datetime_utc());
        let end = Some(UnixNanos::from(segment.end_ns).to_datetime_utc());
        let child_params = Some(
            state
                .request
                .child_params(state.parent.params.as_ref(), request_id),
        );
        let child_request_id = UUID4::new();
        let ts_init = self.clock.borrow().timestamp_ns();

        match source {
            ContinuousFutureSource::Bars(bar_type) => RequestCommand::Bars(RequestBars::new(
                bar_type,
                start,
                end,
                state.parent.limit,
                state.parent.client_id,
                child_request_id,
                ts_init,
                child_params,
            )),
            ContinuousFutureSource::Trades => RequestCommand::Trades(RequestTrades::new(
                segment.instrument_id,
                start,
                end,
                state.parent.limit,
                state.parent.client_id,
                child_request_id,
                ts_init,
                child_params,
            )),
            ContinuousFutureSource::Quotes => RequestCommand::Quotes(RequestQuotes::new(
                segment.instrument_id,
                start,
                end,
                state.parent.limit,
                state.parent.client_id,
                child_request_id,
                ts_init,
                child_params,
            )),
        }
    }

    fn emit_empty_continuous_future_response(&mut self, request_id: UUID4) {
        let Some(state) = self.continuous_future_requests.remove(&request_id) else {
            return;
        };

        let params = parent_response_params(state.parent.params.as_ref(), state.data_count);
        let response = DataResponse::Bars(BarsResponse::new(
            request_id,
            state.response_client_id,
            state
                .parent
                .single_bar_type()
                .expect("continuous future request has one validated bar type"),
            Vec::new(),
            Some(state.start_ns),
            Some(state.end_ns),
            self.clock.borrow().timestamp_ns(),
            Some(params),
        ));
        self.response(response);
    }

    pub(super) fn handle_continuous_future_child_response(
        &mut self,
        envelope: &DataResponseEnvelope,
    ) -> bool {
        let Some(&(parent_id, source)) = self
            .continuous_future_child_requests
            .get(envelope.correlation_id())
        else {
            return false;
        };

        if envelope.completed() {
            self.continuous_future_child_requests
                .remove(envelope.correlation_id());
        }

        // A rejected segment can still send responses until it completes
        if !self.continuous_future_requests.contains_key(&parent_id) {
            return true;
        }

        if let Some(response) = envelope.response() {
            self.response_count += 1;

            if let Err(e) = ensure_continuous_future_response_source(source, response) {
                self.fail_continuous_future_request(parent_id, e.to_string());
                return true;
            }

            self.process_continuous_future_payload(parent_id, response);
        }

        if !envelope.completed() {
            return true;
        }

        if let Some(reason) = envelope.failure_reason() {
            self.fail_continuous_future_request(parent_id, reason.to_owned());
        } else if let Err(e) = self.dispatch_next_continuous_future_segment(parent_id) {
            log::error!("Error dispatching continuous future segment for {parent_id}: {e}");
            self.fail_continuous_future_request(parent_id, e.to_string());
        }

        true
    }

    fn fail_continuous_future_request(&mut self, parent_id: UUID4, reason: String) {
        if self.continuous_future_requests.remove(&parent_id).is_none() {
            return;
        }

        self.cleanup_request_bar_aggregators(&parent_id);
        self.process_response_envelope(DataResponseEnvelope::terminal(parent_id, Some(reason)));
    }

    fn process_continuous_future_payload(&mut self, parent_id: UUID4, resp: &DataResponse) {
        let data_count = response_data_count(resp);
        if let Some(state) = self.continuous_future_requests.get_mut(&parent_id) {
            state.data_count += data_count;
        }

        self.handle_response_payload(resp);
        self.process_continuous_future_aggregation_response(parent_id, resp);
    }

    fn process_continuous_future_aggregation_response(
        &self,
        parent_id: UUID4,
        resp: &DataResponse,
    ) {
        let Some(state) = self.continuous_future_requests.get(&parent_id) else {
            return;
        };

        let primary_bar_type = state.request.primary_bar_type;
        let aggregator_request_id = Some(parent_id);

        match resp {
            DataResponse::Quotes(r) => {
                for quote in r.data.iter() {
                    self.update_request_bar_aggregator(
                        primary_bar_type,
                        aggregator_request_id,
                        |aggregator| {
                            aggregator.handle_quote(*quote);
                        },
                    );
                }
            }
            DataResponse::Trades(r) => {
                for trade in r.data.iter() {
                    self.update_request_bar_aggregator(
                        primary_bar_type,
                        aggregator_request_id,
                        |aggregator| {
                            aggregator.handle_trade(*trade);
                        },
                    );
                }
            }
            DataResponse::Bars(r) => {
                for bar in r.data.iter() {
                    self.update_request_bar_aggregator(
                        primary_bar_type,
                        aggregator_request_id,
                        |aggregator| {
                            aggregator.handle_bar(*bar);
                        },
                    );
                }
            }
            _ => {}
        }
    }

    pub(super) fn subscribe_continuous_future_bars(
        &mut self,
        cmd: &SubscribeBars,
    ) -> anyhow::Result<()> {
        let target_bar_type = cmd.single_bar_type()?;
        let target_key = target_bar_type.standard();

        if !target_bar_type.is_internally_aggregated() {
            anyhow::bail!(
                "Continuous future bar subscriptions require an internally aggregated target, was {target_bar_type}"
            );
        }

        if self.continuous_future_roller.is_none() {
            anyhow::bail!(
                "Cannot subscribe continuous future bars for {target_bar_type}: roller is not initialized; ensure `register_msgbus_handlers` runs before subscribing"
            );
        }

        let request = continuous_future_subscription_from_bars(cmd)?.ok_or_else(|| {
            anyhow::anyhow!(
                "Continuous future bar subscription requires `continuous_future_transitions`, was {cmd:?}"
            )
        })?;

        // The child quote subscription only logs a failure, so check before creating state
        ensure_valid_quote_bar_params(
            target_bar_type,
            None,
            cmd.params.as_ref(),
            &self.cache.borrow(),
        )?;

        self.ensure_continuous_future_target_instrument(&request);

        self.create_bar_aggregator_for_key(
            target_bar_type,
            None,
            None,
            request.request_bar_aggregation.time_zone.clone(),
            request.request_bar_aggregation.time_bars_origin_offset,
        )?;

        if self
            .continuous_future_subscriptions
            .contains_key(&target_key)
        {
            log::warn!("Continuous future bars already subscribed for {target_bar_type}");
            return Ok(());
        }

        let aggregator_key = bar_aggregator_key(target_bar_type, None);
        if let Some(aggregator) = self.bar_aggregators.get(&aggregator_key)
            && aggregator.borrow().is_running()
        {
            log::warn!(
                "Aggregator for {target_bar_type} is currently in use, continuous future subscription can't be started"
            );
            return Ok(());
        }

        self.setup_bar_aggregator(target_bar_type, false, None)?;

        let now_ns = self.clock.borrow().timestamp_ns().as_u64();

        let Some(segment) = request.next_segment(now_ns, now_ns) else {
            log::error!("Cannot determine active continuous future segment for {target_bar_type}");

            if let Err(e) = self.stop_bar_aggregator(target_bar_type, None) {
                log::error!(
                    "Error rolling back continuous future aggregator for {target_bar_type}: {e}"
                );
            }

            return Ok(());
        };

        self.apply_continuous_future_subscription_adjustment(&request, segment.index)?;
        let source = request.source_for_segment(segment.instrument_id);
        let source_subscription =
            self.subscribe_continuous_future_source(target_bar_type, source, segment.instrument_id);

        if let Some(aggregator) = self.bar_aggregators.get(&aggregator_key) {
            aggregator.borrow_mut().set_is_running(true);
        }

        let next_transition_index =
            (segment.index < request.transitions.len()).then_some(segment.index);

        let child_params = request.child_params(cmd.params.as_ref(), cmd.command_id);
        let child = continuous_future_source_command(
            source,
            segment.instrument_id,
            cmd.client_id,
            child_params,
            cmd.command_id,
            cmd.ts_init,
        );
        self.continuous_future_subscriptions.insert(
            target_key,
            ContinuousFutureSubscriptionState {
                target_bar_type,
                client_id: cmd.client_id,
                command_id: cmd.command_id,
                params: cmd.params.clone(),
                request,
                active_source_command: Some(child.clone()),
                active_source_subscription: Some(source_subscription),
                next_transition_index,
                timer_name: None,
            },
        );

        self.execute(DataCommand::Subscribe(child));
        self.schedule_continuous_future_transition(target_key);

        Ok(())
    }

    pub(super) fn unsubscribe_continuous_future_bars(&mut self, cmd: &UnsubscribeBars) {
        let target_key = cmd
            .single_bar_type()
            .expect("native engine receives one bar type")
            .standard();

        let Some(mut state) = self.continuous_future_subscriptions.remove(&target_key) else {
            log::warn!(
                "Cannot unsubscribe continuous future bars: no subscription state for {target_key}"
            );
            return;
        };

        if let Some(name) = state.timer_name.take() {
            self.clock.borrow_mut().cancel_timer(&name);
        }

        let ts_init = self.clock.borrow().timestamp_ns();
        let target_bar_type = state.target_bar_type;
        if let Some(subscription) = state.active_source_subscription {
            self.unsubscribe_continuous_future_source(target_bar_type, subscription);
        }

        if let Some(source) = state.active_source_command {
            self.release_source_subscription(source, ts_init, Some(cmd.command_id));
        }

        if let Err(e) = self.stop_bar_aggregator(target_bar_type, None) {
            log::error!("Error stopping continuous future aggregator for {target_bar_type}: {e}");
        }
    }

    fn handle_continuous_future_subscription_transition(
        &mut self,
        target_key: BarType,
        transition_index: usize,
        event: &TimeEvent,
    ) {
        let event_name = event.name.as_str();
        let Some(state) = self.continuous_future_subscriptions.get_mut(&target_key) else {
            log::warn!(
                "Ignoring continuous future transition event {event_name}: no subscription state for {target_key}"
            );
            return;
        };

        if state.timer_name.as_deref() != Some(event_name) {
            return;
        }

        state.timer_name = None;

        let Some(next_index) = state.next_transition_index else {
            return;
        };

        if next_index != transition_index || next_index >= state.request.transitions.len() {
            return;
        }

        let next_segment_instrument_id = state.request.transitions[next_index].post_instrument_id;
        let new_segment_index = next_index + 1;
        state.next_transition_index =
            (new_segment_index < state.request.transitions.len()).then_some(new_segment_index);

        let old_source_command = state.active_source_command.take();
        let old_source_subscription = state.active_source_subscription.take();
        let command_id = state.command_id;
        let target_bar_type = state.target_bar_type;

        let ts_init = self.clock.borrow().timestamp_ns();

        if let Some(subscription) = old_source_subscription {
            self.unsubscribe_continuous_future_source(target_bar_type, subscription);
        }

        if let Some(source) = old_source_command {
            self.release_source_subscription(source, ts_init, Some(command_id));
        }

        if let Err(e) = self
            .apply_continuous_future_subscription_adjustment_for(target_bar_type, new_segment_index)
        {
            log::error!("Error applying continuous future adjustment for {target_bar_type}: {e}");
            return;
        }

        let Some(state) = self.continuous_future_subscriptions.get(&target_key) else {
            return;
        };

        let new_source = state.request.source_for_segment(next_segment_instrument_id);
        let child_params = state
            .request
            .child_params(state.params.as_ref(), command_id);
        let child = continuous_future_source_command(
            new_source,
            next_segment_instrument_id,
            state.client_id,
            child_params,
            command_id,
            ts_init,
        );
        let new_subscription = self.subscribe_continuous_future_source(
            target_bar_type,
            new_source,
            next_segment_instrument_id,
        );

        if let Some(state) = self.continuous_future_subscriptions.get_mut(&target_key) {
            state.active_source_command = Some(child.clone());
            state.active_source_subscription = Some(new_subscription);
        }

        self.execute(DataCommand::Subscribe(child));
        self.schedule_continuous_future_transition(target_key);
    }

    fn apply_continuous_future_subscription_adjustment(
        &self,
        request: &ContinuousFutureRequest,
        segment_index: usize,
    ) -> anyhow::Result<()> {
        let key = bar_aggregator_key(request.primary_bar_type, None);

        let aggregator = self.bar_aggregators.get(&key).ok_or_else(|| {
            anyhow::anyhow!(
                "No live aggregator for continuous future subscription {}",
                request.primary_bar_type
            )
        })?;

        let adjustment = request.adjustment_for_segment(segment_index);
        aggregator
            .borrow_mut()
            .set_adjustment(adjustment, request.adjustment_mode);
        Ok(())
    }

    fn apply_continuous_future_subscription_adjustment_for(
        &self,
        target_bar_type: BarType,
        segment_index: usize,
    ) -> anyhow::Result<()> {
        let Some(state) = self
            .continuous_future_subscriptions
            .get(&target_bar_type.standard())
        else {
            anyhow::bail!("No continuous future subscription state for {target_bar_type}");
        };

        self.apply_continuous_future_subscription_adjustment(&state.request, segment_index)
    }

    fn subscribe_continuous_future_source(
        &mut self,
        target_bar_type: BarType,
        source: ContinuousFutureSource,
        segment_instrument_id: InstrumentId,
    ) -> BarAggregatorSubscription {
        let key = bar_aggregator_key(target_bar_type, None);
        let aggregator = self
            .bar_aggregators
            .get(&key)
            .cloned()
            .expect("aggregator was created before subscribe_continuous_future_source");

        let subscription = match source {
            ContinuousFutureSource::Bars(source_bar_type) => {
                let topic = switchboard::get_bars_topic(source_bar_type);
                let handler =
                    TypedHandler::new(BarBarHandler::new(&aggregator, target_bar_type.standard()));
                msgbus::subscribe_bars(topic.into(), handler.clone(), None);
                BarAggregatorSubscription::Bar { topic, handler }
            }
            ContinuousFutureSource::Trades => {
                let topic = switchboard::get_trades_topic(segment_instrument_id);

                let handler = TypedHandler::new(BarTradeHandler::new(
                    &aggregator,
                    target_bar_type.standard(),
                ));
                msgbus::subscribe_trades(
                    topic.into(),
                    handler.clone(),
                    Some(BAR_AGGREGATOR_PRIORITY),
                );
                BarAggregatorSubscription::Trade { topic, handler }
            }
            ContinuousFutureSource::Quotes => {
                let topic = switchboard::get_quotes_topic(segment_instrument_id);

                let handler = TypedHandler::new(BarQuoteHandler::new(
                    &aggregator,
                    target_bar_type.standard(),
                ));
                msgbus::subscribe_quotes(
                    topic.into(),
                    handler.clone(),
                    Some(BAR_AGGREGATOR_PRIORITY),
                );
                BarAggregatorSubscription::Quote { topic, handler }
            }
        };

        if let Some(aggregator) = aggregator
            .borrow_mut()
            .as_any_mut()
            .downcast_mut::<TimeBarAggregator>()
        {
            aggregator.set_subscription_source(matches!(
                subscription,
                BarAggregatorSubscription::Trade { .. } | BarAggregatorSubscription::Quote { .. }
            ));
        }

        self.bar_aggregator_handlers
            .entry(key)
            .or_default()
            .push(subscription.clone());

        subscription
    }

    pub(super) fn unsubscribe_continuous_future_source(
        &mut self,
        target_bar_type: BarType,
        subscription: BarAggregatorSubscription,
    ) {
        let key = bar_aggregator_key(target_bar_type, None);
        if let Some(subs) = self.bar_aggregator_handlers.get_mut(&key) {
            subs.retain(|registered| !same_subscription(registered, &subscription));
        }

        subscription.unsubscribe();
    }

    /// Schedules rolls at the transition time for backtests that run timers after all
    /// replay rows at the same timestamp. Call before the first subscription.
    #[doc(hidden)]
    pub fn enable_backtest_continuous_future_rolls(&mut self) {
        self.backtest_continuous_future_rolls = true;
    }

    /// Identifies a subscription opened at the transition itself. Its source switch completes
    /// the subscription without creating a settlement point for unrelated orders.
    #[doc(hidden)]
    #[must_use]
    pub fn is_initial_continuous_future_roll(&self, handler: &TimeEventHandler) -> bool {
        let name = handler.event.name.as_str();
        if !name.starts_with(INITIAL_ROLL_TIMER_PREFIX)
            || !self
                .continuous_future_subscriptions
                .values()
                .any(|state| state.timer_name.as_deref() == Some(name))
        {
            return false;
        }

        let TimeEventCallback::RustLocal(callback) = &handler.callback else {
            return false;
        };

        let clock = self.clock.borrow();
        let Some(clock) = clock.as_any().downcast_ref::<VirtualClock>() else {
            return false;
        };

        matches!(clock.timer_callback(name), Some(TimeEventCallback::RustLocal(registered))
            if Rc::ptr_eq(&registered, callback))
    }

    fn schedule_continuous_future_transition(&mut self, target_key: BarType) {
        let Some(state) = self.continuous_future_subscriptions.get_mut(&target_key) else {
            return;
        };

        if let Some(name) = state.timer_name.take() {
            self.clock.borrow_mut().cancel_timer(&name);
        }

        let Some(transition_index) = state.next_transition_index else {
            return;
        };

        let Some(row) = state.request.transitions.get(transition_index) else {
            return;
        };

        let Some(post_start_ns) = row.transition_time_ns.checked_add(1) else {
            return;
        };

        let transition_ns = if self.backtest_continuous_future_rolls {
            row.transition_time_ns
        } else {
            post_start_ns
        };
        let timer_name = if self.backtest_continuous_future_rolls
            && self.clock.borrow().timestamp_ns().as_u64() == transition_ns
        {
            // The shared clock retains named callbacks even after their alerts expire.
            format!(
                "{INITIAL_ROLL_TIMER_PREFIX}{target_key}:{}",
                state.command_id
            )
        } else {
            format!("continuous-future-roll:{target_key}:{transition_index}")
        };

        let Some(roller) = self.continuous_future_roller.clone() else {
            log::error!(
                "Cannot schedule continuous future transition timer for {target_key}: roller not initialized"
            );
            return;
        };

        let callback_fn: Rc<dyn Fn(TimeEvent)> =
            Rc::new(move |event| roller.handle_transition(target_key, transition_index, &event));
        let callback = TimeEventCallback::from(callback_fn);

        if let Err(e) = self.clock.borrow_mut().set_time_alert_ns(
            &timer_name,
            UnixNanos::from(transition_ns),
            Some(callback),
            Some(true),
        ) {
            log::error!("Failed to schedule continuous future transition {timer_name}: {e}");
            return;
        }

        if let Some(state) = self.continuous_future_subscriptions.get_mut(&target_key) {
            state.timer_name = Some(timer_name);
        }
    }
}

/// Routes continuous-future transition timer events back to the engine.
///
/// The clock owns the timer's callback closure; the closure must be able to
/// call back into the engine without creating an Rc cycle. The roller holds a
/// weak reference to the engine and upgrades on each fire.
#[derive(Debug)]
pub(super) struct ContinuousFutureRoller {
    engine: WeakCell<DataEngine>,
}

impl ContinuousFutureRoller {
    pub(super) fn new(engine: &Rc<RefCell<DataEngine>>) -> Self {
        Self {
            engine: WeakCell::from(Rc::downgrade(engine)),
        }
    }

    fn handle_transition(&self, target_key: BarType, transition_index: usize, event: &TimeEvent) {
        if let Some(engine) = self.engine.upgrade() {
            engine
                .borrow_mut()
                .handle_continuous_future_subscription_transition(
                    target_key,
                    transition_index,
                    event,
                );
        }
    }
}

#[derive(Debug)]
pub(super) struct ContinuousFutureSubscriptionState {
    pub(super) target_bar_type: BarType,
    client_id: Option<ClientId>,
    command_id: UUID4,
    params: Option<Params>,
    request: ContinuousFutureRequest,
    active_source_command: Option<SubscribeCommand>,
    pub(super) active_source_subscription: Option<BarAggregatorSubscription>,
    next_transition_index: Option<usize>,
    pub(super) timer_name: Option<String>,
}

fn ensure_continuous_future_response_source(
    source: ContinuousFutureSource,
    response: &DataResponse,
) -> anyhow::Result<()> {
    match (source, response) {
        (ContinuousFutureSource::Bars(expected), DataResponse::Bars(bars))
            if bars.bar_type == expected
                && bars.data.iter().all(|bar| bar.bar_type == expected) =>
        {
            Ok(())
        }
        (ContinuousFutureSource::Quotes, DataResponse::Quotes(_))
        | (ContinuousFutureSource::Trades, DataResponse::Trades(_)) => Ok(()),
        (ContinuousFutureSource::Bars(expected), _) => {
            anyhow::bail!("Continuous future segment response must contain only {expected} bars")
        }
        (ContinuousFutureSource::Quotes, _) => {
            anyhow::bail!("Continuous future segment response must contain only quotes")
        }
        (ContinuousFutureSource::Trades, _) => {
            anyhow::bail!("Continuous future segment response must contain only trades")
        }
    }
}

fn same_subscription(a: &BarAggregatorSubscription, b: &BarAggregatorSubscription) -> bool {
    match (a, b) {
        (
            BarAggregatorSubscription::Bar { handler: h1, .. },
            BarAggregatorSubscription::Bar { handler: h2, .. },
        ) => h1.id() == h2.id(),
        (
            BarAggregatorSubscription::Trade { handler: h1, .. },
            BarAggregatorSubscription::Trade { handler: h2, .. },
        ) => h1.id() == h2.id(),
        (
            BarAggregatorSubscription::Quote { handler: h1, .. },
            BarAggregatorSubscription::Quote { handler: h2, .. },
        ) => h1.id() == h2.id(),
        _ => false,
    }
}

fn continuous_future_source_command(
    source: ContinuousFutureSource,
    segment_instrument_id: InstrumentId,
    client_id: Option<ClientId>,
    child_params: Params,
    correlation_id: UUID4,
    ts_init: UnixNanos,
) -> SubscribeCommand {
    let command_id = UUID4::new();
    let child_venue = Some(segment_instrument_id.venue);

    match source {
        ContinuousFutureSource::Bars(source_bar_type) => {
            SubscribeCommand::Bars(SubscribeBars::new(
                source_bar_type,
                client_id,
                child_venue,
                command_id,
                ts_init,
                Some(correlation_id),
                Some(child_params),
            ))
        }
        ContinuousFutureSource::Trades => SubscribeCommand::Trades(SubscribeTrades::new(
            segment_instrument_id,
            client_id,
            child_venue,
            command_id,
            ts_init,
            Some(correlation_id),
            Some(child_params),
        )),
        ContinuousFutureSource::Quotes => SubscribeCommand::Quotes(SubscribeQuotes::new(
            segment_instrument_id,
            client_id,
            child_venue,
            command_id,
            ts_init,
            Some(correlation_id),
            Some(child_params),
        )),
    }
}

pub(super) fn datetime_to_unix_nanos(datetime: jiff::Timestamp) -> anyhow::Result<UnixNanos> {
    let timestamp = datetime.as_nanosecond();
    let timestamp = u64::try_from(timestamp)
        .context("datetime is before the UNIX epoch and cannot be represented as UnixNanos")?;
    Ok(UnixNanos::from(timestamp))
}
