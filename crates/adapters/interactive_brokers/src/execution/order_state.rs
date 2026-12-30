// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Interactive Brokers order tracking and cached instrument state.

use nautilus_common::live::sender::EventSender;

use super::{core::*, incarnations::duplicate_client_order_id};
use crate::{
    common::spreads::{is_spread_instrument_id, parse_spread_instrument_id_to_legs},
    providers::instruments::HELD_LEG_DETAILS_TIMEOUT,
};

impl TrackedOrder {
    pub(super) fn new(
        client_order_id: ClientOrderId,
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        order_type: OrderType,
    ) -> Self {
        Self {
            client_order_id,
            trader_id,
            strategy_id,
            instrument_id,
            order_side,
            order_type,
            accepted: false,
            avg_px: None,
            pending_cancel: false,
            pending_cancel_command_id: None,
            pending_cancel_ambiguous: false,
            pending_modify: None,
            perm_id: 0,
            spread_fill_ids: ahash::AHashSet::new(),
            spread_fills_held: HeldSpreadFills::default(),
            last_update: None,
        }
    }
}

impl OrderTrackerState {
    pub(super) fn track_order(&mut self, ib_order_id: i32, order: TrackedOrder) {
        self.order_id_map.insert(order.client_order_id, ib_order_id);
        self.venue_order_id_map
            .insert(ib_order_id, order.client_order_id);
        self.terminal_orders.remove(&ib_order_id);
        self.active_orders.insert(ib_order_id, order);
    }

    /// Takes an order awaiting submission, which stops its submission before IB.
    pub(super) fn take_awaiting_submission(
        &mut self,
        client_order_id: ClientOrderId,
    ) -> Option<AwaitingSubmission> {
        self.awaiting_submission.remove(&client_order_id)
    }

    /// Takes the orders awaiting submission for an instrument, on one side when given.
    pub(super) fn take_awaiting_submissions(
        &mut self,
        instrument_id: InstrumentId,
        order_side: Option<OrderSide>,
    ) -> Vec<(ClientOrderId, AwaitingSubmission)> {
        let mut taken: Vec<_> = self
            .awaiting_submission
            .iter()
            .filter(|(_, submission)| {
                submission.instrument_id == instrument_id
                    && order_side.is_none_or(|side| side == submission.order_side)
            })
            .map(|(client_order_id, submission)| (*client_order_id, *submission))
            .collect();
        taken.sort_by_key(|(client_order_id, _)| client_order_id.to_string());

        for (client_order_id, _) in &taken {
            self.awaiting_submission.remove(client_order_id);
        }

        taken
    }

    // Holds `fill` for `target` and returns whether the caller starts the resolution
    pub(super) fn hold_fill(&mut self, target: IbOrderSelector, fill: Option<FillReport>) -> bool {
        let starts = !self.fills_held.contains_key(&target);
        self.fills_held.entry(target).or_default().extend(fill);
        starts
    }

    pub(super) fn correlate(
        &self,
        client_id: i32,
        order_id: i32,
        perm_id: i64,
        order_ref: &str,
    ) -> anyhow::Result<OrderCorrelation> {
        let reference = parse::normalized_order_ref(order_ref).map(ClientOrderId::from);

        if let Some((primary_order_id, context, account_id)) = self.group_context(perm_id) {
            let child_id = duplicate_client_order_id(account_id, perm_id)?;
            anyhow::ensure!(
                reference.is_none_or(|id| id == context.client_order_id || id == child_id),
                "IB permanent ID {perm_id} has a conflicting order reference {order_ref}"
            );

            return if perm_id == context.perm_id {
                Ok(OrderCorrelation::Tracked {
                    order_id: primary_order_id,
                    context,
                })
            } else {
                Ok(OrderCorrelation::Duplicate {
                    order_id: primary_order_id,
                    context,
                })
            };
        }

        let raw = (client_id == self.client_id)
            .then(|| self.order(order_id).map(|order| (order_id, order.clone())))
            .flatten();

        let by_perm = if perm_id > 0 {
            self.active_orders
                .iter()
                .chain(self.terminal_orders.iter())
                .find(|(_, order)| order.perm_id == perm_id)
                .map(|(id, order)| (*id, order.clone()))
        } else {
            None
        };

        let by_ref = reference.and_then(|reference| {
            self.order_id_map
                .get(&reference)
                .and_then(|id| self.order(*id).map(|order| (*id, order.clone())))
                .or_else(|| {
                    self.active_orders
                        .iter()
                        .chain(self.terminal_orders.iter())
                        .find(|(_, order)| order.client_order_id == reference)
                        .map(|(id, order)| (*id, order.clone()))
                })
        });

        let identities: Vec<_> = [raw.as_ref(), by_perm.as_ref(), by_ref.as_ref()]
            .into_iter()
            .flatten()
            .collect();

        if let Some((_, first)) = identities.first() {
            anyhow::ensure!(
                identities
                    .iter()
                    .all(|(_, order)| order.client_order_id == first.client_order_id),
                "Conflicting IB order identities for client {client_id}, order {order_id}, permanent ID {perm_id}"
            );
            anyhow::ensure!(
                reference.is_none_or(|id| id == first.client_order_id),
                "IB order reference {order_ref} conflicts with tracked order {}",
                first.client_order_id
            );
        }

        if client_id != self.client_id && by_ref.is_some() && by_perm.is_none() {
            return Ok(OrderCorrelation::Untracked {
                client_order_id: None,
            });
        }

        let Some((tracking_id, mut context)) = by_ref.or(by_perm).or(raw) else {
            return Ok(OrderCorrelation::Untracked {
                client_order_id: reference,
            });
        };

        if context.perm_id > 0 && perm_id > 0 && context.perm_id != perm_id {
            return Ok(OrderCorrelation::Duplicate {
                order_id: tracking_id,
                context,
            });
        }

        if context.perm_id == 0 && perm_id > 0 {
            context.perm_id = perm_id;
        }

        Ok(OrderCorrelation::Tracked {
            order_id: tracking_id,
            context,
        })
    }
}

impl InteractiveBrokersExecutionClient {
    pub(super) fn cached_instrument_ids_for_preload(
        cache: &Cache,
        instrument_provider: &InteractiveBrokersInstrumentProvider,
        client_id: ClientId,
        account_id: AccountId,
    ) -> Vec<InstrumentId> {
        let mut instrument_ids = ahash::AHashSet::new();

        for client_order_id in cache.iter_client_order_ids(None, None, None, None) {
            if cache
                .client_id(&client_order_id)
                .is_some_and(|id| *id != client_id)
            {
                continue;
            }

            if let Some(order) = cache.order(&client_order_id) {
                if order.account_id().is_some_and(|id| id != account_id) {
                    continue;
                }

                let instrument_id = order.instrument_id();
                if instrument_provider.find(&instrument_id).is_none() {
                    instrument_ids.insert(instrument_id);
                }
            }
        }

        let mut instrument_ids: Vec<_> = instrument_ids.into_iter().collect();
        instrument_ids.sort_unstable();
        instrument_ids
    }

    // Instruments the data client loads at runtime reach the cache but not this provider,
    // so seed them before an order on one resolves its contract or its updates
    pub(super) fn seed_instruments_from_cache(
        &self,
        instrument_ids: impl IntoIterator<Item = InstrumentId>,
    ) {
        let cache = self.core.cache();

        let instruments = instrument_ids.into_iter().filter_map(|instrument_id| {
            self.instrument_provider
                .seed_occ_listing_from_cache(&cache, &instrument_id);
            if let Ok(legs) = parse_spread_instrument_id_to_legs(&instrument_id) {
                for (leg_id, _) in legs {
                    self.instrument_provider
                        .seed_occ_listing_from_cache(&cache, &leg_id);
                }
            }

            if self.instrument_provider.find(&instrument_id).is_some() {
                return None;
            }

            cache.instrument(&instrument_id).cloned()
        });

        self.instrument_provider.add_cached_instruments(instruments);
    }

    pub(super) async fn preload_cached_instruments(&self, client: &Client) -> anyhow::Result<()> {
        let instrument_ids = {
            let cache = self.core.cache();
            self.instrument_provider.seed_from_cache(&cache);
            Self::cached_instrument_ids_for_preload(
                &cache,
                &self.instrument_provider,
                self.core.client_id,
                self.core.account_id,
            )
        };

        // Spreads whose legs are restored from the cache wait for the legs' contract details,
        // which IB can leave unanswered, so their builds share one deadline.
        let held_leg_deadline = tokio::time::Instant::now() + HELD_LEG_DETAILS_TIMEOUT;

        for instrument_id in instrument_ids {
            let loaded = if is_spread_instrument_id(&instrument_id) {
                self.instrument_provider
                    .fetch_spread_instrument_within(
                        client,
                        instrument_id,
                        false,
                        None,
                        held_leg_deadline,
                    )
                    .await
                    .map(|_| {
                        self.instrument_provider
                            .find(&instrument_id)
                            .map(|_| instrument_id)
                    })
            } else {
                self.instrument_provider
                    .load_with_return_async(client, instrument_id, None)
                    .await
            };

            match loaded {
                Ok(Some(loaded)) if loaded == instrument_id => {
                    tracing::debug!("Preloaded cached IB instrument {instrument_id}");
                }
                Ok(_) => tracing::warn!(
                    "Cached IB instrument {instrument_id} is unavailable, its cached orders cannot be reconciled"
                ),
                Err(e) => tracing::warn!(
                    "Failed to preload cached IB instrument {instrument_id}, its cached orders cannot be reconciled: {e:#}"
                ),
            }
        }

        self.validate_cached_occ_listings()
    }

    pub(super) fn validate_cached_occ_listings(&self) -> anyhow::Result<()> {
        let cache = self.core.cache();
        let account_id = &self.core.account_id;
        let positions = cache.positions_open_refs(None, None, None, Some(account_id), None);
        let orders = cache.orders_open_refs(None, None, None, Some(account_id), None);
        let inflight = cache.orders_inflight_refs(None, None, None, Some(account_id), None);
        let position_ids = positions.iter().map(|position| position.instrument_id);

        let order_ids = orders
            .iter()
            .chain(&inflight)
            .map(|order| order.instrument_id());

        // A fresh provider can see cached aliases in a different order from the prior session
        for id in position_ids.chain(order_ids) {
            if let Some((id, contract_id, owner)) =
                self.instrument_provider.conflicting_occ_execution_owner(id)
            {
                anyhow::bail!(
                    "Cannot reconcile cached IB exposure for {id}: contract ID {contract_id} is reported under {owner}",
                );
            }
        }

        Ok(())
    }

    // A combo order's report resolves only once its spread is cached, and startup
    // reconciliation needs the spread and its legs in the cache, which the data client fills
    // from its own load set alone. Published here at connect, they reach the cache before
    // reconciliation runs.
    pub(super) async fn publish_combo_order_instruments(&self, client: &Client) {
        let mut contracts = Vec::new();
        let timeout_dur = Duration::from_secs(self.config.request_timeout);

        let queries = tokio::time::timeout(timeout_dur, async {
            let mut open = client.all_open_orders().await?;
            while let Some(item) = open.next().await {
                if let SubscriptionItem::Data(Orders::OrderData(data)) = item? {
                    contracts.push(data.contract);
                }
            }

            let mut completed = client.completed_orders(false).await?;
            while let Some(item) = completed.next().await {
                if let SubscriptionItem::Data(Orders::OrderData(data)) = item? {
                    contracts.push(data.contract);
                }
            }

            Ok::<_, anyhow::Error>(())
        })
        .await;

        match queries {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("Failed to read IB orders for combo instruments: {e:#}"),
            Err(_) => tracing::warn!("Timed out reading IB orders for combo instruments"),
        }

        let held_leg_deadline = tokio::time::Instant::now() + HELD_LEG_DETAILS_TIMEOUT;
        let mut loaded = AHashSet::new();
        for contract in contracts
            .iter()
            .filter(|contract| contract.security_type == SecurityType::Spread)
        {
            if !loaded.insert(contract.contract_id) {
                continue;
            }

            if let Err(e) = self
                .publish_combo_instruments(client, contract, held_leg_deadline)
                .await
            {
                tracing::warn!(
                    "Failed to load IB combo contract ID {}, its orders cannot be reconciled: {e:#}",
                    contract.contract_id
                );
            }
        }
    }

    async fn publish_combo_instruments(
        &self,
        client: &Client,
        contract: &Contract,
        held_leg_deadline: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        // IB serves contract details for the legs but not for a BAG itself
        for combo_leg in &contract.combo_legs {
            if self
                .instrument_provider
                .get_instrument_id_by_contract_id(combo_leg.contract_id)
                .is_none()
            {
                let leg_contract = Contract {
                    contract_id: combo_leg.contract_id,
                    exchange: Exchange::from(combo_leg.exchange.as_str()),
                    ..Default::default()
                };

                self.instrument_provider
                    .get_instrument(client, &leg_contract)
                    .await?
                    .with_context(|| {
                        format!(
                            "IB returned no instrument for BAG leg {}",
                            combo_leg.contract_id
                        )
                    })?;
            }
        }

        let spread_id = self
            .instrument_provider
            .spread_instrument_id_with_cached_definitions(contract, &self.core.cache())?;
        self.instrument_provider
            .fetch_spread_instrument_within(client, spread_id, false, None, held_leg_deadline)
            .await?;
        let spread = self
            .instrument_provider
            .find(&spread_id)
            .with_context(|| format!("Spread instrument {spread_id} was not loaded"))?;
        let legs = parse_spread_instrument_id_to_legs(&spread_id)?;
        let data_sender = get_data_event_sender();

        for instrument in legs
            .iter()
            .filter_map(|(leg_id, _)| self.instrument_provider.find(leg_id))
            .chain(std::iter::once(spread))
        {
            if self.core.cache().instrument(&instrument.id()).is_none()
                && let Err(e) = data_sender.send(DataEvent::Data(instrument.into()))
            {
                tracing::warn!("Failed to publish IB spread instrument: {e}");
            }
        }

        Ok(())
    }

    // Startup reconciliation recovers a venue position only when its instrument is in the
    // cache, which the data client fills from its own load set alone.
    pub(super) async fn publish_position_instruments(
        &self,
        client: &Client,
        contracts: Vec<Contract>,
    ) {
        let data_sender = get_data_event_sender();

        for contract in contracts {
            let instrument = match self
                .instrument_provider
                .get_instrument(client, &contract)
                .await
            {
                Ok(Some(instrument)) => instrument,
                Ok(None) => {
                    tracing::warn!(
                        "Cannot resolve instrument for IB position contract ID {}, its position cannot be reconciled",
                        contract.contract_id
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to resolve instrument for IB position contract ID {}, its position cannot be reconciled: {e:#}",
                        contract.contract_id
                    );
                    continue;
                }
            };

            if self.core.cache().instrument(&instrument.id()).is_some() {
                continue;
            }

            if let Err(e) = data_sender.send(DataEvent::Data(instrument.into())) {
                tracing::warn!("Failed to publish IB position instrument: {e}");
            }
        }
    }

    pub(super) fn get_mapped_instrument_id(
        order_id: i32,
        orders: &OrderTracker,
    ) -> anyhow::Result<Option<InstrumentId>> {
        Ok(orders
            .lock()?
            .active_orders
            .get(&order_id)
            .map(|order| order.instrument_id))
    }

    pub(super) fn get_required_order_actor_ids(
        order_id: i32,
        orders: &OrderTracker,
    ) -> anyhow::Result<(TraderId, StrategyId)> {
        let state = orders.lock()?;

        let order = state.active_orders.get(&order_id).with_context(|| {
            format!("Tracked state not found for Interactive Brokers order {order_id}")
        })?;

        Ok((order.trader_id, order.strategy_id))
    }

    pub(super) fn resolve_contract_for_instrument(
        instrument_id: InstrumentId,
        instrument_provider: &Arc<InteractiveBrokersInstrumentProvider>,
    ) -> anyhow::Result<ibapi::contracts::Contract> {
        let contract = instrument_provider
            .resolve_contract_for_instrument(instrument_id)
            .context("Failed to convert instrument ID to IB contract")?;

        if let Some((_, contract_id, owner)) =
            instrument_provider.conflicting_occ_execution_owner(instrument_id)
        {
            anyhow::bail!(
                "Cannot submit {instrument_id}: IB contract ID {contract_id} is reported under {owner}",
            );
        }

        Ok(contract)
    }

    pub(super) fn contract_with_order_exchange_param(
        mut contract: ibapi::contracts::Contract,
        params: Option<&nautilus_core::Params>,
    ) -> anyhow::Result<ibapi::contracts::Contract> {
        let Some(params) = params else {
            return Ok(contract);
        };

        let Some(exchange_value) = params.get("exchange") else {
            return Ok(contract);
        };

        let Some(exchange) = exchange_value.as_str() else {
            anyhow::bail!("`exchange` order param must be a string");
        };

        if exchange.is_empty() {
            return Ok(contract);
        }

        contract.exchange = ibapi::contracts::Exchange::from(exchange);
        Ok(contract)
    }

    /// Records an order whose submission is under way, so a cancel that arrives before the
    /// order is tracked stops its submission.
    pub(super) fn register_awaiting_submission(
        client_order_id: ClientOrderId,
        submission: AwaitingSubmission,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        orders
            .lock()?
            .awaiting_submission
            .insert(client_order_id, submission);

        Ok(())
    }

    /// Moves an order from awaiting submission into tracking, in one step so a cancel finds it
    /// in one or the other. Returns `false`, tracking nothing, when a cancel already took it.
    pub(super) fn track_awaiting_submission(
        ib_order_id: i32,
        order: TrackedOrder,
        orders: &OrderTracker,
    ) -> anyhow::Result<bool> {
        let mut state = orders.lock()?;
        if state
            .take_awaiting_submission(order.client_order_id)
            .is_none()
        {
            return Ok(false);
        }

        state.track_order(ib_order_id, order);
        Ok(true)
    }

    /// Moves every order of a list from awaiting submission into tracking, in one step, or none
    /// of them when a cancel already took any. Returns the orders a cancel took; when there are
    /// any, the others leave awaiting submission too, for the caller to deny.
    pub(super) fn track_awaiting_order_list(
        tracked: Vec<(i32, TrackedOrder)>,
        orders: &OrderTracker,
    ) -> anyhow::Result<Vec<ClientOrderId>> {
        let mut state = orders.lock()?;
        let canceled: Vec<_> = tracked
            .iter()
            .map(|(_, order)| order.client_order_id)
            .filter(|client_order_id| !state.awaiting_submission.contains_key(client_order_id))
            .collect();

        for (_, order) in &tracked {
            state.take_awaiting_submission(order.client_order_id);
        }

        if canceled.is_empty() {
            for (ib_order_id, order) in tracked {
                state.track_order(ib_order_id, order);
            }
        }

        Ok(canceled)
    }

    /// Sends `OrderCanceled` for an order a cancel took while it awaited submission, so it
    /// never reached IB.
    pub(super) fn send_awaiting_order_canceled(
        client_order_id: ClientOrderId,
        submission: AwaitingSubmission,
        account_id: AccountId,
        exec_sender: &EventSender<ExecutionEvent>,
        ts_event: UnixNanos,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let event = OrderCanceled::new(
            submission.trader_id,
            submission.strategy_id,
            submission.instrument_id,
            client_order_id,
            UUID4::new(),
            ts_event,
            ts_event,
            false,
            None,
            Some(account_id),
            None,
            causation_id,
        );

        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Canceled(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order canceled event: {e}"))
    }

    pub(super) fn cache_recovered_order_tracking(
        ib_order_id: i32,
        target_order: &OrderAny,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        let client_order_id = target_order.client_order_id();
        // Publish the raw IB route only after the recovered identity is complete.
        let mut state = orders.lock()?;

        let perm_id = target_order
            .venue_order_id()
            .and_then(|id| IbOrderSelector::from_venue_order_id(&id).ok())
            .and_then(|selector| match selector {
                IbOrderSelector::PermId(id) => Some(id),
                _ => None,
            })
            .unwrap_or(0);

        if let Some(existing) = state.venue_order_id_map.get(&ib_order_id).copied()
            && existing != client_order_id
        {
            let parent = state.group_for_client(client_order_id);
            anyhow::ensure!(
                parent.is_some() && parent == state.group_for_client(existing),
                "IB order ID {ib_order_id} is already mapped to client order {existing}"
            );
            state
                .auxiliary_orders
                .entry(client_order_id)
                .or_insert_with(|| TrackedOrder {
                    client_order_id: target_order.client_order_id(),
                    trader_id: target_order.trader_id(),
                    strategy_id: target_order.strategy_id(),
                    instrument_id: target_order.instrument_id(),
                    order_side: target_order.order_side(),
                    order_type: target_order.order_type(),
                    accepted: true,
                    avg_px: None,
                    pending_cancel: false,
                    pending_cancel_command_id: None,
                    pending_cancel_ambiguous: false,
                    pending_modify: None,
                    perm_id,
                    spread_fill_ids: ahash::AHashSet::new(),
                    spread_fills_held: HeldSpreadFills::default(),
                    last_update: None,
                });

            return Ok(());
        }

        state.order_id_map.insert(client_order_id, ib_order_id);
        state.terminal_orders.remove(&ib_order_id);
        state
            .active_orders
            .entry(ib_order_id)
            .or_insert_with(|| TrackedOrder {
                client_order_id: target_order.client_order_id(),
                trader_id: target_order.trader_id(),
                strategy_id: target_order.strategy_id(),
                instrument_id: target_order.instrument_id(),
                order_side: target_order.order_side(),
                order_type: target_order.order_type(),
                accepted: true,
                avg_px: None,
                pending_cancel: false,
                pending_cancel_command_id: None,
                pending_cancel_ambiguous: false,
                pending_modify: None,
                perm_id,
                spread_fill_ids: ahash::AHashSet::new(),
                spread_fills_held: HeldSpreadFills::default(),
                last_update: Some((
                    target_order.quantity(),
                    target_order.price(),
                    target_order.trigger_price(),
                )),
            });

        state
            .venue_order_id_map
            .insert(ib_order_id, client_order_id);

        Ok(())
    }

    pub(super) fn get_tracked_order_context(
        ib_order_id: i32,
        orders: &OrderTracker,
    ) -> anyhow::Result<Option<TrackedOrder>> {
        let state = orders.lock()?;
        if let Some(context) = state.active_orders.get(&ib_order_id).cloned() {
            return Ok(Some(context));
        }

        Ok(state.terminal_orders.get(&ib_order_id).cloned())
    }

    pub(super) fn emit_order_accepted_if_needed(
        ib_order_id: i32,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        ts_event: UnixNanos,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
    ) -> anyhow::Result<bool> {
        let mut state = orders.lock()?;

        let Some(context) = state.active_orders.get_mut(&ib_order_id) else {
            return Ok(false);
        };

        Self::emit_order_accepted(context, venue_order_id, account_id, ts_event, exec_sender)
    }

    pub(super) fn emit_order_accepted_for_fill_if_needed(
        ib_order_id: i32,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        ts_event: UnixNanos,
        orders: &OrderTracker,
        exec_sender: &EventSender<ExecutionEvent>,
    ) -> anyhow::Result<bool> {
        let mut state = orders.lock()?;

        let context = if let Some(context) = state.active_orders.get_mut(&ib_order_id) {
            context
        } else if let Some(context) = state.terminal_orders.get_mut(&ib_order_id) {
            context
        } else {
            return Ok(false);
        };

        Self::emit_order_accepted(context, venue_order_id, account_id, ts_event, exec_sender)
    }

    fn emit_order_accepted(
        context: &mut TrackedOrder,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        ts_event: UnixNanos,
        exec_sender: &EventSender<ExecutionEvent>,
    ) -> anyhow::Result<bool> {
        if context.accepted {
            return Ok(false);
        }

        let event = OrderAccepted::new(
            context.trader_id,
            context.strategy_id,
            context.instrument_id,
            context.client_order_id,
            venue_order_id,
            account_id,
            UUID4::new(),
            ts_event,
            ts_event,
            false,
            None,
        );
        exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Accepted(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order accepted event: {e}"))?;
        context.accepted = true;

        Ok(true)
    }

    pub(super) fn remove_order_tracking(
        ib_order_id: i32,
        client_order_id: ClientOrderId,
        orders: &OrderTracker,
    ) -> anyhow::Result<()> {
        let mut state = orders.lock()?;
        state.order_id_map.remove(&client_order_id);
        state.venue_order_id_map.remove(&ib_order_id);
        state.active_orders.remove(&ib_order_id);
        state.terminal_orders.remove(&ib_order_id);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ibapi::contracts::{Contract, Exchange};
    use nautilus_core::Params;
    use rstest::rstest;
    use serde_json::Value;

    use super::*;

    fn contract_with_exchange(exchange: &str) -> Contract {
        Contract {
            exchange: Exchange::from(exchange),
            ..Default::default()
        }
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_overrides_exchange() {
        let contract = contract_with_exchange("SMART");
        let params =
            Params::new([("exchange".to_string(), Value::String("IEX".to_string()))].into());

        let updated = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract.clone(),
            Some(&params),
        )
        .unwrap();

        assert_eq!(updated.exchange.as_str(), "IEX");
        assert_eq!(contract.exchange.as_str(), "SMART");
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_keeps_contract_without_exchange() {
        let contract = contract_with_exchange("SMART");
        let params = Params::empty();

        let updated = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract,
            Some(&params),
        )
        .unwrap();

        assert_eq!(updated.exchange.as_str(), "SMART");
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_keeps_contract_with_empty_exchange() {
        let contract = contract_with_exchange("SMART");
        let params = Params::new([("exchange".to_string(), Value::String(String::new()))].into());

        let updated = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract,
            Some(&params),
        )
        .unwrap();

        assert_eq!(updated.exchange.as_str(), "SMART");
    }

    #[rstest]
    fn test_contract_with_order_exchange_param_rejects_non_string_exchange() {
        let contract = contract_with_exchange("SMART");
        let params = Params::new([("exchange".to_string(), Value::Bool(true))].into());

        let err = InteractiveBrokersExecutionClient::contract_with_order_exchange_param(
            contract,
            Some(&params),
        )
        .unwrap_err();

        assert!(err.to_string().contains("must be a string"));
    }
}
