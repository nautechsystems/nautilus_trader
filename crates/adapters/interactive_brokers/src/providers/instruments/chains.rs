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

use ibapi::contracts::{ExpirationDate, LegAction, LegBuilder};

use super::{
    contracts::{contract_rows, identifies_occ_listing, is_no_security_definition},
    *,
};
use crate::common::symbology::is_canonical_occ_option_symbol;

// The option queries one load had answered in full, with their rows. An option query names no
// underlying future, so the futures of a chain send equal ones
pub(super) type AnsweredOptionQueries = Vec<(Contract, Vec<ContractDetailsWithLastTrade>)>;

impl InteractiveBrokersInstrumentProvider {
    pub(super) fn resolve_spread_instrument_id_for_contract(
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
    /// is invalid.
    pub fn spread_instrument_id_for_contract(
        &self,
        contract: &Contract,
    ) -> anyhow::Result<InstrumentId> {
        self.spread_instrument_id_with_cached_definitions(contract, None)
    }

    pub(crate) fn spread_instrument_id_with_cached_definitions(
        &self,
        contract: &Contract,
        cache: Option<&Cache>,
    ) -> anyhow::Result<InstrumentId> {
        anyhow::ensure!(
            !contract.combo_legs.is_empty(),
            "Cannot resolve BAG contract without combo legs or cached contract ID"
        );

        let mut contract_legs: Vec<_> = contract
            .combo_legs
            .iter()
            .map(|leg| {
                (
                    leg.contract_id,
                    IbAction::from(leg.action).signed_multiplier() * leg.ratio,
                )
            })
            .collect();
        let mapped = self.spread_instrument_id_for_mapped_legs(&contract_legs);
        if let Ok(id) = mapped.as_ref()
            && self.instruments.contains_key(id)
        {
            if let Some((leg, contract_id, owner)) = self.conflicting_occ_execution_owner(*id) {
                anyhow::bail!(
                    "Cannot reconcile IB BAG {id}: {leg} has contract ID {contract_id}, reported under {owner}"
                );
            }
            return Ok(*id);
        }

        contract_legs.sort_unstable();
        if let Some(id) = self.cached_spread_instrument_id(&contract_legs, cache) {
            for (leg, _) in parse_spread_instrument_id_to_legs(&id)? {
                // Reject a legacy OCC conflict if the mapped legs cannot form a spread.
                let conflict =
                    if mapped.is_err() && is_canonical_occ_option_symbol(leg.symbol.as_str()) {
                        self.conflicting_listing_owner(leg)
                    } else {
                        self.conflicting_occ_listing_owner(leg)
                    };

                if let Some((contract_id, owner)) = conflict {
                    anyhow::bail!(
                        "Cannot reconcile IB BAG {id}: {leg} has contract ID {contract_id}, reported under {owner}"
                    );
                }
            }
        }

        mapped
    }

    fn spread_instrument_id_for_mapped_legs(
        &self,
        contract_legs: &[(i32, i32)],
    ) -> anyhow::Result<InstrumentId> {
        let legs = contract_legs
            .iter()
            .map(|&(contract_id, ratio)| {
                let instrument_id = self
                    .get_instrument_id_by_contract_id(contract_id)
                    .with_context(|| {
                        format!(
                            "Cannot resolve BAG leg con_id {contract_id} to cached instrument ID"
                        )
                    })?;
                Ok((instrument_id, ratio))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        create_spread_instrument_id(&legs)
            .context("Failed to create spread instrument ID from BAG combo legs")
    }

    fn cached_spread_instrument_id(
        &self,
        contract_legs: &[(i32, i32)],
        cache: Option<&Cache>,
    ) -> Option<InstrumentId> {
        let mut spread_ids: ahash::AHashSet<_> = self
            .instruments
            .iter()
            .filter(|entry| entry.value().is_spread())
            .map(|entry| *entry.key())
            .collect();

        if let Some(cache) = cache {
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
                .map(|(id, ratio)| Some((self.contracts.get(id)?.contract_id, *ratio)))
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

    /// Fetch a spread instrument by loading its individual legs.
    ///
    /// Parses the spread instrument ID to extract leg tuples, loads each leg, and then creates
    /// the spread instrument.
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
        self.fetch_spread_instrument_with_deadline(
            client,
            spread_instrument_id,
            force_instrument_update,
            filters,
            None,
        )
        .await
    }

    pub(crate) async fn fetch_spread_instrument_before(
        &self,
        client: &ibapi::Client,
        spread_id: InstrumentId,
        force: bool,
        filters: Option<HashMap<String, String>>,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<bool> {
        self.fetch_spread_instrument_with_deadline(
            client,
            spread_id,
            force,
            filters,
            Some(deadline),
        )
        .await
    }

    async fn fetch_spread_instrument_with_deadline(
        &self,
        client: &ibapi::Client,
        spread_instrument_id: InstrumentId,
        force_instrument_update: bool,
        filters: Option<HashMap<String, String>>,
        deadline: Option<tokio::time::Instant>,
    ) -> anyhow::Result<bool> {
        if !force_instrument_update && self.instruments.contains_key(&spread_instrument_id) {
            log::debug!("Spread instrument {spread_instrument_id} already cached");
            return Ok(true);
        }

        let leg_tuples = parse_spread_instrument_id_to_legs(&spread_instrument_id)
            .context("Failed to parse spread instrument ID to leg tuples")?;

        if leg_tuples.is_empty() {
            log::error!("Spread instrument {spread_instrument_id} has no legs");
            return Ok(false);
        }

        log::debug!(
            "Loading spread instrument {} with {} legs",
            spread_instrument_id,
            leg_tuples.len()
        );

        // First, load all individual leg instruments to get their contract details
        let mut leg_contract_details = Vec::new();
        let exchange_override = filters.as_ref().is_some_and(|f| f.contains_key("exchange"));

        for (leg_instrument_id, ratio) in &leg_tuples {
            log::debug!("Loading leg instrument: {leg_instrument_id} (ratio: {ratio})");

            if force_instrument_update || !self.contract_details.contains_key(leg_instrument_id) {
                let held =
                    self.instrument_id_to_ib_contract(leg_instrument_id)
                        .filter(|contract| {
                            contract_id_identifies(contract)
                                && (!force_instrument_update
                                    || (!exchange_override
                                        && !identifies_occ_listing(contract, *leg_instrument_id)))
                        });
                let loaded = if let Some(held) = held {
                    let fetch = self.fetch_held_spread_leg(
                        client,
                        *leg_instrument_id,
                        held,
                        filters.as_ref(),
                        force_instrument_update,
                    );

                    if let Some(deadline) = deadline {
                        anyhow::ensure!(
                            tokio::time::Instant::now() < deadline,
                            "Timed out loading IB spread {spread_instrument_id}"
                        );
                        tokio::time::timeout_at(deadline, fetch)
                            .await
                            .with_context(|| {
                                format!("Timed out loading IB spread {spread_instrument_id}")
                            })?
                    } else {
                        fetch.await
                    }
                } else {
                    self.fetch_spread_leg_by_instrument_id(
                        client,
                        *leg_instrument_id,
                        force_instrument_update,
                        filters.clone(),
                        None,
                    )
                    .await
                };
                loaded.with_context(|| {
                    format!("Failed to load leg instrument: {leg_instrument_id}")
                })?;
            }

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

        self.cache_spread_instrument(spread_instrument_id, &leg_contract_details)?;

        log::debug!("Successfully loaded spread instrument {spread_instrument_id}");
        Ok(true)
    }

    async fn fetch_held_spread_leg(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        held: Contract,
        filters: Option<&HashMap<String, String>>,
        force: bool,
    ) -> anyhow::Result<()> {
        let mut request = self.request_contract(&instrument_id, held);
        if let Some(exchange) = filters.and_then(|filters| filters.get("exchange")) {
            request.exchange = Exchange::from(exchange.as_str());
        }
        let rows = client
            .contract_details(&request)
            .fetch_with_last_trade()
            .await?;

        if force && rows.is_empty() {
            return self
                .fetch_spread_leg_by_instrument_id(
                    client,
                    instrument_id,
                    force,
                    filters.cloned(),
                    Some(request.contract_id),
                )
                .await;
        }
        let row = self.held_spread_leg_row(instrument_id, request.contract_id, &rows)?;
        if force {
            self.process_contract_detail(row, Some(instrument_id.venue), true)?;
            return Ok(());
        }

        let mut row = row.clone();
        row.details.contract.exchange = request.exchange;
        self.price_magnifiers.insert(
            instrument_id,
            normalize_price_magnifier(row.details.price_magnifier),
        );
        self.contract_details.insert(instrument_id, row);
        Ok(())
    }

    // Builds the spread instrument and its BAG contract from the legs and caches both. TWS gives
    // every combo on an exchange the same placeholder contract ID, so the legs identify a spread
    // and its contract ID is never cached
    fn cache_spread_instrument(
        &self,
        spread_instrument_id: InstrumentId,
        leg_contract_details: &[(ContractDetailsWithLastTrade, i32)],
    ) -> anyhow::Result<()> {
        // TWS rejects leg ratios with a common factor, and dividing them would change the size
        // of each spread unit the instrument ID names
        let mut legs = leg_contract_details.iter().map(|(row, ratio)| {
            let action = if *ratio > 0 {
                LegAction::Buy
            } else {
                LegAction::Sell
            };
            (&row.details.contract, action, *ratio)
        });
        let (first, action, ratio) = legs.next().with_context(|| {
            format!("Cannot build the BAG contract of {spread_instrument_id} without legs")
        })?;
        let add_leg = |leg: LegBuilder, contract: &Contract, ratio: i32| {
            leg.ratio(ratio.checked_abs().unwrap_or(ratio))
                .on_exchange(contract.exchange.clone())
                .done()
        };
        let spread = Contract::spread_from_legs().in_currency(first.currency.clone());
        let mut spread = add_leg(spread.leg(first, action), first, ratio);
        for (contract, action, ratio) in legs {
            spread = add_leg(spread.leg(contract, action), contract, ratio);
        }
        let bag_contract = spread
            .build()
            .map_err(ibapi::Error::from)
            .with_context(|| format!("Cannot build the BAG contract of {spread_instrument_id}"))?;

        let timestamp = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();
        let leg_details: Vec<_> = leg_contract_details
            .iter()
            .map(|(row, _)| (&row.details, last_trade_zone(row.last_trade.as_ref())))
            .collect();
        let spread_instrument = parse_spread_instrument_any(
            spread_instrument_id,
            &leg_details,
            Some(&bag_contract),
            Some(timestamp),
        )
        .context("Failed to parse spread instrument")?;

        self.instruments
            .insert(spread_instrument_id, spread_instrument);
        self.contracts.insert(spread_instrument_id, bag_contract);

        if let Some((first_details, _)) = leg_contract_details.first() {
            self.price_magnifiers
                .insert(spread_instrument_id, first_details.details.price_magnifier);
        }

        Ok(())
    }
}

// Returns the contract months of the option queries for expiries in [`lower`, `upper`]
// (`YYYYMMDD`), from today when `lower` is unset. A futures option's contract month can follow
// its expiry month (CBOT's January corn options expire in December), so a futures window takes
// one more month
fn option_query_months(
    lower: Option<&str>,
    upper: &str,
    futures: bool,
) -> anyhow::Result<Vec<ContractMonth>> {
    let parse = |text: &str| {
        jiff::civil::Date::strptime("%Y%m%d", text)
            .with_context(|| format!("Invalid option expiry bound {text}"))
    };
    let first = match lower {
        Some(lower) => parse(lower)?,
        None => Offset::UTC.to_datetime(Timestamp::now()).date(),
    }
    .first_of_month();
    let mut last = parse(upper)?.first_of_month();
    if futures {
        last = last.checked_add(Span::new().months(1))?;
    }

    let mut months = Vec::new();
    let mut month = first;
    while month <= last {
        months.push(ContractMonth::new(
            u16::try_from(month.year())?,
            u8::try_from(month.month())?,
        )?);
        month = month.checked_add(Span::new().months(1))?;
    }
    Ok(months)
}

impl InteractiveBrokersInstrumentProvider {
    /// Fetch option chain for a given underlying contract with expiry filtering.
    ///
    /// Uses month requests for bounded ranges and an undated request if there is no upper bound.
    /// When both requested bounds specify the same in-range stock or index option date, requests
    /// that date first and retries its month if the dated request fails with a non-connection error.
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
        self.fetch_option_chain_rows(
            client,
            underlying,
            expiry_min,
            expiry_max,
            option_chain_exchange,
            None,
            &mut AnsweredOptionQueries::new(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn fetch_option_chain_rows(
        &self,
        client: &ibapi::Client,
        underlying: &Contract,
        expiry_min: Option<&str>,
        expiry_max: Option<&str>,
        option_chain_exchange: Option<&str>,
        mut data_request: Option<(&mut ContractSpecLoad, bool, Duration)>,
        answered: &mut AnsweredOptionQueries,
    ) -> anyhow::Result<usize> {
        let exchange = option_chain_exchange.unwrap_or_else(|| underlying.exchange.as_str());
        log::debug!(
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

        let now = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();
        let config_min = expiry_bound_from_days(self.config.min_expiry_days);
        let config_max = expiry_bound_from_days(self.config.max_expiry_days);
        let (lower, upper) = if data_request.is_some() {
            (expiry_min, expiry_max)
        } else {
            let lower = expiry_min.max(config_min.as_deref());
            let upper = match (expiry_max, config_max.as_deref()) {
                (Some(max), Some(config_max)) => Some(max.min(config_max)),
                (max, config_max) => max.or(config_max),
            };
            (lower, upper)
        };
        let verify_snapshot = data_request.is_some();

        let expiry_in_range = |text: &str| {
            if lower.is_some_and(|min| text < min) || upper.is_some_and(|max| text > max) {
                return false;
            }

            if verify_snapshot {
                return true;
            }
            let expiry_ns = expiry_timestring_to_unix_nanos(text, None).unwrap_or(now);
            let days_until_expiry =
                (expiry_ns.as_u64().saturating_sub(now.as_u64())) / (24 * 60 * 60 * 1_000_000_000);
            self.config
                .min_expiry_days
                .is_none_or(|min| days_until_expiry >= u64::from(min))
                && self
                    .config
                    .max_expiry_days
                    .is_none_or(|max| days_until_expiry <= u64::from(max))
        };

        // IB filters expiries by one month at most, and a query without one can take over a
        // minute, so a bounded window is asked month by month
        let futures = underlying.security_type == Some(SecurityType::Future);
        let query = Contract::options_on(underlying)?.on_exchange(exchange);
        let date_query = expiry_min
            .filter(|&date| expiry_max == Some(date))
            .filter(|date| expiry_in_range(date))
            .filter(|_| {
                matches!(
                    underlying.security_type,
                    Some(SecurityType::Stock | SecurityType::Index)
                )
            })
            .and_then(|date| date.parse::<ExpirationDate>().ok())
            .map(|date| query.clone().expiring(date).build());
        let queries: Vec<Contract> = match upper {
            Some(upper) => option_query_months(lower, upper, futures)?
                .into_iter()
                .map(|month| query.clone().expiring_in(month).build())
                .collect(),
            None => vec![query.build()],
        };

        let mut advertised = std::collections::BTreeSet::new();

        if let Some((load, _, timeout)) = data_request.as_mut() {
            let (rows, completion) =
                option_chain_snapshot(client, underlying, exchange, *timeout).await;
            advertised.extend(
                rows.into_iter()
                    .filter(|row| row.exchange.as_str() == exchange)
                    .flat_map(|row| row.expirations)
                    .map(|expiry| expiry.to_string())
                    .filter(|expiry| expiry_in_range(expiry)),
            );

            if let Err(e) = completion {
                load.failures.push(format!(
                    "Failed to receive option chain expirations for {}.{exchange}: {e}",
                    underlying.symbol
                ));
            }
        }

        let mut total_loaded = 0;

        for query in queries {
            let expiry = expiry_text(&query.last_trade_date_or_contract_month);
            let (rows, completion) = if let Some((load, _, timeout)) = data_request.as_mut() {
                if let Some(date) = date_query.as_ref() {
                    let (mut rows, completion) =
                        option_contract_rows(client, date, *timeout, answered).await;

                    match completion {
                        Err(e) if !e.is_connection_lost() => {
                            if !rows.is_empty() {
                                load.failures.push(format!(
                                    "Incomplete dated option contract download: {e}"
                                ));
                            }
                            let (mut fallback, completion) =
                                option_contract_rows(client, &query, *timeout, answered).await;
                            rows.append(&mut fallback);
                            (rows, completion)
                        }
                        completion => (rows, completion),
                    }
                } else {
                    option_contract_rows(client, &query, *timeout, answered).await
                }
            } else {
                match fetch_option_contract_details(client, &query, date_query.as_ref(), answered)
                    .await
                {
                    Ok(rows) => (rows, Ok(())),
                    Err(e)
                        if e.is_connection_lost()
                            || matches!(
                                e,
                                ibapi::Error::Shutdown | ibapi::Error::ConnectionFailed
                            ) =>
                    {
                        return Err(e).context("Failed to fetch option contract details");
                    }
                    Err(e) => (Vec::new(), Err(e)),
                }
            };
            let force = data_request.as_ref().is_some_and(|(_, force, _)| *force);

            for row in rows {
                let details = &row.details;
                if details.underlying_contract_id != underlying.contract_id {
                    continue;
                }
                let expiry = expiry_text(&details.contract.last_trade_date_or_contract_month);
                if !expiry_in_range(&expiry) {
                    continue;
                }
                advertised.remove(&expiry);
                let contract_id = details.contract.contract_id;
                if !force && let Some(id) = self.get_instrument_id_by_contract_id(contract_id) {
                    if let Some((load, _, _)) = data_request.as_mut() {
                        load.instrument_ids.push(id);
                    }
                    continue;
                }

                match self.process_contract_detail(&row, None, force) {
                    Ok(Some(id)) => {
                        total_loaded += 1;

                        if let Some((load, _, _)) = data_request.as_mut() {
                            load.instrument_ids.push(id);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let failure = format!(
                            "Failed to load option {contract_id} for expiry {expiry}: {e:#}"
                        );
                        log::warn!("{failure}");

                        if let Some((load, _, _)) = data_request.as_mut() {
                            load.failures.push(failure);
                        }
                    }
                }
            }

            if let Err(e) = completion {
                let failure =
                    format!("Failed to fetch option contract details for expiry {expiry:?}: {e}");
                log::warn!("{failure}");

                if let Some((load, _, _)) = data_request.as_mut() {
                    load.failures.push(failure);
                }
            }
        }

        if let Some((load, _, _)) = data_request {
            for expiry in advertised {
                load.failures.push(format!(
                    "No option contract details for {}.{exchange} expiry {expiry} matched underlying {}",
                    underlying.symbol, underlying.contract_id,
                ));
            }
        }

        log::debug!(
            "Successfully loaded {} option instruments from chain for {}.{}",
            total_loaded,
            underlying.symbol.as_str(),
            exchange,
        );

        // Save cache if cache_path is configured
        if total_loaded > 0
            && let Some(ref cache_path) = self.config.cache_path
            && let Err(e) = self.save_cache(cache_path).await
        {
            log::warn!("Failed to save instrument cache to {cache_path}: {e}");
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
        self.fetch_futures_chain_ids(
            client,
            symbol,
            exchange,
            currency,
            trading_class,
            include_expired,
            min_expiry_days,
            max_expiry_days,
        )
        .await
        .map(|(_, loaded)| loaded)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn fetch_futures_chain_ids(
        &self,
        client: &ibapi::Client,
        symbol: &str,
        exchange: &str,
        currency: &str,
        trading_class: Option<&str>,
        include_expired: bool,
        min_expiry_days: Option<u32>,
        max_expiry_days: Option<u32>,
    ) -> anyhow::Result<(Vec<InstrumentId>, usize)> {
        log::debug!(
            "Building futures chain for {}.{} (currency={}, trading_class={:?}, include_expired={}, min_days={:?}, max_days={:?}, config_min_days={:?}, config_max_days={:?})",
            symbol,
            exchange,
            currency,
            trading_class,
            include_expired,
            min_expiry_days,
            max_expiry_days,
            self.config.min_expiry_days,
            self.config.max_expiry_days,
        );

        let mut futures_contract = Contract::futures(symbol)
            .on_exchange(exchange)
            .in_currency(currency)
            .any_month()
            .build();
        futures_contract.trading_class = trading_class.unwrap_or_default().to_string();
        futures_contract.include_expired = include_expired;
        futures_contract.strike = Some(f64::MAX);

        let details_vec = client
            .contract_details(&futures_contract)
            .fetch_with_last_trade()
            .await
            .context("Failed to fetch futures chain from IB")?;

        log::debug!(
            "Received {} raw futures contract details for {}.{}",
            details_vec.len(),
            symbol,
            exchange,
        );

        let mut ids = Vec::new();
        let mut total_loaded = 0;
        let lower = expiry_bound_from_days(min_expiry_days.or(self.config.min_expiry_days));
        let upper = expiry_bound_from_days(max_expiry_days.or(self.config.max_expiry_days));

        for row in details_vec {
            let details = &row.details;
            let contract_id = details.contract.contract_id;

            if let Some(security_type) = &details.contract.security_type
                && self.is_filtered_sec_type(&security_type.to_string())
            {
                continue;
            }

            if details.contract.last_trade_date_or_contract_month.is_some() {
                let expiry = expiry_text(&details.contract.last_trade_date_or_contract_month);
                if lower.as_ref().is_some_and(|bound| &expiry < bound)
                    || upper.as_ref().is_some_and(|bound| &expiry > bound)
                {
                    continue;
                }
            }

            if let Some(id) = self.get_instrument_id_by_contract_id(contract_id) {
                ids.push(id);
                continue;
            }

            match self.process_contract_detail(&row, None, false) {
                Ok(Some(instrument_id)) => {
                    ids.push(instrument_id);
                    total_loaded += 1;
                }
                Ok(None) => {}
                Err(e) => {
                    log::warn!("Failed to parse futures instrument: {e}");
                }
            }
        }

        log::debug!("Successfully loaded {total_loaded} futures instruments from chain");

        // Save cache if cache_path is configured
        if total_loaded > 0
            && let Some(ref cache_path) = self.config.cache_path
            && let Err(e) = self.save_cache(cache_path).await
        {
            log::warn!("Failed to save instrument cache to {cache_path}: {e}");
        }

        Ok((ids, total_loaded))
    }

    /// Fetch and cache a BAG (spread) contract.
    ///
    /// This method loads each leg from the BAG contract's `combo_legs` and builds the spread
    /// instrument from the legs. TWS serves no contract details for a BAG, and it gives every
    /// combo on an exchange the same contract ID, so the BAG contract ID is not cached.
    ///
    /// # Returns
    ///
    /// Returns the number of spread instruments loaded (0 or 1).
    ///
    /// # Errors
    ///
    /// Returns an error if fetching fails or IB returns no contract details for a leg.
    ///
    /// # Notes
    ///
    /// Loads every leg instrument from `combo_legs` and creates the spread instrument.
    pub async fn fetch_bag_contract(
        &self,
        client: &ibapi::Client,
        bag_contract: &Contract,
    ) -> anyhow::Result<usize> {
        if bag_contract.security_type != Some(SecurityType::Spread)
            || bag_contract.combo_legs.is_empty()
        {
            anyhow::bail!(
                "Invalid BAG contract: must have security_type=Spread and non-empty combo_legs"
            );
        }

        log::debug!(
            "Loading BAG contract with {} legs",
            bag_contract.combo_legs.len()
        );

        // First, load all individual leg instruments and collect their details
        let mut leg_contract_details = Vec::new();
        let mut leg_tuples = Vec::new();

        for combo_leg in &bag_contract.combo_legs {
            let leg_contract_id = combo_leg.contract_id;
            let cached_leg = || {
                self.get_instrument_id_by_contract_id(leg_contract_id)
                    .and_then(|id| {
                        self.contract_details
                            .get(&id)
                            .map(|entry| entry.value().clone())
                    })
                    .filter(|row| row.details.contract.contract_id == leg_contract_id)
            };
            let row = client
                .contract_details(&combo_leg_details_query(leg_contract_id))
                .fetch_with_last_trade()
                .await
                .map(|rows| {
                    rows.into_iter()
                        .find(|row| row.details.contract.contract_id == leg_contract_id)
                        .or_else(cached_leg)
                })
                .or_else(|e| {
                    if is_no_security_definition(&e)
                        && let Some(details) = cached_leg()
                    {
                        Ok(Some(details))
                    } else {
                        Err(e)
                    }
                })
                .with_context(|| {
                    format!("Failed to fetch contract details for BAG leg conId {leg_contract_id}")
                })?
                .with_context(|| {
                    format!("No contract details returned for BAG leg conId {leg_contract_id}")
                })?;

            let leg_details = &row.details;
            let leg_instrument_id =
                if let Some(cached_id) = self.contract_id_to_instrument_id.get(&leg_contract_id) {
                    *cached_id.value()
                } else {
                    let leg_venue = self
                        .determine_venue(&leg_details.contract, Some(leg_details))
                        .with_context(|| {
                            format!("IB leg contract {leg_contract_id} names no exchange")
                        })?;
                    let leg_instrument_id = self
                        .symbology
                        .instrument_id(&leg_details.contract, Some(leg_venue))
                        .context("Failed to convert leg contract to instrument ID")?;

                    let leg_instrument = self
                        .parse_contract_detail(&row, leg_instrument_id)
                        .context("Failed to parse leg instrument")?;

                    self.instruments.insert(leg_instrument_id, leg_instrument);
                    self.contract_details.insert(leg_instrument_id, row.clone());
                    self.contracts
                        .insert(leg_instrument_id, leg_details.contract.clone());
                    self.price_magnifiers
                        .insert(leg_instrument_id, leg_details.price_magnifier);

                    self.cache_contract_owner(&leg_details.contract, leg_instrument_id)
                };

            let ratio = IbAction::from(combo_leg.action).signed_multiplier() * combo_leg.ratio;

            leg_contract_details.push((row, ratio));
            leg_tuples.push((leg_instrument_id, ratio));
        }

        let spread_instrument_id = create_spread_instrument_id(&leg_tuples)
            .context("Failed to create spread instrument ID from leg tuples")?;

        if self.instruments.contains_key(&spread_instrument_id) {
            log::debug!("Spread instrument {spread_instrument_id} already cached");
            return Ok(0);
        }

        self.cache_spread_instrument(spread_instrument_id, &leg_contract_details)?;

        log::debug!(
            "Successfully loaded spread instrument {} with {} legs",
            spread_instrument_id,
            leg_tuples.len()
        );

        // Save cache if cache_path is configured
        if let Some(ref cache_path) = self.config.cache_path
            && let Err(e) = self.save_cache(cache_path).await
        {
            log::warn!("Failed to save instrument cache to {cache_path}: {e}");
        }

        Ok(1)
    }
}

async fn option_chain_snapshot(
    client: &ibapi::Client,
    underlying: &Contract,
    exchange: &str,
    timeout: Duration,
) -> (Vec<ibapi::contracts::OptionChain>, Result<(), ibapi::Error>) {
    let Some(security_type) = underlying.security_type.clone() else {
        return (
            Vec::new(),
            Err(ibapi::Error::InvalidArgument(
                "Missing option underlying security type".to_string(),
            )),
        );
    };
    let request = if security_type == SecurityType::Future {
        client.futures_option_chain(underlying.symbol.clone(), underlying.contract_id, exchange)
    } else {
        client.option_chain(
            underlying.symbol.clone(),
            security_type,
            underlying.contract_id,
        )
    };
    let mut subscription = match request.subscribe().await {
        Ok(subscription) => subscription,
        Err(e) => return (Vec::new(), Err(e)),
    };

    match subscription.collect_until(timeout, |_| false).await {
        Ok(rows) => (rows, Ok(())),
        Err(e) => (e.rows, Err(e.error)),
    }
}

fn answered_rows(
    answered: &AnsweredOptionQueries,
    query: &Contract,
) -> Option<Vec<ContractDetailsWithLastTrade>> {
    answered
        .iter()
        .find(|(sent, _)| sent == query)
        .map(|(_, rows)| rows.clone())
}

async fn option_contract_rows(
    client: &ibapi::Client,
    query: &Contract,
    timeout: Duration,
    answered: &mut AnsweredOptionQueries,
) -> (Vec<ContractDetailsWithLastTrade>, Result<(), ibapi::Error>) {
    if let Some(rows) = answered_rows(answered, query) {
        return (rows, Ok(()));
    }

    let (rows, completion) = contract_rows(client, query, timeout).await;
    if completion.is_ok() {
        answered.push((query.clone(), rows.clone()));
    }
    (rows, completion)
}

async fn fetch_option_contract_details(
    client: &ibapi::Client,
    query: &Contract,
    date_query: Option<&Contract>,
    answered: &mut AnsweredOptionQueries,
) -> Result<Vec<ContractDetailsWithLastTrade>, ibapi::Error> {
    if let Some(date_query) = date_query {
        match request_option_contract_details(client, date_query, answered).await {
            Err(e) if !e.is_connection_lost() => {
                let expiry = expiry_text(&date_query.last_trade_date_or_contract_month);
                log::warn!("Failed to fetch option contract details for date {expiry:?}: {e}");
            }
            result => return result,
        }
    }

    request_option_contract_details(client, query, answered).await
}

async fn request_option_contract_details(
    client: &ibapi::Client,
    query: &Contract,
    answered: &mut AnsweredOptionQueries,
) -> Result<Vec<ContractDetailsWithLastTrade>, ibapi::Error> {
    if let Some(rows) = answered_rows(answered, query) {
        return Ok(rows);
    }

    let expiry = expiry_text(&query.last_trade_date_or_contract_month);
    let symbol = query.symbol.as_str();
    let exchange = query.exchange.as_str();
    log::debug!("Requesting option contract details for {symbol}.{exchange} expiry {expiry:?}");

    let details = client
        .contract_details(query)
        .fetch_with_last_trade()
        .await?;
    log::debug!(
        "Received {} raw option contract details for {symbol}.{exchange} expiry {expiry:?}",
        details.len(),
    );
    answered.push((query.clone(), details.clone()));
    Ok(details)
}

/// Returns the contract details query for a combo leg: its contract ID alone, with no security
/// type or exchange, which TWS resolves to the leg whatever its type.
fn combo_leg_details_query(contract_id: i32) -> Contract {
    Contract {
        contract_id,
        security_type: None,
        exchange: Exchange::from(""),
        currency: ibapi::contracts::Currency::from(""),
        ..Default::default()
    }
}
