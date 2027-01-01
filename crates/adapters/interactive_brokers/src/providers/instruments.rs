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

//! Interactive Brokers instrument provider implementation.

mod cache;
mod chains;
mod contracts;
mod venues;

#[cfg(test)]
mod tests;

use std::{collections::HashMap, fs, path::Path, str::FromStr, sync::Arc, time::Duration};

use anyhow::Context;
use dashmap::DashMap;
use ibapi::contracts::{
    Contract, ContractDetailsWithLastTrade, ContractMonth, Exchange, SecurityType,
};
use jiff::{Span, Timestamp, tz::Offset};
use nautilus_common::{
    cache::Cache, config::ConfigResult, live::sender::EventSender, messages::DataEvent,
};
use nautilus_model::{
    identifiers::{InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::{
    common::{
        Symbology,
        contracts::{
            ConfiguredContract, KEY_BUILD_FUTURES_CHAIN, KEY_BUILD_OPTIONS_CHAIN,
            KEY_MAX_EXPIRY_DAYS, KEY_MIN_EXPIRY_DAYS, KEY_OPTIONS_CHAIN_EXCHANGE,
            KEY_OPTIONS_CHAIN_EXCHANGE_ALT, parse_contract_with_legs,
        },
        enums::{IbAction, IbSecurityType},
        spreads::{
            create_spread_instrument_id, is_spread_instrument_id,
            parse_spread_instrument_id_to_legs,
        },
        symbology::{
            SMART_ROUTER, continuous_future_request, determine_venue_from_contract,
            exchange_to_mic_venue, expiry_text, futures_class_month_request,
            futures_classless_requests, futures_local_symbol_request, hkfe_index_option_request,
            option_local_symbol_request, stock_local_symbol_request, symbol_mic_venue,
        },
    },
    config::InteractiveBrokersInstrumentProviderConfig,
    providers::parse::{
        expiry_timestring_to_unix_nanos, last_trade_zone, parse_ib_contract_with_last_trade_zone,
        parse_spread_instrument_any,
    },
};

pub(crate) const OCC_LISTING_BY_ID: &str = "ibOccListingById";

/// Interactive Brokers instrument provider.
///
/// This provider fetches contract details from Interactive Brokers using the `rust-ibapi` library
/// and converts them to NautilusTrader instruments.
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        unsendable,
        from_py_object
    )
)]
#[derive(Clone, Debug)]
pub struct InteractiveBrokersInstrumentProvider {
    /// Configuration for the provider.
    config: InteractiveBrokersInstrumentProviderConfig,
    /// Contract and instrument ID mapping policy.
    symbology: Symbology,
    /// Cache mapping contract IDs to instrument IDs.
    contract_id_to_instrument_id: Arc<DashMap<i32, InstrumentId>>,
    /// Cache mapping instrument IDs to instruments.
    instruments: Arc<DashMap<InstrumentId, InstrumentAny>>,
    /// Cache mapping instrument IDs to contract details.
    contract_details: Arc<DashMap<InstrumentId, ContractDetailsWithLastTrade>>,
    /// Cache mapping instrument IDs to IB contracts.
    contracts: Arc<DashMap<InstrumentId, Contract>>,
    /// Dedicated cache for price magnifiers for fast lookups.
    price_magnifiers: Arc<DashMap<InstrumentId, i32>>,
    lookups: Arc<Mutex<Lookups>>,
    /// Publishes the instruments loaded from contract IDs IB reported to the node's cache.
    reported_instrument_sender: Arc<std::sync::OnceLock<EventSender<DataEvent>>>,
    /// Guards startup loading and records whether every configured input resolved.
    startup_initialized: Arc<tokio::sync::Mutex<bool>>,
}

#[derive(Debug, Default)]
struct Lookups {
    // Orders failure publication and clearing across connects.
    generation: u64,
    // The transport session and epoch of ibapi's link state at the last lookup.
    link: LinkKey,
    contracts: HashMap<i32, Arc<tokio::sync::OnceCell<Option<InstrumentId>>>>,
    // Each entry stores when to retry, whether the lookup settled the ID, and the link it ran
    // under; an entry of another link is ignored.
    contracts_failed: HashMap<i32, (tokio::time::Instant, bool, LinkKey)>,
    instruments_failed: HashMap<InstrumentId, (tokio::time::Instant, bool, LinkKey)>,
}

/// The transport session and epoch of ibapi's link state (`ibapi::notices::LinkState`). IB answers no
/// security definition for valid contracts while TWS cannot reach it, so a lookup failure holds
/// only for the session and epoch it was recorded under: a reconnect starts a new session, and a
/// 1101 or 1102 a new epoch.
type LinkKey = (u64, u64);

fn link_key(client: &ibapi::Client) -> LinkKey {
    let state = client.link_state();
    (state.session, state.epoch)
}

trait StartupInstrumentLoader {
    async fn load_instrument_id(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<InstrumentId>>;

    async fn load_contract(
        &self,
        configured: &ConfiguredContract,
    ) -> anyhow::Result<Vec<InstrumentId>>;
}

struct IbStartupInstrumentLoader<'a> {
    provider: &'a InteractiveBrokersInstrumentProvider,
    client: &'a ibapi::Client,
}

impl StartupInstrumentLoader for IbStartupInstrumentLoader<'_> {
    async fn load_instrument_id(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<InstrumentId>> {
        self.provider.forget_instrument_lookup(&instrument_id);
        self.provider
            .load_with_return_async(self.client, instrument_id, None)
            .await
    }

    async fn load_contract(
        &self,
        configured: &ConfiguredContract,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        let spec = configured.chain_spec_json();
        self.provider
            .load_contract_spec(self.client, &configured.contract, spec.as_ref())
            .await
    }
}

/// The instruments loaded from an IB contract spec, and what failed while loading them.
#[derive(Debug, Default)]
pub(crate) struct ContractSpecLoad {
    /// The instruments loaded.
    pub(crate) instrument_ids: Vec<InstrumentId>,
    /// What failed without failing the whole load.
    pub(crate) failures: Vec<String>,
}

impl InteractiveBrokersInstrumentProvider {
    /// Create a new `InteractiveBrokersInstrumentProvider`.
    ///
    /// # Errors
    ///
    /// Returns an error if configured contracts contain duplicates.
    pub fn new(config: InteractiveBrokersInstrumentProviderConfig) -> ConfigResult<Self> {
        config.validate()?;

        let symbology = Symbology::new(config.symbology_method)
            .with_futures_year_digits(config.futures_year_digits)
            .with_share_class_space(config.share_class_space);

        Ok(Self {
            config,
            symbology,
            contract_id_to_instrument_id: Arc::new(DashMap::new()),
            instruments: Arc::new(DashMap::new()),
            contract_details: Arc::new(DashMap::new()),
            contracts: Arc::new(DashMap::new()),
            price_magnifiers: Arc::new(DashMap::new()),
            lookups: Arc::default(),
            reported_instrument_sender: Arc::new(std::sync::OnceLock::new()),
            startup_initialized: Arc::new(tokio::sync::Mutex::new(false)),
        })
    }

    /// Initialize the provider by loading cache if configured.
    ///
    /// Loads instruments from the cache file when `cache_path` is configured and the cache is
    /// valid.
    ///
    /// # Errors
    ///
    /// Returns an error if configured contracts repeat.
    pub async fn initialize(&self) -> anyhow::Result<()> {
        self.validate()?;

        if let Some(ref cache_path) = self.config.cache_path {
            match self.load_cache(cache_path).await {
                Ok(cache_loaded) => {
                    if cache_loaded {
                        log::debug!(
                            "Initialized provider with {} instruments from cache",
                            self.count()
                        );
                    } else {
                        log::debug!("Cache file not found or expired, starting with empty cache");
                    }
                }
                Err(e) => {
                    log::warn!("Failed to load cache during initialization: {e}");
                }
            }
        }

        Ok(())
    }

    /// Initializes the provider and resolves every configured startup input.
    ///
    /// Successful initialization is idempotent. A failed attempt remains retryable.
    ///
    /// # Errors
    ///
    /// Returns an error if initialization fails or any configured input cannot be loaded.
    pub async fn initialize_with_client(
        &self,
        client: &ibapi::Client,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        let loader = IbStartupInstrumentLoader {
            provider: self,
            client,
        };

        self.initialize_with_loader(&loader).await
    }

    async fn initialize_with_loader<L>(&self, loader: &L) -> anyhow::Result<Vec<InstrumentId>>
    where
        L: StartupInstrumentLoader + Sync,
    {
        let mut initialized = self.startup_initialized.lock().await;
        if *initialized {
            return Ok(Vec::new());
        }

        self.initialize().await?;
        let loaded_ids = self.load_configured_instruments(loader).await?;
        *initialized = true;
        Ok(loaded_ids)
    }

    async fn load_configured_instruments<L>(&self, loader: &L) -> anyhow::Result<Vec<InstrumentId>>
    where
        L: StartupInstrumentLoader + Sync,
    {
        let mut loaded_ids = Vec::new();
        let mut unresolved = Vec::new();
        let mut configured_ids: Vec<_> = self.config.load_ids.iter().copied().collect();
        configured_ids.sort_unstable();

        for instrument_id in configured_ids {
            match loader
                .load_instrument_id(instrument_id)
                .await
                .with_context(|| {
                    format!("Failed to load configured IB instrument ID {instrument_id}")
                })? {
                Some(loaded_id) => loaded_ids.push(loaded_id),
                None => unresolved.push(format!("instrument ID {instrument_id}")),
            }
        }

        for (index, configured) in self.config.load_contracts.iter().enumerate() {
            let contract = &configured.contract;

            let mut contract_ids = loader.load_contract(configured).await.with_context(|| {
                format!("Failed to load configured IB contract at index {index}: {contract:?}")
            })?;

            if contract_ids.is_empty() {
                unresolved.push(format!("contract at index {index}: {contract:?}"));
            } else {
                loaded_ids.append(&mut contract_ids);
            }
        }

        if !unresolved.is_empty() {
            anyhow::bail!(
                "Unable to resolve configured Interactive Brokers instruments: {}",
                unresolved.join(", ")
            );
        }

        loaded_ids.sort_unstable();
        loaded_ids.dedup();
        Ok(loaded_ids)
    }

    /// Get an instrument by its ID.
    ///
    /// # Returns
    ///
    /// Returns the instrument if found, `None` otherwise.
    #[must_use]
    pub fn find(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny> {
        self.instruments
            .get(instrument_id)
            .map(|entry| entry.value().clone())
    }

    #[must_use]
    pub(crate) fn find_all(&self, instrument_ids: &[InstrumentId]) -> Vec<InstrumentAny> {
        instrument_ids
            .iter()
            .filter_map(|instrument_id| self.find(instrument_id))
            .collect()
    }

    /// Get an instrument by contract ID.
    ///
    /// # Returns
    ///
    /// Returns the instrument if found, `None` otherwise.
    #[must_use]
    pub fn find_by_contract_id(&self, contract_id: i32) -> Option<InstrumentAny> {
        self.get_instrument_id_by_contract_id(contract_id)
            .and_then(|instrument_id| self.find(&instrument_id))
    }

    /// Get an instrument ID by contract ID.
    ///
    /// # Returns
    ///
    /// Returns the instrument ID if found, `None` otherwise.
    #[must_use]
    pub fn get_instrument_id_by_contract_id(&self, contract_id: i32) -> Option<InstrumentId> {
        self.contract_id_to_instrument_id
            .get(&contract_id)
            .map(|entry| *entry.value())
    }

    /// Returns whether [`Self::load_reported_contracts`] found no instrument for `contract_id`
    /// in the last 10 minutes: IB has no security definition for it, such as an expired option,
    /// or no instrument can be built from its contract details. A loaded instrument takes
    /// precedence. A failure recorded under an earlier transport session or epoch of ibapi's link
    /// state than the last lookup ran under no longer counts, as after a reconnect or TWS
    /// reporting its link to IB restored, and connect forgets it.
    #[must_use]
    pub fn contract_id_unloadable(&self, contract_id: i32) -> bool {
        let lookups = self.lookups.lock();
        lookups
            .contracts_failed
            .get(&contract_id)
            .is_some_and(|entry| {
                entry.1
                    && entry.2 == lookups.link
                    && tokio::time::Instant::now() < entry.0
                    && self.get_instrument_id_by_contract_id(contract_id).is_none()
            })
    }

    /// Check if a security type should be filtered.
    ///
    /// # Returns
    ///
    /// Returns `true` if the security type should be filtered.
    #[must_use]
    pub fn is_filtered_sec_type(&self, sec_type: &str) -> bool {
        IbSecurityType::from_str(sec_type)
            .is_ok_and(|sec_type| self.config.filter_sec_types.contains(&sec_type))
    }

    /// Get all cached instruments.
    ///
    /// # Returns
    ///
    /// Returns a vector of all cached instruments.
    #[must_use]
    pub fn get_all(&self) -> Vec<InstrumentAny> {
        self.instruments
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Get the number of cached instruments.
    ///
    /// # Returns
    ///
    /// Returns the number of cached instruments.
    #[must_use]
    pub fn count(&self) -> usize {
        self.instruments.len()
    }

    /// Get price magnifier for an instrument ID.
    ///
    /// Price magnifier allows execution and strike prices to be reported consistently
    /// with market data and historical data.
    ///
    /// This method first checks the dedicated price magnifier cache for fast lookup.
    /// If not found, it falls back to checking contract details. If still not found,
    /// it returns the default value of 1 and logs a warning if the instrument exists.
    ///
    /// # Returns
    ///
    /// Returns the price magnifier if found, otherwise 1.
    #[must_use]
    pub fn get_price_magnifier(&self, instrument_id: &InstrumentId) -> i32 {
        if let Some(magnifier) = self.price_magnifier(instrument_id) {
            return magnifier;
        }

        // Not found - check if instrument exists (might not have contract details loaded yet)
        if self.instruments.contains_key(instrument_id) {
            log::debug!(
                "Price magnifier not found for instrument {instrument_id} (has instrument but no contract details), using default 1"
            );
        } else {
            log::trace!(
                "Price magnifier not found for instrument {instrument_id} (instrument not loaded), using default 1"
            );
        }

        // Default to 1 if not found
        1
    }

    /// Returns the price magnifier the provider holds for an instrument, from its IB contract
    /// details or cached instrument metadata, or `None` when it holds none.
    #[must_use]
    pub fn price_magnifier(&self, instrument_id: &InstrumentId) -> Option<i32> {
        if let Some(magnifier) = self.price_magnifiers.get(instrument_id) {
            return Some(normalize_price_magnifier(*magnifier.value()));
        }

        let magnifier = normalize_price_magnifier(
            self.contract_details
                .get(instrument_id)?
                .value()
                .details
                .price_magnifier,
        );
        self.price_magnifiers.insert(*instrument_id, magnifier);
        Some(magnifier)
    }

    /// Returns an instrument's price magnifier, requesting its contract details from IB when the
    /// provider holds none and waiting at most `timeout` for them.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, does not complete within `timeout`, or IB returns
    /// no contract details for the instrument, so its price magnifier is unknown.
    pub async fn ensure_price_magnifier_async(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        timeout: Duration,
    ) -> anyhow::Result<i32> {
        self.ensure_price_magnifier_with(instrument_id, timeout, || async {
            if is_spread_instrument_id(&instrument_id) {
                self.fetch_spread_instrument(client, instrument_id, true, None)
                    .await
                    .map(|_| ())
            } else {
                self.fetch_contract_details(client, instrument_id, true, None)
                    .await
            }
        })
        .await
    }

    async fn ensure_price_magnifier_with<F, Fut>(
        &self,
        instrument_id: InstrumentId,
        timeout: Duration,
        load: F,
    ) -> anyhow::Result<i32>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        if let Some(magnifier) = self.price_magnifier(&instrument_id) {
            return Ok(magnifier);
        }

        // IB can keep the connection open without completing the response, so the wait is
        // bounded and the command is denied rather than left pending
        tokio::time::timeout(timeout, load())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "Timed out after {timeout:?} loading IB contract details for {instrument_id}"
                )
            })?
            .with_context(|| format!("Failed to load IB contract details for {instrument_id}"))?;

        self.price_magnifier(&instrument_id).with_context(|| {
            format!("IB price magnifier for {instrument_id} is unknown: no contract details loaded")
        })
    }

    fn validate(&self) -> ConfigResult<()> {
        self.config.validate()
    }
}

fn normalize_price_magnifier(price_magnifier: i32) -> i32 {
    if price_magnifier > 0 {
        price_magnifier
    } else {
        1
    }
}

fn expiry_bound_from_days(days: Option<u32>) -> Option<String> {
    days.map(|days| {
        Offset::UTC
            .to_datetime(Timestamp::now())
            .date()
            .saturating_add(Duration::from_secs(u64::from(days) * 86_400))
            .strftime("%Y%m%d")
            .to_string()
    })
}

/// Where IB reported a contract, which decides what its exchange means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContractSource {
    /// An open or completed order: the exchange the order was sent to.
    OrderEcho,
    /// An execution: the exchange that filled it.
    Execution,
}

/// Returns whether `contract`'s ID identifies it in the contract ID cache.
///
/// A continuous future's contract details carry the ID of the front-month future it resolves to,
/// so that ID identifies the future, not the continuous one. TWS echoes one placeholder ID per
/// exchange for every combo (BAG), so a combo is identified by its legs, not by that ID.
pub(crate) fn contract_id_identifies(contract: &Contract) -> bool {
    contract.contract_id != 0
        && !matches!(
            contract.security_type,
            Some(SecurityType::ContinuousFuture | SecurityType::Spread)
        )
}
