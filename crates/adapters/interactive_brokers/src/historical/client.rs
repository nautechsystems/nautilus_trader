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

//! Historical data client for Interactive Brokers.

use std::{fmt::Debug, str::FromStr, sync::Arc};

use anyhow::Context;
use ibapi::{
    client::Client,
    contracts::{Contract, SecurityType},
    market_data::{
        IgnoreSize, TradingHours,
        historical::{self, TicksBetweenError},
    },
};
use jiff::Timestamp;
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, Data, QuoteTick},
    enums::{AggregationSource, BarAggregation, PriceType},
    identifiers::InstrumentId,
    instruments::{Instrument, any::InstrumentAny},
    types::Quantity,
};

use crate::{
    common::{
        consts::HISTORICAL_TICK_DEFAULT_LIMIT,
        enums::{IbHistoricalTickType, IbHistoricalWhatToShow},
        shared_client::{self, SharedClientHandle},
    },
    config::{InteractiveBrokersDataClientConfig, MarketDataType},
    data::{
        convert::{
            IbPriceConverter, bar_request_range, bar_request_what_to_show, bar_type_to_ib_bar_size,
            historical_tick_timestamp, ib_serves_historical_trade_ticks, page_historical_ticks,
            retain_interrupted_bid_ask_ticks, retain_interrupted_trade_ticks,
        },
        parse::{
            TradeIdOccurrences, is_expected_tick_drop, is_representable_size, log_skipped_trades,
            log_tick_parse_error, parse_trade_tick,
        },
    },
    providers::instruments::{InteractiveBrokersInstrumentProvider, contract_id_identifies},
};

/// Historical data client for Interactive Brokers.
///
/// This client provides methods for requesting historical bars and ticks
/// for backtesting and research purposes.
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
        subclass,
        from_py_object
    )
)]
pub struct HistoricalInteractiveBrokersClient {
    /// IB API client.
    ib_client: Arc<Client>,
    /// Instrument provider.
    instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    /// Shared client handle, when this client owns the connection lifecycle.
    _shared_client: Option<Arc<SharedClientHandle>>,
}

impl Clone for HistoricalInteractiveBrokersClient {
    fn clone(&self) -> Self {
        Self {
            ib_client: Arc::clone(&self.ib_client),
            instrument_provider: Arc::clone(&self.instrument_provider),
            _shared_client: self._shared_client.clone(),
        }
    }
}

impl Debug for HistoricalInteractiveBrokersClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(HistoricalInteractiveBrokersClient))
            .field("ib_client", &"<Client>")
            .field("instrument_provider", &"<InstrumentProvider>")
            .finish()
    }
}

impl HistoricalInteractiveBrokersClient {
    /// Create a new historical data client.
    pub fn new(
        ib_client: Arc<Client>,
        instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    ) -> Self {
        Self {
            ib_client,
            instrument_provider,
            _shared_client: None,
        }
    }

    /// Connect to Interactive Brokers and create a historical data client.
    ///
    /// This initializes an instrument provider from `config.instrument_provider` and acquires the
    /// shared IB client for the configured host, port, and client ID.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration validation, provider initialization, or the IB connection fails.
    pub async fn connect(config: InteractiveBrokersDataClientConfig) -> anyhow::Result<Self> {
        config.validate()?;

        let instrument_provider = Arc::new(InteractiveBrokersInstrumentProvider::new(
            config.instrument_provider.clone(),
        )?);
        let shared_client = shared_client::get_or_connect(
            &config.host,
            config.port,
            config.client_id,
            config.connection_timeout,
            std::time::Duration::from_secs(config.request_timeout),
            config.max_reconnect_attempts,
        )
        .await?;
        let client = shared_client.as_arc();

        if config.market_data_type != MarketDataType::Realtime {
            let market_data_type: ibapi::market_data::MarketDataType =
                config.market_data_type.into();
            client.switch_market_data_type(market_data_type).await?;
        }

        instrument_provider
            .initialize_with_client(client.as_ref())
            .await?;

        Ok(Self::from_shared_client(shared_client, instrument_provider))
    }

    pub(crate) fn from_shared_client(
        shared_client: SharedClientHandle,
        instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    ) -> Self {
        let ib_client = Arc::clone(shared_client.as_arc());

        Self {
            ib_client,
            instrument_provider,
            _shared_client: Some(Arc::new(shared_client)),
        }
    }

    /// Connect a historical data client with a supplied provider using the shared IB client registry.
    ///
    /// This keeps standalone Rust callers from needing to acquire `common::shared_client`
    /// directly before requesting instruments or historical data.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration validation fails, the shared client cannot connect, or
    /// the instrument provider cannot initialize.
    pub async fn connect_with_provider(
        instrument_provider: InteractiveBrokersInstrumentProvider,
        config: InteractiveBrokersDataClientConfig,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let shared_client = shared_client::get_or_connect(
            &config.host,
            config.port,
            config.client_id,
            config.connection_timeout,
            std::time::Duration::from_secs(config.request_timeout),
            config.max_reconnect_attempts,
        )
        .await?;
        let client = shared_client.as_arc();

        if config.market_data_type != MarketDataType::Realtime {
            let market_data_type: ibapi::market_data::MarketDataType =
                config.market_data_type.into();
            client.switch_market_data_type(market_data_type).await?;
        }

        instrument_provider
            .initialize_with_client(client.as_ref())
            .await?;

        Ok(Self::from_shared_client(
            shared_client,
            Arc::new(instrument_provider),
        ))
    }

    /// Request historical bars.
    ///
    /// # Continuous futures
    ///
    /// Continuous futures (`CONTFUT`) reject an explicit end date/time with IB
    /// error 10339. With a start and no duration, the request runs from the start
    /// to the current time and keeps bars up to `end_date_time`. A duration
    /// request ends at the current time and can return later bars. The client
    /// logs a warning if `end_date_time` is more than one second in the past.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_bars(
        &self,
        bar_specifications: Vec<&str>,
        end_date_time: Timestamp,
        start_date_time: Option<Timestamp>,
        duration: Option<&str>,
        contracts: Option<Vec<Contract>>,
        instrument_ids: Option<Vec<InstrumentId>>,
        use_rth: bool,
        timeout: u64,
    ) -> anyhow::Result<Vec<Bar>> {
        self.request_bars_with_what_to_show(
            bar_specifications,
            end_date_time,
            start_date_time,
            duration,
            contracts,
            instrument_ids,
            use_rth,
            timeout,
            None,
        )
        .await
    }

    /// Requests historical bars with an optional IB source selector.
    ///
    /// Use a `LAST` specification for volatility. Its OHLC values are volatility ratios
    /// with zero traded volume.
    ///
    /// # Errors
    ///
    /// Returns an error if the selector and bar specification are incompatible or the
    /// request fails.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_bars_with_what_to_show(
        &self,
        bar_specifications: Vec<&str>,
        end_date_time: Timestamp,
        start_date_time: Option<Timestamp>,
        duration: Option<&str>,
        contracts: Option<Vec<Contract>>,
        instrument_ids: Option<Vec<InstrumentId>>,
        use_rth: bool,
        timeout: u64,
        what_to_show: Option<IbHistoricalWhatToShow>,
    ) -> anyhow::Result<Vec<Bar>> {
        if start_date_time.is_some() && duration.is_some() {
            anyhow::bail!("Either start_date_time or duration should be provided, not both");
        }

        if let Some(start) = start_date_time
            && start > end_date_time
        {
            anyhow::bail!("Start date must not be after end date");
        }

        let duration = duration
            .map(str::parse::<historical::Duration>)
            .transpose()
            .with_context(|| {
                format!(
                    "duration must be in format: 'int S|D|W|M|Y', was '{}'",
                    duration.unwrap_or_default()
                )
            })?;

        let bounded_range =
            bar_request_range(start_date_time, Some(end_date_time), duration, false);
        let bar_specs = bar_specifications
            .into_iter()
            .map(|value| {
                let spec = parse_historical_bar_spec(value)?;
                if let Some(range) = bounded_range {
                    range.validate_duration(&spec)?;
                }
                Ok(spec)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let all_contracts = self.request_contracts(contracts, instrument_ids).await?;

        let trading_hours = if use_rth {
            TradingHours::Regular
        } else {
            TradingHours::Extended
        };

        let mut all_bars = Vec::new();

        for (contract, requested_id) in all_contracts {
            for &bar_spec in &bar_specs {
                let instrument_id = self.request_instrument_id(&contract, requested_id).await?;
                let bar_type_with_id =
                    BarType::new(instrument_id, bar_spec, AggregationSource::External);

                let ib_bar_size = bar_type_to_ib_bar_size(&bar_type_with_id)?;
                let security_type = self.request_security_type(&contract, instrument_id)?;
                let ib_what_to_show =
                    bar_request_what_to_show(bar_type_with_id, &security_type, what_to_show)?;

                // Omit the end date for continuous futures (IB error 10339).
                let is_continuous_future = security_type == SecurityType::ContinuousFuture;
                let range = if is_continuous_future {
                    bar_request_range(start_date_time, Some(end_date_time), duration, true)
                } else {
                    bounded_range
                };

                if let Some(range) = range {
                    let instrument =
                        self.instrument_provider
                            .find(&instrument_id)
                            .with_context(|| {
                                format!("Instrument {instrument_id} is missing from the provider")
                            })?;

                    let prices = IbPriceConverter::for_instrument(
                        &instrument,
                        self.instrument_provider.get_price_magnifier(&instrument_id),
                    );
                    let size_precision = instrument.size_precision();

                    let requested_at = get_atomic_clock_realtime().get_time_ns();
                    let request = || {
                        self.ib_client
                            .historical_data(&contract, ib_bar_size)
                            .what_to_show(ib_what_to_show)
                            .trading_hours(trading_hours)
                    };
                    let timeout_dur = std::time::Duration::from_secs(timeout);
                    log::debug!("Requesting historical bars over {range:?}");
                    let bars = tokio::time::timeout(
                        timeout_dur,
                        range.download_bars(
                            &self.ib_client,
                            request,
                            bar_type_with_id,
                            prices,
                            size_precision,
                            ib_what_to_show,
                            requested_at,
                            trading_hours,
                            Some(&security_type),
                            self.instrument_provider.lists_in_us(&instrument_id),
                            is_continuous_future,
                            timeout_dur,
                        ),
                    )
                    .await
                    .context(format!(
                        "Historical data request timed out after {timeout} seconds. The timeout covers all pages for one instrument. \
                         Increase `timeout` for a longer request."
                    ))??;

                    log::debug!("Retrieved {} bars", bars.len());
                    all_bars.extend(bars);
                }
            }
        }

        all_bars.sort_by_key(|b| b.ts_event);

        Ok(all_bars)
    }

    /// Request historical ticks with pagination support.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_ticks(
        &self,
        tick_type: IbHistoricalTickType,
        start_date_time: Timestamp,
        end_date_time: Timestamp,
        contracts: Option<Vec<Contract>>,
        instrument_ids: Option<Vec<InstrumentId>>,
        use_rth: bool,
        timeout: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<Data>> {
        if start_date_time >= end_date_time {
            anyhow::bail!("Start date must be before end date");
        }

        let limit = Some(if limit > 0 {
            limit
        } else {
            HISTORICAL_TICK_DEFAULT_LIMIT
        });

        if end_date_time.duration_since(start_date_time) > jiff::SignedDuration::from_hours(24) {
            log::warn!(
                "Requesting tick data for more than 1 day may take a long time, particularly for liquid instruments"
            );
        }

        let trading_hours = if use_rth {
            TradingHours::Regular
        } else {
            TradingHours::Extended
        };

        let all_contracts = self.request_contracts(contracts, instrument_ids).await?;

        let mut all_ticks = Vec::new();

        for (contract, requested_id) in all_contracts {
            let instrument_id = self.request_instrument_id(&contract, requested_id).await?;

            let instrument = self
                .instrument_provider
                .find(&instrument_id)
                .with_context(|| {
                    format!("Instrument {instrument_id} is missing from the provider")
                })?;

            let prices = IbPriceConverter::for_instrument(
                &instrument,
                self.instrument_provider.get_price_magnifier(&instrument_id),
            );
            let size_precision = instrument.size_precision();
            let mut contract_ticks = Vec::new();
            let request = page_historical_ticks(
                &self.ib_client,
                &contract,
                Some(start_date_time),
                end_date_time,
                limit,
            )
            .trading_hours(trading_hours)
            .request_timeout(std::time::Duration::from_secs(timeout));
            let started = tokio::time::Instant::now();

            match tick_type {
                IbHistoricalTickType::Trades => {
                    let security_type = self.request_security_type(&contract, instrument_id)?;
                    anyhow::ensure!(
                        ib_serves_historical_trade_ticks(&security_type),
                        "Interactive Brokers serves no historical trades for {security_type:?} instruments: {instrument_id}"
                    );
                    let ticks = request
                        .last()
                        .await
                        .map_err(|mut e| match e.error {
                            ibapi::Error::UnexpectedTickKind { .. } => anyhow::anyhow!(
                                "Interactive Brokers serves no trades for {instrument_id}: {}",
                                e.error
                            ),
                            _ => {
                                retain_interrupted_trade_ticks(
                                    &mut e,
                                    Some(start_date_time),
                                    end_date_time,
                                    limit,
                                );
                                historical_tick_request_error(e, started, timeout, "trades")
                            }
                        })?
                        .ticks;

                    contract_ticks.extend(trade_ticks_to_data(
                        ticks,
                        instrument_id,
                        prices,
                        size_precision,
                    )?);
                }
                IbHistoricalTickType::BidAsk => {
                    let ticks = request
                        .bid_ask(IgnoreSize::No)
                        .await
                        .map_err(|mut e| {
                            retain_interrupted_bid_ask_ticks(
                                &mut e,
                                Some(start_date_time),
                                end_date_time,
                                limit,
                            );
                            historical_tick_request_error(e, started, timeout, "bid/ask ticks")
                        })?
                        .ticks;

                    let mut previous = None;
                    let mut rounded = 0_usize;

                    for tick in ticks {
                        let ts_event = historical_tick_timestamp(tick.time, &mut previous)?;
                        let ts_init = ts_event;

                        let raw_bid_price = tick.price_bid;

                        let bid_price = prices.bid_price(raw_bid_price).with_context(|| {
                            format!(
                                "Invalid historical bid price {raw_bid_price} for {instrument_id}"
                            )
                        })?;

                        let (raw_bid_size, raw_ask_size) = (tick.size_bid, tick.size_ask);

                        let bid_size = Quantity::new_checked(raw_bid_size, size_precision)
                            .with_context(|| {
                                format!(
                                    "Invalid historical bid size {raw_bid_size} for {instrument_id}"
                                )
                            })?;

                        let raw_ask_price = tick.price_ask;

                        let ask_price = prices.ask_price(raw_ask_price).with_context(|| {
                            format!(
                                "Invalid historical ask price {raw_ask_price} for {instrument_id}"
                            )
                        })?;

                        let ask_size = Quantity::new_checked(raw_ask_size, size_precision)
                            .with_context(|| {
                                format!(
                                    "Invalid historical ask size {raw_ask_size} for {instrument_id}"
                                )
                            })?;

                        if !is_representable_size(bid_size, raw_bid_size, size_precision)
                            || !is_representable_size(ask_size, raw_ask_size, size_precision)
                        {
                            rounded += 1;
                        }

                        let quote_tick = QuoteTick::new(
                            instrument_id,
                            bid_price,
                            ask_price,
                            bid_size,
                            ask_size,
                            ts_event,
                            ts_init,
                        );

                        contract_ticks.push(Data::Quote(quote_tick));
                    }

                    if rounded > 0 {
                        let ticks = if rounded == 1 { "tick" } else { "ticks" };
                        log::warn!(
                            "Rounded the sizes of {rounded} historical quote {ticks} for {instrument_id} to the instrument's size precision"
                        );
                    }
                }
            }

            contract_ticks.sort_by_key(data_ts_event);

            // Numbered before the limit, so a trade keeps its ID under every limit
            let mut occurrences = TradeIdOccurrences::default();

            for data in &mut contract_ticks {
                if let Data::Trade(trade) = data {
                    occurrences.number(trade);
                }
            }

            if let Some(limit) = limit
                && contract_ticks.len() > limit
            {
                contract_ticks = contract_ticks.split_off(contract_ticks.len() - limit);
            }

            all_ticks.extend(contract_ticks);
        }

        all_ticks.sort_by_key(data_ts_event);

        Ok(all_ticks)
    }

    /// Request instruments given instrument IDs or contracts.
    ///
    /// This method uses the instrument provider to load and return instruments.
    ///
    /// # Returns
    ///
    /// Returns a list of instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if loading fails.
    pub async fn request_instruments(
        &self,
        instrument_ids: Option<Vec<InstrumentId>>,
        contracts: Option<Vec<Contract>>,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let instrument_ids = instrument_ids.unwrap_or_default();
        let contracts = contracts.unwrap_or_default();

        if instrument_ids.is_empty() && contracts.is_empty() {
            anyhow::bail!("Either instrument_ids or contracts must be provided");
        }

        // Repeating a request retries a settled refusal and respects transient backoff.
        for instrument_id in &instrument_ids {
            self.instrument_provider
                .forget_instrument_refusal(instrument_id);
        }
        let loaded_ids = self
            .instrument_provider
            .load_ids_with_return_async(&self.ib_client, instrument_ids, None)
            .await?;
        let mut loaded_instruments = self.instrument_provider.find_all(&loaded_ids);

        for contract in contracts {
            match self
                .instrument_provider
                .get_instruments_for_contract(&self.ib_client, &contract, true)
                .await
            {
                Ok(instruments) if !instruments.is_empty() => {
                    for instrument in instruments {
                        if !loaded_instruments.iter().any(|i| i.id() == instrument.id()) {
                            loaded_instruments.push(instrument);
                        }
                    }

                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    log::warn!(
                        "Failed to fetch contract details from original contract {contract:?}: {e}"
                    );
                }
            }

            // Try to find instrument by contract ID first
            let instrument_id = if let Some(cached_id) = self
                .instrument_provider
                .get_instrument_id_by_contract_id(contract.contract_id)
            {
                Some(cached_id)
            } else {
                // Convert contract to instrument ID using provider's venue determination
                self.instrument_provider
                    .determine_venue(&contract, None)
                    .context("IB contract names no exchange")
                    .and_then(|venue| {
                        self.instrument_provider
                            .instrument_id_from_contract(&contract, venue)
                    })
                    .ok()
            };

            if let Some(instrument_id) = instrument_id {
                if loaded_instruments.iter().any(|i| i.id() == instrument_id) {
                    continue;
                }

                if self.instrument_provider.find(&instrument_id).is_none() {
                    log::debug!("Fetching Instrument for: {instrument_id}");

                    if let Err(e) = self
                        .instrument_provider
                        .fetch_contract_details(&self.ib_client, instrument_id, false, None)
                        .await
                    {
                        log::warn!("Failed to fetch contract details for {instrument_id}: {e}");
                        continue;
                    }
                }

                if let Some(instrument) = self.instrument_provider.find(&instrument_id) {
                    loaded_instruments.push(instrument);
                }
            } else {
                // Fallback: try using get_instrument which handles BAG contracts
                if let Ok(Some(instrument)) = self
                    .instrument_provider
                    .get_instrument(&self.ib_client, &contract)
                    .await
                    && !loaded_instruments.iter().any(|i| i.id() == instrument.id())
                {
                    loaded_instruments.push(instrument);
                }
            }
        }

        log::debug!("Loaded {} instruments", loaded_instruments.len());

        Ok(loaded_instruments)
    }

    // Returns the contracts to request, each with the instrument ID it was requested by, loading
    // the instruments the provider does not hold; an instrument ID with no contract is skipped
    async fn request_contracts(
        &self,
        contracts: Option<Vec<Contract>>,
        instrument_ids: Option<Vec<InstrumentId>>,
    ) -> anyhow::Result<Vec<(Contract, Option<InstrumentId>)>> {
        let contracts = contracts.unwrap_or_default();
        let instrument_ids = instrument_ids.unwrap_or_default();

        if contracts.is_empty() && instrument_ids.is_empty() {
            anyhow::bail!("Either contracts or instrument_ids must be provided");
        }

        let mut all_contracts: Vec<(Contract, Option<InstrumentId>)> = contracts
            .into_iter()
            .map(|contract| (contract, None))
            .collect();

        for instrument_id in instrument_ids {
            self.instrument_provider
                .forget_instrument_refusal(&instrument_id);
            if self.instrument_provider.find(&instrument_id).is_none()
                && let Err(e) = self
                    .instrument_provider
                    .fetch_contract_details(&self.ib_client, instrument_id, false, None)
                    .await
            {
                log::warn!("Failed to auto-fetch contract details for {instrument_id}: {e}");
            }

            if let Ok(contract) = self
                .instrument_provider
                .resolve_contract_for_instrument_async(&self.ib_client, instrument_id)
                .await
            {
                all_contracts.push((contract, Some(instrument_id)));
            } else {
                log::warn!(
                    "Failed to convert instrument_id {instrument_id} to IB contract, skipping"
                );
            }
        }

        for (contract, _) in &all_contracts {
            if let Some(instrument_id) = self
                .instrument_provider
                .get_instrument_id_by_contract_id(contract.contract_id)
                && self.instrument_provider.find(&instrument_id).is_none()
                && let Err(e) = self
                    .instrument_provider
                    .fetch_contract_details(&self.ib_client, instrument_id, false, None)
                    .await
            {
                log::warn!(
                    "Failed to auto-fetch contract details for contract ID {}: {}",
                    contract.contract_id,
                    e
                );
            }
        }

        if all_contracts.is_empty() {
            anyhow::bail!("No valid contracts found after conversion");
        }

        Ok(all_contracts)
    }

    // Returns the requested instrument ID when the provider holds an instrument under it, as a
    // continuous future's contract does not resolve back to it; otherwise resolves the contract,
    // which maps an ID the provider loaded under another form (ESZ6 as ESZ26)
    async fn request_instrument_id(
        &self,
        contract: &Contract,
        requested_id: Option<InstrumentId>,
    ) -> anyhow::Result<InstrumentId> {
        match requested_id {
            Some(instrument_id) if self.instrument_provider.find(&instrument_id).is_some() => {
                Ok(instrument_id)
            }
            _ => self.resolve_instrument_id(contract).await,
        }
    }

    fn request_security_type(
        &self,
        contract: &Contract,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<SecurityType> {
        contract
            .security_type
            .clone()
            .or_else(|| {
                self.instrument_provider
                    .instrument_id_to_ib_contract(&instrument_id)
                    .and_then(|contract| contract.security_type)
            })
            .with_context(|| format!("IB contract for {instrument_id} has no security type"))
    }

    async fn resolve_instrument_id(&self, contract: &Contract) -> anyhow::Result<InstrumentId> {
        if contract_id_identifies(contract)
            && let Some(instrument_id) = self
                .instrument_provider
                .get_instrument_id_by_contract_id(contract.contract_id)
        {
            return Ok(instrument_id);
        }

        let parsed = self
            .instrument_provider
            .determine_venue(contract, None)
            .and_then(|venue| {
                self.instrument_provider
                    .instrument_id_from_contract(contract, venue)
                    .ok()
            });

        if let Some(instrument_id) = parsed {
            return Ok(instrument_id);
        }

        if let Ok(Some(instrument)) = self
            .instrument_provider
            .get_instrument(&self.ib_client, contract)
            .await
        {
            return Ok(instrument.id());
        }

        anyhow::bail!(
            "Failed to resolve instrument ID for contract {}:{:?}:{}",
            contract.symbol,
            contract.security_type,
            contract.exchange
        );
    }
}

fn historical_tick_request_error<T: Debug + Send + Sync + 'static>(
    error: TicksBetweenError<T>,
    started: tokio::time::Instant,
    timeout: u64,
    request: &str,
) -> anyhow::Error {
    let cause = match &error.error {
        ibapi::Error::TicksInterrupted(partial) => &partial.error,
        cause => cause,
    };
    let request_timed_out = matches!(cause, ibapi::Error::Timeout)
        && started.elapsed() >= std::time::Duration::from_secs(timeout);
    let error = anyhow::Error::new(error);
    if request_timed_out {
        error.context(format!(
            "Historical {request} request timed out after {timeout} seconds. The timeout covers all pages for one instrument. \
             Increase `timeout` for a longer request."
        ))
    } else {
        error
    }
}

fn parse_historical_bar_spec(value: &str) -> anyhow::Result<BarSpecification> {
    let parts: Vec<_> = value.split('-').collect();
    let [step, aggregation, price_type] = parts.as_slice() else {
        anyhow::bail!("Invalid bar specification format: {value}");
    };
    let step = step.parse::<usize>()?;
    let price_type = PriceType::from_str(&price_type.to_uppercase())
        .with_context(|| format!("Invalid bar price type: {price_type}"))?;
    let aggregation = match aggregation.to_lowercase().as_str() {
        "second" => BarAggregation::Second,
        "minute" => BarAggregation::Minute,
        "hour" => BarAggregation::Hour,
        "day" => BarAggregation::Day,
        "week" => BarAggregation::Week,
        "month" => BarAggregation::Month,
        other => anyhow::bail!("Unsupported aggregation: {other}"),
    };
    BarSpecification::new_checked(step, aggregation, price_type)
}

fn data_ts_event(data: &Data) -> UnixNanos {
    match data {
        Data::Trade(tick) => tick.ts_event,
        Data::Quote(tick) => tick.ts_event,
        _ => UnixNanos::default(),
    }
}

// Converts IB's historical trades, dropping as the data client does a trade whose size the
// instrument cannot represent, such as a fractional share print on a US stock
fn trade_ticks_to_data(
    ticks: Vec<historical::TickLast>,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    size_precision: u8,
) -> anyhow::Result<Vec<Data>> {
    let mut trades = Vec::with_capacity(ticks.len());
    let mut previous = None;
    let mut skipped = 0;

    for tick in ticks {
        let ts_event = historical_tick_timestamp(tick.time, &mut previous)?;

        if tick.size == 0.0 {
            log::warn!("Skipping historical trade tick with zero size for {instrument_id}");
            continue;
        }

        match parse_trade_tick(
            instrument_id,
            tick.price,
            tick.size,
            prices,
            size_precision,
            ts_event,
            ts_event,
            None,
        ) {
            Ok(trade_tick) => trades.push(Data::Trade(trade_tick)),
            Err(e) if is_expected_tick_drop(&e) => {
                log_tick_parse_error("historical trade", instrument_id, &e);
                skipped += 1;
            }
            Err(e) => {
                return Err(e.context(format!("Invalid historical trade tick for {instrument_id}")));
            }
        }
    }

    log_skipped_trades(instrument_id, skipped);

    Ok(trades)
}

#[cfg(test)]
mod tests {
    use nautilus_common::config::ConfigError;
    use nautilus_model::instruments::stubs::{equity_aapl, futures_contract_es};
    use rstest::rstest;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::{
        config::InteractiveBrokersInstrumentProviderConfig,
        stubs::{
            accept_fake_tws, currency_pair, error_frame, frame_message_id, historical_batch_frames,
            proto_bytes_field, proto_varint_field, proto_varint_value, read_ib_frame,
            with_ib_replay,
        },
    };

    fn trade(seconds: i64, price: f64, size: f64) -> historical::TickLast {
        historical::TickLast {
            time: time::OffsetDateTime::from_unix_timestamp(seconds).unwrap(),
            price,
            size,
            ..Default::default()
        }
    }

    #[rstest]
    #[case::bars(None, 220, "Historical data")]
    #[case::trades(Some(IbHistoricalTickType::Trades), 296, "Historical trades")]
    #[case::quotes(Some(IbHistoricalTickType::BidAsk), 296, "Historical bid/ask ticks")]
    #[tokio::test]
    async fn test_historical_timeout_explains_scope_and_override(
        #[case] tick_type: Option<IbHistoricalTickType>,
        #[case] frame_kind: i32,
        #[case] request: &str,
    ) {
        let end: Timestamp = "2026-11-25T14:34:00Z".parse().unwrap();
        let start = end - jiff::SignedDuration::from_secs(3000);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen, requested) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), frame_kind);
            if frame_kind == 220 {
                let request_id = proto_varint_value(&request[5..]);
                for frame in historical_batch_frames(request_id, &[(end.as_second() - 5, 101.0)]) {
                    socket.write_all(&frame).await.unwrap();
                }
                // The second page starts half a second into the outer deadline. Its own
                // timeout must still be pending when the caller's timeout expires.
                let second = read_ib_frame(&mut socket).await.unwrap();
                assert_eq!(frame_message_id(&second), 220);
            }
            seen.send(()).unwrap();

            while read_ib_frame(&mut socket).await.is_some() {}
        });
        let ib_client = Arc::new(
            Client::builder()
                .address(address.to_string())
                .client_id(936)
                .one_shot_timeout(std::time::Duration::from_secs(60))
                .connect()
                .await
                .unwrap(),
        );
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let instrument = equity_aapl();
        let instrument_id = instrument.id;
        provider.insert_test_instrument(instrument.into(), 265_598, 1);
        provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);
        let timeout = 3;
        let started = tokio::time::Instant::now();
        let request_error = async {
            if let Some(tick_type) = tick_type {
                client
                    .request_ticks(
                        tick_type,
                        start,
                        end,
                        None,
                        Some(vec![instrument_id]),
                        false,
                        timeout,
                        10,
                    )
                    .await
                    .unwrap_err()
            } else {
                client
                    .request_bars(
                        vec!["1-SECOND-LAST"],
                        end,
                        Some(start),
                        None,
                        None,
                        Some(vec![instrument_id]),
                        false,
                        timeout,
                    )
                    .await
                    .unwrap_err()
            }
        };
        tokio::pin!(request_error);
        tokio::select! {
            error = &mut request_error => panic!("request returned before the deadline: {error:#}"),
            ready = requested => ready.unwrap(),
        }
        tokio::time::pause();
        let remaining = std::time::Duration::from_secs(timeout).saturating_sub(started.elapsed());
        tokio::time::advance(remaining + std::time::Duration::from_millis(20)).await;
        let error = request_error.await;
        ib_client.disconnect().await;
        server.await.unwrap();

        assert_eq!(
            error.to_string(),
            format!(
                "{request} request timed out after 3 seconds. The timeout covers all pages for one instrument. Increase `timeout` for a longer request."
            )
        );
    }

    #[rstest]
    #[case::trades(IbHistoricalTickType::Trades, 298)]
    #[case::quotes(IbHistoricalTickType::BidAsk, 297)]
    #[tokio::test]
    async fn test_historical_request_rejects_out_of_order_ticks(
        #[case] tick_type: IbHistoricalTickType,
        #[case] message_id: u32,
    ) {
        use crate::stubs::{proto_double_field, proto_frame};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let end = Timestamp::from_second(400).unwrap();
        let start = Timestamp::from_second(100).unwrap();

        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 296);
            let request_id = proto_varint_value(&request[5..]);
            let mut response = Vec::new();
            proto_varint_field(&mut response, 1, request_id as u64);

            for second in [300, 200, 100, 99] {
                let mut row = Vec::new();
                proto_varint_field(&mut row, 1, second);
                proto_double_field(&mut row, 3, 101.25);
                if message_id == 298 {
                    proto_bytes_field(&mut row, 4, b"5");
                    proto_bytes_field(&mut row, 5, b"NASDAQ");
                } else {
                    proto_double_field(&mut row, 4, 101.26);
                    proto_bytes_field(&mut row, 5, b"5");
                    proto_bytes_field(&mut row, 6, b"6");
                }
                proto_bytes_field(&mut response, 2, &row);
            }
            proto_varint_field(&mut response, 3, 1);
            socket
                .write_all(&proto_frame(message_id, &response))
                .await
                .unwrap();
            assert_eq!(read_ib_frame(&mut socket).await, None);
        });
        let ib_client = Arc::new(Client::connect(&address, 936).await.unwrap());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let instrument = equity_aapl();
        let instrument_id = instrument.id;
        provider.insert_test_instrument(instrument.into(), 265_598, 1);
        provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);
        let error = client
            .request_ticks(
                tick_type,
                start,
                end,
                None,
                Some(vec![instrument_id]),
                false,
                3,
                10,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "IB historical ticks are out of timestamp order"
        );
        ib_client.disconnect().await;
        server.await.unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_historical_trades_deadline_returns_accumulated_ticks() {
        use crate::stubs::{proto_double_field, proto_frame};

        let end: Timestamp = "2026-11-25T14:34:00Z".parse().unwrap();
        let start = end - jiff::SignedDuration::from_secs(60);
        let tick_second = end.as_second() - 5;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (second_page, requested) = tokio::sync::oneshot::channel();
        let server = async {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 296);
            let request_id = proto_varint_value(&request[5..]);

            let mut row = Vec::new();
            proto_varint_field(&mut row, 1, tick_second as u64);
            proto_double_field(&mut row, 3, 101.25);
            proto_bytes_field(&mut row, 4, b"5");
            proto_bytes_field(&mut row, 5, b"NASDAQ");
            let mut response = Vec::new();
            proto_varint_field(&mut response, 1, request_id as u64);
            proto_bytes_field(&mut response, 2, &row);
            proto_varint_field(&mut response, 3, 1);
            socket
                .write_all(&proto_frame(298, &response))
                .await
                .unwrap();

            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 296);
            assert_eq!(proto_varint_value(&request[5..]), request_id + 1);
            second_page.send(()).unwrap();

            while read_ib_frame(&mut socket).await.is_some() {}
        };
        let request = async {
            let ib_client = Arc::new(
                Client::builder()
                    .address(address)
                    .client_id(936)
                    .one_shot_timeout(std::time::Duration::from_secs(60))
                    .connect()
                    .await
                    .unwrap(),
            );
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(
                    InteractiveBrokersInstrumentProviderConfig::default(),
                )
                .unwrap(),
            );
            let instrument = equity_aapl();
            let instrument_id = instrument.id;
            provider.insert_test_instrument(instrument.into(), 265_598, 1);
            provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
            let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);
            let request = async {
                client
                    .request_ticks(
                        IbHistoricalTickType::Trades,
                        start,
                        end,
                        None,
                        Some(vec![instrument_id]),
                        false,
                        3,
                        10,
                    )
                    .await
            };
            tokio::pin!(request);
            tokio::select! {
                early = &mut request => panic!("request returned before the second page: {early:?}"),
                ready = requested => ready.unwrap(),
            }
            let error = request.await.unwrap_err();
            ib_client.disconnect().await;
            error
        };

        let (error, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(Box::pin(request), server)
        })
        .await
        .unwrap();
        let partial = error
            .downcast_ref::<TicksBetweenError<historical::TickLast>>()
            .unwrap_or_else(|| panic!("expected timeout with partial trades, received {error:#}"));
        assert!(matches!(partial.error, ibapi::Error::Timeout));
        assert_eq!(
            partial
                .ticks
                .iter()
                .map(|tick| (tick.time.unix_timestamp(), tick.price, tick.size))
                .collect::<Vec<_>>(),
            [(tick_second, 101.25, 5.0)]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_regression_continuous_future_duration_error_names_lookback() {
        let exchanges: Vec<_> = serde_json::from_str(include_str!(
            "../../test_data/historical_bar_responses.json"
        ))
        .unwrap();
        let result = with_ib_replay(exchanges.into_iter().take(1).collect(), async |ib| {
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(
                    InteractiveBrokersInstrumentProviderConfig::default(),
                )
                .unwrap(),
            );
            let client = HistoricalInteractiveBrokersClient::new(ib, provider);
            let contract = Contract {
                symbol: "ES".into(),
                exchange: "CME".into(),
                currency: "USD".into(),
                security_type: Some(SecurityType::ContinuousFuture),
                ..Default::default()
            };
            client
                .request_bars(
                    vec!["1-SECOND-LAST"],
                    Timestamp::now(),
                    None,
                    Some("2001 S"),
                    Some(vec![contract]),
                    None,
                    false,
                    3,
                )
                .await
        })
        .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "One-second historical bars support a duration of at most 2000 S. For continuous futures, a start/end range must start within 2000 S of the current time. For longer requests on other contracts, use a start/end range"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_request_bars_clips_overlapping_pages_before_merging() {
        let mut exchanges: Vec<_> = serde_json::from_str(include_str!(
            "../../test_data/historical_bar_responses.json"
        ))
        .unwrap();
        crate::stubs::check_ib_request_bodies(&mut exchanges, "historical_bars");
        let bars = with_ib_replay(exchanges, async |ib| {
            let provider = Arc::new(
                InteractiveBrokersInstrumentProvider::new(
                    InteractiveBrokersInstrumentProviderConfig::default(),
                )
                .unwrap(),
            );
            provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
            let client = HistoricalInteractiveBrokersClient::new(ib, provider);
            let contract = Contract {
                contract_id: 265_598,
                ..Contract::stock("AAPL").build()
            };
            client
                .request_bars(
                    vec!["1-SECOND-LAST"],
                    "2026-09-24T12:40:00Z".parse().unwrap(),
                    Some("2026-09-24T12:00:01Z".parse().unwrap()),
                    None,
                    Some(vec![contract]),
                    None,
                    false,
                    3,
                )
                .await
        })
        .await
        .unwrap();
        let closes: Vec<_> = bars
            .into_iter()
            .map(|bar| Timestamp::from(bar.ts_event))
            .collect();
        assert_eq!(
            closes,
            [
                "2026-09-24T12:05:01Z",
                "2026-09-24T12:15:01Z",
                "2026-09-24T12:35:01Z",
            ]
            .map(|time| time.parse::<Timestamp>().unwrap())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn conid_only_history_uses_resolved_security_type_without_sending_it() {
        let end = "2026-11-25T14:34:00Z".parse::<Timestamp>().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 220);
            let mut selector = Vec::new();
            proto_bytes_field(&mut selector, 7, b"MIDPOINT");
            proto_varint_field(&mut selector, 8, 2);
            assert!(
                request.ends_with(&selector),
                "unexpected historical bar request {request:?}"
            );

            for kind in [b"STK", b"CASH".as_slice()] {
                let mut security_type = Vec::new();
                proto_bytes_field(&mut security_type, 3, kind);
                assert!(
                    !request
                        .windows(security_type.len())
                        .any(|field| field == security_type)
                );
            }

            let request_id = proto_varint_value(&request[5..]);
            for reply in historical_batch_frames(request_id, &[(end.as_second() - 60, 1.0865)]) {
                socket.write_all(&reply).await.unwrap();
            }
            assert!(read_ib_frame(&mut socket).await.is_none());
        });
        let ib_client = Arc::new(Client::connect(&address.to_string(), 936).await.unwrap());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = instrument.id();
        let contract = Contract {
            contract_id: 12_087_792,
            ..Default::default()
        };
        provider.insert_test_instrument(instrument, contract.contract_id, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                security_type: Some(SecurityType::ForexPair),
                ..contract.clone()
            },
        );
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);

        let error = client
            .request_bars(
                vec!["1-MINUTE-LAST"],
                end,
                None,
                Some("120 S"),
                Some(vec![contract.clone()]),
                None,
                false,
                5,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Interactive Brokers serves no trade prices for ForexPair instruments: {instrument_id}-1-MINUTE-LAST-EXTERNAL"
            )
        );

        let midpoint = client
            .request_bars(
                vec!["1-MINUTE-MID"],
                end,
                None,
                Some("120 S"),
                Some(vec![contract]),
                None,
                false,
                5,
            )
            .await
            .unwrap();
        assert_eq!(midpoint.len(), 1);
        assert_eq!(
            midpoint[0].bar_type,
            BarType::from(format!("{instrument_id}-1-MINUTE-MID-EXTERNAL").as_str())
        );
        assert_eq!(midpoint[0].ts_event, UnixNanos::from(end));
        ib_client.disconnect().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    // One live two-minute AAPL window held 702 fractional share prints among 5,845 trades
    // A trade the instrument cannot represent is skipped on either page with one warning for the
    // request, and a sub-penny price rounds to the price precision
    #[rstest]
    #[tokio::test]
    async fn test_historical_trades_skip_unrepresentable_sizes_on_both_pages() {
        use crate::stubs::{WARNINGS, proto_double_field, proto_frame};

        log::set_logger(&WARNINGS).expect("no other test installs a logger");
        log::set_max_level(log::LevelFilter::Warn);
        let end = Timestamp::from_second(1_795_000_100).unwrap();
        let start = Timestamp::from_second(1_795_000_000).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            // Pages run backwards from the end time, and an empty one ends the request
            let pages: [&[(u64, f64, &str)]; 3] = [
                &[
                    (1_795_000_030, 132.07, "0.295"),
                    (1_795_000_040, 132.09, "7"),
                ],
                &[
                    (1_795_000_010, 132.07, "100"),
                    (1_795_000_020, 132.0799, "1"),
                ],
                &[],
            ];

            for rows in pages {
                let request = read_ib_frame(&mut socket).await.unwrap();
                assert_eq!(frame_message_id(&request), 296);
                let request_id = proto_varint_value(&request[5..]);
                let mut response = Vec::new();
                proto_varint_field(&mut response, 1, request_id as u64);

                for (second, price, size) in rows {
                    let mut row = Vec::new();
                    proto_varint_field(&mut row, 1, *second);
                    proto_double_field(&mut row, 3, *price);
                    proto_bytes_field(&mut row, 4, size.as_bytes());
                    proto_bytes_field(&mut row, 5, b"NASDAQ");
                    proto_bytes_field(&mut response, 2, &row);
                }
                proto_varint_field(&mut response, 3, 1);
                socket
                    .write_all(&proto_frame(298, &response))
                    .await
                    .unwrap();
            }
            assert_eq!(read_ib_frame(&mut socket).await, None);
        });
        let ib_client = Arc::new(Client::connect(&address, 936).await.unwrap());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let instrument = equity_aapl();
        let instrument_id = instrument.id;
        provider.insert_test_instrument(instrument.into(), 265_598, 1);
        provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);

        let data = client
            .request_ticks(
                IbHistoricalTickType::Trades,
                start,
                end,
                None,
                Some(vec![instrument_id]),
                false,
                3,
                10,
            )
            .await
            .unwrap();
        ib_client.disconnect().await;
        server.await.unwrap();

        let trades: Vec<_> = data
            .iter()
            .map(|data| match data {
                Data::Trade(trade) => (
                    trade.price.to_string(),
                    trade.size.to_string(),
                    trade.ts_event.as_u64(),
                ),
                other => panic!("unexpected data: {other:?}"),
            })
            .collect();
        assert_eq!(
            trades,
            vec![
                (
                    "132.07".to_string(),
                    "100".to_string(),
                    1_795_000_010_000_000_000
                ),
                (
                    "132.08".to_string(),
                    "1".to_string(),
                    1_795_000_020_000_000_000
                ),
                (
                    "132.09".to_string(),
                    "7".to_string(),
                    1_795_000_040_000_000_000
                ),
            ]
        );
        assert_eq!(
            *WARNINGS.0.lock().unwrap(),
            vec![format!(
                "Skipped 1 historical trade tick for {instrument_id} with a size the instrument cannot represent"
            )]
        );
    }

    // Three equal trades of one second. A limit of two keeps the latest two, with the IDs they
    // have without a limit
    #[rstest]
    #[case::all(10, &["1795000010-132.07-100", "1795000010-132.07-100-1", "1795000010-132.07-100-2"])]
    #[case::limited(2, &["1795000010-132.07-100-1", "1795000010-132.07-100-2"])]
    #[tokio::test]
    async fn test_historical_trades_number_equal_trades(
        #[case] limit: usize,
        #[case] expected: &[&str],
    ) {
        use crate::stubs::{proto_double_field, proto_frame};

        let end = Timestamp::from_second(1_795_000_100).unwrap();
        let start = Timestamp::from_second(1_795_000_000).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;

            // A second request ends where these rows begin, so it takes none of them again
            while let Some(request) = read_ib_frame(&mut socket).await {
                assert_eq!(frame_message_id(&request), 296);
                let mut response = Vec::new();
                proto_varint_field(&mut response, 1, proto_varint_value(&request[5..]) as u64);

                for _ in 0..3 {
                    let mut row = Vec::new();
                    proto_varint_field(&mut row, 1, 1_795_000_010);
                    proto_double_field(&mut row, 3, 132.07);
                    proto_bytes_field(&mut row, 4, b"100");
                    proto_bytes_field(&mut row, 5, b"NASDAQ");
                    proto_bytes_field(&mut response, 2, &row);
                }
                proto_varint_field(&mut response, 3, 1);
                socket
                    .write_all(&proto_frame(298, &response))
                    .await
                    .unwrap();
            }
        });
        let ib_client = Arc::new(Client::connect(&address, 936).await.unwrap());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let instrument = equity_aapl();
        let instrument_id = instrument.id;
        provider.insert_test_instrument(instrument.into(), 265_598, 1);
        provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);

        let data = client
            .request_ticks(
                IbHistoricalTickType::Trades,
                start,
                end,
                None,
                Some(vec![instrument_id]),
                false,
                3,
                limit,
            )
            .await
            .unwrap();
        ib_client.disconnect().await;
        server.await.unwrap();

        let trade_ids: Vec<_> = data
            .iter()
            .map(|data| match data {
                Data::Trade(trade) => trade.trade_id.to_string(),
                other => panic!("unexpected data: {other:?}"),
            })
            .collect();
        assert_eq!(trade_ids, expected);
    }

    // Quote sizes finer than the instrument's size precision are rounded, with one warning for
    // the request
    #[rstest]
    #[tokio::test]
    async fn test_historical_quotes_report_rounded_sizes_once() {
        use crate::stubs::{WARNINGS, proto_double_field, proto_frame};

        log::set_logger(&WARNINGS).expect("no other test installs a logger");
        log::set_max_level(log::LevelFilter::Warn);
        let end = Timestamp::from_second(1_795_000_100).unwrap();
        let start = Timestamp::from_second(1_795_000_000).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            // Pages run backwards from the end time: the earliest second of a page is read
            // again, and an empty page ends the request
            let pages: [&[(u64, &str, &str)]; 3] = [
                &[
                    (1_795_000_010, "100.4", "200"),
                    (1_795_000_020, "100", "200"),
                    (1_795_000_030, "100", "199.6"),
                ],
                &[(1_795_000_010, "100.4", "200")],
                &[],
            ];

            for rows in pages {
                let request = read_ib_frame(&mut socket).await.unwrap();
                assert_eq!(frame_message_id(&request), 296);
                let request_id = proto_varint_value(&request[5..]);
                let mut response = Vec::new();
                proto_varint_field(&mut response, 1, request_id as u64);

                for (second, bid_size, ask_size) in rows {
                    let mut row = Vec::new();
                    proto_varint_field(&mut row, 1, *second);
                    proto_double_field(&mut row, 3, 132.07);
                    proto_double_field(&mut row, 4, 132.09);
                    proto_bytes_field(&mut row, 5, bid_size.as_bytes());
                    proto_bytes_field(&mut row, 6, ask_size.as_bytes());
                    proto_bytes_field(&mut response, 2, &row);
                }
                proto_varint_field(&mut response, 3, 1);
                socket
                    .write_all(&proto_frame(297, &response))
                    .await
                    .unwrap();
            }
            assert_eq!(read_ib_frame(&mut socket).await, None);
        });
        let ib_client = Arc::new(Client::connect(&address, 937).await.unwrap());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let instrument = equity_aapl();
        let instrument_id = instrument.id;
        provider.insert_test_instrument(instrument.into(), 265_598, 1);
        provider.insert_test_contract(instrument_id, Contract::stock("AAPL").build());
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);

        let data = client
            .request_ticks(
                IbHistoricalTickType::BidAsk,
                start,
                end,
                None,
                Some(vec![instrument_id]),
                false,
                3,
                10,
            )
            .await
            .unwrap();
        ib_client.disconnect().await;
        server.await.unwrap();

        let sizes: Vec<_> = data
            .iter()
            .map(|data| match data {
                Data::Quote(quote) => (quote.bid_size, quote.ask_size),
                other => panic!("unexpected data: {other:?}"),
            })
            .collect();
        assert_eq!(sizes, vec![(Quantity::from(100), Quantity::from(200)); 3]);
        assert_eq!(
            *WARNINGS.0.lock().unwrap(),
            vec![format!(
                "Rounded the sizes of 2 historical quote ticks for {instrument_id} to the instrument's size precision"
            )]
        );
    }

    #[rstest]
    fn test_trade_ticks_to_data_drops_unrepresentable_sizes() {
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");

        let data = trade_ticks_to_data(
            vec![
                trade(1_795_000_000, 230.5, 100.0),
                trade(1_795_000_001, 230.51, 0.4),
                trade(1_795_000_002, 230.52, 0.0),
                trade(1_795_000_003, 230.53, 7.0),
            ],
            instrument_id,
            IbPriceConverter::new(2),
            0,
        )
        .unwrap();

        let trades: Vec<_> = data
            .iter()
            .map(|data| match data {
                Data::Trade(trade) => (
                    trade.instrument_id,
                    trade.price.to_string(),
                    trade.size.to_string(),
                    trade.ts_event,
                ),
                other => panic!("unexpected data: {other:?}"),
            })
            .collect();
        assert_eq!(
            trades,
            vec![
                (
                    instrument_id,
                    "230.50".to_string(),
                    "100".to_string(),
                    UnixNanos::new(1_795_000_000_000_000_000)
                ),
                (
                    instrument_id,
                    "230.53".to_string(),
                    "7".to_string(),
                    UnixNanos::new(1_795_000_003_000_000_000)
                ),
            ]
        );
    }

    #[rstest]
    #[case::epoch(&[0], "Missing or invalid IB historical timestamp")]
    #[case::negative(&[-1], "out of range")]
    #[case::overflow(&[18_446_744_074], "out of range")]
    #[case::out_of_order(&[200, 100], "out of timestamp order")]
    fn test_trade_ticks_to_data_rejects_invalid_timestamps(
        #[case] seconds: &[i64],
        #[case] message: &str,
    ) {
        let error = trade_ticks_to_data(
            seconds
                .iter()
                .map(|second| trade(*second, 230.5, 1.0))
                .collect(),
            InstrumentId::from("AAPL.NASDAQ"),
            IbPriceConverter::new(2),
            0,
        )
        .unwrap_err();
        assert!(error.to_string().contains(message), "{error:#}");
    }

    #[rstest]
    fn test_trade_ticks_to_data_accepts_equal_timestamps() {
        let trades = trade_ticks_to_data(
            vec![trade(100, 230.5, 1.0), trade(100, 230.6, 2.0)],
            InstrumentId::from("AAPL.NASDAQ"),
            IbPriceConverter::new(2),
            0,
        )
        .unwrap();
        assert_eq!(trades.len(), 2);
        assert_eq!(
            trades.iter().map(data_ts_event).collect::<Vec<_>>(),
            [UnixNanos::new(100_000_000_000); 2]
        );
    }

    #[rstest]
    fn test_trade_ticks_to_data_fails_on_invalid_trade() {
        let error = trade_ticks_to_data(
            vec![trade(1_795_000_000, 230.5, -5.0)],
            InstrumentId::from("AAPL.NASDAQ"),
            IbPriceConverter::new(2),
            0,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Invalid historical trade tick for AAPL.NASDAQ"
        );
    }

    #[rstest]
    #[case::with_end(false, true, None, "2026-11-25T14:34:00Z", Some("60 S"), &[(Some("20261125 14:34:00 UTC"), "60 S")])]
    #[case::duration_only(true, false, None, "2026-11-25T14:34:00Z", Some("60 S"), &[(None, "60 S")])]
    #[case::between_paged(
        false,
        true,
        Some("2026-11-25T14:00:00Z"),
        "2026-11-25T14:34:00Z",
        None,
        &[(Some("20261125 14:34:00 UTC"), "1021 S"), (Some("20261125 14:16:59 UTC"), "1020 S")],
    )]
    #[case::between_without_bar_close(
        false,
        true,
        Some("2026-11-25T14:00:00.250Z"),
        "2026-11-25T14:00:00.750Z",
        None,
        &[],
    )]
    #[tokio::test]
    async fn test_historical_bars_date_modes(
        #[case] continuous_future: bool,
        #[case] use_rth: bool,
        #[case] start: Option<&str>,
        #[case] end: &str,
        #[case] duration: Option<&str>,
        #[case] pages: &'static [(Option<&'static str>, &'static str)],
    ) {
        let start = start.map(|s| s.parse::<Timestamp>().unwrap());
        let end = end.parse::<Timestamp>().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            for (page, &(end_date, duration)) in pages.iter().enumerate() {
                let request = read_ib_frame(&mut socket).await.unwrap();
                assert_eq!(frame_message_id(&request), 220);
                let mut fields = Vec::new();
                if let Some(end_date) = end_date {
                    proto_bytes_field(&mut fields, 3, end_date.as_bytes());
                } else {
                    assert!(!request.windows(4).any(|field| field == b" UTC"));
                }
                proto_bytes_field(&mut fields, 4, b"1 secs");
                proto_bytes_field(&mut fields, 5, duration.as_bytes());
                if use_rth {
                    proto_varint_field(&mut fields, 6, 1);
                }
                proto_bytes_field(&mut fields, 7, b"BID");
                proto_varint_field(&mut fields, 8, 2);
                assert!(
                    request.ends_with(&fields),
                    "unexpected bars request {request:?}"
                );

                let request_id = proto_varint_value(&request[5..]);
                let bars = if page == 0 {
                    vec![(end.as_second() - 1, 230.5)]
                } else {
                    let start_seconds = start.unwrap().as_second();
                    vec![(start_seconds - 2, 230.0), (start_seconds - 1, 230.25)]
                };

                for frame in historical_batch_frames(request_id, &bars) {
                    socket.write_all(&frame).await.unwrap();
                }
            }
            let mut extra_requests = 0;
            while let Some(frame) = read_ib_frame(&mut socket).await {
                extra_requests += usize::from(frame_message_id(&frame) == 220);
            }
            extra_requests
        });
        let ib_client = Arc::new(Client::connect(&address.to_string(), 936).await.unwrap());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let (instrument, contract_id, security_type) = if continuous_future {
            (
                InstrumentAny::from(futures_contract_es(None, None)),
                1_234,
                SecurityType::ContinuousFuture,
            )
        } else {
            (
                InstrumentAny::from(equity_aapl()),
                265_598,
                SecurityType::Stock,
            )
        };
        let instrument_id = instrument.id();
        provider.insert_test_instrument(instrument, contract_id, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id,
                security_type: Some(security_type),
                ..Default::default()
            },
        );
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);

        let bars = client
            .request_bars(
                vec!["1-SECOND-BID"],
                end,
                start,
                duration,
                None,
                Some(vec![instrument_id]),
                use_rth,
                5,
            )
            .await
            .unwrap();
        ib_client.disconnect().await;
        let extra_requests = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("fake TWS did not see the socket close")
            .unwrap();
        assert_eq!(extra_requests, 0);

        if pages.is_empty() {
            assert!(bars.is_empty());
            return;
        }

        let bar_type = BarType::from(format!("{instrument_id}-1-SECOND-BID-EXTERNAL").as_str());
        let expected: Vec<_> = start
            .into_iter()
            .chain(std::iter::once(end))
            .map(|ts| {
                let ts = UnixNanos::from(ts);
                (bar_type, ts, ts)
            })
            .collect();
        let actual: Vec<_> = bars
            .into_iter()
            .map(|bar| (bar.bar_type, bar.ts_event, bar.ts_init))
            .collect();
        assert_eq!(actual, expected);
    }

    // A request whose start equals its end asks for the bar that closes then, as the old
    // contract of a continuous future is asked at the roll
    #[rstest]
    #[case::dated(SecurityType::Stock)]
    #[case::continuous_future(SecurityType::ContinuousFuture)]
    #[tokio::test]
    async fn test_historical_bars_start_at_end_returns_the_bar_closing_then(
        #[case] security_type: SecurityType,
    ) {
        let end = Timestamp::from_second(Timestamp::now().as_second() - 60).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut socket = accept_fake_tws(&listener).await;
            let request = read_ib_frame(&mut socket).await.unwrap();
            assert_eq!(frame_message_id(&request), 220);
            let request_id = proto_varint_value(&request[5..]);

            for frame in historical_batch_frames(request_id, &[(end.as_second() - 1, 230.5)]) {
                socket.write_all(&frame).await.unwrap();
            }
            assert_eq!(read_ib_frame(&mut socket).await, None);
        });
        let ib_client = Arc::new(Client::connect(&address.to_string(), 936).await.unwrap());
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let instrument = InstrumentAny::from(equity_aapl());
        let instrument_id = instrument.id();
        provider.insert_test_instrument(instrument, 265_598, 1);
        provider.insert_test_contract(
            instrument_id,
            Contract {
                contract_id: 265_598,
                security_type: Some(security_type),
                ..Default::default()
            },
        );
        let client = HistoricalInteractiveBrokersClient::new(Arc::clone(&ib_client), provider);

        let bars = client
            .request_bars(
                vec!["1-SECOND-BID"],
                end,
                Some(end),
                None,
                None,
                Some(vec![instrument_id]),
                false,
                5,
            )
            .await
            .unwrap();
        ib_client.disconnect().await;
        server.await.unwrap();

        let times: Vec<_> = bars.iter().map(|bar| bar.ts_event).collect();
        assert_eq!(times, vec![UnixNanos::from(end)]);
    }

    // Refuses every contract details request (209) and returns the message IDs of
    // the requests after the handshake
    async fn serve_unknown_contracts(
        listener: tokio::net::TcpListener,
        done: tokio::sync::oneshot::Receiver<()>,
        code: i32,
    ) -> Vec<i32> {
        let mut socket = accept_fake_tws(&listener).await;
        let mut requests = Vec::new();
        let mut done = done;

        loop {
            let frame = tokio::select! {
                _ = &mut done => return requests,
                frame = read_ib_frame(&mut socket) => frame,
            };
            let Some(frame) = frame else {
                let _ = done.await;
                return requests;
            };
            let message_id = frame_message_id(&frame);
            requests.push(message_id);
            if message_id == 209 {
                let request_id = proto_varint_value(&frame[5..]);
                socket
                    .write_all(&error_frame(request_id, code, "Contract lookup failed"))
                    .await
                    .unwrap();
            }
        }
    }

    // Bars and ticks requests share their contract checks: neither contracts nor instrument IDs
    // fails at once, and an instrument ID IB has no contract for is looked up once, skipped,
    // and leaves no contract to request
    #[rstest]
    #[case::bars_without_inputs("bars", false, "Either contracts or instrument_ids must be provided", &[])]
    #[case::ticks_without_inputs("ticks", false, "Either contracts or instrument_ids must be provided", &[])]
    #[case::bars_unknown_contract("bars", true, "No valid contracts found after conversion", &[209, 209])]
    #[case::ticks_unknown_contract("ticks", true, "No valid contracts found after conversion", &[209, 209])]
    #[tokio::test]
    async fn test_historical_requests_check_contracts(
        #[case] request: &str,
        #[case] with_id: bool,
        #[case] expected_error: &str,
        #[case] expected_requests: &[i32],
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_unknown_contracts(listener, done_rx, 200));
        let handle = shared_client::get_or_connect(
            "127.0.0.1",
            port,
            if with_id { 931 } else { 932 } + i32::from(request == "ticks") * 2,
            5,
            std::time::Duration::from_secs(2),
            Some(0),
        )
        .await
        .unwrap();
        let client = HistoricalInteractiveBrokersClient::from_shared_client(
            handle,
            Arc::new(
                InteractiveBrokersInstrumentProvider::new(
                    InteractiveBrokersInstrumentProviderConfig::default(),
                )
                .unwrap(),
            ),
        );
        let instrument_ids = with_id.then(|| vec![InstrumentId::from("ZZZQ.XNAS")]);
        let end = Timestamp::from_second(1_795_000_000).unwrap();
        let start = Timestamp::from_second(1_794_990_000).unwrap();

        let error = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            if request == "bars" {
                client
                    .request_bars(
                        vec!["1-MINUTE-LAST"],
                        end,
                        Some(start),
                        None,
                        None,
                        instrument_ids,
                        true,
                        2,
                    )
                    .await
                    .map(|_| ())
                    .unwrap_err()
            } else {
                client
                    .request_ticks(
                        IbHistoricalTickType::Trades,
                        start,
                        end,
                        None,
                        instrument_ids,
                        true,
                        2,
                        10,
                    )
                    .await
                    .map(|_| ())
                    .unwrap_err()
            }
        })
        .await
        .unwrap();
        drop(client);
        done_tx.send(()).unwrap();
        let requests = server.await.unwrap();

        assert_eq!(error.to_string(), expected_error);
        assert_eq!(requests, expected_requests);
    }

    #[rstest]
    #[case::bars_refused("bars", 200, &[209, 209, 209, 209])]
    #[case::bars_unsettled("bars", 322, &[209, 209])]
    #[case::ticks_refused("ticks", 200, &[209, 209, 209, 209])]
    #[case::ticks_unsettled("ticks", 322, &[209, 209])]
    #[case::instruments_refused("instruments", 200, &[209, 209, 209, 209])]
    #[case::instruments_unsettled("instruments", 322, &[209, 209])]
    #[tokio::test]
    async fn test_historical_requests_retry_refusals_and_respect_backoff(
        #[case] request: &str,
        #[case] code: i32,
        #[case] expected_requests: &[i32],
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_unknown_contracts(listener, done_rx, code));
        let handle = shared_client::get_or_connect(
            "127.0.0.1",
            port,
            935,
            5,
            std::time::Duration::from_secs(2),
            Some(0),
        )
        .await
        .unwrap();
        let client = HistoricalInteractiveBrokersClient::from_shared_client(
            handle,
            Arc::new(
                InteractiveBrokersInstrumentProvider::new(
                    InteractiveBrokersInstrumentProviderConfig::default(),
                )
                .unwrap(),
            ),
        );
        let instrument_ids = vec![InstrumentId::from("ZZZQ.XNAS")];
        let end = Timestamp::from_second(1_795_000_000).unwrap();
        let start = Timestamp::from_second(1_794_990_000).unwrap();

        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let result = match request {
                    "bars" => client
                        .request_bars(
                            vec!["1-MINUTE-LAST"],
                            end,
                            Some(start),
                            None,
                            None,
                            Some(instrument_ids.clone()),
                            true,
                            2,
                        )
                        .await
                        .map(|_| ()),
                    "ticks" => client
                        .request_ticks(
                            IbHistoricalTickType::Trades,
                            start,
                            end,
                            None,
                            Some(instrument_ids.clone()),
                            true,
                            2,
                            10,
                        )
                        .await
                        .map(|_| ()),
                    "instruments" => {
                        let instruments = client
                            .request_instruments(Some(instrument_ids.clone()), None)
                            .await
                            .unwrap();
                        assert!(instruments.is_empty());
                        return;
                    }
                    _ => unreachable!(),
                };
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "No valid contracts found after conversion"
                );
            })
            .await
            .unwrap();
        }
        drop(client);
        done_tx.send(()).unwrap();
        let requests = server.await.unwrap();

        assert_eq!(requests, expected_requests);
    }

    #[rstest]
    #[case::config(false)]
    #[case::supplied_config(true)]
    #[tokio::test]
    async fn test_historical_connect_rejects_duplicates_before_connection(#[case] supplied: bool) {
        let duplicate_provider: InteractiveBrokersInstrumentProviderConfig =
            serde_json::from_value(serde_json::json!({
                "load_contracts": [{"conId": 265_598}, {"conId": 265_598}]
            }))
            .unwrap();

        let config = InteractiveBrokersDataClientConfig {
            host: "127.0.0.1".to_string(),
            port: 1,
            connection_timeout: 1,
            instrument_provider: duplicate_provider,
            ..Default::default()
        };

        let result = if supplied {
            let provider = InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap();

            HistoricalInteractiveBrokersClient::connect_with_provider(provider, config).await
        } else {
            HistoricalInteractiveBrokersClient::connect(config).await
        };

        let error = result.expect_err("duplicate config must fail before gateway connection");
        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::duplicate("load_contracts", None))
        );
    }
}
