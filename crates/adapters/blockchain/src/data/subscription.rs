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

use ahash::{AHashMap, AHashSet};
use alloy::primitives::{Address, keccak256};
use nautilus_core::hex;
use nautilus_model::defi::DexType;

/// Manages subscriptions to DeFi protocol events (swaps, mints, burns, collects) across different DEXs.
///
/// This manager counts the owners of each pool address per event type, so overlapping
/// subscriptions (a complete pool and a narrower event subscription) release independently.
/// It also maintains the event signature encodings for efficient filtering.
#[derive(Debug, Default)]
pub struct DefiDataSubscriptionManager {
    block_demand_explicit: bool,
    block_demand_pool_events: bool,
    block_feed_state: Option<BlockFeedState>,
    pool_swap_event_encoded: AHashMap<DexType, String>,
    pool_mint_event_encoded: AHashMap<DexType, String>,
    pool_burn_event_encoded: AHashMap<DexType, String>,
    pool_collect_event_encoded: AHashMap<DexType, String>,
    pool_flash_event_encoded: AHashMap<DexType, String>,
    pool_fee_protocol_update_event_encoded: AHashMap<DexType, String>,
    pool_fee_protocol_collect_event_encoded: AHashMap<DexType, String>,
    subscribed_pool_swaps: AHashMap<DexType, PoolEventDemand>,
    subscribed_pool_mints: AHashMap<DexType, PoolEventDemand>,
    subscribed_pool_burns: AHashMap<DexType, PoolEventDemand>,
    subscribed_pool_collects: AHashMap<DexType, PoolEventDemand>,
    subscribed_pool_flashes: AHashMap<DexType, PoolEventDemand>,
    subscribed_pool_fee_protocol_updates: AHashMap<DexType, PoolEventDemand>,
    subscribed_pool_fee_protocol_collects: AHashMap<DexType, PoolEventDemand>,
}

impl DefiDataSubscriptionManager {
    /// Creates a new [`DefiDataSubscriptionManager`] instance.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn add_block_demand(
        &mut self,
        owner: BlockFeedOwner,
        preferred_backend: BlockFeedBackend,
    ) -> Option<BlockFeedBackend> {
        match owner {
            BlockFeedOwner::Explicit => self.block_demand_explicit = true,
            BlockFeedOwner::PoolEvents => self.block_demand_pool_events = true,
        }

        self.block_feed_state.is_none().then_some(preferred_backend)
    }

    pub(crate) fn block_feed_rpc_pending(&mut self) {
        self.block_feed_state = Some(BlockFeedState::RpcPending);
    }

    pub(crate) fn block_feed_reconnecting(&mut self) {
        if self.block_feed_state == Some(BlockFeedState::Active(BlockFeedBackend::Rpc)) {
            self.block_feed_rpc_pending();
        }
    }

    pub(crate) fn block_feed_started(&mut self, backend: BlockFeedBackend) {
        self.block_feed_state = Some(BlockFeedState::Active(backend));
    }

    pub(crate) fn remove_block_demand(
        &mut self,
        owner: BlockFeedOwner,
    ) -> Option<BlockFeedBackend> {
        match owner {
            BlockFeedOwner::Explicit => self.block_demand_explicit = false,
            BlockFeedOwner::PoolEvents => self.block_demand_pool_events = false,
        }

        if self.has_block_demand() {
            None
        } else {
            self.block_feed_backend()
        }
    }

    pub(crate) fn block_feed_stopped(&mut self, backend: BlockFeedBackend) {
        if self.block_feed_backend() == Some(backend) {
            self.block_feed_state = None;
        }
    }

    pub(crate) fn clear_block_demand(&mut self) {
        self.block_demand_explicit = false;
        self.block_demand_pool_events = false;
        self.block_feed_state = None;
    }

    pub(crate) fn has_explicit_block_demand(&self) -> bool {
        self.block_demand_explicit
    }

    fn block_feed_backend(&self) -> Option<BlockFeedBackend> {
        self.block_feed_state.map(|state| match state {
            BlockFeedState::RpcPending => BlockFeedBackend::Rpc,
            BlockFeedState::Active(backend) => backend,
        })
    }

    pub(crate) fn has_pool_event_subscriptions(&self) -> bool {
        self.subscribed_pool_swaps
            .values()
            .chain(self.subscribed_pool_mints.values())
            .chain(self.subscribed_pool_burns.values())
            .chain(self.subscribed_pool_collects.values())
            .chain(self.subscribed_pool_flashes.values())
            .chain(self.subscribed_pool_fee_protocol_updates.values())
            .chain(self.subscribed_pool_fee_protocol_collects.values())
            .any(|addresses| !addresses.is_empty())
    }

    fn has_block_demand(&self) -> bool {
        self.block_demand_explicit || self.block_demand_pool_events
    }

    /// Gets all unique contract addresses subscribed for any event type for a given DEX.
    #[must_use]
    pub fn get_subscribed_dex_contract_addresses(&self, dex: &DexType) -> Vec<Address> {
        let mut unique_addresses = AHashSet::new();

        if let Some(addresses) = self.subscribed_pool_swaps.get(dex) {
            unique_addresses.extend(addresses.keys().copied());
        }

        if let Some(addresses) = self.subscribed_pool_mints.get(dex) {
            unique_addresses.extend(addresses.keys().copied());
        }

        if let Some(addresses) = self.subscribed_pool_burns.get(dex) {
            unique_addresses.extend(addresses.keys().copied());
        }

        if let Some(addresses) = self.subscribed_pool_collects.get(dex) {
            unique_addresses.extend(addresses.keys().copied());
        }

        if let Some(addresses) = self.subscribed_pool_flashes.get(dex) {
            unique_addresses.extend(addresses.keys().copied());
        }

        if let Some(addresses) = self.subscribed_pool_fee_protocol_updates.get(dex) {
            unique_addresses.extend(addresses.keys().copied());
        }

        if let Some(addresses) = self.subscribed_pool_fee_protocol_collects.get(dex) {
            unique_addresses.extend(addresses.keys().copied());
        }

        unique_addresses.into_iter().collect()
    }

    /// Gets all event signatures (keccak256 hashes) registered for a given DEX.
    #[must_use]
    pub fn get_subscribed_dex_event_signatures(&self, dex: &DexType) -> Vec<String> {
        let mut result = Vec::new();

        if let Some(swap_event_signature) = self.pool_swap_event_encoded.get(dex) {
            result.push(swap_event_signature.clone());
        }

        if let Some(mint_event_signature) = self.pool_mint_event_encoded.get(dex) {
            result.push(mint_event_signature.clone());
        }

        if let Some(burn_event_signature) = self.pool_burn_event_encoded.get(dex) {
            result.push(burn_event_signature.clone());
        }

        if let Some(collect_event_signature) = self.pool_collect_event_encoded.get(dex) {
            result.push(collect_event_signature.clone());
        }

        if let Some(flash_event_signature) = self.pool_flash_event_encoded.get(dex) {
            result.push(flash_event_signature.clone());
        }

        if let Some(fee_protocol_update_event_signature) =
            self.pool_fee_protocol_update_event_encoded.get(dex)
        {
            result.push(fee_protocol_update_event_signature.clone());
        }

        if let Some(fee_protocol_collect_event_signature) =
            self.pool_fee_protocol_collect_event_encoded.get(dex)
        {
            result.push(fee_protocol_collect_event_signature.clone());
        }

        result
    }

    /// Gets event signatures with at least one subscribed pool address for a given DEX.
    #[must_use]
    pub fn get_active_subscribed_dex_event_signatures(&self, dex: &DexType) -> Vec<String> {
        let mut result = Vec::new();

        if self
            .subscribed_pool_swaps
            .get(dex)
            .is_some_and(|addresses| !addresses.is_empty())
            && let Some(signature) = self.pool_swap_event_encoded.get(dex)
        {
            result.push(signature.clone());
        }

        if self
            .subscribed_pool_mints
            .get(dex)
            .is_some_and(|addresses| !addresses.is_empty())
            && let Some(signature) = self.pool_mint_event_encoded.get(dex)
        {
            result.push(signature.clone());
        }

        if self
            .subscribed_pool_burns
            .get(dex)
            .is_some_and(|addresses| !addresses.is_empty())
            && let Some(signature) = self.pool_burn_event_encoded.get(dex)
        {
            result.push(signature.clone());
        }

        if self
            .subscribed_pool_collects
            .get(dex)
            .is_some_and(|addresses| !addresses.is_empty())
            && let Some(signature) = self.pool_collect_event_encoded.get(dex)
        {
            result.push(signature.clone());
        }

        if self
            .subscribed_pool_flashes
            .get(dex)
            .is_some_and(|addresses| !addresses.is_empty())
            && let Some(signature) = self.pool_flash_event_encoded.get(dex)
        {
            result.push(signature.clone());
        }

        if self
            .subscribed_pool_fee_protocol_updates
            .get(dex)
            .is_some_and(|addresses| !addresses.is_empty())
            && let Some(signature) = self.pool_fee_protocol_update_event_encoded.get(dex)
        {
            result.push(signature.clone());
        }

        if self
            .subscribed_pool_fee_protocol_collects
            .get(dex)
            .is_some_and(|addresses| !addresses.is_empty())
            && let Some(signature) = self.pool_fee_protocol_collect_event_encoded.get(dex)
        {
            result.push(signature.clone());
        }

        result
    }

    /// Gets each registered pool event signature for the given DEX as a hex string,
    /// paired with the addresses of pools subscribed to that event type.
    /// Omits event types with no subscribed pools.
    #[must_use]
    pub fn get_active_pool_event_filters(&self, dex: &DexType) -> Vec<(String, Vec<Address>)> {
        let mut result = Vec::new();

        push_active_pool_event_pair(
            &mut result,
            self.pool_swap_event_encoded.get(dex),
            self.get_subscribed_pool_swap_addresses(dex),
        );
        push_active_pool_event_pair(
            &mut result,
            self.pool_mint_event_encoded.get(dex),
            self.get_subscribed_pool_mint_addresses(dex),
        );
        push_active_pool_event_pair(
            &mut result,
            self.pool_burn_event_encoded.get(dex),
            self.get_subscribed_pool_burn_addresses(dex),
        );
        push_active_pool_event_pair(
            &mut result,
            self.pool_collect_event_encoded.get(dex),
            self.get_subscribed_pool_collect_addresses(dex),
        );
        push_active_pool_event_pair(
            &mut result,
            self.pool_flash_event_encoded.get(dex),
            self.get_subscribed_pool_flash_addresses(dex),
        );
        push_active_pool_event_pair(
            &mut result,
            self.pool_fee_protocol_update_event_encoded.get(dex),
            self.get_subscribed_pool_fee_protocol_update_addresses(dex),
        );
        push_active_pool_event_pair(
            &mut result,
            self.pool_fee_protocol_collect_event_encoded.get(dex),
            self.get_subscribed_pool_fee_protocol_collect_addresses(dex),
        );

        result
    }

    /// Gets pool addresses subscribed to swap events for a given DEX.
    #[must_use]
    pub fn get_subscribed_pool_swap_addresses(&self, dex: &DexType) -> Vec<Address> {
        self.subscribed_pool_swaps
            .get(dex)
            .map_or_default(|addresses| addresses.keys().copied().collect())
    }

    /// Gets pool addresses subscribed to mint events for a given DEX.
    #[must_use]
    pub fn get_subscribed_pool_mint_addresses(&self, dex: &DexType) -> Vec<Address> {
        self.subscribed_pool_mints
            .get(dex)
            .map_or_default(|addresses| addresses.keys().copied().collect())
    }

    /// Gets pool addresses subscribed to burn events for a given DEX.
    #[must_use]
    pub fn get_subscribed_pool_burn_addresses(&self, dex: &DexType) -> Vec<Address> {
        self.subscribed_pool_burns
            .get(dex)
            .map_or_default(|addresses| addresses.keys().copied().collect())
    }

    /// Gets pool addresses subscribed to collect events for a given DEX.
    #[must_use]
    pub fn get_subscribed_pool_collect_addresses(&self, dex: &DexType) -> Vec<Address> {
        self.subscribed_pool_collects
            .get(dex)
            .map_or_default(|addresses| addresses.keys().copied().collect())
    }

    /// Gets pool addresses subscribed to flash events for a given DEX.
    #[must_use]
    pub fn get_subscribed_pool_flash_addresses(&self, dex: &DexType) -> Vec<Address> {
        self.subscribed_pool_flashes
            .get(dex)
            .map_or_default(|addresses| addresses.keys().copied().collect())
    }

    /// Gets pool addresses subscribed to fee-protocol update events for a given DEX.
    #[must_use]
    pub fn get_subscribed_pool_fee_protocol_update_addresses(&self, dex: &DexType) -> Vec<Address> {
        self.subscribed_pool_fee_protocol_updates
            .get(dex)
            .map_or_default(|addresses| addresses.keys().copied().collect())
    }

    /// Gets pool addresses subscribed to fee-protocol collect events for a given DEX.
    #[must_use]
    pub fn get_subscribed_pool_fee_protocol_collect_addresses(
        &self,
        dex: &DexType,
    ) -> Vec<Address> {
        self.subscribed_pool_fee_protocol_collects
            .get(dex)
            .map_or_default(|addresses| addresses.keys().copied().collect())
    }

    /// Gets the swap event signature for a specific DEX.
    #[must_use]
    pub fn get_dex_pool_swap_event_signature(&self, dex: &DexType) -> Option<String> {
        self.pool_swap_event_encoded.get(dex).cloned()
    }

    /// Gets the mint event signature for a specific DEX.
    #[must_use]
    pub fn get_dex_pool_mint_event_signature(&self, dex: &DexType) -> Option<String> {
        self.pool_mint_event_encoded.get(dex).cloned()
    }
    /// Gets the burn event signature for a specific DEX.
    #[must_use]
    pub fn get_dex_pool_burn_event_signature(&self, dex: &DexType) -> Option<String> {
        self.pool_burn_event_encoded.get(dex).cloned()
    }

    /// Gets the collect event signature for a specific DEX.
    #[must_use]
    pub fn get_dex_pool_collect_event_signature(&self, dex: &DexType) -> Option<String> {
        self.pool_collect_event_encoded.get(dex).cloned()
    }

    /// Gets the flash event signature for a specific DEX.
    #[must_use]
    pub fn get_dex_pool_flash_event_signature(&self, dex: &DexType) -> Option<String> {
        self.pool_flash_event_encoded.get(dex).cloned()
    }

    /// Gets the fee-protocol update event signature for a specific DEX.
    #[must_use]
    pub fn get_dex_pool_fee_protocol_update_event_signature(
        &self,
        dex: &DexType,
    ) -> Option<String> {
        self.pool_fee_protocol_update_event_encoded
            .get(dex)
            .cloned()
    }

    /// Gets the fee-protocol collect event signature for a specific DEX.
    #[must_use]
    pub fn get_dex_pool_fee_protocol_collect_event_signature(
        &self,
        dex: &DexType,
    ) -> Option<String> {
        self.pool_fee_protocol_collect_event_encoded
            .get(dex)
            .cloned()
    }

    /// Normalizes an event signature to a consistent format.
    ///
    /// Accepts:
    /// - A raw event signature like "Swap(address,address,int256,int256,uint160,uint128,int24)".
    /// - A pre-encoded topic like "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67".
    /// - A hex string without 0x prefix.
    ///
    /// Returns a normalized "0x..." format string.
    fn normalize_topic(sig: &str) -> String {
        let s = sig.trim();

        // Check if it's already a properly formatted hex string with 0x prefix
        if let Some(rest) = s.strip_prefix("0x")
            && rest.len() == 64
            && rest.chars().all(|c| c.is_ascii_hexdigit())
        {
            return format!("0x{}", rest.to_ascii_lowercase());
        }

        // Check if it's a hex string without 0x prefix
        if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
            return format!("0x{}", s.to_ascii_lowercase());
        }

        // Otherwise, it's a raw signature that needs hashing
        hex::encode_prefixed(keccak256(s.as_bytes()))
    }

    /// Registers a DEX with its event signatures for subscription management.
    ///
    /// This must be called before subscribing to any events for a DEX.
    /// Event signatures can be either raw signatures or pre-encoded keccak256 hashes.
    pub fn register_dex_for_subscriptions(
        &mut self,
        dex: DexType,
        swap_event_signature: &str,
        mint_event_signature: &str,
        burn_event_signature: &str,
        collect_event_signature: &str,
        flash_event_signature: Option<&str>,
    ) {
        self.subscribed_pool_swaps
            .insert(dex, PoolEventDemand::new());
        self.pool_swap_event_encoded
            .insert(dex, Self::normalize_topic(swap_event_signature));

        self.subscribed_pool_mints
            .insert(dex, PoolEventDemand::new());
        self.pool_mint_event_encoded
            .insert(dex, Self::normalize_topic(mint_event_signature));

        self.subscribed_pool_burns
            .insert(dex, PoolEventDemand::new());
        self.pool_burn_event_encoded
            .insert(dex, Self::normalize_topic(burn_event_signature));

        self.subscribed_pool_collects
            .insert(dex, PoolEventDemand::new());
        self.pool_collect_event_encoded
            .insert(dex, Self::normalize_topic(collect_event_signature));

        if let Some(flash_event_signature) = flash_event_signature {
            self.subscribed_pool_flashes
                .insert(dex, PoolEventDemand::new());
            self.pool_flash_event_encoded
                .insert(dex, Self::normalize_topic(flash_event_signature));
        }

        log::debug!("Registered DEX for subscriptions: {dex:?}");
    }

    /// Registers optional fee-protocol event signatures for subscription management.
    pub fn register_dex_fee_protocol_events(
        &mut self,
        dex: DexType,
        fee_protocol_update_event_signature: Option<&str>,
        fee_protocol_collect_event_signature: Option<&str>,
    ) {
        if let Some(fee_protocol_update_event_signature) = fee_protocol_update_event_signature {
            self.subscribed_pool_fee_protocol_updates
                .insert(dex, PoolEventDemand::new());
            self.pool_fee_protocol_update_event_encoded.insert(
                dex,
                Self::normalize_topic(fee_protocol_update_event_signature),
            );
        }

        if let Some(fee_protocol_collect_event_signature) = fee_protocol_collect_event_signature {
            self.subscribed_pool_fee_protocol_collects
                .insert(dex, PoolEventDemand::new());
            self.pool_fee_protocol_collect_event_encoded.insert(
                dex,
                Self::normalize_topic(fee_protocol_collect_event_signature),
            );
        }
    }

    /// Subscribes to every event type of a specific pool address on a DEX.
    pub fn subscribe_pool(&mut self, dex: DexType, address: Address) {
        self.subscribe_swaps(dex, address);
        self.subscribe_mints(dex, address);
        self.subscribe_burns(dex, address);
        self.subscribe_collects(dex, address);
        self.subscribe_flashes(dex, address);
        self.subscribe_fee_protocol_updates(dex, address);
        self.subscribe_fee_protocol_collects(dex, address);
    }

    /// Unsubscribes from every event type of a specific pool address on a DEX.
    pub fn unsubscribe_pool(&mut self, dex: DexType, address: Address) {
        self.unsubscribe_swaps(dex, address);
        self.unsubscribe_mints(dex, address);
        self.unsubscribe_burns(dex, address);
        self.unsubscribe_collects(dex, address);
        self.unsubscribe_flashes(dex, address);
        self.unsubscribe_fee_protocol_updates(dex, address);
        self.unsubscribe_fee_protocol_collects(dex, address);
    }

    /// Subscribes to swap events for a specific pool address on a DEX.
    pub fn subscribe_swaps(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_swaps.get_mut(&dex) {
            acquire_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for swap subscriptions: {dex:?}");
        }
    }

    /// Subscribes to mint events for a specific pool address on a DEX.
    pub fn subscribe_mints(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_mints.get_mut(&dex) {
            acquire_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for mint subscriptions: {dex:?}");
        }
    }

    /// Subscribes to burn events for a specific pool address on a DEX.
    pub fn subscribe_burns(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_burns.get_mut(&dex) {
            acquire_pool_event(pool_set, address);
        } else {
            log::warn!("DEX not registered for burn subscriptions: {dex:?}");
        }
    }

    /// Unsubscribes from swap events for a specific pool address on a DEX.
    pub fn unsubscribe_swaps(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_swaps.get_mut(&dex) {
            release_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for swap subscriptions: {dex:?}");
        }
    }

    /// Unsubscribes from mint events for a specific pool address on a DEX.
    pub fn unsubscribe_mints(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_mints.get_mut(&dex) {
            release_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for mint subscriptions: {dex:?}");
        }
    }

    /// Unsubscribes from burn events for a specific pool address on a DEX.
    pub fn unsubscribe_burns(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_burns.get_mut(&dex) {
            release_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for burn subscriptions: {dex:?}");
        }
    }

    /// Subscribes to collect events for a specific pool address on a DEX.
    pub fn subscribe_collects(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_collects.get_mut(&dex) {
            acquire_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for collect subscriptions: {dex:?}");
        }
    }

    /// Unsubscribes from collect events for a specific pool address on a DEX.
    pub fn unsubscribe_collects(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_collects.get_mut(&dex) {
            release_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for collect subscriptions: {dex:?}");
        }
    }

    /// Subscribes to flash events for a specific pool address on a DEX.
    pub fn subscribe_flashes(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_flashes.get_mut(&dex) {
            acquire_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for flash subscriptions: {dex:?}");
        }
    }

    /// Unsubscribes from flash events for a specific pool address on a DEX.
    pub fn unsubscribe_flashes(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_flashes.get_mut(&dex) {
            release_pool_event(pool_set, address);
        } else {
            log::error!("DEX not registered for flash subscriptions: {dex:?}");
        }
    }

    /// Subscribes to fee-protocol update events for a specific pool address on a DEX.
    pub fn subscribe_fee_protocol_updates(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_fee_protocol_updates.get_mut(&dex) {
            acquire_pool_event(pool_set, address);
        }
    }

    /// Unsubscribes from fee-protocol update events for a specific pool address on a DEX.
    pub fn unsubscribe_fee_protocol_updates(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_fee_protocol_updates.get_mut(&dex) {
            release_pool_event(pool_set, address);
        }
    }

    /// Subscribes to fee-protocol collect events for a specific pool address on a DEX.
    pub fn subscribe_fee_protocol_collects(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_fee_protocol_collects.get_mut(&dex) {
            acquire_pool_event(pool_set, address);
        }
    }

    /// Unsubscribes from fee-protocol collect events for a specific pool address on a DEX.
    pub fn unsubscribe_fee_protocol_collects(&mut self, dex: DexType, address: Address) {
        if let Some(pool_set) = self.subscribed_pool_fee_protocol_collects.get_mut(&dex) {
            release_pool_event(pool_set, address);
        }
    }
}

/// Owner count per pool address for one event kind; an address is present only while owned.
type PoolEventDemand = AHashMap<Address, usize>;

fn acquire_pool_event(demand: &mut PoolEventDemand, address: Address) {
    *demand.entry(address).or_default() += 1;
}

fn release_pool_event(demand: &mut PoolEventDemand, address: Address) {
    if let Some(owners) = demand.get_mut(&address) {
        *owners -= 1;
        if *owners == 0 {
            demand.remove(&address);
        }
    }
}

fn push_active_pool_event_pair(
    pairs: &mut Vec<(String, Vec<Address>)>,
    signature: Option<&String>,
    addresses: Vec<Address>,
) {
    let Some(signature) = signature else {
        return;
    };

    if addresses.is_empty() {
        return;
    }

    pairs.push((signature.clone(), addresses));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockFeedBackend {
    Rpc,
    HyperSync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockFeedState {
    RpcPending,
    Active(BlockFeedBackend),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockFeedOwner {
    Explicit,
    PoolEvents,
}

#[cfg(test)]
mod tests {
    use alloy::primitives::address;
    use rstest::{fixture, rstest};

    use super::*;

    #[fixture]
    fn manager() -> DefiDataSubscriptionManager {
        DefiDataSubscriptionManager::new()
    }

    #[fixture]
    fn registered_manager() -> DefiDataSubscriptionManager {
        let mut manager = DefiDataSubscriptionManager::new();
        manager.register_dex_for_subscriptions(
            DexType::UniswapV3,
            "Swap(address,address,int256,int256,uint160,uint128,int24)",
            "Mint(address,address,int24,int24,uint128,uint256,uint256)",
            "Burn(address,int24,int24,uint128,uint256,uint256)",
            "Collect(address,address,int24,int24,uint128,uint128)",
            Some("Flash(address,address,uint256,uint256,uint256,uint256)"),
        );
        manager
    }

    #[rstest]
    #[case(BlockFeedBackend::Rpc)]
    #[case(BlockFeedBackend::HyperSync)]
    fn block_feed_pool_only_stops_with_final_owner(#[case] backend: BlockFeedBackend) {
        let mut manager = DefiDataSubscriptionManager::new();

        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            Some(backend)
        );
        manager.block_feed_started(backend);

        assert_eq!(
            manager.remove_block_demand(BlockFeedOwner::PoolEvents),
            Some(backend)
        );
        manager.block_feed_stopped(backend);

        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            Some(backend)
        );
    }

    #[rstest]
    #[case(BlockFeedBackend::Rpc)]
    #[case(BlockFeedBackend::HyperSync)]
    fn block_feed_repeated_commands_are_idempotent(#[case] backend: BlockFeedBackend) {
        let mut manager = DefiDataSubscriptionManager::new();

        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::Explicit, backend),
            Some(backend)
        );
        manager.block_feed_started(backend);
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::Explicit, backend),
            None
        );

        assert_eq!(
            manager.remove_block_demand(BlockFeedOwner::Explicit),
            Some(backend)
        );
        manager.block_feed_stopped(backend);
        assert_eq!(manager.remove_block_demand(BlockFeedOwner::Explicit), None);
    }

    #[rstest]
    #[case(BlockFeedBackend::Rpc)]
    #[case(BlockFeedBackend::HyperSync)]
    fn block_feed_explicit_demand_survives_pool_unsubscribe(#[case] backend: BlockFeedBackend) {
        let mut manager = DefiDataSubscriptionManager::new();

        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::Explicit, backend),
            Some(backend)
        );
        manager.block_feed_started(backend);
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            None
        );

        assert_eq!(
            manager.remove_block_demand(BlockFeedOwner::PoolEvents),
            None
        );
        assert_eq!(
            manager.remove_block_demand(BlockFeedOwner::Explicit),
            Some(backend)
        );
    }

    #[rstest]
    #[case(BlockFeedBackend::Rpc)]
    #[case(BlockFeedBackend::HyperSync)]
    fn block_feed_pool_demand_survives_explicit_unsubscribe(#[case] backend: BlockFeedBackend) {
        let mut manager = DefiDataSubscriptionManager::new();

        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            Some(backend)
        );
        manager.block_feed_started(backend);
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::Explicit, backend),
            None
        );

        assert_eq!(manager.remove_block_demand(BlockFeedOwner::Explicit), None);
        assert_eq!(
            manager.remove_block_demand(BlockFeedOwner::PoolEvents),
            Some(backend)
        );
    }

    #[rstest]
    #[case(BlockFeedBackend::Rpc)]
    #[case(BlockFeedBackend::HyperSync)]
    fn block_feed_pool_demand_spans_dexes_addresses_and_events(#[case] backend: BlockFeedBackend) {
        let mut manager = DefiDataSubscriptionManager::new();
        let pool1 = address!("1111111111111111111111111111111111111111");
        let pool2 = address!("2222222222222222222222222222222222222222");
        let pool3 = address!("3333333333333333333333333333333333333333");

        for dex in [DexType::UniswapV3, DexType::PancakeSwapV3] {
            manager.register_dex_for_subscriptions(
                dex,
                "Swap(address,address,int256,int256,uint160,uint128,int24)",
                "Mint(address,address,int24,int24,uint128,uint256,uint256)",
                "Burn(address,int24,int24,uint128,uint256,uint256)",
                "Collect(address,address,int24,int24,uint128,uint128)",
                Some("Flash(address,address,uint256,uint256,uint256,uint256)"),
            );
        }

        manager.subscribe_swaps(DexType::UniswapV3, pool1);
        manager.subscribe_mints(DexType::UniswapV3, pool2);
        manager.subscribe_flashes(DexType::PancakeSwapV3, pool3);

        assert!(manager.has_pool_event_subscriptions());
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            Some(backend)
        );
        manager.block_feed_started(backend);

        manager.unsubscribe_swaps(DexType::UniswapV3, pool1);
        assert!(manager.has_pool_event_subscriptions());
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            None
        );

        manager.unsubscribe_mints(DexType::UniswapV3, pool2);
        assert!(manager.has_pool_event_subscriptions());
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            None
        );

        manager.unsubscribe_flashes(DexType::PancakeSwapV3, pool3);
        assert!(!manager.has_pool_event_subscriptions());
        assert_eq!(
            manager.remove_block_demand(BlockFeedOwner::PoolEvents),
            Some(backend)
        );
    }

    #[rstest]
    #[case(BlockFeedBackend::Rpc)]
    #[case(BlockFeedBackend::HyperSync)]
    fn block_feed_disconnect_clears_owners_and_backend(#[case] backend: BlockFeedBackend) {
        let mut manager = DefiDataSubscriptionManager::new();

        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::Explicit, backend),
            Some(backend)
        );
        manager.block_feed_started(backend);
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::PoolEvents, backend),
            None
        );

        manager.clear_block_demand();

        assert!(!manager.block_demand_explicit);
        assert!(!manager.block_demand_pool_events);
        assert_eq!(manager.block_feed_state, None);
        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::Explicit, backend),
            Some(backend)
        );
    }

    #[rstest]
    fn block_feed_rpc_fallback_stops_hypersync_backend() {
        let mut manager = DefiDataSubscriptionManager::new();

        assert_eq!(
            manager.add_block_demand(BlockFeedOwner::Explicit, BlockFeedBackend::Rpc),
            Some(BlockFeedBackend::Rpc)
        );
        manager.block_feed_started(BlockFeedBackend::HyperSync);

        assert_eq!(
            manager.remove_block_demand(BlockFeedOwner::Explicit),
            Some(BlockFeedBackend::HyperSync)
        );
    }

    #[rstest]
    fn test_new_creates_empty_manager(manager: DefiDataSubscriptionManager) {
        assert_eq!(
            manager
                .get_subscribed_dex_contract_addresses(&DexType::UniswapV3)
                .len(),
            0
        );
        assert_eq!(
            manager
                .get_subscribed_dex_event_signatures(&DexType::UniswapV3)
                .len(),
            0
        );
        assert!(
            manager
                .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
                .is_none()
        );
        assert!(
            manager
                .get_dex_pool_mint_event_signature(&DexType::UniswapV3)
                .is_none()
        );
        assert!(
            manager
                .get_dex_pool_burn_event_signature(&DexType::UniswapV3)
                .is_none()
        );
    }

    #[rstest]
    fn test_register_dex_for_subscriptions(registered_manager: DefiDataSubscriptionManager) {
        // Should have all four event signatures
        let signatures =
            registered_manager.get_subscribed_dex_event_signatures(&DexType::UniswapV3);
        assert_eq!(signatures.len(), 5);

        // Each signature should be properly encoded
        assert!(
            registered_manager
                .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
                .is_some()
        );
        assert!(
            registered_manager
                .get_dex_pool_mint_event_signature(&DexType::UniswapV3)
                .is_some()
        );
        assert!(
            registered_manager
                .get_dex_pool_burn_event_signature(&DexType::UniswapV3)
                .is_some()
        );
    }

    #[rstest]
    fn test_subscribe_and_get_addresses(mut registered_manager: DefiDataSubscriptionManager) {
        let pool_address = address!("1234567890123456789012345678901234567890");

        // Subscribe to swap events
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_address);

        let addresses =
            registered_manager.get_subscribed_dex_contract_addresses(&DexType::UniswapV3);
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0], pool_address);
    }

    #[rstest]
    fn test_subscribe_to_unregistered_dex(mut manager: DefiDataSubscriptionManager) {
        let pool_address = address!("1234567890123456789012345678901234567890");

        // Try to subscribe without registering - should log warning but not panic
        manager.subscribe_swaps(DexType::UniswapV3, pool_address);
        manager.subscribe_mints(DexType::UniswapV3, pool_address);
        manager.subscribe_burns(DexType::UniswapV3, pool_address);

        // Should return empty results
        let addresses = manager.get_subscribed_dex_contract_addresses(&DexType::UniswapV3);
        assert_eq!(addresses.len(), 0);
    }

    #[rstest]
    fn test_unsubscribe_removes_address(mut registered_manager: DefiDataSubscriptionManager) {
        let pool_address = address!("1234567890123456789012345678901234567890");

        // Subscribe
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_address);

        // Verify subscription
        assert_eq!(
            registered_manager
                .get_subscribed_dex_contract_addresses(&DexType::UniswapV3)
                .len(),
            1
        );

        // Unsubscribe
        registered_manager.unsubscribe_swaps(DexType::UniswapV3, pool_address);

        // Verify removal
        assert_eq!(
            registered_manager
                .get_subscribed_dex_contract_addresses(&DexType::UniswapV3)
                .len(),
            0
        );
    }

    #[rstest]
    fn test_get_event_signatures(registered_manager: DefiDataSubscriptionManager) {
        let swap_sig = registered_manager.get_dex_pool_swap_event_signature(&DexType::UniswapV3);
        let mint_sig = registered_manager.get_dex_pool_mint_event_signature(&DexType::UniswapV3);
        let burn_sig = registered_manager.get_dex_pool_burn_event_signature(&DexType::UniswapV3);

        // All should be Some and start with 0x
        assert!(swap_sig.is_some() && swap_sig.unwrap().starts_with("0x"));
        assert!(mint_sig.is_some() && mint_sig.unwrap().starts_with("0x"));
        assert!(burn_sig.is_some() && burn_sig.unwrap().starts_with("0x"));
    }

    #[rstest]
    fn test_active_event_signatures_only_include_subscribed_event_types(
        mut registered_manager: DefiDataSubscriptionManager,
    ) {
        let pool_address = address!("1234567890123456789012345678901234567890");
        let swap_sig = registered_manager
            .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
            .unwrap();
        let collect_sig = registered_manager
            .get_dex_pool_collect_event_signature(&DexType::UniswapV3)
            .unwrap();

        assert!(
            registered_manager
                .get_active_subscribed_dex_event_signatures(&DexType::UniswapV3)
                .is_empty()
        );

        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_address);
        assert_eq!(
            registered_manager.get_active_subscribed_dex_event_signatures(&DexType::UniswapV3),
            vec![swap_sig]
        );

        registered_manager.subscribe_collects(DexType::UniswapV3, pool_address);
        let active_signatures =
            registered_manager.get_active_subscribed_dex_event_signatures(&DexType::UniswapV3);

        assert_eq!(active_signatures.len(), 2);
        assert!(active_signatures.contains(&collect_sig));
    }

    #[rstest]
    fn test_fee_protocol_events_are_active_only_when_subscribed(
        mut registered_manager: DefiDataSubscriptionManager,
    ) {
        let pool_address = address!("1234567890123456789012345678901234567890");
        registered_manager.register_dex_fee_protocol_events(
            DexType::UniswapV3,
            Some("SetFeeProtocol(uint8,uint8,uint8,uint8)"),
            Some("CollectProtocol(address,address,uint128,uint128)"),
        );

        let update_sig = registered_manager
            .get_dex_pool_fee_protocol_update_event_signature(&DexType::UniswapV3)
            .unwrap();
        let collect_sig = registered_manager
            .get_dex_pool_fee_protocol_collect_event_signature(&DexType::UniswapV3)
            .unwrap();

        registered_manager.subscribe_fee_protocol_updates(DexType::UniswapV3, pool_address);
        registered_manager.subscribe_fee_protocol_collects(DexType::UniswapV3, pool_address);

        let active_signatures =
            registered_manager.get_active_subscribed_dex_event_signatures(&DexType::UniswapV3);
        let addresses =
            registered_manager.get_subscribed_dex_contract_addresses(&DexType::UniswapV3);

        assert_eq!(addresses.len(), 1);
        assert!(addresses.contains(&pool_address));
        assert!(active_signatures.contains(&update_sig));
        assert!(active_signatures.contains(&collect_sig));
    }

    #[rstest]
    fn test_active_pool_event_filters_keep_narrow_pairs(
        mut registered_manager: DefiDataSubscriptionManager,
    ) {
        let pool_a = address!("1111111111111111111111111111111111111111");
        let pool_b = address!("2222222222222222222222222222222222222222");
        let swap_sig = registered_manager
            .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
            .unwrap();
        let mint_sig = registered_manager
            .get_dex_pool_mint_event_signature(&DexType::UniswapV3)
            .unwrap();
        let burn_sig = registered_manager
            .get_dex_pool_burn_event_signature(&DexType::UniswapV3)
            .unwrap();

        assert!(
            registered_manager
                .get_active_pool_event_filters(&DexType::UniswapV3)
                .is_empty()
        );

        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_a);
        registered_manager.subscribe_mints(DexType::UniswapV3, pool_b);
        registered_manager.subscribe_burns(DexType::UniswapV3, pool_b);

        assert_eq!(
            registered_manager.get_active_pool_event_filters(&DexType::UniswapV3),
            vec![
                (swap_sig, vec![pool_a]),
                (mint_sig, vec![pool_b]),
                (burn_sig, vec![pool_b]),
            ]
        );
    }

    #[rstest]
    fn test_active_pool_event_filters_cover_overlapping_subscriptions_without_duplicates(
        mut registered_manager: DefiDataSubscriptionManager,
    ) {
        let pool_a = address!("1111111111111111111111111111111111111111");
        let pool_b = address!("2222222222222222222222222222222222222222");
        registered_manager.register_dex_fee_protocol_events(
            DexType::UniswapV3,
            Some("SetFeeProtocol(uint8,uint8,uint8,uint8)"),
            Some("CollectProtocol(address,address,uint128,uint128)"),
        );
        let swap_sig = registered_manager
            .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
            .unwrap();
        let mint_sig = registered_manager
            .get_dex_pool_mint_event_signature(&DexType::UniswapV3)
            .unwrap();
        let burn_sig = registered_manager
            .get_dex_pool_burn_event_signature(&DexType::UniswapV3)
            .unwrap();
        let collect_sig = registered_manager
            .get_dex_pool_collect_event_signature(&DexType::UniswapV3)
            .unwrap();
        let flash_sig = registered_manager
            .get_dex_pool_flash_event_signature(&DexType::UniswapV3)
            .unwrap();
        let fee_update_sig = registered_manager
            .get_dex_pool_fee_protocol_update_event_signature(&DexType::UniswapV3)
            .unwrap();
        let fee_collect_sig = registered_manager
            .get_dex_pool_fee_protocol_collect_event_signature(&DexType::UniswapV3)
            .unwrap();

        registered_manager.subscribe_pool(DexType::UniswapV3, pool_a);
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_b);
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_a);

        let mut filters = registered_manager.get_active_pool_event_filters(&DexType::UniswapV3);
        for (_, addresses) in &mut filters {
            addresses.sort_unstable();
        }

        assert_eq!(
            filters,
            vec![
                (swap_sig, vec![pool_a, pool_b]),
                (mint_sig, vec![pool_a]),
                (burn_sig, vec![pool_a]),
                (collect_sig, vec![pool_a]),
                (flash_sig, vec![pool_a]),
                (fee_update_sig, vec![pool_a]),
                (fee_collect_sig, vec![pool_a]),
            ]
        );
    }

    #[rstest]
    fn test_same_event_demand_releases_with_final_owner(
        mut registered_manager: DefiDataSubscriptionManager,
    ) {
        let pool_address = address!("1234567890123456789012345678901234567890");
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_address);
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_address);

        registered_manager.unsubscribe_swaps(DexType::UniswapV3, pool_address);
        let after_first =
            registered_manager.get_subscribed_pool_swap_addresses(&DexType::UniswapV3);
        registered_manager.unsubscribe_swaps(DexType::UniswapV3, pool_address);

        assert_eq!(after_first, vec![pool_address]);
        assert!(
            registered_manager
                .get_subscribed_pool_swap_addresses(&DexType::UniswapV3)
                .is_empty()
        );
        assert!(!registered_manager.has_pool_event_subscriptions());
    }

    #[rstest]
    fn test_unsubscribe_without_demand_is_ignored(
        mut registered_manager: DefiDataSubscriptionManager,
    ) {
        let pool_address = address!("1234567890123456789012345678901234567890");
        registered_manager.unsubscribe_swaps(DexType::UniswapV3, pool_address);
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool_address);

        assert_eq!(
            registered_manager.get_subscribed_pool_swap_addresses(&DexType::UniswapV3),
            vec![pool_address]
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum NarrowShape {
        Swaps,
        LiquidityUpdates,
        FeeCollects,
        FlashEvents,
    }

    impl NarrowShape {
        fn subscribe(self, manager: &mut DefiDataSubscriptionManager, address: Address) {
            match self {
                Self::Swaps => manager.subscribe_swaps(DexType::UniswapV3, address),
                Self::LiquidityUpdates => {
                    manager.subscribe_mints(DexType::UniswapV3, address);
                    manager.subscribe_burns(DexType::UniswapV3, address);
                }
                Self::FeeCollects => manager.subscribe_collects(DexType::UniswapV3, address),
                Self::FlashEvents => manager.subscribe_flashes(DexType::UniswapV3, address),
            }
        }

        fn unsubscribe(self, manager: &mut DefiDataSubscriptionManager, address: Address) {
            match self {
                Self::Swaps => manager.unsubscribe_swaps(DexType::UniswapV3, address),
                Self::LiquidityUpdates => {
                    manager.unsubscribe_mints(DexType::UniswapV3, address);
                    manager.unsubscribe_burns(DexType::UniswapV3, address);
                }
                Self::FeeCollects => manager.unsubscribe_collects(DexType::UniswapV3, address),
                Self::FlashEvents => manager.unsubscribe_flashes(DexType::UniswapV3, address),
            }
        }

        fn signatures(self, manager: &DefiDataSubscriptionManager) -> Vec<String> {
            let dex = DexType::UniswapV3;

            let signatures = match self {
                Self::Swaps => vec![manager.get_dex_pool_swap_event_signature(&dex)],
                Self::LiquidityUpdates => vec![
                    manager.get_dex_pool_mint_event_signature(&dex),
                    manager.get_dex_pool_burn_event_signature(&dex),
                ],
                Self::FeeCollects => vec![manager.get_dex_pool_collect_event_signature(&dex)],
                Self::FlashEvents => vec![manager.get_dex_pool_flash_event_signature(&dex)],
            };

            signatures.into_iter().map(Option::unwrap).collect()
        }
    }

    fn sorted(mut values: Vec<String>) -> Vec<String> {
        values.sort();
        values
    }

    #[rstest]
    fn test_complete_pool_overlaps_narrow_shape(
        mut registered_manager: DefiDataSubscriptionManager,
        #[values(
            NarrowShape::Swaps,
            NarrowShape::LiquidityUpdates,
            NarrowShape::FeeCollects,
            NarrowShape::FlashEvents
        )]
        narrow: NarrowShape,
        #[values(true, false)] pool_first: bool,
    ) {
        let dex = DexType::UniswapV3;
        let pool_address = address!("1234567890123456789012345678901234567890");
        registered_manager.register_dex_fee_protocol_events(
            dex,
            Some("SetFeeProtocol(uint8,uint8,uint8,uint8)"),
            Some("CollectProtocol(address,address,uint128,uint128)"),
        );
        let all_signatures = sorted(registered_manager.get_subscribed_dex_event_signatures(&dex));
        let narrow_signatures = sorted(narrow.signatures(&registered_manager));
        registered_manager.subscribe_pool(dex, pool_address);
        narrow.subscribe(&mut registered_manager, pool_address);

        if pool_first {
            registered_manager.unsubscribe_pool(dex, pool_address);
        } else {
            narrow.unsubscribe(&mut registered_manager, pool_address);
        }

        let addresses_after_first = registered_manager.get_subscribed_dex_contract_addresses(&dex);
        let signatures_after_first =
            sorted(registered_manager.get_active_subscribed_dex_event_signatures(&dex));

        if pool_first {
            narrow.unsubscribe(&mut registered_manager, pool_address);
        } else {
            registered_manager.unsubscribe_pool(dex, pool_address);
        }

        assert_eq!(all_signatures.len(), 7);
        assert_eq!(addresses_after_first, vec![pool_address]);

        if pool_first {
            assert_eq!(signatures_after_first, narrow_signatures);
        } else {
            assert_eq!(signatures_after_first, all_signatures);
        }

        assert!(
            registered_manager
                .get_subscribed_dex_contract_addresses(&dex)
                .is_empty()
        );
        assert!(
            registered_manager
                .get_active_subscribed_dex_event_signatures(&dex)
                .is_empty()
        );
        assert!(!registered_manager.has_pool_event_subscriptions());
    }

    #[rstest]
    fn test_get_combined_addresses_from_all_events(
        mut registered_manager: DefiDataSubscriptionManager,
    ) {
        let pool1 = address!("1111111111111111111111111111111111111111");
        let pool2 = address!("2222222222222222222222222222222222222222");
        let pool3 = address!("3333333333333333333333333333333333333333");

        // Subscribe different pools to different events
        registered_manager.subscribe_swaps(DexType::UniswapV3, pool1);
        registered_manager.subscribe_mints(DexType::UniswapV3, pool2);
        registered_manager.subscribe_burns(DexType::UniswapV3, pool3);

        // Should get all unique addresses
        let addresses =
            registered_manager.get_subscribed_dex_contract_addresses(&DexType::UniswapV3);
        assert_eq!(addresses.len(), 3);
        assert!(addresses.contains(&pool1));
        assert!(addresses.contains(&pool2));
        assert!(addresses.contains(&pool3));
    }

    #[rstest]
    fn test_event_signature_encoding(registered_manager: DefiDataSubscriptionManager) {
        // Known event signature and its expected keccak256 hash
        // Swap(address,address,int256,int256,uint160,uint128,int24) for UniswapV3
        let swap_sig = registered_manager
            .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
            .unwrap();

        // Should be properly formatted hex string
        assert!(swap_sig.starts_with("0x"));
        assert_eq!(swap_sig.len(), 66); // 0x + 64 hex chars (32 bytes)

        // Verify it's valid hex
        let hex_part = &swap_sig[2..];
        assert!(hex_part.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[rstest]
    #[case(DexType::UniswapV3)]
    #[case(DexType::UniswapV2)]
    fn test_complete_subscription_workflow(#[case] dex_type: DexType) {
        let mut manager = DefiDataSubscriptionManager::new();
        let pool1 = address!("1111111111111111111111111111111111111111");
        let pool2 = address!("2222222222222222222222222222222222222222");

        // Step 1: Register DEX
        manager.register_dex_for_subscriptions(
            dex_type,
            "Swap(address,uint256,uint256)",
            "Mint(address,uint256)",
            "Burn(address,uint256)",
            "Collect(address,uint256,uint256)",
            Some("Flash(address,address,uint256,uint256,uint256,uint256)"),
        );

        // Step 2: Subscribe to events
        manager.subscribe_swaps(dex_type, pool1);
        manager.subscribe_swaps(dex_type, pool2);
        manager.subscribe_mints(dex_type, pool1);
        manager.subscribe_burns(dex_type, pool2);

        // Step 3: Verify subscriptions
        let addresses = manager.get_subscribed_dex_contract_addresses(&dex_type);
        assert_eq!(addresses.len(), 2);
        assert!(addresses.contains(&pool1));
        assert!(addresses.contains(&pool2));

        // Step 4: Get event signatures
        let signatures = manager.get_subscribed_dex_event_signatures(&dex_type);
        assert_eq!(signatures.len(), 5);

        // Step 5: Unsubscribe from some events
        manager.unsubscribe_swaps(dex_type, pool1);
        manager.unsubscribe_burns(dex_type, pool2);

        // Step 6: Verify remaining subscriptions (only pool1 mint remains)
        let remaining = manager.get_subscribed_dex_contract_addresses(&dex_type);
        assert!(remaining.contains(&pool1)); // Still has mint subscription
        assert!(remaining.contains(&pool2)); // Still has swap subscription
    }

    #[rstest]
    fn test_register_with_raw_signatures() {
        let mut manager = DefiDataSubscriptionManager::new();

        // Register with raw event signatures
        manager.register_dex_for_subscriptions(
            DexType::UniswapV3,
            "Swap(address,address,int256,int256,uint160,uint128,int24)",
            "Mint(address,address,int24,int24,uint128,uint256,uint256)",
            "Burn(address,int24,int24,uint128,uint256,uint256)",
            "Collect(address,address,int24,int24,uint128,uint128)",
            Some("Flash(address,address,uint256,uint256,uint256,uint256)"),
        );

        // Known keccak256 hashes for UniswapV3 events
        let swap_sig = manager
            .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
            .unwrap();
        let mint_sig = manager
            .get_dex_pool_mint_event_signature(&DexType::UniswapV3)
            .unwrap();
        let burn_sig = manager
            .get_dex_pool_burn_event_signature(&DexType::UniswapV3)
            .unwrap();

        // Verify the exact hash values
        assert_eq!(
            swap_sig,
            "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"
        );
        assert_eq!(
            mint_sig,
            "0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde"
        );
        assert_eq!(
            burn_sig,
            "0x0c396cd989a39f4459b5fa1aed6a9a8dcdbc45908acfd67e028cd568da98982c"
        );
    }

    #[rstest]
    fn test_register_with_pre_encoded_signatures() {
        let mut manager = DefiDataSubscriptionManager::new();

        // Register with pre-encoded keccak256 hashes (with 0x prefix)
        manager.register_dex_for_subscriptions(
            DexType::UniswapV3,
            "Swap(address,address,int256,int256,uint160,uint128,int24)",
            "Mint(address,address,int24,int24,uint128,uint256,uint256)",
            "Burn(address,int24,int24,uint128,uint256,uint256)",
            "Collect(address,address,int24,int24,uint128,uint128)",
            Some("Flash(address,address,uint256,uint256,uint256,uint256)"),
        );

        // Should store them unchanged (normalized to lowercase)
        let swap_sig = manager
            .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
            .unwrap();
        let mint_sig = manager
            .get_dex_pool_mint_event_signature(&DexType::UniswapV3)
            .unwrap();
        let burn_sig = manager
            .get_dex_pool_burn_event_signature(&DexType::UniswapV3)
            .unwrap();

        assert_eq!(
            swap_sig,
            "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"
        );
        assert_eq!(
            mint_sig,
            "0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde"
        );
        assert_eq!(
            burn_sig,
            "0x0c396cd989a39f4459b5fa1aed6a9a8dcdbc45908acfd67e028cd568da98982c"
        );
    }

    #[rstest]
    fn test_register_with_pre_encoded_signatures_no_prefix() {
        let mut manager = DefiDataSubscriptionManager::new();

        // Register with pre-encoded hashes without 0x prefix
        manager.register_dex_for_subscriptions(
            DexType::UniswapV3,
            "Swap(address,address,int256,int256,uint160,uint128,int24)",
            "Mint(address,address,int24,int24,uint128,uint256,uint256)",
            "Burn(address,int24,int24,uint128,uint256,uint256)",
            "Collect(address,address,int24,int24,uint128,uint128)",
            Some("Flash(address,address,uint256,uint256,uint256,uint256)"),
        );

        // Should add 0x prefix and normalize to lowercase
        let swap_sig = manager
            .get_dex_pool_swap_event_signature(&DexType::UniswapV3)
            .unwrap();
        let mint_sig = manager
            .get_dex_pool_mint_event_signature(&DexType::UniswapV3)
            .unwrap();
        let burn_sig = manager
            .get_dex_pool_burn_event_signature(&DexType::UniswapV3)
            .unwrap();

        assert_eq!(
            swap_sig,
            "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"
        );
        assert_eq!(
            mint_sig,
            "0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde"
        );
        assert_eq!(
            burn_sig,
            "0x0c396cd989a39f4459b5fa1aed6a9a8dcdbc45908acfd67e028cd568da98982c"
        );
    }
}
