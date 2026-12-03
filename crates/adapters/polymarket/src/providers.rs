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

//! Instrument provider for the Polymarket adapter.

use std::{collections::HashMap, fmt::Debug, sync::Arc};

use ahash::{AHashMap, AHashSet};
use alloy_primitives::{B256, U256};
use async_trait::async_trait;
use nautilus_common::providers::{InstrumentProvider, InstrumentStore};
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        consts::{GAMMA_CONDITION_IDS_BATCH_SIZE, POLYMARKET_VENUE},
        parse::parse_decimal_exact,
    },
    config::PolymarketInstrumentProviderConfig,
    filters::InstrumentFilter,
    http::{
        gamma::PolymarketGammaHttpClient,
        models::GammaTag,
        query::{GetGammaEventsParams, GetGammaMarketsParams},
    },
};

/// Provides Polymarket instruments via the Gamma API.
///
/// Wraps [`PolymarketGammaHttpClient`] with an [`InstrumentStore`] and a
/// `token_id` index for resolving WebSocket asset IDs to instruments.
///
/// Optional [`InstrumentFilter`]s control which instruments are loaded
/// during `load_all()`. Without filters, all active markets are fetched.
pub struct PolymarketInstrumentProvider {
    store: InstrumentStore,
    http_client: PolymarketGammaHttpClient,
    token_index: AHashMap<Ustr, InstrumentId>,
    filters: Vec<Arc<dyn InstrumentFilter>>,
    config: PolymarketInstrumentProviderConfig,
}

impl Debug for PolymarketInstrumentProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(PolymarketInstrumentProvider))
            .field("store", &self.store)
            .field("http_client", &self.http_client)
            .field("token_index_len", &self.token_index.len())
            .field("filters", &self.filters)
            .field("config", &self.config)
            .finish()
    }
}

impl PolymarketInstrumentProvider {
    /// Creates a new [`PolymarketInstrumentProvider`] with an empty store and no filters.
    ///
    /// # Errors
    ///
    /// Returns an error if selections contain duplicates or Gamma filters are invalid.
    pub fn new(
        http_client: PolymarketGammaHttpClient,
        config: Option<PolymarketInstrumentProviderConfig>,
    ) -> anyhow::Result<Self> {
        Self::with_filters(http_client, config, Vec::new())
    }

    /// Creates a new [`PolymarketInstrumentProvider`] with multiple filters.
    ///
    /// # Errors
    ///
    /// Returns an error if selections contain duplicates or Gamma filters are invalid.
    pub fn with_filters(
        http_client: PolymarketGammaHttpClient,
        config: Option<PolymarketInstrumentProviderConfig>,
        filters: Vec<Arc<dyn InstrumentFilter>>,
    ) -> anyhow::Result<Self> {
        let config = config.unwrap_or_default();
        config.validate()?;

        Ok(Self {
            store: InstrumentStore::new(),
            http_client,
            token_index: AHashMap::new(),
            filters,
            config,
        })
    }

    /// Creates a new [`PolymarketInstrumentProvider`] with a single filter.
    ///
    /// # Errors
    ///
    /// Returns an error if selections contain duplicates or Gamma filters are invalid.
    pub fn with_filter(
        http_client: PolymarketGammaHttpClient,
        config: Option<PolymarketInstrumentProviderConfig>,
        filter: Arc<dyn InstrumentFilter>,
    ) -> anyhow::Result<Self> {
        Self::with_filters(http_client, config, vec![filter])
    }

    /// Adds an instrument filter for subsequent `load_all()` calls.
    pub fn add_filter(&mut self, filter: Arc<dyn InstrumentFilter>) {
        self.filters.push(filter);
    }

    /// Clears all instrument filters, reverting to bulk load behavior.
    pub fn clear_filters(&mut self) {
        self.filters.clear();
    }

    /// Returns the instrument for the given token ID, if found.
    #[must_use]
    pub fn get_by_token_id(&self, token_id: &Ustr) -> Option<&InstrumentAny> {
        let instrument_id = self.token_index.get(token_id)?;
        self.store.find(instrument_id)
    }

    /// Builds a frozen snapshot mapping token IDs to instruments.
    ///
    /// Used to provide the WS handler task with a read-only lookup
    /// table after instruments have been loaded.
    #[must_use]
    pub fn build_token_map(&self) -> AHashMap<Ustr, InstrumentAny> {
        self.token_index
            .iter()
            .filter_map(|(token_id, instrument_id)| {
                self.store
                    .find(instrument_id)
                    .map(|inst| (*token_id, inst.clone()))
            })
            .collect()
    }

    /// Loads instruments for the given slugs additively into the store.
    ///
    /// Unlike [`Self::load_all`], this does **not** clear existing instruments or
    /// mark the store as initialized, allowing incremental loading of
    /// slug-based markets alongside bulk data.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request or parsing fails.
    pub async fn load_by_slugs(&mut self, slugs: Vec<String>) -> anyhow::Result<()> {
        let instruments = self.http_client.request_instruments_by_slugs(slugs).await?;
        self.add_instruments(instruments);

        Ok(())
    }

    /// Returns a clone of the configured instrument filters.
    #[must_use]
    pub fn filters(&self) -> Vec<Arc<dyn InstrumentFilter>> {
        self.filters.clone()
    }

    /// Returns a reference to the underlying HTTP client.
    #[must_use]
    pub fn http_client(&self) -> &PolymarketGammaHttpClient {
        &self.http_client
    }

    /// Returns the configured provider config.
    #[must_use]
    pub fn config(&self) -> &PolymarketInstrumentProviderConfig {
        &self.config
    }

    /// Fetches available tags from the Gamma API.
    pub async fn list_tags(&self) -> anyhow::Result<Vec<GammaTag>> {
        self.http_client.request_tags().await
    }

    pub fn add_instruments(&mut self, instruments: Vec<InstrumentAny>) {
        for inst in &instruments {
            self.token_index
                .insert(Ustr::from(inst.raw_symbol().as_str()), inst.id());
        }
        self.store.add_bulk(instruments);
    }

    /// Loads instruments for the given event slugs additively into the store.
    ///
    /// Unlike [`Self::load_all`], this does **not** clear existing instruments or
    /// mark the store as initialized, allowing incremental loading of
    /// event-scoped markets alongside bulk data.
    pub async fn load_by_event_slugs(&mut self, slugs: Vec<String>) -> anyhow::Result<()> {
        let instruments = self
            .http_client
            .request_instruments_by_event_slugs(slugs)
            .await?;
        self.add_instruments(instruments);
        Ok(())
    }

    /// Loads instruments for the given Gamma series IDs additively into the store.
    ///
    /// Resolves each series to its active, unresolved events and loads their
    /// markets. Unlike [`Self::load_all`], this does **not** clear existing
    /// instruments or mark the store as initialized.
    pub async fn load_by_series_ids(&mut self, series_ids: Vec<u64>) -> anyhow::Result<()> {
        let instruments = self
            .http_client
            .request_instruments_by_event_params(series_events_params(series_ids))
            .await?;
        self.add_instruments(instruments);
        Ok(())
    }

    /// Initializes the provider using its configured bootstrap scope.
    pub async fn initialize(&mut self, reload: bool) -> anyhow::Result<()> {
        if self.store.is_initialized() && !reload {
            return Ok(());
        }

        let should_load_all = has_bootstrap_scope(&self.config, &self.filters);
        let has_load_ids = self.config.has_load_ids();

        if !should_load_all && !has_load_ids {
            if self.config.log_warnings {
                log::warn!(
                    "No Polymarket instrument bootstrap configured: set instrument_config.load_all, instrument_config.load_ids, instrument_config.filters, instrument_config.event_slugs, instrument_config.market_slugs, instrument_config.event_slug_builder, or instrument_config.series_ids, or register an instrument filter"
                );
            }
            return Ok(());
        }

        // Registered `InstrumentFilter`s take precedence over the Gamma filter map,
        // so say when the map is being dropped rather than ignoring it silently.
        self.log_filter_precedence();

        if should_load_all {
            self.load_scoped_all().await?;
        }

        if has_load_ids {
            // Deliberately not passed `config.filters`: `load_ids` names instruments
            // explicitly, so intersecting it with the filter map would silently drop
            // any ID that falls outside those filters. The scopes are additive, and
            // an explicitly requested instrument is requested unconditionally.
            let load_ids = self.config.load_ids.clone().unwrap_or_default();
            self.load_ids(&load_ids, None).await?;
        }

        // Registered filters take precedence over the `filters` map, so a map paired with an
        // accept-only filter loads nothing while `should_load_all()` still reports true. Latching
        // empty would strand the provider against a later `initialize(false)`.
        let sourced_by_registered_filters = !has_load_ids && !self.filters.is_empty();

        if sourced_by_registered_filters && self.store.count() == 0 {
            return Ok(());
        }

        self.store.set_initialized();
        Ok(())
    }

    pub(crate) async fn fetch_bootstrap_candidates(
        &self,
    ) -> anyhow::Result<(Vec<InstrumentAny>, Vec<InstrumentAny>)> {
        self.log_filter_precedence();
        fetch_configured_scope(&self.http_client, &self.config, &self.filters, true).await
    }

    fn log_filter_precedence(&self) {
        if self.config.log_warnings
            && !self.filters.is_empty()
            && self.config.has_nonempty_filters()
        {
            log::warn!(
                "Registered instrument filters take precedence: instrument_config.filters is ignored for this bootstrap"
            );
        }
    }

    async fn load_scoped_all(&mut self) -> anyhow::Result<()> {
        let event_slugs = self.config.resolve_event_slugs()?;
        let market_slugs = self
            .config
            .market_slugs
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|slug| !slug.trim().is_empty())
            .collect::<Vec<_>>();
        let series_ids = self.config.series_ids.clone().unwrap_or_default();

        // The clearing bulk load must run before the additive scoped loads.
        // Explicit scoping never broadens into an unfiltered full-universe fetch,
        // but every filter-driven query is bounded, so it composes with explicit
        // scopes instead of being silently dropped. Registered `InstrumentFilter`s
        // count here just as the Gamma filter map does, otherwise this path would
        // drop them while `fetch_configured_instruments` keeps them, and the
        // bootstrap and interval-refresh universes would diverge.
        //
        // This deliberately does not go through `load_all`, which marks the store
        // initialized on completion. The additive scopes below are still
        // outstanding at this point, and a failure in one of them would otherwise
        // leave an initialized-but-incomplete store that makes a subsequent
        // `initialize(false)` short-circuit and skip the missing scopes for good.
        if !self.config.has_explicit_scope()
            || self.config.has_nonempty_filters()
            || !self.filters.is_empty()
        {
            let filters = self.config.filters.clone();
            let instruments = self.fetch_bulk_instruments(filters.as_ref()).await?;
            self.replace_instruments(instruments);
        }

        if !series_ids.is_empty() {
            self.load_by_series_ids(series_ids).await?;
        }

        if !event_slugs.is_empty() {
            self.load_by_event_slugs(event_slugs).await?;
        }

        if !market_slugs.is_empty() {
            self.load_by_slugs(market_slugs).await?;
        }

        Ok(())
    }

    /// Fetches the bulk instrument universe without mutating provider state.
    ///
    /// Registered [`InstrumentFilter`]s take precedence; otherwise a non-empty
    /// Gamma filter map bounds the query, and an absent or empty map falls back
    /// to the full universe.
    async fn fetch_bulk_instruments(
        &self,
        filters: Option<&HashMap<String, String>>,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        if !self.filters.is_empty() {
            return fetch_instruments(&self.http_client, &self.filters).await;
        }

        match filters {
            Some(map) if !map.is_empty() => {
                let params = build_gamma_params_from_hashmap(map)?;
                self.http_client.request_instruments_by_params(params).await
            }
            _ => self.http_client.request_instruments().await,
        }
    }

    /// Replaces the store contents, leaving the initialized flag untouched.
    ///
    /// Callers that complete a full bootstrap are responsible for marking the
    /// store initialized once every scope has succeeded.
    fn replace_instruments(&mut self, instruments: Vec<InstrumentAny>) {
        self.store.clear();
        self.token_index.clear();
        self.add_instruments(instruments);
    }

    pub(crate) fn replace_bootstrap_instruments(&mut self, instruments: Vec<InstrumentAny>) {
        self.replace_instruments(instruments);

        if self.config.has_load_ids() || self.filters.is_empty() || self.store.count() != 0 {
            self.store.set_initialized();
        }
    }
}

/// Fetches instruments from the Gamma API, respecting any configured filters.
pub async fn fetch_instruments(
    http_client: &PolymarketGammaHttpClient,
    filters: &[Arc<dyn InstrumentFilter>],
) -> anyhow::Result<Vec<InstrumentAny>> {
    let mut instruments = fetch_instrument_sources(http_client, filters).await?;
    retain_first_instruments(&mut instruments);
    instruments.retain(|inst| filters.iter().all(|f| f.accept(inst)));
    Ok(instruments)
}

pub(crate) fn retain_first_instruments(instruments: &mut Vec<InstrumentAny>) {
    let mut seen = AHashSet::new();
    instruments.retain(|inst| seen.insert(inst.id()));
}

pub(crate) async fn fetch_instrument_sources(
    http_client: &PolymarketGammaHttpClient,
    filters: &[Arc<dyn InstrumentFilter>],
) -> anyhow::Result<Vec<InstrumentAny>> {
    if filters.is_empty() {
        return http_client.request_instruments().await;
    }

    let mut instruments = Vec::new();

    for filter in filters {
        if let Some(slugs) = filter.market_slugs()
            && !slugs.is_empty()
        {
            let result = http_client.request_instruments_by_slugs(slugs).await?;
            instruments.extend(result);
        }

        if let Some(event_slugs) = filter.event_slugs()
            && !event_slugs.is_empty()
        {
            let result = http_client
                .request_instruments_by_event_slugs(event_slugs)
                .await?;
            instruments.extend(result);
        }

        if let Some(params) = filter.query_params() {
            let result = http_client.request_instruments_by_params(params).await?;
            instruments.extend(result);
        }

        if let Some(event_queries) = filter.event_queries() {
            for (event_slug, params) in event_queries {
                let result = http_client
                    .request_instruments_by_event_query(&event_slug, params)
                    .await?;
                instruments.extend(result);
            }
        }

        if let Some(params) = filter.event_params() {
            let result = http_client
                .request_instruments_by_event_params(params)
                .await?;
            instruments.extend(result);
        }

        if let Some(params) = filter.search_params() {
            let result = http_client.request_instruments_by_search(params).await?;
            instruments.extend(result);
        }
    }

    Ok(instruments)
}

/// Fetches instruments using the configured provider bootstrap scope without
/// mutating any provider state.
pub async fn fetch_configured_instruments(
    http_client: &PolymarketGammaHttpClient,
    config: &PolymarketInstrumentProviderConfig,
    filters: &[Arc<dyn InstrumentFilter>],
) -> anyhow::Result<Vec<InstrumentAny>> {
    let (mut candidates, explicit) =
        fetch_configured_candidates(http_client, config, filters).await?;
    retain_first_instruments(&mut candidates);
    candidates.retain(|inst| filters.iter().all(|f| f.accept(inst)));
    candidates.extend(explicit);
    let mut seen = AHashSet::new();
    candidates.retain(|inst| seen.insert(inst.id()));
    Ok(candidates)
}

// Explicit scopes bypass acceptance predicates, including when they overlap a filter source.
pub(crate) async fn fetch_configured_candidates(
    http_client: &PolymarketGammaHttpClient,
    config: &PolymarketInstrumentProviderConfig,
    filters: &[Arc<dyn InstrumentFilter>],
) -> anyhow::Result<(Vec<InstrumentAny>, Vec<InstrumentAny>)> {
    fetch_configured_scope(http_client, config, filters, false).await
}

async fn fetch_configured_scope(
    http_client: &PolymarketGammaHttpClient,
    config: &PolymarketInstrumentProviderConfig,
    filters: &[Arc<dyn InstrumentFilter>],
    bootstrap: bool,
) -> anyhow::Result<(Vec<InstrumentAny>, Vec<InstrumentAny>)> {
    config.validate()?;

    let mut candidates = Vec::new();
    let mut instruments = Vec::new();

    if has_bootstrap_scope(config, filters) {
        let has_explicit_scope = config.has_explicit_scope();
        let event_slugs = config.resolve_event_slugs()?;

        let market_slugs = config
            .market_slugs
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|slug| !slug.trim().is_empty())
            .collect::<Vec<_>>();

        let series_ids = config.series_ids.clone().unwrap_or_default();

        // Explicit scoping never broadens into an unfiltered full-universe
        // fetch, but every filter-driven query is bounded, so it composes with
        // explicit series and slug scopes instead of being silently dropped.
        // This mirrors `load_scoped_all`, which the interval refresh and
        // `request_instruments` paths must stay consistent with.
        if !filters.is_empty() {
            candidates = fetch_instrument_sources(http_client, filters).await?;
        } else if let Some(map) = config.filters.as_ref().filter(|map| !map.is_empty()) {
            let params = build_gamma_params_from_hashmap(map)?;
            instruments.extend(http_client.request_instruments_by_params(params).await?);
        } else if !has_explicit_scope {
            instruments.extend(http_client.request_instruments().await?);
        }

        if !series_ids.is_empty() {
            instruments.extend(
                http_client
                    .request_instruments_by_event_params(series_events_params(series_ids))
                    .await?,
            );
        }

        if !event_slugs.is_empty() {
            instruments.extend(
                http_client
                    .request_instruments_by_event_slugs(event_slugs)
                    .await?,
            );
        }

        if !market_slugs.is_empty() {
            instruments.extend(
                http_client
                    .request_instruments_by_slugs(market_slugs)
                    .await?,
            );
        }
    }

    if config.has_load_ids() {
        let load_ids = config.load_ids.as_deref().unwrap_or_default();
        load_configured_ids(
            http_client,
            load_ids,
            &candidates,
            &mut instruments,
            bootstrap,
        )
        .await?;
    }

    Ok((candidates, instruments))
}

async fn load_configured_ids(
    http_client: &PolymarketGammaHttpClient,
    load_ids: &[InstrumentId],
    candidates: &[InstrumentAny],
    explicit: &mut Vec<InstrumentAny>,
    reuse_loaded_ids: bool,
) -> anyhow::Result<()> {
    let mut conditions = if reuse_loaded_ids {
        missing_configured_conditions(load_ids, candidates, explicit)?
    } else {
        load_ids
            .iter()
            .map(validated_condition_id)
            .collect::<anyhow::Result<Vec<_>>>()?
    };

    conditions.sort_unstable();
    conditions.dedup();

    // Extra predicates would omit instruments explicitly named outside the discovery scope
    for chunk in conditions.chunks(GAMMA_CONDITION_IDS_BATCH_SIZE) {
        let params = GetGammaMarketsParams {
            condition_ids: Some(chunk.to_vec()),
            ..Default::default()
        };

        explicit.extend(http_client.request_instruments_by_params(params).await?);
    }

    Ok(())
}

fn missing_configured_conditions(
    load_ids: &[InstrumentId],
    candidates: &[InstrumentAny],
    explicit: &mut Vec<InstrumentAny>,
) -> anyhow::Result<Vec<String>> {
    let mut found: AHashSet<_> = explicit.iter().map(Instrument::id).collect();
    let candidates: AHashMap<_, _> = candidates.iter().map(|inst| (inst.id(), inst)).collect();
    let mut missing = Vec::new();

    for id in load_ids {
        let condition = validated_condition_id(id)?;
        if !found.insert(*id) {
            continue;
        }

        if let Some(instrument) = candidates.get(id) {
            explicit.push((*instrument).clone());
        } else {
            missing.push(condition);
        }
    }

    Ok(missing)
}

// Registered filters live on the provider, not the config, so the config predicate alone cannot
// see them. Source methods are deliberately not evaluated: they are documented as re-evaluated
// each load cycle, so probing here would consume a batch the fetch then misses.
fn has_bootstrap_scope(
    config: &PolymarketInstrumentProviderConfig,
    filters: &[Arc<dyn InstrumentFilter>],
) -> bool {
    config.should_load_all() || !filters.is_empty()
}

/// Builds the Gamma events query that resolves series IDs to their active,
/// unresolved events.
fn series_events_params(series_ids: Vec<u64>) -> GetGammaEventsParams {
    GetGammaEventsParams {
        series_id: Some(series_ids),
        active: Some(true),
        closed: Some(false),
        ..Default::default()
    }
}

/// Extracts the condition ID from an instrument symbol.
///
/// Polymarket instrument symbols follow the pattern `{condition_id}-{token_id}`.
/// The `condition_id` is a hex string (e.g. `0xabc123...`) and the `token_id` is a
/// large decimal number. This extracts the `condition_id` by splitting at the last `-`.
pub fn extract_condition_id(instrument_id: &InstrumentId) -> anyhow::Result<String> {
    let symbol = instrument_id.symbol.as_str();
    symbol
        .rfind('-')
        .map(|idx| symbol[..idx].to_string())
        .ok_or_else(|| {
            anyhow::anyhow!("Cannot extract condition_id from symbol '{symbol}': no '-' separator")
        })
}

pub(crate) fn validated_condition_id(instrument_id: &InstrumentId) -> anyhow::Result<String> {
    let parts = instrument_id.symbol.as_str().rsplit_once('-');
    anyhow::ensure!(
        instrument_id.venue == *POLYMARKET_VENUE
            && parts.is_some_and(|(condition_id, token_id)| {
                condition_id.starts_with("0x")
                    && condition_id.parse::<B256>().is_ok()
                    && !token_id.is_empty()
                    && token_id.bytes().all(|byte| byte.is_ascii_digit())
                    && token_id.parse::<U256>().is_ok()
            }),
        "Invalid Polymarket instrument ID {instrument_id}; expected <0x-prefixed 32-byte condition ID>-<decimal uint256 token ID>.POLYMARKET"
    );
    extract_condition_id(instrument_id)
}

/// Extracts the token ID from an instrument symbol.
///
/// Polymarket instrument symbols follow the pattern `{condition_id}-{token_id}`. This extracts the
/// `token_id` by splitting at the last `-`.
pub(crate) fn extract_token_id(instrument_id: &InstrumentId) -> anyhow::Result<String> {
    let symbol = instrument_id.symbol.as_str();
    symbol
        .rsplit_once('-')
        .map(|(_, token_id)| token_id.to_string())
        .ok_or_else(|| {
            anyhow::anyhow!("Cannot extract token_id from symbol '{symbol}': no '-' separator")
        })
}

/// Builds validated market keyset parameters from string key/value filters.
///
/// # Errors
///
/// Returns an error if keys are unknown, values are malformed, or filter combinations are invalid.
pub fn build_gamma_params_from_hashmap(
    map: &HashMap<String, String>,
) -> anyhow::Result<GetGammaMarketsParams> {
    for key in map.keys() {
        match key.as_str() {
            "is_active"
            | "active"
            | "closed"
            | "archived"
            | "id"
            | "limit"
            | "offset"
            | "order"
            | "ascending"
            | "slug"
            | "clob_token_ids"
            | "condition_ids"
            | "question_ids"
            | "market_maker_address"
            | "liquidity_num_min"
            | "liquidity_num_max"
            | "volume_num_min"
            | "volume_num_max"
            | "start_date_min"
            | "start_date_max"
            | "end_date_min"
            | "end_date_max"
            | "tag_id"
            | "related_tags"
            | "tag_match"
            | "decimalized"
            | "cyom"
            | "rfq_enabled"
            | "uma_resolution_status"
            | "game_id"
            | "sports_market_types"
            | "include_tag"
            | "locale"
            | "max_markets" => {}
            _ => anyhow::bail!("Unknown Gamma market filter key '{key}'"),
        }
    }

    let mut params = GetGammaMarketsParams::default();

    if map
        .get("is_active")
        .map(|value| parse_gamma_filter_bool("market", "is_active", value))
        .transpose()?
        .unwrap_or(false)
    {
        params.active = Some(true);
        params.archived = Some(false);
        params.closed = Some(false);
    }

    if let Some(v) = map.get("active") {
        params.active = Some(parse_gamma_filter_bool("market", "active", v)?);
    }

    if let Some(v) = map.get("closed") {
        params.closed = Some(parse_gamma_filter_bool("market", "closed", v)?);
    }

    if let Some(v) = map.get("archived") {
        params.archived = Some(parse_gamma_filter_bool("market", "archived", v)?);
    }

    if let Some(v) = map.get("id") {
        params.id = Some(parse_gamma_numeric_filter_list("market", "id", v)?);
    }

    if let Some(v) = map.get("slug") {
        params.slug = Some(parse_gamma_filter_list("market", "slug", v)?);
    }

    if let Some(v) = map.get("tag_id") {
        params.tag_id = Some(parse_gamma_numeric_filter_list("market", "tag_id", v)?);
    }

    if let Some(v) = map.get("condition_ids") {
        params.condition_ids = Some(parse_gamma_filter_list("market", "condition_ids", v)?);
    }

    if let Some(v) = map.get("clob_token_ids") {
        params.clob_token_ids = Some(parse_gamma_filter_list("market", "clob_token_ids", v)?);
    }

    if let Some(v) = map.get("question_ids") {
        params.question_ids = Some(parse_gamma_filter_list("market", "question_ids", v)?);
    }

    if let Some(v) = map.get("market_maker_address") {
        params.market_maker_address = Some(parse_gamma_filter_list(
            "market",
            "market_maker_address",
            v,
        )?);
    }

    if let Some(v) = map.get("liquidity_num_min") {
        params.liquidity_num_min = Some(parse_gamma_filter_decimal(
            "market",
            "liquidity_num_min",
            v,
        )?);
    }

    if let Some(v) = map.get("liquidity_num_max") {
        params.liquidity_num_max = Some(parse_gamma_filter_decimal(
            "market",
            "liquidity_num_max",
            v,
        )?);
    }

    if let Some(v) = map.get("volume_num_min") {
        params.volume_num_min = Some(parse_gamma_filter_decimal("market", "volume_num_min", v)?);
    }

    if let Some(v) = map.get("volume_num_max") {
        params.volume_num_max = Some(parse_gamma_filter_decimal("market", "volume_num_max", v)?);
    }

    if let Some(v) = map.get("order") {
        params.order = Some(parse_gamma_filter_string("market", "order", v)?);
    }

    if let Some(v) = map.get("ascending") {
        params.ascending = Some(parse_gamma_filter_bool("market", "ascending", v)?);
    }

    if let Some(v) = map.get("limit") {
        params.limit = Some(parse_gamma_filter_u32("market", "limit", v)?.min(100));
    }

    if let Some(v) = map.get("offset") {
        params.offset = Some(parse_gamma_filter_u32("market", "offset", v)?);
    }

    if let Some(v) = map.get("start_date_min") {
        params.start_date_min = Some(parse_gamma_filter_string("market", "start_date_min", v)?);
    }

    if let Some(v) = map.get("start_date_max") {
        params.start_date_max = Some(parse_gamma_filter_string("market", "start_date_max", v)?);
    }

    if let Some(v) = map.get("end_date_min") {
        params.end_date_min = Some(parse_gamma_filter_string("market", "end_date_min", v)?);
    }

    if let Some(v) = map.get("end_date_max") {
        params.end_date_max = Some(parse_gamma_filter_string("market", "end_date_max", v)?);
    }

    if let Some(v) = map.get("related_tags") {
        params.related_tags = Some(parse_gamma_filter_bool("market", "related_tags", v)?);
    }

    if let Some(v) = map.get("tag_match") {
        params.tag_match = Some(parse_gamma_filter_string("market", "tag_match", v)?);
    }

    if let Some(v) = map.get("decimalized") {
        params.decimalized = Some(parse_gamma_filter_bool("market", "decimalized", v)?);
    }

    if let Some(v) = map.get("cyom") {
        params.cyom = Some(parse_gamma_filter_bool("market", "cyom", v)?);
    }

    if let Some(v) = map.get("rfq_enabled") {
        params.rfq_enabled = Some(parse_gamma_filter_bool("market", "rfq_enabled", v)?);
    }

    if let Some(v) = map.get("uma_resolution_status") {
        params.uma_resolution_status = Some(parse_gamma_filter_string(
            "market",
            "uma_resolution_status",
            v,
        )?);
    }

    if let Some(v) = map.get("game_id") {
        params.game_id = Some(parse_gamma_filter_string("market", "game_id", v)?);
    }

    if let Some(v) = map.get("sports_market_types") {
        params.sports_market_types =
            Some(parse_gamma_filter_list("market", "sports_market_types", v)?);
    }

    if let Some(v) = map.get("include_tag") {
        params.include_tag = Some(parse_gamma_filter_bool("market", "include_tag", v)?);
    }

    if let Some(v) = map.get("locale") {
        params.locale = Some(parse_gamma_filter_string("market", "locale", v)?);
    }

    if let Some(v) = map.get("max_markets") {
        params.max_markets = Some(parse_gamma_filter_u32("market", "max_markets", v)?);
    }

    params.validate_keyset().map_err(|e| anyhow::anyhow!(e))?;
    Ok(params)
}

/// Builds validated event keyset parameters from string key/value filters.
///
/// # Errors
///
/// Returns an error if keys are unknown, values are malformed, or filter combinations are invalid.
pub fn build_gamma_event_params_from_hashmap(
    map: &HashMap<String, String>,
) -> anyhow::Result<GetGammaEventsParams> {
    for key in map.keys() {
        match key.as_str() {
            "is_active" | "active" | "closed" | "archived" | "id" | "slug" | "live"
            | "featured" | "cyom" | "title_search" | "liquidity_min" | "liquidity_max"
            | "volume_min" | "volume_max" | "start_date_min" | "start_date_max"
            | "end_date_min" | "end_date_max" | "start_time_min" | "start_time_max" | "tag_id"
            | "tag_slug" | "exclude_tag_id" | "related_tags" | "tag_match" | "series_id"
            | "game_id" | "event_date" | "event_week" | "featured_order" | "recurrence"
            | "created_by" | "parent_event_id" | "include_children" | "partner_slug"
            | "include_chat" | "include_template" | "include_best_lines" | "locale" | "order"
            | "ascending" | "limit" | "offset" | "max_events" => {}
            _ => anyhow::bail!("Unknown Gamma event filter key '{key}'"),
        }
    }

    let mut params = GetGammaEventsParams::default();

    if map
        .get("is_active")
        .map(|value| parse_gamma_filter_bool("event", "is_active", value))
        .transpose()?
        .unwrap_or(false)
    {
        params.active = Some(true);
        params.archived = Some(false);
        params.closed = Some(false);
    }

    macro_rules! set_bool {
        ($field:ident) => {
            if let Some(value) = map.get(stringify!($field)) {
                params.$field = Some(parse_gamma_filter_bool("event", stringify!($field), value)?);
            }
        };
    }
    macro_rules! set_string {
        ($field:ident) => {
            if let Some(value) = map.get(stringify!($field)) {
                params.$field = Some(parse_gamma_filter_string(
                    "event",
                    stringify!($field),
                    value,
                )?);
            }
        };
    }
    macro_rules! set_decimal {
        ($field:ident) => {
            if let Some(value) = map.get(stringify!($field)) {
                params.$field = Some(parse_gamma_filter_decimal(
                    "event",
                    stringify!($field),
                    value,
                )?);
            }
        };
    }
    macro_rules! set_u32 {
        ($field:ident) => {
            if let Some(value) = map.get(stringify!($field)) {
                params.$field = Some(parse_gamma_filter_u32("event", stringify!($field), value)?);
            }
        };
    }
    macro_rules! set_u64 {
        ($field:ident) => {
            if let Some(value) = map.get(stringify!($field)) {
                params.$field = Some(parse_gamma_filter_u64("event", stringify!($field), value)?);
            }
        };
    }
    macro_rules! set_strings {
        ($field:ident) => {
            if let Some(value) = map.get(stringify!($field)) {
                params.$field = Some(parse_gamma_filter_list("event", stringify!($field), value)?);
            }
        };
    }
    macro_rules! set_u64s {
        ($field:ident) => {
            if let Some(value) = map.get(stringify!($field)) {
                params.$field = Some(parse_gamma_numeric_filter_list(
                    "event",
                    stringify!($field),
                    value,
                )?);
            }
        };
    }

    set_bool!(active);
    set_bool!(closed);
    set_bool!(archived);
    set_bool!(live);
    set_bool!(featured);
    set_bool!(cyom);
    set_bool!(related_tags);
    set_bool!(featured_order);
    set_bool!(include_children);
    set_bool!(include_chat);
    set_bool!(include_template);
    set_bool!(include_best_lines);
    set_bool!(ascending);
    set_strings!(slug);
    set_strings!(created_by);
    set_u64s!(id);
    set_u64s!(tag_id);
    set_u64s!(exclude_tag_id);
    set_u64s!(series_id);
    set_u64s!(game_id);
    set_string!(title_search);
    set_string!(start_date_min);
    set_string!(start_date_max);
    set_string!(end_date_min);
    set_string!(end_date_max);
    set_string!(start_time_min);
    set_string!(start_time_max);
    set_string!(tag_slug);
    set_string!(tag_match);
    set_string!(event_date);
    set_string!(recurrence);
    set_string!(partner_slug);
    set_string!(locale);
    set_string!(order);
    set_decimal!(liquidity_min);
    set_decimal!(liquidity_max);
    set_decimal!(volume_min);
    set_decimal!(volume_max);
    set_u32!(event_week);
    set_u32!(limit);
    set_u32!(offset);
    set_u32!(max_events);
    set_u64!(parent_event_id);

    params.validate_keyset().map_err(anyhow::Error::msg)?;
    Ok(params)
}

fn parse_gamma_filter_bool(scope: &str, key: &str, value: &str) -> anyhow::Result<bool> {
    if value.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        anyhow::bail!("Gamma {scope} filter '{key}' must be true or false, was '{value}'")
    }
}

fn parse_gamma_filter_u32(scope: &str, key: &str, value: &str) -> anyhow::Result<u32> {
    value.parse::<u32>().map_err(|e| {
        anyhow::anyhow!("Gamma {scope} filter '{key}' must be an unsigned integer: {e}")
    })
}

fn parse_gamma_filter_u64(scope: &str, key: &str, value: &str) -> anyhow::Result<u64> {
    value.parse::<u64>().map_err(|e| {
        anyhow::anyhow!("Gamma {scope} filter '{key}' must be an unsigned integer: {e}")
    })
}

fn parse_gamma_filter_decimal(scope: &str, key: &str, value: &str) -> anyhow::Result<Decimal> {
    parse_decimal_exact(value)
        .map_err(|e| anyhow::anyhow!("Gamma {scope} filter '{key}' must be a decimal number: {e}"))
}

fn parse_gamma_filter_list(scope: &str, key: &str, value: &str) -> anyhow::Result<Vec<String>> {
    let values = value
        .split(',')
        .map(str::trim)
        .map(str::to_string)
        .collect::<Vec<_>>();

    if values.is_empty() || values.iter().any(String::is_empty) {
        anyhow::bail!("Gamma {scope} filter '{key}' must contain non-empty comma-separated values")
    }

    Ok(values)
}

fn parse_gamma_numeric_filter_list(
    scope: &str,
    key: &str,
    value: &str,
) -> anyhow::Result<Vec<u64>> {
    parse_gamma_filter_list(scope, key, value)?
        .into_iter()
        .map(|item| {
            item.parse::<u64>().map_err(|e| {
                anyhow::anyhow!(
                    "Gamma {scope} filter '{key}' values must be unsigned integers: {e}"
                )
            })
        })
        .collect()
}

fn parse_gamma_filter_string(scope: &str, key: &str, value: &str) -> anyhow::Result<String> {
    if value.trim().is_empty() {
        anyhow::bail!("Gamma {scope} filter '{key}' cannot be empty")
    }
    Ok(value.to_string())
}

/// Resolves a tag slug to a tag ID by querying the Gamma tags endpoint.
pub async fn resolve_tag_slug(
    client: &PolymarketGammaHttpClient,
    slug: &str,
) -> anyhow::Result<u64> {
    let tags = client.request_tags().await?;
    let tag_id = tags
        .iter()
        .find(|t| t.slug.as_deref() == Some(slug))
        .map(|t| t.id.as_str())
        .ok_or_else(|| anyhow::anyhow!("Tag slug '{slug}' not found"))?;
    tag_id
        .parse::<u64>()
        .map_err(|e| anyhow::anyhow!("Tag slug '{slug}' returned invalid ID '{tag_id}': {e}"))
}

#[async_trait(?Send)]
impl InstrumentProvider for PolymarketInstrumentProvider {
    fn store(&self) -> &InstrumentStore {
        &self.store
    }

    fn store_mut(&mut self) -> &mut InstrumentStore {
        &mut self.store
    }

    async fn load_all(&mut self, filters: Option<&HashMap<String, String>>) -> anyhow::Result<()> {
        let instruments = self.fetch_bulk_instruments(filters).await?;
        self.replace_instruments(instruments);
        self.store.set_initialized();

        Ok(())
    }

    async fn load_ids(
        &mut self,
        instrument_ids: &[InstrumentId],
        filters: Option<&HashMap<String, String>>,
    ) -> anyhow::Result<()> {
        for instrument_id in instrument_ids {
            validated_condition_id(instrument_id)?;
        }

        let missing: Vec<_> = instrument_ids
            .iter()
            .filter(|id| !self.store.contains(id))
            .collect();

        if missing.is_empty() {
            return Ok(());
        }

        // Extract unique condition IDs from instrument symbols
        // Symbol format: "{condition_id}-{token_id}"
        let mut condition_ids: Vec<String> = missing
            .iter()
            .map(|id| extract_condition_id(id))
            .collect::<anyhow::Result<_>>()?;
        condition_ids.sort();
        condition_ids.dedup();

        if condition_ids.is_empty() {
            return Ok(());
        }

        let base_params = filters
            .map(build_gamma_params_from_hashmap)
            .transpose()?
            .unwrap_or_default();

        for chunk in condition_ids.chunks(GAMMA_CONDITION_IDS_BATCH_SIZE) {
            let params = GetGammaMarketsParams {
                condition_ids: Some(chunk.to_vec()),
                ..base_params.clone()
            };
            let instruments = self
                .http_client
                .request_instruments_by_params(params)
                .await?;
            self.add_instruments(instruments);
        }

        Ok(())
    }

    async fn load(
        &mut self,
        instrument_id: &InstrumentId,
        filters: Option<&HashMap<String, String>>,
    ) -> anyhow::Result<()> {
        if self.store.contains(instrument_id) {
            return Ok(());
        }

        // Try direct fetch via condition_id extracted from symbol
        if let Ok(cid) = extract_condition_id(instrument_id) {
            let params = GetGammaMarketsParams {
                condition_ids: Some(vec![cid]),
                ..Default::default()
            };

            if let Ok(instruments) = self.http_client.request_instruments_by_params(params).await {
                self.add_instruments(instruments);

                if self.store.contains(instrument_id) {
                    return Ok(());
                }
            }
        }

        // Fallback: full load_all if not initialized. A provider with an explicit
        // scope is excluded: `load_all` would broaden it into the full-universe
        // fetch that scoping exists to avoid, and would also clear the partially
        // loaded store and mark it initialized, making a later `initialize(false)`
        // skip the scopes it still owes after a failed bootstrap.
        if !self.store.is_initialized() && !self.config.has_explicit_scope() {
            self.load_all(filters).await?;
        }

        if self.store.contains(instrument_id) {
            Ok(())
        } else {
            anyhow::bail!("Instrument {instrument_id} not found on Polymarket")
        }
    }
}

#[cfg(test)]
mod tests {
    use nautilus_common::config::ConfigError;
    use nautilus_network::retry::RetryConfig;
    use rstest::rstest;

    use super::*;
    use crate::{config::PolymarketUpDownEventSlugConfig, filters::MarketSlugFilter};

    #[rstest]
    #[case("0xcondition-0xtoken", Some("0xtoken"))]
    #[case("0xcondition-with-dash-0xtoken", Some("0xtoken"))]
    #[case("0xcondition", None)]
    fn extracts_token_id_from_instrument_symbol(
        #[case] symbol: &str,
        #[case] expected: Option<&str>,
    ) {
        let instrument_id = InstrumentId::from(format!("{symbol}.POLYMARKET").as_str());
        assert_eq!(extract_token_id(&instrument_id).ok().as_deref(), expected,);
    }

    #[rstest]
    #[case::plain(0)]
    #[case::multiple_filters(1)]
    #[case::single_filter(2)]
    fn test_constructor_rejects_invalid_config(
        #[case] constructor: u8,
        #[values(false, true)] builder: bool,
    ) {
        let http_client = PolymarketGammaHttpClient::new(
            Some("http://127.0.0.1:1".to_string()),
            1,
            RetryConfig::default(),
        )
        .unwrap();

        let mut config = PolymarketInstrumentProviderConfig {
            series_ids: Some(vec![10684, 10684]),
            ..Default::default()
        };

        let expected = if builder {
            config.series_ids = None;
            config.event_slug_builder = Some(PolymarketUpDownEventSlugConfig {
                interval_mins: 0,
                ..Default::default()
            });

            ConfigError::range(
                "event_slug_builder.interval_mins",
                "must be positive and fit in seconds",
            )
        } else {
            ConfigError::duplicate("series_ids", None)
        };

        let filter = Arc::new(MarketSlugFilter::from_slugs(vec!["market".to_string()]));

        let result = match constructor {
            0 => PolymarketInstrumentProvider::new(http_client, Some(config)),
            1 => {
                PolymarketInstrumentProvider::with_filters(http_client, Some(config), vec![filter])
            }
            2 => PolymarketInstrumentProvider::with_filter(http_client, Some(config), filter),
            _ => unreachable!(),
        };

        let error = result.unwrap_err();

        assert_eq!(error.downcast_ref::<ConfigError>(), Some(&expected));
    }
}
