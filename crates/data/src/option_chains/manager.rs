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

//! Per-owner option chain manager.
//!
//! Each [`OptionChainManager`] instance is self-contained: it owns its aggregator,
//! msgbus handlers, and timer for one subscription to an option series.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use ahash::AHashSet;
use nautilus_common::{
    cache::Cache,
    clock::Clock,
    messages::data::{
        SubscribeCommand, SubscribeInstrumentStatus, SubscribeOptionChain, SubscribeOptionGreeks,
        SubscribeQuotes, SubscribeTrades, UnsubscribeCommand,
    },
    msgbus::{self, TypedHandler, switchboard},
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos, WeakCell, correctness::FAILED};
use nautilus_model::{
    data::{
        QuoteTick, TradeTick,
        option_chain::{OptionChainLegSource, OptionGreeks, StrikeRange},
    },
    enums::{GreeksConvention, OptionKind},
    identifiers::{ClientId, InstrumentId, OptionSeriesId, Venue},
    instruments::Instrument,
    types::Price,
};
use ustr::Ustr;

use super::{
    AtmTracker, OptionChainAggregator, RebalanceAction,
    handlers::{OptionChainGreeksHandler, OptionChainQuoteHandler, OptionChainSlicePublisher},
    reference::ReferenceSubscription,
};
use crate::{
    client::DataClientAdapter,
    engine::{DeferredCommand, DeferredCommandQueue},
};

/// Manages one option series subscription.
///
/// A subscription that needs an ATM price defers strike selection until the
/// first price arrives. Raw mode publishes on accepted leg observations and
/// changes to an explicit ATM reference. Timed mode publishes on the timer.
///
/// The data engine processes deferred subscription and expiry commands outside
/// the manager's callbacks. It reuses handler and timer slots after a subscription
/// ends, so subsequent subscriptions to the same series can reuse interned names.
#[derive(Debug)]
pub struct OptionChainManager {
    aggregator: OptionChainAggregator,
    owner_id: UUID4,
    slot: usize,
    quote_handler: Option<TypedHandler<QuoteTick>>,
    trade_handler: Option<TypedHandler<TradeTick>>,
    greeks_handler: Option<TypedHandler<OptionGreeks>>,
    reference: Option<ReferenceSubscription>,
    leg_source: OptionChainLegSource,
    timer_name: Option<Ustr>,
    msgbus_priority: u32,
    bootstrapped: bool,
    deferred_cmd_queue: DeferredCommandQueue,
    clock: Rc<RefCell<dyn Clock>>,
    client_id: Option<ClientId>,
    params: Option<Params>,
    greeks_feed_params: Option<Params>,
    greeks_convention: GreeksConvention,
    raw_mode: bool,
}

impl OptionChainManager {
    /// Factory method that creates a per-owner manager, registers all msgbus
    /// handlers, forwards subscribe commands to the data client, and sets up
    /// the snapshot timer.
    ///
    /// Returns the manager wrapped in `Rc<RefCell<>>` (needed for `WeakCell`
    /// handler pattern).
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn create_and_setup(
        series_id: OptionSeriesId,
        instruments: HashMap<InstrumentId, (Price, OptionKind)>,
        cmd: &SubscribeOptionChain,
        clock: &Rc<RefCell<dyn Clock>>,
        msgbus_priority: u32,
        client: Option<&mut DataClientAdapter>,
        initial_atm_price: Option<Price>,
        greeks_convention: GreeksConvention,
        deferred_cmd_queue: DeferredCommandQueue,
        slot: usize,
    ) -> Rc<RefCell<Self>> {
        let owner_id = cmd.owner_id();
        let client_id = client.as_ref().map(|client| client.client_id);

        let mut tracker = AtmTracker::new();

        // Derive forward price precision from instrument strike prices
        if let Some((strike, _)) = instruments.values().next() {
            tracker.set_forward_precision(strike.precision);
        }

        if let Some(price) = initial_atm_price {
            tracker.set_initial_price(price);
            log::info!("Pre-populated ATM with forward price: {price}");
        }
        let aggregator =
            OptionChainAggregator::new(series_id, cmd.strike_range.clone(), tracker, instruments);

        // Initial active set for msgbus handlers (subset of all instruments).
        // When ATM is unknown (ATM-based ranges), this is empty - deferred until bootstrap.
        let active_instrument_ids = aggregator.instrument_ids();
        let total_instruments = aggregator.instruments().len();
        // Fixed ranges never wait for ATM, even before their first matching listing
        let bootstrapped = matches!(cmd.strike_range, StrikeRange::Fixed(_))
            || !active_instrument_ids.is_empty()
            || (cmd.atm_reference.is_none() && total_instruments == 0);

        let raw_mode = cmd.snapshot_interval_ms.is_none();

        let manager = Self {
            aggregator,
            owner_id,
            slot,
            quote_handler: None,
            trade_handler: None,
            greeks_handler: None,
            reference: None,
            leg_source: cmd.leg_source,
            timer_name: None,
            msgbus_priority,
            bootstrapped,
            deferred_cmd_queue,
            clock: Rc::clone(clock),
            client_id,
            params: cmd.params.clone(),
            greeks_feed_params: cmd.greeks_feed_params(),
            greeks_convention,
            raw_mode,
        };
        let manager_rc = Rc::new(RefCell::new(manager));

        {
            let mut manager = manager_rc.borrow_mut();
            manager.setup_handlers(&manager_rc, cmd);
            manager.register_handlers_for_instruments_bulk(&active_instrument_ids);
            manager.forward_client_subscriptions(client, &active_instrument_ids);
            manager.timer_name = cmd
                .snapshot_interval_ms
                .map(|ms| manager.setup_timer(&manager_rc, ms));
        }

        let mode_str = match cmd.snapshot_interval_ms {
            Some(ms) => format!("interval={ms}ms"),
            None => "mode=raw".to_string(),
        };
        log::info!(
            "Subscribed option chain for {series_id} ({} active/{total_instruments} total instruments, {mode_str})",
            active_instrument_ids.len(),
        );

        manager_rc
    }

    pub(crate) const fn slot(&self) -> usize {
        self.slot
    }

    fn setup_handlers(&mut self, manager_rc: &Rc<RefCell<Self>>, cmd: &SubscribeOptionChain) {
        let series_id = self.aggregator.series_id();
        let slot = self.slot;
        if self.leg_source != OptionChainLegSource::Trades {
            let handler = OptionChainQuoteHandler::new(manager_rc, series_id, slot);
            self.quote_handler = Some(TypedHandler::new(handler));
        }

        if self.leg_source != OptionChainLegSource::Quotes {
            let weak = WeakCell::from(Rc::downgrade(manager_rc));
            self.trade_handler = Some(TypedHandler::from_with_id(
                format!("OptionChainTradeHandler({series_id},{slot})"),
                move |trade| {
                    if let Some(manager) = weak.upgrade() {
                        manager.borrow_mut().handle_trade(trade);
                    }
                },
            ));
        }

        let greeks_handler = OptionChainGreeksHandler::new(manager_rc, series_id, slot);
        self.greeks_handler = Some(TypedHandler::new(greeks_handler));

        self.reference = cmd.atm_reference.map(|source| {
            let handler_id = Ustr::from(&format!("OptionChainReference({series_id},{slot})"));
            let ts_init = self.clock.borrow().timestamp_ns();

            ReferenceSubscription::new(
                source,
                manager_rc,
                handler_id,
                self.msgbus_priority,
                ts_init,
            )
        });
    }

    /// Forwards subscribe commands to the data client for all instruments.
    fn forward_client_subscriptions(
        &self,
        client: Option<&mut DataClientAdapter>,
        instrument_ids: &[InstrumentId],
    ) {
        let Some(client) = client else {
            log::error!(
                "Cannot forward option chain subscriptions: no client for {}",
                self.venue()
            );
            return;
        };

        for instrument_id in instrument_ids {
            for command in self.subscribe_commands(*instrument_id) {
                client.execute_subscribe_intent(command);
            }
        }
    }

    /// Sets up the snapshot timer for periodic publishing.
    fn setup_timer(&self, manager_rc: &Rc<RefCell<Self>>, interval_ms: u64) -> Ustr {
        let series_id = self.aggregator.series_id();
        let slot = self.slot;
        let interval_ns = DurationNanos::from_millis(interval_ms);
        let publisher = OptionChainSlicePublisher::new(manager_rc);
        let timer_name = Ustr::from(&format!("OptionChain|{series_id}|{slot}"));

        let now_ns = self.clock.borrow().timestamp_ns();
        let start_time_ns = now_ns
            .floor(interval_ns)
            .checked_add(interval_ns)
            .expect("Option chain timer start exceeds UnixNanos range");

        let callback_fn: Rc<dyn Fn(TimeEvent)> = Rc::new(move |event| publisher.publish(&event));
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

        timer_name
    }

    /// Returns all instrument IDs in the full catalog (not just the active set).
    #[must_use]
    pub fn all_instrument_ids(&self) -> Vec<InstrumentId> {
        self.aggregator.all_instrument_ids()
    }

    pub(crate) fn contains_instrument(&self, instrument_id: &InstrumentId) -> bool {
        self.aggregator.instruments().contains_key(instrument_id)
    }

    /// Returns the venue for this option chain.
    #[must_use]
    pub fn venue(&self) -> Venue {
        self.aggregator.series_id().venue
    }

    /// Returns whether the active instrument set has been bootstrapped.
    #[must_use]
    pub const fn is_bootstrapped(&self) -> bool {
        self.bootstrapped
    }

    pub(crate) const fn is_delta(&self) -> bool {
        self.aggregator.is_delta()
    }

    #[must_use]
    pub(crate) const fn client_id(&self) -> Option<ClientId> {
        self.client_id
    }

    pub(crate) const fn has_reference(&self) -> bool {
        self.reference.is_some()
    }

    pub(crate) fn reference_command(&mut self) -> Option<&mut Option<SubscribeCommand>> {
        self.reference
            .as_mut()
            .map(|reference| &mut reference.command)
    }

    pub(crate) fn unregister_reference_handler(&mut self) {
        if let Some(reference) = &mut self.reference {
            reference.unregister_handler();
        }
    }

    pub(crate) fn uses_client(&self, client_id: ClientId) -> bool {
        self.client_id == Some(client_id)
            || self
                .reference
                .as_ref()
                .and_then(|reference| reference.command.as_ref())
                .and_then(SubscribeCommand::client_id)
                == Some(&client_id)
    }

    pub(crate) const fn greeks_feed_params(&self) -> Option<&Params> {
        self.greeks_feed_params.as_ref()
    }

    pub(crate) fn unsubscribe_commands(&self) -> Vec<UnsubscribeCommand> {
        let mut instrument_ids = self.aggregator.instrument_ids();
        instrument_ids.sort_unstable();
        instrument_ids
            .into_iter()
            .flat_map(|id| self.instrument_unsubscribe_commands(id))
            .collect()
    }

    /// Tears down this manager: unregisters all msgbus handlers and cancels the timer.
    pub fn teardown(&mut self, clock: &Rc<RefCell<dyn Clock>>) {
        for instrument_id in self.aggregator.instrument_ids() {
            self.unregister_handlers_for_instrument(instrument_id);
        }

        if let Some(reference) = self.reference.take()
            && let Some(command) = reference.unsubscribe(clock.borrow().timestamp_ns())
        {
            self.deferred_cmd_queue
                .borrow_mut()
                .push_back(DeferredCommand::Unsubscribe(command));
        }

        // Cancel timer
        if let Some(timer_name) = self.timer_name.take() {
            let mut clk = clock.borrow_mut();
            if clk.timer_exists(&timer_name) {
                clk.cancel_timer(&timer_name);
            }
        }

        self.quote_handler = None;
        self.trade_handler = None;
        self.greeks_handler = None;
    }

    /// Routes incoming Greeks in the selected convention to the aggregator.
    ///
    /// Also updates the ATM tracker from the reference price when one is available,
    /// and triggers deferred bootstrap on the first arrival.
    pub fn handle_greeks(&mut self, greeks: &OptionGreeks) {
        if self.aggregator.is_expired(greeks.ts_event) {
            log::warn!(
                "Dropping greeks for {}, series {} expired",
                greeks.instrument_id,
                self.aggregator.series_id(),
            );
            self.defer_market_data_expiry(greeks.instrument_id);
            return;
        }

        if greeks.convention != self.greeks_convention {
            return;
        }

        if self.reference.is_none()
            && let Err(e) = self.aggregator.try_update_atm_from_greeks(greeks)
        {
            log::warn!(
                "Dropping greeks for {}: invalid forward price: {e}",
                greeks.instrument_id,
            );
            return;
        }

        self.aggregator.update_greeks(greeks);
        self.maybe_bootstrap();

        if self.raw_mode
            && self.bootstrapped
            && self.aggregator.active_ids().contains(&greeks.instrument_id)
        {
            self.publish_slice(greeks.ts_event);
        }
    }

    /// Removes a settled or expired instrument and releases its subscriptions.
    /// Delta discovery can replace the contract while the series remains open.
    ///
    /// Returns `true` if the aggregator catalog is now empty (all instruments expired),
    /// signaling the engine to tear down this entire manager.
    pub fn handle_instrument_expired(&mut self, instrument_id: &InstrumentId) -> bool {
        let was_active = self.aggregator.active_ids().contains(instrument_id);

        if !self.aggregator.remove_instrument(instrument_id) {
            return self.aggregator.is_catalog_empty();
        }

        if was_active {
            self.unregister_handlers_for_instrument(*instrument_id);
        }

        self.rebalance_after_catalog_change();

        if was_active {
            self.push_unsubscribe_commands(*instrument_id);
        }

        log::info!(
            "Removed expired instrument {instrument_id} from option chain {} (was_active={was_active}, remaining={})",
            self.aggregator.series_id(),
            self.aggregator.instruments().len(),
        );

        self.aggregator.is_catalog_empty()
    }

    /// Accumulates an option quote and publishes the slice in raw mode.
    pub fn handle_quote(&mut self, quote: &QuoteTick) {
        if self.aggregator.is_expired(quote.ts_event) {
            log::warn!(
                "Dropping quote for {}, series {} expired",
                quote.instrument_id,
                self.aggregator.series_id(),
            );
            self.defer_market_data_expiry(quote.instrument_id);
            return;
        }

        self.aggregator.update_quote(quote);
        self.maybe_bootstrap();

        if self.raw_mode
            && self.bootstrapped
            && self.aggregator.active_ids().contains(&quote.instrument_id)
        {
            self.publish_slice(quote.ts_event);
        }
    }

    fn handle_trade(&mut self, trade: &TradeTick) {
        let available_at = trade.ts_event.max(trade.ts_init);
        if self.aggregator.is_expired(available_at) {
            self.defer_market_data_expiry(trade.instrument_id);
            return;
        }

        if self.aggregator.update_trade(trade) && self.raw_mode {
            self.publish_slice(available_at);
        }
    }

    pub(super) fn handle_reference(
        &mut self,
        price: Price,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) {
        let available_at = ts_event.max(ts_init);
        if self.aggregator.is_expired(available_at) {
            self.deferred_cmd_queue
                .borrow_mut()
                .push_back(DeferredCommand::ExpireSeries(self.aggregator.series_id()));
            return;
        }

        let Some(reference) = &mut self.reference else {
            return;
        };

        if !reference.accept(price, ts_event, ts_init) {
            return;
        }

        let changed = self.aggregator.update_reference(price, ts_event);

        if !self.bootstrapped {
            self.maybe_bootstrap();
        } else if changed && let Some(action) = self.aggregator.check_reference_rebalance() {
            self.apply_rebalance(&action, available_at);
        }

        if self.raw_mode && changed {
            self.publish_slice(available_at);
        }
    }

    fn defer_market_data_expiry(&self, instrument_id: InstrumentId) {
        let command = if self.aggregator.is_delta() {
            DeferredCommand::ExpireSeries(self.aggregator.series_id())
        } else {
            DeferredCommand::ExpireInstrument(instrument_id)
        };

        self.deferred_cmd_queue.borrow_mut().push_back(command);
    }

    /// Bootstraps the active instrument set on the first ATM price arrival.
    ///
    /// Computes active strikes, registers msgbus handlers for those instruments,
    /// and pushes deferred wire subscriptions into the shared command queue.
    fn maybe_bootstrap(&mut self) {
        if self.bootstrapped {
            return;
        }

        if self.aggregator.atm_tracker().atm_price().is_none() {
            return;
        }

        // First ATM received - compute active set and register handlers
        let active_ids = self.aggregator.recompute_active_set();
        self.register_handlers_for_instruments_bulk(&active_ids);

        for &id in &active_ids {
            self.push_subscribe_commands(id);
        }

        self.bootstrapped = true;

        log::info!(
            "Bootstrapped option chain for {} ({} active instruments)",
            self.aggregator.series_id(),
            active_ids.len(),
        );
    }

    /// Registers msgbus handlers for a batch of instruments.
    fn register_handlers_for_instruments_bulk(&self, instrument_ids: &[InstrumentId]) {
        for &id in instrument_ids {
            self.register_handlers_for_instrument(id);
        }
    }

    /// Adds a dynamically discovered instrument to this option chain.
    ///
    /// Activates in-range instruments. Delta ranges rebalance discovery
    /// subscriptions when a listing changes the candidate set.
    /// Returns `true` if the instrument was newly inserted.
    pub fn add_instrument(
        &mut self,
        instrument_id: InstrumentId,
        strike: Price,
        kind: OptionKind,
        client: Option<&mut DataClientAdapter>,
        _clock: &Rc<RefCell<dyn Clock>>,
    ) -> bool {
        if !self.aggregator.add_instrument(instrument_id, strike, kind) {
            return false;
        }

        if self.aggregator.is_delta() {
            self.rebalance_after_catalog_change();
        } else {
            if self.aggregator.active_ids().contains(&instrument_id) {
                self.register_handlers_for_instrument(instrument_id);
                self.forward_client_subscriptions(client, &[instrument_id]);
            }

            if self.reference.is_some() {
                self.rebalance_after_catalog_change();
            }
        }

        log::info!(
            "Added instrument {instrument_id} to option chain {} (active={})",
            self.aggregator.series_id(),
            self.aggregator.active_ids().contains(&instrument_id),
        );

        true
    }

    fn register_handlers_for_instrument(&self, instrument_id: InstrumentId) {
        let priority = Some(self.msgbus_priority);

        if let Some(handler) = &self.quote_handler {
            let topic = switchboard::get_quotes_topic(instrument_id);
            msgbus::subscribe_quotes(topic.into(), handler.clone(), priority);
        }

        if let Some(handler) = &self.trade_handler {
            let topic = switchboard::get_trades_topic(instrument_id);
            msgbus::subscribe_trades(topic.into(), handler.clone(), priority);
        }

        if let Some(handler) = &self.greeks_handler {
            let topic = switchboard::get_option_greeks_topic(instrument_id);
            msgbus::subscribe_option_greeks(topic.into(), handler.clone(), priority);
        }
    }

    fn unregister_handlers_for_instrument(&self, instrument_id: InstrumentId) {
        if let Some(handler) = &self.quote_handler {
            let topic = switchboard::get_quotes_topic(instrument_id);
            msgbus::unsubscribe_quotes(topic.into(), handler);
        }

        if let Some(handler) = &self.trade_handler {
            let topic = switchboard::get_trades_topic(instrument_id);
            msgbus::unsubscribe_trades(topic.into(), handler);
        }

        if let Some(handler) = &self.greeks_handler {
            let topic = switchboard::get_option_greeks_topic(instrument_id);
            msgbus::unsubscribe_option_greeks(topic.into(), handler);
        }
    }

    fn push_subscribe_commands(&self, instrument_id: InstrumentId) {
        let commands = self.subscribe_commands(instrument_id);
        self.deferred_cmd_queue
            .borrow_mut()
            .extend(commands.map(DeferredCommand::Subscribe));
    }

    fn push_unsubscribe_commands(&self, instrument_id: InstrumentId) {
        let commands = self.instrument_unsubscribe_commands(instrument_id);
        self.deferred_cmd_queue
            .borrow_mut()
            .extend(commands.map(DeferredCommand::Unsubscribe));
    }

    fn instrument_unsubscribe_commands(
        &self,
        instrument_id: InstrumentId,
    ) -> impl Iterator<Item = UnsubscribeCommand> + '_ {
        let ts_init = self.clock.borrow().timestamp_ns();
        self.subscribe_commands(instrument_id).map(move |command| {
            let command_id = command.command_id();
            command.into_unsubscribe(command_id, ts_init, None)
        })
    }

    fn subscribe_commands(
        &self,
        instrument_id: InstrumentId,
    ) -> impl Iterator<Item = SubscribeCommand> + '_ {
        self.client_id.into_iter().flat_map(move |client_id| {
            let venue = Some(self.aggregator.series_id().venue);
            let ts_init = self.clock.borrow().timestamp_ns();

            [
                (self.leg_source != OptionChainLegSource::Trades).then(|| {
                    SubscribeCommand::Quotes(SubscribeQuotes::new(
                        instrument_id,
                        Some(client_id),
                        venue,
                        UUID4::new(),
                        ts_init,
                        None,
                        self.params.clone(),
                    ))
                }),
                (self.leg_source != OptionChainLegSource::Quotes).then(|| {
                    SubscribeCommand::Trades(SubscribeTrades::new(
                        instrument_id,
                        Some(client_id),
                        venue,
                        UUID4::new(),
                        ts_init,
                        None,
                        self.params.clone(),
                    ))
                }),
                Some(SubscribeCommand::OptionGreeks(SubscribeOptionGreeks::new(
                    instrument_id,
                    Some(client_id),
                    venue,
                    UUID4::new(),
                    ts_init,
                    None,
                    self.greeks_feed_params.clone(),
                ))),
                Some(SubscribeCommand::InstrumentStatus(
                    SubscribeInstrumentStatus::new(
                        instrument_id,
                        Some(client_id),
                        venue,
                        UUID4::new(),
                        ts_init,
                        None,
                        self.params.clone(),
                    ),
                )),
            ]
            .into_iter()
            .flatten()
        })
    }

    /// Checks if ATM has shifted and rebalances msgbus subscriptions if needed.
    fn maybe_rebalance(&mut self, now_ns: UnixNanos) {
        let Some(action) = self.aggregator.check_rebalance(now_ns) else {
            return;
        };

        self.apply_rebalance(&action, now_ns);
    }

    fn rebalance_after_catalog_change(&mut self) {
        let now_ns = self.clock.borrow().timestamp_ns();
        if self.aggregator.is_expired(now_ns) {
            return;
        }

        let action = if self.reference.is_some() {
            self.aggregator.check_reference_rebalance()
        } else {
            self.aggregator.check_delta_catalog_rebalance()
        };

        if let Some(action) = action {
            self.apply_rebalance(&action, now_ns);
        }
    }

    fn apply_rebalance(&mut self, action: &RebalanceAction, now_ns: UnixNanos) {
        for &id in &action.remove {
            self.unregister_handlers_for_instrument(id);
        }

        self.register_handlers_for_instruments_bulk(&action.add);

        // Acquire replacements first to preserve shared venue feeds
        for &id in &action.add {
            self.push_subscribe_commands(id);
        }

        for &id in &action.remove {
            self.push_unsubscribe_commands(id);
        }

        if !action.add.is_empty() || !action.remove.is_empty() {
            log::info!(
                "Rebalanced option chain for {}: +{} -{} instruments",
                self.aggregator.series_id(),
                action.add.len(),
                action.remove.len(),
            );
        }

        // Apply state changes to aggregator
        self.aggregator.apply_rebalance(action, now_ns);
    }

    /// Takes the accumulated snapshot and publishes it to the msgbus.
    pub fn publish_slice(&mut self, trigger_time: UnixNanos) {
        // Proactive expiry safeguard
        if self.aggregator.is_expired(trigger_time) {
            self.deferred_cmd_queue
                .borrow_mut()
                .push_back(DeferredCommand::ExpireSeries(self.aggregator.series_id()));
            return;
        }

        let ts_init = self.clock.borrow().timestamp_ns();

        if self.reference.is_none() {
            let rebalance_time = if self.aggregator.is_delta() {
                ts_init
            } else {
                trigger_time
            };

            self.maybe_rebalance(rebalance_time);
        }

        let series_id = self.aggregator.series_id();
        let slice = self.aggregator.snapshot(ts_init);
        if slice.is_empty() {
            log::debug!("OptionChainSlice empty for {series_id}, skipping publish");
            return;
        }

        log::debug!(
            "Publishing OptionChainSlice for {} (calls={}, puts={})",
            series_id,
            slice.call_count(),
            slice.put_count(),
        );
        msgbus::publish_option_chain_owner(self.owner_id, &slice);
    }

    /// Resolves instruments from cache that match the given option series.
    pub(crate) fn resolve_instruments(
        cache: &Rc<RefCell<Cache>>,
        series_id: &OptionSeriesId,
        expired: &AHashSet<InstrumentId>,
    ) -> HashMap<InstrumentId, (Price, OptionKind)> {
        let cache = cache.borrow();
        let mut map = HashMap::new();

        for instrument in cache.instruments(&series_id.venue, Some(&series_id.underlying)) {
            let Some(expiration) = instrument.expiration_ns() else {
                continue;
            };

            if expiration != series_id.expiration_ns {
                continue;
            }

            if instrument.settlement_currency().code != series_id.settlement_currency {
                continue;
            }

            if expired.contains(&instrument.id()) {
                continue;
            }

            let Some(strike) = instrument.strike_price() else {
                continue;
            };

            let Some(kind) = instrument.option_kind() else {
                continue;
            };

            map.insert(instrument.id(), (strike, kind));
        }

        map
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use nautilus_common::{clock::VirtualClock, msgbus::stubs::get_typed_message_saving_handler};
    use nautilus_model::data::{greeks::OptionGreekValues, option_chain::OptionChainSlice};
    use rstest::rstest;

    use super::*;
    use crate::option_chains::fixtures::{
        instruments, make_multi_strike_aggregator, make_quote, make_series_id, option_id,
    };

    fn make_manager() -> (OptionChainManager, DeferredCommandQueue) {
        let aggregator = OptionChainAggregator::new(
            make_series_id(),
            StrikeRange::Fixed(vec![]),
            AtmTracker::new(),
            HashMap::new(),
        );
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let queue = Rc::new(RefCell::new(VecDeque::new()));

        let manager = OptionChainManager {
            aggregator,
            owner_id: UUID4::new(),
            slot: 0,
            quote_handler: None,
            trade_handler: None,
            greeks_handler: None,
            reference: None,
            leg_source: OptionChainLegSource::Quotes,
            timer_name: None,
            msgbus_priority: 0,
            bootstrapped: true,
            deferred_cmd_queue: Rc::clone(&queue),
            clock,
            client_id: Some(ClientId::from("DERIBIT")),
            params: None,
            greeks_feed_params: None,
            greeks_convention: GreeksConvention::BlackScholes,
            raw_mode: false,
        };
        (manager, queue)
    }

    fn make_option_chain_manager() -> (OptionChainManager, DeferredCommandQueue) {
        let (mut manager, queue) = make_manager();
        manager.aggregator = make_multi_strike_aggregator();
        manager.bootstrapped = false;
        (manager, queue)
    }

    fn bootstrap_via_greeks(manager: &mut OptionChainManager) {
        let greeks = OptionGreeks {
            instrument_id: option_id(50000, OptionKind::Call),
            underlying_price: Some(50000.0),
            ..Default::default()
        };

        manager.handle_greeks(&greeks);
    }

    #[rstest]
    fn test_manager_handle_quote_no_instrument() {
        let (mut manager, queue) = make_manager();
        let id = option_id(50000, OptionKind::Call);
        let quote = make_quote(id, "100.00", "101.00");
        manager.handle_quote(&quote);

        assert!(manager.aggregator.is_buffer_empty());
        assert_eq!(
            manager.aggregator.snapshot(2.into()).ts_event,
            UnixNanos::default()
        );
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    fn test_manager_publish_slice_empty() {
        let (mut manager, queue) = make_manager();
        let (handler, saved) = get_typed_message_saving_handler::<OptionChainSlice>(None);
        msgbus::register_option_chain_owner(manager.owner_id, handler);
        manager.publish_slice(100.into());
        msgbus::unregister_option_chain_owner(manager.owner_id);

        assert!(saved.get_messages().is_empty());
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    fn test_manager_teardown_no_handlers() {
        let (mut manager, queue) = make_manager();
        let clock = Rc::clone(&manager.clock);
        manager.teardown(&clock);

        assert!(manager.quote_handler.is_none());
        assert!(manager.greeks_handler.is_none());
        assert!(manager.trade_handler.is_none());
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    fn test_manager_publish_slice_triggers_rebalance() {
        let (mut manager, queue) = make_option_chain_manager();
        assert!(manager.aggregator.active_ids().is_empty());
        bootstrap_via_greeks(&mut manager);
        assert!(manager.is_bootstrapped());
        assert_eq!(manager.aggregator.active_ids().len(), 6);
        assert_eq!(queue.borrow().len(), 18);
        queue.borrow_mut().clear();
        manager.publish_slice(10.into());
        assert_eq!(manager.aggregator.check_rebalance(10.into()), None);
        assert!(queue.borrow().is_empty());

        let greeks = OptionGreeks {
            instrument_id: option_id(50000, OptionKind::Call),
            underlying_price: Some(55000.0),
            ts_event: 20.into(),
            ..Default::default()
        };

        manager.handle_greeks(&greeks);
        assert!(queue.borrow().is_empty());
        manager.publish_slice(100.into());

        let added = instruments(&[55000]).into_keys().collect();
        let removed = instruments(&[47500, 50000]).into_keys().collect();
        assert_deferred_feeds(&queue, added, removed);
        let active = instruments(&[52500, 55000]).into_keys().collect();
        assert_eq!(manager.aggregator.active_ids(), &active);
        assert_eq!(
            manager.aggregator.check_rebalance(6_000_000_000_u64.into()),
            None
        );
    }

    fn assert_deferred_feeds(
        queue: &DeferredCommandQueue,
        mut added: Vec<InstrumentId>,
        mut removed: Vec<InstrumentId>,
    ) {
        let mut subscriptions = Vec::new();
        let mut releases = Vec::new();

        for group in queue.borrow_mut().make_contiguous().chunks(3) {
            match group {
                [
                    DeferredCommand::Subscribe(SubscribeCommand::Quotes(quote)),
                    DeferredCommand::Subscribe(SubscribeCommand::OptionGreeks(greeks)),
                    DeferredCommand::Subscribe(SubscribeCommand::InstrumentStatus(status)),
                ] => {
                    assert!(releases.is_empty());
                    let id = quote.single_instrument_id().unwrap();
                    assert_eq!(greeks.single_instrument_id().unwrap(), id);
                    assert_eq!(status.single_instrument_id().unwrap(), id);
                    subscriptions.push(id);
                }
                [
                    DeferredCommand::Unsubscribe(UnsubscribeCommand::Quotes(quote)),
                    DeferredCommand::Unsubscribe(UnsubscribeCommand::OptionGreeks(greeks)),
                    DeferredCommand::Unsubscribe(UnsubscribeCommand::InstrumentStatus(status)),
                ] => {
                    let id = quote.single_instrument_id().unwrap();
                    assert_eq!(greeks.single_instrument_id().unwrap(), id);
                    assert_eq!(status.single_instrument_id().unwrap(), id);
                    releases.push(id);
                }
                other => panic!("Unexpected deferred commands {other:?}"),
            }
        }

        subscriptions.sort_unstable();
        releases.sort_unstable();
        added.sort_unstable();
        removed.sort_unstable();
        assert_eq!(subscriptions, added);
        assert_eq!(releases, removed);
    }

    #[rstest]
    #[case::new(57500, true)]
    #[case::known(50000, false)]
    fn test_manager_add_instrument(#[case] strike: i64, #[case] added: bool) {
        let (mut manager, queue) = make_option_chain_manager();
        let clock = Rc::clone(&manager.clock);
        let id = option_id(strike, OptionKind::Call);
        let price = Price::from(strike.to_string());
        let mut catalog = manager.aggregator.instruments().clone();
        catalog.insert(id, (price, OptionKind::Call));

        assert_eq!(
            manager.add_instrument(id, price, OptionKind::Call, None, &clock),
            added
        );
        assert_eq!(manager.aggregator.instruments(), &catalog);
        assert!(manager.aggregator.active_ids().is_empty());
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    fn test_manager_deferred_bootstrap_on_first_atm() {
        let (mut manager, queue) = make_option_chain_manager();
        assert!(!manager.is_bootstrapped());
        assert!(manager.aggregator.active_ids().is_empty());
        assert!(queue.borrow().is_empty());

        let first = OptionGreeks {
            instrument_id: option_id(50000, OptionKind::Call),
            underlying_price: Some(50000.0),
            ts_event: 20.into(),
            ..Default::default()
        };

        manager.handle_greeks(&first);
        let slice = manager.aggregator.snapshot(30.into());

        assert_eq!(slice.atm_strike, Some(Price::from("50000")));
        assert!(slice.is_empty());
        assert_eq!(slice.ts_event, first.ts_event);
        assert_eq!(slice.ts_init, UnixNanos::from(30));

        let expected: Vec<_> = instruments(&[47500, 50000, 52500]).into_keys().collect();
        let active = expected.iter().copied().collect();
        assert!(manager.is_bootstrapped());
        assert_eq!(manager.aggregator.active_ids(), &active);
        assert_deferred_feeds(&queue, expected, vec![]);
        queue.borrow_mut().clear();

        let next = OptionGreeks {
            underlying_price: Some(50200.0),
            ts_event: 40.into(),
            ..first
        };

        manager.handle_greeks(&next);
        assert_eq!(
            manager.aggregator.atm_tracker().atm_price(),
            Some(Price::from("50200"))
        );
        assert_eq!(manager.aggregator.active_ids(), &active);
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    #[case::empty(&[])]
    #[case::outside_range(&[47500])]
    fn test_manager_fixed_range_bootstrapped_immediately(#[case] strikes: &[i64]) {
        let series_id = make_series_id();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let queue = Rc::new(RefCell::new(VecDeque::new()));
        let cmd = SubscribeOptionChain::new(
            series_id,
            StrikeRange::Fixed(vec![Price::from("50000")]),
            None,
            UUID4::new(),
            1.into(),
            None,
            Some(series_id.venue),
            None,
        )
        .unwrap();
        let catalog = instruments(strikes);
        let manager = OptionChainManager::create_and_setup(
            series_id,
            catalog,
            &cmd,
            &clock,
            0,
            None,
            None,
            GreeksConvention::BlackScholes,
            Rc::clone(&queue),
            0,
        );

        assert!(manager.borrow().is_bootstrapped());
        assert!(manager.borrow().aggregator.active_ids().is_empty());
        assert!(queue.borrow().is_empty());
        assert!(manager.borrow().quote_handler.is_some());
        assert!(manager.borrow().greeks_handler.is_some());

        manager.borrow_mut().teardown(&clock);
        assert!(manager.borrow().quote_handler.is_none());
        assert!(manager.borrow().greeks_handler.is_none());
    }

    #[rstest]
    fn test_option_chain_handlers_release_manager() {
        let (manager, queue) = make_manager();
        let series_id = manager.aggregator.series_id();
        let manager = Rc::new(RefCell::new(manager));
        let weak = Rc::downgrade(&manager);
        let quotes = TypedHandler::new(OptionChainQuoteHandler::new(&manager, series_id, 1));
        let greeks = TypedHandler::new(OptionChainGreeksHandler::new(&manager, series_id, 1));
        let publisher = OptionChainSlicePublisher::new(&manager);
        let expiry = series_id.expiration_ns;
        let timer = TimeEvent::new(Ustr::from("chain"), UUID4::new(), expiry, 1.into());
        let instrument_id = option_id(50000, OptionKind::Call);

        let quote = QuoteTick {
            ts_event: expiry,
            ..make_quote(instrument_id, "100.00", "101.00")
        };

        let put_id = option_id(50000, OptionKind::Put);

        let update = OptionGreeks {
            instrument_id: put_id,
            ts_event: expiry,
            ..Default::default()
        };

        quotes.handle(&quote);
        greeks.handle(&update);
        publisher.publish(&timer);
        assert!(matches!(queue.borrow_mut().make_contiguous(), [
            DeferredCommand::ExpireInstrument(first),
            DeferredCommand::ExpireInstrument(second),
            DeferredCommand::ExpireSeries(series)
        ] if *first == instrument_id && *second == put_id && *series == series_id));
        queue.borrow_mut().clear();

        drop(manager);
        assert!(weak.upgrade().is_none());
        quotes.handle(&quote);
        greeks.handle(&update);
        publisher.publish(&timer);
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    #[case::missing(None)]
    #[case::invalid(Some(f64::NAN))]
    fn test_manager_does_not_bootstrap_without_valid_underlying(#[case] forward: Option<f64>) {
        let (mut manager, queue) = make_option_chain_manager();
        assert!(!manager.is_bootstrapped());

        let greeks = OptionGreeks {
            instrument_id: option_id(50000, OptionKind::Call),
            underlying_price: forward,
            ts_event: 20.into(),
            ..Default::default()
        };

        manager.handle_greeks(&greeks);

        assert!(!manager.is_bootstrapped());
        assert_eq!(manager.aggregator.atm_tracker().atm_price(), None);
        assert_eq!(
            manager.aggregator.snapshot(30.into()).ts_event,
            UnixNanos::default()
        );
        assert!(manager.aggregator.active_ids().is_empty());
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    fn test_manager_forward_price_rejects_invalid_underlying_without_buffering_greeks() {
        let (mut manager, queue) = make_option_chain_manager();
        bootstrap_via_greeks(&mut manager);
        queue.borrow_mut().clear();

        let instrument_id = InstrumentId::from("BTC-20240101-50000-C.DERIBIT");
        let quote = make_quote(instrument_id, "100.00", "101.00");
        manager.handle_quote(&quote);

        let greeks = OptionGreeks {
            instrument_id,
            underlying_price: Some(f64::NAN),
            greeks: OptionGreekValues {
                delta: 0.55,
                ..Default::default()
            },
            ts_event: UnixNanos::from(20),
            ..Default::default()
        };
        manager.handle_greeks(&greeks);

        let slice = manager.aggregator.snapshot(UnixNanos::from(2_u64));
        assert_eq!(
            manager.aggregator.atm_tracker().atm_price().unwrap(),
            Price::from("50000.00")
        );
        let data = slice.get_call(&Price::from("50000")).unwrap();
        assert_eq!(data.quote, Some(quote));
        assert_eq!(data.greeks, None);
        assert_eq!(slice.ts_event, UnixNanos::from(1));
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    #[case::active(50000, true)]
    #[case::inactive(45000, false)]
    fn test_handle_instrument_expired_removes_from_aggregator(
        #[case] strike: i64,
        #[case] active: bool,
    ) {
        let (mut manager, queue) = make_option_chain_manager();
        bootstrap_via_greeks(&mut manager);
        assert!(manager.is_bootstrapped());
        queue.borrow_mut().clear();
        let expired_id = option_id(strike, OptionKind::Call);
        let mut catalog = manager.aggregator.instruments().clone();
        catalog.remove(&expired_id);
        let mut remaining = manager.aggregator.active_ids().clone();
        assert_eq!(remaining.remove(&expired_id), active);

        assert!(!manager.handle_instrument_expired(&expired_id));
        assert_eq!(manager.aggregator.instruments(), &catalog);
        assert_eq!(manager.aggregator.active_ids(), &remaining);

        let released = if active { vec![expired_id] } else { vec![] };
        assert_deferred_feeds(&queue, vec![], released);
        queue.borrow_mut().clear();

        assert!(!manager.handle_instrument_expired(&expired_id));
        assert!(queue.borrow().is_empty());
    }

    #[rstest]
    fn test_handle_instrument_expired_returns_true_when_last() {
        let series_id = make_series_id();
        let call_id = InstrumentId::from("BTC-20240101-50000-C.DERIBIT");
        let strike = Price::from("50000");
        let mut instruments = HashMap::new();
        instruments.insert(call_id, (strike, OptionKind::Call));
        let tracker = AtmTracker::new();
        let aggregator = OptionChainAggregator::new(
            series_id,
            StrikeRange::Fixed(vec![strike]),
            tracker,
            instruments,
        );

        let (mut manager, _) = make_manager();
        manager.aggregator = aggregator;

        let is_empty = manager.handle_instrument_expired(&call_id);
        assert!(is_empty);
        assert!(manager.aggregator.is_catalog_empty());
    }

    #[rstest]
    fn test_handle_instrument_expired_unknown_noop() {
        let (mut manager, queue) = make_manager();
        let unknown = InstrumentId::from("ETH-20240101-3000-C.DERIBIT");
        let is_empty = manager.handle_instrument_expired(&unknown);

        // Empty manager returns true (catalog was already empty)
        assert!(is_empty);
        assert!(queue.borrow().is_empty()); // no deferred commands pushed
    }

    #[rstest]
    fn test_delta_catalog_and_raw_rebalances_use_engine_time() {
        let (mut manager, _queue) = make_manager();

        let instruments = (50..=61)
            .map(|n| {
                let id = InstrumentId::from(&format!("BTC-20240101-{n}000-C.DERIBIT"));
                let strike = Price::from(format!("{n}000").as_str());
                (id, (strike, OptionKind::Call))
            })
            .collect();

        let mut tracker = AtmTracker::new();
        let strike = Price::from("50000");
        tracker.set_initial_price(strike);

        manager.aggregator = OptionChainAggregator::new(
            make_series_id(),
            StrikeRange::delta(0.25, 0.04).unwrap(),
            tracker,
            instruments,
        );

        manager.raw_mode = true;
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        manager.clock = Rc::clone(&clock) as Rc<RefCell<dyn Clock>>;

        clock.borrow().set_time(UnixNanos::from(10_000_000_000_u64));
        let new_listing = InstrumentId::from("BTC-20240101-50000-P.DERIBIT");
        let manager_clock = Rc::clone(&manager.clock);
        assert!(manager.add_instrument(new_listing, strike, OptionKind::Put, None, &manager_clock));
        assert!(manager.aggregator.active_ids().contains(&new_listing));

        let greeks = OptionGreeks {
            instrument_id: InstrumentId::from("BTC-20240101-50000-C.DERIBIT"),
            underlying_price: Some(51000.0),
            ts_event: UnixNanos::from(4_000_000_000_u64),
            ..Default::default()
        };

        let candidate = InstrumentId::from("BTC-20240101-61000-C.DERIBIT");
        clock.borrow().set_time(UnixNanos::from(14_999_999_999_u64));
        manager.handle_greeks(&greeks);
        assert!(!manager.aggregator.active_ids().contains(&candidate));

        clock.borrow().set_time(UnixNanos::from(15_000_000_000_u64));
        manager.handle_greeks(&greeks);
        assert!(manager.aggregator.active_ids().contains(&candidate));
    }

    #[rstest]
    fn test_publish_slice_pushes_expire_series_when_expired() {
        let (mut manager, queue) = make_option_chain_manager();
        bootstrap_via_greeks(&mut manager);
        queue.borrow_mut().clear();

        let series_id = manager.aggregator.series_id();
        let (handler, saved) = get_typed_message_saving_handler::<OptionChainSlice>(None);
        msgbus::register_option_chain_owner(manager.owner_id, handler);
        let id = option_id(50000, OptionKind::Call);
        let quote = make_quote(id, "100.00", "101.00");
        manager.handle_quote(&quote);
        manager.publish_slice(quote.ts_event);
        assert_eq!(saved.get_messages().len(), 1);
        manager.publish_slice(series_id.expiration_ns);
        msgbus::unregister_option_chain_owner(manager.owner_id);

        let slices = saved.get_messages();
        assert_eq!(slices.len(), 1);
        assert_eq!(
            slices[0].get_call_quote(&Price::from("50000")),
            Some(&quote)
        );
        assert!(
            matches!(queue.borrow_mut().make_contiguous(), [DeferredCommand::ExpireSeries(id)] if *id == series_id)
        );
    }
}
