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

//! Interactive Brokers instrument provider implementation.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use dashmap::{DashMap, mapref::entry::Entry};
use ibapi::{
    contracts::{ComboLegOpenClose, Contract, Exchange, LegAction, SecurityType, Symbol},
    prelude::StreamExt,
    subscriptions::{Drained, SubscriptionItem},
};
use jiff::{Timestamp, tz::Offset};
use nautilus_common::{cache::Cache, config::ConfigResult};
use nautilus_core::Params;
use nautilus_model::{
    identifiers::{InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
};
use serde::{Deserialize, Serialize};

use crate::{
    common::{
        Symbology,
        contracts::{
            ConfiguredContract, KEY_BUILD_FUTURES_CHAIN, KEY_BUILD_OPTIONS_CHAIN,
            KEY_MAX_EXPIRY_DAYS, KEY_MIN_EXPIRY_DAYS, KEY_OPTIONS_CHAIN_EXCHANGE,
            KEY_OPTIONS_CHAIN_EXCHANGE_ALT, contract_to_json_value, parse_contract_from_json,
        },
        enums::{IbAction, IbSecurityType},
        spreads::{
            create_spread_instrument_id, is_spread_instrument_id,
            parse_spread_instrument_id_to_legs,
        },
        symbology::{
            determine_venue_from_contract, exchange_to_mic_venue, is_canonical_occ_option_symbol,
            possible_exchanges_for_instrument, symbol_mic_venue,
        },
    },
    config::{InteractiveBrokersInstrumentProviderConfig, SymbologyMethod},
    providers::parse::{
        expiry_timestring_to_unix_nanos, parse_ib_contract_to_instrument,
        parse_spread_instrument_any, split_last_trade_date, trim_last_trade_date,
    },
};

/// How long a spread build waits at most for the contract details of legs held without them.
pub(crate) const HELD_LEG_DETAILS_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const OCC_LISTING_BY_ID: &str = "ibOccListingById";

fn is_occ_listing_outside_opra(instrument_id: &InstrumentId) -> bool {
    instrument_id.venue.as_str() != "OPRA"
        && is_canonical_occ_option_symbol(instrument_id.symbol.as_str())
}

fn is_occ_listing_loaded_by_id(instrument: &InstrumentAny) -> bool {
    is_occ_listing_outside_opra(&instrument.id())
        && instrument
            .info()
            .and_then(|info| info.get_bool(OCC_LISTING_BY_ID))
            == Some(true)
}

fn mark_occ_listing_by_id(instrument: &mut InstrumentAny) {
    if let InstrumentAny::OptionContract(option) = instrument {
        let mut info = option.info.as_deref().cloned().unwrap_or_default();
        info.insert(OCC_LISTING_BY_ID.to_string(), serde_json::Value::Bool(true));
        option.info = Some(Params::new(info));
    }
}

/// Cache structure for persistent instrument caching.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct InstrumentCache {
    /// Timestamp when cache was created.
    cache_timestamp: Timestamp,
    /// Contract ID to Instrument ID mappings.
    contract_id_to_instrument_id: Vec<(i32, String)>,
    /// Instrument ID to Price Magnifier mappings.
    price_magnifiers: Vec<(String, i32)>,
    /// Instrument ID to IB contracts.
    #[serde(default)]
    contracts: Vec<(String, Contract)>,
    /// Instrument ID to IB contract details.
    #[serde(default)]
    contract_details: Vec<(String, ibapi::contracts::ContractDetails)>,
    /// Instruments serialized as JSON strings (since `InstrumentAny` is serializable).
    instruments: Vec<(String, String)>, // (instrument_id, json)
}

/// Interactive Brokers instrument provider.
///
/// This provider fetches contract details from Interactive Brokers using the `rust-ibapi` library
/// and converts them to NautilusTrader instruments.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        unsendable,
        from_py_object
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(
        module = "nautilus_trader.adapters.interactive_brokers"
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
    contract_details: Arc<DashMap<InstrumentId, ibapi::contracts::ContractDetails>>,
    /// Cache mapping instrument IDs to IB contracts.
    contracts: Arc<DashMap<InstrumentId, Contract>>,
    /// Dedicated cache for price magnifiers for fast lookups.
    price_magnifiers: Arc<DashMap<InstrumentId, i32>>,
    /// Guards startup loading and records whether every configured input resolved.
    startup_initialized: Arc<tokio::sync::Mutex<bool>>,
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

#[derive(Clone, Copy, Default)]
struct LoadOptions {
    force_update: bool,
    allow_partial: bool,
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
            startup_initialized: Arc::new(tokio::sync::Mutex::new(false)),
        })
    }

    /// Initialize the provider by loading cache if configured.
    ///
    /// This is equivalent to Python's `provider.initialize()` method.
    /// It loads instruments from cache if `cache_path` is configured and cache is valid.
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
                        tracing::debug!(
                            "Initialized provider with {} instruments from cache",
                            self.count()
                        );
                    } else {
                        tracing::debug!(
                            "Cache file not found or expired, starting with empty cache"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to load cache during initialization: {}", e);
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

    pub(crate) fn seed_from_cache(&self, cache: &Cache) -> usize {
        let instruments = cache
            .instrument_ids(None)
            .into_iter()
            .filter_map(|instrument_id| cache.instrument(instrument_id).cloned());
        let count = self.add_cached_instruments(instruments);
        if count > 0 {
            tracing::debug!("Seeded IB instrument provider with {count} cached instruments");
        }

        count
    }

    pub(crate) fn seed_occ_listing_from_cache(&self, cache: &Cache, instrument_id: &InstrumentId) {
        self.seed_occ_listing_marker(cache, instrument_id);

        // Read the reporting owner's marker before seeding an alias can replace that owner
        let contract_id = self
            .contracts
            .get(instrument_id)
            .map(|contract| contract.contract_id)
            .filter(|id| *id != 0)
            .or_else(|| {
                let instrument @ InstrumentAny::OptionContract(_) =
                    cache.instrument(instrument_id)?
                else {
                    return None;
                };

                contract_from_instrument_info(instrument).map(|contract| contract.contract_id)
            });

        if let Some(owner) = contract_id.and_then(|id| self.get_instrument_id_by_contract_id(id))
            && owner != *instrument_id
        {
            self.seed_occ_listing_marker(cache, &owner);
        }
    }

    fn seed_occ_listing_marker(&self, cache: &Cache, instrument_id: &InstrumentId) {
        if let Some(instrument) = cache.instrument(instrument_id)
            && is_occ_listing_loaded_by_id(instrument)
            && self.instruments.contains_key(instrument_id)
            && !self.occ_listing_loaded_by_id(*instrument_id)
        {
            self.store_instrument_definition(instrument.clone(), false);
        }
    }

    /// Adds instruments already held by the Nautilus cache into the provider cache.
    ///
    /// This mirrors the Python provider's use of `client._cache` for venue resolution and for
    /// recovering stored IB contract metadata from `instrument.info["contract"]`.
    pub fn add_cached_instruments<I>(&self, instruments: I) -> usize
    where
        I: IntoIterator<Item = InstrumentAny>,
    {
        self.upsert_cached_instruments(instruments, false)
    }

    pub(crate) fn update_cached_instrument(&self, instrument: InstrumentAny) {
        if self
            .find(&instrument.id())
            .is_none_or(|previous| previous.ts_init() <= instrument.ts_init())
        {
            self.upsert_cached_instruments([instrument], true);
        }
    }

    fn upsert_cached_instruments(
        &self,
        instruments: impl IntoIterator<Item = InstrumentAny>,
        force_instrument_update: bool,
    ) -> usize {
        let mut added = 0;

        for instrument in instruments {
            let instrument_id = instrument.id();

            let Some(contract) = contract_from_instrument_info(&instrument) else {
                continue;
            };

            let Some(price_magnifier) =
                price_magnifier_from_instrument_info(&instrument).filter(|value| *value >= 0)
            else {
                continue;
            };

            if self.cache_instrument(
                instrument_id,
                instrument,
                None,
                Some(contract),
                Some(price_magnifier),
                force_instrument_update,
            ) {
                added += 1;
            }
        }

        added
    }

    /// Determine venue from contract using provider configuration.
    ///
    /// This is equivalent to Python's `determine_venue_from_contract` method.
    /// It uses the config's symbol-to-venue mapping and exchange-to-venue conversion settings.
    ///
    /// # Returns
    ///
    /// The determined venue.
    pub fn determine_venue(
        &self,
        contract: &Contract,
        contract_details: Option<&ibapi::contracts::ContractDetails>,
    ) -> Venue {
        Venue::from(self.venue_name(contract, contract_details))
    }

    fn venue_name(
        &self,
        contract: &Contract,
        contract_details: Option<&ibapi::contracts::ContractDetails>,
    ) -> String {
        if matches!(contract.security_type, SecurityType::Stock) {
            return symbol_mic_venue(contract, &self.config.symbol_to_mic_venue)
                .unwrap_or_else(|| self.resolve_stock_exchange_from_contract(contract));
        }

        let valid_exchanges = contract_details.map(|details| details.valid_exchanges.join(","));
        determine_venue_from_contract(
            contract,
            &self.config.symbol_to_mic_venue,
            self.config.convert_exchange_to_mic_venue,
            valid_exchanges.as_deref(),
        )
    }

    fn resolve_stock_exchange_from_contract(&self, contract: &Contract) -> String {
        let cached_venue = self.resolve_cached_symbol_venue(contract);
        if let Some(venue) = cached_venue.as_deref()
            && Self::is_compatible_cached_stock_venue(venue, contract.primary_exchange.as_str())
        {
            return venue.to_string();
        }

        if !contract.primary_exchange.as_str().is_empty()
            && contract.primary_exchange.as_str() != "SMART"
        {
            return if self.config.convert_exchange_to_mic_venue {
                exchange_to_mic_venue(contract.primary_exchange.as_str())
                    .unwrap_or_else(|| contract.primary_exchange.as_str().to_string())
            } else {
                contract.primary_exchange.as_str().to_string()
            };
        }

        if contract.exchange.as_str() == "SMART"
            && let Some(venue) = cached_venue
        {
            return venue;
        }

        let exchange = contract.exchange.as_str();
        if self.config.convert_exchange_to_mic_venue {
            exchange_to_mic_venue(exchange).unwrap_or_else(|| exchange.to_string())
        } else {
            exchange.to_string()
        }
    }

    fn is_compatible_cached_stock_venue(venue: &str, primary_exchange: &str) -> bool {
        if primary_exchange.is_empty() || primary_exchange == "SMART" {
            return true;
        }

        venue == primary_exchange
            || exchange_to_mic_venue(primary_exchange).is_some_and(|mic| mic == venue)
    }

    fn resolve_cached_symbol_venue(&self, contract: &Contract) -> Option<String> {
        self.instruments.iter().find_map(|entry| {
            let instrument = entry.value();
            let instrument_id = instrument.id();
            (instrument_id.symbol.as_str() == contract.symbol.as_str())
                .then(|| instrument_id.venue.to_string())
        })
    }

    /// Get the symbology method from the provider configuration.
    pub fn symbology_method(&self) -> SymbologyMethod {
        self.symbology.method()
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

    pub(crate) fn has_position_report_coverage(&self, instrument_id: InstrumentId) -> bool {
        self.conflicting_occ_listing_owner(instrument_id).is_none()
    }

    pub(crate) fn conflicting_occ_listing_owner(
        &self,
        instrument_id: InstrumentId,
    ) -> Option<(i32, InstrumentId)> {
        self.conflicting_listing_owner(instrument_id)
            .filter(|(_, owner)| {
                self.occ_listing_loaded_by_id(instrument_id)
                    || self.occ_listing_loaded_by_id(*owner)
            })
    }

    fn conflicting_listing_owner(
        &self,
        instrument_id: InstrumentId,
    ) -> Option<(i32, InstrumentId)> {
        let contract_id = self
            .contracts
            .get(&instrument_id)
            .map(|contract| contract.contract_id)
            .filter(|id| *id != 0)?;
        let owner = self.get_instrument_id_by_contract_id(contract_id)?;
        (owner != instrument_id).then_some((contract_id, owner))
    }

    pub(crate) fn conflicting_occ_execution_owner(
        &self,
        instrument_id: InstrumentId,
    ) -> Option<(InstrumentId, i32, InstrumentId)> {
        if let Ok(legs) = parse_spread_instrument_id_to_legs(&instrument_id) {
            return legs.into_iter().find_map(|(leg_id, _)| {
                self.conflicting_occ_listing_owner(leg_id)
                    .map(|(contract_id, owner)| (leg_id, contract_id, owner))
            });
        }

        self.conflicting_occ_listing_owner(instrument_id)
            .map(|(contract_id, owner)| (instrument_id, contract_id, owner))
    }

    /// Resolve an instrument ID from an IB contract using provider symbology and venue rules.
    ///
    /// This first checks the provider's contract ID cache, then derives the instrument ID using the
    /// configured symbology method and `determine_venue`.
    ///
    /// # Errors
    ///
    /// Returns an error if the contract cannot be converted to an instrument ID or a recovered
    /// BAG has a leg that conflicts with its position reporting ID.
    pub fn resolve_instrument_id_for_contract(
        &self,
        contract: &Contract,
    ) -> anyhow::Result<InstrumentId> {
        if contract.contract_id != 0
            && let Some(instrument_id) = self.get_instrument_id_by_contract_id(contract.contract_id)
        {
            if contract.security_type == SecurityType::Spread {
                self.validate_occ_spread_owner(instrument_id)?;
            }

            return Ok(instrument_id);
        }

        if contract.security_type == SecurityType::Spread {
            return self.resolve_spread_instrument_id_for_contract(contract);
        }

        let venue = self.determine_venue(contract, None);

        self.symbology.instrument_id(contract, Some(venue))
    }

    fn resolve_spread_instrument_id_for_contract(
        &self,
        contract: &Contract,
    ) -> anyhow::Result<InstrumentId> {
        let spread_instrument_id = self.spread_instrument_id_for_contract(contract)?;

        if self.find(&spread_instrument_id).is_none() {
            anyhow::bail!("Resolved BAG spread {spread_instrument_id} is not cached");
        }

        Ok(spread_instrument_id)
    }

    /// Returns the spread instrument ID of a BAG contract from its cached leg instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the contract has no combo legs, a leg is not cached, or a leg action
    /// is invalid. Recovery from a cached spread can also fail if a leg conflicts with its
    /// position reporting ID.
    pub fn spread_instrument_id_for_contract(
        &self,
        contract: &Contract,
    ) -> anyhow::Result<InstrumentId> {
        self.spread_instrument_id_from_leg_contracts(contract, None)
    }

    pub(crate) fn spread_instrument_id_with_cached_definitions(
        &self,
        contract: &Contract,
        cache: &Cache,
    ) -> anyhow::Result<InstrumentId> {
        self.spread_instrument_id_from_leg_contracts(contract, Some(cache))
    }

    fn spread_instrument_id_from_leg_contracts(
        &self,
        contract: &Contract,
        cache: Option<&Cache>,
    ) -> anyhow::Result<InstrumentId> {
        if contract.combo_legs.is_empty() {
            anyhow::bail!("Cannot resolve BAG contract without combo legs or cached contract ID");
        }

        let mut contract_legs = contract
            .combo_legs
            .iter()
            .map(|leg| {
                let action = IbAction::from_str(leg.action.as_str())
                    .context("Invalid BAG combo leg action")?;
                let ratio = leg.ratio * action.signed_multiplier();
                Ok((leg.contract_id, ratio))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let mapped_id = self.spread_instrument_id_for_mapped_legs(&contract_legs);
        if let Ok(id) = mapped_id.as_ref()
            && self.instruments.contains_key(id)
        {
            self.validate_occ_spread_owner(*id)?;
            return Ok(*id);
        }

        contract_legs.sort_unstable();
        if let Some(id) = self.cached_spread_instrument_id(&contract_legs, cache) {
            for (leg_id, _) in parse_spread_instrument_id_to_legs(&id)? {
                if let Some((contract_id, owner)) = self.conflicting_listing_owner(leg_id) {
                    anyhow::bail!(
                        "Cannot reconcile IB BAG {id}: {leg_id} has contract ID {contract_id}, reported under {owner}",
                    );
                }
            }

            return Ok(id);
        }

        mapped_id
    }

    fn validate_occ_spread_owner(&self, spread_id: InstrumentId) -> anyhow::Result<()> {
        if let Some((leg_id, contract_id, owner)) = self.conflicting_occ_execution_owner(spread_id)
        {
            anyhow::bail!(
                "Cannot reconcile IB BAG {spread_id}: {leg_id} has contract ID {contract_id}, reported under {owner}",
            );
        }

        Ok(())
    }

    fn spread_instrument_id_for_mapped_legs(
        &self,
        contract_legs: &[(i32, i32)],
    ) -> anyhow::Result<InstrumentId> {
        let mut leg_tuples = Vec::with_capacity(contract_legs.len());
        for &(contract_id, ratio) in contract_legs {
            let leg_instrument_id = self
                .get_instrument_id_by_contract_id(contract_id)
                .with_context(|| {
                    format!("Cannot resolve BAG leg con_id {contract_id} to cached instrument ID")
                })?;

            leg_tuples.push((leg_instrument_id, ratio));
        }

        create_spread_instrument_id(&leg_tuples)
            .context("Failed to create spread instrument ID from BAG combo legs")
    }

    fn cached_spread_instrument_id(
        &self,
        contract_legs: &[(i32, i32)],
        cache: Option<&Cache>,
    ) -> Option<InstrumentId> {
        let mut spread_ids: HashSet<_> = self
            .instruments
            .iter()
            .filter(|entry| entry.value().is_spread())
            .map(|entry| *entry.key())
            .collect();

        if let Some(cache) = cache {
            // Cached spreads may have a definition before the provider has qualified their BAG
            spread_ids.extend(cache.instrument_ids(None).into_iter().filter_map(|id| {
                cache
                    .instrument(id)
                    .is_some_and(InstrumentAny::is_spread)
                    .then_some(*id)
            }));
        }

        let mut matches = spread_ids.into_iter().filter(|id| {
            let Ok(legs) = parse_spread_instrument_id_to_legs(id) else {
                return false;
            };

            if legs.len() != contract_legs.len() {
                return false;
            }

            let Some(mut cached_legs) = legs
                .iter()
                .map(|(id, ratio)| {
                    let contract = self.contracts.get(id)?;
                    Some((contract.contract_id, *ratio))
                })
                .collect::<Option<Vec<_>>>()
            else {
                return false;
            };

            cached_legs.sort_unstable();
            cached_legs == contract_legs
        });

        let id = matches.next()?;
        matches.next().is_none().then_some(id)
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
            tracing::debug!(
                "Price magnifier not found for instrument {} (has instrument but no contract details), using default 1",
                instrument_id
            );
        } else {
            tracing::trace!(
                "Price magnifier not found for instrument {} (instrument not loaded), using default 1",
                instrument_id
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
                .price_magnifier,
        );
        self.price_magnifiers.insert(*instrument_id, magnifier);
        Some(magnifier)
    }

    /// Seeds an instrument's IB contract and price magnifier from the Nautilus cache when the
    /// provider holds no price magnifier for it, and returns the magnifier the provider then
    /// holds.
    ///
    /// An instrument another client loads after this provider was seeded reaches the cache, with
    /// its contract and magnifier in `info`, but not this provider.
    pub(crate) fn seed_price_magnifier_from_cache(
        &self,
        cache: &Cache,
        instrument_id: &InstrumentId,
    ) -> Option<i32> {
        if let Some(magnifier) = self.price_magnifier(instrument_id) {
            return Some(magnifier);
        }

        if let Some(instrument) = cache.instrument(instrument_id) {
            self.add_cached_instruments([instrument.clone()]);
        }

        self.price_magnifier(instrument_id)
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

    /// Get an instrument by IB Contract.
    ///
    /// This is equivalent to Python's `get_instrument` method.
    /// Supports BAG contracts by auto-loading legs.
    ///
    /// # Returns
    ///
    /// Returns the instrument if found, `None` otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails.
    pub async fn get_instrument(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        let mut load = ContractSpecLoad::default();
        self.load_contract_into(client, contract, None, LoadOptions::default(), &mut load)
            .await?;
        Ok(load.instrument_ids.first().and_then(|id| self.find(id)))
    }

    async fn load_contract_into(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        spec: Option<&serde_json::Value>,
        options: LoadOptions,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<()> {
        if self.is_filtered_sec_type(&contract.security_type.to_string()) {
            return Ok(());
        }

        if !options.force_update
            && let Some(instrument) = self.find_by_contract_id(contract.contract_id)
            && self.cached_contract_matches(instrument.id(), contract, spec)
        {
            load.instrument_ids.push(instrument.id());
            return Ok(());
        }

        if contract.security_type == SecurityType::Spread && !contract.combo_legs.is_empty() {
            self.fetch_bag_contract_into(client, contract, options, load)
                .await?;
            return Ok(());
        }

        self.fetch_contract_rows_into(client, contract, None, options, load)
            .await
    }

    async fn fetch_contract_rows_into(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        venue: Option<Venue>,
        options: LoadOptions,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<()> {
        let mut rows =
            contract_rows_for_load(client, contract, options, &mut load.failures).await?;
        if contract.contract_id != 0 {
            rows.retain(|row| row.contract.contract_id == contract.contract_id);
        }
        self.process_contract_details(rows, venue, options.force_update, load);
        Ok(())
    }

    fn cached_contract_matches(
        &self,
        id: InstrumentId,
        request: &Contract,
        spec: Option<&serde_json::Value>,
    ) -> bool {
        let Some(fields) = spec.and_then(serde_json::Value::as_object) else {
            return true;
        };
        let request = contract_to_json_value(request);
        let cached = self
            .instrument_id_to_ib_contract(&id)
            .map(|contract| contract_to_json_value(&contract));
        fields.iter().all(|(key, value)| {
            key == "conId"
                || value.is_null()
                || value.as_str() == Some("")
                || request.get(key).is_none_or(|selector| {
                    cached.as_ref().and_then(|contract| contract.get(key)) == Some(selector)
                })
        })
    }

    pub(crate) async fn load_contract_spec(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        spec: Option<&serde_json::Value>,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        self.load_contract_spec_inner(client, contract, spec, LoadOptions::default())
            .await
            .map(|load| load.instrument_ids)
    }

    /// Loads the instruments of `contract` as [`Self::load_contract_spec`] does, and also returns
    /// what failed along the way without failing the whole load, such as an option expiry whose
    /// contracts IB did not return.
    pub(crate) async fn load_contract_spec_with_failures(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        spec: Option<&serde_json::Value>,
        force_update: bool,
    ) -> anyhow::Result<ContractSpecLoad> {
        self.load_contract_spec_inner(
            client,
            contract,
            spec,
            LoadOptions {
                force_update,
                allow_partial: true,
            },
        )
        .await
    }

    async fn load_contract_spec_inner(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        spec: Option<&serde_json::Value>,
        options: LoadOptions,
    ) -> anyhow::Result<ContractSpecLoad> {
        let mut load = ContractSpecLoad::default();
        let result = self
            .load_contract_spec_into(client, contract, spec, &mut load, options)
            .await;

        if let Err(e) = result {
            if !options.allow_partial || load.instrument_ids.is_empty() {
                return Err(e);
            }
            load.failures.push(format!("{e:#}"));
        }
        load.instrument_ids.sort_unstable();
        load.instrument_ids.dedup();
        Ok(load)
    }

    async fn load_contract_spec_into(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        spec: Option<&serde_json::Value>,
        load: &mut ContractSpecLoad,
        options: LoadOptions,
    ) -> anyhow::Result<()> {
        let build_futures_chain = json_opt_bool(spec, KEY_BUILD_FUTURES_CHAIN)
            .or(self.config.build_futures_chain)
            .unwrap_or(false);
        let build_options_chain = json_opt_bool(spec, KEY_BUILD_OPTIONS_CHAIN)
            .or(self.config.build_options_chain)
            .unwrap_or(false);
        let min_expiry_days = json_u32(spec, KEY_MIN_EXPIRY_DAYS).or(self.config.min_expiry_days);
        let max_expiry_days = json_u32(spec, KEY_MAX_EXPIRY_DAYS).or(self.config.max_expiry_days);
        let options_chain_exchange = json_string(spec, KEY_OPTIONS_CHAIN_EXCHANGE)
            .or_else(|| json_string(spec, KEY_OPTIONS_CHAIN_EXCHANGE_ALT));

        let chain_contract = if contract.security_type == SecurityType::ContinuousFuture
            && (build_futures_chain || build_options_chain)
        {
            qualify_continuous_future(
                client,
                contract,
                options.allow_partial.then_some(&mut load.failures),
            )
            .await?
        } else if build_futures_chain && contract.contract_id > 0 {
            let mut query = contract.clone();
            // The input parser defaults an omitted security type to STK. A conId can name any
            // security, so let TWS identify it before constructing the futures query.
            if query.security_type == SecurityType::Stock
                && spec.is_none_or(|value| value.get("secType").is_none())
            {
                query.security_type = SecurityType::Other(String::new());
            }
            contract_rows_for_load(client, &query, options, &mut load.failures)
                .await?
                .into_iter()
                .find(|row| row.contract.contract_id == contract.contract_id)
                .with_context(|| {
                    format!(
                        "No matching details for futures-chain conId {}",
                        contract.contract_id
                    )
                })?
                .contract
        } else {
            contract.clone()
        };
        let continuous = contract.security_type == SecurityType::ContinuousFuture
            || chain_contract.security_type == SecurityType::ContinuousFuture;

        let futures_contract = futures_chain_contract(
            chain_contract.symbol.as_str(),
            chain_contract.exchange.as_str(),
            chain_contract.currency.as_str(),
            chain_contract.trading_class.as_str(),
            continuous,
        );

        if build_futures_chain {
            self.fetch_futures_chain_into(
                client,
                &futures_contract,
                min_expiry_days,
                max_expiry_days,
                load,
                options,
            )
            .await?;
        }

        if build_options_chain {
            let expiry_min = expiry_bound_from_days(min_expiry_days);
            let expiry_max = expiry_bound_from_days(max_expiry_days);
            // Options list on the requested exchange, which can differ from the exchange the
            // underlying resolves to (SPY requested on SMART resolves to ARCA)
            let options_exchange = options_chain_exchange
                .as_deref()
                .or_else(|| (!contract.exchange.is_empty()).then_some(contract.exchange.as_str()));
            let mut underlyings = Vec::new();

            if continuous {
                // The expiry window bounds the options, not their underlying futures: a weekly
                // ES option expiring this week belongs to a future that expires months later
                let mut futures = ContractSpecLoad::default();
                self.fetch_futures_chain_into(
                    client,
                    &futures_contract,
                    None,
                    None,
                    &mut futures,
                    options,
                )
                .await?;
                load.failures.append(&mut futures.failures);
                futures.instrument_ids.sort_unstable();
                futures.instrument_ids.dedup();
                underlyings.extend(
                    futures
                        .instrument_ids
                        .iter()
                        .filter_map(|id| self.instrument_id_to_ib_contract(id)),
                );
            } else {
                let start = load.instrument_ids.len();
                self.load_contract_into(client, &chain_contract, spec, options, load)
                    .await?;
                underlyings.extend(
                    load.instrument_ids[start..]
                        .iter()
                        .filter_map(|id| self.instrument_id_to_ib_contract(id)),
                );
            }

            if underlyings.is_empty() {
                load.failures.push(format!(
                    "No underlying contract to build the option chain of {}.{}",
                    contract.symbol.as_str(),
                    contract.exchange.as_str(),
                ));
            }

            for underlying in underlyings {
                let options_exchange =
                    options_exchange.unwrap_or_else(|| underlying.exchange.as_str());
                let loaded = match self
                    .fetch_option_chain_into(
                        client,
                        &underlying,
                        (expiry_min.as_deref(), expiry_max.as_deref()),
                        Some(options_exchange),
                        options.force_update,
                        load,
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to build option chain for {}.{options_exchange}",
                            underlying.symbol.as_str()
                        )
                    }) {
                    Ok(count) => count,
                    Err(e) if options.allow_partial => {
                        load.failures.push(format!("{e:#}"));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                tracing::debug!(
                    "Loaded {} option instruments for chain request {}.{}",
                    loaded,
                    underlying.symbol.as_str(),
                    underlying.exchange.as_str(),
                );
            }
        }

        if !build_futures_chain && !build_options_chain {
            self.load_contract_into(client, contract, spec, options, load)
                .await?;
        }

        Ok(())
    }

    /// Convert an instrument ID to IB contract details.
    ///
    /// This is equivalent to Python's `instrument_id_to_ib_contract_details` method.
    ///
    /// # Returns
    ///
    /// Returns the contract details if found, `None` otherwise.
    #[must_use]
    pub fn instrument_id_to_ib_contract_details(
        &self,
        instrument_id: &InstrumentId,
    ) -> Option<ibapi::contracts::ContractDetails> {
        self.contract_details
            .get(instrument_id)
            .map(|entry| entry.value().clone())
    }

    #[must_use]
    pub fn instrument_id_to_ib_contract(&self, instrument_id: &InstrumentId) -> Option<Contract> {
        self.contracts
            .get(instrument_id)
            .map(|entry| entry.value().clone())
    }

    pub fn resolve_contract_for_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Contract> {
        let cached_contract = self.instrument_id_to_ib_contract(&instrument_id);
        if let Some(contract) = cached_contract.as_ref()
            && (contract.contract_id != 0 || is_spread_instrument_id(&instrument_id))
        {
            return Ok(contract.clone());
        }

        if let Some(details) = self.instrument_id_to_ib_contract_details(&instrument_id) {
            return Ok(details.contract);
        }

        if let Some(contract) = cached_contract {
            return Ok(contract);
        }

        let currency = self
            .instruments
            .get(&instrument_id)
            .map(|instrument| instrument.quote_currency().code.to_string());
        self.symbology
            .contract_with_currency(instrument_id, None, currency.as_deref())
    }

    pub async fn resolve_contract_for_instrument_async(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Contract> {
        if let Ok(contract) = self.resolve_contract_for_instrument(instrument_id)
            && (contract.contract_id != 0 || self.contract_details.contains_key(&instrument_id))
        {
            return Ok(contract);
        }

        if is_spread_instrument_id(&instrument_id) {
            self.fetch_spread_instrument(client, instrument_id, false, None)
                .await?;
        } else {
            self.fetch_contract_details(client, instrument_id, false, None)
                .await?;
        }

        self.resolve_contract_for_instrument(instrument_id)
    }

    /// Load a single instrument and return the loaded instrument ID.
    ///
    /// This is equivalent to Python's `load_with_return_async` method.
    ///
    /// # Returns
    ///
    /// Returns the loaded instrument ID if successful, `None` otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if loading fails.
    pub async fn load_with_return_async(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        filters: Option<HashMap<String, String>>,
    ) -> anyhow::Result<Option<InstrumentId>> {
        let filters: Option<HashMap<String, String>> = filters;
        let force_instrument_update = filters
            .as_ref()
            .and_then(|f| f.get("force_instrument_update"))
            .is_some_and(|v| v == "true");

        if is_spread_instrument_id(&instrument_id) {
            self.fetch_spread_instrument(client, instrument_id, force_instrument_update, filters)
                .await?;
        } else {
            self.fetch_contract_details(client, instrument_id, force_instrument_update, filters)
                .await?;
        }

        if self.instruments.contains_key(&instrument_id) {
            Ok(Some(instrument_id))
        } else {
            Ok(None)
        }
    }

    /// Load multiple instruments and return the loaded instrument IDs.
    ///
    /// This is equivalent to Python's `load_ids_with_return_async` method.
    ///
    /// # Returns
    ///
    /// Returns a vector of successfully loaded instrument IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if loading fails.
    pub async fn load_ids_with_return_async(
        &self,
        client: &ibapi::Client,
        instrument_ids: Vec<InstrumentId>,
        filters: Option<HashMap<String, String>>,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        let mut loaded_ids = Vec::new();

        for instrument_id in instrument_ids {
            match self
                .load_with_return_async(client, instrument_id, filters.clone())
                .await
            {
                Ok(Some(loaded_id)) => loaded_ids.push(loaded_id),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Failed to load instrument {}: {}", instrument_id, e);
                }
            }
        }

        Ok(loaded_ids)
    }

    fn create_bag_contract_from_legs(
        &self,
        leg_contract_details: &[(ibapi::contracts::ContractDetails, i32)],
        instrument_id: Option<InstrumentId>,
        bag_contract: Option<&Contract>,
    ) -> anyhow::Result<Contract> {
        if let Some(bag_contract) = bag_contract {
            return Ok(bag_contract.clone());
        }

        let (first_details, _) = leg_contract_details
            .first()
            .ok_or_else(|| anyhow::anyhow!("Cannot create BAG contract without leg details"))?;

        let combo_legs = leg_contract_details
            .iter()
            .map(|(details, ratio)| ibapi::contracts::ComboLeg {
                contract_id: details.contract.contract_id,
                ratio: ratio.abs(),
                action: if *ratio > 0 {
                    LegAction::Buy
                } else {
                    LegAction::Sell
                },
                exchange: details.contract.exchange.to_string(),
                open_close: ComboLegOpenClose::Same,
                short_sale_slot: 0,
                designated_location: String::new(),
                exempt_code: -1,
            })
            .collect();

        Ok(Contract {
            symbol: first_details.contract.symbol.clone(),
            security_type: SecurityType::Spread,
            exchange: Exchange::from("SMART"),
            currency: first_details.contract.currency.clone(),
            local_symbol: instrument_id.map_or_else(String::new, |id| id.symbol.to_string()),
            combo_legs_description: instrument_id.map_or_else(
                || "Spread".to_string(),
                |id| format!("Spread: {}", id.symbol),
            ),
            combo_legs,
            ..Default::default()
        })
    }

    /// Fetch a spread instrument by loading its individual legs.
    ///
    /// This is equivalent to Python's `_fetch_spread_instrument` method.
    /// It parses the spread instrument ID to extract leg tuples, loads each leg,
    /// and then creates the spread instrument.
    ///
    /// # Returns
    ///
    /// Returns `true` if the spread instrument was successfully loaded, `false` otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if parsing or loading fails.
    pub async fn fetch_spread_instrument(
        &self,
        client: &ibapi::Client,
        spread_instrument_id: InstrumentId,
        force_instrument_update: bool,
        filters: Option<HashMap<String, String>>,
    ) -> anyhow::Result<bool> {
        self.fetch_spread_instrument_within(
            client,
            spread_instrument_id,
            force_instrument_update,
            filters,
            tokio::time::Instant::now() + HELD_LEG_DETAILS_TIMEOUT,
        )
        .await
    }

    /// Fetches a spread instrument as [`Self::fetch_spread_instrument`] does, waiting until
    /// `held_leg_deadline` at most for the contract details of legs held without them, so the
    /// builds of one phase can share a deadline.
    pub(crate) async fn fetch_spread_instrument_within(
        &self,
        client: &ibapi::Client,
        spread_instrument_id: InstrumentId,
        force_instrument_update: bool,
        filters: Option<HashMap<String, String>>,
        held_leg_deadline: tokio::time::Instant,
    ) -> anyhow::Result<bool> {
        let mut load = ContractSpecLoad::default();
        self.fetch_spread_into(
            client,
            spread_instrument_id,
            LoadOptions {
                force_update: force_instrument_update,
                allow_partial: false,
            },
            filters.as_ref(),
            held_leg_deadline,
            &mut load,
        )
        .await?;
        Ok(load.instrument_ids.contains(&spread_instrument_id))
    }

    async fn fetch_spread_into(
        &self,
        client: &ibapi::Client,
        spread_instrument_id: InstrumentId,
        options: LoadOptions,
        filters: Option<&HashMap<String, String>>,
        held_leg_deadline: tokio::time::Instant,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<()> {
        if !options.force_update && self.instruments.contains_key(&spread_instrument_id) {
            load.instrument_ids.push(spread_instrument_id);
            return Ok(());
        }

        // Parse the spread ID to get individual legs
        let leg_tuples = parse_spread_instrument_id_to_legs(&spread_instrument_id)
            .context("Failed to parse spread instrument ID to leg tuples")?;

        if leg_tuples.is_empty() {
            tracing::error!("Spread instrument {} has no legs", spread_instrument_id);
            return Ok(());
        }

        tracing::debug!(
            "Loading spread instrument {} with {} legs",
            spread_instrument_id,
            leg_tuples.len()
        );

        // First, load all individual leg instruments to get their contract details
        let mut leg_contract_details = Vec::new();

        for (leg_instrument_id, ratio) in &leg_tuples {
            tracing::debug!(
                "Loading leg instrument: {} (ratio: {})",
                leg_instrument_id,
                ratio
            );

            // A spread is built from its legs' contract details. A leg held without them, such as
            // one restored from the cache, is requested for them and keeps its cached definition
            // and contract ID mapping. The request is bounded since IB can leave it open.
            let mut leg = ContractSpecLoad::default();

            let loaded = if let Some(contract) = self.held_leg_contract(*leg_instrument_id, options)
            {
                let request = self.fetch_held_leg_details(
                    client,
                    *leg_instrument_id,
                    contract,
                    options,
                    filters,
                    &mut leg,
                );
                tokio::time::timeout_at(held_leg_deadline, request)
                    .await
                    .unwrap_or_else(|_| {
                        Err(anyhow::anyhow!(
                            "Timed out loading contract details of a leg held without them"
                        ))
                    })
            } else {
                self.fetch_instrument_details_into(
                    client,
                    *leg_instrument_id,
                    options,
                    filters,
                    &mut leg,
                )
                .await
            };

            loaded
                .with_context(|| format!("Failed to load leg instrument: {leg_instrument_id}"))?;

            load.failures.append(&mut leg.failures);

            if options.allow_partial
                && options.force_update
                && !leg.instrument_ids.contains(leg_instrument_id)
            {
                anyhow::bail!("Forced refresh did not load leg {leg_instrument_id} from TWS");
            }

            // Get the contract details for this leg
            let leg_details = self
                .contract_details
                .get(leg_instrument_id)
                .map(|entry| entry.value().clone())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Leg instrument {leg_instrument_id} not found in contract details after loading"
                    )
                })?;

            leg_contract_details.push((leg_details, *ratio));
        }

        // Create the spread instrument
        let timestamp = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();
        let leg_details_refs: Vec<(&ibapi::contracts::ContractDetails, i32)> =
            leg_contract_details.iter().map(|(d, r)| (d, *r)).collect();

        let bag_contract = self.create_bag_contract_from_legs(
            &leg_contract_details,
            Some(spread_instrument_id),
            None,
        )?;
        let spread_instrument = parse_spread_instrument_any(
            spread_instrument_id,
            &leg_details_refs,
            Some(&bag_contract),
            Some(timestamp),
        )
        .context("Failed to parse spread instrument")?;

        // Cache the spread instrument
        self.instruments
            .insert(spread_instrument_id, spread_instrument);
        self.contracts.insert(spread_instrument_id, bag_contract);

        if let Some((first_details, _)) = leg_contract_details.first() {
            self.price_magnifiers
                .insert(spread_instrument_id, first_details.price_magnifier);
        }

        tracing::debug!(
            "Successfully loaded spread instrument {}",
            spread_instrument_id
        );
        load.instrument_ids.push(spread_instrument_id);
        Ok(())
    }

    /// Load all instruments from provided IDs and contracts.
    ///
    /// This is equivalent to Python's `load_all_async` method.
    /// Python version loads from config's `_load_ids_on_start` and `_load_contracts_on_start`.
    /// Rust version accepts these as parameters for flexibility.
    ///
    /// # Errors
    ///
    /// Returns an error if loading fails.
    pub async fn load_all_async(
        &self,
        client: &ibapi::Client,
        instrument_ids: Option<Vec<InstrumentId>>,
        contracts: Option<Vec<Contract>>,
        force_instrument_update: bool,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        self.validate()?;
        let mut loaded_ids = Vec::new();

        // Load from instrument IDs
        let ids_to_load =
            instrument_ids.unwrap_or_else(|| self.config.load_ids.iter().copied().collect());

        if !ids_to_load.is_empty() {
            let mut filters = std::collections::HashMap::new();
            if force_instrument_update {
                filters.insert("force_instrument_update".to_string(), "true".to_string());
            }

            let filters = if filters.is_empty() {
                None
            } else {
                Some(filters)
            };

            let ids_result = self
                .load_ids_with_return_async(client, ids_to_load, filters)
                .await
                .context("Failed to load instruments from IDs")?;
            loaded_ids.extend(ids_result);
        }

        // Load from contracts
        if let Some(contracts_to_load) = contracts {
            for contract in contracts_to_load {
                match self.load_contract_spec(client, &contract, None).await {
                    Ok(mut instrument_ids) => {
                        loaded_ids.append(&mut instrument_ids);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Error loading instrument from contract {:?}: {}",
                            contract,
                            e
                        );
                    }
                }
            }
        } else {
            for configured in &self.config.load_contracts {
                let spec = configured.chain_spec_json();

                match self
                    .load_contract_spec(client, &configured.contract, spec.as_ref())
                    .await
                {
                    Ok(mut instrument_ids) => {
                        loaded_ids.append(&mut instrument_ids);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Error loading instrument from contract {:?}: {}",
                            configured.contract,
                            e
                        );
                    }
                }
            }
        }

        if loaded_ids.is_empty() {
            tracing::debug!("load_all_async called but no instruments were loaded");
        } else {
            tracing::debug!("load_all_async loaded {} instruments", loaded_ids.len());
        }

        Ok(loaded_ids)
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

// Requests contract details with each expiry's time split from its date, so the contract can
// be sent back to IB (see `split_last_trade_date`)
async fn request_contract_details(
    client: &ibapi::Client,
    contract: &Contract,
) -> Result<Vec<ibapi::contracts::ContractDetails>, ibapi::Error> {
    let mut details_vec = client.contract_details(contract).await?;
    details_vec.iter_mut().for_each(split_last_trade_date);
    Ok(details_vec)
}

// Both finite subscriptions can yield good rows before an error or channel closure. A lag
// notice means rows were lost even when TWS subsequently sends its native end marker.
async fn collect_chain_rows<T, S, F>(
    mut stream: S,
    finish: impl FnOnce(S) -> F,
) -> (Vec<T>, Result<(), ibapi::Error>)
where
    S: futures_util::Stream<Item = Result<SubscriptionItem<T>, ibapi::Error>> + Unpin,
    F: Future<Output = Result<Drained, ibapi::Error>>,
{
    let mut rows = Vec::new();
    let mut lag = None;

    while let Some(item) = stream.next().await {
        match item {
            Ok(SubscriptionItem::Data(row)) => rows.push(row),
            Ok(SubscriptionItem::Notice(notice)) if notice.code == ibapi::SUBSCRIPTION_LAG_CODE => {
                lag = Some(ibapi::Error::Notice(notice));
            }
            Ok(SubscriptionItem::Notice(notice)) => {
                tracing::debug!("IB option chain notice: {notice}");
            }
            Err(e) => return (rows, Err(e)),
        }
    }

    let completion = match finish(stream).await {
        Ok(Drained::Ended) => lag.map_or(Ok(()), Err),
        Ok(Drained::Unconfirmed) => Err(ibapi::Error::UnexpectedEndOfStream),
        Ok(Drained::Rejected(notice)) => Err(ibapi::Error::Notice(notice)),
        Err(e) => Err(e),
    };
    (rows, completion)
}

async fn collect_contract_details(
    client: &ibapi::Client,
    contract: &Contract,
) -> (
    Vec<ibapi::contracts::ContractDetails>,
    Result<(), ibapi::Error>,
) {
    let stream = match client.contract_details_stream(contract).subscribe().await {
        Ok(stream) => stream,
        Err(e) => return (Vec::new(), Err(e)),
    };
    let (mut rows, completion) = collect_chain_rows(stream, |stream| {
        stream.cancel_and_drain(tokio::time::Instant::now())
    })
    .await;
    rows.iter_mut().for_each(split_last_trade_date);
    (rows, completion)
}

async fn contract_rows_for_load(
    client: &ibapi::Client,
    contract: &Contract,
    options: LoadOptions,
    failures: &mut Vec<String>,
) -> anyhow::Result<Vec<ibapi::contracts::ContractDetails>> {
    let (rows, completion) = collect_contract_details(client, contract).await;
    if let Err(e) = completion.with_context(|| {
        format!(
            "Failed to fetch IB contract details for conId={} symbol='{}'",
            contract.contract_id, contract.symbol
        )
    }) {
        if !options.allow_partial || rows.is_empty() {
            return Err(e);
        }
        failures.push(format!("{e:#}"));
    }
    Ok(rows)
}

async fn qualify_continuous_future(
    client: &ibapi::Client,
    contract: &Contract,
    request_failures: Option<&mut Vec<String>>,
) -> anyhow::Result<Contract> {
    let details = if let Some(failures) = request_failures {
        let (rows, completion) = collect_contract_details(client, contract).await;
        let qualification = || {
            format!(
                "Failed to qualify continuous future conId={} symbol='{}' exchange='{}'",
                contract.contract_id,
                contract.symbol.as_str(),
                contract.exchange.as_str(),
            )
        };
        let Some(details) = rows.into_iter().find(|details| {
            contract.contract_id == 0 || details.contract.contract_id == contract.contract_id
        }) else {
            completion.with_context(qualification)?;
            anyhow::bail!("{}: no matching contract details", qualification());
        };

        if let Err(e) = completion {
            failures.push(format!("{}: {e}", qualification()));
        }
        details
    } else {
        // Startup also accepts an unqualified continuous future as a chain query
        match request_contract_details(client, contract).await {
            Ok(rows) => {
                let Some(details) = rows.into_iter().next() else {
                    return Ok(contract.clone());
                };
                details
            }
            Err(e) if e.is_connection_lost() => {
                return Err(e).context("Failed to qualify continuous future contract");
            }
            Err(e) => {
                tracing::warn!("Failed to qualify continuous future contract {contract:?}: {e}");
                return Ok(contract.clone());
            }
        }
    };

    tracing::debug!(
        "Qualified continuous future contract {}.{} as local_symbol={} trading_class={} con_id={}",
        contract.symbol.as_str(),
        contract.exchange.as_str(),
        details.contract.local_symbol.as_str(),
        details.contract.trading_class.as_str(),
        details.contract.contract_id,
    );
    Ok(details.contract)
}

fn futures_chain_contract(
    symbol: &str,
    exchange: &str,
    currency: &str,
    trading_class: &str,
    include_expired: bool,
) -> Contract {
    Contract {
        security_type: SecurityType::Future,
        symbol: Symbol::from(symbol),
        exchange: Exchange::from(exchange),
        currency: ibapi::contracts::Currency::from(currency),
        trading_class: trading_class.to_string(),
        include_expired,
        ..Default::default()
    }
}

fn json_opt_bool(spec: Option<&serde_json::Value>, key: &str) -> Option<bool> {
    spec.and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_bool)
}

fn json_u32(spec: Option<&serde_json::Value>, key: &str) -> Option<u32> {
    spec.and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
}

fn json_string(spec: Option<&serde_json::Value>, key: &str) -> Option<String> {
    spec.and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn contract_from_instrument_info(instrument: &InstrumentAny) -> Option<Contract> {
    let value = serde_json::to_value(instrument).ok()?;
    let contract_json = find_contract_json(&value)?;
    let mut contract = parse_contract_from_json(contract_json).ok()?;
    // An instrument stored before expiries were split may still hold one with its time
    trim_last_trade_date(&mut contract);
    Some(contract)
}

fn price_magnifier_from_instrument_info(instrument: &InstrumentAny) -> Option<i32> {
    let value = serde_json::to_value(instrument).ok()?;
    let price_magnifier = find_price_magnifier_json(&value)?;
    parse_i32_json(price_magnifier)
}

fn find_contract_json(value: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(contract_json) = value.get("info").and_then(|info| info.get("contract")) {
        return Some(contract_json);
    }

    value.as_object()?.values().find_map(find_contract_json)
}

fn find_price_magnifier_json(value: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(info) = value.get("info")
        && let Some(price_magnifier) = info
            .get("priceMagnifier")
            .or_else(|| info.get("price_magnifier"))
    {
        return Some(price_magnifier);
    }

    value
        .as_object()?
        .values()
        .find_map(find_price_magnifier_json)
}

fn parse_i32_json(value: &serde_json::Value) -> Option<i32> {
    if let Some(value) = value.as_i64() {
        return i32::try_from(value).ok();
    }

    if let Some(value) = value.as_u64() {
        return i32::try_from(value).ok();
    }

    value.as_str()?.parse::<i32>().ok()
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

impl InteractiveBrokersInstrumentProvider {
    /// Fetch and cache contract details for an instrument ID using the provided IB client.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails.
    pub async fn fetch_contract_details(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        force_instrument_update: bool,
        filters: Option<HashMap<String, String>>,
    ) -> anyhow::Result<()> {
        let mut load = ContractSpecLoad::default();
        self.fetch_instrument_details_into(
            client,
            instrument_id,
            LoadOptions {
                force_update: force_instrument_update,
                allow_partial: false,
            },
            filters.as_ref(),
            &mut load,
        )
        .await
    }

    /// Returns the requested definitions and any failures observed during the same lookup.
    /// A forced refresh takes qualified contract selectors from the live provider, even when
    /// the received definitions belong in a temporary provider for a bounded request.
    pub(crate) async fn load_instrument_with_failures(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        refresh_from: Option<&Self>,
        filters: Option<HashMap<String, String>>,
    ) -> anyhow::Result<ContractSpecLoad> {
        let options = LoadOptions {
            force_update: refresh_from.is_some(),
            allow_partial: true,
        };
        let mut load = ContractSpecLoad::default();

        if is_spread_instrument_id(&instrument_id) {
            self.fetch_spread_into(
                client,
                instrument_id,
                options,
                filters.as_ref(),
                tokio::time::Instant::now() + HELD_LEG_DETAILS_TIMEOUT,
                &mut load,
            )
            .await?;
        } else if let Some(mut contract) = refresh_from
            .and_then(|provider| provider.instrument_id_to_ib_contract(&instrument_id))
            .filter(|contract| contract.contract_id != 0)
        {
            if let Some(exchange) = filters.as_ref().and_then(|filters| filters.get("exchange")) {
                contract.exchange = Exchange::from(exchange.as_str());
            }
            self.fetch_contract_rows_into(
                client,
                &contract,
                Some(instrument_id.venue),
                options,
                &mut load,
            )
            .await?;
        } else {
            self.fetch_instrument_details_into(
                client,
                instrument_id,
                options,
                filters.as_ref(),
                &mut load,
            )
            .await?;
        }
        Ok(load)
    }

    async fn fetch_instrument_details_into(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        options: LoadOptions,
        filters: Option<&HashMap<String, String>>,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<()> {
        if !options.force_update
            && self.instruments.contains_key(&instrument_id)
            && (self.contract_details.contains_key(&instrument_id)
                || self.contracts.contains_key(&instrument_id))
        {
            load.instrument_ids.push(instrument_id);
            return Ok(());
        }

        let rows = self
            .request_instrument_rows(client, instrument_id, options, filters, &mut load.failures)
            .await?;

        if rows.is_empty() {
            return Ok(());
        }

        if is_occ_listing_outside_opra(&instrument_id) {
            return self.cache_occ_listing(instrument_id, &rows, options.force_update, load);
        }

        self.process_contract_details(rows, Some(instrument_id.venue), options.force_update, load);
        Ok(())
    }

    async fn request_instrument_rows(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        options: LoadOptions,
        filters: Option<&HashMap<String, String>>,
        failures: &mut Vec<String>,
    ) -> anyhow::Result<Vec<ibapi::contracts::ContractDetails>> {
        let exchanges = filters.and_then(|f| f.get("exchange")).map_or_else(
            || possible_exchanges_for_instrument(&instrument_id),
            |exchange| vec![exchange.clone()],
        );
        let mut last_error = None;

        for exchange in exchanges {
            let contract = self
                .symbology
                .contract(instrument_id, Some(&exchange))
                .with_context(|| {
                    format!("Failed to convert instrument ID {instrument_id} to IB contract")
                })?;

            let requires_unique_listing = contract.security_type == SecurityType::Stock
                && contract.primary_exchange.is_empty();
            let (rows, completion) = collect_contract_details(client, &contract).await;
            if let Err(e) = completion.with_context(|| {
                format!("Failed to fetch contract details for {instrument_id} on {exchange}")
            }) {
                if rows.is_empty()
                    || !options.allow_partial
                    || requires_unique_listing
                    || is_occ_listing_outside_opra(&instrument_id)
                {
                    last_error = Some(e);
                    continue;
                }

                failures.push(format!("{e:#}"));
            }

            anyhow::ensure!(
                !requires_unique_listing
                    || rows.windows(2).all(|pair| {
                        pair[0].contract.contract_id == pair[1].contract.contract_id
                    }),
                "Multiple IB stock listings match {instrument_id}. Specify the listing venue",
            );

            if !rows.is_empty() {
                return Ok(rows);
            }
        }

        last_error.map_or_else(|| Ok(Vec::new()), Err)
    }

    fn held_leg_contract(&self, leg_id: InstrumentId, options: LoadOptions) -> Option<Contract> {
        if options.force_update
            || !self.instruments.contains_key(&leg_id)
            || self.contract_details.contains_key(&leg_id)
        {
            return None;
        }

        self.instrument_id_to_ib_contract(&leg_id)
            .filter(|contract| contract.contract_id != 0)
    }

    // Adds the contract details of a leg held without them, keeping its cached definition and
    // leaving the contract ID map as it is, whichever instrument holds the leg's contract ID.
    async fn fetch_held_leg_details(
        &self,
        client: &ibapi::Client,
        leg_id: InstrumentId,
        mut contract: Contract,
        options: LoadOptions,
        filters: Option<&HashMap<String, String>>,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<()> {
        if let Some(exchange) = filters.and_then(|filters| filters.get("exchange")) {
            contract.exchange = Exchange::from(exchange.as_str());
        }

        let held_contract_id = contract.contract_id;
        let rows = contract_rows_for_load(client, &contract, options, &mut load.failures).await?;

        let details = rows
            .iter()
            .find(|details| details.contract.contract_id == held_contract_id)
            .with_context(|| match rows.first() {
                Some(details) => format!(
                    "IB answered {leg_id} with contract ID {}, not its held contract ID {held_contract_id}",
                    details.contract.contract_id,
                ),
                None => format!("IB returned no contract details for {leg_id}"),
            })?;

        self.contracts.insert(leg_id, details.contract.clone());
        self.price_magnifiers
            .insert(leg_id, normalize_price_magnifier(details.price_magnifier));
        self.contract_details.insert(leg_id, details.clone());
        load.instrument_ids.push(leg_id);
        Ok(())
    }

    fn single_occ_listing_reply<'a>(
        &self,
        instrument_id: InstrumentId,
        rows: &'a [ibapi::contracts::ContractDetails],
    ) -> anyhow::Result<&'a ibapi::contracts::ContractDetails> {
        let first = rows
            .first()
            .with_context(|| format!("IB returned no contract details for {instrument_id}"))?;

        for details in rows {
            anyhow::ensure!(
                details.contract.contract_id == first.contract.contract_id
                    && self
                        .instrument_id_from_contract(&details.contract, instrument_id.venue)
                        .ok()
                        == Some(instrument_id),
                "IB returned contract details not matching {instrument_id}"
            );
        }

        Ok(first)
    }

    // Reports resolve a contract to the instrument its contract ID maps to, so an OCC listing
    // outside OPRA, which only the local-symbol request loads by instrument ID, never takes a
    // contract ID another cached instrument holds. A listing already held is then refreshed
    // without it; any other is not loaded. The map entry is held from the check until the
    // listing is cached, so no load of the contract can land between them. Nothing locks the
    // map while holding a lock on the provider's other maps, so the nesting cannot deadlock.
    fn cache_occ_listing(
        &self,
        instrument_id: InstrumentId,
        rows: &[ibapi::contracts::ContractDetails],
        force_instrument_update: bool,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<()> {
        let details = self.single_occ_listing_reply(instrument_id, rows)?;
        if self.is_filtered_sec_type(&details.contract.security_type.to_string()) {
            return Ok(());
        }

        let mut instrument = self
            .parse_contract_detail(details, instrument_id)
            .with_context(|| format!("Failed to parse IB contract details for {instrument_id}"))?;

        mark_occ_listing_by_id(&mut instrument);
        if !self.passes_filter_callable(&instrument)? {
            return Ok(());
        }

        let contract_id = details.contract.contract_id;

        let store = || {
            self.store_instrument(
                instrument_id,
                instrument,
                Some(details.clone()),
                None,
                None,
                force_instrument_update,
            );
        };

        if contract_id == 0 {
            store();
        } else {
            match self.contract_id_to_instrument_id.entry(contract_id) {
                Entry::Occupied(owner) if self.holds_other(owner.get(), instrument_id) => {
                    anyhow::ensure!(
                        self.instruments.contains_key(&instrument_id),
                        "IB contract ID {contract_id} is held by {}, so {instrument_id} is not loaded",
                        owner.get()
                    );
                    store();
                }
                entry => {
                    store();
                    entry.insert(instrument_id);
                }
            }
        }

        load.instrument_ids.push(instrument_id);
        Ok(())
    }

    // Whether a contract ID's owner is another instrument the provider holds.
    fn holds_other(&self, owner: &InstrumentId, instrument_id: InstrumentId) -> bool {
        *owner != instrument_id && self.instruments.contains_key(owner)
    }

    fn process_contract_details(
        &self,
        rows: Vec<ibapi::contracts::ContractDetails>,
        venue: Option<Venue>,
        force_update: bool,
        load: &mut ContractSpecLoad,
    ) {
        for details in rows {
            match self.process_contract_detail(&details, venue, force_update) {
                Ok(Some(id)) => load.instrument_ids.push(id),
                Ok(None) => {}
                Err(e) => {
                    let failure = format!(
                        "Failed to process IB contract details con_id={} sec_type={}: {e:#}",
                        details.contract.contract_id, details.contract.security_type,
                    );
                    tracing::warn!("{failure}");
                    load.failures.push(failure);
                }
            }
        }
    }

    fn process_contract_detail(
        &self,
        details: &ibapi::contracts::ContractDetails,
        venue: Option<Venue>,
        force_instrument_update: bool,
    ) -> anyhow::Result<Option<InstrumentId>> {
        let sec_type = details.contract.security_type.to_string();
        if self.is_filtered_sec_type(&sec_type) {
            tracing::debug!(
                "Skipping filtered security type {} for contract {:?}",
                sec_type,
                details.contract
            );
            return Ok(None);
        }

        let venue = match venue {
            Some(venue) => venue,
            None => Venue::new_checked(self.venue_name(&details.contract, Some(details)))
                .context("Invalid IB contract venue")?,
        };

        let instrument_id = self
            .instrument_id_from_contract(&details.contract, venue)
            .context("Failed to convert IB contract to instrument ID")?;

        let instrument = self
            .parse_contract_detail(details, instrument_id)
            .with_context(|| format!("Failed to parse IB contract details for {instrument_id}"))?;

        if !self.passes_filter_callable(&instrument)? {
            return Ok(None);
        }

        self.cache_instrument(
            instrument_id,
            instrument,
            Some(details.clone()),
            None,
            None,
            force_instrument_update,
        );

        Ok(Some(instrument_id))
    }

    pub(crate) fn instrument_id_from_contract(
        &self,
        contract: &Contract,
        venue: Venue,
    ) -> anyhow::Result<InstrumentId> {
        self.symbology.instrument_id(contract, Some(venue))
    }

    fn cache_instrument(
        &self,
        instrument_id: InstrumentId,
        instrument: InstrumentAny,
        details: Option<ibapi::contracts::ContractDetails>,
        contract: Option<Contract>,
        price_magnifier: Option<i32>,
        force_instrument_update: bool,
    ) -> bool {
        let contract_id = details
            .as_ref()
            .map(|details| details.contract.contract_id)
            .or_else(|| contract.as_ref().map(|contract| contract.contract_id))
            .unwrap_or(0);
        let updated = self.store_instrument(
            instrument_id,
            instrument,
            details,
            contract,
            price_magnifier,
            force_instrument_update,
        );

        self.cache_contract_owner(contract_id, instrument_id);

        updated
    }

    fn cache_contract_owner(&self, contract_id: i32, instrument_id: InstrumentId) {
        if contract_id == 0 {
            return;
        }

        // Keep one reporting identity when the ID lookup introduces another listing
        match self.contract_id_to_instrument_id.entry(contract_id) {
            Entry::Occupied(owner)
                if self.holds_other(owner.get(), instrument_id)
                    && (self.occ_listing_loaded_by_id(instrument_id)
                        || self.occ_listing_loaded_by_id(*owner.get())) =>
            {
                tracing::debug!(
                    "Cached {instrument_id} with IB position reporting under {} for contract ID {contract_id}",
                    owner.get()
                );
            }
            entry => {
                entry.insert(instrument_id);
            }
        }
    }

    fn occ_listing_loaded_by_id(&self, instrument_id: InstrumentId) -> bool {
        self.instruments
            .get(&instrument_id)
            .is_some_and(|instrument| is_occ_listing_loaded_by_id(instrument.value()))
    }

    fn store_instrument(
        &self,
        instrument_id: InstrumentId,
        instrument: InstrumentAny,
        details: Option<ibapi::contracts::ContractDetails>,
        contract: Option<Contract>,
        price_magnifier: Option<i32>,
        force_instrument_update: bool,
    ) -> bool {
        let should_update = self.store_instrument_definition(instrument, force_instrument_update);

        if let Some(details) = details {
            self.contracts
                .insert(instrument_id, details.contract.clone());
            self.contract_details.insert(instrument_id, details.clone());
            self.price_magnifiers.insert(
                instrument_id,
                normalize_price_magnifier(details.price_magnifier),
            );
        } else if let Some(contract) = contract {
            self.contracts.insert(instrument_id, contract);
        }

        if let Some(price_magnifier) = price_magnifier {
            self.price_magnifiers
                .insert(instrument_id, normalize_price_magnifier(price_magnifier));
        }

        should_update
    }

    fn store_instrument_definition(&self, mut instrument: InstrumentAny, force: bool) -> bool {
        match self.instruments.entry(instrument.id()) {
            Entry::Occupied(mut existing) if !force => {
                if is_occ_listing_loaded_by_id(&instrument)
                    && !is_occ_listing_loaded_by_id(existing.get())
                {
                    mark_occ_listing_by_id(existing.get_mut());
                }

                false
            }
            entry => {
                if let Entry::Occupied(existing) = &entry
                    && is_occ_listing_loaded_by_id(existing.get())
                {
                    mark_occ_listing_by_id(&mut instrument);
                }

                entry.insert(instrument);
                true
            }
        }
    }

    fn passes_filter_callable(&self, instrument: &InstrumentAny) -> anyhow::Result<bool> {
        let Some(filter_callable) = self.config.filter_callable.as_deref() else {
            return Ok(true);
        };

        #[cfg(feature = "python")]
        {
            use nautilus_model::python::instruments::instrument_any_to_pyobject;
            use pyo3::{prelude::*, types::PyModule};

            Python::attach(|py| {
                let (module_name, callable_name) =
                    filter_callable.rsplit_once('.').ok_or_else(|| {
                        anyhow::anyhow!(
                            "Invalid filter_callable path {filter_callable:?}; expected module.callable"
                        )
                    })?;

                let callable = PyModule::import(py, module_name)
                    .map_err(|e| anyhow::anyhow!("Failed to import {module_name}: {e}"))?
                    .getattr(callable_name)
                    .map_err(|e| anyhow::anyhow!("Failed to resolve {filter_callable}: {e}"))?;
                let py_instrument = instrument_any_to_pyobject(py, instrument.clone())
                    .map_err(|e| anyhow::anyhow!("Failed to convert instrument to Python: {e}"))?;
                callable
                    .call1((py_instrument,))
                    .and_then(|result| result.extract::<bool>())
                    .map_err(|e| anyhow::anyhow!("filter_callable {filter_callable} failed: {e}"))
            })
        }

        #[cfg(not(feature = "python"))]
        {
            let _ = instrument;
            anyhow::bail!(
                "filter_callable {filter_callable:?} requires the Interactive Brokers adapter to be built with the python feature"
            );
        }
    }

    /// Refreshes instruments using the live provider's selectors. For bounded requests,
    /// the received definitions go into this request's temporary provider.
    pub(crate) async fn refresh_instruments(
        &self,
        client: &ibapi::Client,
        live_provider: &Self,
        venue: Option<Venue>,
    ) -> ContractSpecLoad {
        let mut instrument_ids: Vec<_> = live_provider
            .instruments
            .iter()
            .map(|entry| *entry.key())
            .filter(|id| venue.is_none_or(|venue| id.venue == venue))
            .collect();
        instrument_ids.sort_unstable();
        let mut batch = ContractSpecLoad::default();

        for id in instrument_ids {
            let result = self
                .load_instrument_with_failures(client, id, Some(live_provider), None)
                .await;

            match result {
                Ok(load) => {
                    if load.instrument_ids.contains(&id) {
                        batch.instrument_ids.push(id);
                    } else if load.failures.is_empty() {
                        batch
                            .failures
                            .push(format!("Forced refresh did not load {id} from TWS"));
                    }
                    batch.failures.extend(
                        load.failures
                            .into_iter()
                            .map(|reason| format!("{id}: {reason}")),
                    );
                }
                Err(e) => batch
                    .failures
                    .push(format!("Failed to refresh {id}: {e:#}")),
            }
        }

        if !batch.instrument_ids.is_empty() {
            self.save_configured_cache().await;
        }
        batch
    }

    /// Batch load multiple instrument IDs.
    ///
    /// This method fetches and caches contract details for multiple instrument IDs in parallel.
    ///
    /// # Returns
    ///
    /// Returns a vector of successfully loaded instrument IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails.
    pub async fn batch_load(
        &self,
        client: &ibapi::Client,
        instrument_ids: Vec<InstrumentId>,
        filters: Option<&[String]>,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        let mut loaded_ids = Vec::new();

        // Apply filters if provided
        let filtered_ids: Vec<InstrumentId> = if let Some(filter_list) = filters {
            // Filter instrument IDs by matching against filter patterns
            // Filters can be:
            // - Security type filters (e.g., "STK", "OPT", "FUT")
            // - Venue filters (e.g., "SMART", "NASDAQ")
            // - Symbol patterns (partial matching)
            instrument_ids
                .into_iter()
                .filter(|instrument_id| {
                    // Check if instrument matches any filter
                    for filter in filter_list {
                        // Check symbol match (case-insensitive partial match)
                        if instrument_id
                            .symbol
                            .as_str()
                            .to_lowercase()
                            .contains(&filter.to_lowercase())
                        {
                            return true;
                        }

                        // Check venue match
                        if instrument_id.venue.as_str() == filter {
                            return true;
                        }

                        // Check security type (try to infer from instrument)
                        if let Some(contract_details) = self.contract_details.get(instrument_id) {
                            let sec_type_str = contract_details.contract.security_type.to_string();

                            if sec_type_str.to_uppercase().contains(&filter.to_uppercase()) {
                                return true;
                            }
                        }
                    }

                    false
                })
                .collect()
        } else {
            instrument_ids
        };

        // Load instruments sequentially (can be parallelized in future if needed)
        let filtered_count = filtered_ids.len();
        for instrument_id in filtered_ids {
            match self
                .fetch_contract_details(client, instrument_id, false, None)
                .await
            {
                Ok(()) => loaded_ids.push(instrument_id),
                Err(e) => {
                    tracing::warn!("Failed to load instrument {}: {}", instrument_id, e);
                }
            }
        }

        tracing::debug!(
            "Batch loaded {} instruments ({} after filtering)",
            loaded_ids.len(),
            filtered_count
        );

        if !loaded_ids.is_empty() {
            self.save_configured_cache().await;
        }

        Ok(loaded_ids)
    }

    /// Fetch option chain for a given underlying contract with expiry filtering.
    ///
    /// This is equivalent to Python's `get_option_chain_details_by_range`.
    /// It uses `contract_details` to fetch options with precise expiry filtering,
    /// which is more flexible than the basic `option_chain` API.
    ///
    /// # Returns
    ///
    /// Returns the number of option instruments loaded.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails.
    pub async fn fetch_option_chain_by_range(
        &self,
        client: &ibapi::Client,
        underlying: &Contract,
        expiry_min: Option<&str>,
        expiry_max: Option<&str>,
        option_chain_exchange: Option<&str>,
    ) -> anyhow::Result<usize> {
        let min_default = expiry_bound_from_days(self.config.min_expiry_days);
        let max_default = expiry_bound_from_days(self.config.max_expiry_days);
        self.fetch_option_chain_into(
            client,
            underlying,
            (
                expiry_min.into_iter().chain(min_default.as_deref()).max(),
                expiry_max.into_iter().chain(max_default.as_deref()).min(),
            ),
            option_chain_exchange,
            false,
            &mut ContractSpecLoad::default(),
        )
        .await
    }

    async fn fetch_option_chain_into(
        &self,
        client: &ibapi::Client,
        underlying: &Contract,
        expiry: (Option<&str>, Option<&str>),
        option_chain_exchange: Option<&str>,
        force_update: bool,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<usize> {
        let (expiry_min, expiry_max) = expiry;
        let exchange = option_chain_exchange.unwrap_or_else(|| underlying.exchange.as_str());
        tracing::debug!(
            "Building option chain for {}.{} (sec_type={:?}, contract_id={}, expiry_min={:?}, expiry_max={:?}, config_min_days={:?}, config_max_days={:?})",
            underlying.symbol.as_str(),
            exchange,
            underlying.security_type,
            underlying.contract_id,
            expiry_min,
            expiry_max,
            self.config.min_expiry_days,
            self.config.max_expiry_days,
        );

        // First, get option chain metadata to determine expirations
        let symbol = underlying.symbol.as_str();
        let mut option_chain_request = client.option_chain(
            symbol,
            underlying.security_type.clone(),
            underlying.contract_id,
        );

        // IB names the exchange only for futures options; for any other underlying it returns
        // one chain per listing exchange, and naming an exchange returns none
        if underlying.security_type == SecurityType::Future {
            option_chain_request = option_chain_request.exchange(exchange);
        }

        let option_chain_stream = option_chain_request
            .subscribe()
            .await
            .context("Failed to request option chain from IB")?;

        let mut total_loaded = 0;

        // Collect all expirations from the metadata
        let mut all_expirations = Vec::new();

        let (chains, completion) = collect_chain_rows(option_chain_stream, |stream| {
            stream.cancel_and_drain(tokio::time::Instant::now())
        })
        .await;

        if let Err(e) = completion {
            let failure =
                format!("Failed to receive option chain expirations for {symbol}.{exchange}: {e}");
            tracing::warn!("{failure}");
            load.failures.push(failure);
        }

        for chain in chains {
            tracing::debug!(
                "Received option chain metadata exchange={} trading_class={} expirations={} strikes={}",
                chain.exchange,
                chain.trading_class,
                chain.expirations.len(),
                chain.strikes.len(),
            );

            if chain.exchange != exchange {
                continue;
            }

            for expiration in &chain.expirations {
                // Filter by expiry date string if specified
                let date_filter_pass = match (expiry_min, expiry_max) {
                    (Some(min), Some(max)) => {
                        expiration.as_str() >= min && expiration.as_str() <= max
                    }
                    (Some(min), None) => expiration.as_str() >= min,
                    (None, Some(max)) => expiration.as_str() <= max,
                    (None, None) => true,
                };

                if date_filter_pass && !all_expirations.contains(expiration) {
                    all_expirations.push(expiration.clone());
                }
            }
        }

        all_expirations.sort_unstable();

        tracing::debug!(
            "Filtered {} option expirations for {}.{}",
            all_expirations.len(),
            underlying.symbol.as_str(),
            exchange,
        );

        // Now fetch contract details for each expiry using contract_details
        for expiration in all_expirations {
            tracing::debug!(
                "Requesting option contract details for {}.{} expiry {}",
                underlying.symbol.as_str(),
                exchange,
                expiration,
            );

            let option_contract = Contract {
                contract_id: 0,
                symbol: underlying.symbol.clone(),
                security_type: if underlying.security_type == SecurityType::Future {
                    SecurityType::FuturesOption
                } else {
                    SecurityType::Option
                },
                last_trade_date_or_contract_month: expiration.clone(),
                strike: 0.0,
                right: None,
                multiplier: String::new(),
                exchange: Exchange::from(exchange),
                currency: underlying.currency.clone(),
                local_symbol: String::new(),
                primary_exchange: Exchange::from(""),
                trading_class: String::new(),
                include_expired: false,
                security_id_type: None,
                security_id: String::new(),
                combo_legs_description: String::new(),
                combo_legs: Vec::new(),
                delta_neutral_contract: None,
                issuer_id: String::new(),
                description: String::new(),
                last_trade_date: None,
            };

            let (rows, completion) = collect_contract_details(client, &option_contract).await;
            let mut matched_underlying = false;

            for details in rows {
                if details.under_contract_id != underlying.contract_id {
                    continue;
                }

                matched_underlying = true;
                let contract_id = details.contract.contract_id;

                if !force_update
                    && let Some(id) = self.get_instrument_id_by_contract_id(contract_id)
                    && self.instruments.contains_key(&id)
                {
                    load.instrument_ids.push(id);
                    continue;
                }

                match self.process_contract_detail(&details, None, force_update) {
                    Ok(Some(id)) => {
                        total_loaded += 1;
                        load.instrument_ids.push(id);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let failure = format!(
                            "Failed to load option {contract_id} of {symbol}.{exchange} expiry {expiration}: {e:#}"
                        );
                        tracing::warn!("{failure}");
                        load.failures.push(failure);
                    }
                }
            }

            let failure = match completion {
                Err(e) => Some(format!(
                    "Failed to fetch option contract details for {symbol}.{exchange} expiry {expiration}: {e}"
                )),
                Ok(()) if !matched_underlying => Some(format!(
                    "No option contract details for {symbol}.{exchange} expiry {expiration} matched underlying {}",
                    underlying.contract_id
                )),
                Ok(()) => None,
            };

            if let Some(failure) = failure {
                tracing::warn!("{failure}");
                load.failures.push(failure);
            }
        }

        tracing::debug!(
            "Successfully loaded {} option instruments from chain for {}.{}",
            total_loaded,
            underlying.symbol.as_str(),
            exchange,
        );

        if total_loaded > 0 {
            self.save_configured_cache().await;
        }

        Ok(total_loaded)
    }

    /// Fetch and cache futures chain (all futures contracts for a symbol).
    ///
    /// This method fetches all futures contracts for a given underlying symbol
    /// and populates the cache with all individual futures instruments.
    ///
    /// # Returns
    ///
    /// Returns the number of futures instruments loaded.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails.
    #[allow(clippy::too_many_arguments)] // Public query options map directly to IB filters.
    pub async fn fetch_futures_chain(
        &self,
        client: &ibapi::Client,
        symbol: &str,
        exchange: &str,
        currency: &str,
        trading_class: Option<&str>,
        include_expired: bool,
        min_expiry_days: Option<u32>,
        max_expiry_days: Option<u32>,
    ) -> anyhow::Result<usize> {
        let contract = futures_chain_contract(
            symbol,
            exchange,
            currency,
            trading_class.unwrap_or_default(),
            include_expired,
        );
        self.fetch_futures_chain_into(
            client,
            &contract,
            min_expiry_days.or(self.config.min_expiry_days),
            max_expiry_days.or(self.config.max_expiry_days),
            &mut ContractSpecLoad::default(),
            LoadOptions::default(),
        )
        .await
    }

    async fn fetch_futures_chain_into(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        min_expiry_days: Option<u32>,
        max_expiry_days: Option<u32>,
        load: &mut ContractSpecLoad,
        options: LoadOptions,
    ) -> anyhow::Result<usize> {
        let symbol = contract.symbol.as_str();
        let exchange = contract.exchange.as_str();
        anyhow::ensure!(
            !symbol.trim().is_empty()
                || (!contract.trading_class.trim().is_empty() && !exchange.trim().is_empty()),
            "Cannot request a futures chain without an underlying symbol or a trading class and exchange"
        );
        tracing::debug!(
            "Building futures chain for {symbol}.{exchange} (currency={}, trading_class={}, include_expired={}, min_days={min_expiry_days:?}, max_days={max_expiry_days:?})",
            contract.currency.as_str(),
            contract.trading_class,
            contract.include_expired,
        );
        let (details_vec, completion) = collect_contract_details(client, contract).await;
        if let Err(e) = completion
            .with_context(|| format!("Failed to fetch futures chain for {symbol}.{exchange}"))
        {
            if !options.allow_partial {
                return Err(e);
            }
            tracing::warn!("{e:#}");
            load.failures.push(format!("{e:#}"));
        }

        let mut total_loaded = 0;
        let today = Offset::UTC.to_datetime(Timestamp::now()).date();

        for details in details_vec {
            let contract_id = details.contract.contract_id;

            // Check if security type is filtered
            let sec_type_str = details.contract.security_type.to_string();
            if self.is_filtered_sec_type(&sec_type_str) {
                continue;
            }

            // Filter by expiry days for futures
            if !details
                .contract
                .last_trade_date_or_contract_month
                .is_empty()
                && let Ok(expiry_ns) = expiry_timestring_to_unix_nanos(
                    &details.contract.last_trade_date_or_contract_month,
                    Some(&details),
                )
            {
                let expiry = Offset::UTC.to_datetime(expiry_ns.to_datetime_utc()).date();
                let days_until_expiry = today.duration_until(expiry).as_secs() / 86_400;
                let min_days_ok =
                    min_expiry_days.is_none_or(|min| days_until_expiry >= i64::from(min));
                let max_days_ok =
                    max_expiry_days.is_none_or(|max| days_until_expiry <= i64::from(max));

                if !min_days_ok || !max_days_ok {
                    continue;
                }
            }

            if !options.force_update
                && let Some(id) = self.get_instrument_id_by_contract_id(contract_id)
                && self.instruments.contains_key(&id)
            {
                load.instrument_ids.push(id);
                continue;
            }

            match self.process_contract_detail(&details, None, options.force_update) {
                Ok(Some(id)) => {
                    total_loaded += 1;
                    load.instrument_ids.push(id);
                }
                Ok(None) => {}
                Err(e) => {
                    let failure = format!(
                        "Failed to load future {contract_id} of {symbol}.{exchange}: {e:#}"
                    );
                    tracing::warn!("{failure}");
                    load.failures.push(failure);
                }
            }
        }

        tracing::debug!(
            "Successfully loaded {} futures instruments from chain",
            total_loaded
        );

        if total_loaded > 0 {
            self.save_configured_cache().await;
        }

        Ok(total_loaded)
    }

    /// Fetch and cache a BAG (spread) contract.
    ///
    /// This method fetches contract details for a spread contract by requesting
    /// contract details with a BAG contract. The BAG contract should have its
    /// `combo_legs` populated with the individual leg contract IDs.
    ///
    /// # Returns
    ///
    /// Returns the number of spread instruments loaded (0 or 1).
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails.
    ///
    /// # Notes
    ///
    /// This method now auto-loads all leg instruments from `combo_legs` and creates
    /// a proper spread instrument, matching Python's `_load_bag_contract` behavior.
    pub async fn fetch_bag_contract(
        &self,
        client: &ibapi::Client,
        bag_contract: &Contract,
    ) -> anyhow::Result<usize> {
        let mut load = ContractSpecLoad::default();
        self.fetch_bag_contract_into(client, bag_contract, LoadOptions::default(), &mut load)
            .await
    }

    async fn fetch_bag_contract_into(
        &self,
        client: &ibapi::Client,
        bag_contract: &Contract,
        options: LoadOptions,
        load: &mut ContractSpecLoad,
    ) -> anyhow::Result<usize> {
        // Validate BAG contract
        if bag_contract.security_type != SecurityType::Spread || bag_contract.combo_legs.is_empty()
        {
            anyhow::bail!(
                "Invalid BAG contract: must have security_type=Spread and non-empty combo_legs"
            );
        }

        tracing::debug!(
            "Loading BAG contract with {} legs",
            bag_contract.combo_legs.len()
        );

        // First, load all individual leg instruments and collect their details
        let mut leg_contract_details = Vec::new();
        let mut leg_tuples = Vec::new();

        for combo_leg in &bag_contract.combo_legs {
            // Create a leg contract using information from the combo leg
            let leg_contract = Contract {
                contract_id: combo_leg.contract_id,  // Use conId from combo_leg
                symbol: bag_contract.symbol.clone(), // Use underlying symbol from BAG
                security_type: SecurityType::Option, // Default to Option, will be determined from contract details
                last_trade_date_or_contract_month: String::new(),
                strike: 0.0,
                right: None,
                multiplier: String::new(),
                exchange: Exchange::from(combo_leg.exchange.as_str()),
                currency: bag_contract.currency.clone(), // Use currency from BAG
                local_symbol: String::new(),
                primary_exchange: Exchange::default(),
                trading_class: String::new(),
                include_expired: false,
                security_id_type: None,
                security_id: String::new(),
                combo_legs_description: String::new(),
                combo_legs: Vec::new(),
                delta_neutral_contract: None,
                issuer_id: String::new(),
                description: String::new(),
                last_trade_date: None,
            };

            // Fetch contract details for this leg
            let leg_details_vec =
                contract_rows_for_load(client, &leg_contract, options, &mut load.failures)
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to fetch contract details for leg conId {}",
                            combo_leg.contract_id
                        )
                    })?;

            let Some(leg_details) = leg_details_vec
                .iter()
                .find(|row| row.contract.contract_id == combo_leg.contract_id)
            else {
                if options.allow_partial {
                    anyhow::bail!(
                        "No contract details returned for leg conId {}",
                        combo_leg.contract_id
                    );
                }
                tracing::warn!(
                    "No contract details returned for leg conId {}",
                    combo_leg.contract_id
                );
                continue;
            };

            let leg_contract_id = leg_details.contract.contract_id;

            // Check if leg is already cached
            let leg_instrument_id = if !options.force_update
                && let Some(cached_id) = self.contract_id_to_instrument_id.get(&leg_contract_id)
            {
                *cached_id.value()
            } else {
                // Load the leg instrument
                let leg_venue = self.determine_venue(&leg_details.contract, Some(leg_details));
                let leg_instrument_id = self
                    .symbology
                    .instrument_id(&leg_details.contract, Some(leg_venue))
                    .context("Failed to convert leg contract to instrument ID")?;

                // Parse and cache the leg instrument
                let leg_instrument = self
                    .parse_contract_detail(leg_details, leg_instrument_id)
                    .context("Failed to parse leg instrument")?;

                self.store_instrument_definition(leg_instrument, true);
                self.contract_details
                    .insert(leg_instrument_id, leg_details.clone());
                self.contracts
                    .insert(leg_instrument_id, leg_details.contract.clone());
                self.cache_contract_owner(leg_contract_id, leg_instrument_id);
                self.price_magnifiers
                    .insert(leg_instrument_id, leg_details.price_magnifier);

                leg_instrument_id
            };

            // Determine ratio (positive for BUY, negative for SELL)
            let ratio = IbAction::from_str(combo_leg.action.as_str())
                .context("Invalid combo leg action")?
                .signed_multiplier()
                * combo_leg.ratio;

            // Get the contract details for this leg (should be cached now)
            let leg_details_clone = self
                .contract_details
                .get(&leg_instrument_id)
                .map(|entry| entry.value().clone())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Contract details not found for leg {leg_instrument_id} after loading"
                    )
                })?;

            leg_contract_details.push((leg_details_clone, ratio));
            leg_tuples.push((leg_instrument_id, ratio));
        }

        if leg_tuples.is_empty() {
            anyhow::bail!("No valid legs loaded for BAG contract");
        }

        // Create spread instrument ID from leg tuples
        let spread_instrument_id = create_spread_instrument_id(&leg_tuples)
            .context("Failed to create spread instrument ID from leg tuples")?;

        // Fetch BAG contract details (for storing the mapping)
        let bag_details_vec =
            contract_rows_for_load(client, bag_contract, options, &mut load.failures)
                .await
                .context("Failed to fetch BAG contract details from IB")?;

        let Some(bag_details) = bag_details_vec.iter().find(|row| {
            bag_contract.contract_id == 0 || row.contract.contract_id == bag_contract.contract_id
        }) else {
            tracing::warn!("No contract details returned for BAG contract");

            if bag_contract.contract_id != 0 && self.instruments.contains_key(&spread_instrument_id)
            {
                self.contract_id_to_instrument_id
                    .insert(bag_contract.contract_id, spread_instrument_id);
            }

            if !options.force_update && self.instruments.contains_key(&spread_instrument_id) {
                load.instrument_ids.push(spread_instrument_id);
            }
            return Ok(0);
        };

        let bag_contract_id = bag_details.contract.contract_id;

        if bag_contract_id != 0 {
            self.contract_id_to_instrument_id
                .insert(bag_contract_id, spread_instrument_id);
        }

        // Check if spread is already cached after ensuring the BAG contract ID is mapped.
        if !options.force_update && self.instruments.contains_key(&spread_instrument_id) {
            tracing::debug!("Spread instrument {} already cached", spread_instrument_id);
            self.contract_details
                .insert(spread_instrument_id, bag_details.clone());
            self.contracts
                .insert(spread_instrument_id, bag_details.contract.clone());
            self.price_magnifiers
                .insert(spread_instrument_id, bag_details.price_magnifier);
            load.instrument_ids.push(spread_instrument_id);
            return Ok(0);
        }

        // Create the spread instrument
        let timestamp = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();

        // Convert leg_contract_details to the format needed by parse_spread_instrument_id
        let leg_details_refs: Vec<(&ibapi::contracts::ContractDetails, i32)> =
            leg_contract_details.iter().map(|(d, r)| (d, *r)).collect();

        let spread_instrument = parse_spread_instrument_any(
            spread_instrument_id,
            &leg_details_refs,
            Some(&bag_details.contract),
            Some(timestamp),
        )
        .context("Failed to parse spread instrument")?;

        // Cache the spread instrument and mappings
        self.instruments
            .insert(spread_instrument_id, spread_instrument);
        self.contract_details
            .insert(spread_instrument_id, bag_details.clone());
        self.contracts
            .insert(spread_instrument_id, bag_details.contract.clone());
        self.price_magnifiers
            .insert(spread_instrument_id, bag_details.price_magnifier);

        tracing::debug!(
            "Successfully loaded spread instrument {} with {} legs",
            spread_instrument_id,
            leg_tuples.len()
        );

        self.save_configured_cache().await;

        load.instrument_ids.push(spread_instrument_id);
        Ok(1)
    }

    async fn save_configured_cache(&self) {
        if let Some(ref cache_path) = self.config.cache_path
            && let Err(e) = self.save_cache(cache_path).await
        {
            tracing::warn!("Failed to save instrument cache to {cache_path}: {e}");
        }
    }

    /// Save the current instrument cache to disk.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization or file I/O fails.
    pub async fn save_cache(&self, cache_path: &str) -> anyhow::Result<()> {
        let cache = InstrumentCache {
            cache_timestamp: Timestamp::now(),
            contract_id_to_instrument_id: self
                .contract_id_to_instrument_id
                .iter()
                .map(|entry| (*entry.key(), entry.value().to_string()))
                .collect(),
            price_magnifiers: self
                .price_magnifiers
                .iter()
                .map(|entry| (entry.key().to_string(), *entry.value()))
                .collect(),
            contracts: self
                .contracts
                .iter()
                .map(|entry| (entry.key().to_string(), entry.value().clone()))
                .collect(),
            contract_details: self
                .contract_details
                .iter()
                .map(|entry| (entry.key().to_string(), entry.value().clone()))
                .collect(),
            instruments: self
                .instruments
                .iter()
                .map(|entry| {
                    let instrument_id = entry.key().to_string();
                    let json =
                        serde_json::to_string(entry.value()).unwrap_or_else(|_| String::new());
                    (instrument_id, json)
                })
                .collect(),
        };

        // Ensure parent directory exists
        if let Some(parent) = Path::new(cache_path).parent() {
            fs::create_dir_all(parent)?;
        }

        // Write cache to file
        let json = serde_json::to_string_pretty(&cache)?;
        fs::write(cache_path, json)?;
        tracing::debug!(
            "Saved instrument cache to {} ({} instruments)",
            cache_path,
            cache.instruments.len()
        );
        Ok(())
    }

    /// Load instrument cache from disk if valid.
    ///
    /// # Returns
    ///
    /// Returns `true` if cache was loaded successfully and is valid, `false` otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if deserialization or file I/O fails (but treats missing file as non-error).
    pub async fn load_cache(&self, cache_path: &str) -> anyhow::Result<bool> {
        // Check if cache file exists
        if !Path::new(cache_path).exists() {
            tracing::debug!("Cache file does not exist: {}", cache_path);
            return Ok(false);
        }

        // Load cache from file
        let json = fs::read_to_string(cache_path)?;
        let cache: InstrumentCache = serde_json::from_str(&json)?;

        // Check cache validity
        if let Some(validity_days) = self.config.cache_validity_days {
            let cache_age = cache.cache_timestamp.duration_until(Timestamp::now());
            let max_age = jiff::SignedDuration::from_hours(24 * (validity_days as i64));
            if cache_age > max_age {
                tracing::debug!(
                    "Cache is expired (age: {} days, max: {} days). Ignoring cache",
                    cache_age.as_secs() / (24 * 60 * 60),
                    validity_days
                );
                return Ok(false);
            }
        }

        // Deserialize and restore instruments
        let mut loaded_count = 0;

        for (instrument_id_str, instrument_json) in &cache.instruments {
            match InstrumentId::from_str(instrument_id_str) {
                Ok(instrument_id) => match serde_json::from_str::<InstrumentAny>(instrument_json) {
                    Ok(instrument) => {
                        self.instruments.insert(instrument_id, instrument);

                        if let Ok(value) =
                            serde_json::from_str::<serde_json::Value>(instrument_json)
                            && let Some(contract_json) = find_contract_json(&value)
                            && let Ok(mut contract) = parse_contract_from_json(contract_json)
                        {
                            trim_last_trade_date(&mut contract);

                            if contract.contract_id != 0 {
                                self.contract_id_to_instrument_id
                                    .insert(contract.contract_id, instrument_id);
                            }

                            self.contracts.insert(instrument_id, contract);
                        }

                        loaded_count += 1;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Failed to deserialize instrument {}: {}",
                            instrument_id_str,
                            e
                        );
                    }
                },
                Err(e) => {
                    tracing::warn!("Failed to parse instrument ID {}: {}", instrument_id_str, e);
                }
            }
        }

        // Restore contracts and contract details; a cache written before expiries were split
        // may still hold one with its time (see `split_last_trade_date`)
        for (instrument_id_str, contract) in &cache.contracts {
            if let Ok(instrument_id) = InstrumentId::from_str(instrument_id_str) {
                if contract.contract_id != 0 {
                    self.contract_id_to_instrument_id
                        .insert(contract.contract_id, instrument_id);
                }

                let mut contract = contract.clone();
                trim_last_trade_date(&mut contract);
                self.contracts.insert(instrument_id, contract);
            }
        }

        for (instrument_id_str, details) in &cache.contract_details {
            if let Ok(instrument_id) = InstrumentId::from_str(instrument_id_str) {
                if details.contract.contract_id != 0 {
                    self.contract_id_to_instrument_id
                        .insert(details.contract.contract_id, instrument_id);
                }

                let mut details = details.clone();
                split_last_trade_date(&mut details);
                self.contracts
                    .insert(instrument_id, details.contract.clone());
                self.contract_details.insert(instrument_id, details);
            }
        }

        // Restore contract ID mappings
        for (contract_id, instrument_id_str) in &cache.contract_id_to_instrument_id {
            if let Ok(instrument_id) = InstrumentId::from_str(instrument_id_str) {
                self.contract_id_to_instrument_id
                    .insert(*contract_id, instrument_id);
            }
        }

        // Restore price magnifiers
        for (instrument_id_str, magnifier) in &cache.price_magnifiers {
            if let Ok(instrument_id) = InstrumentId::from_str(instrument_id_str) {
                self.price_magnifiers.insert(instrument_id, *magnifier);
            }
        }

        tracing::debug!(
            "Loaded instrument cache from {} ({} instruments, created at {})",
            cache_path,
            loaded_count,
            cache.cache_timestamp
        );
        Ok(true)
    }

    fn parse_contract_detail(
        &self,
        details: &ibapi::contracts::ContractDetails,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        let mut instrument = parse_ib_contract_to_instrument(details, instrument_id)?;
        if let InstrumentAny::OptionContract(option) = &mut instrument
            && details.under_contract_id != 0
        {
            option.underlying_instrument_id =
                self.get_instrument_id_by_contract_id(details.under_contract_id);
        }

        Ok(instrument)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use indexmap::IndexMap;
    use nautilus_common::config::ConfigError;
    use nautilus_core::{Params, UnixNanos};
    use nautilus_model::{
        identifiers::{Symbol, Venue},
        instruments::CurrencyPair,
        types::{Price, Quantity, currency::Currency},
    };
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    use crate::common::contract_to_json_value;

    impl InteractiveBrokersInstrumentProvider {
        pub(crate) fn insert_test_instrument(
            &self,
            instrument: InstrumentAny,
            contract_id: i32,
            price_magnifier: i32,
        ) {
            let instrument_id = instrument.id();
            self.instruments.insert(instrument_id, instrument);
            self.contract_id_to_instrument_id
                .insert(contract_id, instrument_id);
            self.contracts.insert(
                instrument_id,
                Contract {
                    contract_id,
                    ..Default::default()
                },
            );

            self.price_magnifiers.insert(instrument_id, price_magnifier);
        }

        pub(crate) fn insert_test_contract_id_mapping(
            &self,
            contract_id: i32,
            instrument_id: InstrumentId,
        ) {
            self.contract_id_to_instrument_id
                .insert(contract_id, instrument_id);
        }

        pub(crate) fn insert_test_contract(&self, instrument_id: InstrumentId, contract: Contract) {
            self.contracts.insert(instrument_id, contract);
        }
    }

    struct TestStartupLoader {
        id_calls: AtomicUsize,
        contract_calls: AtomicUsize,
        fail_next_id: AtomicBool,
        resolve_ids: AtomicBool,
        resolve_contracts: AtomicBool,
        yield_on_load: bool,
    }

    impl TestStartupLoader {
        fn new(resolve_ids: bool, resolve_contracts: bool) -> Self {
            Self {
                id_calls: AtomicUsize::new(0),
                contract_calls: AtomicUsize::new(0),
                fail_next_id: AtomicBool::new(false),
                resolve_ids: AtomicBool::new(resolve_ids),
                resolve_contracts: AtomicBool::new(resolve_contracts),
                yield_on_load: false,
            }
        }
    }

    impl StartupInstrumentLoader for TestStartupLoader {
        async fn load_instrument_id(
            &self,
            instrument_id: InstrumentId,
        ) -> anyhow::Result<Option<InstrumentId>> {
            self.id_calls.fetch_add(1, Ordering::SeqCst);

            if self.yield_on_load {
                tokio::task::yield_now().await;
            }

            if self.fail_next_id.swap(false, Ordering::SeqCst) {
                anyhow::bail!("Socket disconnected");
            }

            Ok(self
                .resolve_ids
                .load(Ordering::SeqCst)
                .then_some(instrument_id))
        }

        async fn load_contract(
            &self,
            _configured: &ConfiguredContract,
        ) -> anyhow::Result<Vec<InstrumentId>> {
            self.contract_calls.fetch_add(1, Ordering::SeqCst);

            if self.yield_on_load {
                tokio::task::yield_now().await;
            }

            Ok(if self.resolve_contracts.load(Ordering::SeqCst) {
                vec![InstrumentId::new(
                    Symbol::from("MSFT"),
                    Venue::from("NASDAQ"),
                )]
            } else {
                Vec::new()
            })
        }
    }

    fn create_test_provider_with_cache() -> (InteractiveBrokersInstrumentProvider, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let cache_path = temp_dir
            .path()
            .join("test_cache.json")
            .to_str()
            .unwrap()
            .to_string();

        let config = InteractiveBrokersInstrumentProviderConfig::builder()
            .cache_path(cache_path)
            .cache_validity_days(7_u32)
            .build();

        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        (provider, temp_dir)
    }

    fn opra_option_contract_details(mut contract: Contract) -> ibapi::contracts::ContractDetails {
        contract.contract_id = 12_345;
        contract.symbol = ibapi::contracts::Symbol::from("AAPL");
        contract.security_type = SecurityType::Option;
        contract.exchange = Exchange::from("SMART");
        contract.currency = ibapi::contracts::Currency::from("USD");
        contract.local_symbol = "AAPL  270115P00155000".to_string();
        contract.last_trade_date_or_contract_month = "20270115".to_string();
        contract.strike = 155.0;
        contract.right = Some(ibapi::contracts::OptionRight::Put);
        contract.multiplier = "100".to_string();

        ibapi::contracts::ContractDetails {
            contract,
            min_tick: 0.01,
            under_symbol: "AAPL".to_string(),
            under_security_type: "STK".to_string(),
            valid_exchanges: vec!["SMART".to_string(), "CBOE".to_string()],
            ..Default::default()
        }
    }

    fn create_test_instrument(instrument_id: InstrumentId) -> InstrumentAny {
        create_test_instrument_with_info(instrument_id, None)
    }

    fn cached_option_underlying(provider: &InteractiveBrokersInstrumentProvider) -> Contract {
        let instrument = nautilus_model::instruments::stubs::equity_aapl();
        let mut underlying = Contract::stock("AAPL").build();
        underlying.contract_id = 265_598;
        provider.cache_instrument(
            instrument.id,
            instrument.into(),
            None,
            Some(underlying.clone()),
            None,
            false,
        );
        underlying
    }

    fn option_chain_exchanges() -> Vec<crate::stubs::IbExchange> {
        serde_json::from_str(include_str!("../../test_data/option_chain_responses.json")).unwrap()
    }

    #[rstest]
    #[case::unique(&[0, 2], None)]
    #[case::same_contract_twice(&[0, 0, 2], None)]
    #[case::ambiguous(
        &[0, 1, 2],
        Some("Multiple IB stock listings match SPY.SMART. Specify the listing venue")
    )]
    #[case::interrupted(&[0, 3], Some("Failed to fetch contract details for SPY.SMART on SMART"))]
    #[tokio::test]
    async fn test_smart_stock_lookup_requires_one_confirmed_listing(
        #[case] responses: &[usize],
        #[case] error: Option<&str>,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let id = InstrumentId::from("SPY.SMART");

        let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/smart_stock_lookup_responses.json"
        ))
        .unwrap();
        let lookup = &mut exchanges[1];
        lookup.responses = responses
            .iter()
            .map(|&index| lookup.responses[index].clone())
            .collect();
        crate::stubs::check_ib_request_bodies(&mut exchanges, "smart_stock_lookup");

        crate::stubs::with_ib_replay(exchanges, async |client| {
            let load = provider
                .load_instrument_with_failures(&client, id, None, None)
                .await;

            if let Some(expected) = error {
                assert_eq!(load.unwrap_err().to_string(), expected);
                assert_eq!(provider.count(), 0);
                assert_eq!(provider.instrument_id_to_ib_contract(&id), None);
                assert_eq!(provider.get_instrument_id_by_contract_id(9001), None);
                assert_eq!(provider.get_instrument_id_by_contract_id(9002), None);
            } else {
                let load = load.unwrap();
                let details = provider.instrument_id_to_ib_contract_details(&id).unwrap();
                let contract = details.contract;

                assert_eq!(load.instrument_ids, vec![id; responses.len() - 1]);
                assert!(load.failures.is_empty());
                assert_eq!(provider.count(), 1);
                assert_eq!(provider.get_instrument_id_by_contract_id(9001), Some(id));
                assert_eq!(contract.contract_id, 9001);
                assert_eq!(contract.symbol.as_str(), "SPY");
                assert_eq!(contract.security_type, SecurityType::Stock);
                assert_eq!(contract.exchange.as_str(), "SMART");
                assert_eq!(contract.primary_exchange.as_str(), "ARCA");
                assert_eq!(contract.currency.as_str(), "USD");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn test_refresh_instruments_persists_fresh_definitions_and_reports_missing_ids() {
        let (provider, _dir) = create_test_provider_with_cache();
        let wanted = InstrumentId::from("AAPL  270115P00155000.OPRA");
        let missing = InstrumentId::from("AAPL  270115P00156000.OPRA");
        provider.insert_test_instrument(create_test_instrument(wanted), 12_345, 1);
        provider.insert_test_instrument(create_test_instrument(missing), 12_346, 1);

        let mut exchanges = option_chain_exchanges();
        exchanges.remove(1);
        let empty_end = exchanges[1].responses[1].clone();
        for frame in &mut exchanges[1].responses {
            frame[9] -= 1;
        }
        exchanges.push(crate::stubs::IbExchange {
            request: 209,
            request_body: None,
            responses: vec![empty_end],
        });

        crate::stubs::with_ib_replay(exchanges, async |client| {
            let load = provider
                .refresh_instruments(&client, &provider, Some(wanted.venue))
                .await;
            assert_eq!(load.instrument_ids, [wanted]);
            assert_eq!(load.failures.len(), 1);
            assert!(
                load.failures[0].contains(missing.to_string().as_str()),
                "{load:?}"
            );
            let reloaded =
                InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();
            assert!(
                reloaded
                    .load_cache(provider.config.cache_path.as_deref().unwrap())
                    .await
                    .unwrap()
            );
            assert!(matches!(
                reloaded.find(&wanted),
                Some(InstrumentAny::OptionContract(_))
            ));
        })
        .await;
    }

    #[rstest]
    #[case::spec(false)]
    #[case::instrument_id(true)]
    #[tokio::test]
    async fn test_contract_request_keeps_definition_before_decode_error(#[case] by_id: bool) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut exchanges = option_chain_exchanges();
        exchanges.remove(1);

        // The contract lookup is now the first request after the handshake
        for frame in &mut exchanges[1].responses {
            frame[9] -= 1;
        }
        exchanges[1].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());

        crate::stubs::with_ib_replay(exchanges, async |client| {
            let contract =
                parse_contract_from_json(&serde_json::json!({ "conId": 12345 })).unwrap();
            let id = InstrumentId::from("AAPL  270115P00155000.CBOE");
            provider.insert_test_instrument(create_test_instrument(id), 12_345, 1);
            let load = if by_id {
                let filters = HashMap::from([("exchange".into(), "SMART".into())]);
                provider
                    .load_instrument_with_failures(&client, id, Some(&provider), Some(filters))
                    .await
            } else {
                provider
                    .load_contract_spec_with_failures(&client, &contract, None, true)
                    .await
            }
            .expect("retain the decoded definition");
            assert_eq!(load.instrument_ids, [id]);
            assert!(!load.failures.is_empty());
            assert!(matches!(
                provider.find(&id),
                Some(InstrumentAny::OptionContract(_))
            ));
        })
        .await;
    }

    #[rstest]
    #[case::minimum(Some(100), None)]
    #[case::maximum(None, Some(0))]
    #[tokio::test]
    async fn test_contract_request_overrides_default_option_expiry_days(
        #[case] min_expiry_days: Option<u32>,
        #[case] max_expiry_days: Option<u32>,
    ) {
        let config = InteractiveBrokersInstrumentProviderConfig {
            min_expiry_days,
            max_expiry_days,
            ..Default::default()
        };
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let underlying = cached_option_underlying(&provider);
        let mut exchanges = option_chain_exchanges();
        let expiry = expiry_bound_from_days(Some(7)).unwrap();

        // Move both the advertised expiry and its contract row to next week
        for exchange in &mut exchanges[1..] {
            let frame = &mut exchange.responses[0];
            let offset = frame
                .windows(8)
                .position(|bytes| bytes == b"20270115")
                .unwrap();
            frame[offset..offset + 8].copy_from_slice(expiry.as_bytes());
        }
        let row = &mut exchanges[2].responses[0];
        let offset = row
            .windows(7)
            .position(|bytes| bytes == b"270115P")
            .unwrap();
        row[offset..offset + 6].copy_from_slice(&expiry.as_bytes()[2..]);

        crate::stubs::with_ib_replay(exchanges, async |client| {
            let spec = serde_json::json!({
                "build_options_chain": true, "min_expiry_days": 0, "max_expiry_days": u32::MAX
            });
            let load = provider
                .load_contract_spec_with_failures(&client, &underlying, Some(&spec), false)
                .await
                .unwrap();
            let id = provider
                .get_instrument_id_by_contract_id(12_345)
                .expect("option expiring next week");
            assert!(load.instrument_ids.contains(&id), "{load:?}");
            assert!(load.failures.is_empty(), "{load:?}");
        })
        .await;
    }

    #[rstest]
    #[case::clean_cached_expiry(true, false, true, true)]
    #[case::contract_id_only(false, true, true, true)]
    #[case::expiry_fails_after_valid_row(false, false, true, false)]
    #[case::empty_advertised_expiry(false, false, false, true)]
    #[tokio::test]
    async fn test_option_chain_returns_only_rows_for_requested_expiries(
        #[case] cached: bool,
        #[case] con_id_only: bool,
        #[case] has_row: bool,
        #[case] clean_end: bool,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut underlying = cached_option_underlying(&provider);
        let mut option = opra_option_contract_details(Contract::default());

        if cached {
            provider
                .process_contract_detail(&option, None, false)
                .unwrap();
        }

        // A second expiry for the same symbol and exchange is already in the cache
        option.contract.contract_id = 54_321;
        option.contract.local_symbol = "AAPL  270219P00155000".into();
        option.contract.last_trade_date_or_contract_month = "20270219".into();
        provider
            .process_contract_detail(&option, None, false)
            .unwrap();

        if con_id_only {
            underlying =
                parse_contract_from_json(&serde_json::json!({ "conId": 265_598 })).unwrap();
        }

        let mut exchanges = option_chain_exchanges();
        crate::stubs::check_ib_request_bodies(&mut exchanges, "aapl_options");
        let responses = &mut exchanges[2].responses;

        if !clean_end {
            // ContractData with only the request ID is a malformed row
            responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());
        }

        if !has_row {
            responses.remove(0);
        }

        let load = crate::stubs::with_ib_replay(exchanges, async |client| {
            let spec = serde_json::json!({ "build_options_chain": true });
            provider
                .load_contract_spec_with_failures(&client, &underlying, Some(&spec), false)
                .await
                .unwrap()
        })
        .await;

        let current = InstrumentId::from("AAPL  270115P00155000.CBOE");
        let stale = InstrumentId::from("AAPL  270219P00155000.CBOE");
        assert!(
            load.instrument_ids
                .contains(&InstrumentId::from("AAPL.XNAS"))
        );
        assert_eq!(load.instrument_ids.contains(&current), has_row, "{load:?}");
        assert!(!load.instrument_ids.contains(&stale), "{load:?}");
        assert_eq!(load.failures.is_empty(), clean_end && has_row, "{load:?}");
        if has_row {
            let contract = provider.instrument_id_to_ib_contract(&current).unwrap();
            assert_eq!(contract.last_trade_date_or_contract_month, "20270115");
        }
    }

    #[rstest]
    #[case::warning(2108, Drained::Ended, true)]
    #[case::dropped_rows(ibapi::SUBSCRIPTION_LAG_CODE, Drained::Ended, false)]
    #[case::channel_closed(2108, Drained::Unconfirmed, false)]
    #[tokio::test]
    async fn test_option_chain_snapshot_completion(
        #[case] code: i32,
        #[case] end: Drained,
        #[case] complete: bool,
    ) {
        let notice = ibapi::Notice {
            request_id: None,
            code,
            message: "snapshot notice".into(),
            error_time: None,
            advanced_order_reject_json: String::new(),
        };
        let stream = futures_util::stream::iter([
            Ok(SubscriptionItem::Data("20270115")),
            Ok(SubscriptionItem::Notice(notice)),
            Ok(SubscriptionItem::Data("20270219")),
        ]);

        let (rows, completion) = collect_chain_rows(stream, |_| std::future::ready(Ok(end))).await;

        assert_eq!(rows, ["20270115", "20270219"]);
        assert_eq!(completion.is_ok(), complete, "{completion:?}");
    }

    #[rstest]
    #[case::typed(Some("FUT"), "dated_future_by_id")]
    #[case::untyped(None, "future_by_id")]
    #[tokio::test]
    async fn test_futures_chain_qualifies_contract_id_before_expanding(
        #[case] sec_type: Option<&str>,
        #[case] scenario: &str,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/futures_option_chain_responses.json"
        ))
        .unwrap();
        exchanges.truncate(3);
        exchanges[1].responses = exchanges[2].responses.clone();
        for row in &mut exchanges[1].responses {
            row[9] -= 1;
        }
        crate::stubs::check_ib_request_bodies(&mut exchanges, scenario);
        let mut spec = serde_json::json!({"conId": 501, "build_futures_chain": true});
        if let Some(value) = sec_type {
            spec["secType"] = value.into();
        }
        crate::stubs::with_ib_replay(exchanges, async |client| {
            let contract = crate::common::contracts::parse_requested_contract(&spec).unwrap();
            let load = provider
                .load_contract_spec_with_failures(&client, &contract, Some(&spec), false)
                .await
                .unwrap();
            assert!(load.failures.is_empty(), "{load:?}");
            assert_eq!(load.instrument_ids.len(), 1);
            assert_eq!(
                provider.get_instrument_id_by_contract_id(501),
                Some(load.instrument_ids[0])
            );
        })
        .await;
    }

    #[tokio::test]
    async fn test_contract_request_checks_explicit_option_selectors_before_using_cached_stock() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        cached_option_underlying(&provider);
        let mut exchanges = option_chain_exchanges();
        exchanges.remove(1);
        exchanges[1].responses.remove(0);
        exchanges[1].responses[0][9] -= 1;
        crate::stubs::check_ib_request_bodies(&mut exchanges, "cached_stock_requested_as_option");
        crate::stubs::with_ib_replay(exchanges, async |client| {
            let spec = serde_json::json!({"conId": 265_598, "secType": "OPT", "right": "P"});
            let contract = crate::common::contracts::parse_requested_contract(&spec).unwrap();
            let load = provider
                .load_contract_spec_with_failures(&client, &contract, Some(&spec), false)
                .await
                .unwrap();
            assert!(load.instrument_ids.is_empty(), "{load:?}");
        })
        .await;
    }

    #[rstest]
    #[case::expired(-1, 0, 0, false)]
    #[case::today(0, 0, 0, true)]
    #[case::tomorrow(1, 1, 1, true)]
    #[case::after_max(2, 0, 1, false)]
    #[tokio::test]
    async fn test_futures_chain_applies_calendar_expiry_dates(
        #[case] days: i64,
        #[case] min: u32,
        #[case] max: u32,
        #[case] expected: bool,
    ) {
        let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/futures_option_chain_responses.json"
        ))
        .unwrap();
        exchanges.truncate(3);
        exchanges.remove(1);
        let expiry = Offset::UTC
            .to_datetime(Timestamp::now())
            .date()
            .checked_add(jiff::Span::new().days(days))
            .unwrap()
            .strftime("%Y%m%d")
            .to_string();
        let row = &mut exchanges[1].responses[0];
        let index = row
            .windows(8)
            .position(|bytes| bytes == b"20270319")
            .unwrap();
        row[index..index + 8].copy_from_slice(expiry.as_bytes());
        for row in &mut exchanges[1].responses {
            row[9] -= 1;
        }
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        crate::stubs::with_ib_replay(exchanges, async |client| {
            let count = provider
                .fetch_futures_chain(
                    &client,
                    "ES",
                    "CME",
                    "USD",
                    Some("ES"),
                    true,
                    Some(min),
                    Some(max),
                )
                .await
                .unwrap();
            assert_eq!(count, usize::from(expected));
        })
        .await;
    }

    #[rstest]
    #[case::complete(None)]
    #[case::partial_underlying_scan(Some(3))]
    #[case::partial_qualification(Some(1))]
    #[tokio::test]
    async fn test_option_chain_uses_only_observed_futures(#[case] partial_request: Option<usize>) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let stale = ibapi::contracts::ContractDetails {
            contract: Contract {
                contract_id: 503,
                symbol: ibapi::contracts::Symbol::from("ES"),
                security_type: SecurityType::Future,
                exchange: Exchange::from("CME"),
                local_symbol: "ESZ7".into(),
                last_trade_date_or_contract_month: "20271217".into(),
                ..Default::default()
            },
            min_tick: 0.25,
            under_symbol: "ES".into(),
            ..Default::default()
        };
        let stale_id = provider
            .process_contract_detail(&stale, None, false)
            .unwrap()
            .unwrap();
        let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/futures_option_chain_responses.json"
        ))
        .unwrap();

        crate::stubs::check_ib_request_bodies(&mut exchanges, "es_futures_options");

        if let Some(index) = partial_request {
            // An undecodable ContractData follows the usable row on the selected request
            exchanges[index].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());
        }
        crate::stubs::with_ib_replay(exchanges, async |client| {
            let spec = serde_json::json!({
                "conId": 500, "secType": "CONTFUT", "build_futures_chain": true, "build_options_chain": true
            });
            let contract = parse_contract_from_json(&spec).unwrap();
            let load = provider.load_contract_spec_with_failures(&client, &contract, Some(&spec), false).await.unwrap();

            let future = provider.get_instrument_id_by_contract_id(501).unwrap();
            assert!(load.instrument_ids.contains(&future), "{load:?}");
            assert!(!load.instrument_ids.contains(&stale_id), "{load:?}");
            assert_eq!(load.failures.is_empty(), partial_request.is_none(), "{load:?}");
            assert!(provider.get_instrument_id_by_contract_id(502).is_some_and(|id| load.instrument_ids.contains(&id)), "{load:?}");
        }).await;
    }

    #[rstest]
    #[case::empty_qualification(500, false)]
    #[case::mismatched_contract_id(999, true)]
    #[tokio::test]
    async fn test_option_chain_requires_qualified_continuous_future(
        #[case] requested_id: i32,
        #[case] has_qualification_row: bool,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/futures_option_chain_responses.json"
        ))
        .unwrap();
        exchanges.truncate(2);
        if !has_qualification_row {
            exchanges[1].responses.remove(0);
        }

        crate::stubs::with_ib_replay(exchanges, async |client| {
            let spec = serde_json::json!({
                "conId": requested_id, "secType": "CONTFUT", "symbol": "ES", "exchange": "CME", "build_options_chain": true
            });
            let contract = parse_contract_from_json(&spec).unwrap();
            let result = provider.load_contract_spec_with_failures(&client, &contract, Some(&spec), false).await;
            let error = result.unwrap_err();
            assert!(error.to_string().contains(&requested_id.to_string()), "{error:#}");
            assert_eq!(provider.count(), 0);
        }).await;
    }

    #[tokio::test]
    async fn test_option_chain_setup_failure_keeps_startup_retryable() {
        let config = InteractiveBrokersInstrumentProviderConfig::builder()
            .load_contracts(vec![ConfiguredContract::from(Contract {
                contract_id: 265_598,
                ..Contract::stock("AAPL").build()
            })])
            .build_options_chain(true)
            .build();
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let underlying = cached_option_underlying(&provider);
        let mut exchanges = option_chain_exchanges();
        exchanges.truncate(1);
        crate::stubs::with_ib_replay(exchanges, async |client| {
            client.disconnect().await;
            let result = provider.initialize_with_client(&client).await;
            assert!(result.is_err(), "{result:?}");
            assert!(!*provider.startup_initialized.lock().await);

            let load = provider
                .load_contract_spec_with_failures(&client, &underlying, None, false)
                .await
                .unwrap();
            assert_eq!(load.instrument_ids, [InstrumentId::from("AAPL.XNAS")]);
            assert!(!load.failures.is_empty());
        })
        .await;
    }

    #[rstest]
    #[case::zero_price_increment("IBM", "NASDAQ", 0.0, "USD", "price_increment")]
    #[case::unknown_currency("IBM", "NASDAQ", 0.01, "UNKNOWN", "UNKNOWN")]
    #[case::missing_stock_symbol("", "NASDAQ", 0.01, "USD", "symbol")]
    #[case::missing_exchange("IBM", "", 0.01, "USD", "Invalid IB contract venue")]
    fn test_contract_rows_keep_equities_around_an_invalid_definition(
        #[case] symbol: &str,
        #[case] exchange: &str,
        #[case] min_tick: f64,
        #[case] currency: &str,
        #[case] reason: &str,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut load = ContractSpecLoad::default();

        let rows = [
            ("AAPL", "NASDAQ", 101, 0.01, "USD"),
            (symbol, exchange, 102, min_tick, currency),
            ("MSFT", "NASDAQ", 103, 0.01, "USD"),
        ]
        .map(|(symbol, exchange, contract_id, min_tick, currency)| {
            ibapi::contracts::ContractDetails {
                contract: Contract {
                    contract_id,
                    currency: ibapi::contracts::Currency::from(currency),
                    local_symbol: symbol.to_string(),
                    exchange: Exchange::from(exchange),
                    primary_exchange: Exchange::from(""),
                    ..Contract::stock(symbol).build()
                },
                min_tick,
                ..Default::default()
            }
        });

        provider.process_contract_details(rows.into(), None, false, &mut load);

        assert_eq!(
            load.instrument_ids,
            [
                InstrumentId::from("AAPL.NASDAQ"),
                InstrumentId::from("MSFT.NASDAQ")
            ]
        );
        assert_eq!(load.failures.len(), 1);
        assert!(
            load.failures[0].contains("con_id=102") && load.failures[0].contains(reason),
            "{:?}",
            load.failures
        );
        assert_eq!(provider.count(), 2);
        assert!(provider.get_instrument_id_by_contract_id(102).is_none());
    }

    #[rstest]
    fn test_process_contract_detail_fails_a_contract_that_does_not_parse() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut details = opra_option_contract_details(Contract::default());
        details.contract.last_trade_date_or_contract_month = "not a date".to_string();

        let result = provider.process_contract_detail(&details, Some(Venue::from("OPRA")), false);

        assert!(result.is_err(), "{result:?}");
        assert_eq!(provider.count(), 0);
    }

    #[rstest]
    #[case::known_underlying(265_598, true)]
    #[case::unknown_underlying(265_598, false)]
    #[case::unset_underlying(0, true)]
    fn test_option_underlying_uses_contract_id_mapping(
        #[case] contract_id: i32,
        #[case] known: bool,
        #[values(false, true)] cache: bool,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let underlying_id = InstrumentId::from("AAPL.NASDAQ");

        if known {
            provider
                .contract_id_to_instrument_id
                .insert(contract_id, underlying_id);
        }

        let mut details = opra_option_contract_details(Contract::default());
        details.under_contract_id = contract_id;
        let option_id = provider
            .instrument_id_from_contract(&details.contract, Venue::from("OPRA"))
            .unwrap();

        let instrument = if cache {
            let cached_id = provider
                .process_contract_detail(&details, Some(option_id.venue), false)
                .unwrap()
                .unwrap();
            assert_eq!(cached_id, option_id);
            provider.find(&cached_id).unwrap()
        } else {
            provider.parse_contract_detail(&details, option_id).unwrap()
        };

        let InstrumentAny::OptionContract(option) = instrument else {
            panic!("expected OptionContract, was {instrument:?}");
        };

        assert_eq!(
            option.underlying_instrument_id,
            (known && contract_id != 0).then_some(underlying_id)
        );
        assert_eq!(option.settlement_type, None);
        assert_eq!(option.id, option_id);
    }

    #[rstest]
    fn test_qualified_opra_details_preserve_canonical_instrument_identity() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let requested_id = InstrumentId::from("AAPL  270115P00155000.OPRA");
        let request = provider
            .resolve_contract_for_instrument(requested_id)
            .unwrap();

        assert_eq!(request.security_type, SecurityType::Option);
        assert_eq!(request.exchange.as_str(), "SMART");
        assert!(request.symbol.as_str().is_empty());
        assert_eq!(request.currency.as_str(), "USD");
        assert_eq!(request.local_symbol, "AAPL  270115P00155000");
        assert!(request.last_trade_date_or_contract_month.is_empty());
        assert!(request.right.is_none());
        assert_eq!(request.strike, 0.0);

        let details = opra_option_contract_details(request);
        let loaded_id = provider
            .process_contract_detail(&details, Some(requested_id.venue), false)
            .unwrap()
            .unwrap();

        assert_eq!(loaded_id, requested_id);
        assert_eq!(provider.count(), 1);
        assert_eq!(
            provider.get_instrument_id_by_contract_id(12_345),
            Some(requested_id)
        );
        assert_eq!(
            provider
                .resolve_instrument_id_for_contract(&details.contract)
                .unwrap(),
            requested_id
        );

        let cached = provider.find(&requested_id).unwrap();

        let InstrumentAny::OptionContract(option) = cached else {
            panic!("expected option contract");
        };

        assert_eq!(option.id, requested_id);
        assert_eq!(option.id.venue.as_str(), "OPRA");
        assert!(
            provider
                .find(&InstrumentId::from("AAPL  270115P00155000.SMART"))
                .is_none()
        );

        let cached_contract = provider
            .instrument_id_to_ib_contract(&requested_id)
            .unwrap();
        assert_eq!(cached_contract.contract_id, 12_345);
        assert_eq!(cached_contract.security_type, SecurityType::Option);
        assert_eq!(cached_contract.exchange.as_str(), "SMART");

        let resolved_contract = provider
            .resolve_contract_for_instrument(requested_id)
            .unwrap();
        assert_eq!(resolved_contract, cached_contract);

        let cached_details = provider
            .instrument_id_to_ib_contract_details(&requested_id)
            .unwrap();
        assert_eq!(cached_details.contract.contract_id, 12_345);
        assert_eq!(
            cached_details.valid_exchanges,
            vec!["SMART".to_string(), "CBOE".to_string()]
        );
    }

    fn create_test_instrument_with_info(
        instrument_id: InstrumentId,
        info: Option<Params>,
    ) -> InstrumentAny {
        CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::from("EUR/USD"))
            .base_currency(Currency::from("EUR"))
            .quote_currency(Currency::from("USD"))
            .price_precision(4)
            .size_precision(0)
            .price_increment(Price::from("0.0001"))
            .size_increment(Quantity::from(1))
            .maybe_info(info)
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
            .into()
    }

    fn create_contract_info(contract: &Contract, price_magnifier: Option<i32>) -> Params {
        let mut info =
            IndexMap::from([(String::from("contract"), contract_to_json_value(contract))]);

        if let Some(price_magnifier) = price_magnifier {
            info.insert(
                String::from("priceMagnifier"),
                serde_json::Value::from(price_magnifier),
            );
        }

        Params::new(info)
    }

    const PUT_LEGS: [(i32, u32); 2] = [(12_345, 155), (12_346, 160)];

    fn put_symbol(strike: u32) -> String {
        format!("AAPL  270115P{:08}", strike * 1_000)
    }

    fn put_details(contract_id: i32, strike: u32) -> ibapi::contracts::ContractDetails {
        let mut details = opra_option_contract_details(Contract::default());
        details.contract.contract_id = contract_id;
        details.contract.strike = f64::from(strike);
        details.contract.local_symbol = put_symbol(strike);
        details
    }

    // Restores both puts on `venue` as the Nautilus cache does: with an explicit underlying and
    // their contract, but no contract details
    fn restore_put_legs(
        provider: &InteractiveBrokersInstrumentProvider,
        venue: &str,
    ) -> Vec<(InstrumentId, i32, u32)> {
        PUT_LEGS
            .iter()
            .map(|&(contract_id, strike)| {
                let details = put_details(contract_id, strike);
                let leg_id = provider
                    .instrument_id_from_contract(&details.contract, Venue::from(venue))
                    .unwrap();

                let InstrumentAny::OptionContract(mut option) =
                    provider.parse_contract_detail(&details, leg_id).unwrap()
                else {
                    panic!("expected OptionContract");
                };
                option.underlying_instrument_id = Some(InstrumentId::from("AAPL.XNAS"));
                option.info = Some(create_contract_info(&details.contract, Some(1)));
                assert_eq!(provider.add_cached_instruments([option.into()]), 1);
                (leg_id, contract_id, strike)
            })
            .collect()
    }

    // IB's contract details for the request at `index` after the handshake: one row per
    // contract ID and strike, made from the fixture's put, then their end
    fn put_details_exchange(index: u8, rows: &[(i32, u32)]) -> crate::stubs::IbExchange {
        let mut exchange = option_chain_exchanges().remove(2);
        let end = exchange.responses.pop().unwrap();
        let fixture_row = exchange.responses.pop().unwrap();
        exchange.responses = rows
            .iter()
            .map(|&(contract_id, strike)| {
                // The fixture's contract ID 12345 is a two-byte varint and its strike a double
                let mut frame = fixture_row.clone();
                assert_eq!(frame[16..19], [0x08, 0xb9, 0x60]);
                assert!((128..16_384).contains(&contract_id));
                frame[17] = u8::try_from(contract_id & 0x7f).unwrap() | 0x80;
                frame[18] = u8::try_from(contract_id >> 7).unwrap();
                assert_eq!(frame[60], 0x29);
                frame[61..69].copy_from_slice(&f64::from(strike).to_le_bytes());
                let offset = frame
                    .windows(21)
                    .position(|bytes| bytes == b"AAPL  270115P00155000")
                    .unwrap();
                frame[offset..offset + 21].copy_from_slice(put_symbol(strike).as_bytes());
                frame
            })
            .chain([end])
            .collect();

        // Each request takes the next request ID
        for frame in &mut exchange.responses {
            frame[9] = 0x80 + index;
        }

        exchange
    }

    fn put_details_replay(answers: &[Vec<(i32, u32)>]) -> Vec<crate::stubs::IbExchange> {
        let mut exchanges = option_chain_exchanges();
        exchanges.truncate(1);
        exchanges.extend(
            answers
                .iter()
                .zip(0..)
                .map(|(rows, index)| put_details_exchange(index, rows)),
        );
        exchanges
    }

    // Each leg's own row, in the order the spread build requests the legs
    fn put_spread_answers(
        spread_id: InstrumentId,
        legs: &[(InstrumentId, i32, u32)],
    ) -> Vec<Vec<(i32, u32)>> {
        parse_spread_instrument_id_to_legs(&spread_id)
            .unwrap()
            .iter()
            .map(|(leg_id, _)| {
                let (_, contract_id, strike) = legs.iter().find(|leg| leg.0 == *leg_id).unwrap();
                vec![(*contract_id, *strike)]
            })
            .collect()
    }

    fn put_spread_id(legs: &[(InstrumentId, i32, u32)]) -> InstrumentId {
        create_spread_instrument_id(&[(legs[0].0, 1), (legs[1].0, -1)]).unwrap()
    }

    #[rstest]
    #[case::same_owner(false, false)]
    #[case::legacy_conflict(true, false)]
    #[case::new_occ_conflict(true, true)]
    fn test_startup_resolves_bag_from_spread_definition_in_nautilus_cache(
        #[case] conflicting_alias: bool,
        #[case] qualified_by_id: bool,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let legs = restore_put_legs(&provider, "XCBO");
        let (long_leg, long_contract_id, long_strike) = legs[0];
        let (_, short_contract_id, short_strike) = legs[1];

        let owner = if conflicting_alias {
            InstrumentId::new(long_leg.symbol, Venue::from("OPRA"))
        } else {
            long_leg
        };

        if conflicting_alias {
            provider.insert_test_instrument(create_test_instrument(owner), long_contract_id, 1);
        }

        if qualified_by_id {
            mark_occ_listing_by_id(provider.instruments.get_mut(&long_leg).unwrap().value_mut());
        }

        let spread_id = put_spread_id(&legs);
        let contract = provider
            .create_bag_contract_from_legs(
                &[
                    (put_details(long_contract_id, long_strike), 1),
                    (put_details(short_contract_id, short_strike), -1),
                ],
                Some(spread_id),
                None,
            )
            .unwrap();

        let mut spread = nautilus_model::instruments::stubs::option_spread();
        spread.id = spread_id;
        spread.info = Some(create_contract_info(&contract, None));

        let mut cache = Cache::default();
        cache.add_instrument(spread.into()).unwrap();
        assert_eq!(provider.seed_from_cache(&cache), 0);
        let resolved = provider.spread_instrument_id_with_cached_definitions(&contract, &cache);

        if conflicting_alias {
            assert_eq!(
                resolved.unwrap_err().to_string(),
                format!(
                    "Cannot reconcile IB BAG {spread_id}: {long_leg} has contract ID {long_contract_id}, reported under {owner}",
                ),
            );
        } else {
            assert_eq!(resolved.unwrap(), spread_id);
        }

        assert!(provider.find(&spread_id).is_none());
        assert_eq!(
            provider.get_instrument_id_by_contract_id(long_contract_id),
            Some(owner)
        );
    }

    #[rstest]
    #[case::cached(false, Some(InstrumentId::from("AAPL.XNAS")))]
    #[case::forced(true, None)]
    #[tokio::test]
    async fn test_spread_build_keeps_cached_leg_definition(
        #[case] force_instrument_update: bool,
        #[case] expected_underlying: Option<InstrumentId>,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let legs = restore_put_legs(&provider, "XCBO");
        let spread_id = put_spread_id(&legs);
        let exchanges = put_details_replay(&put_spread_answers(spread_id, &legs));

        crate::stubs::with_ib_replay(exchanges, async |client| {
            let loaded = provider
                .fetch_spread_instrument(&client, spread_id, force_instrument_update, None)
                .await
                .unwrap();
            assert!(loaded);
        })
        .await;

        for (leg_id, contract_id, _) in legs {
            let InstrumentAny::OptionContract(option) = provider.find(&leg_id).unwrap() else {
                panic!("expected OptionContract");
            };

            assert_eq!(option.underlying_instrument_id, expected_underlying);
            assert_eq!(
                provider
                    .instrument_id_to_ib_contract_details(&leg_id)
                    .unwrap()
                    .contract
                    .contract_id,
                contract_id
            );
        }
    }

    // A leg restored without details while another listing of its contract holds the contract ID
    #[rstest]
    #[case::opra_leg_alias_holds("OPRA", "XCBO", false, true, true)]
    #[case::alias_leg_opra_holds("XCBO", "OPRA", false, true, true)]
    #[case::forced_alias_leg_opra_holds("XCBO", "OPRA", true, true, false)]
    #[case::alias_leg_without_contract_opra_holds("XCBO", "OPRA", false, false, false)]
    #[tokio::test]
    async fn test_restored_leg_details_keep_the_contract_id_mapping(
        #[case] leg_venue: &str,
        #[case] owner_venue: &str,
        #[case] force_instrument_update: bool,
        #[case] leg_holds_contract: bool,
        #[case] position_covered: bool,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let legs = restore_put_legs(&provider, leg_venue);
        let (leg_id, contract_id, _) = legs[0];
        let owner_id = InstrumentId::new(leg_id.symbol, Venue::from(owner_venue));
        provider.insert_test_instrument(create_test_instrument(owner_id), contract_id, 1);
        if !leg_holds_contract {
            provider.contracts.remove(&leg_id);
        }

        let spread_id = put_spread_id(&legs);
        let exchanges = put_details_replay(&put_spread_answers(spread_id, &legs));
        crate::stubs::with_ib_replay(exchanges, async |client| {
            let loaded = provider
                .fetch_spread_instrument(&client, spread_id, force_instrument_update, None)
                .await
                .unwrap();
            assert!(loaded);
        })
        .await;

        assert_eq!(
            provider.has_position_report_coverage(leg_id),
            position_covered
        );
        assert_eq!(
            provider.get_instrument_id_by_contract_id(contract_id),
            Some(owner_id)
        );
        assert_eq!(
            provider
                .instrument_id_to_ib_contract_details(&leg_id)
                .unwrap()
                .contract
                .contract_id,
            contract_id
        );
    }

    #[rstest]
    #[case::alias_after_opra(&["OPRA", "XCBO"], &["OPRA"], "OPRA")]
    #[case::smart_after_opra(&["OPRA", "SMART"], &["OPRA"], "OPRA")]
    #[case::opra_after_alias(&["XCBO", "OPRA"], &["XCBO", "OPRA"], "XCBO")]
    #[case::alias_alone(&["XCBO"], &["XCBO"], "XCBO")]
    #[tokio::test]
    async fn test_occ_option_listing_request_takes_only_an_unheld_contract_id(
        #[case] venues: &[&str],
        #[case] loaded_venues: &[&str],
        #[case] reported_venue: &str,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let symbol = Symbol::from("AAPL  270115P00155000");
        let exchanges = put_details_replay(&vec![vec![PUT_LEGS[0]]; venues.len()]);
        crate::stubs::with_ib_replay(exchanges, async |client| {
            for venue in venues {
                let listing_id = InstrumentId::new(symbol, Venue::from(*venue));
                let result = provider
                    .fetch_contract_details(&client, listing_id, false, None)
                    .await;

                if loaded_venues.contains(venue) {
                    result.unwrap();
                } else {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        format!(
                            "IB contract ID 12345 is held by {}, so {listing_id} is not loaded",
                            InstrumentId::new(symbol, Venue::from(venues[0]))
                        )
                    );
                }
            }
        })
        .await;

        for venue in venues {
            let listing_id = InstrumentId::new(symbol, Venue::from(*venue));
            let listing = provider.find(&listing_id);
            assert_eq!(
                listing.is_some(),
                loaded_venues.contains(venue),
                "{listing_id}"
            );

            if let Some(listing) = listing {
                assert_eq!(
                    listing
                        .info()
                        .and_then(|info| info.get_bool(OCC_LISTING_BY_ID)),
                    (*venue != "OPRA").then_some(true),
                );
            }
        }

        assert_eq!(
            provider.get_instrument_id_by_contract_id(12_345),
            Some(InstrumentId::new(symbol, Venue::from(reported_venue)))
        );
    }

    // The race leaves the first owner in place, including when the ID lookup wins
    #[rstest]
    fn test_occ_option_listing_racing_an_opra_load_preserves_the_first_owner() {
        let details = opra_option_contract_details(Contract::default());
        let opra_id = InstrumentId::from("AAPL  270115P00155000.OPRA");
        let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");

        for _ in 0..1_000 {
            let provider = InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap();
            let barrier = std::sync::Barrier::new(2);

            let alias_loaded = std::thread::scope(|scope| {
                let alias = scope.spawn(|| {
                    let mut load = ContractSpecLoad::default();
                    barrier.wait();
                    provider
                        .cache_occ_listing(
                            alias_id,
                            std::slice::from_ref(&details),
                            false,
                            &mut load,
                        )
                        .is_ok()
                });

                barrier.wait();
                provider
                    .process_contract_detail(&details, Some(opra_id.venue), false)
                    .unwrap();
                alias.join().unwrap()
            });

            assert_eq!(
                provider.get_instrument_id_by_contract_id(12_345),
                Some(if alias_loaded { alias_id } else { opra_id }),
            );
            assert_eq!(provider.find(&alias_id).is_some(), alias_loaded);
        }
    }

    #[rstest]
    #[case::other_contract_only(vec![(12_346, 160)])]
    #[case::other_contract_beside_requested(vec![(12_345, 155), (12_346, 160)])]
    #[case::requested_option_under_two_contract_ids(vec![(12_345, 155), (12_346, 155)])]
    #[tokio::test]
    async fn test_occ_option_listing_request_answered_for_another_contract_fails(
        #[case] rows: Vec<(i32, u32)>,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");

        let error = crate::stubs::with_ib_replay(put_details_replay(&[rows]), async |client| {
            provider
                .fetch_contract_details(&client, alias_id, false, None)
                .await
                .unwrap_err()
        })
        .await;

        assert_eq!(
            error.to_string(),
            format!("IB returned contract details not matching {alias_id}")
        );
        assert_eq!(provider.count(), 0);
        assert_eq!(provider.get_instrument_id_by_contract_id(12_345), None);
        assert_eq!(provider.get_instrument_id_by_contract_id(12_346), None);
    }

    #[tokio::test]
    async fn test_occ_option_listing_request_refuses_incomplete_qualification() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");
        let mut exchanges = put_details_replay(&[vec![(12_345, 155)]]);
        exchanges[1].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());

        let error = crate::stubs::with_ib_replay(exchanges, async |client| {
            provider
                .load_instrument_with_failures(
                    &client,
                    alias_id,
                    None,
                    Some(HashMap::from([(
                        "exchange".to_string(),
                        "CBOE".to_string(),
                    )])),
                )
                .await
                .unwrap_err()
        })
        .await;

        assert_eq!(
            error.to_string(),
            format!("Failed to fetch contract details for {alias_id} on CBOE"),
        );
        assert!(provider.find(&alias_id).is_none());
        assert_eq!(provider.get_instrument_id_by_contract_id(12_345), None);
    }

    #[tokio::test]
    async fn test_spread_build_refuses_held_leg_answered_with_another_contract() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let legs = restore_put_legs(&provider, "XCBO");
        let spread_id = put_spread_id(&legs);
        let mut answers = put_spread_answers(spread_id, &legs);

        // IB answers the last leg requested with another contract ID
        let last_leg_id = parse_spread_instrument_id_to_legs(&spread_id).unwrap()[1].0;
        let held_contract_id = answers[1][0].0;
        answers[1][0].0 = 16_000;

        let error = crate::stubs::with_ib_replay(put_details_replay(&answers), async |client| {
            provider
                .fetch_spread_instrument(&client, spread_id, false, None)
                .await
                .unwrap_err()
        })
        .await;

        assert_eq!(
            format!("{error:#}"),
            format!(
                "Failed to load leg instrument: {last_leg_id}: IB answered {last_leg_id} with contract ID 16000, not its held contract ID {held_contract_id}"
            )
        );
        assert!(provider.find(&spread_id).is_none());
        assert!(
            provider
                .instrument_id_to_ib_contract_details(&last_leg_id)
                .is_none()
        );
        assert_eq!(provider.get_instrument_id_by_contract_id(16_000), None);
    }

    #[tokio::test]
    async fn test_held_spread_leg_requests_its_qualified_eurex_contract() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let leg_id = InstrumentId::from("C OESX 20270219 4775.EUREX");
        let contract = parse_contract_from_json(&serde_json::json!({
            "conId": 9001, "symbol": "ESTX50", "secType": "OPT",
            "lastTradeDateOrContractMonth": "20270219", "strike": 4775.0, "right": "C",
            "multiplier": "10", "exchange": "EUREX", "currency": "EUR",
            "localSymbol": "C OESX 20270219 4775", "tradingClass": "OESX",
        }))
        .unwrap();
        let cached = create_test_instrument_with_info(
            leg_id,
            Some(create_contract_info(&contract, Some(1))),
        );
        assert_eq!(provider.add_cached_instruments([cached]), 1);

        let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
            "../../test_data/eurex_option_refresh_responses.json"
        ))
        .unwrap();
        crate::stubs::check_ib_request_bodies(&mut exchanges, "eurex_option_refresh");

        let load = crate::stubs::with_ib_replay(exchanges, async |client| {
            let options = LoadOptions::default();
            let held = provider.held_leg_contract(leg_id, options).unwrap();
            let mut load = ContractSpecLoad::default();
            provider
                .fetch_held_leg_details(&client, leg_id, held, options, None, &mut load)
                .await
                .unwrap();
            load
        })
        .await;

        assert_eq!(load.instrument_ids, [leg_id]);
        assert!(load.failures.is_empty());
        let details = provider
            .instrument_id_to_ib_contract_details(&leg_id)
            .unwrap();
        assert_eq!(details.contract.contract_id, 9001);
        assert_eq!(details.min_tick, 0.5);
        assert_eq!(
            provider.get_instrument_id_by_contract_id(9001),
            Some(leg_id)
        );
        assert_eq!(provider.get_instrument_id_by_contract_id(9002), None);
    }

    #[tokio::test]
    async fn test_spread_builds_sharing_a_deadline_stop_waiting_for_held_leg_details() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let legs = restore_put_legs(&provider, "XCBO");

        let spreads = [
            create_spread_instrument_id(&[(legs[0].0, 1), (legs[1].0, -1)]).unwrap(),
            create_spread_instrument_id(&[(legs[0].0, -1), (legs[1].0, 1)]).unwrap(),
        ];

        // IB receives the first request and leaves it open
        let mut exchanges = put_details_replay(&[Vec::new()]);
        exchanges[1].responses.clear();
        crate::stubs::with_ib_replay(exchanges, async |client| {
            tokio::time::pause();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let mut first_timeout = None;

            for spread_id in spreads {
                let first_leg_id = parse_spread_instrument_id_to_legs(&spread_id).unwrap()[0].0;
                let error = provider
                    .fetch_spread_instrument_within(&client, spread_id, false, None, deadline)
                    .await
                    .unwrap_err();

                assert_eq!(
                    format!("{error:#}"),
                    format!(
                        "Failed to load leg instrument: {first_leg_id}: Timed out loading contract details of a leg held without them"
                    )
                );
                assert!(provider.find(&spread_id).is_none());

                let timed_out_at = tokio::time::Instant::now();

                if let Some(first_timeout) = first_timeout {
                    assert_eq!(timed_out_at, first_timeout);
                } else {
                    first_timeout = Some(timed_out_at);
                }
            }
        })
        .await;
    }

    // An instrument as a data client publishes it or the Nautilus cache holds it, with its contract
    fn received_instrument(instrument_id: InstrumentId, qualified_by_id: bool) -> InstrumentAny {
        let contract = opra_option_contract_details(Contract::default()).contract;
        let info = create_contract_info(&contract, Some(1));
        let mut info = (*info).clone();
        if qualified_by_id {
            info.insert(OCC_LISTING_BY_ID.to_string(), serde_json::Value::Bool(true));
        }

        create_test_instrument_with_info(instrument_id, Some(Params::new(info)))
    }

    // `owner` is how the OPRA listing came to hold the contract ID, if it does
    #[rstest]
    #[case::published_while_loaded(true, Some(true))]
    #[case::seeded_while_loaded(false, Some(true))]
    #[case::published_while_seeded(true, Some(false))]
    #[case::published_unheld(true, None)]
    fn test_received_occ_listing_takes_only_an_unheld_contract_id(
        #[case] published: bool,
        #[case] owner: Option<bool>,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let details = opra_option_contract_details(Contract::default());
        let opra_id = InstrumentId::from("AAPL  270115P00155000.OPRA");
        let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");

        match owner {
            Some(true) => {
                provider
                    .process_contract_detail(&details, Some(opra_id.venue), false)
                    .unwrap();
            }
            Some(false) => {
                provider.add_cached_instruments([received_instrument(opra_id, false)]);
            }
            None => {}
        }

        let alias = received_instrument(alias_id, true);
        if published {
            provider.update_cached_instrument(alias);
        } else {
            provider.add_cached_instruments([alias]);
        }

        assert!(provider.find(&alias_id).is_some());
        assert_eq!(
            provider.get_instrument_id_by_contract_id(12_345),
            Some(if owner.is_some() { opra_id } else { alias_id })
        );
    }

    #[rstest]
    fn test_occ_listing_seed_preserves_provenance_and_the_cached_definition() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let details = opra_option_contract_details(Contract::default());
        let alias_id = InstrumentId::from("AAPL  270115P00155000.XCBO");
        let owner_id = InstrumentId::new(alias_id.symbol, Venue::from("OPRA"));
        for id in [alias_id, owner_id] {
            provider
                .process_contract_detail(&details, Some(id.venue), false)
                .unwrap();
        }

        let InstrumentAny::OptionContract(mut alias) = provider.find(&alias_id).unwrap() else {
            panic!("expected option contract");
        };

        alias.underlying_instrument_id = Some(InstrumentId::from("AAPL.XNAS"));
        let mut incoming = InstrumentAny::from(alias);
        mark_occ_listing_by_id(&mut incoming);
        assert_eq!(provider.add_cached_instruments([incoming]), 0);

        let cached = provider.find(&alias_id).unwrap();
        assert!(is_occ_listing_loaded_by_id(&cached));

        let InstrumentAny::OptionContract(cached) = cached else {
            panic!("expected option contract");
        };

        assert_eq!(cached.underlying_instrument_id, None);
        assert_eq!(
            provider.get_instrument_id_by_contract_id(12_345),
            Some(owner_id)
        );
    }

    // Develop's latest write, for a received instrument that is not an OCC listing outside OPRA
    #[rstest]
    #[case::stock_listing("AAPL.NASDAQ", "AAPL.XNAS")]
    #[case::opra_after_occ_listing("AAPL  270115P00155000.XCBO", "AAPL  270115P00155000.OPRA")]
    #[case::occ_chain_listing("AAPL  270115P00155000.OPRA", "AAPL  270115P00155000.XCBO")]
    fn test_received_instrument_takes_the_contract_id_as_the_latest_write(
        #[case] earlier: &str,
        #[case] later: &str,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let (earlier, later) = (InstrumentId::from(earlier), InstrumentId::from(later));
        provider.add_cached_instruments([received_instrument(earlier, false)]);

        provider.update_cached_instrument(received_instrument(later, false));

        assert!(provider.find(&earlier).is_some());
        assert_eq!(
            provider.get_instrument_id_by_contract_id(12_345),
            Some(later)
        );
    }

    #[tokio::test]
    async fn test_initialize_loads_all_configured_inputs_once() {
        let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

        let contract_spec = Contract {
            security_type: SecurityType::Stock,
            symbol: ibapi::contracts::Symbol::from("MSFT"),
            exchange: Exchange::from("NASDAQ"),
            ..Default::default()
        };

        let config = InteractiveBrokersInstrumentProviderConfig {
            load_ids: [instrument_id].into_iter().collect(),
            load_contracts: vec![ConfiguredContract::from(contract_spec)],
            ..Default::default()
        };

        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let loader = TestStartupLoader::new(true, true);

        let loaded_ids = provider.initialize_with_loader(&loader).await.unwrap();
        let second_result = provider.initialize_with_loader(&loader).await.unwrap();

        assert_eq!(
            loaded_ids,
            vec![
                instrument_id,
                InstrumentId::new(Symbol::from("MSFT"), Venue::from("NASDAQ")),
            ]
        );
        assert!(second_result.is_empty());
        assert_eq!(loader.id_calls.load(Ordering::SeqCst), 1);
        assert_eq!(loader.contract_calls.load(Ordering::SeqCst), 1);
        assert!(*provider.startup_initialized.lock().await);
    }

    #[tokio::test]
    async fn test_initialize_fails_closed_and_retries_unresolved_input() {
        let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

        let contract_spec = Contract {
            security_type: SecurityType::Stock,
            symbol: ibapi::contracts::Symbol::from("MSFT"),
            exchange: Exchange::from("NASDAQ"),
            ..Default::default()
        };

        let config = InteractiveBrokersInstrumentProviderConfig {
            load_ids: [instrument_id].into_iter().collect(),
            load_contracts: vec![ConfiguredContract::from(contract_spec)],
            ..Default::default()
        };

        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let loader = TestStartupLoader::new(true, false);

        let error = provider.initialize_with_loader(&loader).await.unwrap_err();

        assert!(error.to_string().contains("contract at index 0"));
        assert!(!*provider.startup_initialized.lock().await);

        loader.resolve_contracts.store(true, Ordering::SeqCst);
        provider.initialize_with_loader(&loader).await.unwrap();

        assert_eq!(loader.id_calls.load(Ordering::SeqCst), 2);
        assert_eq!(loader.contract_calls.load(Ordering::SeqCst), 2);
        assert!(*provider.startup_initialized.lock().await);
    }

    #[tokio::test]
    async fn test_initialize_preserves_load_error_and_allows_retry() {
        let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

        let config = InteractiveBrokersInstrumentProviderConfig {
            load_ids: [instrument_id].into_iter().collect(),
            ..Default::default()
        };

        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let loader = TestStartupLoader::new(true, true);
        loader.fail_next_id.store(true, Ordering::SeqCst);

        let error = provider.initialize_with_loader(&loader).await.unwrap_err();

        let error_chain = format!("{error:#}");
        assert!(error_chain.contains("Failed to load configured IB instrument ID AAPL.NASDAQ"));
        assert!(error_chain.contains("Socket disconnected"));
        assert!(!*provider.startup_initialized.lock().await);

        provider.initialize_with_loader(&loader).await.unwrap();

        assert_eq!(loader.id_calls.load(Ordering::SeqCst), 2);
        assert!(*provider.startup_initialized.lock().await);
    }

    #[tokio::test]
    async fn test_initialize_serializes_concurrent_calls() {
        let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

        let config = InteractiveBrokersInstrumentProviderConfig {
            load_ids: [instrument_id].into_iter().collect(),
            ..Default::default()
        };

        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let mut loader = TestStartupLoader::new(true, true);
        loader.yield_on_load = true;

        let (first, second) = tokio::join!(
            provider.initialize_with_loader(&loader),
            provider.initialize_with_loader(&loader),
        );

        assert_eq!(first.unwrap().len() + second.unwrap().len(), 1);
        assert_eq!(loader.id_calls.load(Ordering::SeqCst), 1);
        assert!(*provider.startup_initialized.lock().await);
    }

    #[tokio::test]
    async fn test_save_cache() {
        let (provider, _temp_dir) = create_test_provider_with_cache();
        let cache_path = provider.config.cache_path.as_ref().unwrap().clone();

        // Add some test instruments
        let instrument_id1 = InstrumentId::new(Symbol::from("EUR/USD"), Venue::from("IDEALPRO"));
        let instrument_id2 = InstrumentId::new(Symbol::from("GBP/USD"), Venue::from("IDEALPRO"));

        let instrument1 = create_test_instrument(instrument_id1);
        let instrument2 = create_test_instrument(instrument_id2);

        provider.instruments.insert(instrument_id1, instrument1);
        provider.instruments.insert(instrument_id2, instrument2);
        provider
            .contract_id_to_instrument_id
            .insert(100, instrument_id1);
        provider
            .contract_id_to_instrument_id
            .insert(200, instrument_id2);
        provider.price_magnifiers.insert(instrument_id1, 1);
        provider.price_magnifiers.insert(instrument_id2, 1);

        // Save cache
        let result = provider.save_cache(&cache_path).await;
        assert!(result.is_ok(), "save_cache should succeed");

        // Verify file exists
        assert!(Path::new(&cache_path).exists(), "Cache file should exist");

        // Verify file contains JSON
        let contents = fs::read_to_string(&cache_path).unwrap();
        assert!(
            contents.contains("EUR/USD"),
            "Cache should contain instrument data"
        );
        assert!(
            contents.contains("cache_timestamp"),
            "Cache should contain timestamp"
        );
    }

    #[tokio::test]
    async fn test_load_cache_valid() {
        let (provider, _temp_dir) = create_test_provider_with_cache();
        let cache_path = provider.config.cache_path.as_ref().unwrap().clone();

        // First save a cache
        let instrument_id = InstrumentId::new(Symbol::from("EUR/USD"), Venue::from("IDEALPRO"));
        let instrument = create_test_instrument(instrument_id);

        provider
            .instruments
            .insert(instrument_id, instrument.clone());
        provider
            .contract_id_to_instrument_id
            .insert(100, instrument_id);
        provider.price_magnifiers.insert(instrument_id, 1);

        provider.save_cache(&cache_path).await.unwrap();

        // Create a new provider and load the cache
        let new_config = InteractiveBrokersInstrumentProviderConfig::builder()
            .cache_path(cache_path.clone())
            .cache_validity_days(7_u32)
            .build();

        let new_provider = InteractiveBrokersInstrumentProvider::new(new_config).unwrap();

        let result = new_provider.load_cache(&cache_path).await;
        assert!(result.is_ok(), "load_cache should succeed");
        assert!(
            result.unwrap(),
            "load_cache should return true for valid cache"
        );

        // Verify instrument was loaded
        assert!(
            new_provider.find(&instrument_id).is_some(),
            "Instrument should be loaded from cache"
        );
        assert_eq!(new_provider.count(), 1, "Provider should have 1 instrument");
    }

    #[tokio::test]
    async fn test_load_cache_reads_chrono_timestamp() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::builder()
                .cache_validity_days(7_u32)
                .build(),
        )
        .unwrap();
        let cache_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/test_data/instrument_cache_chrono.json"
        );

        let loaded = provider.load_cache(cache_path).await.unwrap();

        assert!(loaded);
        assert_eq!(provider.count(), 0);
    }

    #[tokio::test]
    async fn test_load_cache_restores_contract_details() {
        let (provider, _temp_dir) = create_test_provider_with_cache();
        let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
        let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("XNAS"));
        let instrument = create_test_instrument(instrument_id);

        let contract = Contract {
            contract_id: 265_598,
            symbol: ibapi::contracts::Symbol::from("AAPL"),
            security_type: SecurityType::Stock,
            exchange: Exchange::from("SMART"),
            primary_exchange: Exchange::from("NASDAQ"),
            currency: ibapi::contracts::Currency::from("USD"),
            ..Default::default()
        };

        let details = ibapi::contracts::ContractDetails {
            contract: contract.clone(),
            price_magnifier: 1,
            ..Default::default()
        };

        provider.cache_instrument(
            instrument_id,
            instrument,
            Some(details),
            Some(contract),
            Some(1),
            false,
        );
        provider.save_cache(&cache_path).await.unwrap();

        let new_provider =
            InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();

        assert!(new_provider.load_cache(&cache_path).await.unwrap());
        assert_eq!(
            new_provider
                .resolve_contract_for_instrument(instrument_id)
                .unwrap()
                .contract_id,
            265_598
        );
        assert_eq!(
            new_provider
                .instrument_id_to_ib_contract_details(&instrument_id)
                .unwrap()
                .contract
                .contract_id,
            265_598
        );
    }

    #[rstest]
    fn test_filter_sec_types_uses_typed_ib_codes() {
        let config = InteractiveBrokersInstrumentProviderConfig {
            filter_sec_types: [IbSecurityType::Option].into_iter().collect(),
            ..Default::default()
        };

        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();

        assert!(provider.is_filtered_sec_type(&SecurityType::Option.to_string()));
        assert!(!provider.is_filtered_sec_type(&SecurityType::Stock.to_string()));
    }

    #[rstest]
    fn test_add_cached_instruments_only_seeds_ib_contracts() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let ib_instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("XNAS"));
        let non_ib_instrument_id =
            InstrumentId::new(Symbol::from("BTCUSDT"), Venue::from("BINANCE"));

        let contract = Contract {
            contract_id: 265_598,
            symbol: ibapi::contracts::Symbol::from("AAPL"),
            security_type: SecurityType::Stock,
            exchange: Exchange::from("SMART"),
            primary_exchange: Exchange::from("NASDAQ"),
            currency: ibapi::contracts::Currency::from("USD"),
            ..Default::default()
        };

        let ib_instrument = create_test_instrument_with_info(
            ib_instrument_id,
            Some(create_contract_info(&contract, Some(100))),
        );
        let non_ib_instrument = create_test_instrument(non_ib_instrument_id);

        let count = provider.add_cached_instruments([ib_instrument, non_ib_instrument]);

        assert_eq!(count, 1);
        assert_eq!(provider.count(), 1);
        assert!(provider.find(&ib_instrument_id).is_some());
        assert!(provider.find(&non_ib_instrument_id).is_none());
        assert_eq!(
            provider
                .resolve_contract_for_instrument(ib_instrument_id)
                .unwrap()
                .contract_id,
            265_598
        );
        assert_eq!(provider.get_price_magnifier(&ib_instrument_id), 100);
    }

    fn create_future_contract_with_expiry_time() -> Contract {
        Contract {
            contract_id: 515_416_632,
            symbol: ibapi::contracts::Symbol::from("ES"),
            security_type: SecurityType::Future,
            exchange: Exchange::from("CME"),
            currency: ibapi::contracts::Currency::from("USD"),
            local_symbol: String::from("ESZ6"),
            last_trade_date_or_contract_month: String::from("20261218 08:30:00 US/Central"),
            ..Default::default()
        }
    }

    #[rstest]
    fn test_add_cached_instruments_cuts_stored_expiry_to_date() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = InstrumentId::new(Symbol::from("ESZ6"), Venue::from("CME"));
        let contract = create_future_contract_with_expiry_time();
        let instrument = create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, Some(1))),
        );

        assert_eq!(provider.add_cached_instruments([instrument]), 1);
        assert_eq!(
            provider
                .resolve_contract_for_instrument(instrument_id)
                .unwrap()
                .last_trade_date_or_contract_month,
            "20261218"
        );
    }

    #[rstest]
    #[case::instrument_info(false, false)]
    #[case::contract(true, false)]
    #[case::contract_details(true, true)]
    #[tokio::test]
    async fn test_load_cache_cuts_cached_expiry_to_date(
        #[case] with_contract: bool,
        #[case] with_details: bool,
    ) {
        let (provider, _temp_dir) = create_test_provider_with_cache();
        let cache_path = provider.config.cache_path.as_ref().unwrap().clone();
        let instrument_id = InstrumentId::new(Symbol::from("ESZ6"), Venue::from("CME"));
        let contract = create_future_contract_with_expiry_time();
        let instrument = create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, Some(1))),
        );
        let details = ibapi::contracts::ContractDetails {
            contract: contract.clone(),
            price_magnifier: 1,
            time_zone_id: String::from("US/Central"),
            ..Default::default()
        };

        provider.cache_instrument(
            instrument_id,
            instrument,
            with_details.then_some(details),
            with_contract.then_some(contract),
            Some(1),
            false,
        );
        provider.save_cache(&cache_path).await.unwrap();

        let new_provider =
            InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();

        assert!(new_provider.load_cache(&cache_path).await.unwrap());
        assert_eq!(
            new_provider
                .resolve_contract_for_instrument(instrument_id)
                .unwrap()
                .last_trade_date_or_contract_month,
            "20261218"
        );

        if with_details {
            let details = new_provider
                .instrument_id_to_ib_contract_details(&instrument_id)
                .unwrap();
            assert_eq!(
                details.contract.last_trade_date_or_contract_month,
                "20261218"
            );
            assert_eq!(details.last_trade_time, "08:30:00 US/Central");
        }
    }

    #[tokio::test]
    async fn test_load_cache_missing_file() {
        let (provider, _temp_dir) = create_test_provider_with_cache();
        let cache_path = "/nonexistent/path/cache.json";

        let result = provider.load_cache(cache_path).await;
        assert!(
            result.is_ok(),
            "load_cache should not error on missing file"
        );
        assert!(
            !result.unwrap(),
            "load_cache should return false for missing file"
        );
    }

    #[tokio::test]
    async fn test_load_cache_expired() {
        let (provider, _temp_dir) = create_test_provider_with_cache();
        let cache_path = provider.config.cache_path.as_ref().unwrap().clone();

        // Create an expired cache manually
        let old_timestamp = Timestamp::now() - jiff::SignedDuration::from_hours(24 * (10));

        let expired_cache = InstrumentCache {
            cache_timestamp: old_timestamp,
            contract_id_to_instrument_id: vec![],
            price_magnifiers: vec![],
            contracts: vec![],
            contract_details: vec![],
            instruments: vec![],
        };

        let json = serde_json::to_string_pretty(&expired_cache).unwrap();
        fs::write(&cache_path, json).unwrap();

        // Try to load with validity_days = 7
        let result = provider.load_cache(&cache_path).await;
        assert!(
            result.is_ok(),
            "load_cache should not error on expired cache"
        );
        assert!(
            !result.unwrap(),
            "load_cache should return false for expired cache"
        );
    }
    #[rstest]
    fn restored_cache_seeds_provider_with_price_magnifier() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut cache = Cache::default();
        assert_eq!(provider.seed_from_cache(&cache), 0);
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");

        let contract = Contract {
            contract_id: 265_598,
            symbol: ibapi::contracts::Symbol::from("AAPL"),
            security_type: SecurityType::Stock,
            exchange: Exchange::from("SMART"),
            currency: ibapi::contracts::Currency::from("USD"),
            ..Default::default()
        };

        let instrument = create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, Some(100))),
        );
        cache.add_instrument(instrument.clone()).unwrap();
        let seeded = provider.seed_from_cache(&cache);
        assert_eq!(seeded, 1);
        assert_eq!(provider.find(&instrument_id), Some(instrument));
        assert_eq!(provider.get_price_magnifier(&instrument_id), 100);
        assert_eq!(
            provider
                .resolve_contract_for_instrument(instrument_id)
                .unwrap(),
            contract
        );
    }

    #[rstest]
    #[case(None)]
    #[case(Some(-1))]
    fn cached_instrument_without_valid_magnifier_requires_qualification(
        #[case] magnifier: Option<i32>,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");

        let contract = Contract {
            contract_id: 265_598,
            ..Default::default()
        };

        let instrument = create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, magnifier)),
        );
        assert_eq!(provider.add_cached_instruments([instrument]), 0);
        assert_eq!(provider.find(&instrument_id), None);
    }

    #[rstest]
    fn price_magnifier_is_none_until_contract_metadata_is_loaded() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = InstrumentId::from("ZCZ6.CBOT");
        provider
            .instruments
            .insert(instrument_id, create_test_instrument(instrument_id));

        assert_eq!(provider.price_magnifier(&instrument_id), None);
        assert_eq!(provider.get_price_magnifier(&instrument_id), 1);

        let details = ibapi::contracts::ContractDetails {
            price_magnifier: 100,
            ..Default::default()
        };
        provider.contract_details.insert(instrument_id, details);

        assert_eq!(provider.price_magnifier(&instrument_id), Some(100));
        assert_eq!(provider.get_price_magnifier(&instrument_id), 100);
    }

    #[rstest]
    fn instrument_cached_after_seeding_supplies_its_price_magnifier() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut cache = Cache::default();
        let instrument_id = InstrumentId::from("ZCZ6.CBOT");
        assert_eq!(provider.seed_from_cache(&cache), 0);
        assert_eq!(
            provider.seed_price_magnifier_from_cache(&cache, &instrument_id),
            None
        );

        let contract = Contract {
            contract_id: 815_824_252,
            symbol: ibapi::contracts::Symbol::from("ZC"),
            security_type: SecurityType::Future,
            exchange: Exchange::from("CBOT"),
            currency: ibapi::contracts::Currency::from("USD"),
            ..Default::default()
        };
        let instrument = create_test_instrument_with_info(
            instrument_id,
            Some(create_contract_info(&contract, Some(100))),
        );
        cache.add_instrument(instrument).unwrap();

        assert_eq!(
            provider.seed_price_magnifier_from_cache(&cache, &instrument_id),
            Some(100)
        );
        assert_eq!(
            provider
                .resolve_contract_for_instrument(instrument_id)
                .unwrap(),
            contract
        );
    }

    #[tokio::test]
    async fn ensure_price_magnifier_skips_the_request_when_the_magnifier_is_known() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = InstrumentId::from("ZCZ6.CBOT");
        provider.price_magnifiers.insert(instrument_id, 100);
        let requests = AtomicUsize::new(0);

        let magnifier = provider
            .ensure_price_magnifier_with(instrument_id, Duration::from_secs(5), || async {
                requests.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap();

        assert_eq!(magnifier, 100);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ensure_price_magnifier_takes_it_from_requested_contract_details() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = InstrumentId::from("ZCZ6.CBOT");

        let magnifier = provider
            .ensure_price_magnifier_with(instrument_id, Duration::from_secs(5), || async {
                let details = ibapi::contracts::ContractDetails {
                    price_magnifier: 100,
                    ..Default::default()
                };
                provider.contract_details.insert(instrument_id, details);
                Ok(())
            })
            .await
            .unwrap();

        assert_eq!(magnifier, 100);
    }

    #[rstest]
    #[case::no_details(false, "IB price magnifier for ZCZ6.CBOT is unknown")]
    #[case::request_failed(true, "Failed to load IB contract details for ZCZ6.CBOT")]
    #[tokio::test]
    async fn ensure_price_magnifier_fails_when_ib_supplies_none(
        #[case] request_fails: bool,
        #[case] expected: &str,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = InstrumentId::from("ZCZ6.CBOT");

        let error = provider
            .ensure_price_magnifier_with(instrument_id, Duration::from_secs(5), || async {
                if request_fails {
                    anyhow::bail!("Socket disconnected");
                }
                Ok(())
            })
            .await
            .unwrap_err();

        assert!(format!("{error:#}").starts_with(expected), "{error:#}");
        assert_eq!(provider.price_magnifier(&instrument_id), None);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn ensure_price_magnifier_times_out_when_the_request_never_completes() {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = InstrumentId::from("ZCZ6.CBOT");
        let timeout = Duration::from_secs(5);
        let start = tokio::time::Instant::now();

        let error = provider
            .ensure_price_magnifier_with(instrument_id, timeout, std::future::pending)
            .await
            .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "Timed out after 5s loading IB contract details for ZCZ6.CBOT"
        );
        assert_eq!(tokio::time::Instant::now() - start, timeout);
        assert_eq!(provider.price_magnifier(&instrument_id), None);
    }

    #[rstest]
    fn test_provider_rejects_duplicate_contracts_before_loading() {
        let config = serde_json::from_value(serde_json::json!({
            "load_contracts": [{"conId": 265_598}, {"conId": 265_598}]
        }))
        .unwrap();
        let error = InteractiveBrokersInstrumentProvider::new(config).unwrap_err();

        assert_eq!(error, ConfigError::duplicate("load_contracts", None));
    }
}
