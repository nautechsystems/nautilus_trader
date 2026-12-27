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

use std::{cell::Cell, collections::hash_map::Entry, fmt::Debug, mem::discriminant, rc::Weak};

use anyhow::Context;
use jiff::{SignedDuration, tz::TimeZone};
use nautilus_common::{
    messages::data::{
        QuoteRouting, SubscribeBars, SubscribeCommand, SubscribeIndexPrices, SubscribeMarkPrices,
        ensure_valid_quote_bar_params, quote_routing,
    },
    msgbus::{self, MStr, Topic, TypedHandler},
    timer::TimeEventHandler,
};
use nautilus_core::{UUID4, UnixNanos, datetime::get_timezone};
use nautilus_model::{
    data::{Bar, BarType, HasTsInit, IndexPriceUpdate, MarkPriceUpdate, QuoteTick, TradeTick},
    identifiers::InstrumentId,
    types::Quantity,
};

use super::{
    BAR_AGGREGATOR_PRIORITY, BarAggregation, BarAggregator, BarBarHandler, BarQuoteHandler,
    BarTradeHandler, DataCommand, DataEngine, DataResponse, Instrument, Price, PriceType, Rc,
    RefCell, RenkoBarAggregator, RequestBarAggregation, RequestCommand, SubscribeQuotes,
    SubscribeTrades, TickBarAggregator, TickImbalanceBarAggregator, TickRunsBarAggregator,
    TimeBarAggregator, UnsubscribeBars, ValueBarAggregator, ValueImbalanceBarAggregator,
    ValueRunsBarAggregator, VolumeBarAggregator, VolumeImbalanceBarAggregator,
    VolumeRunsBarAggregator, datetime_to_unix_nanos,
    handlers::{Released, WarmupBuffer, WarmupData},
    log_error_on_cache_insert, process_engine_bar, request_bar_aggregation_from_params,
    request_params,
    requests::{
        origin_offset_from_params, time_zone_from_params, validate_bar_type_cycles,
        validate_reference_bar_sources,
    },
    switchboard,
    synthetic::synthetic_size,
    time_range::time_range_request_dates,
};
use crate::aggregation::TIME_BAR_TIMER_PREFIX;

impl DataEngine {
    /// Returns snapshots of the active internal bar aggregations for `instrument_id`.
    ///
    /// Aggregations busy handling an update or processing historical data are omitted.
    pub fn bar_aggregation_snapshots(
        &self,
        instrument_id: InstrumentId,
    ) -> impl Iterator<Item = BarAggregationSnapshot> + '_ {
        self.bar_aggregators
            .iter()
            .filter_map(move |(key, aggregator)| {
                let (bar_type, request_id) = *key;
                if request_id.is_some()
                    || bar_type.instrument_id() != instrument_id
                    || self.bar_aggregators_pending_stop.contains(key)
                    || self.has_pending_shared_bar_aggregation(bar_type)
                {
                    return None;
                }

                let aggregator = aggregator.try_borrow().ok()?;
                if !aggregator.is_running() || aggregator.is_historical() {
                    return None;
                }

                let next_close = aggregator
                    .as_any()
                    .downcast_ref::<TimeBarAggregator>()
                    .and_then(TimeBarAggregator::next_close);
                Some(BarAggregationSnapshot {
                    bar_type,
                    forming: aggregator.bar_forming(),
                    next_close,
                })
            })
    }

    /// Returns whether a registered tick-sourced bar closes before replay data at the same time.
    ///
    /// `is_replayed` identifies bar types supplied by the replay input.
    #[must_use]
    pub fn is_time_bar_close_before_data(
        &self,
        handler: &TimeEventHandler,
        is_replayed: impl Fn(BarType) -> bool,
    ) -> bool {
        let Some(bar_type) = handler
            .event
            .name
            .strip_prefix(TIME_BAR_TIMER_PREFIX)
            .and_then(|name| name.parse::<BarType>().ok())
        else {
            return false;
        };

        let key = bar_aggregator_key(bar_type, None);
        if self.bar_aggregators_pending_stop.contains(&key) {
            return false;
        }

        // Replayed rows of a bar type between a time bar and its source also precede the timer
        let is_chain_replayed = |bar_type: BarType| {
            is_replayed(bar_type)
                || self
                    .subscribed_bar_type(bar_type)
                    .and_then(|bar_type| {
                        time_bar_source_path(bar_type, |source| self.subscribed_bar_type(source))
                    })
                    .is_some_and(|path| path.into_iter().any(&is_replayed))
        };

        self.bar_aggregators.get(&key).is_some_and(|aggregator| {
            aggregator
                .borrow()
                .as_any()
                .downcast_ref::<TimeBarAggregator>()
                .is_some_and(|bar| {
                    bar.closes_before_data(
                        handler.event.ts_event,
                        &handler.callback,
                        &is_chain_replayed,
                    )
                })
        })
    }

    // The subscribed bar type, which keeps the source that `bar_type` standardizes away
    fn subscribed_bar_type(&self, bar_type: BarType) -> Option<BarType> {
        self.subscriptions_bar_aggregation
            .get(&bar_type.standard())
            .map(|subscription| {
                subscription
                    .command
                    .single_bar_type()
                    .expect("retained aggregation has one bar type")
            })
    }

    pub(super) fn prepare_request_bar_aggregators_from_state(
        &mut self,
        request_id: UUID4,
        state: &RequestBarAggregation,
    ) -> anyhow::Result<()> {
        if !self.can_start_request_bar_aggregators(request_id, state) {
            anyhow::bail!(
                "Cannot request aggregated bars: one of the aggregators in `bar_types` is already running"
            );
        }

        let aggregator_request_id = state.aggregator_request_id(request_id);
        for bar_type in &state.bar_types {
            self.resolve_and_validate_bar_aggregator_alignment(
                *bar_type,
                aggregator_request_id,
                state.time_zone.clone(),
                state.time_bars_origin_offset,
            )?;
        }

        self.request_bar_aggregations
            .insert(request_id, state.clone());

        if let Err(e) = self.init_request_bar_aggregators(request_id, state) {
            self.cleanup_request_bar_aggregators(&request_id);
            return Err(e);
        }

        Ok(())
    }

    pub(super) fn prepare_request_bar_aggregators(
        &mut self,
        req: &RequestCommand,
    ) -> anyhow::Result<()> {
        let request_id = *req.request_id();

        let Some(mut state) = request_bar_aggregation_from_params(request_params(req))? else {
            return Ok(());
        };

        state.requested_ns = self.clock.borrow().timestamp_ns();
        state.end_ns = time_range_request_dates(req)
            .1
            .map(datetime_to_unix_nanos)
            .transpose()?;

        let source = match req {
            RequestCommand::Bars(command) => Some(command.single_bar_type()?),
            _ => None,
        };

        validate_reference_bar_sources(&state.bar_types, source)?;
        validate_bar_type_cycles(&state.bar_types)?;

        self.prepare_request_bar_aggregators_from_state(request_id, &state)
    }

    fn can_start_request_bar_aggregators(
        &self,
        request_id: UUID4,
        state: &RequestBarAggregation,
    ) -> bool {
        let aggregator_request_id = state.aggregator_request_id(request_id);
        state.bar_types.iter().all(|bar_type| {
            let key = bar_aggregator_key(*bar_type, aggregator_request_id);
            self.bar_aggregators
                .get(&key)
                .is_none_or(|aggregator| !aggregator.borrow().is_running())
        })
    }

    fn init_request_bar_aggregators(
        &mut self,
        request_id: UUID4,
        state: &RequestBarAggregation,
    ) -> anyhow::Result<()> {
        let aggregator_request_id = state.aggregator_request_id(request_id);

        for bar_type in &state.bar_types {
            self.create_bar_aggregator_for_key(
                *bar_type,
                aggregator_request_id,
                state.skip_first_non_full_bar,
                state.time_zone.clone(),
                state.time_bars_origin_offset,
            )?;
            self.setup_bar_aggregator(*bar_type, true, aggregator_request_id)?;

            let key = bar_aggregator_key(*bar_type, aggregator_request_id);
            if let Some(aggregator) = self.bar_aggregators.get(&key) {
                if state.disable_build_with_no_updates {
                    aggregator.borrow_mut().set_build_with_no_updates(false);
                }

                aggregator.borrow_mut().set_is_running(true);
            }

            if state.update_subscriptions {
                self.bar_aggregator_warmups
                    .insert(key, BarAggregatorWarmup::new(*bar_type));
            }
        }

        self.set_request_bar_aggregator_chain_handlers(request_id, state);

        Ok(())
    }

    fn set_request_bar_aggregator_chain_handlers(
        &self,
        request_id: UUID4,
        state: &RequestBarAggregation,
    ) {
        let aggregator_request_id = state.aggregator_request_id(request_id);

        for bar_type in &state.bar_types {
            let key = bar_aggregator_key(*bar_type, aggregator_request_id);

            let Some(aggregator) = self.bar_aggregators.get(&key).cloned() else {
                continue;
            };

            let requested = |source: BarType| {
                state
                    .bar_types
                    .iter()
                    .copied()
                    .find(|candidate| candidate.standard() == source)
            };
            let time_source = time_bar_source_path(*bar_type, requested)
                .and_then(|path| requested(*path.last()?))
                .and_then(|source| {
                    let key = bar_aggregator_key(source, aggregator_request_id);
                    self.bar_aggregators.get(&key)
                });

            let downstream: Vec<_> = state
                .bar_types
                .iter()
                .filter(|candidate| {
                    candidate.is_composite()
                        && candidate.composite().standard() == bar_type.standard()
                })
                .filter_map(|candidate| {
                    let key = bar_aggregator_key(*candidate, aggregator_request_id);
                    self.bar_aggregators.get(&key).map(Rc::downgrade)
                })
                .collect();

            let time_dependents: Vec<_> = state
                .bar_types
                .iter()
                .filter(|candidate| {
                    candidate.spec().is_time_aggregated()
                        && time_bar_source_path(**candidate, requested)
                            .is_some_and(|path| path.last() == Some(&bar_type.standard()))
                })
                .filter_map(|candidate| {
                    let key = bar_aggregator_key(*candidate, aggregator_request_id);
                    self.bar_aggregators.get(&key).map(Rc::downgrade)
                })
                .collect();

            if let Some(aggregator) = aggregator
                .borrow_mut()
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
            {
                if let Some(source) = time_source {
                    aggregator.set_warmup_source(Rc::downgrade(source));
                }

                aggregator.set_warmup_dependents(downstream.clone(), time_dependents);
            }

            let cache = Rc::clone(&self.cache);

            let handler: Box<dyn FnMut(Bar)> = Box::new(move |bar: Bar| {
                // Request-generated bars are delivered only through the cache.
                if let Err(e) = cache.as_ref().borrow_mut().add_bar_historical(bar) {
                    log_error_on_cache_insert(&e);
                }

                // An unsubscribed dependent is dropped, and must not receive the bar
                for aggregator in downstream.iter().filter_map(Weak::upgrade) {
                    aggregator.borrow_mut().handle_bar(bar);
                }
            });

            aggregator.borrow_mut().set_historical_mode(true, handler);
        }
    }

    pub(super) fn cleanup_request_bar_aggregators(&mut self, request_id: &UUID4) -> bool {
        let Some(state) = self.request_bar_aggregations.remove(request_id) else {
            return false;
        };

        let aggregator_request_id = state.aggregator_request_id(*request_id);

        // Finish each source before the aggregators that depend on it, so the bars from its
        // replayed live data reach dependents still in historical mode
        let bar_types = sources_before_dependents(&state.bar_types);

        for bar_type in bar_types {
            let key = bar_aggregator_key(bar_type, aggregator_request_id);
            let has_live_handlers =
                state.update_subscriptions && self.bar_aggregator_handlers.contains_key(&key);

            self.finish_historical_bar_aggregator(&key, has_live_handlers);

            let live_bar_type =
                self.subscriptions_bar_aggregation
                    .get(&key.0)
                    .map_or(bar_type, |subscription| {
                        subscription
                            .command
                            .single_bar_type()
                            .expect("retained aggregation has one bar type")
                    });

            let keep_running = has_live_handlers
                && match self.setup_bar_aggregator(live_bar_type, false, aggregator_request_id) {
                    Ok(()) => true,
                    Err(e) => {
                        log::error!(
                            "Error starting live request bar aggregator for {bar_type}: {e}"
                        );
                        false
                    }
                };

            if let Some(aggregator) = self.bar_aggregators.get(&key) {
                aggregator.borrow_mut().set_is_running(keep_running);
            }

            let stop_after_request = self.bar_aggregators_pending_stop.contains(&key)
                && !self.has_pending_shared_bar_aggregation(bar_type);

            if (!state.update_subscriptions || stop_after_request)
                && let Err(e) = self.stop_bar_aggregator(bar_type, aggregator_request_id)
            {
                log::error!("Error stopping request bar aggregator for {bar_type}: {e}");
            }
        }

        true
    }

    fn finish_historical_bar_aggregator(
        &mut self,
        key: &BarAggregatorKey,
        has_live_handlers: bool,
    ) {
        let warmup = self.bar_aggregator_warmups.remove(key);

        // Replay buffered updates before closing their last historical interval
        if has_live_handlers
            && let Some(warmup) = warmup
            && let Some(aggregator) = self.bar_aggregators.get(key)
        {
            warmup.release(aggregator.borrow_mut().as_mut());
        }

        if let Some(aggregator) = self.bar_aggregators.get(key) {
            let mut aggregator = aggregator.borrow_mut();

            if let Some(aggregator) = aggregator.as_any_mut().downcast_mut::<TimeBarAggregator>() {
                aggregator.flush_pending_historical_bar();
            }
        }
    }

    pub(super) fn process_request_bar_aggregation_response(
        &mut self,
        resp: &DataResponse,
        completed: bool,
    ) {
        let correlation_id = *resp.correlation_id();

        let Some(state) = self.request_bar_aggregations.get(&correlation_id).cloned() else {
            return;
        };

        // Closes during the replay need to see how far the whole response reaches
        self.record_response_history(&state, resp);

        match resp {
            DataResponse::Quotes(r) => {
                for quote in r.data.iter() {
                    self.update_request_bar_aggregators_from_quote(&state, correlation_id, *quote);
                }
            }
            DataResponse::Trades(r) => {
                for trade in r.data.iter() {
                    self.update_request_bar_aggregators_from_trade(&state, correlation_id, *trade);
                }
            }
            DataResponse::Bars(r) => {
                for bar in r.data.iter() {
                    self.update_request_bar_aggregators_from_bar(&state, correlation_id, *bar);
                }
            }
            _ => {}
        }

        if completed {
            self.cleanup_request_bar_aggregators(&correlation_id);
        }
    }

    /// Records that request history reaches the last item `resp` holds for each instrument, which
    /// is all that a failed request covers. A request for several instruments can fail for some.
    pub(super) fn record_response_history(
        &self,
        state: &RequestBarAggregation,
        resp: &DataResponse,
    ) {
        self.update_live_request_aggregators(state, |aggregator| {
            let instrument_id = aggregator.bar_type().instrument_id();
            let end = match resp {
                DataResponse::Quotes(r) => r
                    .data
                    .iter()
                    .rfind(|quote| quote.instrument_id == instrument_id)
                    .map(|quote| quote.ts_init),
                DataResponse::Trades(r) => r
                    .data
                    .iter()
                    .rfind(|trade| trade.instrument_id == instrument_id)
                    .map(|trade| trade.ts_init),
                DataResponse::Bars(r) => r.data.last().map(|bar| bar.ts_init),
                _ => None,
            };

            if let Some(end) = end {
                aggregator.extend_history(end);
            }
        });
    }

    /// Records that a completed request covers its window, for the aggregators that go live.
    pub(super) fn complete_request_history(&self, request_id: &UUID4) {
        let Some(state) = self.request_bar_aggregations.get(request_id) else {
            return;
        };

        // A response without an end reaches the present, including a subscription made while
        // the request was in flight. A dependent's subscription counts for its sources too
        let present = Cell::new(state.requested_ns);
        self.update_live_request_aggregators(state, |aggregator| {
            if let Some(start) = aggregator.live_start() {
                present.set(present.get().max(start));
            }
        });

        let end = state
            .end_ns
            .map_or(present.get(), |end| end.min(present.get()));
        self.update_live_request_aggregators(state, |aggregator| {
            if !state
                .unfetched
                .contains(&aggregator.bar_type().instrument_id())
            {
                aggregator.extend_history(end);
            }
        });
    }

    /// Ends the history of a request by its own time, for the paths which fetch no later data.
    pub(super) fn cap_request_history(&mut self, request_id: &UUID4) {
        if let Some(state) = self.request_bar_aggregations.get_mut(request_id) {
            state.end_ns = Some(
                state
                    .end_ns
                    .map_or(state.requested_ns, |end| end.min(state.requested_ns)),
            );
        }
    }

    fn update_live_request_aggregators(
        &self,
        state: &RequestBarAggregation,
        update: impl Fn(&mut TimeBarAggregator),
    ) {
        // Only a request with `update_subscriptions` warms aggregators that go live
        if !state.update_subscriptions {
            return;
        }

        for bar_type in &state.bar_types {
            if let Some(aggregator) = self
                .bar_aggregators
                .get(&bar_aggregator_key(*bar_type, None))
                && let Some(aggregator) = aggregator
                    .borrow_mut()
                    .as_any_mut()
                    .downcast_mut::<TimeBarAggregator>()
            {
                update(aggregator);
            }
        }
    }

    pub(super) fn update_request_bar_aggregators_from_quote(
        &self,
        state: &RequestBarAggregation,
        request_id: UUID4,
        quote: QuoteTick,
    ) {
        let aggregator_request_id = state.aggregator_request_id(request_id);

        for bar_type in &state.bar_types {
            if bar_type.is_composite()
                || bar_type.instrument_id() != quote.instrument_id
                || !matches!(
                    bar_type.spec().price_type,
                    PriceType::Bid | PriceType::Ask | PriceType::Mid,
                )
            {
                continue;
            }

            self.update_request_bar_aggregator(*bar_type, aggregator_request_id, |aggregator| {
                aggregator.handle_quote(quote);
            });
        }
    }

    pub(super) fn update_request_bar_aggregators_from_trade(
        &self,
        state: &RequestBarAggregation,
        request_id: UUID4,
        trade: TradeTick,
    ) {
        let aggregator_request_id = state.aggregator_request_id(request_id);

        for bar_type in &state.bar_types {
            if bar_type.is_composite()
                || bar_type.instrument_id() != trade.instrument_id
                || bar_type.spec().price_type != PriceType::Last
            {
                continue;
            }

            self.update_request_bar_aggregator_with_history(
                *bar_type,
                aggregator_request_id,
                &trade,
                |aggregator| aggregator.handle_trade(trade),
            );
        }
    }

    pub(super) fn update_request_bar_aggregators_from_bar(
        &self,
        state: &RequestBarAggregation,
        request_id: UUID4,
        bar: Bar,
    ) {
        let aggregator_request_id = state.aggregator_request_id(request_id);

        for bar_type in &state.bar_types {
            if !bar_type.is_composite()
                || bar_type.composite().standard() != bar.bar_type.standard()
            {
                continue;
            }

            self.update_request_bar_aggregator_with_history(
                *bar_type,
                aggregator_request_id,
                &bar,
                |aggregator| aggregator.handle_bar(bar),
            );
        }
    }

    fn update_request_bar_aggregator_with_history<T, F>(
        &self,
        bar_type: BarType,
        request_id: Option<UUID4>,
        item: &T,
        update: F,
    ) where
        T: WarmupData,
        F: FnOnce(&mut dyn BarAggregator),
    {
        let mut counted = false;
        self.update_request_bar_aggregator(bar_type, request_id, |aggregator| {
            let applied = aggregator.updates_applied();
            update(aggregator);
            counted = aggregator.updates_applied() != applied;
        });

        if !counted {
            return;
        }

        let key = bar_aggregator_key(bar_type, request_id);

        if let Some(warmup) = self
            .bar_aggregator_warmups
            .get(&key)
            .and_then(T::warmup_buffer)
        {
            warmup.record_history(item);
        }
    }

    pub(super) fn update_request_bar_aggregator<F>(
        &self,
        bar_type: BarType,
        request_id: Option<UUID4>,
        update: F,
    ) where
        F: FnOnce(&mut dyn BarAggregator),
    {
        let key = bar_aggregator_key(bar_type, request_id);

        let Some(aggregator) = self.bar_aggregators.get(&key) else {
            log::error!("Cannot update request bar aggregator: no aggregator found for {bar_type}");
            return;
        };

        update(aggregator.borrow_mut().as_mut());
    }

    pub(super) fn subscribe_bars(&mut self, cmd: &SubscribeBars) -> anyhow::Result<()> {
        let bar_type = cmd
            .single_bar_type()
            .expect("native engine receives one bar type");

        if bar_type.instrument_id().is_synthetic()
            && (bar_type.is_externally_aggregated()
                || bar_type.composite().is_externally_aggregated())
        {
            anyhow::bail!(
                "Cannot subscribe for externally aggregated synthetic instrument bar data"
            );
        }

        if bar_type.is_internally_aggregated() {
            self.start_bar_aggregation(cmd)?;
        }

        Ok(())
    }

    pub(super) fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) {
        let bar_type = cmd
            .single_bar_type()
            .expect("native engine receives one bar type");

        // Don't remove aggregator if other exact-topic subscribers still exist
        let topic = switchboard::get_bars_topic(bar_type.standard());
        if msgbus::exact_subscriber_count_bars(topic) > 0 {
            return;
        }

        if self
            .continuous_future_subscriptions
            .contains_key(&bar_type.standard())
        {
            self.unsubscribe_continuous_future_bars(cmd);
            return;
        }

        let retained = self
            .subscriptions_bar_aggregation
            .get(&bar_type.standard())
            .map(|subscription| subscription.command.clone());

        let command = retained.map_or_else(
            || cmd.clone(),
            |subscribe| {
                UnsubscribeBars::new(
                    subscribe.bar_types,
                    subscribe.client_id,
                    subscribe.venue,
                    cmd.command_id,
                    cmd.ts_init,
                    Some(subscribe.command_id),
                    subscribe.params,
                )
            },
        );

        let key = bar_aggregator_key(bar_type, None);

        // History retains this instance after its live-source ownership was released
        if self.bar_aggregators_pending_stop.contains(&key) {
            return;
        }

        if self.bar_aggregators.contains_key(&key) {
            let result = if self.has_pending_shared_bar_aggregation(bar_type) {
                // Release live data without canceling an accepted historical aggregation
                self.unsubscribe_bar_aggregator_handlers(&key);
                self.bar_aggregators_pending_stop.insert(key);
                Ok(())
            } else {
                self.stop_bar_aggregator(bar_type, None)
            };

            match result {
                Ok(()) => {
                    if let Some(subscription) = self
                        .subscriptions_bar_aggregation
                        .remove(&bar_type.standard())
                        && let Some(source) = subscription.source
                    {
                        self.release_source_subscription(
                            source,
                            command.ts_init,
                            Some(command.command_id),
                        );
                    }
                }
                Err(e) => log::error!("Error stopping bar aggregator for {bar_type}: {e}"),
            }
        }

        self.release_composite_bar_source(&command);
    }

    fn release_composite_bar_source(&mut self, command: &UnsubscribeBars) {
        // After stopping a composite, release its source through `unsubscribe_bars`, which frees
        // the client feed recorded in the source's retained command.
        if command
            .single_bar_type()
            .expect("retained aggregation has one bar type")
            .is_composite()
        {
            let source_type = command
                .single_bar_type()
                .expect("retained aggregation has one bar type")
                .composite();

            if self
                .bar_aggregators
                .contains_key(&bar_aggregator_key(source_type, None))
            {
                self.unsubscribe_bars(&UnsubscribeBars::new(
                    source_type,
                    command.client_id,
                    command.venue,
                    UUID4::new(),
                    command.ts_init,
                    Some(command.command_id),
                    command.params.clone(),
                ));
            }
        }
    }

    fn has_pending_shared_bar_aggregation(&self, bar_type: BarType) -> bool {
        self.request_bar_aggregations.values().any(|state| {
            state.update_subscriptions
                && state
                    .bar_types
                    .iter()
                    .any(|requested| requested.standard() == bar_type.standard())
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn create_bar_aggregator(
        &self,
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        price_increment: Price,
        skip_first_non_full_bar: Option<bool>,
        time_zone: TimeZone,
        time_bars_origin_offset: Option<SignedDuration>,
    ) -> Box<dyn BarAggregator> {
        let cache = Rc::clone(&self.cache);
        let validate_sequence = self.config.validate_data_sequence;

        let handler = move |bar: Bar| {
            process_engine_bar(&cache, validate_sequence, true, bar);
        };

        let clock = Rc::clone(&self.clock);
        let config = self.config.clone();

        if bar_type.spec().is_time_aggregated() {
            Box::new(TimeBarAggregator::new(
                bar_type,
                price_precision,
                size_precision,
                clock,
                handler,
                config.time_bars_build_with_no_updates,
                config.time_bars_timestamp_on_close,
                config.time_bars_interval_type,
                time_bars_origin_offset,
                time_zone,
                config.time_bars_build_delay,
                skip_first_non_full_bar.unwrap_or(config.time_bars_skip_first_non_full_bar),
            ))
        } else {
            match bar_type.spec().aggregation {
                BarAggregation::Tick => Box::new(TickBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::TickImbalance => Box::new(TickImbalanceBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::TickRuns => Box::new(TickRunsBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::Volume => Box::new(VolumeBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::VolumeImbalance => Box::new(VolumeImbalanceBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::VolumeRuns => Box::new(VolumeRunsBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::Value => Box::new(ValueBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::ValueImbalance => Box::new(ValueImbalanceBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::ValueRuns => Box::new(ValueRunsBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    handler,
                )) as Box<dyn BarAggregator>,
                BarAggregation::Renko => Box::new(RenkoBarAggregator::new(
                    bar_type,
                    price_precision,
                    size_precision,
                    price_increment,
                    handler,
                )) as Box<dyn BarAggregator>,
                other => unreachable!(
                    "Unsupported internal bar aggregation dispatch for {other:?}; update `create_bar_aggregator`"
                ),
            }
        }
    }

    pub(super) fn create_bar_aggregator_for_key(
        &mut self,
        bar_type: BarType,
        request_id: Option<UUID4>,
        skip_first_non_full_bar: Option<bool>,
        time_zone: Option<TimeZone>,
        time_bars_origin_offset: Option<SignedDuration>,
    ) -> anyhow::Result<()> {
        let spec = bar_type.spec();
        anyhow::ensure!(
            !matches!(spec.price_type, PriceType::Mark | PriceType::Index)
                || spec.is_time_aggregated(),
            "Cannot aggregate {bar_type}: MARK and INDEX require time aggregation",
        );

        let key = bar_aggregator_key(bar_type, request_id);

        let (time_zone, time_bars_origin_offset) = self
            .resolve_and_validate_bar_aggregator_alignment(
                bar_type,
                request_id,
                time_zone,
                time_bars_origin_offset,
            )?;

        if self.bar_aggregators.contains_key(&key) {
            return Ok(());
        }

        let id = bar_type.instrument_id();

        let (price_precision, size_precision, price_increment) = {
            let cache = self.cache.borrow();
            if let Some(instrument) = cache.instrument(&id) {
                (
                    instrument.price_precision(),
                    instrument.size_precision(),
                    instrument.price_increment(),
                )
            } else if let Some(synthetic) = cache.synthetic(&id) {
                (
                    synthetic.price_precision,
                    synthetic_size().precision,
                    synthetic.price_increment,
                )
            } else {
                anyhow::bail!("Cannot start bar aggregation: no instrument found for {id}");
            }
        };

        let aggregator = self.create_bar_aggregator(
            bar_type,
            price_precision,
            size_precision,
            price_increment,
            skip_first_non_full_bar,
            time_zone,
            time_bars_origin_offset,
        );
        debug_assert_eq!(
            aggregator.bar_type(),
            key.0,
            "aggregator bar type must match its standardized key"
        );
        self.bar_aggregators
            .insert(key, Rc::new(RefCell::new(aggregator)));

        Ok(())
    }

    fn resolve_and_validate_bar_aggregator_alignment(
        &self,
        bar_type: BarType,
        request_id: Option<UUID4>,
        time_zone: Option<TimeZone>,
        time_bars_origin_offset: Option<SignedDuration>,
    ) -> anyhow::Result<(TimeZone, Option<SignedDuration>)> {
        let time_zone = match time_zone {
            Some(zone) => zone,
            None => get_timezone(self.config.time_bars_time_zone.as_deref().unwrap_or("UTC"))
                .context("invalid `time_bars_time_zone` configuration")?,
        };
        let time_bars_origin_offset = time_bars_origin_offset.or_else(|| {
            self.config
                .time_bars_origin_offset
                .get(&bar_type.spec().aggregation)
                .map(|duration| SignedDuration::try_from(*duration).unwrap_or_default())
        });

        let key = bar_aggregator_key(bar_type, request_id);
        if let Some(aggregator) = self.bar_aggregators.get(&key) {
            let aggregator = aggregator.borrow();
            if let Some(aggregator) = aggregator.as_any().downcast_ref::<TimeBarAggregator>() {
                anyhow::ensure!(
                    aggregator.time_zone() == &time_zone,
                    "Cannot reuse bar aggregator {bar_type} with a different time zone"
                );
                anyhow::ensure!(
                    aggregator.time_bars_origin_offset().unwrap_or_default()
                        == time_bars_origin_offset.unwrap_or_default(),
                    "Cannot reuse bar aggregator {bar_type} with a different time bars origin offset"
                );
            }
        }

        Ok((time_zone, time_bars_origin_offset))
    }

    fn start_bar_aggregation(&mut self, cmd: &SubscribeBars) -> anyhow::Result<()> {
        let bar_type = cmd
            .single_bar_type()
            .expect("native engine receives one bar type");
        let time_zone = time_zone_from_params(cmd.params.as_ref())?;
        let time_bars_origin_offset = origin_offset_from_params(cmd.params.as_ref())?;

        // Check before the aggregator starts, as a failed quote source subscription only logs
        ensure_valid_quote_bar_params(bar_type, None, cmd.params.as_ref(), &self.cache.borrow())?;

        let skip_first_non_full_bar = cmd
            .params
            .as_ref()
            .and_then(|params| params.get_bool("skip_first_non_full_bar"));
        self.create_bar_aggregator_for_key(
            bar_type,
            None,
            skip_first_non_full_bar,
            time_zone.clone(),
            time_bars_origin_offset,
        )?;
        let key = bar_aggregator_key(bar_type, None);

        if self
            .bar_aggregators
            .get(&key)
            .is_some_and(|aggregator| aggregator.borrow().is_running())
            && self.bar_aggregator_handlers.contains_key(&key)
        {
            // Engine-owned sources have one owner per bar aggregator.
            if !bar_type.instrument_id().is_synthetic()
                && let Some(source_command) = self
                    .subscriptions_bar_aggregation
                    .get(&bar_type.standard())
                    .and_then(|subscription| subscription.source.clone())
            {
                if let SubscribeCommand::Quotes(quotes) = &source_command
                    && quote_routing(
                        &quotes.instrument_ids,
                        quotes.client_id.as_ref(),
                        quotes.params.as_ref(),
                        &self.cache.borrow(),
                    )? == QuoteRouting::Spread
                {
                    self.subscribe_spread_quotes(quotes, false)?;
                } else {
                    self.retry_source_subscription(source_command);
                }
            }

            log::debug!("Reusing running bar aggregator for {bar_type}");
            return Ok(());
        }

        self.start_bar_aggregator(
            bar_type,
            None,
            skip_first_non_full_bar,
            time_zone,
            time_bars_origin_offset,
        )?;
        self.bar_aggregators_pending_stop.remove(&key);
        let source = self.subscribe_bar_aggregator(cmd);
        self.subscriptions_bar_aggregation.insert(
            bar_type.standard(),
            BarAggregationSubscription {
                command: cmd.clone(),
                source,
                started_ns: self.clock.borrow().timestamp_ns(),
            },
        );

        Ok(())
    }

    fn start_bar_aggregator(
        &mut self,
        bar_type: BarType,
        request_id: Option<UUID4>,
        skip_first_non_full_bar: Option<bool>,
        time_zone: Option<TimeZone>,
        time_bars_origin_offset: Option<SignedDuration>,
    ) -> anyhow::Result<()> {
        let key = bar_aggregator_key(bar_type, request_id);
        self.create_bar_aggregator_for_key(
            bar_type,
            request_id,
            skip_first_non_full_bar,
            time_zone,
            time_bars_origin_offset,
        )?;
        let aggregator = self
            .bar_aggregators
            .get(&key)
            .map(Rc::clone)
            .ok_or_else(|| anyhow::anyhow!("Cannot start bar aggregation for {bar_type}"))?;
        // A deferred aggregator is still replaying its request in historical mode, so live data
        // is held back and replayed once the request completes
        let defer_subscription_activation = request_id.is_none()
            && aggregator.borrow().is_running()
            && !self.bar_aggregator_handlers.contains_key(&key);

        if !self.bar_aggregator_handlers.contains_key(&key) {
            self.subscribe_bar_aggregator_handlers(
                key,
                bar_type,
                &aggregator,
                defer_subscription_activation,
            );
        }

        if defer_subscription_activation {
            return Ok(());
        }

        self.setup_bar_aggregator(bar_type, false, request_id)?;

        aggregator.borrow_mut().set_is_running(true);

        Ok(())
    }

    fn subscribe_bar_aggregator_handlers(
        &mut self,
        key: BarAggregatorKey,
        bar_type: BarType,
        aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>,
        defer: bool,
    ) {
        let bar_type_std = bar_type.standard();

        let warmup = defer.then(|| {
            let warmup = BarAggregatorWarmup::new(bar_type);

            // A request that warms this bar type from other data, such as source bars, holds none
            // of the data this subscription delivers.
            match self.bar_aggregator_warmups.entry(key) {
                Entry::Occupied(held) if discriminant(held.get()) == discriminant(&warmup) => {
                    &*held.into_mut()
                }
                entry => &*entry.insert_entry(warmup).into_mut(),
            }
        });

        let input = BarInput::from(bar_type);
        let subscription = match input {
            BarInput::Bar(source) => {
                let topic = switchboard::get_bars_topic(source);
                let buffer = warmup.and_then(Bar::warmup_buffer).cloned();

                let handler = TypedHandler::new(
                    BarBarHandler::new(aggregator, bar_type_std).with_warmup(buffer),
                );

                msgbus::subscribe_bars(topic.into(), handler.clone(), None);
                BarAggregatorSubscription::Bar { topic, handler }
            }
            BarInput::Trade => {
                let topic = switchboard::get_trades_topic(bar_type.instrument_id());
                let buffer = warmup.and_then(TradeTick::warmup_buffer).cloned();

                let handler = TypedHandler::new(
                    BarTradeHandler::new(aggregator, bar_type_std).with_warmup(buffer),
                );

                msgbus::subscribe_trades(
                    topic.into(),
                    handler.clone(),
                    Some(BAR_AGGREGATOR_PRIORITY),
                );
                BarAggregatorSubscription::Trade { topic, handler }
            }
            BarInput::Quote => {
                // Warn if imbalance/runs aggregation is wired to quotes (needs aggressor_side from trades)
                if matches!(
                    bar_type.spec().aggregation,
                    BarAggregation::TickImbalance
                        | BarAggregation::VolumeImbalance
                        | BarAggregation::ValueImbalance
                        | BarAggregation::TickRuns
                        | BarAggregation::VolumeRuns
                        | BarAggregation::ValueRuns
                ) {
                    log::warn!(
                        "Bar type {bar_type} uses imbalance/runs aggregation which requires trade \
                     data with `aggressor_side`, but `price_type` is not LAST so it will receive \
                     quote data: bars will not emit correctly",
                    );
                }

                let topic = switchboard::get_quotes_topic(bar_type.instrument_id());
                let buffer = warmup.and_then(QuoteTick::warmup_buffer).cloned();

                let handler = TypedHandler::new(
                    BarQuoteHandler::new(aggregator, bar_type_std).with_warmup(buffer),
                );

                msgbus::subscribe_quotes(
                    topic.into(),
                    handler.clone(),
                    Some(BAR_AGGREGATOR_PRIORITY),
                );
                BarAggregatorSubscription::Quote { topic, handler }
            }
            BarInput::Mark | BarInput::Index => {
                subscribe_reference_price(input, aggregator, bar_type, warmup)
            }
        };

        let live_start = self.resolve_live_start(bar_type);

        if let Some(aggregator) = aggregator
            .borrow_mut()
            .as_any_mut()
            .downcast_mut::<TimeBarAggregator>()
        {
            aggregator.set_subscription_source(!bar_type.is_composite());
            aggregator.set_live_start(live_start);
        }

        self.bar_aggregator_handlers.insert(key, vec![subscription]);
    }

    // A pending request replays into `bar_type` what its sources hold from the time they went live,
    // so live data starts for it with the earliest of them
    fn resolve_live_start(&self, bar_type: BarType) -> UnixNanos {
        let mut start = self.clock.borrow().timestamp_ns();
        let pending = self.request_bar_aggregations.values().find(|state| {
            state.update_subscriptions
                && state
                    .bar_types
                    .iter()
                    .any(|requested| requested.standard() == bar_type.standard())
        });
        let Some(state) = pending else {
            return start;
        };

        let requested = |source: BarType| {
            state
                .bar_types
                .iter()
                .copied()
                .find(|candidate| candidate.standard() == source)
        };
        let mut current = bar_type;

        // Requested bar types cannot form a circle
        while current.is_composite()
            && let Some(source) = requested(current.composite().standard())
        {
            if let Some(subscription) = self.subscriptions_bar_aggregation.get(&source.standard()) {
                start = start.min(subscription.started_ns);
            }

            current = source;
        }

        start
    }

    fn subscribe_bar_aggregator(&mut self, cmd: &SubscribeBars) -> Option<SubscribeCommand> {
        let subscribe = self.bar_aggregator_source_command(cmd)?;
        self.execute(DataCommand::Subscribe(subscribe.clone()));
        Some(subscribe)
    }

    fn bar_aggregator_source_command(&self, cmd: &SubscribeBars) -> Option<SubscribeCommand> {
        let bar_type = cmd
            .single_bar_type()
            .expect("native engine receives one bar type");
        let key = bar_aggregator_key(bar_type, None);
        if !self.bar_aggregators.contains_key(&key) {
            log::error!("Cannot subscribe bar aggregator: no aggregator found for {bar_type}");
            return None;
        }

        let instrument_id = bar_type.instrument_id();
        let command_id = UUID4::new();
        let correlation_id = Some(cmd.command_id);
        let params = cmd.params.clone();
        let (client, venue, ts) = (cmd.client_id, cmd.venue, cmd.ts_init);

        let source = match BarInput::from(bar_type) {
            BarInput::Bar(source) if source.is_externally_aggregated() => {
                SubscribeCommand::Bars(SubscribeBars::new(
                    source,
                    client,
                    venue,
                    command_id,
                    ts,
                    correlation_id,
                    params,
                ))
            }
            BarInput::Bar(_) => return None,
            BarInput::Quote => SubscribeCommand::Quotes(SubscribeQuotes::new(
                instrument_id,
                client,
                venue,
                command_id,
                ts,
                correlation_id,
                params,
            )),
            BarInput::Trade => SubscribeCommand::Trades(SubscribeTrades::new(
                instrument_id,
                client,
                venue,
                command_id,
                ts,
                correlation_id,
                params,
            )),
            BarInput::Mark => SubscribeCommand::MarkPrices(SubscribeMarkPrices::new(
                instrument_id,
                client,
                venue,
                command_id,
                ts,
                correlation_id,
                params,
            )),
            BarInput::Index => SubscribeCommand::IndexPrices(SubscribeIndexPrices::new(
                instrument_id,
                client,
                venue,
                command_id,
                ts,
                correlation_id,
                params,
            )),
        };

        Some(source)
    }

    /// Sets up a bar aggregator.
    ///
    /// This method handles historical mode, message bus subscriptions, and time bar aggregator setup.
    pub(super) fn setup_bar_aggregator(
        &self,
        bar_type: BarType,
        historical: bool,
        request_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let key = bar_aggregator_key(bar_type, request_id);

        let aggregator = self.bar_aggregators.get(&key).ok_or_else(|| {
            anyhow::anyhow!("Cannot setup bar aggregator: no aggregator found for {bar_type}")
        })?;

        if !historical {
            self.close_warmup_intervals(aggregator);
        }

        // Set historical mode and handler
        let cache = Rc::clone(&self.cache);
        let validate_sequence = self.config.validate_data_sequence;
        let publish = !historical;

        let handler: Box<dyn FnMut(Bar)> = Box::new(move |bar: Bar| {
            process_engine_bar(&cache, validate_sequence, publish, bar);
        });

        aggregator
            .borrow_mut()
            .set_historical_mode(historical, handler);

        // For TimeBarAggregator, set clock and start timer
        if bar_type.spec().is_time_aggregated() {
            use nautilus_common::clock::VirtualClock;

            if historical {
                // Each aggregator gets its own independent clock
                let test_clock = Rc::new(RefCell::new(VirtualClock::new()));
                aggregator.borrow_mut().set_clock(test_clock);
                // Set weak reference for historical mode (start_timer called later from preprocess_historical_events)
                // Store weak reference so start_timer can use it when called later
                let aggregator_weak = Rc::downgrade(aggregator);
                aggregator.borrow_mut().set_aggregator_weak(aggregator_weak);
            } else {
                aggregator.borrow_mut().set_clock(Rc::clone(&self.clock));

                // A stopped engine re-arms live timers in `start`, but time bar source cycle
                // detection still needs the self-reference that starting the timer would set
                if self.is_stopped {
                    let aggregator_weak = Rc::downgrade(aggregator);
                    let mut aggregator = aggregator.borrow_mut();
                    // The warmup timer must not mark the interval `start` opens as tracked
                    aggregator.stop();
                    aggregator.set_aggregator_weak(aggregator_weak);

                    if let Some(aggregator) =
                        aggregator.as_any_mut().downcast_mut::<TimeBarAggregator>()
                    {
                        aggregator.restore_skip_first_bar();
                    }
                } else {
                    aggregator
                        .borrow_mut()
                        .start_timer(Some(Rc::clone(aggregator)));
                }
            }
        }

        if !historical && request_id.is_none() {
            self.connect_time_bar_sources(bar_type);
        }

        Ok(())
    }

    /// Closes the intervals warmup left open past their close, sources first, so a dependent
    /// receives its source's bar while it is still historical.
    fn close_warmup_intervals(&self, aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>) {
        let mut chain = vec![Rc::clone(aggregator)];
        let mut current = Rc::clone(aggregator);

        loop {
            let source = current
                .borrow()
                .as_any()
                .downcast_ref::<TimeBarAggregator>()
                .and_then(TimeBarAggregator::warmup_source);

            // A running source is live, or replays a request that still adds to its interval.
            // Requested bar types can also name each other as sources.
            let Some(source) = source.filter(|source| {
                !source.borrow().is_running() && !chain.iter().any(|item| Rc::ptr_eq(item, source))
            }) else {
                break;
            };

            chain.push(Rc::clone(&source));
            current = source;
        }

        let now = self.clock.borrow().timestamp_ns();
        // Live data reaches the sources from the same time as the aggregator which starts
        let live_start = aggregator
            .borrow()
            .as_any()
            .downcast_ref::<TimeBarAggregator>()
            .and_then(TimeBarAggregator::live_start)
            .unwrap_or(now);

        // A source's close can advance its dependents, so all of them need the live start first
        for aggregator in &chain {
            if let Some(aggregator) = aggregator
                .borrow_mut()
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
            {
                aggregator.set_live_start(live_start);
            }
        }

        for aggregator in chain.iter().rev() {
            if let Some(aggregator) = aggregator
                .borrow_mut()
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
            {
                aggregator.close_warmup_interval(now);
            }
        }

        self.flush_finished_warmup_bars();
    }

    // No more warmup data reaches an aggregator which is not running, so its deferred close is
    // complete. A flushed bar can in turn defer the close of a further dependent
    fn flush_finished_warmup_bars(&self) {
        loop {
            let mut flushed = false;

            for aggregator in self.bar_aggregators.values() {
                let mut aggregator = aggregator.borrow_mut();

                if !aggregator.is_running()
                    && let Some(aggregator) =
                        aggregator.as_any_mut().downcast_mut::<TimeBarAggregator>()
                    && aggregator.historical_mode
                {
                    flushed |= aggregator.flush_pending_historical_bar();
                }
            }

            if !flushed {
                break;
            }
        }
    }

    fn connect_time_bar_sources(&self, bar_type: BarType) {
        // The bar type being set up has no retained subscription yet
        let live = |source: BarType| {
            if source == bar_type.standard() {
                Some(bar_type)
            } else {
                self.subscribed_bar_type(source)
            }
        };
        let targets = self
            .subscriptions_bar_aggregation
            .keys()
            .copied()
            .filter_map(|key| self.subscribed_bar_type(key))
            .chain(std::iter::once(bar_type));

        for target in targets {
            if !target.spec().is_time_aggregated() {
                continue;
            }

            let Some(source) = time_bar_source_path(target, live)
                .and_then(|path| path.last().copied())
                .and_then(|source| self.bar_aggregators.get(&bar_aggregator_key(source, None)))
            else {
                continue;
            };

            let Some(aggregator) = self.bar_aggregators.get(&bar_aggregator_key(target, None))
            else {
                continue;
            };

            if let Some(aggregator) = aggregator
                .borrow_mut()
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
            {
                aggregator.set_timer_source(Rc::downgrade(source));
            }
        }
    }

    pub(super) fn clear_bar_aggregators(&mut self) {
        let keys: Vec<BarAggregatorKey> = self.bar_aggregators.keys().copied().collect();
        for (bar_type, request_id) in keys {
            if let Err(e) = self.stop_bar_aggregator(bar_type, request_id) {
                log::error!("Error stopping bar aggregator during reset for {bar_type}: {e}");
            }
        }

        self.subscriptions_bar_aggregation.clear();
    }

    pub(super) fn stop_bar_aggregator(
        &mut self,
        bar_type: BarType,
        request_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let key = bar_aggregator_key(bar_type, request_id);

        let aggregator = self.bar_aggregators.shift_remove(&key).ok_or_else(|| {
            anyhow::anyhow!("Cannot stop bar aggregator: no aggregator to stop for {bar_type}")
        })?;

        aggregator.borrow_mut().stop();
        self.bar_aggregators_pending_stop.remove(&key);
        self.unsubscribe_bar_aggregator_handlers(&key);
        self.bar_aggregator_warmups.remove(&key);

        Ok(())
    }

    fn unsubscribe_bar_aggregator_handlers(&mut self, key: &BarAggregatorKey) {
        // The held data belongs to the released subscription, the history to the request
        if let Some(warmup) = self.bar_aggregator_warmups.get(key) {
            warmup.drop_held();
        }

        // Unsubscribe any registered message handlers
        if let Some(subs) = self.bar_aggregator_handlers.remove(key) {
            for sub in subs {
                sub.unsubscribe();
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum BarInput {
    Bar(BarType),
    Quote,
    Trade,
    Mark,
    Index,
}

impl From<BarType> for BarInput {
    fn from(bar_type: BarType) -> Self {
        if bar_type.is_composite() {
            return Self::Bar(bar_type.composite());
        }

        match bar_type.spec().price_type {
            PriceType::Bid | PriceType::Ask | PriceType::Mid => Self::Quote,
            PriceType::Last => Self::Trade,
            PriceType::Mark => Self::Mark,
            PriceType::Index => Self::Index,
        }
    }
}

pub(super) fn ensure_historical_bar_source(bar_type: BarType) -> anyhow::Result<()> {
    anyhow::ensure!(
        !bar_type.is_internally_aggregated()
            || !matches!(BarInput::from(bar_type), BarInput::Mark | BarInput::Index),
        "Cannot request {bar_type}: historical MARK and INDEX aggregation requires source bars",
    );
    Ok(())
}

fn subscribe_reference_price(
    input: BarInput,
    aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>,
    bar_type: BarType,
    warmup: Option<&BarAggregatorWarmup>,
) -> BarAggregatorSubscription {
    let volume = reference_bar_volume(aggregator.borrow().as_ref());
    let aggregator = Rc::downgrade(aggregator);
    let buffer = warmup.and_then(ReferencePrice::warmup_buffer).cloned();

    let update = move |value, ts_init| {
        let update = ReferencePrice { value, ts_init };

        if buffer.as_ref().is_some_and(|buffer| buffer.hold(&update)) {
            return;
        }

        if let Some(aggregator) = aggregator.upgrade() {
            aggregator.borrow_mut().update(value, volume, ts_init);
        }
    };

    let priority = Some(BAR_AGGREGATOR_PRIORITY);

    match input {
        BarInput::Mark => {
            let topic = switchboard::get_mark_price_topic(bar_type.instrument_id());

            let handler = TypedHandler::from(move |mark: &MarkPriceUpdate| {
                update(mark.value, mark.ts_init);
            });

            msgbus::subscribe_mark_prices(topic.into(), handler.clone(), priority);
            BarAggregatorSubscription::Mark { topic, handler }
        }
        BarInput::Index => {
            let topic = switchboard::get_index_price_topic(bar_type.instrument_id());

            let handler = TypedHandler::from(move |index: &IndexPriceUpdate| {
                update(index.value, index.ts_init);
            });

            msgbus::subscribe_index_prices(topic.into(), handler.clone(), priority);
            BarAggregatorSubscription::Index { topic, handler }
        }
        _ => unreachable!("only reference price inputs have quantity-free updates"),
    }
}

fn reference_bar_volume(aggregator: &dyn BarAggregator) -> Quantity {
    aggregator
        .as_any()
        .downcast_ref::<TimeBarAggregator>()
        .expect("reference prices only feed time bar aggregators")
        .zero_volume()
}

#[derive(Clone, Debug)]
pub(super) struct BarAggregationSubscription {
    pub(super) command: SubscribeBars,
    pub(super) source: Option<SubscribeCommand>,
    /// The engine time of the subscription, which the time on `command` can precede.
    pub(super) started_ns: UnixNanos,
}

/// Read-only view of an active internal bar aggregation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarAggregationSnapshot {
    /// The standard bar type used for published bars.
    pub bar_type: BarType,
    /// The current OHLCV, if the aggregator has a bar in progress.
    /// For time bars, `ts_event` follows the configured open or close convention
    /// and `ts_init` is the scheduled close. Other bars use the last input's `ts_init` for both.
    pub forming: Option<Bar>,
    /// The scheduled time-bar close on the engine clock, including any build delay.
    pub next_close: Option<UnixNanos>,
}

/// Identifies a bar aggregator instance.
///
/// Live subscriptions key on `(bar_type.standard(), None)`. Request-scoped
/// aggregators carrying a `request_id` key on `(bar_type.standard(), Some(id))`
/// so they can run alongside a live aggregator on the same bar type.
pub(crate) type BarAggregatorKey = (BarType, Option<UUID4>);

#[inline]
pub(crate) fn bar_aggregator_key(bar_type: BarType, request_id: Option<UUID4>) -> BarAggregatorKey {
    (bar_type.standard(), request_id)
}

/// Returns the internal bar types which `bar_type` aggregates from, up to its nearest time bar,
/// which is last.
///
/// `find` resolves a standard bar type to the bar type which names its source. Returns `None`
/// without a time bar upstream.
fn time_bar_source_path(
    bar_type: BarType,
    find: impl Fn(BarType) -> Option<BarType>,
) -> Option<Vec<BarType>> {
    let mut path = Vec::new();
    let mut current = bar_type;

    while current.is_composite() && current.composite().is_internally_aggregated() {
        let source = current.composite().standard();

        // Bar types can name each other in a circle
        if path.contains(&source) {
            break;
        }

        path.push(source);

        if source.spec().is_time_aggregated() {
            return Some(path);
        }

        current = find(source)?;
    }

    None
}

/// Returns `bar_types` ordered so that every composite follows the bar type it aggregates from.
///
/// Bar types at the same depth of the chain keep their original order.
fn sources_before_dependents(bar_types: &[BarType]) -> Vec<BarType> {
    // Depth is bounded by the number of bar types so a cyclic chain cannot loop
    let depth = |bar_type: &BarType| {
        let mut depth = 0;
        let mut current = *bar_type;

        while current.is_composite() && depth < bar_types.len() {
            let Some(source) = bar_types
                .iter()
                .find(|candidate| candidate.standard() == current.composite().standard())
            else {
                break;
            };
            current = *source;
            depth += 1;
        }

        depth
    };

    let mut ordered = bar_types.to_vec();
    ordered.sort_by_cached_key(depth);
    ordered
}

/// The live data a bar aggregator holds while it replays a request's history, and the record of
/// that history that drops the held copies.
///
/// A request with `update_subscriptions` creates it, a subscription that delivers other data
/// replaces it, and it lives until the request completes.
#[derive(Debug)]
pub(super) enum BarAggregatorWarmup {
    Bar(WarmupBuffer<Bar>),
    Trade(WarmupBuffer<TradeTick>),
    Quote(WarmupBuffer<QuoteTick>),
    Reference(WarmupBuffer<ReferencePrice>),
}

impl BarAggregatorWarmup {
    /// Creates the warm-up for the data that `bar_type` aggregates.
    pub(super) fn new(bar_type: BarType) -> Self {
        match BarInput::from(bar_type) {
            BarInput::Bar(_) => Self::Bar(WarmupBuffer::new()),
            BarInput::Trade => Self::Trade(WarmupBuffer::new()),
            BarInput::Quote => Self::Quote(WarmupBuffer::new()),
            BarInput::Mark | BarInput::Index => Self::Reference(WarmupBuffer::new()),
        }
    }

    /// Drops the held data and keeps holding.
    pub(super) fn drop_held(&self) {
        match self {
            Self::Bar(buffer) => buffer.drop_held(),
            Self::Trade(buffer) => buffer.drop_held(),
            Self::Quote(buffer) => buffer.drop_held(),
            Self::Reference(buffer) => buffer.drop_held(),
        }
    }

    /// Ends the warm-up and feeds the held data the history did not deliver to `aggregator` in
    /// arrival order.
    pub(super) fn release(&self, aggregator: &mut dyn BarAggregator) {
        match self {
            Self::Bar(buffer) => replay(buffer, aggregator, true, |aggregator, bar| {
                aggregator.handle_bar(bar);
            }),
            Self::Trade(buffer) => replay(buffer, aggregator, false, |aggregator, trade| {
                aggregator.handle_trade(trade);
            }),
            Self::Quote(buffer) => replay(buffer, aggregator, false, |aggregator, quote| {
                aggregator.handle_quote(quote);
            }),
            Self::Reference(buffer) => {
                let volume = reference_bar_volume(aggregator);
                replay(buffer, aggregator, false, |aggregator, price| {
                    aggregator.update(price.value, volume, price.ts_init);
                });
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ReferencePrice {
    value: Price,
    ts_init: UnixNanos,
}

impl HasTsInit for ReferencePrice {
    fn ts_init(&self) -> UnixNanos {
        self.ts_init
    }
}

impl WarmupData for ReferencePrice {
    type Key = ();

    fn warmup_key(&self) -> Option<Self::Key> {
        None
    }

    fn warmup_buffer(warmup: &BarAggregatorWarmup) -> Option<&WarmupBuffer<Self>> {
        match warmup {
            BarAggregatorWarmup::Reference(buffer) => Some(buffer),
            _ => None,
        }
    }
}

fn replay<T: WarmupData>(
    buffer: &WarmupBuffer<T>,
    aggregator: &mut dyn BarAggregator,
    completed_bar: bool,
    handle: impl Fn(&mut dyn BarAggregator, T),
) {
    for released in buffer.release() {
        match released {
            Released::Replay(item) => handle(aggregator, item),
            Released::Skip(ts_init) => aggregator.skip_update(ts_init, completed_bar),
        }
    }
}

/// Typed subscription for bar aggregator handlers.
///
/// Stores the topic and handler for each data type so we can properly
/// unsubscribe from the typed routers.
#[derive(Clone)]
pub enum BarAggregatorSubscription {
    Bar {
        topic: MStr<Topic>,
        handler: TypedHandler<Bar>,
    },
    Trade {
        topic: MStr<Topic>,
        handler: TypedHandler<TradeTick>,
    },
    Quote {
        topic: MStr<Topic>,
        handler: TypedHandler<QuoteTick>,
    },
    Mark {
        topic: MStr<Topic>,
        handler: TypedHandler<MarkPriceUpdate>,
    },
    Index {
        topic: MStr<Topic>,
        handler: TypedHandler<IndexPriceUpdate>,
    },
}

impl BarAggregatorSubscription {
    pub(super) fn unsubscribe(self) {
        match self {
            Self::Bar { topic, handler } => msgbus::unsubscribe_bars(topic.into(), &handler),
            Self::Trade { topic, handler } => msgbus::unsubscribe_trades(topic.into(), &handler),
            Self::Quote { topic, handler } => msgbus::unsubscribe_quotes(topic.into(), &handler),
            Self::Mark { topic, handler } => {
                msgbus::unsubscribe_mark_prices(topic.into(), &handler);
            }
            Self::Index { topic, handler } => {
                msgbus::unsubscribe_index_prices(topic.into(), &handler);
            }
        }
    }
}

impl Debug for BarAggregatorSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, topic, handler_id) = match self {
            Self::Bar { topic, handler } => ("Bar", topic, handler.id()),
            Self::Trade { topic, handler } => ("Trade", topic, handler.id()),
            Self::Quote { topic, handler } => ("Quote", topic, handler.id()),
            Self::Mark { topic, handler } => ("Mark", topic, handler.id()),
            Self::Index { topic, handler } => ("Index", topic, handler.id()),
        };

        f.debug_struct(name)
            .field("topic", topic)
            .field("handler_id", &handler_id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use ahash::AHashSet;
    use indexmap::IndexMap;
    use jiff::Timestamp;
    use nautilus_common::{
        cache::Cache,
        clock::{Clock, VirtualClock},
        messages::data::SubscribeBars,
        msgbus::MessageBus,
    };
    use nautilus_core::{UUID4, UnixNanos, datetime::get_timezone};
    use nautilus_model::{
        data::{Bar, BarType},
        enums::BarAggregation,
        identifiers::TraderId,
        instruments::{InstrumentAny, stubs::audusd_sim},
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::{
        BarAggregationSnapshot, RequestBarAggregation, bar_aggregator_key,
        request_bar_aggregation_from_params, sources_before_dependents, time_zone_from_params,
    };
    use crate::engine::{DataEngine, config::DataEngineConfig};

    #[rstest]
    fn test_snapshot_omits_non_time_bar_during_shared_history() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let mut engine = DataEngine::new(clock, cache, None);
        let bar_type = BarType::from("AUD/USD.SIM-3-TICK-LAST-INTERNAL");

        let request = RequestBarAggregation {
            bar_types: vec![bar_type],
            update_subscriptions: true,
            disable_build_with_no_updates: false,
            skip_first_non_full_bar: None,
            time_zone: None,
            time_bars_origin_offset: None,
            requested_ns: UnixNanos::default(),
            end_ns: None,
            unfetched: AHashSet::new(),
        };

        let request_id = UUID4::new();
        engine
            .prepare_request_bar_aggregators_from_state(request_id, &request)
            .unwrap();
        engine.bar_aggregators[&bar_aggregator_key(bar_type, None)]
            .borrow_mut()
            .update(Price::from("0.65000"), Quantity::from(2), 10.into());

        let snapshots = engine
            .bar_aggregation_snapshots(bar_type.instrument_id())
            .collect::<Vec<_>>();
        assert_eq!(snapshots, []);
    }

    #[rstest]
    fn test_snapshot_at_epoch_reports_first_valid_close() {
        let _msgbus = MessageBus::new(TraderId::new("TESTER-001"), UUID4::new(), None, None)
            .register_message_bus();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let mut engine = DataEngine::new(clock, cache, None);
        let bar_type = BarType::from("AUD/USD.SIM-1-SECOND-LAST-INTERNAL");
        let instrument_id = bar_type.instrument_id();

        let cmd = SubscribeBars::new(
            bar_type,
            None,
            Some(instrument_id.venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        engine.subscribe_bars(&cmd).unwrap();

        let snapshots = engine
            .bar_aggregation_snapshots(instrument_id)
            .collect::<Vec<_>>();
        assert_eq!(
            snapshots,
            [BarAggregationSnapshot {
                bar_type,
                forming: None,
                next_close: Some(1_000_000_000.into())
            }]
        );
    }

    #[rstest]
    fn test_snapshot_reads_next_calendar_close_after_gap() {
        let _msgbus = MessageBus::new(TraderId::new("TESTER-001"), UUID4::new(), None, None)
            .register_message_bus();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let start = UnixNanos::from("2026-01-15T00:00:00Z".parse::<Timestamp>().unwrap());
        let late = UnixNanos::from("2026-03-15T00:00:00Z".parse::<Timestamp>().unwrap());
        let next_close = UnixNanos::from("2026-04-01T00:00:00Z".parse::<Timestamp>().unwrap());
        clock.borrow_mut().set_time(start);
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let mut engine = DataEngine::new(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>, cache, None);
        let bar_type = BarType::from("AUD/USD.SIM-1-MONTH-LAST-INTERNAL");
        let instrument_id = bar_type.instrument_id();

        let cmd = SubscribeBars::new(
            bar_type,
            None,
            Some(instrument_id.venue),
            UUID4::new(),
            start,
            None,
            None,
        );

        engine.subscribe_bars(&cmd).unwrap();

        let events = clock.borrow_mut().advance_time(late, true);
        let handlers = clock.borrow().match_handlers(events);
        for handler in handlers {
            handler.callback.call(handler.event);
        }

        let snapshots = engine
            .bar_aggregation_snapshots(instrument_id)
            .collect::<Vec<_>>();
        assert_eq!(
            snapshots,
            [BarAggregationSnapshot {
                bar_type,
                forming: None,
                next_close: Some(next_close)
            }]
        );
    }

    #[rstest]
    #[case::utc_default(None, None, "2026-11-02T00:00:00Z")]
    #[case::config(Some("America/New_York"), None, "2026-11-02T05:00:00Z")]
    #[case::utc_override(Some("America/New_York"), Some("UTC"), "2026-11-02T00:00:00Z")]
    fn test_calendar_zone_precedence_and_reuse(
        #[case] config_zone: Option<&str>,
        #[case] override_zone: Option<&str>,
        #[case] expected: &str,
    ) {
        let _msgbus = MessageBus::new(TraderId::new("TESTER-001"), UUID4::new(), None, None)
            .register_message_bus();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(
            "2026-11-01T12:00:00Z".parse::<Timestamp>().unwrap(),
        ));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let config = DataEngineConfig::builder()
            .maybe_time_bars_time_zone(config_zone.map(str::to_owned))
            .time_bars_skip_first_non_full_bar(true)
            .build();
        let mut engine = DataEngine::new(
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            Rc::clone(&cache),
            Some(config),
        );
        let bar_type = BarType::from("AUD/USD.SIM-1-DAY-LAST-INTERNAL");
        let mut params = IndexMap::from([(
            "skip_first_non_full_bar".to_owned(),
            serde_json::json!(false),
        )]);

        if let Some(zone) = override_zone {
            params.insert("time_zone".to_owned(), serde_json::json!(zone));
        }

        let cmd = SubscribeBars::new(
            bar_type,
            None,
            Some(bar_type.instrument_id().venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(nautilus_core::Params::new(params)),
        );
        engine.subscribe_bars(&cmd).unwrap();
        engine.subscribe_bars(&cmd).unwrap();
        let mut params = IndexMap::clone(cmd.params.as_ref().unwrap());
        params.insert("time_zone".to_owned(), serde_json::json!("Asia/Tokyo"));

        let cmd = SubscribeBars {
            params: Some(nautilus_core::Params::new(params)),
            ..cmd
        };

        let e = engine.subscribe_bars(&cmd).unwrap_err();

        // Request-local instances can use another zone without replacing the live instance
        engine
            .create_bar_aggregator_for_key(
                bar_type,
                Some(UUID4::new()),
                None,
                Some(get_timezone("Asia/Tokyo").unwrap()),
                None,
            )
            .unwrap();
        assert_eq!(
            e.to_string(),
            format!("Cannot reuse bar aggregator {bar_type} with a different time zone")
        );
        let close = UnixNanos::from(expected.parse::<Timestamp>().unwrap());
        assert_eq!(
            clock.borrow().next_time_ns(&format!("TIME_BAR_{bar_type}")),
            Some(close)
        );
        let instrument_id = bar_type.instrument_id();
        let waiting = engine
            .bar_aggregation_snapshots(instrument_id)
            .collect::<Vec<_>>();
        let now = clock.borrow().timestamp_ns();
        let aggregator = engine
            .bar_aggregators
            .get(&bar_aggregator_key(bar_type, None))
            .unwrap();
        let price = Price::from("0.65000");
        let size = Quantity::from(2);
        let mut aggregator = aggregator.borrow_mut();
        aggregator.update(price, size, now);
        let busy = engine
            .bar_aggregation_snapshots(instrument_id)
            .collect::<Vec<_>>();
        drop(aggregator);
        let forming = engine
            .bar_aggregation_snapshots(instrument_id)
            .collect::<Vec<_>>();

        let events = clock.borrow_mut().advance_time(close, true);
        let handlers = clock.borrow().match_handlers(events);
        for handler in handlers {
            handler.callback.call(handler.event);
        }

        let bar = Bar::new(bar_type, price, price, price, price, size, close, close);
        assert_eq!(
            waiting,
            [BarAggregationSnapshot {
                bar_type,
                forming: None,
                next_close: Some(close)
            }]
        );
        assert_eq!(busy, []);
        assert_eq!(
            forming,
            [BarAggregationSnapshot {
                bar_type,
                forming: Some(bar),
                next_close: Some(close)
            }]
        );
        assert_eq!(cache.borrow().bar(&bar_type).copied(), Some(bar));
    }

    #[rstest]
    #[case::default(None, None, Some(0), Some(5_000_000_000), 15_000_000_000)]
    #[case::zero_equivalent(None, Some(0), None, Some(4_000_000_000), 15_000_000_000)]
    #[case::config(
        Some(1_000_000_000),
        None,
        Some(1_000_000_000),
        Some(4_000_000_000),
        11_000_000_000
    )]
    #[case::override_config(
        Some(1_000_000_000),
        Some(2_000_000_000),
        Some(2_000_000_000),
        Some(4_000_000_000),
        12_000_000_000
    )]
    #[case::override_zero(Some(1_000_000_000), Some(0), Some(0), None, 15_000_000_000)]
    #[case::negative(None, Some(-2_000_000_000), Some(-2_000_000_000), Some(4_000_000_000), 13_000_000_000)]
    fn test_time_bars_origin_offset_precedence_and_reuse(
        #[case] config_offset: Option<u64>,
        #[case] offset: Option<i64>,
        #[case] equivalent_offset: Option<i64>,
        #[case] conflicting_offset: Option<i64>,
        #[case] close: u64,
    ) {
        let _msgbus = MessageBus::new(TraderId::new("TESTER-001"), UUID4::new(), None, None)
            .register_message_bus();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let now = UnixNanos::from(10_500_000_000);
        clock.borrow_mut().set_time(now);
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let config = DataEngineConfig::builder()
            .time_bars_origin_offset(
                config_offset
                    .map(|nanos| {
                        (
                            BarAggregation::Second,
                            std::time::Duration::from_nanos(nanos),
                        )
                    })
                    .into_iter()
                    .collect(),
            )
            .build();
        let mut engine = DataEngine::new(
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            Rc::clone(&cache),
            Some(config),
        );
        let bar_type = BarType::from("AUD/USD.SIM-5-SECOND-LAST-INTERNAL");
        let subscribe = |offset: Option<i64>| {
            let params = offset.map(|offset| {
                nautilus_core::Params::new(
                    [("origin_offset".to_owned(), serde_json::json!(offset))].into(),
                )
            });
            SubscribeBars::new(
                bar_type,
                None,
                Some(bar_type.instrument_id().venue),
                UUID4::new(),
                now,
                None,
                params,
            )
        };
        engine.subscribe_bars(&subscribe(offset)).unwrap();
        let key = bar_aggregator_key(bar_type, None);
        let aggregator = Rc::clone(&engine.bar_aggregators[&key]);
        aggregator
            .borrow_mut()
            .update(Price::from("0.65000"), Quantity::from(2), now);
        engine
            .subscribe_bars(&subscribe(equivalent_offset))
            .unwrap();
        let error = engine
            .subscribe_bars(&subscribe(conflicting_offset))
            .unwrap_err();
        aggregator.borrow_mut().update(
            Price::from("0.65010"),
            Quantity::from(3),
            (close - 1).into(),
        );

        let close = UnixNanos::from(close);
        let events = clock.borrow_mut().advance_time(close, true);
        let handlers = clock.borrow().match_handlers(events);
        for handler in handlers {
            handler.callback.call(handler.event);
        }
        let expected = Bar::new(
            bar_type,
            Price::from("0.65000"),
            Price::from("0.65010"),
            Price::from("0.65000"),
            Price::from("0.65010"),
            Quantity::from(5),
            close,
            close,
        );
        assert_eq!(
            error.to_string(),
            format!(
                "Cannot reuse bar aggregator {bar_type} with a different time bars origin offset"
            )
        );
        assert!(Rc::ptr_eq(&aggregator, &engine.bar_aggregators[&key]));
        assert_eq!(cache.borrow().bars(&bar_type), Some(vec![expected]));
    }

    #[rstest]
    #[case::string(serde_json::json!("1m"))]
    #[case::fractional(serde_json::json!(1.5))]
    #[case::out_of_range(serde_json::json!(u64::MAX))]
    #[case::null(serde_json::Value::Null)]
    #[case::boolean(serde_json::json!(true))]
    fn test_origin_offset_parameter_rejects_invalid_value(#[case] value: serde_json::Value) {
        let bar_type = BarType::from("AUD/USD.SIM-5-SECOND-LAST-INTERNAL");
        let params: nautilus_core::Params = serde_json::from_value(serde_json::json!({
            "bar_types": [bar_type.to_string()],
            "origin_offset": value,
        }))
        .unwrap();
        let expected =
            "`origin_offset` parameter must be a signed 64-bit integer number of nanoseconds";
        assert_eq!(
            request_bar_aggregation_from_params(Some(&params))
                .unwrap_err()
                .to_string(),
            expected,
        );
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut engine = DataEngine::new(clock, cache, None);
        let cmd = SubscribeBars::new(
            bar_type,
            None,
            Some(bar_type.instrument_id().venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        );
        assert_eq!(
            engine.subscribe_bars(&cmd).unwrap_err().to_string(),
            expected
        );
    }

    #[rstest]
    fn test_origin_offset_request_reuse_rejects_before_initializing_other_aggregators() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let mut engine = DataEngine::new(clock, Rc::clone(&cache), None);
        let bar_type = BarType::from("AUD/USD.SIM-5-SECOND-LAST-INTERNAL");
        let other = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-INTERNAL");
        let state = |bar_types: Vec<BarType>, offset: i64, update_subscriptions: bool| {
            let params: nautilus_core::Params = serde_json::from_value(serde_json::json!({
                "bar_types": bar_types.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "update_subscriptions": update_subscriptions,
                "origin_offset": offset,
            }))
            .unwrap();
            request_bar_aggregation_from_params(Some(&params))
                .unwrap()
                .unwrap()
        };
        let id = UUID4::new();
        engine
            .prepare_request_bar_aggregators_from_state(id, &state(vec![bar_type], 0, true))
            .unwrap();
        let key = bar_aggregator_key(bar_type, None);
        let aggregator = Rc::clone(&engine.bar_aggregators[&key]);
        aggregator.borrow_mut().update(
            Price::from("0.65000"),
            Quantity::from(2),
            10_500_000_000.into(),
        );
        engine.cleanup_request_bar_aggregators(&id);
        let expected = Bar::new(
            bar_type,
            Price::from("0.65000"),
            Price::from("0.65000"),
            Price::from("0.65000"),
            Price::from("0.65000"),
            Quantity::from(2),
            15_000_000_000.into(),
            15_000_000_000.into(),
        );
        assert_eq!(aggregator.borrow().bar_forming(), Some(expected));

        let error = engine
            .prepare_request_bar_aggregators_from_state(
                id,
                &state(vec![other, bar_type], 2_000_000_000, true),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Cannot reuse bar aggregator {bar_type} with a different time bars origin offset"
            )
        );
        assert_eq!(engine.bar_aggregators.len(), 1);
        assert!(!engine.request_bar_aggregations.contains_key(&id));
        assert!(!aggregator.borrow().is_running());
        assert_eq!(aggregator.borrow().bar_forming(), Some(expected));
        assert_eq!(cache.borrow().bars(&bar_type), None);

        engine
            .prepare_request_bar_aggregators_from_state(
                id,
                &state(vec![bar_type], 2_000_000_000, false),
            )
            .unwrap();
        assert_eq!(engine.bar_aggregators.len(), 2);
        engine.cleanup_request_bar_aggregators(&id);
        engine
            .prepare_request_bar_aggregators_from_state(id, &state(vec![bar_type], 0, true))
            .unwrap();
        assert!(Rc::ptr_eq(&aggregator, &engine.bar_aggregators[&key]));
    }

    #[rstest]
    #[case::in_flight(false)]
    #[case::completed(true)]
    fn test_origin_offset_subscription_after_shared_request(#[case] completed: bool) {
        let _msgbus = MessageBus::new(TraderId::new("TESTER-001"), UUID4::new(), None, None)
            .register_message_bus();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let now = UnixNanos::from(12_500_000_000);
        clock.borrow_mut().set_time(now);
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let mut engine = DataEngine::new(
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            Rc::clone(&cache),
            None,
        );
        let bar_type = BarType::from("AUD/USD.SIM-5-SECOND-LAST-INTERNAL");
        let params: nautilus_core::Params = serde_json::from_value(serde_json::json!({
            "bar_types": [bar_type.to_string()],
            "update_subscriptions": true,
            "origin_offset": 2_000_000_000_i64,
        }))
        .unwrap();
        let state = request_bar_aggregation_from_params(Some(&params))
            .unwrap()
            .unwrap();
        let id = UUID4::new();
        engine
            .prepare_request_bar_aggregators_from_state(id, &state)
            .unwrap();
        let key = bar_aggregator_key(bar_type, None);
        let aggregator = Rc::clone(&engine.bar_aggregators[&key]);
        aggregator.borrow_mut().update(
            Price::from("0.65000"),
            Quantity::from(2),
            10_500_000_000.into(),
        );
        aggregator.borrow_mut().update(
            Price::from("0.65010"),
            Quantity::from(3),
            12_000_000_000.into(),
        );

        if completed {
            assert!(engine.cleanup_request_bar_aggregators(&id));
        }

        let forming = aggregator.borrow().bar_forming();
        let history = cache.borrow().bars(&bar_type);
        let subscribe = |offset: i64| {
            SubscribeBars::new(
                bar_type,
                None,
                Some(bar_type.instrument_id().venue),
                UUID4::new(),
                now,
                None,
                Some(nautilus_core::Params::new(
                    [("origin_offset".to_owned(), serde_json::json!(offset))].into(),
                )),
            )
        };
        let err = engine
            .subscribe_bars(&subscribe(3_000_000_000))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Cannot reuse bar aggregator {bar_type} with a different time bars origin offset"
            )
        );
        assert_eq!(aggregator.borrow().bar_forming(), forming);
        assert_eq!(cache.borrow().bars(&bar_type), history);
        assert_eq!(
            engine.request_bar_aggregations.contains_key(&id),
            !completed
        );
        assert!(!engine.bar_aggregator_handlers.contains_key(&key));
        assert_eq!(aggregator.borrow().is_running(), !completed);

        engine.subscribe_bars(&subscribe(2_000_000_000)).unwrap();
        assert!(Rc::ptr_eq(&aggregator, &engine.bar_aggregators[&key]));

        if !completed {
            assert!(aggregator.borrow().is_historical());
            assert!(engine.cleanup_request_bar_aggregators(&id));
        }

        assert!(!aggregator.borrow().is_historical());
        assert!(aggregator.borrow().is_running());
        aggregator
            .borrow_mut()
            .update(Price::from("0.65020"), Quantity::from(4), now);
        let close = UnixNanos::from(17_000_000_000);
        let events = clock.borrow_mut().advance_time(close, true);
        let handlers = clock.borrow().match_handlers(events);
        for handler in handlers {
            handler.callback.call(handler.event);
        }
        let expected_history = Bar::new(
            bar_type,
            Price::from("0.65000"),
            Price::from("0.65010"),
            Price::from("0.65000"),
            Price::from("0.65010"),
            Quantity::from(5),
            12_000_000_000.into(),
            12_000_000_000.into(),
        );
        let expected_live = Bar::new(
            bar_type,
            Price::from("0.65020"),
            Price::from("0.65020"),
            Price::from("0.65020"),
            Price::from("0.65020"),
            Quantity::from(4),
            close,
            close,
        );
        assert_eq!(
            cache.borrow().bars(&bar_type),
            Some(vec![expected_live, expected_history])
        );
    }

    #[rstest]
    fn test_origin_offset_ignored_for_tick_bars() {
        let _msgbus = MessageBus::new(TraderId::new("TESTER-001"), UUID4::new(), None, None)
            .register_message_bus();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let mut engine = DataEngine::new(clock, Rc::clone(&cache), None);
        let bar_type = BarType::from("AUD/USD.SIM-2-TICK-LAST-INTERNAL");
        let subscribe = |offset: i64| {
            SubscribeBars::new(
                bar_type,
                None,
                Some(bar_type.instrument_id().venue),
                UUID4::new(),
                UnixNanos::default(),
                None,
                Some(nautilus_core::Params::new(
                    [("origin_offset".to_owned(), serde_json::json!(offset))].into(),
                )),
            )
        };
        engine.subscribe_bars(&subscribe(1_000_000_000)).unwrap();
        let key = bar_aggregator_key(bar_type, None);
        let aggregator = Rc::clone(&engine.bar_aggregators[&key]);
        aggregator
            .borrow_mut()
            .update(Price::from("0.65000"), Quantity::from(2), 10.into());
        engine.subscribe_bars(&subscribe(-2_000_000_000)).unwrap();
        aggregator
            .borrow_mut()
            .update(Price::from("0.65010"), Quantity::from(3), 20.into());
        assert!(Rc::ptr_eq(&aggregator, &engine.bar_aggregators[&key]));
        assert_eq!(
            cache.borrow().bars(&bar_type),
            Some(vec![Bar::new(
                bar_type,
                Price::from("0.65000"),
                Price::from("0.65010"),
                Price::from("0.65000"),
                Price::from("0.65010"),
                Quantity::from(5),
                20.into(),
                20.into(),
            )])
        );
    }

    #[rstest]
    #[case::wrong_type(serde_json::json!(17), "`time_zone` parameter must be a string")]
    #[case::unknown_zone(serde_json::json!("Not/A_Zone"), "invalid `time_zone` parameter \"Not/A_Zone\"")]
    fn test_calendar_zone_parameter_rejects_invalid_value(
        #[case] value: serde_json::Value,
        #[case] expected: &str,
    ) {
        let params = nautilus_core::Params::new([("time_zone".to_owned(), value)].into());
        assert_eq!(
            time_zone_from_params(Some(&params))
                .unwrap_err()
                .to_string(),
            expected
        );
    }

    #[rstest]
    fn test_calendar_request_zone_checks_shared_instance() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(audusd_sim()))
            .unwrap();
        let mut engine = DataEngine::new(clock, cache, None);
        let bar_type = BarType::from("AUD/USD.SIM-1-MONTH-LAST-INTERNAL");
        engine
            .create_bar_aggregator_for_key(bar_type, None, None, None, None)
            .unwrap();
        let params: nautilus_core::Params = serde_json::from_value(serde_json::json!({
            "bar_types": [bar_type.to_string()], "update_subscriptions": true,
            "time_zone": "America/New_York"
        }))
        .unwrap();
        let state = request_bar_aggregation_from_params(Some(&params))
            .unwrap()
            .unwrap();
        let id = UUID4::new();
        let error = engine
            .prepare_request_bar_aggregators_from_state(id, &state)
            .unwrap_err();
        assert!(!engine.request_bar_aggregations.contains_key(&id));
        assert_eq!(engine.bar_aggregators.len(), 1);
        let mut params = IndexMap::clone(&params);
        params.insert("update_subscriptions".to_owned(), serde_json::json!(false));
        let params = nautilus_core::Params::new(params);
        let state = request_bar_aggregation_from_params(Some(&params))
            .unwrap()
            .unwrap();
        engine
            .prepare_request_bar_aggregators_from_state(id, &state)
            .unwrap();
        let instance = engine
            .bar_aggregators
            .get(&bar_aggregator_key(bar_type, Some(id)))
            .unwrap()
            .borrow();
        let request_zone = instance
            .as_any()
            .downcast_ref::<crate::aggregation::TimeBarAggregator>()
            .unwrap()
            .time_zone()
            .clone();
        let live = engine
            .bar_aggregators
            .get(&bar_aggregator_key(bar_type, None))
            .unwrap()
            .borrow();
        let live_zone = live
            .as_any()
            .downcast_ref::<crate::aggregation::TimeBarAggregator>()
            .unwrap()
            .time_zone()
            .clone();
        assert_eq!(
            error.to_string(),
            format!("Cannot reuse bar aggregator {bar_type} with a different time zone")
        );
        assert_eq!(request_zone, get_timezone("America/New_York").unwrap());
        assert_eq!(live_zone, jiff::tz::TimeZone::UTC);
        assert_eq!(engine.bar_aggregators.len(), 2);
    }

    #[rstest]
    #[case::source_first(&["1-MINUTE-MID-INTERNAL", "5-MINUTE-MID-INTERNAL@1-MINUTE-INTERNAL"])]
    #[case::composite_first(&["5-MINUTE-MID-INTERNAL@1-MINUTE-INTERNAL", "1-MINUTE-MID-INTERNAL"])]
    fn test_sources_before_dependents_orders_two_level_chain(#[case] raw: &[&str]) {
        let bar_types = to_bar_types(raw);

        let ordered = sources_before_dependents(&bar_types);

        assert_eq!(
            ordered,
            to_bar_types(&[
                "1-MINUTE-MID-INTERNAL",
                "5-MINUTE-MID-INTERNAL@1-MINUTE-INTERNAL",
            ])
        );
    }

    #[rstest]
    fn test_sources_before_dependents_orders_three_level_chain_and_keeps_unrelated_order() {
        let bar_types = to_bar_types(&[
            "15-MINUTE-MID-INTERNAL@5-MINUTE-INTERNAL",
            "100-TICK-LAST-INTERNAL",
            "5-MINUTE-MID-INTERNAL@1-MINUTE-INTERNAL",
            "1-MINUTE-MID-INTERNAL",
            "50-TICK-LAST-INTERNAL",
        ]);

        let ordered = sources_before_dependents(&bar_types);

        assert_eq!(
            ordered,
            to_bar_types(&[
                "100-TICK-LAST-INTERNAL",
                "1-MINUTE-MID-INTERNAL",
                "50-TICK-LAST-INTERNAL",
                "5-MINUTE-MID-INTERNAL@1-MINUTE-INTERNAL",
                "15-MINUTE-MID-INTERNAL@5-MINUTE-INTERNAL",
            ])
        );
    }

    fn to_bar_types(raw: &[&str]) -> Vec<BarType> {
        raw.iter()
            .map(|bar_type| BarType::from(format!("AUD/USD.SIM-{bar_type}").as_str()))
            .collect()
    }
}
