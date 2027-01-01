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

#[cfg(test)]
mod tests;

use ibapi::{WireTime, contracts::Expiry};
use nautilus_core::UnixNanos;

use super::{contracts::is_occ_listing_loaded_by_id, *};
use crate::providers::parse::spread_dates;

/// Format of the instrument cache, raised when the serialized form of its ibapi types or the
/// instruments it holds change. Version 6 keeps fixed price increments. Version 5 holds the
/// ibapi 6.0 form of contracts and contract details, such as a numeric strike and multiplier. Version 4 names instruments by MIC venue
/// by default, where
/// earlier versions name them by IB exchange, such as `AAPL.NASDAQ`. Version 3 names no
/// instrument on SMART, which earlier versions
/// can hold, such as `AAPL.SMART`; version 2 holds market rules and instruments priced on them;
/// version 1 holds ibapi enums in their wire form; a cache without a version holds them by
/// variant name, which loads `SecurityType` as `Other` and fails on closed enums.
const INSTRUMENT_CACHE_VERSION: u32 = 6;

/// Cache structure for persistent instrument caching.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstrumentCache {
    /// Cache format version, see [`INSTRUMENT_CACHE_VERSION`].
    #[serde(default)]
    version: u32,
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
    contract_details: Vec<(String, CachedContractDetails)>,
    /// Instruments serialized as JSON strings (since `InstrumentAny` is serializable).
    instruments: Vec<(String, String)>, // (instrument_id, json)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedContractDetails {
    #[serde(flatten)]
    details: ibapi::contracts::ContractDetails,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_trade_time_zone: Option<String>,
}

impl CachedContractDetails {
    fn last_trade(&self) -> Option<WireTime> {
        let zone = self.last_trade_time_zone.as_ref()?;
        let local = self.details.last_trade_date_time().ok()??;
        Some(if zone == "UTC" {
            WireTime::Utc(local.assume_utc())
        } else {
            WireTime::Zoned {
                local,
                zone: zone.clone(),
            }
        })
    }
}

impl InteractiveBrokersInstrumentProvider {
    pub(crate) fn seed_from_cache(&self, cache: &Cache) -> usize {
        let instruments = cache
            .instrument_ids(None)
            .into_iter()
            .filter_map(|instrument_id| cache.instrument(instrument_id).cloned());
        let count = self.add_cached_instruments(instruments);
        if count > 0 {
            log::debug!("Seeded IB instrument provider with {count} cached instruments");
        }

        count
    }

    pub(crate) fn seed_occ_listing_from_cache(&self, cache: &Cache, instrument_id: InstrumentId) {
        self.seed_occ_listing_marker(cache, instrument_id);
        let contract_id = self
            .contracts
            .get(&instrument_id)
            .map(|contract| contract.contract_id)
            .or_else(|| {
                let instrument @ InstrumentAny::OptionContract(_) =
                    cache.instrument(&instrument_id)?
                else {
                    return None;
                };
                let contract = contract_from_instrument_info(instrument)?.ok()?;
                Some(contract.contract_id)
            });

        if let Some(owner) = contract_id.and_then(|id| self.get_instrument_id_by_contract_id(id))
            && owner != instrument_id
        {
            self.seed_occ_listing_marker(cache, owner);
        }
    }

    fn seed_occ_listing_marker(&self, cache: &Cache, instrument_id: InstrumentId) {
        if self.instruments.contains_key(&instrument_id)
            && let Some(instrument) = cache.instrument(&instrument_id)
            && is_occ_listing_loaded_by_id(instrument)
        {
            self.store_instrument_definition(instrument.clone(), false);
        }
    }

    pub(crate) fn seed_contract_routes(&self, source: &Self, instrument_ids: &[InstrumentId]) {
        for instrument_id in instrument_ids {
            let Some(contract) = source
                .instrument_id_to_ib_contract(instrument_id)
                .filter(contract_id_identifies)
            else {
                continue;
            };
            self.contracts.insert(*instrument_id, contract);
            let magnifier = source
                .price_magnifiers
                .get(instrument_id)
                .map(|entry| *entry.value())
                .or_else(|| {
                    source
                        .contract_details
                        .get(instrument_id)
                        .map(|entry| entry.details.price_magnifier)
                });

            if let Some(magnifier) = magnifier {
                self.price_magnifiers.insert(*instrument_id, magnifier);
            }
        }
    }

    /// Adds instruments already held by the Nautilus cache into the provider cache.
    ///
    /// The provider uses these instruments for venue resolution and recovers the stored IB
    /// contract metadata from `instrument.info["contract"]`.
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
        let mut on_smart = Vec::new();
        let instruments: Vec<_> = instruments.into_iter().collect();
        let held: ahash::AHashSet<(i32, Venue)> = instruments
            .iter()
            .filter_map(|instrument| {
                contract_from_instrument_info(instrument)
                    .and_then(Result::ok)
                    .map(|contract| (contract.contract_id, instrument.id().venue))
            })
            .collect();

        for instrument in instruments {
            let instrument_id = instrument.id();

            if instrument_id.venue.as_str() == "SMART" && !is_occ_listing_loaded_by_id(&instrument)
            {
                on_smart.push(instrument_id);
                continue;
            }

            let contract = match contract_from_instrument_info(&instrument) {
                Some(Ok(contract)) => contract,
                Some(Err(e)) => {
                    log::warn!(
                        "Skipping cached instrument {instrument_id}: its IB contract does not parse: {e}"
                    );
                    continue;
                }
                None => continue,
            };

            // An explicit IB-code ID keeps its venue unless the same contract is on its MIC; an
            // ID the provider holds already is refreshed
            if self.config.convert_exchange_to_mic_venue
                && self.find(&instrument_id).is_none()
                && let Some(mic) =
                    exchange_to_mic_venue(&instrument_id.venue.as_str().replace('/', "."))
            {
                let venue = Venue::from(mic.as_str());
                if held.contains(&(contract.contract_id, venue))
                    || (contract_id_identifies(&contract)
                        && self.contracts.iter().any(|cached| {
                            cached.key().venue == venue
                                && cached.value().contract_id == contract.contract_id
                                && contract_id_identifies(cached.value())
                        }))
                {
                    log::warn!(
                        "Skipping cached IB instrument {instrument_id}: with MIC venues its exchange is {mic}; load it as {}.{mic}",
                        instrument_id.symbol
                    );
                    continue;
                }
            }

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

        if !on_smart.is_empty() {
            log::warn!(
                "Skipping {} cached IB instruments on SMART, which names no market: {}. Load them under their market instead: the MIC or IB code of a stock's primary exchange, such as AAPL.XNAS or AAPL.NASDAQ, OPRA for a US option, the listing exchange for other contracts",
                on_smart.len(),
                on_smart
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        added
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
}

// The IB contract an instrument's info holds; `None` for an instrument that holds none
fn contract_from_instrument_info(instrument: &InstrumentAny) -> Option<anyhow::Result<Contract>> {
    let value = serde_json::to_value(instrument).ok()?;
    let contract_json = find_contract_json(&value)?;
    Some(parse_cached_contract(contract_json))
}

fn parse_cached_contract(contract_json: &serde_json::Value) -> anyhow::Result<Contract> {
    let mut contract = parse_contract_with_legs(contract_json)?;

    // Old instrument info can be imported separately from the versioned provider cache
    if contract.security_type != Some(SecurityType::Bond)
        && let Some(Expiry::Unknown(raw)) = &contract.last_trade_date_or_contract_month
    {
        let mut parts = raw.split_whitespace();
        if let (Some(date), Some(_)) = (parts.next(), parts.next())
            && let Ok(expiry) = date.parse()
        {
            contract.last_trade_date_or_contract_month = Some(expiry);
        }
    }

    Ok(contract)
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

impl InteractiveBrokersInstrumentProvider {
    /// Save the current instrument cache to disk.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization or file I/O fails.
    pub async fn save_cache(&self, cache_path: &str) -> anyhow::Result<()> {
        let cache = InstrumentCache {
            version: INSTRUMENT_CACHE_VERSION,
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
                .map(|entry| {
                    let row = entry.value();
                    let cached = CachedContractDetails {
                        details: row.details.clone(),
                        last_trade_time_zone: last_trade_zone(row.last_trade.as_ref())
                            .map(str::to_owned),
                    };
                    (entry.key().to_string(), cached)
                })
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
        log::debug!(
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
        if !Path::new(cache_path).exists() {
            log::debug!("Cache file does not exist: {cache_path}");
            return Ok(false);
        }

        // Load cache from file, reading the version first since an older format may not
        // deserialize
        let json = fs::read_to_string(cache_path)?;
        let value: serde_json::Value = serde_json::from_str(&json)?;
        let version = value.get("version").and_then(serde_json::Value::as_u64);
        if version != Some(u64::from(INSTRUMENT_CACHE_VERSION)) {
            log::info!(
                "Ignoring instrument cache {cache_path} in format version {} (current {INSTRUMENT_CACHE_VERSION}); it is rebuilt from IB",
                version.unwrap_or(0)
            );
            return Ok(false);
        }
        let cache: InstrumentCache = serde_json::from_value(value)?;

        // Check cache validity
        if let Some(validity_days) = self.config.cache_validity_days {
            let cache_age = cache.cache_timestamp.duration_until(Timestamp::now());
            let max_age = jiff::SignedDuration::from_hours(24 * (validity_days as i64));
            if cache_age > max_age {
                log::debug!(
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
                        {
                            match parse_cached_contract(contract_json) {
                                Ok(contract) => {
                                    if contract_id_identifies(&contract) {
                                        self.contract_id_to_instrument_id
                                            .insert(contract.contract_id, instrument_id);
                                    }

                                    self.contracts.insert(instrument_id, contract);
                                }
                                Err(e) => log::warn!(
                                    "Dropping the cached IB contract of {instrument_id}: it does not parse: {e}"
                                ),
                            }
                        }

                        loaded_count += 1;
                    }
                    Err(e) => {
                        log::warn!("Failed to deserialize instrument {instrument_id_str}: {e}");
                    }
                },
                Err(e) => {
                    log::warn!("Failed to parse instrument ID {instrument_id_str}: {e}");
                }
            }
        }

        for (instrument_id_str, contract) in &cache.contracts {
            if let Ok(instrument_id) = InstrumentId::from_str(instrument_id_str) {
                if contract_id_identifies(contract) {
                    self.contract_id_to_instrument_id
                        .insert(contract.contract_id, instrument_id);
                }

                self.contracts.insert(instrument_id, contract.clone());
            }
        }

        for (instrument_id_str, cached) in &cache.contract_details {
            if let Ok(instrument_id) = InstrumentId::from_str(instrument_id_str) {
                let details = &cached.details;
                if contract_id_identifies(&details.contract) {
                    self.contract_id_to_instrument_id
                        .insert(details.contract.contract_id, instrument_id);
                }

                self.contracts
                    .insert(instrument_id, details.contract.clone());
                self.contract_details.insert(
                    instrument_id,
                    ContractDetailsWithLastTrade {
                        details: details.clone(),
                        last_trade: cached.last_trade(),
                    },
                );
            }
        }

        // Restore contract ID mappings. A cache can hold the placeholder ID TWS gives every combo
        // on an exchange mapped to one spread
        for (contract_id, instrument_id_str) in &cache.contract_id_to_instrument_id {
            if let Ok(instrument_id) = InstrumentId::from_str(instrument_id_str)
                && !is_spread_instrument_id(&instrument_id)
            {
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

        self.restore_legacy_spread_dates();

        log::debug!(
            "Loaded instrument cache from {} ({} instruments, created at {})",
            cache_path,
            loaded_count,
            cache.cache_timestamp
        );
        Ok(true)
    }

    fn restore_legacy_spread_dates(&self) {
        let undated_spreads: Vec<_> = self
            .instruments
            .iter()
            .filter(|entry| {
                entry.is_spread() && entry.expiration_ns() == Some(UnixNanos::default())
            })
            .map(|entry| *entry.key())
            .collect();

        for instrument_id in undated_spreads {
            if let Err(e) = self.restore_spread_dates(instrument_id) {
                log::warn!("Could not restore cached IB spread dates for {instrument_id}: {e:#}");
            }
        }
    }

    fn restore_spread_dates(&self, instrument_id: InstrumentId) -> anyhow::Result<()> {
        let legs = parse_spread_instrument_id_to_legs(&instrument_id)?;
        let details = legs
            .iter()
            .map(|(id, _)| {
                self.contract_details
                    .get(id)
                    .map(|entry| entry.value().clone())
                    .with_context(|| format!("Missing cached IB contract details for leg {id}"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let details: Vec<_> = details
            .iter()
            .map(|row| (&row.details, last_trade_zone(row.last_trade.as_ref())))
            .collect();
        let (activation, expiration) = spread_dates(&details)?;

        if let Some(mut instrument) = self.instruments.get_mut(&instrument_id)
            && instrument.expiration_ns() == Some(UnixNanos::default())
        {
            match instrument.value_mut() {
                InstrumentAny::FuturesSpread(spread) => {
                    spread.activation_ns = activation;
                    spread.expiration_ns = expiration;
                }
                InstrumentAny::OptionSpread(spread) => {
                    spread.activation_ns = activation;
                    spread.expiration_ns = expiration;
                }
                _ => {}
            }
        }
        Ok(())
    }
}
