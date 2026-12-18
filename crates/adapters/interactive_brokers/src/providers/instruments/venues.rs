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

use super::*;

impl InteractiveBrokersInstrumentProvider {
    /// Determine venue from contract using provider configuration.
    ///
    /// Uses the config's symbol-to-venue mapping and exchange-to-venue conversion settings.
    ///
    /// # Returns
    ///
    /// The determined venue, or `None` when the contract names no exchange, such as the
    /// contract details of a US Treasury bond.
    pub fn determine_venue(
        &self,
        contract: &Contract,
        contract_details: Option<&ibapi::contracts::ContractDetails>,
    ) -> Option<Venue> {
        if matches!(contract.security_type, Some(SecurityType::Stock)) {
            if let Some(venue) = symbol_mic_venue(contract, &self.config.symbol_to_mic_venue) {
                return named_venue(&venue);
            }
            return named_venue(&self.resolve_stock_exchange_from_contract(contract));
        }

        if !matches!(
            contract.security_type,
            Some(SecurityType::CFD | SecurityType::Commodity)
        ) && symbol_mic_venue(contract, &self.config.symbol_to_mic_venue).is_none()
            && let Some(venue) = self.resolve_cached_exchange_venue(contract)
        {
            return Some(venue);
        }

        let valid_exchanges = contract_details.map(|details| details.valid_exchanges.join(","));
        let venue_str = determine_venue_from_contract(
            contract,
            &self.config.symbol_to_mic_venue,
            self.config.convert_exchange_to_mic_venue,
            valid_exchanges.as_deref(),
        );
        named_venue(&venue_str)
    }

    // Returns the venue the held instruments of the contract's exchange share, so a contract
    // IB reports on an exchange keeps the venue its instruments were loaded under, such as
    // `XCME` for every CME contract after `ESH27.XCME` was loaded. Exchanges whose instruments
    // use more than one venue, and SMART routing, fall back to the configured venue rules.
    fn resolve_cached_exchange_venue(&self, contract: &Contract) -> Option<Venue> {
        let exchange = contract.exchange.as_str();
        if exchange.is_empty() || exchange == "SMART" {
            return None;
        }

        let mut venues: Vec<Venue> = self
            .contract_details
            .iter()
            .filter(|entry| entry.value().details.contract.exchange.as_str() == exchange)
            .map(|entry| entry.key().venue)
            .collect();
        venues.extend(
            self.contracts
                .iter()
                .filter(|entry| entry.value().exchange.as_str() == exchange)
                .map(|entry| entry.key().venue),
        );

        let venue = *venues.first()?;
        venues.iter().all(|other| *other == venue).then_some(venue)
    }

    fn resolve_stock_exchange_from_contract(&self, contract: &Contract) -> String {
        // A stock routed directly to an exchange other than its listing, such as AAPL to ARCA,
        // takes that exchange, so its ID routes there again
        let exchange = contract.exchange.as_str();
        let primary_exchange = contract.primary_exchange.as_str();

        if !matches!(exchange, "" | "SMART")
            && !matches!(primary_exchange, "" | "SMART")
            && exchange != primary_exchange
        {
            return if self.config.convert_exchange_to_mic_venue {
                exchange_to_mic_venue(exchange).unwrap_or_else(|| exchange.to_string())
            } else {
                exchange.to_string()
            };
        }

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

    // Only a cached stock of the symbol names the stock's venue, and only when the cached stocks
    // agree on one: a CFD or continuous future can share the symbol, such as ES.CME against the
    // Eversource stock ES, and AAPL.XNAS and AAPL.IEX leave the venue open
    fn resolve_cached_symbol_venue(&self, contract: &Contract) -> Option<String> {
        let mut venues = self.instruments.iter().filter_map(|entry| {
            let instrument_id = entry.key();
            (matches!(entry.value(), InstrumentAny::Equity(_))
                && instrument_id.symbol.as_str() == contract.symbol.as_str())
            .then_some(instrument_id.venue)
        });
        let venue = venues.next()?;
        venues
            .all(|other| other == venue)
            .then(|| venue.to_string())
    }

    // Loaded IDs routed to different exchanges can share one contract ID, such as AAPL.NASDAQ by
    // SMART and AAPL.IEX to IEX, which maps to only one of them; returns the one whose contract
    // routes to `exchange`
    pub(super) fn routed_instrument_id(
        &self,
        contract_id: i32,
        exchange: &str,
        mapped_id: InstrumentId,
    ) -> Option<InstrumentId> {
        if exchange.is_empty() {
            return None;
        }

        let routes_to_exchange = |cached: &Contract| {
            cached.contract_id == contract_id && cached.exchange.as_str() == exchange
        };

        if self
            .contracts
            .get(&mapped_id)
            .is_some_and(|cached| routes_to_exchange(cached.value()))
        {
            return None;
        }

        self.contracts
            .iter()
            .find(|entry| routes_to_exchange(entry.value()))
            .map(|entry| *entry.key())
    }

    /// Returns the loaded stock and option IDs that share the contract ID of `instrument_id`,
    /// with the exchange each routes to, such as `SAP.IBIS` by `SMART` and `SAP.FWB` to `FWB`.
    ///
    /// The list is empty when `instrument_id` is not a loaded stock or option.
    #[must_use]
    pub fn routes(&self, instrument_id: &InstrumentId) -> Vec<(InstrumentId, Exchange)> {
        let routed = |contract: &Contract| {
            matches!(
                contract.security_type,
                Some(SecurityType::Stock | SecurityType::Option)
            ) && contract_id_identifies(contract)
        };
        let Some(contract_id) = self
            .contracts
            .get(instrument_id)
            .filter(|cached| routed(cached))
            .map(|cached| cached.contract_id)
        else {
            return Vec::new();
        };

        let mut routes: Vec<_> = self
            .contracts
            .iter()
            .filter(|entry| routed(entry.value()) && entry.contract_id == contract_id)
            .map(|entry| (*entry.key(), entry.exchange.clone()))
            .collect();
        routes.sort_by_key(|(id, _)| *id);
        routes
    }

    pub(crate) fn consolidated_listing(
        &self,
        routes: &[(InstrumentId, Exchange)],
    ) -> Option<InstrumentId> {
        let mut candidates = routes.iter().filter_map(|(id, _)| {
            let mut contract = self.instrument_id_to_ib_contract(id)?;
            contract.exchange = Exchange::from(SMART_ROUTER);
            let details = self.contract_details.get(id);
            let venue =
                self.determine_venue(&contract, details.as_ref().map(|row| &row.details))?;
            let derived = self.symbology.instrument_id(&contract, Some(venue)).ok()?;
            (derived == *id).then_some(derived)
        });
        let listing = candidates.next()?;
        candidates.next().is_none().then_some(listing)
    }

    /// Returns whether IB reports `contract` for an order on `instrument_id`.
    ///
    /// An `exchange` order param routes the order to another exchange, which IB echoes in the
    /// order's contract, so a contract with the contract ID of the instrument's contract matches
    /// even when another loaded ID routes to that exchange.
    ///
    /// # Errors
    ///
    /// Returns an error if the contract cannot be resolved to an instrument ID.
    pub fn contract_identifies_instrument(
        &self,
        contract: &Contract,
        instrument_id: InstrumentId,
        source: ContractSource,
    ) -> anyhow::Result<bool> {
        if contract_id_identifies(contract)
            && self
                .contracts
                .get(&instrument_id)
                .is_some_and(|cached| cached.contract_id == contract.contract_id)
        {
            return Ok(true);
        }

        Ok(self.resolve_instrument_id_for_contract(contract, source)? == instrument_id)
    }

    // A stock ID names its primary listing, which SMART routes. IB answers a SMART request with
    // the stock's primary exchange whatever primary exchange it named, so a venue IB does not
    // list as the primary can only mean that exchange: the stock is asked for there, and the
    // instrument keeps that exchange in its contract to route its orders to it
    pub(super) async fn route_stock_to_requested_exchange(
        &self,
        client: &ibapi::Client,
        instrument_id: InstrumentId,
        request: &Contract,
        details_vec: Vec<ContractDetailsWithLastTrade>,
    ) -> anyhow::Result<Vec<ContractDetailsWithLastTrade>> {
        let requested_exchange = request.primary_exchange.as_str();
        // IB can answer with several listings, none on the requested exchange, such as SAP on
        // SMART with its IBIS listing in EUR and its EBS listing in CHF for SAP.FWB
        let lists_requested_venue = |row: &ContractDetailsWithLastTrade| {
            let primary_exchange = row.details.contract.primary_exchange.as_str();
            requested_exchange == primary_exchange
                || Self::is_compatible_cached_stock_venue(
                    instrument_id.venue.as_str(),
                    primary_exchange,
                )
        };

        if request.security_type != Some(SecurityType::Stock)
            || request.exchange.as_str() != "SMART"
        {
            return Ok(details_vec);
        }

        // Every listing would get the one ID, and IB's order of listings varies between answers
        if requested_exchange.is_empty() || requested_exchange == "SMART" {
            anyhow::ensure!(
                details_vec.windows(2).all(|pair| {
                    let contract_id = pair[0].details.contract.contract_id;
                    contract_id > 0 && contract_id == pair[1].details.contract.contract_id
                }),
                "IB lists {instrument_id} on {} exchanges: {}; use the venue of one of them",
                details_vec.len(),
                details_vec
                    .iter()
                    .map(|row| format!(
                        "{} in {}",
                        row.details.contract.primary_exchange.as_str(),
                        row.details.contract.currency.as_str()
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            return Ok(details_vec);
        }

        // Every listing IB answers gets the requested venue's ID, so only the listings on that
        // venue are kept: SAP.IBIS must not end up with SAP's EBS contract in CHF
        if details_vec.iter().any(lists_requested_venue) {
            return Ok(details_vec
                .into_iter()
                .filter(|details| lists_requested_venue(details))
                .collect());
        }

        let direct = Contract {
            exchange: Exchange::from(requested_exchange),
            primary_exchange: Exchange::from(""),
            ..request.clone()
        };
        let direct_details = client
            .contract_details(&direct)
            .fetch_with_last_trade()
            .await
            .with_context(|| {
                format!(
                    "Failed to fetch contract details for {instrument_id} on {requested_exchange}"
                )
            })?;
        anyhow::ensure!(
            !direct_details.is_empty(),
            "IB lists {instrument_id} on {} and not on {requested_exchange}",
            details_vec
                .iter()
                .map(|row| row.details.contract.primary_exchange.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(direct_details)
    }
}

// The venue of an exchange or MIC name; none for an empty name, such as the exchange of a
// Treasury bond's contract details, and for SMART, the order router, which names no market
fn named_venue(name: &str) -> Option<Venue> {
    (!name.is_empty() && name != SMART_ROUTER).then(|| Venue::from(name))
}
