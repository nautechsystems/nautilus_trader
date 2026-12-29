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

//! DeFi-specific data engine functionality.
//!
//! This module provides DeFi processing methods for the `DataEngine`.
//! All code in this module requires the `defi` feature flag.

use std::{rc::Rc, sync::Arc};

use nautilus_common::{
    defi,
    messages::defi::{
        DefiRequestCommand, DefiSubscribeCommand, DefiUnsubscribeCommand, PoolSnapshotResponse,
        RequestPoolSnapshot,
    },
    msgbus::{self, TypedHandler},
};
use nautilus_core::UUID4;
use nautilus_model::{
    defi::{
        Blockchain, DefiData, Pool, PoolProfiler,
        data::{DexPoolData, block::BlockPosition},
        pool_analysis::PoolSnapshot,
    },
    identifiers::{ClientId, InstrumentId},
    instruments::{CurrencyPair, InstrumentAny},
};

use crate::engine::{
    DataEngine,
    pool::{
        PoolCollectHandler, PoolFlashHandler, PoolLiquidityHandler, PoolSwapHandler, PoolUpdater,
    },
};

impl DataEngine {
    /// Returns all blockchains for which blocks subscriptions exist.
    #[must_use]
    pub fn subscribed_blocks(&self) -> Vec<Blockchain> {
        self.collect_subscriptions(|client| &client.subscriptions_blocks)
    }

    /// Returns all instrument IDs for which pool subscriptions exist.
    #[must_use]
    pub fn subscribed_pools(&self) -> Vec<InstrumentId> {
        self.collect_subscriptions(|client| &client.subscriptions_pools)
    }

    /// Returns all instrument IDs for which swap subscriptions exist.
    #[must_use]
    pub fn subscribed_pool_swaps(&self) -> Vec<InstrumentId> {
        self.collect_subscriptions(|client| &client.subscriptions_pool_swaps)
    }

    /// Returns all instrument IDs for which liquidity update subscriptions exist.
    #[must_use]
    pub fn subscribed_pool_liquidity_updates(&self) -> Vec<InstrumentId> {
        self.collect_subscriptions(|client| &client.subscriptions_pool_liquidity_updates)
    }

    /// Returns all instrument IDs for which fee collect subscriptions exist.
    #[must_use]
    pub fn subscribed_pool_fee_collects(&self) -> Vec<InstrumentId> {
        self.collect_subscriptions(|client| &client.subscriptions_pool_fee_collects)
    }

    /// Returns all instrument IDs for which flash loan subscriptions exist.
    #[must_use]
    pub fn subscribed_pool_flash(&self) -> Vec<InstrumentId> {
        self.collect_subscriptions(|client| &client.subscriptions_pool_flash)
    }

    /// Handles a DeFi subscribe command, forwarding it to the target client and initializing a
    /// pool updater for pool subscriptions.
    ///
    /// Logs routing and client failures and returns `Ok(())`.
    #[expect(
        clippy::missing_errors_doc,
        reason = "routing and client failures are logged and the method always returns Ok(())"
    )]
    pub fn execute_defi_subscribe(&mut self, cmd: DefiSubscribeCommand) -> anyhow::Result<()> {
        let client_id = cmd.client_id().copied();
        if let Some(client_id) = client_id
            && self.is_external_client(client_id)
        {
            if self.config().debug {
                log::debug!("Skipping defi subscribe for external client {client_id}: {cmd:?}");
            }

            return Ok(());
        }

        let Some(client) = self.get_client(client_id.as_ref(), cmd.venue()) else {
            log::error!(
                "Cannot handle command: no client found for client_id={client_id:?}, venue={:?}",
                cmd.venue(),
            );
            return Ok(());
        };

        #[rustfmt::skip]
        let instrument_id = match &cmd {
            DefiSubscribeCommand::Pool(cmd) => Some(cmd.instrument_id),
            DefiSubscribeCommand::PoolSwaps(cmd) => Some(cmd.instrument_id),
            DefiSubscribeCommand::PoolLiquidityUpdates(cmd) => Some(cmd.instrument_id),
            DefiSubscribeCommand::PoolFeeCollects(cmd) => Some(cmd.instrument_id),
            DefiSubscribeCommand::PoolFlashEvents(cmd) => Some(cmd.instrument_id),
            DefiSubscribeCommand::Blocks(_) => None, // No pool setup needed for blocks
        };

        log::info!("Forwarding subscription to client {}", client.client_id);
        client.execute_defi_subscribe_with_retained(cmd, true);

        if let Some(instrument_id) = instrument_id {
            self.setup_pool_updater(&instrument_id, client_id.as_ref());
        }

        Ok(())
    }

    /// Handles an unsubscribe command, updating internal state and forwarding to the client.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying client operation fails.
    pub fn execute_defi_unsubscribe(&mut self, cmd: &DefiUnsubscribeCommand) -> anyhow::Result<()> {
        if let Some(client_id) = cmd.client_id()
            && self.is_external_client(*client_id)
        {
            if self.config().debug {
                log::debug!("Skipping defi unsubscribe for external client {client_id}: {cmd:?}");
            }
            return Ok(());
        }

        let Some(client) = self.get_client(cmd.client_id(), cmd.venue()) else {
            log::error!(
                "Cannot handle command: no client found for client_id={:?}, venue={:?}",
                cmd.client_id(),
                cmd.venue(),
            );
            return Ok(());
        };

        client.execute_defi_unsubscribe(cmd);

        #[rustfmt::skip]
        let instrument_id = match cmd {
            DefiUnsubscribeCommand::Pool(cmd) => cmd.instrument_id,
            DefiUnsubscribeCommand::PoolSwaps(cmd) => cmd.instrument_id,
            DefiUnsubscribeCommand::PoolLiquidityUpdates(cmd) => cmd.instrument_id,
            DefiUnsubscribeCommand::PoolFeeCollects(cmd) => cmd.instrument_id,
            DefiUnsubscribeCommand::PoolFlashEvents(cmd) => cmd.instrument_id,
            DefiUnsubscribeCommand::Blocks(_) => return Ok(()),
        };

        // The updater serves every pool subscription shape on every client
        if !self
            .get_clients()
            .iter()
            .any(|client| client.has_defi_pool_demand(&instrument_id))
        {
            self.release_pool_updater(&instrument_id);
        }

        Ok(())
    }

    /// Sends a [`DefiRequestCommand`] to a suitable data client implementation.
    ///
    /// # Errors
    ///
    /// Returns an error if no client is found for the given client ID or venue,
    /// or if the client fails to process the request.
    pub fn execute_defi_request(&mut self, req: DefiRequestCommand) -> anyhow::Result<()> {
        // Skip requests for external clients
        if let Some(cid) = req.client_id()
            && self.is_external_client(*cid)
        {
            if self.config().debug {
                log::debug!("Skipping defi data request for external client {cid}: {req:?}");
            }
            return Ok(());
        }

        if let Some(client) = self.get_client(req.client_id(), req.venue()) {
            let client_id = client.client_id();
            client
                .execute_defi_request(req)
                .map_err(|e| e.context(format!("Data client {client_id} request failed")))
        } else {
            anyhow::bail!(
                "Cannot handle request: no client found for {:?} {:?}",
                req.client_id(),
                req.venue()
            );
        }
    }

    /// Processes DeFi-specific data events.
    pub fn process_defi_data(&mut self, data: DefiData) {
        self.increment_data_count();

        match data {
            DefiData::Block(block) => {
                let topic = defi::switchboard::get_defi_blocks_topic(block.chain());
                msgbus::publish_defi_block(topic, &block);
            }
            DefiData::Pool(pool) => self.handle_pool(&pool),
            DefiData::PoolSnapshot(snapshot) => self.handle_pool_snapshot(&snapshot),
            DefiData::PoolSwap(swap) => {
                let instrument_id = swap.instrument_id;
                self.buffer_pool_event(instrument_id, "swap event", || {
                    DefiData::PoolSwap(swap.clone())
                });

                let topic = defi::switchboard::get_defi_pool_swaps_topic(instrument_id);
                msgbus::publish_defi_swap(topic, &swap);
            }
            DefiData::PoolLiquidityUpdate(update) => {
                let instrument_id = update.instrument_id;
                self.buffer_pool_event(instrument_id, "liquidity update event", || {
                    DefiData::PoolLiquidityUpdate(update.clone())
                });

                let topic = defi::switchboard::get_defi_liquidity_topic(instrument_id);
                msgbus::publish_defi_liquidity(topic, &update);
            }
            DefiData::PoolFeeCollect(collect) => {
                let instrument_id = collect.instrument_id;
                self.buffer_pool_event(instrument_id, "fee collect event", || {
                    DefiData::PoolFeeCollect(collect.clone())
                });

                let topic = defi::switchboard::get_defi_collect_topic(instrument_id);
                msgbus::publish_defi_collect(topic, &collect);
            }
            DefiData::PoolFeeProtocolUpdate(update) => {
                self.handle_pool_protocol_fee_event(
                    update.instrument_id,
                    "fee protocol update",
                    update,
                    PoolProfiler::process_fee_protocol_update,
                );
            }
            DefiData::PoolFeeProtocolCollect(collect) => {
                self.handle_pool_protocol_fee_event(
                    collect.instrument_id,
                    "fee protocol collect event",
                    collect,
                    PoolProfiler::process_fee_protocol_collect,
                );
            }
            DefiData::PoolFlash(flash) => {
                let instrument_id = flash.instrument_id;
                self.buffer_pool_event(instrument_id, "flash event", || {
                    DefiData::PoolFlash(flash.clone())
                });

                let topic = defi::switchboard::get_defi_flash_topic(instrument_id);
                msgbus::publish_defi_flash(topic, &flash);
            }
        }
    }

    fn handle_pool_protocol_fee_event<T>(
        &mut self,
        instrument_id: InstrumentId,
        event_name: &str,
        event: T,
        apply: fn(&mut PoolProfiler, &T) -> anyhow::Result<()>,
    ) where
        T: Into<DefiData>,
    {
        // Protocol-fee events are profiler infrastructure rather than subscriber streams
        if self.pool_snapshot_pending.contains_key(&instrument_id) {
            self.push_buffered_pool_event(instrument_id, event_name, event.into());
        } else if let Some(profiler) = self.cache().borrow_mut().pool_profiler_mut(&instrument_id)
            && let Err(e) = apply(profiler, &event)
        {
            log::error!("Failed to process pool {event_name}: {e}");
        }
    }

    fn buffer_pool_event(
        &mut self,
        instrument_id: InstrumentId,
        event_name: &str,
        event: impl FnOnce() -> DefiData,
    ) {
        // Subscribers receive events immediately; only hydration needs the buffered copy
        if self.pool_snapshot_pending.contains_key(&instrument_id) {
            self.push_buffered_pool_event(instrument_id, event_name, event());
        }
    }

    fn push_buffered_pool_event(
        &mut self,
        instrument_id: InstrumentId,
        event_name: &str,
        event: DefiData,
    ) {
        log::debug!("Buffering {event_name} for {instrument_id} (waiting for snapshot)");
        self.pool_event_buffers
            .entry(instrument_id)
            .or_default()
            .push(event);
    }

    fn handle_pool(&mut self, pool: &Pool) {
        let instrument = match CurrencyPair::try_from(pool) {
            Ok(instrument) => InstrumentAny::CurrencyPair(instrument),
            Err(e) => {
                log::error!(
                    "Failed to create instrument for Pool {}: {e}",
                    pool.instrument_id
                );
                return;
            }
        };

        if !self.cache_instrument(&instrument) {
            return;
        }

        if let Err(e) = self.cache().borrow_mut().add_pool(pool.clone()) {
            log::error!("Failed to add Pool to cache: {e}");
            return;
        }

        self.publish_instrument(&instrument, true);

        let topic = defi::switchboard::get_defi_pool_topic(pool.instrument_id);
        msgbus::publish_defi_pool(topic, pool);
    }

    fn handle_pool_snapshot(&mut self, snapshot: &PoolSnapshot) {
        // Replayed snapshots carry no request identity, so any pending bootstrap accepts them
        if !self
            .pool_snapshot_pending
            .contains_key(&snapshot.instrument_id)
        {
            log::warn!(
                "Received unexpected pool snapshot for {} (not in pending set)",
                snapshot.instrument_id
            );
            return;
        }

        self.hydrate_pool_profiler(snapshot);
    }

    pub(crate) fn handle_pool_snapshot_response(&mut self, response: &PoolSnapshotResponse) {
        let instrument_id = response.data.instrument_id;

        if self.pool_snapshot_pending.get(&instrument_id) != Some(&response.correlation_id) {
            log::warn!(
                "Discarding pool snapshot for {instrument_id} from stale request {}",
                response.correlation_id
            );
            return;
        }

        self.hydrate_pool_profiler(&response.data);
    }

    fn hydrate_pool_profiler(&mut self, snapshot: &PoolSnapshot) {
        let instrument_id = snapshot.instrument_id;
        log::info!(
            "Received pool snapshot for {instrument_id} at block {} with {} positions and {} ticks",
            snapshot.block_position.number,
            snapshot.positions.len(),
            snapshot.ticks.len()
        );

        // Get pool from cache
        let pool = self
            .cache()
            .borrow()
            .pool(&instrument_id)
            .map(|pool| Arc::new(pool.clone()));

        let Some(pool) = pool else {
            log::error!("Pool {instrument_id} not found in cache when processing snapshot");
            self.abandon_pool_snapshot(&instrument_id);
            return;
        };

        // Defensive: refuse stub snapshots that slipped past the bootstrap-side
        // guards. Installing one would leave Python actors observing an initialized
        // profiler with zero liquidity; better to leave the pool without a profiler
        // so the bad state is visible.
        if snapshot.positions.is_empty()
            && snapshot.ticks.is_empty()
            && snapshot.block_position.number == pool.creation_block
        {
            log::warn!(
                "Refusing empty stub snapshot for {instrument_id} at pool creation block {}; pool will remain without profiler",
                snapshot.block_position.number,
            );
            self.abandon_pool_snapshot(&instrument_id);
            return;
        }

        // Create profiler and restore from snapshot
        let mut profiler = PoolProfiler::new(pool);
        if let Err(e) = profiler.restore_from_snapshot(snapshot.clone()) {
            log::error!("Failed to restore profiler from snapshot for {instrument_id}: {e}");
            self.abandon_pool_snapshot(&instrument_id);
            return;
        }

        log::debug!("Restored pool profiler for {instrument_id} from snapshot");

        // Process buffered events
        let buffered_events = self
            .pool_event_buffers
            .remove(&instrument_id)
            .unwrap_or_default();

        if !buffered_events.is_empty() {
            log::info!(
                "Processing {} buffered events for {instrument_id}",
                buffered_events.len()
            );

            let events_to_apply = convert_and_sort_buffered_events(buffered_events);
            let applied_count = Self::apply_buffered_events_to_profiler(
                &mut profiler,
                events_to_apply,
                &snapshot.block_position,
                instrument_id,
            );

            log::info!("Applied {applied_count} buffered events to profiler for {instrument_id}");
        }

        // Add profiler to cache
        let result = self.cache().borrow_mut().add_pool_profiler(profiler);
        if let Err(e) = result {
            log::error!("Failed to add pool profiler to cache for {instrument_id}: {e}");
            self.abandon_pool_snapshot(&instrument_id);
            return;
        }

        self.pool_snapshot_pending.remove(&instrument_id);
        self.install_pool_updater(instrument_id);

        log::info!("Pool profiler setup completed for {instrument_id}, now processing live events");
    }

    fn abandon_pool_snapshot(&mut self, instrument_id: &InstrumentId) {
        self.pool_snapshot_pending.remove(instrument_id);
        self.pool_event_buffers.remove(instrument_id);
    }

    /// Subscribes a pool updater to all relevant pool data topics using typed handlers.
    fn subscribe_pool_updater_topics(&self, instrument_id: InstrumentId, updater: Rc<PoolUpdater>) {
        let priority = Some(self.msgbus_priority());

        // Subscribe swap handler
        let swap_topic = defi::switchboard::get_defi_pool_swaps_topic(instrument_id);
        let swap_handler = TypedHandler(Rc::new(PoolSwapHandler::new(Rc::clone(&updater))));
        msgbus::subscribe_defi_swaps(swap_topic.into(), swap_handler, priority);

        // Subscribe liquidity handler
        let liq_topic = defi::switchboard::get_defi_liquidity_topic(instrument_id);
        let liq_handler = TypedHandler(Rc::new(PoolLiquidityHandler::new(Rc::clone(&updater))));
        msgbus::subscribe_defi_liquidity(liq_topic.into(), liq_handler, priority);

        // Subscribe collect handler
        let collect_topic = defi::switchboard::get_defi_collect_topic(instrument_id);
        let collect_handler = TypedHandler(Rc::new(PoolCollectHandler::new(Rc::clone(&updater))));
        msgbus::subscribe_defi_collects(collect_topic.into(), collect_handler, priority);

        // Subscribe flash handler
        let flash_topic = defi::switchboard::get_defi_flash_topic(instrument_id);
        let flash_handler = TypedHandler(Rc::new(PoolFlashHandler::new(updater)));
        msgbus::subscribe_defi_flash(flash_topic.into(), flash_handler, priority);
    }

    fn apply_buffered_events_to_profiler(
        profiler: &mut PoolProfiler,
        events: Vec<DexPoolData>,
        snapshot_block: &BlockPosition,
        instrument_id: InstrumentId,
    ) -> usize {
        let snapshot_pos = (
            snapshot_block.number,
            snapshot_block.transaction_index,
            snapshot_block.log_index,
        );

        let mut applied_count = 0;

        for event in events {
            if get_event_block_position(&event) <= snapshot_pos {
                continue;
            }

            if let Err(e) = profiler.process(&event) {
                log::error!("Failed to apply buffered event to profiler for {instrument_id}: {e}");
            } else {
                applied_count += 1;
            }
        }

        applied_count
    }

    fn setup_pool_updater(&mut self, instrument_id: &InstrumentId, client_id: Option<&ClientId>) {
        if self.pool_updaters.contains_key(instrument_id)
            || self.pool_snapshot_pending.contains_key(instrument_id)
        {
            log::debug!("Pool updater for {instrument_id} already exists");
            return;
        }

        log::info!("Setting up pool updater for {instrument_id}");

        if self.cache().borrow().pool_profiler(instrument_id).is_some() {
            log::debug!("Pool profiler already exists for {instrument_id}");
        } else {
            let Some(pool) = self.cache().borrow().pool(instrument_id).cloned() else {
                self.request_pool_snapshot(instrument_id, client_id);
                return;
            };

            if !self.create_pool_profiler(*instrument_id, pool) {
                return;
            }
        }

        self.install_pool_updater(*instrument_id);
        log::debug!("Created PoolUpdater for instrument ID {instrument_id}");
    }

    fn create_pool_profiler(&self, instrument_id: InstrumentId, pool: Pool) -> bool {
        let initial_sqrt_price_x96 = pool.initial_sqrt_price_x96;
        let mut pool_profiler = PoolProfiler::new(Arc::new(pool));
        if let Some(initial_sqrt_price_x96) = initial_sqrt_price_x96 {
            if let Err(e) = pool_profiler.initialize(initial_sqrt_price_x96) {
                log::error!("Failed to initialize pool profiler for {instrument_id}: {e}");
                return false;
            }

            log::debug!(
                "Initialized pool profiler for {instrument_id} with sqrt_price {initial_sqrt_price_x96}"
            );
        } else {
            log::debug!("Created pool profiler for {instrument_id}");
        }

        if let Err(e) = self.cache().borrow_mut().add_pool_profiler(pool_profiler) {
            log::error!("Failed to add pool profiler for {instrument_id}: {e}");
            return false;
        }

        true
    }

    fn request_pool_snapshot(
        &mut self,
        instrument_id: &InstrumentId,
        client_id: Option<&ClientId>,
    ) {
        let request_id = UUID4::new();
        let ts_init = self.clock().borrow().timestamp_ns();

        let request = RequestPoolSnapshot::new(
            *instrument_id,
            client_id.copied(),
            request_id,
            ts_init,
            None,
        );

        if let Err(e) = self.execute_defi_request(DefiRequestCommand::PoolSnapshot(request)) {
            log::warn!("Failed to request pool snapshot for {instrument_id}: {e}");
        } else {
            log::debug!("Requested pool snapshot for {instrument_id}");
            self.pool_snapshot_pending
                .insert(*instrument_id, request_id);
        }
    }

    fn install_pool_updater(&mut self, instrument_id: InstrumentId) {
        let updater = Rc::new(PoolUpdater::new(&instrument_id, Rc::clone(self.cache())));

        self.subscribe_pool_updater_topics(instrument_id, Rc::clone(&updater));
        self.pool_updaters.insert(instrument_id, updater);
    }

    fn release_pool_updater(&mut self, instrument_id: &InstrumentId) {
        if let Some(updater) = self.pool_updaters.remove(instrument_id) {
            Self::unsubscribe_pool_updater_topics(*instrument_id, updater);
            log::debug!("Removed PoolUpdater for instrument ID {instrument_id}");
        }

        self.abandon_pool_snapshot(instrument_id);
    }

    pub(crate) fn clear_pool_updaters(&mut self) {
        let updaters: Vec<_> = self.pool_updaters.drain().collect();
        for (instrument_id, updater) in updaters {
            Self::unsubscribe_pool_updater_topics(instrument_id, updater);
        }

        self.abandon_pool_snapshots();
    }

    pub(crate) fn abandon_pool_snapshots(&mut self) {
        self.pool_snapshot_pending.clear();
        self.pool_event_buffers.clear();
    }

    fn unsubscribe_pool_updater_topics(instrument_id: InstrumentId, updater: Rc<PoolUpdater>) {
        let swap_topic = defi::switchboard::get_defi_pool_swaps_topic(instrument_id);
        let swap_handler = TypedHandler(Rc::new(PoolSwapHandler::new(Rc::clone(&updater))));
        msgbus::unsubscribe_defi_swaps(swap_topic.into(), &swap_handler);

        let liq_topic = defi::switchboard::get_defi_liquidity_topic(instrument_id);
        let liq_handler = TypedHandler(Rc::new(PoolLiquidityHandler::new(Rc::clone(&updater))));
        msgbus::unsubscribe_defi_liquidity(liq_topic.into(), &liq_handler);

        let collect_topic = defi::switchboard::get_defi_collect_topic(instrument_id);
        let collect_handler = TypedHandler(Rc::new(PoolCollectHandler::new(Rc::clone(&updater))));
        msgbus::unsubscribe_defi_collects(collect_topic.into(), &collect_handler);

        let flash_topic = defi::switchboard::get_defi_flash_topic(instrument_id);
        let flash_handler = TypedHandler(Rc::new(PoolFlashHandler::new(updater)));
        msgbus::unsubscribe_defi_flash(flash_topic.into(), &flash_handler);
    }
}

fn convert_and_sort_buffered_events(buffered_events: Vec<DefiData>) -> Vec<DexPoolData> {
    let mut events: Vec<DexPoolData> = buffered_events
        .into_iter()
        .filter_map(|event| match event {
            DefiData::PoolSwap(swap) => Some(DexPoolData::Swap(swap)),
            DefiData::PoolLiquidityUpdate(update) => Some(DexPoolData::LiquidityUpdate(update)),
            DefiData::PoolFeeCollect(collect) => Some(DexPoolData::FeeCollect(collect)),
            DefiData::PoolFeeProtocolUpdate(update) => Some(DexPoolData::FeeProtocolUpdate(update)),
            DefiData::PoolFeeProtocolCollect(collect) => {
                Some(DexPoolData::FeeProtocolCollect(collect))
            }
            DefiData::PoolFlash(flash) => Some(DexPoolData::Flash(flash)),
            _ => None,
        })
        .collect();

    events.sort_by_key(get_event_block_position);

    events
}

fn get_event_block_position(event: &DexPoolData) -> (u64, u32, u32) {
    (
        event.block_number(),
        event.transaction_index(),
        event.log_index(),
    )
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, sync::Arc};

    use nautilus_common::{cache::Cache, clock::VirtualClock};
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        defi::{
            Blockchain, Chain, DefiData, PoolProfiler,
            data::{DexPoolData, block::BlockPosition},
            dex::Dex,
            pool_analysis::snapshot::{PoolAnalytics, PoolSnapshot, PoolState},
        },
        identifiers::InstrumentId,
    };
    use rstest::*;

    use super::*;
    use crate::defi::fixtures::{
        create_test_block, create_test_fee_collect, create_test_fee_protocol_collect,
        create_test_fee_protocol_update, create_test_flash, create_test_liquidity_update,
        create_test_swap, make_initialized_pool_and_swap, test_chain, test_dex, test_instrument_id,
    };

    #[fixture]
    fn instrument_id() -> InstrumentId {
        test_instrument_id()
    }

    #[fixture]
    fn chain() -> Arc<Chain> {
        test_chain()
    }

    #[fixture]
    fn dex(chain: Arc<Chain>) -> Arc<Dex> {
        test_dex(&chain)
    }

    #[rstest]
    #[case::snapshot_pending(true)]
    #[case::no_snapshot_pending(false)]
    fn test_pool_events_buffer_only_for_pending_snapshot(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
        #[case] pending: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut engine = DataEngine::new(clock, cache, None);
        if pending {
            engine
                .pool_snapshot_pending
                .insert(instrument_id, UUID4::new());
        }

        let events = vec![
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                104,
                3,
                2,
            )),
            DefiData::PoolLiquidityUpdate(create_test_liquidity_update(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                102,
                1,
                4,
            )),
            DefiData::PoolFeeCollect(create_test_fee_collect(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                103,
                2,
                1,
            )),
            DefiData::PoolFlash(create_test_flash(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                101,
                4,
                3,
            )),
            DefiData::PoolFeeProtocolUpdate(create_test_fee_protocol_update(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                105,
                1,
                0,
                4,
                5,
            )),
            DefiData::PoolFeeProtocolCollect(create_test_fee_protocol_collect(
                instrument_id,
                chain,
                dex,
                106,
                2,
                1,
                10,
                20,
            )),
        ];

        for event in &events {
            engine.process_defi_data(event.clone());
        }

        assert_eq!(
            engine.pool_event_buffers.remove(&instrument_id),
            pending.then_some(events),
        );
    }

    #[rstest]
    fn test_get_event_block_position_all_variants(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let swap = create_test_swap(
            instrument_id,
            Arc::clone(&chain),
            Arc::clone(&dex),
            100,
            5,
            3,
        );
        let update = create_test_liquidity_update(
            instrument_id,
            Arc::clone(&chain),
            Arc::clone(&dex),
            200,
            10,
            7,
        );
        let collect = create_test_fee_collect(
            instrument_id,
            Arc::clone(&chain),
            Arc::clone(&dex),
            300,
            15,
            2,
        );
        let flash = create_test_flash(
            instrument_id,
            Arc::clone(&chain),
            Arc::clone(&dex),
            400,
            20,
            8,
        );
        let fee_protocol_update = create_test_fee_protocol_update(
            instrument_id,
            Arc::clone(&chain),
            Arc::clone(&dex),
            500,
            25,
            4,
            4,
            4,
        );
        let fee_protocol_collect =
            create_test_fee_protocol_collect(instrument_id, chain, dex, 600, 30, 9, 100, 200);

        assert_eq!(
            get_event_block_position(&DexPoolData::Swap(swap)),
            (100, 5, 3)
        );
        assert_eq!(
            get_event_block_position(&DexPoolData::LiquidityUpdate(update)),
            (200, 10, 7)
        );
        assert_eq!(
            get_event_block_position(&DexPoolData::FeeCollect(collect)),
            (300, 15, 2)
        );
        assert_eq!(
            get_event_block_position(&DexPoolData::Flash(flash)),
            (400, 20, 8)
        );
        assert_eq!(
            get_event_block_position(&DexPoolData::FeeProtocolUpdate(fee_protocol_update)),
            (500, 25, 4)
        );
        assert_eq!(
            get_event_block_position(&DexPoolData::FeeProtocolCollect(fee_protocol_collect)),
            (600, 30, 9)
        );
    }

    #[rstest]
    fn test_convert_and_sort_empty_events() {
        let events = convert_and_sort_buffered_events(vec![]);
        assert!(events.is_empty());
    }

    #[rstest]
    fn test_convert_and_sort_filters_non_pool_events(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let (pool, _) = make_initialized_pool_and_swap();

        let snapshot = PoolSnapshot::new(
            instrument_id,
            PoolState::default(),
            Vec::new(),
            Vec::new(),
            PoolAnalytics::default(),
            BlockPosition::new(99, "0x0".to_string(), 0, 0),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        let events = vec![
            DefiData::Block(create_test_block(Blockchain::Ethereum, 98)),
            DefiData::Pool(pool),
            DefiData::PoolSnapshot(snapshot),
            DefiData::PoolSwap(create_test_swap(instrument_id, chain, dex, 100, 0, 0)),
        ];

        let sorted = convert_and_sort_buffered_events(events);

        assert_eq!(sorted.len(), 1);
        assert!(matches!(sorted[0], DexPoolData::Swap(_)));
        assert_eq!(get_event_block_position(&sorted[0]), (100, 0, 0));
    }

    #[rstest]
    fn test_convert_and_sort_single_event(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let swap = create_test_swap(instrument_id, chain, dex, 100, 5, 3);
        let sorted = convert_and_sort_buffered_events(vec![DefiData::PoolSwap(swap)]);
        assert_eq!(sorted.len(), 1);
        assert_eq!(get_event_block_position(&sorted[0]), (100, 5, 3));
    }

    #[rstest]
    fn test_convert_and_sort_already_sorted(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let events = vec![
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                0,
                0,
            )),
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                0,
                1,
            )),
            DefiData::PoolSwap(create_test_swap(instrument_id, chain, dex, 100, 1, 0)),
        ];
        let sorted = convert_and_sort_buffered_events(events);
        assert_eq!(sorted.len(), 3);
        assert_eq!(get_event_block_position(&sorted[0]), (100, 0, 0));
        assert_eq!(get_event_block_position(&sorted[1]), (100, 0, 1));
        assert_eq!(get_event_block_position(&sorted[2]), (100, 1, 0));
    }

    #[rstest]
    fn test_convert_and_sort_reverse_order(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let events = vec![
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                2,
                5,
            )),
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                1,
                3,
            )),
            DefiData::PoolSwap(create_test_swap(instrument_id, chain, dex, 100, 0, 1)),
        ];
        let sorted = convert_and_sort_buffered_events(events);
        assert_eq!(sorted.len(), 3);
        assert_eq!(get_event_block_position(&sorted[0]), (100, 0, 1));
        assert_eq!(get_event_block_position(&sorted[1]), (100, 1, 3));
        assert_eq!(get_event_block_position(&sorted[2]), (100, 2, 5));
    }

    #[rstest]
    fn test_convert_and_sort_mixed_blocks(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let events = vec![
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                102,
                0,
                0,
            )),
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                5,
                2,
            )),
            DefiData::PoolSwap(create_test_swap(instrument_id, chain, dex, 101, 3, 1)),
        ];
        let sorted = convert_and_sort_buffered_events(events);
        assert_eq!(sorted.len(), 3);
        assert_eq!(get_event_block_position(&sorted[0]), (100, 5, 2));
        assert_eq!(get_event_block_position(&sorted[1]), (101, 3, 1));
        assert_eq!(get_event_block_position(&sorted[2]), (102, 0, 0));
    }

    #[rstest]
    fn test_convert_and_sort_mixed_event_types(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let events = vec![
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                2,
                0,
            )),
            DefiData::PoolLiquidityUpdate(create_test_liquidity_update(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                0,
                0,
            )),
            DefiData::PoolFeeCollect(create_test_fee_collect(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                1,
                0,
            )),
            DefiData::PoolFlash(create_test_flash(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                3,
                0,
            )),
            DefiData::PoolFeeProtocolCollect(create_test_fee_protocol_collect(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                5,
                0,
                10,
                20,
            )),
            DefiData::PoolFeeProtocolUpdate(create_test_fee_protocol_update(
                instrument_id,
                chain,
                dex,
                100,
                4,
                0,
                4,
                4,
            )),
        ];
        let sorted = convert_and_sort_buffered_events(events);
        assert_eq!(sorted.len(), 6);
        assert_eq!(get_event_block_position(&sorted[0]), (100, 0, 0));
        assert_eq!(get_event_block_position(&sorted[1]), (100, 1, 0));
        assert_eq!(get_event_block_position(&sorted[2]), (100, 2, 0));
        assert_eq!(get_event_block_position(&sorted[3]), (100, 3, 0));
        assert_eq!(get_event_block_position(&sorted[4]), (100, 4, 0));
        assert_eq!(get_event_block_position(&sorted[5]), (100, 5, 0));
        assert!(matches!(sorted[4], DexPoolData::FeeProtocolUpdate(_)));
        assert!(matches!(sorted[5], DexPoolData::FeeProtocolCollect(_)));
    }

    #[rstest]
    fn test_convert_and_sort_same_block_and_tx_different_log_index(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let events = vec![
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                5,
                10,
            )),
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                5,
                5,
            )),
            DefiData::PoolSwap(create_test_swap(instrument_id, chain, dex, 100, 5, 1)),
        ];
        let sorted = convert_and_sort_buffered_events(events);
        assert_eq!(sorted.len(), 3);
        assert_eq!(get_event_block_position(&sorted[0]), (100, 5, 1));
        assert_eq!(get_event_block_position(&sorted[1]), (100, 5, 5));
        assert_eq!(get_event_block_position(&sorted[2]), (100, 5, 10));
    }

    #[rstest]
    fn test_convert_and_sort_tx_index_precedes_log_index(
        instrument_id: InstrumentId,
        chain: Arc<Chain>,
        dex: Arc<Dex>,
    ) {
        let events = vec![
            DefiData::PoolSwap(create_test_swap(
                instrument_id,
                Arc::clone(&chain),
                Arc::clone(&dex),
                100,
                2,
                0,
            )),
            DefiData::PoolSwap(create_test_swap(instrument_id, chain, dex, 100, 1, 9)),
        ];
        let sorted = convert_and_sort_buffered_events(events);
        assert_eq!(get_event_block_position(&sorted[0]), (100, 1, 9));
        assert_eq!(get_event_block_position(&sorted[1]), (100, 2, 0));
    }

    #[rstest]
    fn test_apply_buffered_events_filters_to_strictly_after_snapshot() {
        let (pool, base_swap) = make_initialized_pool_and_swap();
        let instrument_id = pool.instrument_id;
        let mut profiler = PoolProfiler::new(Arc::new(pool));
        profiler
            .initialize(profiler.pool.initial_sqrt_price_x96.unwrap())
            .unwrap();
        let snapshot_block = BlockPosition::new(1000, "0xsnap".to_string(), 5, 3);

        let swap_at = |block: u64, tx: u32, log: u32| {
            let mut swap = base_swap.clone();
            swap.block = block;
            swap.transaction_index = tx;
            swap.log_index = log;
            DexPoolData::Swap(swap)
        };

        let events = vec![
            swap_at(999, 99, 99), // Earlier block: skip
            swap_at(1000, 4, 99), // Same block, earlier tx: skip
            swap_at(1000, 5, 2),  // Same block & tx, earlier log: skip
            swap_at(1000, 5, 3),  // Exact snapshot position: skip
            swap_at(1000, 5, 4),  // Same block & tx, later log: apply
            swap_at(1000, 6, 0),  // Same block, later tx with smaller log: apply
            swap_at(1001, 0, 0),  // Later block: apply
        ];

        let applied = DataEngine::apply_buffered_events_to_profiler(
            &mut profiler,
            events,
            &snapshot_block,
            instrument_id,
        );

        assert_eq!(applied, 3);
        assert_eq!(profiler.analytics.total_swaps, 3);
        let last = profiler.last_processed_event.as_ref().unwrap();
        assert_eq!(
            (last.number, last.transaction_index, last.log_index),
            (1001, 0, 0)
        );
    }

    #[rstest]
    fn test_apply_buffered_events_continues_after_event_processing_error() {
        let (pool, mut valid_swap) = make_initialized_pool_and_swap();
        let instrument_id = pool.instrument_id;
        let mut profiler = PoolProfiler::new(Arc::new(pool.clone()));
        profiler
            .initialize(pool.initial_sqrt_price_x96.unwrap())
            .unwrap();
        let snapshot_block = BlockPosition::new(1000, "0xsnap".to_string(), 0, 0);

        // Uniswap V3 fee protocol nibbles must fit in 4 bits; 20 fails packing
        let invalid_fee_update = create_test_fee_protocol_update(
            instrument_id,
            Arc::clone(&pool.chain),
            Arc::clone(&pool.dex),
            1001,
            0,
            0,
            20,
            20,
        );
        valid_swap.block = 1002;
        valid_swap.transaction_index = 0;
        valid_swap.log_index = 0;

        let applied = DataEngine::apply_buffered_events_to_profiler(
            &mut profiler,
            vec![
                DexPoolData::FeeProtocolUpdate(invalid_fee_update),
                DexPoolData::Swap(valid_swap),
            ],
            &snapshot_block,
            instrument_id,
        );

        assert_eq!(applied, 1);
        assert_eq!(profiler.analytics.total_swaps, 1);
        assert_eq!(
            profiler.last_processed_event.as_ref().map(|p| p.number),
            Some(1002)
        );
    }

    #[rstest]
    fn test_setup_pool_updater_init_failure_does_not_cache_profiler_or_install_updater() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let (mut pool, _) = make_initialized_pool_and_swap();
        let instrument_id = pool.instrument_id;
        pool.initial_tick = pool.initial_tick.map(|tick| tick + 1);
        cache.borrow_mut().add_pool(pool).unwrap();

        let mut engine = DataEngine::new(clock, Rc::clone(&cache), None);
        engine.setup_pool_updater(&instrument_id, None);

        assert!(cache.borrow().pool_profiler(&instrument_id).is_none());
        assert!(!engine.pool_updaters.contains_key(&instrument_id));
        assert!(!engine.pool_snapshot_pending.contains_key(&instrument_id));
    }
}
