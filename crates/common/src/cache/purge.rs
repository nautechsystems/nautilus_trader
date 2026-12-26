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

//! Cache purging and order restoration after purge.

use std::collections::hash_map::Entry;

use ahash::{AHashMap, AHashSet};
use nautilus_core::{DurationNanos, SharedCell, UUID4, UnixNanos};
use nautilus_model::{
    accounts::{Account, AccountAny},
    enums::ContingencyType,
    events::{AccountState, OrderEventAny, OrderFilled},
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId, StrategyId,
        VenueOrderId,
    },
    orders::{Order, OrderAny},
    position::{Position, PositionReplayEvent},
};
use smallvec::SmallVec;

use super::{
    Cache, database::CacheDatabaseAdapter, fifo::FifoCacheMap, handle_persistence_result,
    position_oms_key,
};

const PURGED_ORDER_CAPACITY: usize = 4_096;

impl Cache {
    /// Purges all closed orders from the cache that are older than `buffer_secs`.
    ///
    /// Only orders that have been closed for at least this amount of time will be purged.
    /// A value of 0 means purge all closed orders regardless of when they were closed.
    /// Applies the spawn order retention rule in [`Self::purge_order`].
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_closed_orders(
        &mut self,
        ts_now: UnixNanos,
        buffer_secs: u64,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        log::debug!(
            "Purging closed orders{}",
            if buffer_secs > 0 {
                format!(" with buffer_secs={buffer_secs}")
            } else {
                String::new()
            }
        );

        let Ok(buffer_ns) = DurationNanos::try_from_secs(buffer_secs) else {
            log::warn!(
                "Cannot purge closed orders: buffer_secs {buffer_secs} is not representable in `u64` nanoseconds"
            );
            return Ok(());
        };

        let purge_cutoff = ts_now.checked_sub(buffer_ns);

        let mut purged_client_order_ids: AHashSet<ClientOrderId> = AHashSet::new();
        let mut spawns_without_oto = AHashSet::new();
        let mut result = Ok(());

        'outer: for client_order_id in self.index.orders_closed.clone() {
            let purge_target = self.orders.get(&client_order_id).and_then(|order_cell| {
                let order = order_cell.borrow();
                if order.is_closed()
                    && let Some(ts_closed) = order.ts_closed()
                    && purge_cutoff.is_some_and(|cutoff| ts_closed <= cutoff)
                {
                    Some(order.linked_order_ids().map(<[_]>::to_vec))
                } else {
                    None
                }
            });

            let Some(linked) = purge_target else {
                continue;
            };

            // Check any linked orders (contingency orders)
            if let Some(linked_order_ids) = linked {
                for linked_order_id in &linked_order_ids {
                    if let Some(linked_order_cell) = self.orders.get(linked_order_id)
                        && linked_order_cell.borrow().is_open()
                    {
                        // Do not purge if linked order still open
                        continue 'outer;
                    }
                }
            }

            match self.purge_order_entry(
                client_order_id,
                purge_from_database,
                Some(&mut spawns_without_oto),
            ) {
                Ok(OrderPurgeCleanup::SweepIndexes { .. }) => {
                    purged_client_order_ids.insert(client_order_id);
                }
                Ok(OrderPurgeCleanup::None) => {}
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }

        self.purge_order_indexes_batch(&purged_client_order_ids);
        if !purged_client_order_ids.is_empty() {
            self.purge_empty_order_lists(|id| purged_client_order_ids.contains(id));
        }

        result
    }

    /// Purges the order with the `client_order_id` from the cache (if found).
    ///
    /// Skips open orders with a warning. Purging an order retains its fills in cached positions.
    ///
    /// Retains a spawn order with fills while another order in the spawn has a nonterminal OTO
    /// child that uses the spawn's filled quantity.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_order(
        &mut self,
        client_order_id: ClientOrderId,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        if let OrderPurgeCleanup::SweepIndexes { removed_order } =
            self.purge_order_entry(client_order_id, purge_from_database, None)?
        {
            self.purge_order_venue_ids(|owner| owner == &client_order_id);
            for orders in self.index.position_orders.values_mut() {
                orders.remove(&client_order_id);
            }

            if removed_order {
                self.purge_empty_order_lists(|id| *id == client_order_id);
            }
        }

        Ok(())
    }

    fn purge_order_entry(
        &mut self,
        client_order_id: ClientOrderId,
        purge_from_database: bool,
        spawns_without_oto: Option<&mut AHashSet<ClientOrderId>>,
    ) -> anyhow::Result<OrderPurgeCleanup> {
        if let Some(order) = self.order_ref(&client_order_id) {
            if order.is_open() {
                log::warn!("Order {client_order_id} found open when purging, skipping purge");
                return Ok(OrderPurgeCleanup::None);
            }

            if self.spawn_order_needed_for_oto(&order, spawns_without_oto) {
                log::debug!("Retaining order {client_order_id} for OTO sizing");
                return Ok(OrderPurgeCleanup::None);
            }
        }

        let database_purge_requested = purge_from_database && self.database.is_some();
        if purge_from_database && let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("delete order {client_order_id}"),
                database.delete_order(&client_order_id),
            )?;
        }

        self.retain_purged_order(client_order_id, database_purge_requested);
        let removed_order = self.purge_order_in_memory(client_order_id);
        Ok(OrderPurgeCleanup::SweepIndexes { removed_order })
    }

    fn retain_purged_order(
        &mut self,
        client_order_id: ClientOrderId,
        database_purge_requested: bool,
    ) {
        let Some(order) = self.orders.get(&client_order_id) else {
            if database_purge_requested
                && let Some(retained) = self.orders_purged.orders.get_mut(&client_order_id)
            {
                retained.database_purge_requested = true;
            }

            return;
        };

        if order.borrow().is_closed() {
            let terminal_venue_order_id = terminal_venue_order_id(&order.borrow());

            let retained = PurgedOrder {
                order: order.clone(),
                position_id: self.index.order_position.get(&client_order_id).copied(),
                client_id: self.index.order_client.get(&client_order_id).copied(),
                database_purge_requested,
                venue_order_ids: Vec::new(),
            };

            self.orders_purged.insert(client_order_id, retained);

            if let Some(venue_order_id) = terminal_venue_order_id {
                self.orders_purged
                    .retain_venue_id(client_order_id, venue_order_id);
            }
        }
    }

    fn purge_empty_order_lists(&mut self, was_purged: impl Fn(&ClientOrderId) -> bool) {
        let orders = &self.orders;
        self.order_lists.retain(|order_list_id, list| {
            let remove = list.client_order_ids.iter().any(&was_purged)
                && list
                    .client_order_ids
                    .iter()
                    .all(|id| !orders.contains_key(id));

            if remove {
                log::info!("Purged {order_list_id}");
            }

            !remove
        });
    }

    fn spawn_order_needed_for_oto(
        &self,
        order: &OrderAny,
        spawns_without_oto: Option<&mut AHashSet<ClientOrderId>>,
    ) -> bool {
        if order.filled_qty().is_zero() {
            return false;
        }

        let Some(spawn_id) = order.exec_spawn_id() else {
            return false;
        };

        if spawns_without_oto
            .as_ref()
            .is_some_and(|spawns| spawns.contains(&spawn_id))
        {
            return false;
        }

        let Some(members) = self.index.exec_spawn_orders.get(&spawn_id) else {
            return false;
        };

        let client_order_id = order.client_order_id();
        let needed = members
            .iter()
            .filter(|id| **id != client_order_id)
            .filter_map(|id| self.order_ref(id))
            .any(|member| {
                member.contingency_type() == Some(ContingencyType::Oto)
                    && member.linked_order_ids().is_some_and(|linked_ids| {
                        linked_ids.iter().any(|id| {
                            member.parent_order_id().as_ref() != Some(id)
                                && self.order_ref(id).is_some_and(|child| !child.is_closed())
                        })
                    })
            });

        // Removing this member leaves no OTO dependency to check again in this batch
        if !needed && let Some(spawns) = spawns_without_oto {
            spawns.insert(spawn_id);
        }

        needed
    }

    // The caller sweeps venue aliases and historical position memberships once per purge batch
    fn purge_order_in_memory(&mut self, client_order_id: ClientOrderId) -> bool {
        struct OrderDetails {
            instrument: InstrumentId,
            strategy: StrategyId,
            account: Option<AccountId>,
            exec_algorithm: Option<ExecAlgorithmId>,
            exec_spawn: Option<ClientOrderId>,
            position: Option<PositionId>,
        }

        let order_cell = self.orders.get(&client_order_id).cloned();

        let order_details = order_cell.as_ref().map(|cell| {
            let order = cell.borrow();

            OrderDetails {
                instrument: order.instrument_id(),
                strategy: order.strategy_id(),
                account: order.account_id(),
                exec_algorithm: order.exec_algorithm_id(),
                exec_spawn: order.exec_spawn_id(),
                position: order.position_id(),
            }
        });

        if order_details.is_some() {
            self.orders.remove(&client_order_id);
            self.orders_algorithm_handed_off.remove(&client_order_id);
        } else {
            log::warn!("Order {client_order_id} not found when purging");
        }

        let indexed_position_id = self.index.order_position.remove(&client_order_id);
        let indexed_strategy_id = self.index.order_strategy.remove(&client_order_id);
        self.index.order_client.remove(&client_order_id);
        self.index.client_order_ids.remove(&client_order_id);

        if let Some(details) = &order_details {
            if Self::remove_from_bucket(
                &mut self.index.venue_orders,
                &details.instrument.venue,
                &client_order_id,
            ) {
                self.index.venue_orders.remove(&details.instrument.venue);
            }

            // As with the strategy buckets below, an absent bucket is left absent: recreating
            // it would suppress the `index.instrument_positions` integrity check.
            let instrument_orders_became_empty = Self::remove_from_bucket(
                &mut self.index.instrument_orders,
                &details.instrument,
                &client_order_id,
            );

            let has_instrument_positions = self
                .index
                .instrument_positions
                .get(&details.instrument)
                .is_some_and(|positions| !positions.is_empty());

            if instrument_orders_became_empty && !has_instrument_positions {
                self.index.instrument_orders.remove(&details.instrument);
            }

            if let Some(exec_algorithm_id) = details.exec_algorithm
                && Self::remove_from_bucket(
                    &mut self.index.exec_algorithm_orders,
                    &exec_algorithm_id,
                    &client_order_id,
                )
            {
                self.index.exec_algorithm_orders.remove(&exec_algorithm_id);
                self.index.exec_algorithms.remove(&exec_algorithm_id);
            }

            if let Some(account_id) = details.account
                && Self::remove_from_bucket(
                    &mut self.index.account_orders,
                    &account_id,
                    &client_order_id,
                )
            {
                self.index.account_orders.remove(&account_id);
            }
        }

        let exec_spawn_id = order_details
            .as_ref()
            .map_or(Some(client_order_id), |details| details.exec_spawn);
        if let Some(exec_spawn_id) = exec_spawn_id {
            self.remove_spawn_member(exec_spawn_id, client_order_id);
        }

        let mut position_ids = AHashSet::new();
        if let Some(position_id) = indexed_position_id {
            position_ids.insert(position_id);
        }

        if let Some(position_id) = order_details.as_ref().and_then(|details| details.position) {
            position_ids.insert(position_id);
        }

        let mut strategy_ids = AHashSet::new();
        if let Some(strategy_id) = indexed_strategy_id {
            strategy_ids.insert(strategy_id);
        }

        if let Some(details) = &order_details {
            strategy_ids.insert(details.strategy);
        }

        for position_id in position_ids {
            if self.positions.contains_key(&position_id) {
                continue;
            }

            let has_other_orders =
                if let Some(position_orders) = self.index.position_orders.get_mut(&position_id) {
                    position_orders.remove(&client_order_id);
                    !position_orders.is_empty()
                } else {
                    self.index
                        .order_position
                        .values()
                        .any(|candidate| *candidate == position_id)
                };

            if has_other_orders {
                continue;
            }

            self.index.position_orders.remove(&position_id);
            if let Some(strategy_id) = self.index.position_strategy.remove(&position_id) {
                strategy_ids.insert(strategy_id);
                if Self::remove_from_bucket(
                    &mut self.index.strategy_positions,
                    &strategy_id,
                    &position_id,
                ) {
                    self.index.strategy_positions.remove(&strategy_id);
                }
            }

            if let Some(details) = &order_details
                && Self::remove_from_bucket(
                    &mut self.index.venue_positions,
                    &details.instrument.venue,
                    &position_id,
                )
            {
                self.index.venue_positions.remove(&details.instrument.venue);
            }
        }

        for strategy_id in strategy_ids {
            // An absent reverse bucket is not an empty one: it means the index is already
            // inconsistent, possibly while another cached order still uses this strategy.
            // Retiring the registry entry here would both drop a live strategy from
            // `strategy_ids` and stop `check_integrity` reporting the missing bucket, so the
            // absent case is left exactly as found.
            let strategy_orders_became_empty = Self::remove_from_bucket(
                &mut self.index.strategy_orders,
                &strategy_id,
                &client_order_id,
            );

            let has_positions = self
                .index
                .strategy_positions
                .get(&strategy_id)
                .is_some_and(|strategy_positions| !strategy_positions.is_empty());

            if strategy_orders_became_empty && !has_positions {
                self.index.strategy_orders.remove(&strategy_id);
                self.index.strategies.remove(&strategy_id);
            }
        }

        self.index.orders.remove(&client_order_id);
        self.index.orders_active_local.remove(&client_order_id);
        self.index.orders_open.remove(&client_order_id);
        self.index.orders_closed.remove(&client_order_id);
        self.index.orders_emulated.remove(&client_order_id);
        self.index.orders_inflight.remove(&client_order_id);
        self.index.orders_pending_cancel.remove(&client_order_id);

        if order_details.is_some() {
            log::info!("Purged order {client_order_id}");
        }

        order_details.is_some()
    }

    fn remove_spawn_member(
        &mut self,
        exec_spawn_id: ClientOrderId,
        client_order_id: ClientOrderId,
    ) {
        let Some(members) = self.index.exec_spawn_orders.get_mut(&exec_spawn_id) else {
            return;
        };

        members.remove(&client_order_id);
        if exec_spawn_id == client_order_id {
            // Order-only reload can leave multiple stale members in the primary's bucket
            members.retain(|id| self.orders.contains_key(id));
        }

        if members.is_empty() {
            self.index.exec_spawn_orders.remove(&exec_spawn_id);
        }
    }

    fn purge_order_indexes_batch(&mut self, client_order_ids: &AHashSet<ClientOrderId>) {
        if client_order_ids.is_empty() {
            return;
        }

        self.purge_order_venue_ids(|owner| client_order_ids.contains(owner));
        for orders in self.index.position_orders.values_mut() {
            orders.retain(|order_id| !client_order_ids.contains(order_id));
        }
    }

    fn purge_order_venue_ids(&mut self, was_purged: impl Fn(&ClientOrderId) -> bool) {
        self.index.venue_order_ids.retain(|venue_id, owner| {
            if !was_purged(owner) {
                return true;
            }

            self.orders_purged.retain_venue_id(*owner, *venue_id);
            false
        });
    }

    /// Resolves the order for a runtime report, restoring a recently purged order if needed.
    ///
    /// Uses the report's instrument and account to disambiguate venue IDs. Defers ambiguous
    /// reports, reports whose venue ID belongs to a different live order, and reports for orders
    /// whose database deletion was requested.
    ///
    /// Returns `None` when no cached order, retained order, or position fill identifies the order.
    /// Restoration preserves the original events and keeps existing database history.
    ///
    /// # Errors
    ///
    /// Returns an error if the report conflicts with a known order or venue ID owner, only
    /// position fills remain, or restoration fails.
    pub fn order_for_runtime_report(
        &mut self,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<OrderAny>> {
        if let Some(order) = self.cached_order_for_runtime_report(
            client_order_id,
            venue_order_id,
            account_id,
            instrument_id,
        )? {
            return Ok(Some(order));
        }

        let venue_key = (account_id, instrument_id, venue_order_id);
        let order = self.restore_purged_order(client_order_id, venue_key)?;
        let explicit_id = explicit_client_order_id(client_order_id, venue_order_id);
        anyhow::ensure!(
            order.is_some()
                || self
                    .client_order_id(&venue_order_id)
                    .is_none_or(|id| explicit_id.as_ref() == Some(id)),
            "venue order ID {venue_order_id} belongs to another order",
        );
        Ok(order)
    }

    /// Resolves the client order ID to use for runtime reconciliation.
    ///
    /// A missing ID or an ID equal to the venue order ID defers to an existing venue binding.
    /// Returns a new ID for an occupied fallback only if no live or retained order owns the
    /// venue order ID.
    #[must_use]
    pub fn runtime_report_client_order_id(
        &self,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        instrument_id: InstrumentId,
    ) -> Option<ClientOrderId> {
        if explicit_client_order_id(client_order_id, venue_order_id).is_some() {
            return client_order_id;
        }

        if self.client_order_id(&venue_order_id).is_some()
            || self.orders_purged.venue_ids.contains_key(&(
                account_id,
                instrument_id,
                venue_order_id,
            ))
        {
            return None;
        }

        let mut fallback = ClientOrderId::new(venue_order_id.as_str());
        if !self.order_exists(&fallback) && !self.orders_purged.orders.contains_key(&fallback) {
            return client_order_id;
        }

        if self
            .orders_purged
            .orders
            .iter()
            .any(|(_, retained)| retained.venue_order_ids.contains(&venue_order_id))
        {
            return None;
        }

        while self.order_exists(&fallback) || self.orders_purged.orders.contains_key(&fallback) {
            fallback = ClientOrderId::new(UUID4::new().to_string());
        }

        Some(fallback)
    }

    /// Resolves a runtime report against orders currently in the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if a cached match conflicts with the report's identity.
    pub fn cached_order_for_runtime_report(
        &self,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<OrderAny>> {
        let venue_key = (account_id, instrument_id, venue_order_id);
        let venue_owner = self.client_order_id(&venue_order_id).copied();
        let explicit_id = explicit_client_order_id(client_order_id, venue_order_id);
        if let Some(order) = explicit_id.and_then(|id| self.order_ref(&id)) {
            anyhow::ensure!(
                order.instrument_id() == instrument_id
                    && venue_owner.is_none_or(|id| id == order.client_order_id()),
                "report identity conflicts with cached order {}",
                order.client_order_id(),
            );

            if venue_owner.is_none() {
                self.validate_retained_venue_owner(venue_key, order.client_order_id())?;
            }

            return Ok(Some(order.clone()));
        }

        if let Some(order) = venue_owner.and_then(|id| self.order_ref(&id))
            && matches_report_scope(&order, account_id, instrument_id)
            && explicit_id.is_none_or(|id| id == order.client_order_id())
        {
            self.validate_report_client_order_id(client_order_id, order.client_order_id())?;
            self.validate_retained_venue_owner(venue_key, order.client_order_id())?;
            return Ok(Some(order.clone()));
        }

        Ok(None)
    }

    fn validate_retained_venue_owner(
        &self,
        venue_key: PurgedOrderVenueKey,
        resolved_id: ClientOrderId,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.orders_purged
                .venue_ids
                .get(&venue_key)
                .is_none_or(|ids| ids.iter().all(|id| *id == resolved_id)),
            "venue order ID {} also identifies a different purged order",
            venue_key.2,
        );
        Ok(())
    }

    fn validate_report_client_order_id(
        &self,
        client_order_id: Option<ClientOrderId>,
        resolved_id: ClientOrderId,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            client_order_id.is_none_or(|id| {
                id == resolved_id
                    || (!self.orders.contains_key(&id)
                        && !self.orders_purged.orders.contains_key(&id))
            }),
            "reported client order ID identifies a different order from {resolved_id}",
        );
        Ok(())
    }

    fn restore_purged_order(
        &mut self,
        client_order_id: Option<ClientOrderId>,
        venue_key: PurgedOrderVenueKey,
    ) -> anyhow::Result<Option<OrderAny>> {
        let (account_id, instrument_id, venue_order_id) = venue_key;

        let Some(retained) = self.orders_purged.get(client_order_id, venue_key)? else {
            let external_id =
                client_order_id.unwrap_or_else(|| ClientOrderId::from(venue_order_id.as_str()));
            anyhow::ensure!(
                !self.orders.contains_key(&external_id)
                    && !self.orders_purged.orders.contains_key(&external_id),
                "external order ID {external_id} identifies another order",
            );
            anyhow::ensure!(
                !self.has_position_fills_for_order(client_order_id, venue_key),
                "position fills identify the order but its original state is unavailable",
            );
            return Ok(None);
        };

        // A queued delete cannot prove that the backing order history is absent
        anyhow::ensure!(
            !retained.database_purge_requested,
            "database deletion was requested for the retained order",
        );
        let order = retained.order.borrow();
        let original_id = order.client_order_id();
        self.validate_report_client_order_id(client_order_id, original_id)?;
        let explicit_id = explicit_client_order_id(client_order_id, venue_order_id);
        anyhow::ensure!(
            explicit_id.is_none_or(|id| id == original_id)
                && order.instrument_id() == instrument_id
                && (explicit_id == Some(original_id)
                    || report_order_account_id(&order).is_none_or(|id| id == account_id))
                && (retained.venue_order_ids.contains(&venue_order_id)
                    || (retained.venue_order_ids.is_empty() && order.venue_order_id().is_none())),
            "report identity conflicts with retained order {original_id}",
        );
        self.validate_venue_order_id_ownership(&original_id, &venue_order_id)?;
        if retained.venue_order_ids.is_empty() {
            self.validate_retained_venue_owner(venue_key, original_id)?;
        }

        for venue_order_id in &retained.venue_order_ids {
            self.validate_venue_order_id_ownership(&original_id, venue_order_id)?;
        }

        let position_id = retained
            .position_id
            .filter(|id| self.positions.contains_key(id) || !Self::order_has_filled(&order));
        let client_id = retained.client_id;
        let venue_order_ids = retained.venue_order_ids.clone();
        let snapshot = order.clone();
        drop(order);

        self.insert_order(snapshot.clone(), position_id, client_id, false)?;
        self.index_restored_order_positions(&snapshot, position_id);

        for venue_order_id in &venue_order_ids {
            self.index_venue_order_id(&original_id, venue_order_id)?;
        }

        self.orders_purged.remove(&original_id);

        Ok(Some(snapshot))
    }

    fn index_restored_order_positions(&mut self, order: &OrderAny, current_id: Option<PositionId>) {
        let client_order_id = order.client_order_id();

        let previous_ids: AHashSet<_> = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => {
                    fill.position_id.filter(|id| Some(*id) != current_id)
                }
                _ => None,
            })
            .collect();

        for id in previous_ids {
            let Some(position) = self.positions.get(&id) else {
                continue;
            };

            let position = position.borrow();
            if position.events.iter().any(|fill| fill.client_order_id == client_order_id)
                || position.replay_events.iter().any(|event| {
                    matches!(event, PositionReplayEvent::Filled(fill) if fill.client_order_id == client_order_id)
                })
            {
                self.index.position_orders.entry(id).or_default().insert(client_order_id);
            }
        }
    }

    fn has_position_fills_for_order(
        &self,
        client_order_id: Option<ClientOrderId>,
        (account_id, instrument_id, venue_order_id): PurgedOrderVenueKey,
    ) -> bool {
        let matches_order = |fill_account_id, fill_venue_order_id, fill_client_order_id| {
            fill_account_id == account_id
                && (fill_venue_order_id == venue_order_id
                    || client_order_id == Some(fill_client_order_id))
        };

        let matches_fill = |fill: &OrderFilled| {
            matches_order(fill.account_id, fill.venue_order_id, fill.client_order_id)
        };

        let matches_position = |position: &Position| {
            position.events.iter().any(matches_fill)
                || position.replay_events.iter().any(|event| {
                    matches!(event, PositionReplayEvent::Filled(fill) if matches_fill(fill))
                })
                || position.fill_voids.iter().any(|void| {
                    matches_order(
                        void.event.account_id,
                        void.event.venue_order_id,
                        void.event.client_order_id,
                    )
                })
        };

        self.positions_refs(None, Some(&instrument_id), None, None, None)
            .iter()
            .any(|position| matches_position(position))
            || self
                .position_snapshots
                .iter()
                .flat_map(|(position_id, frames)| {
                    (0..frames.len()).filter_map(move |index| {
                        self.position_snapshot_at_index(position_id, index)
                    })
                })
                .any(|position| {
                    position.instrument_id == instrument_id && matches_position(position)
                })
    }

    /// Purges all closed positions from the cache that are older than `buffer_secs`.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_closed_positions(
        &mut self,
        ts_now: UnixNanos,
        buffer_secs: u64,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        log::debug!(
            "Purging closed positions{}",
            if buffer_secs > 0 {
                format!(" with buffer_secs={buffer_secs}")
            } else {
                String::new()
            }
        );

        let Ok(buffer_ns) = DurationNanos::try_from_secs(buffer_secs) else {
            log::warn!(
                "Cannot purge closed positions: buffer_secs {buffer_secs} is not representable in `u64` nanoseconds"
            );
            return Ok(());
        };

        let purge_cutoff = ts_now.checked_sub(buffer_ns);
        let mut purged_position_ids = AHashSet::new();
        let mut result = Ok(());

        for position_id in self.index.positions_closed.clone() {
            let should_purge = self.positions.get(&position_id).is_some_and(|cell| {
                let position = cell.borrow();
                position.is_closed()
                    && position.ts_closed.is_some_and(|ts_closed| {
                        purge_cutoff.is_some_and(|cutoff| ts_closed <= cutoff)
                    })
            });

            if should_purge {
                match self.purge_position_entry(position_id, purge_from_database) {
                    Ok(PositionPurgeCleanup::RemoveOrderLinks) => {
                        purged_position_ids.insert(position_id);
                    }
                    Ok(PositionPurgeCleanup::None) => {}
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
        }

        if !purged_position_ids.is_empty() {
            self.index
                .order_position
                .retain(|_, position_id| !purged_position_ids.contains(position_id));
        }

        result
    }

    /// Purges the position with the `position_id` from the cache (if found).
    ///
    /// Skips open positions with a warning. Clears [`Self::position_id`] lookups that point to the
    /// purged position. Preserves pre-fill assignments when the position has yet to be created.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_position(
        &mut self,
        position_id: PositionId,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        if matches!(
            self.purge_position_entry(position_id, purge_from_database)?,
            PositionPurgeCleanup::RemoveOrderLinks
        ) {
            self.index.order_position.retain(|_, id| *id != position_id);
        }

        Ok(())
    }

    // The caller removes forward order links once per purge batch
    fn purge_position_entry(
        &mut self,
        position_id: PositionId,
        purge_from_database: bool,
    ) -> anyhow::Result<PositionPurgeCleanup> {
        // Keep the cell alive during index cleanup without cloning position history
        let position_cell = self.positions.get(&position_id).cloned();
        let position = position_cell.as_ref().map(|cell| cell.borrow());

        // Prevent purging open positions
        if let Some(ref pos) = position
            && pos.is_open()
        {
            log::warn!("Position {position_id} found open when purging, skipping purge");
            return Ok(PositionPurgeCleanup::None);
        }

        if position.is_none()
            && self.index.order_position.iter().any(|(order_id, id)| {
                *id == position_id
                    && self
                        .order_ref(order_id)
                        .is_some_and(|order| !Self::order_has_filled(&order))
            })
        {
            return Ok(PositionPurgeCleanup::None);
        }

        self.delete_position_from_database(position_id, purge_from_database)?;

        // If position exists in cache, remove it and clean up position-specific indices
        if let Some(ref pos) = position {
            self.positions.remove(&position_id);

            self.remove_position_filter_indexes(position_id, pos);

            log::info!("Purged position {position_id}");
        } else {
            log::warn!("Position {position_id} not found when purging");
        }

        // Always clean up position indices (even if position not in cache)
        self.index.position_strategy.remove(&position_id);
        self.index.position_oms.remove(&position_id);
        self.general.remove(&position_oms_key(position_id));
        self.index.position_orders.remove(&position_id);
        self.index.positions.remove(&position_id);
        self.index.positions_open.remove(&position_id);
        self.index.positions_closed.remove(&position_id);

        // Always clean up position snapshots (even if position not in cache)
        self.position_snapshots.remove(&position_id);
        self.bump_position_snapshot_revision(position_id);
        Ok(if position.is_some() {
            PositionPurgeCleanup::RemoveOrderLinks
        } else {
            PositionPurgeCleanup::None
        })
    }

    fn remove_position_filter_indexes(&mut self, position_id: PositionId, position: &Position) {
        if Self::remove_from_bucket(
            &mut self.index.venue_positions,
            &position.instrument_id.venue,
            &position_id,
        ) {
            self.index
                .venue_positions
                .remove(&position.instrument_id.venue);
        }

        if Self::remove_from_bucket(
            &mut self.index.instrument_positions,
            &position.instrument_id,
            &position_id,
        ) {
            self.index
                .instrument_positions
                .remove(&position.instrument_id);

            let instrument_orders_empty = self
                .index
                .instrument_orders
                .get(&position.instrument_id)
                .is_some_and(|orders| orders.is_empty());

            if instrument_orders_empty {
                self.index.instrument_orders.remove(&position.instrument_id);
            }
        }

        self.index
            .position_pnl_bounds
            .remove(&position.instrument_id);
        if Self::remove_from_bucket(
            &mut self.index.strategy_positions,
            &position.strategy_id,
            &position_id,
        ) {
            self.index.strategy_positions.remove(&position.strategy_id);
            let strategy_orders_empty = self
                .index
                .strategy_orders
                .get(&position.strategy_id)
                .is_some_and(|orders| orders.is_empty());

            if strategy_orders_empty {
                self.index.strategy_orders.remove(&position.strategy_id);
                self.index.strategies.remove(&position.strategy_id);
            }
        }

        if Self::remove_from_bucket(
            &mut self.index.account_positions,
            &position.account_id,
            &position_id,
        ) {
            self.index.account_positions.remove(&position.account_id);
        }
    }

    fn delete_position_from_database(
        &self,
        position_id: PositionId,
        requested: bool,
    ) -> anyhow::Result<()> {
        if requested && let Some(database) = &self.database {
            handle_persistence_result(
                format_args!("delete position {position_id}"),
                database.delete_position(&position_id),
            )?;
        }

        Ok(())
    }

    /// Purges the instrument with the `instrument_id` from the cache (if found).
    ///
    /// The instrument record and its market data are removed:
    /// any synthetic with the same id, order book and own-order-book state, quote/trade
    /// histories, mark/index/funding price histories, instrument status and close, bars
    /// for any `BarType` referencing the instrument. Order and position indexes remain
    /// while their records are retained, preserving historical queries and realized PnL.
    ///
    /// For safety, an instrument is prevented from being purged while any associated
    /// order is non-terminal (anything not in `orders_closed`, including
    /// initialized, submitted, accepted, emulated, released, or inflight states) or
    /// any associated position is non-closed.
    ///
    /// Active subscriptions and other live data-engine state are not touched here;
    /// those belong to the data and execution engines.
    ///
    /// # Warning
    ///
    /// Intended for actors and strategies that have their own lifecycle logic for
    /// deciding when an instrument is no longer needed. Purging an instrument that any
    /// other actor, strategy, or engine still relies on may cause incorrect behavior
    /// (missing instrument lookups, lost market-data history). The caller is
    /// responsible for ensuring the instrument is no longer in use before purging.
    fn purge_instrument_inner(&mut self, instrument_id: InstrumentId, skip_order_guard: bool) {
        #[cfg(feature = "defi")]
        let defi_found =
            self.pool(&instrument_id).is_some() || self.pool_profiler(&instrument_id).is_some();
        #[cfg(not(feature = "defi"))]
        let defi_found = false;

        let found = self.instruments.contains_key(&instrument_id)
            || self.synthetics.contains_key(&instrument_id)
            || defi_found;

        if !found {
            log::warn!("Instrument {instrument_id} not found when purging");
            return;
        }

        if !skip_order_guard && let Some(orders) = self.index.instrument_orders.get(&instrument_id)
        {
            let has_non_terminal = orders
                .iter()
                .any(|client_order_id| !self.index.orders_closed.contains(client_order_id));

            if has_non_terminal {
                log::warn!(
                    "Instrument {instrument_id} has non-terminal orders when purging, skipping purge"
                );
                return;
            }
        }

        if let Some(positions) = self.index.instrument_positions.get(&instrument_id) {
            let has_non_closed = positions
                .iter()
                .any(|position_id| !self.index.positions_closed.contains(position_id));

            if has_non_closed {
                log::warn!(
                    "Instrument {instrument_id} has non-closed positions when purging, skipping purge"
                );
                return;
            }
        }

        self.instruments.remove(&instrument_id);
        if self.synthetics.contains_key(&instrument_id) {
            self.synthetics_mut().remove(&instrument_id);
        }

        self.books.remove(&instrument_id);
        self.own_books.remove(&instrument_id);
        self.quotes.remove(&instrument_id);
        self.trades.remove(&instrument_id);
        self.mark_prices.remove(&instrument_id);
        self.index_prices.remove(&instrument_id);
        self.funding_rates.remove(&instrument_id);
        self.instrument_statuses.remove(&instrument_id);
        self.instrument_closes.remove(&instrument_id);
        self.greeks.remove(&instrument_id);
        self.option_greeks.remove(&instrument_id);
        let identifier = instrument_id.to_string();
        self.custom_data
            .retain(|data_type, _| data_type.identifier() != Some(identifier.as_str()));

        self.bars
            .retain(|bar_type, _| bar_type.instrument_id() != instrument_id);

        #[cfg(feature = "defi")]
        self.defi.remove_instrument(&instrument_id);

        log::info!("Purged instrument {instrument_id}");
    }

    /// Purges the instrument with the `instrument_id` from the cache.
    ///
    /// This refuses to purge when associated orders or positions remain in
    /// non-terminal state.
    pub fn purge_instrument(&mut self, instrument_id: InstrumentId) {
        self.purge_instrument_inner(instrument_id, false);
    }

    /// Purges the instrument with the `instrument_id` from the cache while skipping the
    /// non-terminal order guard.
    ///
    /// This still refuses to purge when any associated position is non-closed. Intended
    /// for actors which own an instrument-expiration lifecycle and have already invalidated
    /// any remaining order state externally, but may still observe order-terminal events
    /// arriving later than the cleanup decision. Order objects and their indexes remain
    /// available even after the instrument record is removed.
    pub fn purge_instrument_skip_order_guard(&mut self, instrument_id: InstrumentId) {
        self.purge_instrument_inner(instrument_id, true);
    }

    /// Purges all account state events which are outside the lookback window.
    ///
    /// Only events which are outside the lookback window will be purged.
    /// A value of 0 purges all but the latest account state event.
    ///
    /// When `purge_from_database` is true, also requests deletion from the backing database.
    /// Redis purges expired events and stores a replay checkpoint when it removes distinct events.
    /// PostgreSQL retains the full history.
    ///
    /// Persistence failures are logged without failing the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the backing reports a DeFi currency integrity error.
    pub fn purge_account_events(
        &mut self,
        ts_now: UnixNanos,
        lookback_secs: u64,
        purge_from_database: bool,
    ) -> anyhow::Result<()> {
        log::debug!(
            "Purging account events{}",
            if lookback_secs > 0 {
                format!(" with lookback_secs={lookback_secs}")
            } else {
                String::new()
            }
        );

        for account_cell in self.accounts.values() {
            let mut account = account_cell.borrow_mut();
            let event_count = account.event_count();
            let events_before =
                (purge_from_database && self.database.is_some()).then(|| account.events());
            account.purge_account_events(ts_now, lookback_secs);
            let count_diff = event_count - account.event_count();
            if count_diff > 0 {
                log::info!(
                    "Purged {} event(s) from account {}",
                    count_diff,
                    account.id()
                );
            }

            if let Some(database) = &self.database
                && let Some(events_before) = events_before
            {
                Self::purge_persisted_account_events(
                    database.as_ref(),
                    &account,
                    &events_before,
                    ts_now,
                    lookback_secs,
                )?;
            }
        }

        Ok(())
    }

    fn purge_persisted_account_events(
        database: &dyn CacheDatabaseAdapter,
        account: &AccountAny,
        events_before: &[AccountState],
        ts_now: UnixNanos,
        lookback_secs: u64,
    ) -> anyhow::Result<()> {
        let retained: AHashSet<_> = account
            .events()
            .iter()
            .map(|event| event.event_id)
            .collect();

        let removed: Vec<_> = events_before
            .iter()
            .map(|event| event.event_id)
            .filter(|id| !retained.contains(id))
            .collect();
        let account_id = account.id();
        handle_persistence_result(
            format_args!("purge persisted events for account {account_id}"),
            database.purge_account_events(&account_id, &removed, ts_now, lookback_secs),
        )
    }
}

type PurgedOrderVenueKey = (AccountId, InstrumentId, VenueOrderId);

fn matches_report_scope(
    order: &OrderAny,
    account_id: AccountId,
    instrument_id: InstrumentId,
) -> bool {
    order.instrument_id() == instrument_id
        && report_order_account_id(order).is_none_or(|id| id == account_id)
}

fn report_order_account_id(order: &OrderAny) -> Option<AccountId> {
    order.account_id().or_else(|| {
        order
            .events()
            .into_iter()
            .rev()
            .find_map(OrderEventAny::account_id)
    })
}

fn terminal_venue_order_id(order: &OrderAny) -> Option<VenueOrderId> {
    if order.venue_order_id().is_some() {
        return None;
    }

    order
        .events()
        .into_iter()
        .rev()
        .find_map(|event| match event {
            OrderEventAny::Canceled(_) | OrderEventAny::Expired(_) => event.venue_order_id(),
            _ => None,
        })
}

fn explicit_client_order_id(
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
) -> Option<ClientOrderId> {
    // Adapters can substitute the venue ID when their client ID mapping is unavailable
    client_order_id.filter(|id| id.as_str() != venue_order_id.as_str())
}

#[derive(Debug, Default)]
pub(super) struct PurgedOrders {
    orders: FifoCacheMap<ClientOrderId, PurgedOrder, PURGED_ORDER_CAPACITY>,
    venue_ids: AHashMap<PurgedOrderVenueKey, SmallVec<[ClientOrderId; 1]>>,
}

impl PurgedOrders {
    fn get(
        &self,
        client_order_id: Option<ClientOrderId>,
        venue_key: PurgedOrderVenueKey,
    ) -> anyhow::Result<Option<&PurgedOrder>> {
        let by_client_id = client_order_id.and_then(|id| self.orders.get(&id));
        if let Some(order) = by_client_id
            && explicit_client_order_id(client_order_id, venue_key.2).is_some()
        {
            return Ok(Some(order));
        }

        match self.venue_ids.get(&venue_key).map(SmallVec::as_slice) {
            Some([id]) => Ok(self.orders.get(id)),
            Some(_) => anyhow::bail!(
                "venue order ID {} identifies multiple purged orders",
                venue_key.2
            ),
            None => Ok(by_client_id),
        }
    }

    fn insert(&mut self, client_order_id: ClientOrderId, retained: PurgedOrder) {
        self.remove(&client_order_id);
        if let Some(evicted) = self.orders.insert_with_eviction(client_order_id, retained) {
            self.remove_venue_keys(&evicted);
        }
    }

    fn retain_venue_id(&mut self, client_order_id: ClientOrderId, venue_order_id: VenueOrderId) {
        if let Some(retained) = self.orders.get_mut(&client_order_id)
            && !retained.venue_order_ids.contains(&venue_order_id)
        {
            retained.venue_order_ids.push(venue_order_id);
            if let Some(key) = retained.venue_key(venue_order_id) {
                self.venue_ids.entry(key).or_default().push(client_order_id);
            }
        }
    }

    fn remove(&mut self, client_order_id: &ClientOrderId) {
        if let Some(retained) = self.orders.remove(client_order_id) {
            self.remove_venue_keys(&retained);
        }
    }

    fn remove_venue_keys(&mut self, retained: &PurgedOrder) {
        let client_order_id = retained.order.borrow().client_order_id();
        for venue_order_id in &retained.venue_order_ids {
            if let Some(key) = retained.venue_key(*venue_order_id)
                && let Entry::Occupied(mut entry) = self.venue_ids.entry(key)
            {
                entry.get_mut().retain(|id| *id != client_order_id);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.orders.clear();
        self.venue_ids.clear();
    }
}

#[derive(Debug)]
struct PurgedOrder {
    order: SharedCell<OrderAny>,
    position_id: Option<PositionId>,
    client_id: Option<ClientId>,
    database_purge_requested: bool,
    venue_order_ids: Vec<VenueOrderId>,
}

impl PurgedOrder {
    fn venue_key(&self, venue_order_id: VenueOrderId) -> Option<PurgedOrderVenueKey> {
        let order = self.order.borrow();
        Some((
            report_order_account_id(&order)?,
            order.instrument_id(),
            venue_order_id,
        ))
    }
}

enum OrderPurgeCleanup {
    None,
    SweepIndexes { removed_order: bool },
}

enum PositionPurgeCleanup {
    None,
    RemoveOrderLinks,
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        enums::{OrderStatus, OrderType},
        events::order::spec::{OrderModifyDeniedSpec, OrderRejectedSpec, OrderUpdatedSpec},
        identifiers::TradeId,
        instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
        orders::{builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        stubs::TestDefault,
        types::Quantity,
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::same_scope(true)]
    #[case::placeholder_is_retained_id(false)]
    fn test_reused_venue_id_defers_ambiguous_report(#[case] same_scope: bool) {
        let mut cache = Cache::default();
        let account_id = AccountId::test_default();
        let instrument_id = InstrumentId::test_default();
        let venue_order_id = VenueOrderId::from("V-REUSED");
        let placeholder = ClientOrderId::from(venue_order_id.as_str());

        let (old_id, current_account) = if same_scope {
            (ClientOrderId::from("O-OLD"), account_id)
        } else {
            (placeholder, AccountId::from("SIM-002"))
        };

        let current_id = ClientOrderId::from("O-CURRENT");
        for (client_order_id, account_id) in [(old_id, account_id), (current_id, current_account)] {
            let mut order = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .quantity(Quantity::from(1))
                .build();
            let submitted = TestOrderEventStubs::submitted(&order, account_id);
            order.apply(submitted).unwrap();
            let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
            order.apply(accepted).unwrap();
            let canceled = TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id));
            order.apply(canceled).unwrap();
            cache.add_order(order, None, None, false).unwrap();
            if client_order_id == old_id {
                cache.purge_order(client_order_id, false).unwrap();
            }
        }

        assert!(
            cache
                .order_for_runtime_report(
                    Some(placeholder),
                    venue_order_id,
                    current_account,
                    instrument_id
                )
                .is_err()
        );
        cache.purge_order(current_id, false).unwrap();
        assert!(
            cache
                .order_for_runtime_report(
                    Some(placeholder),
                    venue_order_id,
                    current_account,
                    instrument_id
                )
                .is_err()
        );

        let restored = cache
            .order_for_runtime_report(Some(old_id), venue_order_id, account_id, instrument_id)
            .unwrap()
            .unwrap();
        assert_eq!(restored.client_order_id(), old_id);
        assert_eq!(cache.client_order_id(&venue_order_id), Some(&old_id));
        assert!(!cache.order_exists(&current_id));
    }

    #[rstest]
    fn test_preacceptance_cancel_retains_venue_id_and_protects_conflicting_client_id() {
        let mut cache = Cache::default();
        let account_id = AccountId::test_default();
        let instrument_id = InstrumentId::test_default();
        let canceled_id = ClientOrderId::from("O-CANCELED-BEFORE-ACCEPTANCE");
        let canceled_venue_id = VenueOrderId::from("V-CANCELED-BEFORE-ACCEPTANCE");
        let other_id = ClientOrderId::from("O-OTHER-LIVE");
        let other_venue_id = VenueOrderId::from("V-OTHER-LIVE");
        let unassigned_id = ClientOrderId::from("O-CANCELED-WITHOUT-VENUE-ID");

        let mut canceled_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(canceled_id)
            .quantity(Quantity::from(1))
            .build();
        let submitted = TestOrderEventStubs::submitted(&canceled_order, account_id);
        canceled_order.apply(submitted).unwrap();
        let canceled =
            TestOrderEventStubs::canceled(&canceled_order, account_id, Some(canceled_venue_id));
        canceled_order.apply(canceled).unwrap();
        assert_eq!(canceled_order.venue_order_id(), None);
        cache.add_order(canceled_order, None, None, false).unwrap();
        cache.purge_order(canceled_id, false).unwrap();

        let mut unassigned = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(unassigned_id)
            .quantity(Quantity::from(1))
            .build();
        let submitted = TestOrderEventStubs::submitted(&unassigned, account_id);
        unassigned.apply(submitted).unwrap();
        let canceled = TestOrderEventStubs::canceled(&unassigned, account_id, None);
        unassigned.apply(canceled).unwrap();
        cache.add_order(unassigned, None, None, false).unwrap();
        cache.purge_order(unassigned_id, false).unwrap();

        let mut other = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(other_id)
            .quantity(Quantity::from(1))
            .build();
        let submitted = TestOrderEventStubs::submitted(&other, account_id);
        other.apply(submitted).unwrap();
        let accepted = TestOrderEventStubs::accepted(&other, account_id, other_venue_id);
        other.apply(accepted).unwrap();
        cache.add_order(other, None, None, false).unwrap();

        for conflicting_id in [other_id, unassigned_id] {
            assert!(
                cache
                    .order_for_runtime_report(
                        Some(conflicting_id),
                        canceled_venue_id,
                        account_id,
                        instrument_id
                    )
                    .is_err()
            );
        }

        assert!(!cache.order_exists(&unassigned_id));
        assert!(!cache.order_exists(&canceled_id));
        let restored = cache
            .order_for_runtime_report(None, canceled_venue_id, account_id, instrument_id)
            .unwrap()
            .unwrap();
        assert_eq!(restored.client_order_id(), canceled_id);
        assert_eq!(restored.status(), OrderStatus::Canceled);
        assert_eq!(restored.venue_order_id(), None);
        assert_eq!(
            cache.client_order_id(&canceled_venue_id),
            Some(&canceled_id)
        );
        assert_eq!(cache.client_order_id(&other_venue_id), Some(&other_id));
    }

    #[rstest]
    fn test_restore_rejected_order_after_modify_denied_uses_rejection_account() {
        let mut cache = Cache::default();
        let account_id = AccountId::test_default();
        let instrument_id = InstrumentId::test_default();
        let client_order_id = ClientOrderId::from("O-REJECTED-BEFORE-ACCEPTANCE");
        let venue_order_id = VenueOrderId::from("V-REJECTED-BEFORE-ACCEPTANCE");
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .quantity(Quantity::from(1))
            .build();
        let rejected = OrderRejectedSpec::builder()
            .client_order_id(client_order_id)
            .account_id(account_id)
            .build();
        order.apply(OrderEventAny::Rejected(rejected)).unwrap();
        let modify_denied = OrderModifyDeniedSpec::builder()
            .client_order_id(client_order_id)
            .build();
        order
            .apply(OrderEventAny::ModifyDenied(modify_denied))
            .unwrap();
        assert_eq!(order.account_id(), None);
        assert_eq!(order.last_event().account_id(), None);
        cache.add_order(order, None, None, false).unwrap();
        cache
            .index_venue_order_id(&client_order_id, &venue_order_id)
            .unwrap();
        cache.purge_order(client_order_id, false).unwrap();

        let restored = cache
            .order_for_runtime_report(None, venue_order_id, account_id, instrument_id)
            .unwrap()
            .unwrap();
        assert_eq!(restored.client_order_id(), client_order_id);
        assert_eq!(restored.status(), OrderStatus::Rejected);
        assert_eq!(
            cache.client_order_id(&venue_order_id),
            Some(&client_order_id)
        );
    }

    #[rstest]
    fn test_purged_order_eviction_removes_venue_lookup() {
        let mut cache = Cache::default();
        let account_id = AccountId::test_default();
        let instrument_id = InstrumentId::test_default();

        for i in 0..=PURGED_ORDER_CAPACITY {
            let client_order_id = ClientOrderId::from(format!("O-PURGE-{i}").as_str());
            let venue_order_id = VenueOrderId::from(format!("V-PURGE-{i}").as_str());
            let replacement_id = VenueOrderId::from(format!("V-PURGE-REPLACED-{i}").as_str());
            let indexed_alias = VenueOrderId::from(format!("V-PURGE-INDEXED-{i}").as_str());
            let mut order = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .quantity(Quantity::from(1))
                .build();

            let submitted = TestOrderEventStubs::submitted(&order, account_id);
            order.apply(submitted).unwrap();
            let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
            order.apply(accepted).unwrap();
            let updated = OrderUpdatedSpec::builder()
                .client_order_id(client_order_id)
                .instrument_id(instrument_id)
                .account_id(account_id)
                .venue_order_id(replacement_id)
                .quantity(order.quantity())
                .build();
            order.apply(OrderEventAny::Updated(updated)).unwrap();
            let canceled = TestOrderEventStubs::canceled(&order, account_id, Some(replacement_id));
            order.apply(canceled).unwrap();

            cache.add_order(order, None, None, false).unwrap();
            cache
                .index_venue_order_id(&client_order_id, &indexed_alias)
                .unwrap();
            cache.purge_order(client_order_id, false).unwrap();
        }

        assert_eq!(cache.orders_purged.orders.len(), PURGED_ORDER_CAPACITY);
        assert_eq!(
            cache.orders_purged.venue_ids.len(),
            3 * PURGED_ORDER_CAPACITY
        );

        for id in ["V-PURGE-0", "V-PURGE-REPLACED-0", "V-PURGE-INDEXED-0"] {
            let venue_order_id = VenueOrderId::from(id);
            assert!(
                cache
                    .order_for_runtime_report(None, venue_order_id, account_id, instrument_id)
                    .unwrap()
                    .is_none()
            );
        }

        let next = VenueOrderId::from("V-PURGE-INDEXED-1");
        let placeholder = ClientOrderId::from(next.as_str());
        let order = cache
            .order_for_runtime_report(Some(placeholder), next, account_id, instrument_id)
            .unwrap()
            .unwrap();
        assert_eq!(order.client_order_id(), ClientOrderId::from("O-PURGE-1"));
        assert_eq!(
            order.venue_order_id(),
            Some(VenueOrderId::from("V-PURGE-REPLACED-1"))
        );
        assert!(order.is_canceled());
        assert_eq!(cache.client_order_id(&next), Some(&order.client_order_id()));
        assert_eq!(
            cache.client_order_id(&VenueOrderId::from("V-PURGE-1")),
            Some(&order.client_order_id()),
        );
        let cached = cache
            .order_for_runtime_report(Some(placeholder), next, account_id, instrument_id)
            .unwrap()
            .unwrap();
        assert_eq!(cached.client_order_id(), order.client_order_id());
    }

    #[rstest]
    fn test_restore_venue_id_assigned_by_first_fill() {
        let mut cache = Cache::default();
        let account_id = AccountId::test_default();
        let instrument = InstrumentAny::from(audusd_sim());
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .quantity(Quantity::from(100_000))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        order.apply(submitted).unwrap();
        let trade_id = TradeId::from("T-PURGE-FIRST-FILL");
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(trade_id),
            None,
            None,
            Some(order.quantity()),
            None,
            None,
            None,
            Some(account_id),
        );
        order.apply(fill).unwrap();

        let venue_order_id = order.venue_order_id().unwrap();
        let client_order_id = order.client_order_id();
        assert!(order.venue_order_ids().is_empty());
        cache.add_order(order, None, None, false).unwrap();
        cache.purge_order(client_order_id, false).unwrap();
        let restored = cache
            .order_for_runtime_report(None, venue_order_id, account_id, instrument.id())
            .unwrap()
            .unwrap();
        assert_eq!(restored.client_order_id(), client_order_id);
        assert_eq!(restored.venue_order_id(), Some(venue_order_id));
        assert_eq!(restored.trade_ids(), vec![&trade_id]);
    }
}
