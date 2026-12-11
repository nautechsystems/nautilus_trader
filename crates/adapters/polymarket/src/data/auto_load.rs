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

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use nautilus_common::messages::DataEvent;
use nautilus_core::{AtomicMap, time::AtomicTime};
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};
use tokio_util::sync::CancellationToken;

use super::{
    PolymarketDataClient,
    instruments::{
        InstrumentSelectionError, SelectedInstrument, apply_live_instrument,
        publish_cached_condition_closed, query_positive_closed_markets, select_current_instrument,
    },
    spawn_task,
    subscriptions::resolve_token_id_from,
    tick_recovery::TickRecovery,
};
use crate::{
    common::{consts::GAMMA_CONDITION_IDS_BATCH_SIZE, parse::validate_data_market_version},
    filters::{InstrumentFilter, market_closed},
    http::{
        gamma::{PolymarketGammaHttpClient, parse_markets_with_transient},
        models::GammaMarket,
        parse::is_market_closed,
        query::GetGammaMarketsParams,
    },
    providers::extract_condition_id,
    resolve::{
        StrictResolvedMarket, admit_data_resolution_instrument, apply_watched_condition_resolution,
        build_strict_resolved_market, upsert_data_resolve_watch_entry_from_instrument,
    },
};

#[derive(Debug)]
enum AutoLoadOutcome {
    Unsupported,
    Open(Vec<InstrumentAny>),
    Closed {
        instruments: Vec<InstrumentAny>,
        resolution: Option<StrictResolvedMarket>,
    },
    Unknown,
}

impl AutoLoadOutcome {
    fn instruments(&self) -> &[InstrumentAny] {
        match self {
            Self::Open(instruments) | Self::Closed { instruments, .. } => instruments,
            Self::Unsupported | Self::Unknown => &[],
        }
    }

    fn needs_transient_hydration(&self) -> bool {
        matches!(
            self,
            Self::Closed {
                instruments,
                resolution: None,
            } if instruments.is_empty()
        )
    }
}

struct AutoLoadScheduledGuard {
    scheduled: Arc<AtomicBool>,
}

impl Drop for AutoLoadScheduledGuard {
    fn drop(&mut self) {
        self.scheduled.store(false, Ordering::Release);
    }
}

impl PolymarketDataClient {
    pub(super) fn resume_resolution_subscriptions(&self) {
        let mut instrument_ids = self
            .subscriptions
            .active_instrument_status_subs
            .iter()
            .chain(self.subscriptions.active_instrument_close_subs.iter())
            .map(|id| *id)
            .collect::<Vec<_>>();
        instrument_ids.sort_unstable();
        instrument_ids.dedup();
        for instrument_id in instrument_ids {
            let needs_load = {
                let _guard = self.resolve_watch_apply_mutex.lock();

                if !self.subscriptions.has_resolution_intent(instrument_id) {
                    continue;
                }

                if self.deferred_resolutions.contains_key(&instrument_id) {
                    true
                } else {
                    let closed = extract_condition_id(&instrument_id).is_ok_and(|condition_id| {
                        self.subscriptions.is_condition_closed(&condition_id)
                    });

                    let loaded = self.instruments.load();
                    match (closed, loaded.get(&instrument_id)) {
                        (false, Some(instrument)) => {
                            upsert_data_resolve_watch_entry_from_instrument(
                                &self.resolve_poll_watchlist,
                                instrument,
                            );
                            false
                        }
                        (true, Some(_)) => false,
                        (true, None) => continue,
                        (false, None) => true,
                    }
                }
            };

            if needs_load {
                self.queue_pending_load(instrument_id);
            } else {
                self.sync_ws_subscription(instrument_id);
            }
        }
    }

    pub(super) fn queue_pending_load(&self, instrument_id: InstrumentId) {
        if extract_condition_id(&instrument_id)
            .is_ok_and(|condition_id| self.subscriptions.is_condition_closed(&condition_id))
            && !self.deferred_resolutions.contains_key(&instrument_id)
        {
            return;
        }

        {
            let mut pending = self.subscriptions.pending_auto_loads.lock();
            pending.insert(instrument_id);
        }

        self.ensure_auto_load_task();
    }

    fn ensure_auto_load_task(&self) {
        if self
            .auto_load_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let debounce_ms = self.config.auto_load_debounce_ms;
        let max_retries = self.config.auto_load_max_retries;
        let base_secs = self.config.auto_load_retry_delay_initial_secs;
        let max_secs = self.config.auto_load_retry_delay_max_secs;
        let http = self.provider.http_client().clone();
        let filters = self.provider.filters();

        let scheduled_guard = AutoLoadScheduledGuard {
            scheduled: self.auto_load_scheduled.clone(),
        };

        let recovery = match self.tick_recovery() {
            Ok(recovery) => recovery,
            Err(e) => {
                log::debug!("Skipping Polymarket auto-load after shutdown began: {e}");
                return;
            }
        };

        let spawner = recovery.tasks.clone();
        let future = async move {
            let resolve_ctx = &recovery.ctx;
            let subscriptions = &resolve_ctx.subscriptions;
            let instruments = &resolve_ctx.instruments;
            let cancellation = &resolve_ctx.cancellation_token;

            // Coalesce concurrent misses into one Gamma call.
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(debounce_ms)) => {}
                () = cancellation.cancelled() => return,
            }

            // Drain pending and release `scheduled` so new misses spawn a fresh
            // task in parallel rather than piggybacking on this batch's budget.
            let mut batch = std::mem::take(&mut *subscriptions.pending_auto_loads.lock());
            drop(scheduled_guard);

            if batch.is_empty() {
                return;
            }

            log::debug!(
                "Auto-loading {} missing instrument(s): {batch:?}",
                batch.len(),
            );

            for attempt in 0..=max_retries {
                if cancellation.is_cancelled() {
                    return;
                }

                // Drop entries the user has since unsubscribed from.
                batch.retain(|id| subscriptions.has_intent(*id));
                if batch.is_empty() {
                    return;
                }

                let mut condition_ids: Vec<String> = batch
                    .iter()
                    .filter_map(|id| extract_condition_id(id).ok())
                    .collect();
                condition_ids.sort();
                condition_ids.dedup();
                if condition_ids.is_empty() {
                    log::error!(
                        "Auto-load aborted: no condition_ids could be extracted from {} entries",
                        batch.len(),
                    );
                    return;
                }

                // Gamma caps `condition_ids=` filters at ~100; classify every
                // condition independently before mutating runtime state.
                let mut lookup = AutoLoadLookup::new(&condition_ids);
                let snapshot = Arc::clone(&instruments.load());

                if !lookup
                    .fetch(&http, &condition_ids, resolve_ctx.clock, cancellation)
                    .await
                {
                    return;
                }

                let AutoLoadLookup {
                    outcomes,
                    transient,
                    failed_condition_ids,
                    returned_any,
                } = lookup;

                if cancellation.is_cancelled() {
                    return;
                }

                let resolution_condition_ids: AHashSet<String> = batch
                    .iter()
                    .filter(|&&id| subscriptions.has_resolution_intent(id))
                    .filter_map(|id| extract_condition_id(id).ok())
                    .collect();

                let needs_resolution_hydration = |condition_id: &str, outcome: &AutoLoadOutcome| {
                    resolution_condition_ids.contains(condition_id)
                        && transient.contains(condition_id)
                        && outcome.needs_transient_hydration()
                };

                let should_retry_hydration = |condition_id: &str, outcome: &AutoLoadOutcome| {
                    attempt < max_retries && needs_resolution_hydration(condition_id, outcome)
                };

                let observed = outcomes
                    .iter()
                    .filter(|(id, outcome)| !should_retry_hydration(id, outcome))
                    .flat_map(|(_, outcome)| outcome.instruments())
                    .filter(|instrument| {
                        should_apply_auto_load(instruments, &batch, instrument.id())
                    });

                let checks = recovery.observe_batch(&snapshot, observed);

                // Resolution admission can yield, so cache and publish each leg together
                for (condition_id, outcome) in &outcomes {
                    if should_retry_hydration(condition_id, outcome) {
                        continue;
                    }

                    if attempt >= max_retries && needs_resolution_hydration(condition_id, outcome) {
                        log::warn!(
                            "Could not hydrate closed Polymarket condition {condition_id} after {max_retries} retries; retaining resolution subscriptions for manual recovery"
                        );
                    }

                    if matches!(outcome, AutoLoadOutcome::Open(_)) && cancellation.is_cancelled() {
                        continue;
                    }

                    for instrument in outcome.instruments().iter().filter(|instrument| {
                        should_apply_auto_load(instruments, &batch, instrument.id())
                    }) {
                        let instrument_id = instrument.id();

                        if matches!(outcome, AutoLoadOutcome::Closed { .. })
                            && !subscriptions.has_resolution_intent(instrument_id)
                        {
                            continue;
                        }

                        apply_auto_loaded_instrument(
                            &recovery, &snapshot, &filters, &batch, instrument,
                        )
                        .await;
                    }

                    if let AutoLoadOutcome::Closed { resolution, .. } = outcome
                        && !retire_auto_loaded_condition(
                            &recovery,
                            condition_id,
                            resolution.as_ref(),
                            &batch,
                        )
                        .await
                    {
                        return;
                    }
                }

                if cancellation.is_cancelled() {
                    return;
                }

                recovery.schedule(checks);

                // Snapshot loaded keys so the arc-swap Guard does not span
                // the WS reconciliation awaits below.
                let loaded_ids: AHashSet<InstrumentId> = {
                    let cache = instruments.load();
                    batch
                        .iter()
                        .filter(|id| cache.contains_key(id))
                        .copied()
                        .collect()
                };

                let mut next_batch: AHashSet<InstrumentId> = AHashSet::new();

                for id in &batch {
                    if cancellation.is_cancelled() {
                        return;
                    }

                    let condition_id = match extract_condition_id(id) {
                        Ok(condition_id) => condition_id,
                        Err(_) => continue,
                    };

                    if !subscriptions.has_intent(*id) {
                        continue;
                    }

                    match outcomes.get(&condition_id) {
                        Some(AutoLoadOutcome::Open(_)) => {
                            if loaded_ids.contains(id)
                                && let Ok(token_id) = resolve_token_id_from(instruments, *id)
                            {
                                resolve_ctx.sync_ws_subscription(*id, token_id).await;
                                subscriptions.monitor_book_snapshot(
                                    *id,
                                    recovery.book_timeout,
                                    &recovery.tasks,
                                );
                            } else {
                                next_batch.insert(*id);
                            }
                        }
                        Some(outcome @ AutoLoadOutcome::Closed { .. })
                            if should_retry_hydration(&condition_id, outcome) =>
                        {
                            next_batch.insert(*id);
                        }
                        Some(AutoLoadOutcome::Unsupported | AutoLoadOutcome::Closed { .. }) => {
                            // Terminal for live data; settlement metadata is
                            // retained by `retire_instrument`.
                        }
                        Some(AutoLoadOutcome::Unknown) | None => {
                            next_batch.insert(*id);
                        }
                    }
                }

                if next_batch.is_empty() {
                    return;
                }

                if attempt >= max_retries {
                    let absent_reason = if returned_any {
                        "Gamma returned no market for condition_id"
                    } else {
                        "Gamma returned no markets for batch query"
                    };

                    for id in &next_batch {
                        let reason = extract_condition_id(id).map_or(
                            "invalid condition_id",
                            |condition_id| {
                                if failed_condition_ids.contains(&condition_id) {
                                    "Gamma fetch failed"
                                } else if transient.contains(&condition_id) {
                                    "no usable token_id (CLOB lifecycle race)"
                                } else {
                                    absent_reason
                                }
                            },
                        );

                        log::error!(
                            "Cannot find instrument for {id}: {reason} after {max_retries} retries"
                        );
                    }

                    return;
                }

                let delay =
                    crate::common::retry::auto_load_retry_delay(attempt, base_secs, max_secs);

                let kind = if next_batch.iter().any(|id| {
                    extract_condition_id(id)
                        .is_ok_and(|condition_id| failed_condition_ids.contains(&condition_id))
                }) {
                    "fetch failure or transient"
                } else {
                    "transient"
                };

                log::debug!(
                    "Auto-load retry {}/{} for {} {kind} instrument(s) in {:.1}s",
                    attempt + 1,
                    max_retries,
                    next_batch.len(),
                    delay.as_secs_f64(),
                );

                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancellation.cancelled() => return,
                }

                batch = next_batch;
            }
        };

        spawn_task(&spawner, future);
    }
}

#[derive(Debug)]
struct AutoLoadLookup {
    outcomes: AHashMap<String, AutoLoadOutcome>,
    transient: AHashSet<String>,
    failed_condition_ids: AHashSet<String>,
    returned_any: bool,
}

impl AutoLoadLookup {
    fn new(condition_ids: &[String]) -> Self {
        let outcomes = condition_ids
            .iter()
            .cloned()
            .map(|condition_id| (condition_id, AutoLoadOutcome::Unknown))
            .collect();

        Self {
            outcomes,
            transient: AHashSet::new(),
            failed_condition_ids: AHashSet::new(),
            returned_any: false,
        }
    }

    async fn fetch(
        &mut self,
        http: &PolymarketGammaHttpClient,
        condition_ids: &[String],
        clock: &AtomicTime,
        cancellation: &CancellationToken,
    ) -> bool {
        for chunk in condition_ids.chunks(GAMMA_CONDITION_IDS_BATCH_SIZE) {
            let params = GetGammaMarketsParams {
                condition_ids: Some(chunk.to_vec()),
                ..Default::default()
            };

            let normal_result = tokio::select! {
                result = http.request_markets_by_params(params) => result,
                () = cancellation.cancelled() => return false,
            };

            if cancellation.is_cancelled() {
                return false;
            }

            let mut markets = match normal_result {
                Ok(markets) => markets,
                Err(e) => {
                    log::warn!(
                        "Auto-load batch failed for chunk of {} condition_id(s): {e:?}",
                        chunk.len(),
                    );
                    self.failed_condition_ids.extend(chunk.iter().cloned());
                    continue;
                }
            };

            markets.retain(|market| chunk.contains(&market.condition_id));
            self.returned_any |= !markets.is_empty();
            let (instruments, transient) =
                parse_markets_with_transient(&markets, clock.get_time_ns());

            let classified_condition_ids: AHashSet<String> = instruments
                .iter()
                .filter_map(|instrument| extract_condition_id(&instrument.id()).ok())
                .chain(
                    markets
                        .iter()
                        .filter(|market| {
                            validate_data_market_version(market.version.as_deref()).is_err()
                        })
                        .map(|market| market.condition_id.clone()),
                )
                .collect();

            let probe_condition_ids: Vec<String> = chunk
                .iter()
                .filter(|id| !classified_condition_ids.contains(*id))
                .cloned()
                .collect();

            record_auto_load_outcomes(&mut self.outcomes, &markets, instruments);
            self.transient.extend(transient);

            if probe_condition_ids.is_empty() {
                continue;
            }

            let closed_result = tokio::select! {
                result = query_positive_closed_markets(http, &probe_condition_ids) => result,
                () = cancellation.cancelled() => return false,
            };

            if cancellation.is_cancelled() {
                return false;
            }

            match closed_result {
                Ok(markets) => {
                    self.returned_any |= !markets.is_empty();
                    let (instruments, transient) =
                        parse_markets_with_transient(&markets, clock.get_time_ns());
                    self.transient.extend(transient);
                    record_auto_load_outcomes(&mut self.outcomes, &markets, instruments);
                }
                Err(e) => {
                    log::warn!(
                        "Auto-load closed-market probe failed for {} condition_id(s): {e:?}",
                        probe_condition_ids.len(),
                    );
                    self.failed_condition_ids.extend(probe_condition_ids);
                }
            }
        }

        true
    }
}

async fn apply_auto_loaded_instrument(
    recovery: &TickRecovery,
    snapshot: &AHashMap<InstrumentId, InstrumentAny>,
    filters: &[Arc<dyn InstrumentFilter>],
    batch: &AHashSet<InstrumentId>,
    fetched: &InstrumentAny,
) {
    let ctx = &recovery.ctx;
    let instrument_id = fetched.id();

    let admission = {
        let SelectedInstrument {
            update_state,
            instrument,
            replace,
        } = match select_current_instrument(
            &recovery.state,
            &ctx.instruments,
            snapshot,
            fetched,
            |instrument| filters.iter().all(|f| f.accept(instrument)),
            &ctx.cancellation_token,
        ) {
            Ok(selected) => selected,
            Err(InstrumentSelectionError::Filtered) => {
                log::debug!("Auto-loaded instrument {instrument_id} filtered out");
                ctx.subscriptions
                    .discard_filtered_instrument(instrument_id, batch);
                return;
            }
            Err(InstrumentSelectionError::Unavailable) => return,
        };

        apply_live_instrument(
            &ctx.subscriptions.closed_condition_ids,
            &update_state,
            &ctx.instruments,
            &ctx.subscriptions.token_meta,
            replace,
            &instrument,
            |instrument| {
                if let Some(instrument) = instrument
                    && let Err(e) = ctx
                        .data_sender
                        .send(DataEvent::Data(instrument.clone().into()))
                {
                    log::error!("Failed to emit auto-loaded instrument {instrument_id}: {e}");
                }
            },
        );

        let admitted = ctx
            .instruments
            .get_cloned(&instrument_id)
            .unwrap_or(instrument);
        admit_data_resolution_instrument(ctx, admitted)
    };

    admission.await;
}

async fn retire_auto_loaded_condition(
    recovery: &TickRecovery,
    condition_id: &str,
    resolution: Option<&StrictResolvedMarket>,
    batch: &AHashSet<InstrumentId>,
) -> bool {
    let ctx = &recovery.ctx;
    let cancellation = &ctx.cancellation_token;

    if let Some(resolution) = resolution {
        tokio::select! {
            _ = apply_watched_condition_resolution(ctx, resolution) => {}
            () = cancellation.cancelled() => return false,
        }
    }

    if !ctx
        .subscriptions
        .mark_closed(condition_id, Some(cancellation))
        .await
    {
        return false;
    }

    if cancellation.is_cancelled() {
        return false;
    }

    publish_cached_condition_closed(
        condition_id,
        &recovery.state,
        &ctx.instruments,
        &ctx.data_sender,
        ctx.clock,
    );

    ctx.subscriptions
        .retire_condition(condition_id, batch.iter().copied(), Some(cancellation))
        .await;
    true
}

fn should_apply_auto_load(
    instruments: &AtomicMap<InstrumentId, InstrumentAny>,
    batch: &AHashSet<InstrumentId>,
    id: InstrumentId,
) -> bool {
    batch.contains(&id) || !instruments.contains_key(&id)
}

// Closure and winner evidence do not depend on construction of a tradable instrument
fn record_auto_load_outcomes(
    outcomes: &mut AHashMap<String, AutoLoadOutcome>,
    markets: &[GammaMarket],
    instruments: Vec<InstrumentAny>,
) {
    for market in markets
        .iter()
        .filter(|market| validate_data_market_version(market.version.as_deref()).is_err())
    {
        outcomes.insert(market.condition_id.clone(), AutoLoadOutcome::Unsupported);
    }

    for market in markets.iter().filter(|market| {
        is_market_closed(market) && validate_data_market_version(market.version.as_deref()).is_ok()
    }) {
        let incoming = build_strict_resolved_market(market);

        match outcomes
            .entry(market.condition_id.clone())
            .or_insert(AutoLoadOutcome::Unknown)
        {
            AutoLoadOutcome::Closed { resolution, .. } => {
                if resolution.is_none() {
                    *resolution = incoming;
                }
            }
            outcome => {
                *outcome = AutoLoadOutcome::Closed {
                    instruments: Vec::new(),
                    resolution: incoming,
                };
            }
        }
    }

    for instrument in instruments {
        let Ok(condition_id) = extract_condition_id(&instrument.id()) else {
            continue;
        };

        match outcomes
            .entry(condition_id)
            .or_insert(AutoLoadOutcome::Unknown)
        {
            AutoLoadOutcome::Unsupported => {}
            AutoLoadOutcome::Closed { instruments, .. } => {
                if market_closed(&instrument) == Some(true) {
                    instruments.push(instrument);
                }
            }
            AutoLoadOutcome::Open(instruments) => instruments.push(instrument),
            outcome @ AutoLoadOutcome::Unknown => {
                *outcome = AutoLoadOutcome::Open(vec![instrument]);
            }
        }
    }
}
