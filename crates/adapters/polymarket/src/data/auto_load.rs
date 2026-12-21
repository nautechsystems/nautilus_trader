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

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Duration as StdDuration},
    };

    use ahash::AHashSet;
    use axum::{
        Router,
        extract::{RawQuery, State, ws::WebSocketUpgrade},
        response::Json,
        routing::get,
    };
    use nautilus_common::{
        clients::DataClient,
        live::dst::time::Instant,
        messages::{
            DataEvent,
            data::{
                RequestCustomData, RequestInstrument, SubscribeBookDeltas,
                SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeQuotes,
                UnsubscribeInstrumentStatus,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{Params, UUID4, UnixNanos};
    use nautilus_model::{
        data::{Data as NautilusData, DataType, QuoteTick},
        enums::{BookType, InstrumentCloseType, MarketStatusAction},
        identifiers::PositionId,
        instruments::{Instrument, InstrumentAny},
        orderbook::OrderBook,
        types::{Price, Quantity},
    };
    use parking_lot::Mutex;
    use rstest::rstest;
    use serde_json::{Value, from_str, from_value};
    use ustr::Ustr;

    use super::super::{
        PolymarketDataClient,
        dispatch::handle_market_message,
        instruments::{apply_live_instrument, cache_instrument_unchecked},
        test_fixtures::*,
    };
    use crate::{
        common::consts::POLYMARKET_VENUE,
        http::gamma::parse_markets_with_transient,
        resolve::{
            RESOLVE_REQUEST_TYPE_NAME, ResolveApplyResult, apply_condition_resolution,
            upsert_resolve_watch_entry_from_instrument,
        },
    };

    fn gamma_market_fixture_for(
        condition_id: &str,
        yes_token_id: &str,
        no_token_id: &str,
        closed: bool,
    ) -> Value {
        let mut value = gamma_market_recheck_fixture_value();
        value["conditionId"] = Value::String(condition_id.to_string());
        value["clobTokenIds"] = Value::String(
            serde_json::to_string(&[yes_token_id, no_token_id]).expect("serialize token ids"),
        );
        value["closed"] = Value::Bool(closed);
        value
    }

    #[rstest]
    #[case(Some("v3"))]
    #[case(None)]
    #[case(Some("unknown"))]
    #[tokio::test]
    async fn unsupported_market_is_terminal(
        #[case] version: Option<&str>,
        #[values(false, true)] auto_load: bool,
        #[values(false, true)] empty_ids: bool,
        #[values(false, true)] closed: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!(version);
        market["closed"] = closed.into();
        if empty_ids {
            market["clobTokenIds"] = "[]".into();
        }

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.subscriptions.subscribe_new_markets = true;
        let ctx = make_client_ws_ctx(&client);

        if auto_load {
            let instrument_id = fixture_yes_instrument_id();
            client.subscriptions.active_quote_subs.insert(instrument_id);
            client.queue_pending_load(instrument_id);
        } else {
            handle_market_message(
                make_new_market_with_condition("unsupported", TEST_CONDITION_ID, true),
                &ctx,
            );
        }

        wait_until_async(
            || async {
                !state.queries.lock().is_empty()
                    && !client.auto_load_scheduled.load(Ordering::Acquire)
                    && ctx.new_market_inflight_keys.is_empty()
                    && client.tasks.all_finished()
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.queries.lock().len(), 1);
        assert!(client.instruments.load().is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case(Some("v2"))]
    #[case(None)]
    #[case(Some("unknown"))]
    #[tokio::test]
    async fn unsupported_market_from_closed_probe_is_terminal(
        #[case] version: Option<&str>,
        #[values(false, true)] empty_ids: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!(version);
        market["closed"] = true.into();
        if empty_ids {
            market["clobTokenIds"] = "[]".into();
        }

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        let instrument_id = fixture_yes_instrument_id();
        client.subscriptions.active_quote_subs.insert(instrument_id);
        client.queue_pending_load(instrument_id);

        wait_until_async(
            || async {
                !state.queries.lock().is_empty()
                    && !client.auto_load_scheduled.load(Ordering::Acquire)
                    && client.tasks.all_finished()
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.queries.lock().len(), 2);
        assert!(client.instruments.load().is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[derive(Clone)]
    struct ExpiredAutoLoadServerState {
        queries: Arc<Mutex<Vec<ExpiredAutoLoadQuery>>>,
        open_response: Value,
        closed_response: Value,
        market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    }

    async fn handle_expired_auto_load_markets(
        RawQuery(raw_query): RawQuery,
        State(state): State<ExpiredAutoLoadServerState>,
    ) -> Json<Value> {
        let condition_ids = query_param(raw_query.clone(), "condition_ids");
        let closed = query_param(raw_query, "closed");
        state.queries.lock().push(ExpiredAutoLoadQuery {
            condition_ids,
            closed: closed.clone(),
        });

        if closed.as_deref() == Some("true") {
            Json(state.closed_response)
        } else {
            Json(state.open_response)
        }
    }

    async fn handle_expired_auto_load_markets_keyset(
        raw_query: RawQuery,
        state: State<ExpiredAutoLoadServerState>,
    ) -> Json<Value> {
        let Json(markets) = handle_expired_auto_load_markets(raw_query, state).await;
        Json(serde_json::json!({"markets": markets}))
    }

    async fn handle_expired_auto_load_market_upgrade(
        ws: WebSocketUpgrade,
        State(state): State<ExpiredAutoLoadServerState>,
    ) -> axum::response::Response {
        ws.on_upgrade(move |socket| record_json_ws_payloads(socket, state.market_payloads))
    }

    async fn start_expired_auto_load_test_server(state: ExpiredAutoLoadServerState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed");
        let addr = listener.local_addr().expect("local_addr");
        let router = Router::new()
            .route("/markets", get(handle_expired_auto_load_markets))
            .route(
                "/markets/keyset",
                get(handle_expired_auto_load_markets_keyset),
            )
            .route("/ws/market", get(handle_expired_auto_load_market_upgrade))
            .with_state(state);

        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
        addr
    }

    #[rstest]
    #[case::quotes(false)]
    #[case::book_deltas(true)]
    #[tokio::test]
    async fn auto_load_data_subscription_caches_before_ws_subscribe(#[case] deltas: bool) {
        let state = TestServerState::default();
        let market = gamma_market_recheck_fixture_value();
        *state.gamma_response.lock().await = Some(serde_json::json!([market.clone()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instrument_id = fixture_yes_instrument_id();
        let instruments = client.instruments.clone();
        *state.market_cache_probe.lock() = Some(Arc::new(move || {
            instruments.load().contains_key(&instrument_id)
        }));

        assert_eq!(client.ws_client.connection_count(), 0);

        let result = if deltas {
            client.subscribe_book_deltas(SubscribeBookDeltas::new(
                instrument_id,
                BookType::L2_MBP,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                true,
                None,
                None,
            ))
        } else {
            client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
        };

        result.expect("subscription should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.market_payloads.lock().await.is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let emitted_instrument = tokio::time::timeout(StdDuration::from_secs(1), async {
            loop {
                match data_rx.recv().await {
                    Some(DataEvent::Data(NautilusData::Instrument(instrument)))
                        if instrument.id() == instrument_id =>
                    {
                        return instrument;
                    }
                    Some(_) => {}
                    None => panic!("data event channel closed before instrument publication"),
                }
            }
        })
        .await
        .expect("timed out waiting for instrument publication");

        let payloads = state.market_payloads.lock().await.clone();
        let cache_at_connect = state.market_cache_at_connect.lock().clone();
        let cached_instrument = client
            .instruments
            .load()
            .get(&instrument_id)
            .cloned()
            .expect("instrument should be cached");
        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");

        assert_eq!(emitted_instrument.raw_symbol().as_str(), TEST_TOKEN_ID_YES);
        assert_eq!(cached_instrument.raw_symbol().as_str(), TEST_TOKEN_ID_YES);

        for instrument in [&emitted_instrument, &cached_instrument] {
            let InstrumentAny::BinaryOption(binary) = instrument else {
                unreachable!()
            };

            assert_eq!(binary.event_id.map(|id| id.as_str()), Some("260654"));
            assert_eq!(
                serde_json::from_str::<Value>(
                    binary
                        .info
                        .as_ref()
                        .unwrap()
                        .get_str("gamma_market")
                        .unwrap()
                )
                .unwrap(),
                market
            );
        }

        assert_eq!(
            client
                .subscriptions
                .active_delta_subs
                .contains(&instrument_id),
            deltas
        );
        assert_eq!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id),
            !deltas
        );
        assert!(
            !client
                .subscriptions
                .order_books
                .contains_key(&instrument_id)
        );
        assert_eq!(cache_at_connect, vec![true]);
        assert_eq!(
            payloads,
            vec![serde_json::json!({
                "assets_ids": [TEST_TOKEN_ID_YES],
                "type": "market",
                "initial_dump": true,
            })],
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_reports_closed_receiver_and_keeps_instruments() {
        if super::super::test_logging::run_in_isolated_process() {
            return;
        }

        let _capture = super::super::test_logging::capture_logs().await;
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state).await;
        let (mut client, data_rx) = create_test_client(addr);
        drop(data_rx);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        client.ws_client.disconnect().await.unwrap();

        let expected_ids =
            AHashSet::from_iter([fixture_yes_instrument_id(), fixture_no_instrument_id()]);
        let cached_ids = client
            .instruments
            .load()
            .keys()
            .copied()
            .collect::<AHashSet<_>>();
        let mut errors = super::super::test_logging::messages()
            .into_iter()
            .filter_map(|(level, message)| (level == log::Level::Error).then_some(message))
            .collect::<Vec<_>>();
        errors.sort();
        let mut expected_errors = expected_ids
            .iter()
            .map(|id| format!("Failed to emit auto-loaded instrument {id}: channel closed"))
            .collect::<Vec<_>>();
        expected_errors.sort();

        assert_eq!(cached_ids, expected_ids);
        assert_eq!(errors, expected_errors);
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_future_instrument_retires_without_retrying() {
        let filter_calls = Arc::new(AtomicUsize::new(0));

        let state = ExpiredAutoLoadServerState {
            queries: Arc::new(Mutex::new(Vec::new())),
            open_response: serde_json::json!([]),
            closed_response: serde_json::json!([gamma_market_future_closed_fixture_value()]),
            market_payloads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };

        let addr = start_expired_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let filter_calls_clone = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "count-calls",
            move |_| {
                filter_calls_clone.fetch_add(1, Ordering::SeqCst);
                true
            },
        )));

        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 3;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("subscribe_quotes should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                        && client.subscriptions.pending_auto_loads.lock().is_empty()
                        && !client.auto_load_scheduled.load(Ordering::Acquire)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            *state.queries.lock(),
            vec![
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
        assert!(data_rx.try_recv().is_err());
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_condition_retires_live_sibling_instrument() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::delayed(
                serde_json::json!([gamma_market_future_closed_fixture_value()]),
                Duration::from_millis(200),
            )],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let sibling = instruments_from_gamma_fixture(gamma_market_recheck_fixture_value())
            .into_iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .expect("No sibling instrument");
        let sibling_id = sibling.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &sibling,
        );
        client
            .subscribe_quotes(SubscribeQuotes::new(
                sibling_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("cached sibling subscription");
        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.market_payloads.lock().await.is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.subscriptions.active_delta_subs.insert(sibling_id);
        client.subscriptions.active_trade_subs.insert(sibling_id);
        client
            .subscriptions
            .book_sync
            .request_recovery_if_subscribed(
                &client.subscriptions.active_delta_subs,
                sibling_id,
                Instant::now(),
            );
        client
            .subscriptions
            .order_books
            .insert(sibling_id, OrderBook::new(sibling_id, BookType::L2_MBP));
        client.subscriptions.last_quotes.insert(
            sibling_id,
            QuoteTick::new(
                sibling_id,
                Price::from("0.49"),
                Price::from("0.51"),
                Quantity::from("1"),
                Quantity::from("1"),
                UnixNanos::default(),
                UnixNanos::default(),
            ),
        );

        let requested_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                requested_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing sibling subscription should queue auto-load");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= 2 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client
            .subscriptions
            .pending_auto_loads
            .lock()
            .insert(sibling_id);

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&requested_id)
                        && !client.subscriptions.active_quote_subs.contains(&sibling_id)
                        && !client.instruments.load().contains_key(&sibling_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(!client.subscriptions.active_quote_subs.contains(&sibling_id));
        assert!(!client.subscriptions.active_delta_subs.contains(&sibling_id));
        assert!(!client.subscriptions.active_trade_subs.contains(&sibling_id));
        assert!(!client.instruments.load().contains_key(&sibling_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(!client.subscriptions.order_books.contains_key(&sibling_id));
        assert!(!client.subscriptions.last_quotes.contains_key(&sibling_id));
        assert!(!client.subscriptions.book_sync.book_gated(sibling_id));
        assert!(
            !client
                .subscriptions
                .pending_auto_loads
                .lock()
                .contains(&sibling_id)
        );
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_NO))
        );

        let query_count = state.queries.lock().len();
        let payload_count = state.market_payloads.lock().await.len();

        for instrument_id in [requested_id, sibling_id] {
            let _ = client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ));
        }

        // Quiet period: terminal resubscriptions must not enqueue a later auto-load or WS payload.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(state.queries.lock().len(), query_count,);
        assert_eq!(state.market_payloads.lock().await.len(), payload_count);
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&requested_id)
        );
        assert!(!client.subscriptions.active_quote_subs.contains(&sibling_id));
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_normal_response_explicit_closed_is_terminal() {
        let filter_calls = Arc::new(AtomicUsize::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let filter_calls_clone = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "count-calls",
            move |_| {
                filter_calls_clone.fetch_add(1, Ordering::SeqCst);
                true
            },
        )));

        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 3;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing closed instrument subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[ExpiredAutoLoadQuery {
                condition_ids: Some(TEST_CONDITION_ID.to_string()),
                closed: None,
            }],
        );
        assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_filtered_closed_resolution_subscription_clears_intent() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-all",
            |_| false,
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
    }

    #[rstest]
    #[case::no_retry_budget(0)]
    #[case::retries_available(2)]
    #[tokio::test]
    async fn auto_load_filtered_quote_subscription_stops_without_error(#[case] max_retries: u32) {
        if super::super::test_logging::run_in_isolated_process() {
            return;
        }

        let _capture = super::super::test_logging::capture_logs().await;

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_recheck_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-all",
            |_| false,
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = max_retries;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("quote subscription should queue auto-load");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let logs = super::super::test_logging::messages();
        assert_eq!(
            state.queries.lock().as_slice(),
            &[ExpiredAutoLoadQuery {
                condition_ids: Some(TEST_CONDITION_ID.to_string()),
                closed: None,
            }],
        );
        assert!(logs.iter().any(|(level, message)| {
            *level == log::Level::Debug
                && message == &format!("Auto-loaded instrument {instrument_id} filtered out")
        }));
        assert!(
            !logs.iter().any(|(level, _)| *level == log::Level::Error),
            "Unexpected ERROR logs: {logs:?}",
        );
        assert!(!client.subscriptions.has_intent(instrument_id));
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(client.subscriptions.pending_auto_loads.lock().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::cached_sibling(false, false)]
    #[case::cached_during_load(true, false)]
    #[case::cached_during_cleanup(true, true)]
    #[tokio::test]
    async fn auto_load_filter_rejection_preserves_explicitly_loaded_sibling(
        #[case] load_in_flight: bool,
        #[case] cleanup_in_progress: bool,
    ) {
        let market = gamma_market_recheck_fixture_value();

        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));
        let first_reply = if load_in_flight {
            ScriptedAutoLoadReply::gated(serde_json::json!([market.clone()]), reply_release.clone())
        } else {
            ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()]))
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![
                first_reply,
                ScriptedAutoLoadReply::ok(serde_json::json!([market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let sibling_id = fixture_no_instrument_id();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-no",
            move |instrument| instrument.id() != sibling_id,
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let reconcile_mutex = client.subscriptions.ws_sub_mutex.clone();
        let reconcile_guard = if cleanup_in_progress {
            Some(reconcile_mutex.lock().await)
        } else {
            None
        };

        if load_in_flight {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    sibling_id,
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("missing sibling subscription should auto-load");
            wait_until_async(
                || {
                    let state = state.clone();
                    async move { state.queries.lock().len() == 1 }
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        if cleanup_in_progress {
            reply_release.add_permits(1);
            wait_until_async(
                || {
                    let client = &client;
                    async move { !client.subscriptions.active_quote_subs.contains(&sibling_id) }
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        client
            .request_instrument(RequestInstrument::new(
                sibling_id,
                None,
                None,
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .expect("explicit sibling request should bypass filters");
        wait_until_async(
            || {
                let client = &client;
                async move { client.instruments.contains_key(&sibling_id) }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let sibling = client
            .instruments
            .get_cloned(&sibling_id)
            .expect("cached sibling");
        client
            .subscribe_quotes(SubscribeQuotes::new(
                sibling_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("cached sibling subscription");
        drop(reconcile_guard);
        wait_until_async(
            || {
                let client = &client;
                async move {
                    client
                        .subscriptions
                        .ws_open_tokens
                        .contains(&Ustr::from(TEST_TOKEN_ID_NO))
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        if load_in_flight {
            reply_release.add_permits(1);
        } else {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    fixture_yes_instrument_id(),
                    Some(client.client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("Yes subscription should auto-load");
        }

        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(client.instruments.get_cloned(&sibling_id), Some(sibling));
        assert!(client.subscriptions.active_quote_subs.contains(&sibling_id));
        assert!(
            client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(
            client
                .instruments
                .contains_key(&fixture_yes_instrument_id())
        );
        assert_eq!(state.queries.lock().len(), 2);
        client.disconnect().await.expect("disconnect data client");
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_filtered_open_resolution_subscription_clears_intent(
        #[values(false, true)] superseded: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let payload = serde_json::json!([market.clone()]);
        let reply = if superseded {
            ScriptedAutoLoadReply::gated(payload, release.clone())
        } else {
            ScriptedAutoLoadReply::ok(payload)
        };

        let state = ScriptedAutoLoadServerState::new(vec![reply], vec![]);
        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let expiry = "2099-12-01T00:00:00Z".parse().unwrap();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-current",
            move |instrument| superseded && instrument.expiration_ns() != Some(expiry),
        )));
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");

        if superseded {
            wait_until_async(
                || async { !state.queries.lock().is_empty() },
                StdDuration::from_secs(3),
            )
            .await;
            market["endDate"] = serde_json::json!("2099-12-01T00:00:00Z");
            let current =
                parse_markets_with_transient(&[from_value(market).unwrap()], UnixNanos::from(25)).0;
            let instrument = current
                .iter()
                .find(|instrument| instrument.id() == instrument_id)
                .unwrap();
            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                instrument,
            );
            release.add_permits(1);
        }

        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        assert_eq!(
            client
                .instruments
                .get_cloned(&instrument_id)
                .and_then(|instrument| instrument.expiration_ns()),
            superseded.then_some(expiry),
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_positive_closed_probe_retains_resolution_watch() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing closed instrument status subscription should queue auto-load");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );

        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let status = tokio::time::timeout(StdDuration::from_secs(2), async {
            loop {
                match data_rx.recv().await {
                    Some(DataEvent::Data(NautilusData::InstrumentStatus(status)))
                        if status.instrument_id == instrument_id =>
                    {
                        return status;
                    }
                    Some(_) => {}
                    None => panic!("data event channel closed before resolution status"),
                }
            }
        })
        .await
        .expect("timed out waiting for resolution status");

        assert_eq!(status.instrument_id, instrument_id);
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_resolution_subscription_waits_for_strict_outcome() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing closed instrument status subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.market_payloads.lock().await.is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_YES))
        );

        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let status = tokio::time::timeout(StdDuration::from_secs(2), async {
            loop {
                match data_rx.recv().await {
                    Some(DataEvent::Data(NautilusData::InstrumentStatus(status)))
                        if status.instrument_id == instrument_id =>
                    {
                        return status;
                    }
                    Some(_) => {}
                    None => panic!("data event channel closed before resolution status"),
                }
            }
        })
        .await
        .expect("timed out waiting for resolution status");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_instrument_status_subs
                        .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(2),
        )
        .await;

        assert_eq!(status.instrument_id, instrument_id);
        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_applies_between_transient_auto_load_attempts() {
        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));
        let market = gamma_market_recheck_fixture_value();
        let mut transient = gamma_market_future_closed_fixture_value();
        transient["clobTokenIds"] = Value::String("[]".to_string());
        let transient_reply = ScriptedAutoLoadReply::ok(serde_json::json!([transient]));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                transient_reply.clone(),
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([market.clone()]),
                    reply_release.clone(),
                ),
            ],
            vec![transient_reply],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instruments = instruments_from_gamma_fixture(market);
        let sibling = instruments
            .iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .expect("No sibling instrument")
            .clone();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &sibling,
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &sibling,
            PositionId::new("P-PENDING-SIBLING"),
        );
        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() == 3 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 2);
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            count_instrument_close_events(events) == 1
        })
        .await;

        wait_until_async(
            || {
                let client = &client;
                async move { !client.pending_resolutions.contains_key(TEST_CONDITION_ID) }
            },
            StdDuration::from_secs(2),
        )
        .await;

        assert!(
            matches!(events.as_slice(), [DataEvent::Data(NautilusData::InstrumentStatus(status)), DataEvent::Data(NautilusData::InstrumentClose(close))]
            if status.instrument_id == sibling.id() && close.instrument_id == sibling.id()
                && close.close_price.as_decimal() == rust_decimal::Decimal::ZERO)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        reply_release.add_permits(1);
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(2),
        )
        .await;

        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            matches!(events.as_slice(), [DataEvent::Data(NautilusData::Instrument(_)), DataEvent::Data(NautilusData::InstrumentStatus(status))]
            if status.instrument_id == instrument_id && status.action == MarketStatusAction::Close)
        );
        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(client.deferred_resolutions.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_resolution_watch_insert_rechecks_intent_under_owner_lock() {
        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_recheck_fixture_value()]),
                reply_release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("status subscription should queue auto-load");
        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.queries.lock().is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let owner_lock = client.resolve_watch_apply_mutex.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(1);
        let (unlock_tx, unlock_rx) = std::sync::mpsc::sync_channel(1);

        let lock_thread = std::thread::spawn(move || {
            let _guard = owner_lock.lock();
            locked_tx.send(()).expect("report owner lock acquired");
            unlock_rx.recv().expect("wait to release owner lock");
        });

        locked_rx
            .recv_timeout(StdDuration::from_secs(1))
            .expect("owner lock should be acquired");

        reply_release.add_permits(1);
        wait_until_async(
            || {
                let client = &client;
                async move { client.instruments.load().contains_key(&instrument_id) }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client
            .subscriptions
            .active_instrument_status_subs
            .remove(&instrument_id);
        unlock_tx.send(()).expect("release owner lock");
        lock_thread.join().expect("owner lock thread");
        wait_until_async(
            || {
                let client = &client;
                async move { client.tasks.all_finished() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
    }

    #[tokio::test]
    async fn reset_rejects_old_resolution_context() {
        let state = ScriptedAutoLoadServerState::new(vec![], vec![]);
        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );
        subscribe_test_resolution(&mut client, instrument.id());
        let old_ctx = client.resolution_context();

        client.reset_client();
        let result =
            apply_condition_resolution(&old_ctx, TEST_CONDITION_ID, TEST_TOKEN_ID_YES, "Yes").await;

        assert_eq!(result, ResolveApplyResult::Ignored);
        assert!(old_ctx.pending_resolutions.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.closed_condition_ids.lock().is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    fn reset_rejects_old_instrument_publication() {
        let mut client = make_local_test_client();
        let old_ctx = make_client_ws_ctx(&client);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let mut published = false;

        client.reset_client();
        let applied = apply_live_instrument(
            &old_ctx.subscriptions.closed_condition_ids,
            &old_ctx.instrument_update_state.lock(),
            &old_ctx.instruments,
            &old_ctx.subscriptions.token_meta,
            true,
            &instrument,
            |_| published = true,
        );

        assert!(!applied);
        assert!(!published);
        assert!(old_ctx.instruments.is_empty());
        assert!(client.instruments.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn reset_isolates_delayed_auto_load_generation() {
        let old_reply_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([gamma_market_future_closed_fixture_value()]),
                    old_reply_release.clone(),
                ),
                ScriptedAutoLoadReply::ok(serde_json::json!(
                    [gamma_market_recheck_fixture_value()]
                )),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instrument_id = fixture_yes_instrument_id();

        let subscribe = |client: &mut PolymarketDataClient| {
            client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
        };

        subscribe(&mut client).expect("old-generation subscription");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() == 1 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.reset_client();
        client
            .await_tasks_with_timeout(Duration::from_secs(1))
            .await
            .expect("old auto-load generation drained");
        client
            .tasks
            .start_generation()
            .expect("new auto-load generation");
        client.cancellation_token = client.tasks.cancellation_token();
        subscribe(&mut client).expect("new-generation subscription");
        wait_until_async(
            || {
                let client = &client;
                let state = state.clone();
                async move {
                    state.queries.lock().len() == 2
                        && client.instruments.load().contains_key(&instrument_id)
                        && client
                            .subscriptions
                            .active_quote_subs
                            .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        while data_rx.try_recv().is_ok() {}

        old_reply_release.add_permits(1);
        // Quiet period: cancellation may drop the old HTTP request before the gated server handler
        // completes, and the detached task has no completion handle. Allow any stale mutation or
        // publication to become observable before asserting isolation.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            !client
                .subscriptions
                .pending_auto_loads
                .lock()
                .contains(&instrument_id)
        );
        assert!(data_rx.try_recv().is_err());
        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 1);
        assert_eq!(state.queries.lock().len(), 2,);
    }

    #[rstest]
    #[tokio::test]
    async fn reset_isolates_closed_application_after_http_completion() {
        let reply_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_future_closed_fixture_value()]),
                reply_release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("old-generation subscription");
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() == 1 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let old_pending = client.subscriptions.pending_auto_loads.clone();
        let (pending_locked_tx, pending_locked_rx) = std::sync::mpsc::sync_channel(1);
        let (pending_release_tx, pending_release_rx) = std::sync::mpsc::sync_channel(1);

        let pending_lock_thread = std::thread::spawn(move || {
            let _guard = old_pending.lock();
            pending_locked_tx
                .send(())
                .expect("signal pending auto-load gate");
            pending_release_rx
                .recv()
                .expect("release pending auto-load gate");
        });

        pending_locked_rx
            .recv_timeout(StdDuration::from_secs(3))
            .expect("pending auto-load gate");
        let old_closed_condition_ids = client.subscriptions.closed_condition_ids.clone();
        reply_release.add_permits(1);
        wait_until_async(
            || {
                let closed_condition_ids = old_closed_condition_ids.clone();
                async move { closed_condition_ids.lock().contains(TEST_CONDITION_ID) }
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.reset_client();
        let new_instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &new_instrument,
        );
        client.subscriptions.active_quote_subs.insert(instrument_id);
        pending_release_tx
            .send(())
            .expect("release pending auto-load gate");
        pending_lock_thread
            .join()
            .expect("pending auto-load gate thread");
        // Quiet period: the detached old-generation task has no completion handle. Give its
        // cancellation branch time to run before checking that no old cache mutation crossed reset.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
    }

    #[rstest]
    #[case::transient("[]")]
    #[case::malformed("not-json")]
    #[tokio::test]
    async fn auto_load_unusable_closed_market_skips_hydration_retry(#[case] token_ids: &str) {
        let mut closed_unusable = gamma_market_future_closed_fixture_value();
        closed_unusable["clobTokenIds"] = Value::String(token_ids.to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                closed_unusable.clone()
            ]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                closed_unusable
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 2;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("unusable closed market subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(state.market_payloads.lock().await.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::status(true, false)]
    #[case::close(false, true)]
    #[case::both(true, true)]
    #[tokio::test]
    async fn auto_load_applies_fetched_resolution_without_polling(
        #[case] status_intent: bool,
        #[case] close_intent: bool,
        #[values(false, true)] positive_probe: bool,
        #[values("future", "stale", "missing")] expiration: &str,
    ) {
        let mut market = if expiration == "stale" {
            gamma_market_expired_fixture_value()
        } else {
            gamma_market_future_closed_fixture_value()
        };

        market["closed"] = Value::Bool(true);
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        if expiration == "missing" {
            for key in ["endDate", "endDateIso"] {
                market[key] = Value::Null;
            }

            market["events"] = serde_json::json!([]);
        }

        let reply = ScriptedAutoLoadReply::ok(serde_json::json!([market]));

        let state = if positive_probe {
            ScriptedAutoLoadServerState::new(
                vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
                vec![reply],
            )
        } else {
            ScriptedAutoLoadServerState::new(vec![reply], vec![])
        };

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;

        let instrument_ids = [
            fixture_yes_instrument_id(),
            fixture_instrument_id(TEST_CONDITION_ID, TEST_TOKEN_ID_NO),
        ];

        for instrument_id in instrument_ids {
            if status_intent {
                client
                    .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                        instrument_id,
                        Some(client.client_id),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
            }

            if close_intent {
                client
                    .subscribe_instrument_close(SubscribeInstrumentClose::new(
                        instrument_id,
                        Some(client.client_id),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
            }
        }

        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(5),
        )
        .await;

        assert_eq!(
            apply_condition_resolution(
                &client.resolution_context(),
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                "Yes"
            )
            .await,
            ResolveApplyResult::Ignored,
        );
        let ws_ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ws_ctx,
        );

        let mut statuses = Vec::new();
        let mut closes = Vec::new();

        while let Ok(event) = data_rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => statuses.push(status),
                DataEvent::Data(NautilusData::InstrumentClose(close)) => closes.push(close),
                _ => {}
            }
        }

        assert_eq!(statuses.len(), usize::from(status_intent) * 2);
        assert_eq!(closes.len(), usize::from(close_intent) * 2);

        if status_intent {
            assert_eq!(
                statuses
                    .iter()
                    .map(|status| status.instrument_id)
                    .collect::<AHashSet<_>>(),
                AHashSet::from_iter(instrument_ids)
            );
        }

        if close_intent {
            assert_eq!(
                closes
                    .iter()
                    .map(|close| close.instrument_id)
                    .collect::<AHashSet<_>>(),
                AHashSet::from_iter(instrument_ids)
            );
        }

        for status in statuses {
            assert!(instrument_ids.contains(&status.instrument_id));
            assert_eq!(status.action, MarketStatusAction::Close);
        }

        for close in closes {
            let expected = if close.instrument_id == instrument_ids[0] {
                rust_decimal::Decimal::ONE
            } else {
                rust_decimal::Decimal::ZERO
            };

            assert_eq!(close.close_price.as_decimal(), expected);
            assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
        }

        assert_eq!(
            state.queries.lock().len(),
            if positive_probe { 2 } else { 1 }
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::closed_reply(true)]
    #[case::stale_open_reply(false)]
    #[tokio::test]
    async fn auto_load_resolution_preserves_pending_valid_sibling(#[case] closed_reply: bool) {
        let mut resolved = gamma_market_future_closed_fixture_value();
        resolved["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        let sibling_reply = if closed_reply {
            resolved.clone()
        } else {
            gamma_market_recheck_fixture_value()
        };

        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([resolved])),
                ScriptedAutoLoadReply::gated(serde_json::json!([sibling_reply]), release.clone()),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 0;
        client.connect().await.unwrap();
        let guard = client.subscriptions.ws_sub_mutex.clone().lock_owned().await;
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async { client.pending_resolutions.contains_key(TEST_CONDITION_ID) },
            StdDuration::from_secs(3),
        )
        .await;
        subscribe_test_resolution(&mut client, fixture_no_instrument_id());
        wait_until_async(
            || async { state.queries.lock().len() == 2 },
            StdDuration::from_secs(3),
        )
        .await;
        drop(guard);

        let mut events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            count_instrument_close_events(events) == 1
        })
        .await;

        assert_eq!(count_instrument_close_events(&events), 1);

        release.add_permits(1);
        events.extend(
            collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
                count_instrument_close_events(events) == 1
            })
            .await,
        );

        client.disconnect().await.unwrap();

        let mut closes = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentClose(close)) => Some((
                    close.instrument_id,
                    close.close_price.as_decimal(),
                    close.close_type,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();

        closes.sort_unstable_by_key(|close| close.0);
        let mut expected = vec![
            (
                fixture_yes_instrument_id(),
                rust_decimal::Decimal::ONE,
                InstrumentCloseType::ContractExpired,
            ),
            (
                fixture_no_instrument_id(),
                rust_decimal::Decimal::ZERO,
                InstrumentCloseType::ContractExpired,
            ),
        ];
        expected.sort_unstable_by_key(|close| close.0);

        assert_eq!(closes, expected);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            2
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::invalid_tick(true, false)]
    #[case::missing_token(false, true)]
    #[case::filtered(false, false)]
    #[tokio::test]
    async fn auto_load_resolution_does_not_promote_unadmitted_intent(
        #[case] invalid_tick: bool,
        #[case] missing_token: bool,
        #[values(false, true)] positive_probe: bool,
    ) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        if invalid_tick {
            market["orderPriceMinTickSize"] = serde_json::json!(0);
        }

        let reply = ScriptedAutoLoadReply::ok(serde_json::json!([market]));

        let state = if positive_probe {
            ScriptedAutoLoadServerState::new(
                vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
                vec![reply],
            )
        } else {
            ScriptedAutoLoadServerState::new(vec![reply.clone()], vec![reply])
        };

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;
        let filter_calls = Arc::new(AtomicUsize::new(0));
        let calls = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "reject-all",
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                false
            },
        )));

        let instrument_id = if missing_token {
            fixture_instrument_id(TEST_CONDITION_ID, "MISSING_TOKEN")
        } else {
            fixture_yes_instrument_id()
        };

        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(data_rx.try_recv().is_err());
        assert_eq!(
            filter_calls.load(Ordering::SeqCst),
            usize::from(!invalid_tick && !missing_token)
        );
        assert!(client.instruments.is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id),
            invalid_tick || missing_token
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id),
            invalid_tick || missing_token
        );
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_resolution_settles_existing_owner_not_missing_sibling(
        #[values(false, true)] position_owned: bool,
        #[values(false, true)] invalid_tick: bool,
    ) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        let instrument = instrument_from_gamma_fixture(market.clone());
        if invalid_tick {
            market["orderPriceMinTickSize"] = serde_json::json!(0);
        }

        let reply = ScriptedAutoLoadReply::ok(serde_json::json!([market]));
        let state = ScriptedAutoLoadServerState::new(vec![reply.clone()], vec![reply]);
        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );

        if position_owned {
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                &instrument,
                PositionId::new("P-ADMITTED"),
            );
        } else {
            subscribe_test_resolution(&mut client, instrument.id());
        }

        subscribe_test_resolution(
            &mut client,
            fixture_instrument_id(TEST_CONDITION_ID, "MISSING_TOKEN"),
        );
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        let mut statuses = Vec::new();
        let mut closes = Vec::new();

        while let Ok(event) = data_rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => statuses.push(status),
                DataEvent::Data(NautilusData::InstrumentClose(close)) => closes.push(close),
                _ => {}
            }
        }

        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].instrument_id, instrument.id());
        assert_eq!(statuses[0].action, MarketStatusAction::Close);
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].instrument_id, instrument.id());
        assert_eq!(
            closes[0].close_price.as_decimal(),
            rust_decimal::Decimal::ONE
        );
        assert_eq!(closes[0].close_type, InstrumentCloseType::ContractExpired);
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[tokio::test]
    async fn unusable_closed_auto_load_preserves_explicit_manual_resolution() {
        let mut unusable = gamma_market_future_closed_fixture_value();
        unusable["clobTokenIds"] = Value::String("[]".to_string());
        let mut resolved = gamma_market_future_closed_fixture_value();
        resolved["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([unusable.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([resolved])),
            ],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([unusable]))],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();
        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.instruments.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(data_rx.try_recv().is_err());

        let params = Params::new(
            [(
                "condition_id".to_string(),
                Value::String(TEST_CONDITION_ID.to_string()),
            )]
            .into(),
        );

        client
            .request_data(RequestCustomData::new(
                client.client_id,
                DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                Some(params),
            ))
            .unwrap();

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        assert_eq!(count_instrument_close_events(&events), 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
    }

    #[rstest]
    #[case::ctf("v1", true)]
    #[case::v2_closed("v2", true)]
    #[case::v2_resolved("v2", false)]
    #[tokio::test]
    async fn closed_auto_load_retries_transient_hydration_and_applies_resolution(
        #[case] version: &str,
        #[case] closed: bool,
    ) {
        let mut transient = gamma_market_future_closed_fixture_value();
        let mut hydrated = gamma_market_future_closed_fixture_value();
        hydrated["closed"] = serde_json::json!(closed);
        hydrated["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        transient["version"] = serde_json::json!(version);
        hydrated["version"] = serde_json::json!(version);

        if version == "v2" {
            transient["positionIds"] = serde_json::json!([]);
            hydrated["positionIds"] = from_str(hydrated["clobTokenIds"].as_str().unwrap()).unwrap();
            hydrated["clobTokenIds"] = serde_json::json!("[\"101\",\"202\"]");
            transient["resolutionStatus"] = serde_json::json!("active");
            hydrated["resolutionStatus"] = serde_json::json!("resolved");
        } else {
            transient["clobTokenIds"] = Value::String("[]".to_string());
        }

        let transient_reply = ScriptedAutoLoadReply::ok(serde_json::json!([transient]));
        let hydration_release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                transient_reply.clone(),
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([hydrated]),
                    hydration_release.clone(),
                ),
            ],
            vec![transient_reply],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { state.queries.lock().len() == 3 },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 2);
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        hydration_release.add_permits(1);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        let statuses = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => Some(status),
                _ => None,
            })
            .collect::<Vec<_>>();

        let closes = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::InstrumentClose(close)) => Some(close),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].instrument_id, instrument_id);
        assert_eq!(statuses[0].action, MarketStatusAction::Close);
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].instrument_id, instrument_id);
        assert_eq!(
            closes[0].close_price.as_decimal(),
            rust_decimal::Decimal::ONE
        );
        assert_eq!(closes[0].close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 3);
        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
            ],
        );
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[tokio::test]
    async fn closed_auto_load_retry_exhaustion_retains_resolution_intents() {
        let mut transient = gamma_market_future_closed_fixture_value();
        transient["clobTokenIds"] = Value::String("[]".to_string());
        let transient_reply = ScriptedAutoLoadReply::ok(serde_json::json!([transient]));

        let state = ScriptedAutoLoadServerState::new(
            vec![transient_reply.clone(), transient_reply.clone()],
            vec![transient_reply.clone(), transient_reply],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 4);
        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: Some("true".to_string()),
                },
            ],
        );
        assert!(data_rx.try_recv().is_err());
        assert!(client.instruments.is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(client.pending_resolutions.is_empty());
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id)
        );
    }

    #[tokio::test]
    async fn auto_load_resolution_cancellation_clears_pending_barrier() {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        let guard = client.subscriptions.ws_sub_mutex.clone().lock_owned().await;
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async { client.pending_resolutions.contains_key(TEST_CONDITION_ID) },
            StdDuration::from_secs(3),
        )
        .await;
        client.tasks.abort();
        client
            .await_tasks_with_timeout(Duration::from_secs(2))
            .await
            .unwrap();
        drop(guard);

        assert!(client.pending_resolutions.is_empty());
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );

        while let Ok(event) = data_rx.try_recv() {
            assert!(!matches!(
                event,
                DataEvent::Data(
                    NautilusData::InstrumentStatus(_) | NautilusData::InstrumentClose(_)
                )
            ));
        }
    }

    #[tokio::test]
    async fn resolution_unsubscribe_does_not_subscribe_quotes_before_auto_load() {
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_recheck_fixture_value()]),
                release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let instrument_id = fixture_yes_instrument_id();
        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        client
            .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                instrument_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { client.tasks.len() == 1 },
            StdDuration::from_secs(3),
        )
        .await;
        let subscribed_before_load = !state.market_payloads.lock().await.is_empty();
        release.add_permits(1);
        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(!subscribed_before_load);
        assert!(client.instruments.contains_key(&instrument_id));
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(
            !client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    #[tokio::test]
    async fn closure_refresh_closed_wins_stale_auto_load_open(#[case] open_completes_last: bool) {
        let open_reply = if open_completes_last {
            ScriptedAutoLoadReply::delayed(
                serde_json::json!([gamma_market_expired_fixture_value()]),
                Duration::from_millis(200),
            )
        } else {
            ScriptedAutoLoadReply::ok(serde_json::json!([gamma_market_expired_fixture_value()]))
        };

        let mut closed_market = gamma_market_expired_fixture_value();
        closed_market["closed"] = Value::Bool(true);

        let state = ScriptedAutoLoadServerState::new(
            vec![
                open_reply,
                ScriptedAutoLoadReply::ok(serde_json::json!([closed_market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let mut carried = instrument_from_gamma_fixture(gamma_market_expired_fixture_value());
        if let InstrumentAny::BinaryOption(binary) = &mut carried {
            binary.expiration_ns = UnixNanos::from(1);
            crate::filters::set_market_closed(binary, false);
        }

        let instrument_id = carried.id();
        client.instruments.insert(instrument_id, carried);
        client.subscriptions.active_quote_subs.insert(instrument_id);
        client.queue_pending_load(instrument_id);

        wait_until_async(
            || {
                let state = state.clone();
                async move { !state.queries.lock().is_empty() }
            },
            StdDuration::from_secs(3),
        )
        .await;

        if !open_completes_last {
            wait_until_async(
                || {
                    let client = &client;
                    async move {
                        client
                            .subscriptions
                            .token_meta
                            .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
                    }
                },
                StdDuration::from_secs(3),
            )
            .await;

            while data_rx.try_recv().is_ok() {}
        }

        crate::data::instruments::refresh_expired_market_closure(
            client.provider.http_client(),
            &client.instruments,
            &client.data_sender,
            UnixNanos::from(u64::MAX),
            &client.subscriptions,
            None,
            client.clock,
        )
        .await
        .expect("closure refresh");
        client
            .subscriptions
            .retire_condition(TEST_CONDITION_ID, [instrument_id], None)
            .await;
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.completed_replies.load(Ordering::SeqCst) == 2 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_YES))
        );

        while let Ok(event) = data_rx.try_recv() {
            if let DataEvent::Data(NautilusData::Instrument(instrument)) = event {
                assert_ne!(crate::filters::market_closed(&instrument), Some(false));
            }
        }
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_open_condition_retries_when_requested_token_is_missing() {
        const MISSING_TOKEN: &str =
            "99999999999999999999999999999999999999999999999999999999999999999";
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 2;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let instrument_id = fixture_instrument_id(TEST_CONDITION_ID, MISSING_TOKEN);
        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("missing token subscription should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= 3 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert_eq!(
            state.queries.lock().as_slice(),
            &[
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
                ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.to_string()),
                    closed: None,
                },
            ],
        );
        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(MISSING_TOKEN))
        );
    }

    #[rstest]
    #[case::absent(false)]
    #[case::unusable_tokens(true)]
    #[tokio::test]
    async fn auto_load_unclassifiable_condition_remains_unknown_through_retry_budget(
        #[case] unusable_tokens: bool,
    ) {
        let normal_response = if unusable_tokens {
            let mut market = gamma_market_recheck_fixture_value();
            market["clobTokenIds"] = Value::String("[]".to_string());
            serde_json::json!([market])
        } else {
            serde_json::json!([])
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(normal_response.clone()),
                ScriptedAutoLoadReply::ok(normal_response.clone()),
                ScriptedAutoLoadReply::ok(normal_response),
            ],
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
            ],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 2;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("subscribe_quotes should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= 6 }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let queries = state.queries.lock().clone();
        assert_eq!(queries.len(), 6);

        for (index, query) in queries.iter().enumerate() {
            assert_eq!(query.condition_ids.as_deref(), Some(TEST_CONDITION_ID));
            assert_eq!(query.closed.as_deref(), (index % 2 == 1).then_some("true"));
        }

        assert!(
            client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_applies_open_closed_and_unknown_per_condition() {
        const OPEN_CONDITION: &str =
            "0x1111111111111111111111111111111111111111111111111111111111111111";
        const CLOSED_CONDITION: &str =
            "0x2222222222222222222222222222222222222222222222222222222222222222";
        const UNKNOWN_CONDITION: &str =
            "0x3333333333333333333333333333333333333333333333333333333333333333";
        const OPEN_TOKEN: &str =
            "11111111111111111111111111111111111111111111111111111111111111111";
        const CLOSED_TOKEN: &str =
            "22222222222222222222222222222222222222222222222222222222222222222";
        const UNKNOWN_TOKEN: &str =
            "33333333333333333333333333333333333333333333333333333333333333333";

        let open_market = gamma_market_fixture_for(
            OPEN_CONDITION,
            OPEN_TOKEN,
            "11111111111111111111111111111111111111111111111111111111111111112",
            false,
        );
        let closed_market = gamma_market_fixture_for(
            CLOSED_CONDITION,
            CLOSED_TOKEN,
            "22222222222222222222222222222222222222222222222222222222222222223",
            true,
        );

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([open_market])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
            ],
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([closed_market])),
                ScriptedAutoLoadReply::ok(serde_json::json!([])),
            ],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 1;
        client.config.auto_load_retry_delay_initial_secs = 0.0;
        client.config.auto_load_retry_delay_max_secs = 0.0;

        let open_id = fixture_instrument_id(OPEN_CONDITION, OPEN_TOKEN);
        let closed_id = fixture_instrument_id(CLOSED_CONDITION, CLOSED_TOKEN);
        let unknown_id = fixture_instrument_id(UNKNOWN_CONDITION, UNKNOWN_TOKEN);
        // Stage all misses before the auto-load task exists; a partial drain
        // would misalign the positional scripted replies.
        for instrument_id in [open_id, closed_id, unknown_id] {
            client.subscriptions.active_quote_subs.insert(instrument_id);
            client
                .subscriptions
                .pending_auto_loads
                .lock()
                .insert(instrument_id);
        }

        client.queue_pending_load(open_id);

        wait_until_async(
            || {
                let client = &client;
                let state = state.clone();
                async move {
                    state.queries.lock().len() == 4
                        && client.instruments.load().contains_key(&open_id)
                        && client
                            .subscriptions
                            .closed_condition_ids
                            .lock()
                            .contains(CLOSED_CONDITION)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let queries = state.queries.lock().clone();
        assert_eq!(queries.len(), 4);
        assert_eq!(queries[2].condition_ids.as_deref(), Some(UNKNOWN_CONDITION));
        assert_eq!(queries[2].closed, None);
        assert_eq!(queries[3].condition_ids.as_deref(), Some(UNKNOWN_CONDITION));
        assert_eq!(queries[3].closed.as_deref(), Some("true"));

        assert!(client.subscriptions.active_quote_subs.contains(&open_id));
        assert!(client.instruments.load().contains_key(&open_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(OPEN_TOKEN))
        );

        assert!(!client.subscriptions.active_quote_subs.contains(&closed_id));
        assert!(!client.instruments.load().contains_key(&closed_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(CLOSED_TOKEN))
        );

        assert!(client.subscriptions.active_quote_subs.contains(&unknown_id));
        assert!(!client.instruments.load().contains_key(&unknown_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(UNKNOWN_TOKEN))
        );

        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");
    }

    #[rstest]
    #[tokio::test]
    async fn auto_load_closed_probe_failure_preserves_open_condition() {
        const OPEN_CONDITION: &str =
            "0x4444444444444444444444444444444444444444444444444444444444444444";
        const UNKNOWN_CONDITION: &str =
            "0x5555555555555555555555555555555555555555555555555555555555555555";
        const OPEN_TOKEN: &str =
            "44444444444444444444444444444444444444444444444444444444444444444";
        const UNKNOWN_TOKEN: &str =
            "55555555555555555555555555555555555555555555555555555555555555555";

        let open_market = gamma_market_fixture_for(
            OPEN_CONDITION,
            OPEN_TOKEN,
            "44444444444444444444444444444444444444444444444444444444444444446",
            false,
        );

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([open_market]))],
            vec![ScriptedAutoLoadReply::failed(); 4],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 100;
        client.config.auto_load_max_retries = 0;

        let open_id = fixture_instrument_id(OPEN_CONDITION, OPEN_TOKEN);
        let unknown_id = fixture_instrument_id(UNKNOWN_CONDITION, UNKNOWN_TOKEN);
        for instrument_id in [open_id, unknown_id] {
            client
                .subscribe_quotes(SubscribeQuotes::new(
                    instrument_id,
                    Some(client.client_id),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("subscribe_quotes should queue auto-load");
        }

        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(15),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 5);
        assert!(state.closed_replies.lock().is_empty());

        assert!(client.subscriptions.active_quote_subs.contains(&open_id));
        assert!(client.instruments.load().contains_key(&open_id));
        assert!(
            client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(OPEN_TOKEN))
        );
        assert!(client.subscriptions.active_quote_subs.contains(&unknown_id));
        assert!(!client.instruments.load().contains_key(&unknown_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(UNKNOWN_TOKEN))
        );

        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");
    }

    #[rstest]
    #[case::stale_open_completes_last(true)]
    #[case::closed_completes_last(false)]
    #[tokio::test]
    async fn auto_load_closed_wins_concurrent_completion_order(#[case] open_completes_last: bool) {
        const CONDITION: &str =
            "0x6666666666666666666666666666666666666666666666666666666666666666";
        const TOKEN: &str = "66666666666666666666666666666666666666666666666666666666666666666";
        let open_market = gamma_market_fixture_for(
            CONDITION,
            TOKEN,
            "66666666666666666666666666666666666666666666666666666666666666667",
            false,
        );
        let closed_market = gamma_market_fixture_for(
            CONDITION,
            TOKEN,
            "66666666666666666666666666666666666666666666666666666666666666667",
            true,
        );
        let release_last = Arc::new(tokio::sync::Semaphore::new(0));

        let (open_replies, closed_replies, queries_before_second_load) = if open_completes_last {
            (
                vec![
                    ScriptedAutoLoadReply::gated(
                        serde_json::json!([open_market]),
                        release_last.clone(),
                    ),
                    ScriptedAutoLoadReply::ok(serde_json::json!([])),
                ],
                vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                    closed_market
                ]))],
                1,
            )
        } else {
            (
                vec![
                    ScriptedAutoLoadReply::ok(serde_json::json!([])),
                    ScriptedAutoLoadReply::ok(serde_json::json!([open_market])),
                ],
                vec![ScriptedAutoLoadReply::gated(
                    serde_json::json!([closed_market]),
                    release_last.clone(),
                )],
                2,
            )
        };

        let state = ScriptedAutoLoadServerState::new(open_replies, closed_replies);
        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let gamma = gated_gamma_client(addr);
        let (mut client, mut data_rx) = create_test_client_with_gamma(addr, gamma, false);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_instrument_id(CONDITION, TOKEN);

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("subscribe_quotes should queue auto-load");

        wait_until_async(
            || {
                let state = state.clone();
                async move { state.queries.lock().len() >= queries_before_second_load }
            },
            StdDuration::from_secs(5),
        )
        .await;

        client.queue_pending_load(instrument_id);

        wait_until_async(
            || async {
                if open_completes_last {
                    client
                        .subscriptions
                        .closed_condition_ids
                        .lock()
                        .contains(CONDITION)
                        && !client
                            .subscriptions
                            .active_quote_subs
                            .contains(&instrument_id)
                } else {
                    client
                        .instruments
                        .get_cloned(&instrument_id)
                        .is_some_and(|instrument| {
                            crate::filters::market_closed(&instrument) == Some(false)
                        })
                }
            },
            StdDuration::from_secs(5),
        )
        .await;

        release_last.add_permits(1);

        wait_until_async(
            || {
                let client = &client;
                async move {
                    client
                        .subscriptions
                        .closed_condition_ids
                        .lock()
                        .contains(CONDITION)
                        && !client
                            .subscriptions
                            .active_quote_subs
                            .contains(&instrument_id)
                        && !client.instruments.load().contains_key(&instrument_id)
                        && client.tasks.all_finished()
                }
            },
            StdDuration::from_secs(5),
        )
        .await;

        let closed_filters = if open_completes_last {
            [None, None, Some("true")]
        } else {
            [None, Some("true"), None]
        };

        let expected_queries = closed_filters.map(|closed| ExpiredAutoLoadQuery {
            condition_ids: Some(CONDITION.to_string()),
            closed: closed.map(str::to_string),
        });

        assert_eq!(state.queries.lock().as_slice(), expected_queries);
        assert_eq!(
            state.completed_replies.load(Ordering::SeqCst),
            expected_queries.len()
        );
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TOKEN))
        );
        assert!(
            !client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TOKEN))
        );
        let payloads = state.market_payloads.lock().await.clone();

        if open_completes_last {
            assert!(payloads.is_empty());
        }

        let published = std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Instrument(instrument))
                    if instrument.id() == instrument_id =>
                {
                    Some(crate::filters::market_closed(&instrument))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        if open_completes_last {
            assert!(published.is_empty());
        } else {
            assert_eq!(published, vec![Some(false), Some(true)]);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn remembered_closed_condition_rejects_later_subscription() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        let instrument_id = fixture_yes_instrument_id();

        client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("initial subscription should queue auto-load");

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                        && !client.instruments.load().contains_key(&instrument_id)
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        let query_count = state.queries.lock().len();

        let _ = client.subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client.client_id),
            Some(*POLYMARKET_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ));
        // Quiet period: a terminal resubscription must not enqueue a delayed auto-load.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(state.queries.lock().len(), query_count,);
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[case::position_only(false)]
    #[case::position_and_resolution(true)]
    #[tokio::test]
    async fn closed_watchlisted_metadata_stays_retired_on_resubscribe(
        #[case] resolution_intents: bool,
    ) {
        let closed_market = gamma_market_future_closed_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                closed_market.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) =
            create_test_client_with_new_markets(addr, resolution_intents);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let instruments = instruments_from_gamma_fixture(closed_market);
        let instrument = instruments
            .iter()
            .find(|instrument| instrument.id() == fixture_yes_instrument_id())
            .expect("Yes instrument");
        let sibling = instruments
            .iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .expect("No instrument");
        let instrument_id = instrument.id();
        let sibling_id = sibling.id();

        for (instrument, position_id) in [
            (instrument, "P-CLOSED-WATCH-YES"),
            (sibling, "P-CLOSED-WATCH-NO"),
        ] {
            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                instrument,
            );
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                instrument,
                PositionId::new(position_id),
            );
        }

        if resolution_intents {
            client
                .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                    instrument_id,
                    Some(client.client_id),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("status intent");
            client
                .subscribe_instrument_close(SubscribeInstrumentClose::new(
                    sibling_id,
                    Some(client.client_id),
                    Some(*POLYMARKET_VENUE),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                ))
                .expect("close intent");
            wait_until_async(
                || {
                    let client = &client;
                    async move {
                        client
                            .subscriptions
                            .ws_open_tokens
                            .contains(&Ustr::from(TEST_TOKEN_ID_YES))
                            && client
                                .subscriptions
                                .ws_open_tokens
                                .contains(&Ustr::from(TEST_TOKEN_ID_NO))
                    }
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        for id in [instrument_id, sibling_id] {
            client.subscriptions.active_quote_subs.insert(id);
            client.subscriptions.active_delta_subs.insert(id);
            client.subscriptions.active_trade_subs.insert(id);
            client
                .subscriptions
                .book_sync
                .request_recovery_if_subscribed(
                    &client.subscriptions.active_delta_subs,
                    id,
                    Instant::now(),
                );
            client
                .subscriptions
                .order_books
                .insert(id, OrderBook::new(id, BookType::L2_MBP));
            client.subscriptions.last_quotes.insert(
                id,
                QuoteTick::new(
                    id,
                    Price::from("0.41"),
                    Price::from("0.59"),
                    Quantity::from("3"),
                    Quantity::from("5"),
                    UnixNanos::from(7),
                    UnixNanos::from(11),
                ),
            );
        }

        client.queue_pending_load(instrument_id);

        wait_until_async(
            || {
                let client = &client;
                async move {
                    !client
                        .subscriptions
                        .active_quote_subs
                        .contains(&instrument_id)
                        && !client.subscriptions.active_quote_subs.contains(&sibling_id)
                        && client.subscriptions.token_meta.is_empty()
                        && client.subscriptions.order_books.is_empty()
                        && client.subscriptions.last_quotes.is_empty()
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(client.instruments.load().contains_key(&sibling_id));
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert!(!client.subscriptions.active_delta_subs.contains(&sibling_id));
        assert!(!client.subscriptions.active_trade_subs.contains(&sibling_id));

        assert_eq!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id),
            resolution_intents
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&sibling_id),
            resolution_intents
        );
        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned()
            .expect("retained settlement watch");
        assert_eq!(watch.tracked.len(), 2);

        for (token, id, position) in [
            (TEST_TOKEN_ID_YES, instrument_id, "P-CLOSED-WATCH-YES"),
            (TEST_TOKEN_ID_NO, sibling_id, "P-CLOSED-WATCH-NO"),
        ] {
            let tracked = &watch.tracked[token];
            assert_eq!(tracked.instrument_id, id);
            assert_eq!(tracked.has_data_subscription, resolution_intents);
            assert_eq!(
                tracked.open_position_ids,
                AHashSet::from_iter([PositionId::new(position)])
            );
            assert_eq!(
                client
                    .subscriptions
                    .ws_open_tokens
                    .contains(&Ustr::from(token)),
                resolution_intents
            );
            assert!(!client.subscriptions.active_quote_subs.contains(&id));
            assert!(!client.subscriptions.active_delta_subs.contains(&id));
            assert!(!client.subscriptions.active_trade_subs.contains(&id));
            assert!(
                !client
                    .subscriptions
                    .token_meta
                    .contains_key(&Ustr::from(token))
            );
            assert!(!client.subscriptions.order_books.contains_key(&id));
            assert!(!client.subscriptions.last_quotes.contains_key(&id));
            assert!(!client.subscriptions.book_sync.book_gated(id));
            assert!(!client.subscriptions.pending_auto_loads.lock().contains(&id));
        }

        let events: Vec<_> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        assert_eq!(count_instrument_close_events(&events), 0);

        let query_count = state.queries.lock().len();

        for instrument_id in [instrument_id, sibling_id] {
            let _ = client.subscribe_quotes(SubscribeQuotes::new(
                instrument_id,
                Some(client.client_id),
                Some(*POLYMARKET_VENUE),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ));
        }

        // Quiet period: retained settlement metadata must not trigger a delayed live reload.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(state.queries.lock().len(), query_count,);
        assert!(client.instruments.load().contains_key(&instrument_id));
        assert!(client.instruments.load().contains_key(&sibling_id));
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
        assert!(!client.subscriptions.active_quote_subs.contains(&sibling_id));
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_YES))
        );
        assert!(
            !client
                .subscriptions
                .token_meta
                .contains_key(&Ustr::from(TEST_TOKEN_ID_NO))
        );
        assert_eq!(
            client.subscriptions.ws_open_tokens.len(),
            if resolution_intents { 2 } else { 0 }
        );
    }

    #[rstest]
    #[case::closed_probe_failure(false)]
    #[case::normal_query_failure(true)]
    #[tokio::test]
    async fn auto_load_successful_chunks_survive_failed_chunk(#[case] normal_query_failure: bool) {
        const FIRST_CONDITION: &str =
            "0x0000000000000000000000000000000000000000000000000000000000000001";
        const LAST_CONDITION: &str =
            "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        const FIRST_TOKEN: &str =
            "77777777777777777777777777777777777777777777777777777777777777777";
        const LAST_TOKEN: &str =
            "88888888888888888888888888888888888888888888888888888888888888888";
        let first_market = gamma_market_fixture_for(
            FIRST_CONDITION,
            FIRST_TOKEN,
            "77777777777777777777777777777777777777777777777777777777777777778",
            false,
        );
        let last_market = gamma_market_fixture_for(
            LAST_CONDITION,
            LAST_TOKEN,
            "88888888888888888888888888888888888888888888888888888888888888889",
            false,
        );
        let mut open_replies = vec![ScriptedAutoLoadReply::ok(serde_json::json!([first_market]))];
        let closed_replies = if normal_query_failure {
            open_replies.extend(vec![ScriptedAutoLoadReply::failed(); 4]);
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([]))]
        } else {
            open_replies.push(ScriptedAutoLoadReply::ok(serde_json::json!([last_market])));
            vec![ScriptedAutoLoadReply::failed(); 4]
        };

        let state = ScriptedAutoLoadServerState::new(open_replies, closed_replies);
        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;

        let first_id = fixture_instrument_id(FIRST_CONDITION, FIRST_TOKEN);
        let last_id = fixture_instrument_id(LAST_CONDITION, LAST_TOKEN);
        let mut instrument_ids = vec![first_id, last_id];

        for index in 2..=100 {
            let condition_id = format!("0x{index:064x}");
            let token_id = (9_000_000_u64 + index).to_string();
            instrument_ids.push(fixture_instrument_id(&condition_id, &token_id));
        }

        // Stage all misses before the auto-load task exists; a partial drain
        // would misalign the positional scripted replies.
        for instrument_id in instrument_ids {
            client.subscriptions.active_quote_subs.insert(instrument_id);
            client
                .subscriptions
                .pending_auto_loads
                .lock()
                .insert(instrument_id);
        }

        client.queue_pending_load(first_id);

        wait_until_async(
            || async { client.tasks.all_finished() },
            StdDuration::from_secs(15),
        )
        .await;

        assert_eq!(state.completed_replies.load(Ordering::SeqCst), 6);
        assert!(state.open_replies.lock().is_empty());
        assert!(state.closed_replies.lock().is_empty());
        assert!(client.instruments.load().contains_key(&first_id));
        assert!(client.subscriptions.active_quote_subs.contains(&first_id));
        assert!(client.subscriptions.active_quote_subs.contains(&last_id));
        assert_eq!(
            client.instruments.load().contains_key(&last_id),
            !normal_query_failure
        );

        client
            .ws_client
            .disconnect()
            .await
            .expect("disconnect failed");
    }
}
