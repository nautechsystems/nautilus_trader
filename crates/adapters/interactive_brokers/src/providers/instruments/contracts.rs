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

use dashmap::mapref::entry::Entry;
use nautilus_core::Params;
use nautilus_model::types::Currency;

use super::{chains::AnsweredOptionQueries, *};
use crate::common::{
    spreads::parse_spread_instrument_id_to_legs,
    symbology::{is_canonical_occ_option_symbol, possible_exchanges_for_instrument},
};

/// TWS's error code for a request no security matches.
const NO_SECURITY_DEFINITION_CODE: i32 = 200;

/// How long a contract ID or instrument ID whose lookup failed without settling it, such as when
/// TWS cannot reach IB, is left out of later lookups.
const CONTRACT_LOOKUP_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// How long a contract ID or instrument ID IB has no security definition for is left out of
/// later lookups. IB answers no security definition also for valid contracts while it cannot
/// reach its servers, and lists strikes, weeklies, and futures months during the day.
const LOOKUP_REFUSAL_TTL: Duration = Duration::from_secs(600);

struct ExchangeQualification {
    exchange: String,
    primary: Contract,
    fallbacks: Vec<(Contract, bool)>,
}

#[derive(Clone, Copy)]
enum ContractLookup {
    ByInstrumentId,
    TryHeldContract,
    ConfirmHeldId(i32),
}

fn contract_qualification(
    symbology: Symbology,
    instrument_id: InstrumentId,
    exchange: Option<&str>,
) -> anyhow::Result<Vec<ExchangeQualification>> {
    let exchanges = exchange.map_or_else(
        || possible_exchanges_for_instrument(&instrument_id),
        |exchange| vec![exchange.to_string()],
    );
    exchanges.into_iter().map(|exchange| {
        let primary = symbology
            .contract(instrument_id, Some(&exchange))
            .with_context(|| format!("Failed to convert instrument_id {instrument_id} to IB contract. Check that the instrument ID format is correct and the venue/symbol are valid."))?;
        let fallbacks = hkfe_index_option_request(&primary)
            .into_iter()
            .chain(futures_local_symbol_request(&primary))
            .chain(option_local_symbol_request(&primary))
            .chain(futures_class_month_request(&primary))
            .chain(continuous_future_request(&instrument_id, &primary))
            .chain(stock_local_symbol_request(&primary))
            .map(|request| (request, false))
            .chain(futures_classless_requests(&primary).into_iter().map(|request| (request, true)))
            .collect();
        Ok(ExchangeQualification { exchange, primary, fallbacks })
    }).collect()
}

// Try the ID's own request on all exchanges before any exchange's fallbacks.
fn ordered_contract_requests(
    plan: &[ExchangeQualification],
) -> impl Iterator<Item = (usize, &ExchangeQualification, &Contract, bool)> {
    plan.iter()
        .enumerate()
        .map(|(index, candidate)| (index, candidate, &candidate.primary, false))
        .chain(plan.iter().enumerate().flat_map(|(index, candidate)| {
            candidate
                .fallbacks
                .iter()
                .map(move |(request, classless)| (index, candidate, request, *classless))
        }))
}

impl InteractiveBrokersInstrumentProvider {
    /// Resolves the instrument ID of a contract IB reported in an order echo or an execution.
    ///
    /// A contract ID the provider holds names its mapped instrument. Loaded IDs routed to
    /// different exchanges can share a contract ID, such as `AAPL.NASDAQ` by SMART and
    /// `AAPL.ARCA` to ARCA, or an option on `OPRA` and on `CBOE`: an order echo names the one
    /// whose contract routes to the echoed exchange, and an execution, whose exchange is the one
    /// that filled, the one routed by SMART. A contract ID the provider does not hold names the
    /// ID [`Self::load_reported_contracts`] derived from its contract details, never one built from
    /// the exchange IB reported it on. A combo resolves from its legs, and a contract without an
    /// identifying contract ID by symbology and venue rules.
    ///
    /// # Errors
    ///
    /// Returns an error if the contract resolves to no instrument ID.
    pub fn resolve_instrument_id_for_contract(
        &self,
        contract: &Contract,
        source: ContractSource,
    ) -> anyhow::Result<InstrumentId> {
        if contract.security_type == Some(SecurityType::Spread) {
            return self.resolve_spread_instrument_id_for_contract(contract);
        }

        if !contract_id_identifies(contract) {
            let venue = self
                .determine_venue(contract, None)
                .with_context(|| format!("IB contract {} names no exchange", contract.symbol))?;
            return self.symbology.instrument_id(contract, Some(venue));
        }

        if let Some(instrument_id) = self.get_instrument_id_by_contract_id(contract.contract_id) {
            let exchange = match source {
                ContractSource::OrderEcho => contract.exchange.as_str(),
                ContractSource::Execution => "SMART",
            };
            return Ok(self
                .routed_instrument_id(contract.contract_id, exchange, instrument_id)
                .filter(|_| !self.has_qualified_occ_listing(instrument_id))
                .unwrap_or(instrument_id));
        }

        let lookup = self
            .lookups
            .lock()
            .contracts
            .get(&contract.contract_id)
            .and_then(|lookup| lookup.get().copied());

        if let Some(Some(instrument_id)) = lookup {
            return Ok(instrument_id);
        }

        let security_type = contract.security_type.as_ref().map_or_else(
            || "unknown".to_string(),
            |security_type| format!("{security_type:?}"),
        );
        let details = if lookup.is_some() || self.contract_id_unloadable(contract.contract_id) {
            "IB returned no contract details it names"
        } else {
            "its contract details were not looked up"
        };
        anyhow::bail!(
            "IB contract ID {} ({security_type} {}) is not loaded, and {details}",
            contract.contract_id,
            contract.symbol
        )
    }

    /// Sets where [`Self::load_reported_contracts`] publishes each instrument it loads.
    /// Only the first call takes effect.
    pub fn set_reported_instrument_sender(&self, sender: EventSender<DataEvent>) {
        let _ = self.reported_instrument_sender.set(sender);
    }

    /// Loads by contract ID the instrument of each contract in `contracts` whose contract ID the
    /// provider does not hold, such as the contract of an open order, completed order, or
    /// execution of an instrument the node never loaded, so that
    /// [`Self::resolve_instrument_id_for_contract`] names it from its contract details.
    ///
    /// A stock or option is requested on SMART first, as positions are, and then on the
    /// exchange IB reported it on; a stock is loaded routed by SMART. All loads share one
    /// `timeout`. Concurrent calls share one request per contract ID, and a loaded instrument is
    /// kept. A contract ID IB has no security definition for, or whose details build no
    /// instrument, is left out for 10 minutes; another refusal or a lost connection leaves it to
    /// the first call 60 s later, and the end of `timeout` to the next call. Both hold only for
    /// the transport session and epoch of ibapi's link state they were recorded under, and
    /// [`Self::clear_lookups_failed`] forgets both.
    pub async fn load_reported_contracts<'a>(
        &self,
        client: &ibapi::Client,
        contracts: impl IntoIterator<Item = &'a Contract>,
        timeout: Duration,
    ) {
        let now = tokio::time::Instant::now();
        let link = link_key(client);
        self.lookups.lock().link = link;
        let mut pending: Vec<&Contract> = Vec::new();

        for contract in contracts {
            if contract_id_identifies(contract)
                && self
                    .get_instrument_id_by_contract_id(contract.contract_id)
                    .is_none()
                && !self
                    .lookups
                    .lock()
                    .contract_backing_off(contract.contract_id, now)
                && !pending
                    .iter()
                    .any(|other| other.contract_id == contract.contract_id)
            {
                pending.push(contract);
            }
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let count = pending.len();

        for (index, contract) in pending.into_iter().enumerate() {
            let contract_id = contract.contract_id;
            let (generation, lookup) = {
                let mut lookups = self.lookups.lock();

                if self.get_instrument_id_by_contract_id(contract_id).is_some()
                    || lookups.contract_backing_off(contract_id, tokio::time::Instant::now())
                {
                    continue;
                }

                let lookup = Arc::clone(lookups.contracts.entry(contract_id).or_default());
                (lookups.generation, lookup)
            };
            let request = lookup
                .get_or_init(|| self.load_reported_contract(client, contract, generation, link));

            if tokio::time::timeout_at(deadline, request).await.is_err() {
                log::warn!(
                    "Timeout looking up IB contracts by contract ID; {} contract IDs left unresolved",
                    count - index
                );
                break;
            }
        }
    }

    async fn load_reported_contract(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        generation: u64,
        link: LinkKey,
    ) -> Option<InstrumentId> {
        // A waiter may become the initializer if the original caller times out.
        if self.lookups.lock().generation != generation {
            return None;
        }

        let result = self.load_contract_instrument(client, contract).await;
        let contract_id = contract.contract_id;
        let mut lookups = self.lookups.lock();
        if lookups.generation != generation {
            return result.ok().flatten();
        }

        let (ttl, refused) = match result {
            Ok(Some(instrument_id)) => {
                lookups.contracts_failed.remove(&contract_id);
                return Some(instrument_id);
            }
            Ok(None) => (LOOKUP_REFUSAL_TTL, true),
            Err(e) => {
                log::warn!(
                    "Failed to look up IB contract ID {contract_id}, retrying after {}s: {e}",
                    CONTRACT_LOOKUP_RETRY_INTERVAL.as_secs()
                );
                (CONTRACT_LOOKUP_RETRY_INTERVAL, false)
            }
        };
        lookups.contracts_failed.insert(
            contract_id,
            (tokio::time::Instant::now() + ttl, refused, link),
        );
        lookups.contracts.remove(&contract_id);
        None
    }

    // Loads the instrument of the contract ID from its contract details and returns its ID,
    // `None` when IB has no security definition for it or no instrument can be built from its
    // details, and an error when the lookup settles nothing, such as a lost connection
    async fn load_contract_instrument(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
    ) -> Result<Option<InstrumentId>, ibapi::Error> {
        let reported = Contract {
            contract_id: contract.contract_id,
            security_type: contract.security_type.clone(),
            exchange: contract.exchange.clone(),
            // Without a currency, IB finds the contract in whichever currency it trades
            currency: ibapi::contracts::Currency::from(""),
            ..Default::default()
        };
        let smart = (matches!(
            contract.security_type,
            Some(SecurityType::Stock | SecurityType::Option)
        ) && contract.exchange.as_str() != "SMART")
            .then(|| Contract {
                exchange: Exchange::from("SMART"),
                ..reported.clone()
            });

        let mut unsettled = None;

        for request in smart.into_iter().chain(std::iter::once(reported)) {
            let details = match client
                .contract_details(&request)
                .fetch_with_last_trade()
                .await
            {
                Ok(details) => details,
                // No security definition settles the request; another refusal can pass and leaves
                // the contract ID to a later lookup
                Err(ibapi::Error::Notice(notice)) if notice.code == NO_SECURITY_DEFINITION_CODE => {
                    log::debug!(
                        "IB has no security definition for contract ID {} on {}",
                        request.contract_id,
                        request.exchange.as_str(),
                    );
                    continue;
                }
                Err(e @ (ibapi::Error::Notice(_) | ibapi::Error::Gap(_))) => {
                    unsettled = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let Some(details) = details
                .into_iter()
                .find(|row| row.details.contract.contract_id == contract.contract_id)
            else {
                continue;
            };

            // Details asked on the exchange IB reported, the one that filled an execution, name
            // that exchange; a stock is named and routed by its listing instead
            let mut row = details;
            if row.details.contract.security_type == Some(SecurityType::Stock) {
                row.details.contract.exchange = Exchange::from(SMART_ROUTER);
            }
            let loaded = self.process_contract_details(vec![row], None, false, false);
            if loaded.is_empty() {
                log::warn!(
                    "Cannot load IB contract ID {} from its contract details",
                    contract.contract_id
                );
            }
            let instrument_id = self.get_instrument_id_by_contract_id(contract.contract_id);

            if let Some(sender) = self.reported_instrument_sender.get()
                && let Some(instrument) = instrument_id.and_then(|id| self.find(&id))
                && let Err(e) = sender.send(DataEvent::Data(instrument.into()))
            {
                log::warn!(
                    "Failed to publish IB instrument of contract ID {}: {e}",
                    contract.contract_id
                );
            }
            return Ok(instrument_id);
        }

        if let Some(e) = unsettled {
            return Err(e);
        }

        log::warn!(
            "IB returned no contract details for contract ID {} ({:?} {})",
            contract.contract_id,
            contract.security_type,
            contract.symbol
        );
        Ok(None)
    }

    /// Get an instrument by IB Contract.
    ///
    /// Supports BAG contracts by auto-loading legs.
    ///
    /// # Returns
    ///
    /// Returns the instrument if found, `None` otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails or an unqualified futures request matches more than
    /// one contract.
    pub async fn get_instrument(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        self.get_instruments_for_contract(client, contract, false)
            .await
            .map(|instruments| instruments.into_iter().next())
    }

    pub(crate) async fn get_instruments_for_contract(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        allow_multiple_futures: bool,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        log::debug!(
            "IB get_instrument request sec_type={:?} con_id={} symbol={} local_symbol={} exchange={} expiry={}",
            contract.security_type,
            contract.contract_id,
            contract.symbol.as_str(),
            contract.local_symbol.as_str(),
            contract.exchange.as_str(),
            expiry_text(&contract.last_trade_date_or_contract_month)
        );

        if let Some(security_type) = &contract.security_type
            && self.is_filtered_sec_type(&security_type.to_string())
        {
            log::debug!("Skipping filtered security type {security_type} for contract");
            return Ok(Vec::new());
        }

        let contract_id = contract.contract_id;

        if contract_id_identifies(contract)
            && let Some(cached_instrument_id) = self.contract_id_to_instrument_id.get(&contract_id)
        {
            log::debug!(
                "IB get_instrument cache hit for contract_id={} -> {}",
                contract_id,
                cached_instrument_id.value()
            );

            if let Some(instrument) = self.find(cached_instrument_id.value()) {
                return Ok(vec![instrument]);
            }
        }

        // Special handling for BAG contracts
        if contract.security_type == Some(SecurityType::Spread) && !contract.combo_legs.is_empty() {
            // Load BAG contract (which auto-loads legs and creates spread instrument)
            self.fetch_bag_contract(client, contract).await?;

            if let Ok(spread_instrument_id) =
                self.resolve_spread_instrument_id_for_contract(contract)
            {
                return Ok(self.find(&spread_instrument_id).into_iter().collect());
            }
        }

        // For non-BAG contracts, fetch contract details and load
        let details_vec = client
            .contract_details(contract)
            .fetch_with_last_trade()
            .await
            .context("Failed to fetch contract details from IB")?;

        log::debug!(
            "IB get_instrument received {} contract details for sec_type={:?} symbol={} local_symbol={}",
            details_vec.len(),
            contract.security_type,
            contract.symbol.as_str(),
            contract.local_symbol.as_str()
        );

        let Some(first) = details_vec.first() else {
            log::warn!("No contract details returned for contract {contract_id}");
            return Ok(Vec::new());
        };
        let unqualified_future =
            contract_id == 0 && contract.security_type == Some(SecurityType::Future);

        if unqualified_future
            && !allow_multiple_futures
            && details_vec
                .iter()
                .any(|row| row.details.contract.contract_id != first.details.contract.contract_id)
        {
            anyhow::bail!(
                "Ambiguous IB futures contract {} on {}, supply an expiry or conId",
                contract.symbol,
                contract.exchange
            );
        }

        let loaded_ids = self.process_contract_details(details_vec, None, false, false);

        if contract_id != 0
            && let Some(instrument) = self.find_by_contract_id(contract_id)
        {
            return Ok(vec![instrument]);
        }

        let count = if unqualified_future && allow_multiple_futures {
            loaded_ids.len()
        } else {
            1
        };
        Ok(loaded_ids
            .iter()
            .take(count)
            .filter_map(|id| self.find(id))
            .collect())
    }

    /// Get the instrument of a contract IB reports in a position.
    ///
    /// IB reports a stock position on its listing exchange (`NASDAQ`) and an option position on
    /// one of its exchanges (`AMEX`). Loaded by that contract, the instrument would be routed to
    /// that exchange, and an option would get an ID on it that loads no option. A stock or
    /// option is therefore requested by its contract on SMART first, and by the reported
    /// contract when SMART does not list it, such as an HKFE index option.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching by the reported contract fails.
    pub async fn get_position_instrument(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        if matches!(
            contract.security_type,
            Some(SecurityType::Stock | SecurityType::Option)
        ) && contract.contract_id != 0
            && contract.exchange.as_str() != "SMART"
        {
            let smart_contract = Contract {
                exchange: Exchange::from("SMART"),
                ..contract.clone()
            };

            match self.get_instrument(client, &smart_contract).await {
                Ok(Some(instrument)) => return Ok(Some(instrument)),
                Ok(None) => {}
                Err(e) => log::debug!(
                    "IB contract ID {} is not available on SMART, loading it on {}: {e:#}",
                    contract.contract_id,
                    contract.exchange.as_str()
                ),
            }
        }

        self.get_instrument(client, contract).await
    }

    pub(crate) async fn load_contract_spec(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        spec: Option<&serde_json::Value>,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        let mut loaded_ids = Vec::new();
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

        // A contract given by ID alone names no symbol for a futures chain query, so TWS
        // qualifies it first
        let chain_contract = if contract.security_type == Some(SecurityType::ContinuousFuture)
            && (build_futures_chain || build_options_chain)
            || build_futures_chain && contract.contract_id > 0
        {
            match client.contract_details(contract).fetch().await {
                Ok(details_vec) => details_vec
                    .into_iter()
                    .next().map_or_else(|| contract.clone(), |details| {
                        log::debug!(
                            "Qualified chain contract {}.{} as local_symbol={} trading_class={} con_id={}",
                            contract.symbol.as_str(),
                            contract.exchange.as_str(),
                            details.contract.local_symbol.as_str(),
                            details.contract.trading_class.as_str(),
                            details.contract.contract_id,
                        );
                        details.contract
                    }),
                Err(e) if e.is_connection_lost() => {
                    return Err(e).context("Failed to qualify chain contract");
                }
                Err(e) => {
                    log::warn!("Failed to qualify chain contract {contract:?}: {e}");
                    contract.clone()
                }
            }
        } else {
            contract.clone()
        };

        let chain_trading_class = (!chain_contract.trading_class.is_empty())
            .then_some(chain_contract.trading_class.as_str());

        if build_futures_chain {
            let (ids, loaded) = self
                .fetch_futures_chain_ids(
                    client,
                    chain_contract.symbol.as_str(),
                    chain_contract.exchange.as_str(),
                    chain_contract.currency.as_str(),
                    chain_trading_class,
                    contract.include_expired
                        || contract.security_type == Some(SecurityType::ContinuousFuture),
                    min_expiry_days,
                    max_expiry_days,
                )
                .await?;
            log::debug!(
                "Loaded {} futures instruments for chain request {}.{}",
                loaded,
                chain_contract.symbol.as_str(),
                chain_contract.exchange.as_str(),
            );
            loaded_ids.extend(ids);
        }

        if build_options_chain {
            let expiry_min = expiry_bound_from_days(min_expiry_days);
            let expiry_max = expiry_bound_from_days(max_expiry_days);
            // Options list on the requested exchange, which can differ from the exchange the
            // underlying resolves to (SPY requested on SMART resolves to ARCA)
            let requested_exchange = options_chain_exchange
                .as_deref()
                .or_else(|| (!contract.exchange.is_empty()).then_some(contract.exchange.as_str()));
            let mut underlyings = Vec::new();

            if contract.security_type == Some(SecurityType::ContinuousFuture) {
                // The expiry window bounds the options, not their underlying futures: a weekly
                // ES option expiring this week belongs to a future that expires months later
                self.fetch_futures_chain(
                    client,
                    chain_contract.symbol.as_str(),
                    chain_contract.exchange.as_str(),
                    chain_contract.currency.as_str(),
                    chain_trading_class,
                    true,
                    Some(0),
                    Some(u32::MAX),
                )
                .await?;

                underlyings.extend(
                    self.cached_contracts_for(
                        chain_contract.symbol.as_str(),
                        chain_contract.exchange.as_str(),
                        &[SecurityType::Future],
                    )
                    .into_iter()
                    .map(|(_, contract)| contract),
                );
            } else if let Some(instrument) = self.get_instrument(client, contract).await? {
                let instrument_id = instrument.id();
                loaded_ids.push(instrument_id);
                if let Some(underlying) = self.instrument_id_to_ib_contract(&instrument_id) {
                    underlyings.push(underlying);
                }
            }

            let mut answered = AnsweredOptionQueries::new();

            for underlying in underlyings {
                let options_exchange =
                    requested_exchange.unwrap_or_else(|| underlying.exchange.as_str());
                let loaded = self
                    .fetch_option_chain_rows(
                        client,
                        &underlying,
                        expiry_min.as_deref(),
                        expiry_max.as_deref(),
                        Some(options_exchange),
                        None,
                        &mut answered,
                    )
                    .await?;
                log::debug!(
                    "Loaded {} option instruments for chain request {}.{}",
                    loaded,
                    underlying.symbol.as_str(),
                    underlying.exchange.as_str(),
                );
                loaded_ids.extend(self.cached_contract_ids_for(
                    underlying.symbol.as_str(),
                    options_exchange,
                    &[SecurityType::Option, SecurityType::FuturesOption],
                ));
            }
        }

        if !build_futures_chain
            && !build_options_chain
            && let Some(instrument) = self.get_instrument(client, contract).await?
        {
            loaded_ids.push(instrument.id());
        }

        loaded_ids.sort_unstable();
        loaded_ids.dedup();
        Ok(loaded_ids)
    }

    pub(crate) async fn load_instrument_with_failures(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        refresh_from: Option<&Self>,
        filters: Option<HashMap<String, String>>,
        timeout: Duration,
    ) -> anyhow::Result<ContractSpecLoad> {
        let force = refresh_from.is_some();
        let mut load = ContractSpecLoad::default();

        if is_spread_instrument_id(&instrument_id) {
            let deadline = tokio::time::Instant::now() + timeout;

            if self
                .fetch_spread_instrument_before(client, instrument_id, force, filters, deadline)
                .await?
            {
                load.instrument_ids.push(instrument_id);
            }
        } else if let Some(contract) = refresh_from
            .and_then(|provider| provider.instrument_id_to_ib_contract(&instrument_id))
            .filter(contract_id_identifies)
        {
            let mut request = self.request_contract(&instrument_id, contract);
            if let Some(exchange) = filters.as_ref().and_then(|filters| filters.get("exchange")) {
                request.exchange = Exchange::from(exchange.as_str());
            }
            let expected_id = request.contract_id;
            let (rows, complete) = contract_rows(client, &request, timeout).await;
            let rows = rows
                .into_iter()
                .filter(|row| {
                    row.details.contract.contract_id == expected_id
                        && self
                            .instrument_id_from_contract(&row.details.contract, instrument_id.venue)
                            .is_ok_and(|id| id == instrument_id)
                })
                .collect();
            self.process_observed_contracts(rows, Some(instrument_id.venue), true, &mut load);
            let can_try_symbol =
                complete.is_ok() || complete.as_ref().is_err_and(is_no_security_definition);

            if load.instrument_ids.is_empty() && can_try_symbol {
                let loaded = tokio::time::timeout(
                    timeout,
                    self.fetch_contract_details_for_id(
                        client,
                        instrument_id,
                        true,
                        filters,
                        ContractLookup::ByInstrumentId,
                        None,
                    ),
                )
                .await
                .context("Timed out resolving the IB instrument by symbol")??;

                if loaded {
                    load.instrument_ids.push(instrument_id);
                }
            } else if let Err(e) = complete {
                load.failures.push(e.to_string());
            }
        } else {
            let loaded = self
                .fetch_contract_details_for_id(
                    client,
                    instrument_id,
                    force,
                    filters,
                    ContractLookup::TryHeldContract,
                    Some((&mut load.failures, timeout)),
                )
                .await?;

            if loaded {
                load.instrument_ids.push(instrument_id);
            }
        }
        Ok(load)
    }

    pub(crate) async fn refresh_instruments(
        &self,
        client: &ibapi::Client,
        live_provider: &Self,
        venue: Option<Venue>,
        timeout: Duration,
    ) -> ContractSpecLoad {
        let mut ids: Vec<_> = live_provider
            .instruments
            .iter()
            .map(|entry| *entry.key())
            .filter(|id| venue.is_none_or(|venue| id.venue == venue))
            .collect();
        ids.sort_unstable();
        let mut batch = ContractSpecLoad::default();

        for id in ids {
            match self
                .load_instrument_with_failures(client, id, Some(live_provider), None, timeout)
                .await
            {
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
                            .map(|failure| format!("{id}: {failure}")),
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

    pub(crate) async fn load_contract_spec_with_failures(
        &self,
        client: &ibapi::Client,
        contract: &Contract,
        spec: Option<&serde_json::Value>,
        force: bool,
        timeout: Duration,
    ) -> anyhow::Result<ContractSpecLoad> {
        let build_futures = json_opt_bool(spec, KEY_BUILD_FUTURES_CHAIN)
            .or(self.config.build_futures_chain)
            .unwrap_or(false);
        let build_options = json_opt_bool(spec, KEY_BUILD_OPTIONS_CHAIN)
            .or(self.config.build_options_chain)
            .unwrap_or(false);
        let min = json_u32(spec, KEY_MIN_EXPIRY_DAYS).or(self.config.min_expiry_days);
        let max = json_u32(spec, KEY_MAX_EXPIRY_DAYS).or(self.config.max_expiry_days);
        let option_exchange = json_string(spec, KEY_OPTIONS_CHAIN_EXCHANGE)
            .or_else(|| json_string(spec, KEY_OPTIONS_CHAIN_EXCHANGE_ALT));
        let continuous = contract.security_type == Some(SecurityType::ContinuousFuture);
        let mut load = ContractSpecLoad::default();

        let qualified = if (continuous && (build_futures || build_options))
            || build_futures && contract.contract_id > 0
        {
            let (rows, completion) = contract_rows(client, contract, timeout).await;
            if let Err(e) = completion {
                load.failures
                    .push(format!("Failed to qualify {}: {e}", contract.symbol));
            }
            let Some(row) = rows.into_iter().find(|row| {
                contract.contract_id == 0
                    || row.details.contract.contract_id == contract.contract_id
            }) else {
                load.failures.push(format!(
                    "No matching details for conId {}",
                    contract.contract_id
                ));
                return Ok(load);
            };
            row.details.contract
        } else {
            contract.clone()
        };
        let continuous =
            continuous || qualified.security_type == Some(SecurityType::ContinuousFuture);

        let mut underlyings = Vec::new();

        if build_futures || continuous && build_options {
            let mut query = Contract::futures(qualified.symbol.as_str())
                .on_exchange(qualified.exchange.as_str())
                .in_currency(qualified.currency.as_str())
                .any_month()
                .build();
            query.trading_class = qualified.trading_class.clone();
            query.include_expired = contract.include_expired || continuous;
            let (rows, completion) = contract_rows(client, &query, timeout).await;
            for row in &rows {
                if row.details.contract.security_type == Some(SecurityType::Future) {
                    underlyings.push(row.details.contract.clone());
                }
            }

            if build_futures {
                let lower = expiry_bound_from_days(min);
                let upper = expiry_bound_from_days(max);
                let filtered = rows
                    .into_iter()
                    .filter(|row| {
                        let expiry =
                            expiry_text(&row.details.contract.last_trade_date_or_contract_month);
                        lower.as_ref().is_none_or(|bound| &expiry >= bound)
                            && upper.as_ref().is_none_or(|bound| &expiry <= bound)
                    })
                    .collect();
                self.process_observed_contracts(filtered, None, force, &mut load);
            }

            if let Err(e) = completion {
                load.failures
                    .push(format!("Failed to fetch futures chain: {e}"));
            }
        }

        if (!build_futures && !build_options) || (build_options && !continuous) {
            let cached = (!force)
                .then(|| self.get_instrument_id_by_contract_id(qualified.contract_id))
                .flatten()
                .filter(|id| {
                    self.find(id).is_some() && self.cached_contract_matches(*id, &qualified, spec)
                });

            if let Some(id) = cached {
                load.instrument_ids.push(id);
                if build_options && let Some(contract) = self.instrument_id_to_ib_contract(&id) {
                    underlyings.push(contract);
                }
            } else {
                let (rows, completion) = contract_rows(client, &qualified, timeout).await;
                if build_options {
                    underlyings.extend(rows.iter().map(|row| row.details.contract.clone()));
                }
                self.process_observed_contracts(rows, None, force, &mut load);

                if let Err(e) = completion {
                    load.failures.push(format!(
                        "Failed to fetch contract details for {}: {e}",
                        qualified.symbol
                    ));
                }
            }
        }

        if build_options {
            if underlyings.is_empty() {
                load.failures.push(format!(
                    "No underlying contract to build the option chain of {}",
                    qualified.symbol
                ));
            }
            underlyings.sort_unstable_by_key(|contract| contract.contract_id);
            underlyings.dedup_by_key(|contract| contract.contract_id);
            let expiry_min = expiry_bound_from_days(min);
            let expiry_max = expiry_bound_from_days(max.filter(|&max| max != u32::MAX));
            let mut answered = AnsweredOptionQueries::new();

            for underlying in underlyings {
                let exchange = option_exchange.as_deref().or_else(|| {
                    (!contract.exchange.is_empty()).then_some(contract.exchange.as_str())
                });

                if let Err(e) = self
                    .fetch_option_chain_rows(
                        client,
                        &underlying,
                        expiry_min.as_deref(),
                        expiry_max.as_deref(),
                        exchange,
                        Some((&mut load, force, timeout)),
                        &mut answered,
                    )
                    .await
                {
                    load.failures.push(format!(
                        "Failed to build option chain for {}: {e:#}",
                        underlying.symbol
                    ));
                }
            }
        }

        load.instrument_ids.sort_unstable();
        load.instrument_ids.dedup();
        if !load.instrument_ids.is_empty() {
            self.save_configured_cache().await;
        }
        Ok(load)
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
        let request = crate::common::contracts::contract_to_json_with_legs(request);
        let cached = self
            .instrument_id_to_ib_contract(&id)
            .map(|contract| crate::common::contracts::contract_to_json_with_legs(&contract));
        fields.iter().all(|(key, value)| {
            key == "conId"
                || value.is_null()
                || value.as_str() == Some("")
                || request.get(key).is_none_or(|selector| {
                    cached.as_ref().and_then(|contract| contract.get(key)) == Some(selector)
                })
        })
    }

    async fn save_configured_cache(&self) {
        if let Some(path) = &self.config.cache_path
            && let Err(e) = self.save_cache(path).await
        {
            log::warn!("Failed to save instrument cache to {path}: {e}");
        }
    }

    pub(super) fn process_observed_contracts(
        &self,
        rows: Vec<ContractDetailsWithLastTrade>,
        venue: Option<Venue>,
        force: bool,
        load: &mut ContractSpecLoad,
    ) {
        for row in rows {
            match self.process_contract_detail(&row, venue, force) {
                Ok(Some(id)) => load.instrument_ids.push(id),
                Ok(None) => {}
                Err(e) => load.failures.push(format!(
                    "Could not load IB contract con_id={}: {e:#}",
                    row.details.contract.contract_id
                )),
            }
        }
    }

    fn cached_contract_ids_for(
        &self,
        symbol: &str,
        exchange: &str,
        security_types: &[SecurityType],
    ) -> Vec<InstrumentId> {
        self.cached_contracts_for(symbol, exchange, security_types)
            .into_iter()
            .map(|(instrument_id, _)| instrument_id)
            .collect()
    }

    fn cached_contracts_for(
        &self,
        symbol: &str,
        exchange: &str,
        security_types: &[SecurityType],
    ) -> Vec<(InstrumentId, Contract)> {
        self.contracts
            .iter()
            .filter_map(|entry| {
                let instrument_id = *entry.key();
                let contract = entry.value();
                let exchange_matches =
                    exchange.is_empty() || contract.exchange.as_str() == exchange;
                if contract.symbol.as_str() == symbol
                    && exchange_matches
                    && contract
                        .security_type
                        .as_ref()
                        .is_some_and(|kind| security_types.contains(kind))
                {
                    Some((instrument_id, contract.clone()))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Convert an instrument ID to IB contract details.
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
            .map(|entry| entry.value().details.clone())
    }

    /// Whether the instrument lists in the US, by the time zone of its contract details, or by its
    /// currency when the provider holds none, as for an instrument taken from the Nautilus cache.
    pub(crate) fn lists_in_us(&self, instrument_id: &InstrumentId) -> bool {
        if let Some(entry) = self.contract_details.get(instrument_id)
            && !entry.details.time_zone_id.is_empty()
        {
            return ["US/", "EST", "America/New_York"]
                .iter()
                .any(|prefix| entry.details.time_zone_id.starts_with(prefix));
        }

        self.find(instrument_id)
            .is_some_and(|instrument| instrument.quote_currency() == Currency::USD())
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
            return Ok(self.request_contract(&instrument_id, contract.clone()));
        }

        if let Some(details) = self.instrument_id_to_ib_contract_details(&instrument_id) {
            return Ok(self.request_contract(&instrument_id, details.contract));
        }

        if let Some(contract) = cached_contract {
            return Ok(self.request_contract(&instrument_id, contract));
        }

        let currency = self
            .instruments
            .get(&instrument_id)
            .map(|instrument| instrument.quote_currency().code.to_string());
        self.symbology
            .contract_with_currency(instrument_id, None, currency.as_deref())
    }

    // Contract details give a magnified contract's strike in the currency unit, but TWS reads
    // the strike of a request in the magnified sub-unit and refuses the details strike with
    // error 200. The contract ID identifies the contract, so the strike is left unset
    pub(super) fn request_contract(
        &self,
        instrument_id: &InstrumentId,
        mut contract: Contract,
    ) -> Contract {
        if contract.contract_id != 0
            && self
                .price_magnifier(instrument_id)
                .is_some_and(|magnifier| magnifier > 1)
        {
            contract.strike = None;
        }
        contract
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
                    log::warn!("Failed to load instrument {instrument_id}: {e}");
                }
            }
        }

        Ok(loaded_ids)
    }

    /// Load all instruments from provided IDs and contracts.
    ///
    /// The caller passes the instrument IDs and contracts to load.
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

        if let Some(contracts_to_load) = contracts {
            for contract in contracts_to_load {
                match self.load_contract_spec(client, &contract, None).await {
                    Ok(mut instrument_ids) => {
                        loaded_ids.append(&mut instrument_ids);
                    }
                    Err(e) => {
                        log::warn!("Error loading instrument from contract {contract:?}: {e}");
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
                        log::warn!(
                            "Error loading instrument from contract {:?}: {}",
                            configured.contract,
                            e
                        );
                    }
                }
            }
        }

        if loaded_ids.is_empty() {
            log::debug!("load_all_async called but no instruments were loaded");
        } else {
            log::debug!("load_all_async loaded {} instruments", loaded_ids.len());
        }

        Ok(loaded_ids)
    }
}

impl Lookups {
    fn contract_backing_off(&self, contract_id: i32, now: tokio::time::Instant) -> bool {
        self.contracts_failed
            .get(&contract_id)
            .is_some_and(|entry| entry.2 == self.link && now < entry.0)
    }
}

pub(super) fn is_no_security_definition(error: &ibapi::Error) -> bool {
    matches!(error, ibapi::Error::Notice(notice) if notice.code == NO_SECURITY_DEFINITION_CODE)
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

impl InteractiveBrokersInstrumentProvider {
    /// Fetch and cache contract details for an instrument ID using the provided IB client.
    ///
    /// An instrument ID IB has no security definition for is not requested again for 10
    /// minutes, and one whose lookup failed otherwise, such as on a lost connection, for 60 s; a
    /// forced update or an `exchange` filter requests it anyway. Both hold only for the
    /// transport session and epoch of ibapi's link state they were recorded under, so a
    /// reconnect, or TWS reporting its link to IB restored, ends them, since IB answers no
    /// security definition for valid contracts while TWS cannot reach it.
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails, or if a remembered lookup of the ID found nothing.
    pub async fn fetch_contract_details(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        force_instrument_update: bool,
        filters: Option<HashMap<String, String>>,
    ) -> anyhow::Result<()> {
        self.fetch_contract_details_for_id(
            client,
            instrument_id,
            force_instrument_update,
            filters,
            ContractLookup::TryHeldContract,
            None,
        )
        .await
        .map(|_| ())
    }

    pub(super) async fn fetch_spread_leg_by_instrument_id(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        force: bool,
        filters: Option<HashMap<String, String>>,
        held_id: Option<i32>,
    ) -> anyhow::Result<()> {
        let lookup = held_id.map_or(
            ContractLookup::ByInstrumentId,
            ContractLookup::ConfirmHeldId,
        );
        let loaded = self
            .fetch_contract_details_for_id(client, instrument_id, force, filters, lookup, None)
            .await?;
        anyhow::ensure!(
            held_id.is_none() || loaded,
            "IB returned no contract details for {instrument_id}"
        );
        Ok(())
    }

    async fn fetch_contract_details_for_id(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        force_instrument_update: bool,
        filters: Option<HashMap<String, String>>,
        lookup: ContractLookup,
        mut partial: Option<(&mut Vec<String>, Duration)>,
    ) -> anyhow::Result<bool> {
        if !force_instrument_update
            && self.instruments.contains_key(&instrument_id)
            && (self.contract_details.contains_key(&instrument_id)
                || self.contracts.contains_key(&instrument_id))
        {
            log::debug!("Instrument {instrument_id} already cached, skipping fetch");
            return Ok(true);
        }

        let exchange = filters
            .as_ref()
            .and_then(|f| f.get("exchange"))
            .map(|s| s.as_str());

        // An ID IB has no security definition for waits for the refusal to expire, and one
        // whose lookup failed without settling it for the retry interval; a forced update or an
        // explicit exchange filter requests it anyway
        let remembered = !force_instrument_update && exchange.is_none();
        let link = link_key(client);
        let generation = self.begin_instrument_lookup(instrument_id, remembered, link)?;

        // Whether a request failed without settling the lookup, such as on a lost connection
        let mut unsettled = false;

        // Symbology cannot rebuild every listed contract from its instrument ID, such as an
        // option on a MIC venue, so a held contract is requested by its contract ID. An
        // explicit exchange filter still goes by symbology
        let held_contract = self
            .instrument_id_to_ib_contract(&instrument_id)
            .filter(|contract| {
                matches!(lookup, ContractLookup::TryHeldContract)
                    && exchange.is_none()
                    && contract_id_identifies(contract)
            })
            .map(|contract| self.request_contract(&instrument_id, contract));
        let mut details_vec = match held_contract {
            Some(contract) => match client
                .contract_details(&contract)
                .fetch_with_last_trade()
                .await
            {
                Ok(mut details) => {
                    // Derive the ID with the requested venue, as when caching the response
                    details.retain(|row| {
                        let reply = &row.details.contract;
                        contract_id_identifies(reply)
                            && reply.contract_id == contract.contract_id
                            && self
                                .instrument_id_from_contract(reply, instrument_id.venue)
                                .is_ok_and(|id| id == instrument_id)
                    });
                    details
                }
                Err(e) => {
                    unsettled |= !is_no_security_definition(&e);
                    log::debug!(
                        "Failed to fetch contract details for {instrument_id} by contract ID {}: {e}",
                        contract.contract_id
                    );
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        let mut last_error = None;
        // Whether IB answered a request by local symbol alone only with contracts of other IDs
        let mut answered_other_ids = false;

        let qualified_by_id = details_vec.is_empty();
        let candidates = if qualified_by_id {
            contract_qualification(self.symbology, instrument_id, exchange)?
        } else {
            Vec::new()
        };
        let mut exchanges_done = vec![false; candidates.len()];

        for (index, candidate, request, classless) in ordered_contract_requests(&candidates) {
            if !details_vec.is_empty() {
                break;
            }

            if exchanges_done[index] {
                continue;
            }

            let occ_listing = request.security_type == Some(SecurityType::Option)
                && is_canonical_occ_option_symbol(&request.local_symbol);
            // A request by OCC local symbol alone needs the end marker to establish its match.
            let occ_local_symbol_only = occ_listing && request.symbol.as_str().is_empty();
            let mut partial_error = None;
            let mut result = if let Some((_, timeout)) = partial.as_ref() {
                let (rows, completion) = contract_rows(client, request, *timeout).await;
                match completion {
                    Ok(()) => Ok(rows),
                    Err(e)
                        if !rows.is_empty()
                            && !classless
                            && !occ_local_symbol_only
                            && (request.security_type != Some(SecurityType::Stock)
                                || !request.primary_exchange.as_str().is_empty()) =>
                    {
                        partial_error = Some(e);
                        Ok(rows)
                    }
                    Err(e) => Err(e),
                }
            } else {
                client
                    .contract_details(request)
                    .fetch_with_last_trade()
                    .await
            };

            if occ_listing && let Ok(rows) = &result {
                self.validate_occ_qualification(instrument_id, rows)?;
            }

            if let Ok(details) = &mut result
                && classless
            {
                // A future requested by its local symbol alone is kept only on the ID's
                // exchange and under the ID, and IB can answer it with another expiry
                details.retain(|row| row.details.contract.exchange == request.exchange);
                let mut other_ids = Vec::new();
                details.retain(|row| {
                    match self
                        .instrument_id_from_contract(&row.details.contract, instrument_id.venue)
                    {
                        Ok(id) if id == instrument_id => true,
                        Ok(id) => {
                            other_ids.push(id);
                            false
                        }
                        Err(_) => false,
                    }
                });

                if details.is_empty() && !other_ids.is_empty() {
                    log::warn!(
                        "IB answered {instrument_id} by local symbol {} on {} only as {other_ids:?}; not loading them",
                        request.local_symbol,
                        request.exchange.as_str(),
                    );
                    answered_other_ids = true;
                }
                // Each trading class would get the one ID, and IB's order of rows varies
                if details.len() > 1 {
                    last_error = Some(anyhow::anyhow!(
                        "IB lists {instrument_id} under {} trading classes: {}",
                        details.len(),
                        details
                            .iter()
                            .map(|row| row.details.contract.trading_class.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                    unsettled = true;
                    exchanges_done[index] = true;
                    continue;
                }
            }

            match result {
                Ok(result) if !result.is_empty() => {
                    // A stock requested by its local symbol names no primary exchange, so
                    // its listings are kept by the one the ID names
                    let routed = if request.security_type == Some(SecurityType::Stock)
                        && request.primary_exchange.as_str().is_empty()
                    {
                        Contract {
                            primary_exchange: candidate.primary.primary_exchange.clone(),
                            ..request.clone()
                        }
                    } else {
                        request.clone()
                    };
                    // Another exchange of the venue can still list the stock
                    match self
                        .route_stock_to_requested_exchange(client, instrument_id, &routed, result)
                        .await
                    {
                        Ok(routed_details) => {
                            if let Some(error) = partial_error
                                && let Some((failures, _)) = partial.as_mut()
                            {
                                failures.push(error.to_string());
                            }
                            details_vec = routed_details;
                        }
                        Err(e) => {
                            last_error = Some(e);
                            unsettled = true;
                        }
                    }
                    exchanges_done[index] = true;
                }
                Ok(_) => {}
                Err(e) => {
                    unsettled |= !is_no_security_definition(&e);
                    last_error = Some(anyhow::Error::new(e).context(format!(
                        "Failed to fetch contract details for {instrument_id} on {}",
                        candidate.exchange
                    )));
                }
            }
        }

        {
            let mut lookups = self.lookups.lock();
            if lookups.generation == generation {
                if !details_vec.is_empty() {
                    lookups.instruments_failed.remove(&instrument_id);
                } else if remembered {
                    let (ttl, refused) = if unsettled {
                        (CONTRACT_LOOKUP_RETRY_INTERVAL, false)
                    } else {
                        (LOOKUP_REFUSAL_TTL, true)
                    };
                    lookups.instruments_failed.insert(
                        instrument_id,
                        (tokio::time::Instant::now() + ttl, refused, link),
                    );
                }
            }
        }

        if details_vec.is_empty() {
            if answered_other_ids && !unsettled {
                return Ok(false);
            }

            if let Some(e) = last_error {
                return Err(e);
            } else {
                log::warn!(
                    "No contract details returned for {instrument_id} - instrument may not exist in IB or contract specification is incomplete"
                );
            }

            return Ok(false);
        }

        if let ContractLookup::ConfirmHeldId(held_id) = lookup {
            let row = self.held_spread_leg_row(instrument_id, held_id, &details_vec)?;
            details_vec = vec![row.clone()];
        }

        if qualified_by_id && is_occ_listing_outside_opra(instrument_id) {
            let loaded = self.process_contract_detail_with_qualification(
                &details_vec[0],
                Some(instrument_id.venue),
                force_instrument_update,
                true,
            )?;
            return Ok(loaded == Some(instrument_id));
        }

        let loaded_ids = self.process_contract_details(
            details_vec,
            Some(instrument_id.venue),
            force_instrument_update,
            false,
        );

        if loaded_ids.is_empty() {
            log::warn!("No contract details were processed for {instrument_id}");
        } else if !loaded_ids.contains(&instrument_id) {
            log::warn!("IB answered {instrument_id} with contracts loaded as {loaded_ids:?}");
        } else {
            log::debug!(
                "Successfully loaded {} instrument(s) for {}",
                loaded_ids.len(),
                instrument_id
            );
        }

        Ok(loaded_ids.contains(&instrument_id))
    }

    pub(super) fn held_spread_leg_row<'a>(
        &self,
        instrument_id: InstrumentId,
        held_id: i32,
        rows: &'a [ContractDetailsWithLastTrade],
    ) -> anyhow::Result<&'a ContractDetailsWithLastTrade> {
        rows.iter()
            .find(|row| {
                let contract = &row.details.contract;
                contract.contract_id == held_id
                    && self
                        .instrument_id_from_contract(contract, instrument_id.venue)
                        .is_ok_and(|id| id == instrument_id)
            })
            .with_context(|| {
                rows.first().map_or_else(
                    || format!("IB returned no contract details for {instrument_id}"),
                    |row| {
                        let answered = row.details.contract.contract_id;
                        if answered == held_id {
                            format!("IB returned contract details not matching {instrument_id}")
                        } else {
                            format!(
                                "IB answered {instrument_id} with contract ID {answered}, not its held contract ID {held_id}"
                            )
                        }
                    },
                )
            })
    }

    fn validate_occ_qualification(
        &self,
        instrument_id: InstrumentId,
        rows: &[ContractDetailsWithLastTrade],
    ) -> anyhow::Result<()> {
        let Some(first) = rows.first() else {
            return Ok(());
        };
        let contract_id = first.details.contract.contract_id;

        if rows
            .iter()
            .any(|row| row.details.contract.contract_id != contract_id)
        {
            if is_occ_listing_outside_opra(instrument_id) {
                anyhow::bail!("IB returned contract details not matching {instrument_id}");
            }
            anyhow::bail!("IB returned multiple contracts for {instrument_id}");
        }

        if rows.iter().any(|row| {
            let contract = &row.details.contract;
            !contract_id_identifies(contract)
                || contract.security_type != Some(SecurityType::Option)
                || self
                    .instrument_id_from_contract(contract, instrument_id.venue)
                    .ok()
                    != Some(instrument_id)
        }) {
            anyhow::bail!("IB returned contract details not matching {instrument_id}");
        }
        Ok(())
    }

    fn begin_instrument_lookup(
        &self,
        instrument_id: InstrumentId,
        remembered: bool,
        link: LinkKey,
    ) -> anyhow::Result<u64> {
        let mut lookups = self.lookups.lock();
        lookups.link = link;

        if remembered
            && let Some(&(retry_at, refused, failed_link)) =
                lookups.instruments_failed.get(&instrument_id)
            && failed_link == link
            && tokio::time::Instant::now() < retry_at
        {
            if refused {
                anyhow::bail!(
                    "IB has no security definition for {instrument_id}; retrying after {}s",
                    LOOKUP_REFUSAL_TTL.as_secs()
                );
            }
            anyhow::bail!(
                "Looking up {instrument_id} failed; retrying after {}s",
                CONTRACT_LOOKUP_RETRY_INTERVAL.as_secs()
            );
        }
        Ok(lookups.generation)
    }

    /// Forgets which contract IDs and instrument IDs IB found nothing for, so the next load of
    /// each requests it again, as at connect: a new client counts its transport sessions and
    /// epochs from zero again, so the failures of an earlier client could match its own.
    pub fn clear_lookups_failed(&self) {
        let mut lookups = self.lookups.lock();
        lookups.generation += 1;
        lookups
            .contracts
            .retain(|_, lookup| lookup.get().is_some_and(Option::is_some));
        lookups.contracts_failed.clear();
        lookups.instruments_failed.clear();
    }

    /// Forgets that IB found nothing for `instrument_id`, so the next load requests it again
    /// whatever an earlier lookup found, as for an instrument the node is configured with or
    /// has traded.
    pub(crate) fn forget_instrument_lookup(&self, instrument_id: &InstrumentId) {
        self.lookups.lock().instruments_failed.remove(instrument_id);
    }

    pub(crate) fn forget_instrument_refusal(&self, instrument_id: &InstrumentId) {
        let mut lookups = self.lookups.lock();
        if lookups
            .instruments_failed
            .get(instrument_id)
            .is_some_and(|entry| entry.1)
        {
            lookups.instruments_failed.remove(instrument_id);
        }
    }

    pub(super) fn process_contract_details(
        &self,
        details_vec: Vec<ContractDetailsWithLastTrade>,
        venue: Option<Venue>,
        force_instrument_update: bool,
        qualified_by_id: bool,
    ) -> Vec<InstrumentId> {
        let mut processed_ids = Vec::new();

        for row in details_vec {
            match self.process_contract_detail_with_qualification(
                &row,
                venue,
                force_instrument_update,
                qualified_by_id,
            ) {
                Ok(Some(instrument_id)) => processed_ids.push(instrument_id),
                Ok(None) => {}
                Err(e) => {
                    log::warn!(
                        "Failed to process IB contract details con_id={} sec_type={:?}: {}",
                        row.details.contract.contract_id,
                        row.details.contract.security_type,
                        e
                    );
                }
            }
        }

        processed_ids
    }

    pub(super) fn process_contract_detail(
        &self,
        row: &ContractDetailsWithLastTrade,
        venue: Option<Venue>,
        force_instrument_update: bool,
    ) -> anyhow::Result<Option<InstrumentId>> {
        self.process_contract_detail_with_qualification(row, venue, force_instrument_update, false)
    }

    fn process_contract_detail_with_qualification(
        &self,
        row: &ContractDetailsWithLastTrade,
        venue: Option<Venue>,
        force_instrument_update: bool,
        qualified_by_id: bool,
    ) -> anyhow::Result<Option<InstrumentId>> {
        let details = &row.details;
        let sec_type = details
            .contract
            .security_type
            .as_ref()
            .with_context(|| {
                format!(
                    "IB reported no security type for contract {}",
                    details.contract.contract_id
                )
            })?
            .to_string();

        if self.is_filtered_sec_type(&sec_type) {
            log::debug!(
                "Skipping filtered security type {} for contract {:?}",
                sec_type,
                details.contract
            );
            return Ok(None);
        }

        let resolved_venue = venue
            .or_else(|| self.determine_venue(&details.contract, Some(details)))
            .with_context(|| {
                format!(
                    "Invalid IB contract venue for con_id={}",
                    details.contract.contract_id
                )
            })?;
        let instrument_id = self
            .instrument_id_from_contract(&details.contract, resolved_venue)
            .context("Failed to convert IB contract to instrument ID")?;

        let mut instrument = self.parse_contract_detail(row, instrument_id)?;
        let qualified_occ_listing = qualified_by_id && is_occ_listing_outside_opra(instrument_id);
        if qualified_occ_listing {
            mark_occ_listing_by_id(&mut instrument);
        }

        if !self.passes_filter_callable(&instrument)? {
            return Ok(None);
        }

        if qualified_occ_listing {
            self.cache_occ_listing(instrument, row, force_instrument_update)?;
        } else {
            self.cache_instrument(
                instrument_id,
                instrument,
                Some(row.clone()),
                None,
                None,
                force_instrument_update,
            );
        }

        Ok(Some(instrument_id))
    }

    fn cache_occ_listing(
        &self,
        instrument: InstrumentAny,
        row: &ContractDetailsWithLastTrade,
        force: bool,
    ) -> anyhow::Result<()> {
        let instrument_id = instrument.id();
        let contract = &row.details.contract;
        // Hold the conId entry until the definition is visible to competing loads.
        let entry = self
            .contract_id_to_instrument_id
            .entry(contract.contract_id);
        let takes_ownership = match &entry {
            Entry::Occupied(owner) if self.holds_other(*owner.get(), instrument_id) => {
                anyhow::ensure!(
                    self.instruments.contains_key(&instrument_id),
                    "IB contract ID {} is held by {}, so {instrument_id} is not loaded",
                    contract.contract_id,
                    owner.get(),
                );
                false
            }
            _ => true,
        };

        self.store_instrument(instrument, Some(row.clone()), None, None, force);

        if takes_ownership {
            entry.insert(instrument_id);
        }

        Ok(())
    }

    pub(crate) fn instrument_id_from_contract(
        &self,
        contract: &Contract,
        venue: Venue,
    ) -> anyhow::Result<InstrumentId> {
        self.symbology.instrument_id(contract, Some(venue))
    }

    pub(super) fn cache_instrument(
        &self,
        instrument_id: InstrumentId,
        instrument: InstrumentAny,
        details: Option<ContractDetailsWithLastTrade>,
        contract: Option<Contract>,
        price_magnifier: Option<i32>,
        force_instrument_update: bool,
    ) -> bool {
        let owner_contract = details
            .as_ref()
            .map(|row| &row.details.contract)
            .or(contract.as_ref())
            .cloned();
        let Some(updated) = self.store_instrument(
            instrument,
            details,
            contract,
            price_magnifier,
            force_instrument_update,
        ) else {
            return false;
        };

        if let Some(contract) = &owner_contract {
            self.cache_contract_owner(contract, instrument_id);
        }

        updated
    }

    fn store_instrument(
        &self,
        instrument: InstrumentAny,
        details: Option<ContractDetailsWithLastTrade>,
        contract: Option<Contract>,
        price_magnifier: Option<i32>,
        force: bool,
    ) -> Option<bool> {
        let instrument_id = instrument.id();
        let updated = self.store_instrument_definition(instrument, force);

        // The held definition and its routing contract stay together on a cache seed.
        if !updated && self.contracts.contains_key(&instrument_id) {
            return None;
        }

        if let Some(row) = details {
            let details = &row.details;
            self.contracts
                .insert(instrument_id, details.contract.clone());
            self.price_magnifiers.insert(
                instrument_id,
                normalize_price_magnifier(details.price_magnifier),
            );
            self.contract_details.insert(instrument_id, row);
        } else if let Some(contract) = contract {
            self.contracts.insert(instrument_id, contract);
        }

        if let Some(price_magnifier) = price_magnifier {
            self.price_magnifiers
                .insert(instrument_id, normalize_price_magnifier(price_magnifier));
        }

        Some(updated)
    }

    pub(super) fn store_instrument_definition(
        &self,
        mut instrument: InstrumentAny,
        force: bool,
    ) -> bool {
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

    pub(super) fn cache_contract_owner(
        &self,
        contract: &Contract,
        instrument_id: InstrumentId,
    ) -> InstrumentId {
        if !contract_id_identifies(contract) {
            return instrument_id;
        }

        match self
            .contract_id_to_instrument_id
            .entry(contract.contract_id)
        {
            Entry::Occupied(owner)
                if self.holds_other(*owner.get(), instrument_id)
                    && (self.occ_listing_loaded_by_id(instrument_id)
                        || self.occ_listing_loaded_by_id(*owner.get())) =>
            {
                *owner.get()
            }
            entry => {
                entry.insert(instrument_id);
                instrument_id
            }
        }
    }

    fn holds_other(&self, owner: InstrumentId, instrument_id: InstrumentId) -> bool {
        owner != instrument_id && self.instruments.contains_key(&owner)
    }

    // Position reports leave out forex pairs, so an absent report does not mean a pair is flat
    pub(crate) fn has_position_report_coverage(&self, instrument_id: InstrumentId) -> bool {
        !self.has_conflicting_occ_listing_owner(instrument_id)
            && self
                .instrument_id_to_ib_contract(&instrument_id)
                .is_none_or(|contract| contract.security_type != Some(SecurityType::ForexPair))
    }

    pub(crate) fn has_conflicting_occ_listing_owner(&self, instrument_id: InstrumentId) -> bool {
        self.conflicting_occ_listing_owner(instrument_id).is_some()
    }

    pub(crate) fn conflicting_occ_execution_owner(
        &self,
        instrument_id: InstrumentId,
    ) -> Option<(InstrumentId, i32, InstrumentId)> {
        if let Ok(legs) = parse_spread_instrument_id_to_legs(&instrument_id) {
            return legs.into_iter().find_map(|(leg_id, _)| {
                let (contract_id, owner) = self.conflicting_occ_listing_owner(leg_id)?;
                Some((leg_id, contract_id, owner))
            });
        }

        let (contract_id, owner) = self.conflicting_occ_listing_owner(instrument_id)?;
        Some((instrument_id, contract_id, owner))
    }

    pub(super) fn conflicting_occ_listing_owner(
        &self,
        instrument_id: InstrumentId,
    ) -> Option<(i32, InstrumentId)> {
        self.conflicting_listing_owner(instrument_id)
            .filter(|(_, owner)| {
                self.occ_listing_loaded_by_id(instrument_id)
                    || self.occ_listing_loaded_by_id(*owner)
            })
    }

    pub(super) fn conflicting_listing_owner(
        &self,
        instrument_id: InstrumentId,
    ) -> Option<(i32, InstrumentId)> {
        let contract_id = self.contracts.get(&instrument_id)?.contract_id;
        let owner = self.get_instrument_id_by_contract_id(contract_id)?;
        (contract_id != 0 && owner != instrument_id).then_some((contract_id, owner))
    }

    fn occ_listing_loaded_by_id(&self, instrument_id: InstrumentId) -> bool {
        self.instruments
            .get(&instrument_id)
            .is_some_and(|instrument| is_occ_listing_loaded_by_id(instrument.value()))
    }

    pub(crate) fn has_qualified_occ_listing(&self, instrument_id: InstrumentId) -> bool {
        let Some(contract_id) = self
            .contracts
            .get(&instrument_id)
            .filter(|contract| identifies_occ_listing(contract, instrument_id))
            .map(|contract| contract.contract_id)
        else {
            return false;
        };

        self.occ_listing_loaded_by_id(instrument_id)
            || self.contracts.iter().any(|entry| {
                entry.contract_id == contract_id && self.occ_listing_loaded_by_id(*entry.key())
            })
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

    /// Batch load multiple instrument IDs.
    ///
    /// This method fetches and caches contract details for multiple instrument IDs in parallel.
    /// With `force_instrument_update`, instruments already held are fetched again.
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
        force_instrument_update: bool,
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
                        if let Some(contract_details) = self.contract_details.get(instrument_id)
                            && let Some(security_type) =
                                &contract_details.details.contract.security_type
                            && security_type
                                .to_string()
                                .to_uppercase()
                                .contains(&filter.to_uppercase())
                        {
                            return true;
                        }
                    }

                    false
                })
                .collect()
        } else {
            instrument_ids
        };

        let filtered_count = filtered_ids.len();
        for instrument_id in filtered_ids {
            match self
                .fetch_contract_details(client, instrument_id, force_instrument_update, None)
                .await
            {
                Ok(()) => loaded_ids.push(instrument_id),
                Err(e) => {
                    log::warn!("Failed to load instrument {instrument_id}: {e}");
                }
            }
        }

        log::debug!(
            "Batch loaded {} instruments ({} after filtering)",
            loaded_ids.len(),
            filtered_count
        );

        // Save cache if cache_path is configured
        if !loaded_ids.is_empty()
            && let Some(ref cache_path) = self.config.cache_path
            && let Err(e) = self.save_cache(cache_path).await
        {
            log::warn!("Failed to save instrument cache to {cache_path}: {e}");
        }

        Ok(loaded_ids)
    }

    pub(super) fn parse_contract_detail(
        &self,
        row: &ContractDetailsWithLastTrade,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        let details = &row.details;
        let mut instrument = parse_ib_contract_with_last_trade_zone(
            details,
            last_trade_zone(row.last_trade.as_ref()),
            instrument_id,
            self.config.futures_year_digits,
        )?;

        if let InstrumentAny::OptionContract(option) = &mut instrument
            && details.underlying_contract_id != 0
        {
            option.underlying_instrument_id =
                self.get_instrument_id_by_contract_id(details.underlying_contract_id);
        }

        Ok(instrument)
    }
}

pub(super) fn identifies_occ_listing(contract: &Contract, instrument_id: InstrumentId) -> bool {
    contract.security_type == Some(SecurityType::Option)
        && contract.local_symbol == instrument_id.symbol.as_str()
        && is_canonical_occ_option_symbol(&contract.local_symbol)
}

fn is_occ_listing_outside_opra(instrument_id: InstrumentId) -> bool {
    instrument_id.venue.as_str() != "OPRA"
        && is_canonical_occ_option_symbol(instrument_id.symbol.as_str())
}

pub(super) fn is_occ_listing_loaded_by_id(instrument: &InstrumentAny) -> bool {
    is_occ_listing_outside_opra(instrument.id())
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

pub(super) async fn contract_rows(
    client: &ibapi::Client,
    contract: &Contract,
    timeout: Duration,
) -> (Vec<ContractDetailsWithLastTrade>, Result<(), ibapi::Error>) {
    let mut subscription = match client
        .contract_details(contract)
        .subscribe_with_last_trade()
        .await
    {
        Ok(subscription) => subscription,
        Err(e) => return (Vec::new(), Err(e)),
    };

    match subscription.collect_until(timeout, |_| false).await {
        Ok(rows) => (rows, Ok(())),
        Err(e) => (e.rows, Err(e.error)),
    }
}
