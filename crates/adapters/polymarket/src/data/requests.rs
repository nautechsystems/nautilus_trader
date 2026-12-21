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

use std::{future::Future, sync::Arc};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::messages::{
    DataEvent, DataResponse,
    data::{
        BookResponse, CustomDataResponse, DataRequestFailed, InstrumentResponse,
        InstrumentsResponse, RequestBookSnapshot, RequestCustomData, RequestInstrument,
        RequestInstruments, RequestTrades, TradesResponse,
    },
};
use nautilus_core::{UUID4, datetime::datetime_to_unix_nanos};
use nautilus_model::{
    data::CustomData,
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};
use tokio_util::sync::CancellationToken;

use super::{
    PolymarketDataClient,
    instruments::{
        apply_live_instrument_locked, cache_instruments_unchecked, definition_superseded,
        preserve_expiry,
    },
    runtime::is_instrument_expired_and_not_reported_open,
};
use crate::{
    common::consts::POLYMARKET_VENUE,
    filters::{market_closed, set_market_closed},
    providers::{
        extract_condition_id, fetch_configured_candidates, fetch_instrument_sources,
        retain_first_instruments,
    },
    resolve::{
        PolymarketResolveRequestSummaryData, RESOLVE_REQUEST_TYPE_NAME, ResolveBatchErrorMode,
        ResolveRequestSummary, ResolveWatchSelectionMode, collect_resolve_watch_selection,
        fetch_and_apply_resolutions_by_condition_ids, parse_condition_ids_from_request_params,
        pause_and_reconcile_resolve_watch_entries, request_params_has_explicit_condition_selector,
    },
};

pub(super) fn request_data(
    client: &PolymarketDataClient,
    request: RequestCustomData,
) -> anyhow::Result<()> {
    if request.data_type.type_name() != RESOLVE_REQUEST_TYPE_NAME {
        log::debug!(
            "Ignoring unsupported custom data request type: {}",
            request.data_type.type_name()
        );
        return Ok(());
    }

    let RequestCustomData {
        data_type,
        request_id,
        client_id,
        params: request_params,
        start,
        end,
        ..
    } = request;

    let gamma_client = client.provider.http_client().clone();
    let sender = client.data_sender.clone();
    let start_nanos = datetime_to_unix_nanos(start);
    let end_nanos = datetime_to_unix_nanos(end);
    let clock = client.clock;
    let watchlist = client.resolve_poll_watchlist.clone();
    let resolve_poll_enabled = client.config.resolve_poll_enabled;
    let grace_secs = client.config.resolve_poll_grace_secs;
    let max_wait_secs = client.config.resolve_poll_max_wait_secs.max(grace_secs);
    let clob_public_client = client.clob_public_client.clone();
    let resolve_ctx = client.resolution_context();
    let description = "resolve request";

    spawn_request(client, request_id, description, async move {
        let mut summary = ResolveRequestSummary {
            requested_condition_ids: Vec::new(),
            fetched_markets: 0,
            resolved_markets: 0,
            skipped_non_binary_markets: 0,
            clob_fallback_successes: 0,
            emitted_condition_ids: Vec::new(),
            failed_condition_ids: Vec::new(),
            used_watchlist_fallback: false,
            timed_out_watchlist: 0,
            error: None,
        };

        let has_explicit_selector = request_params_has_explicit_condition_selector(&request_params);
        let mut condition_ids = parse_condition_ids_from_request_params(&request_params);
        if condition_ids.is_empty() {
            if has_explicit_selector {
                summary.error = Some(
                    "No valid Polymarket condition_ids could be resolved from request params"
                        .to_string(),
                );
            } else {
                summary.used_watchlist_fallback = true;

                let selection_mode = if resolve_poll_enabled {
                    ResolveWatchSelectionMode::ManualFallback
                } else {
                    ResolveWatchSelectionMode::ManualAllEligible
                };

                let selection = collect_resolve_watch_selection(
                    &watchlist.read(),
                    clock.get_time_ns(),
                    grace_secs,
                    max_wait_secs,
                    selection_mode,
                );

                pause_and_reconcile_resolve_watch_entries(
                    &resolve_ctx,
                    &selection.pause_condition_ids,
                    max_wait_secs,
                )
                .await;
                summary.timed_out_watchlist = selection.timed_out_watchlist;
                condition_ids = selection.condition_ids;
            }
        }

        summary.requested_condition_ids = condition_ids.clone();

        let stats = fetch_and_apply_resolutions_by_condition_ids(
            &gamma_client,
            &clob_public_client,
            &resolve_ctx,
            &condition_ids,
            ResolveBatchErrorMode::StopOnFirstError,
            has_explicit_selector,
            false,
        )
        .await;
        summary.fetched_markets = stats.fetched_markets;
        summary.resolved_markets = stats.resolved_markets;
        summary.skipped_non_binary_markets = stats.skipped_non_binary_markets;
        summary.clob_fallback_successes = stats.clob_fallback_successes;
        summary.emitted_condition_ids = stats.emitted_condition_ids;
        summary.failed_condition_ids = stats.failed_condition_ids;
        if summary.error.is_none() {
            summary.error = stats.error;
        }

        log::debug!(
            "Polymarket manual resolve request requested={} fetched={} resolved={} emitted={} failed={} skipped_non_binary={} clob_fallback_successes={} timed_out_watchlist={} used_watchlist_fallback={}",
            summary.requested_condition_ids.len(),
            summary.fetched_markets,
            summary.resolved_markets,
            summary.emitted_condition_ids.len(),
            summary.failed_condition_ids.len(),
            summary.skipped_non_binary_markets,
            summary.clob_fallback_successes,
            summary.timed_out_watchlist,
            summary.used_watchlist_fallback,
        );

        let ts_now = clock.get_time_ns();

        let payload = Arc::new(PolymarketResolveRequestSummaryData::from_summary(
            summary, ts_now,
        ));

        let custom = CustomData::new(payload, data_type.clone());

        let response = DataResponse::Data(CustomDataResponse::new(
            request_id,
            client_id,
            Some(*POLYMARKET_VENUE),
            data_type,
            custom,
            start_nanos,
            end_nanos,
            ts_now,
            request_params,
        ));

        ensure_request_active(&resolve_ctx.cancellation_token, description)?;

        if let Err(e) = sender.send(DataEvent::Response(response)) {
            log::error!("Failed to send resolve custom data response: {e}");
        }

        Ok(())
    })
}

pub(super) fn request_instruments(
    client: &PolymarketDataClient,
    request: RequestInstruments,
) -> anyhow::Result<()> {
    let recovery = client.tick_recovery()?;

    let sender = client.data_sender.clone();
    let http = client.provider.http_client().clone();
    let filters = client.provider.filters();
    let instrument_config = client.provider.config().clone();
    let instruments_cache = client.instruments.clone();
    let instrument_update_state = client.instrument_update_state.clone();
    let token_meta = client.subscriptions.token_meta.clone();
    let closed_condition_ids = client.subscriptions.closed_condition_ids.clone();
    let request_id = request.request_id;
    let client_id = request.client_id.unwrap_or(client.client_id);
    let venue = *POLYMARKET_VENUE;
    let publish = request.start.is_none() && request.end.is_none();
    let start_nanos = datetime_to_unix_nanos(request.start);
    let end_nanos = datetime_to_unix_nanos(request.end);
    let params = request.params;
    let clock = client.clock;
    let description = "instruments request";

    spawn_request(client, request_id, description, async move {
        let snapshot = Arc::clone(&instruments_cache.load());

        let instruments = if instrument_config.should_load_all() || instrument_config.has_load_ids()
        {
            fetch_configured_candidates(&http, &instrument_config, &filters).await
        } else {
            fetch_instrument_sources(&http, &filters)
                .await
                .map(|rows| (rows, vec![]))
        };

        let (mut candidates, explicit) =
            instruments.context("failed to fetch Polymarket instruments")?;

        let checks = if publish {
            recovery.observe_batch(&snapshot, candidates.iter().chain(&explicit))
        } else {
            Vec::new()
        };

        retain_first_instruments(&mut candidates);

        // Predicates are user code and can inspect the cache. Retry selection if
        // a definition, terminal condition or WebSocket tick changed meanwhile.
        let (update_state, terminal, cached, effective_instruments) = loop {
            let state = instrument_update_state.lock();
            let revision = state.tick_revision;
            let cached = Arc::clone(&instruments_cache.load());
            let closed = closed_condition_ids.lock().clone();

            let compose = |instrument: &InstrumentAny| {
                let instrument =
                    instrument_response_definition(instrument.clone(), &snapshot, &cached, &closed);
                state
                    .compose_instrument(&instrument, cached.get(&instrument.id()))
                    .inspect_err(|e| {
                        log::error!("Failed to compose instrument {}: {e}", instrument.id());
                    })
                    .ok()
            };

            let mut effective: Vec<_> = candidates.iter().filter_map(compose).collect();
            let scoped: Vec<_> = explicit.iter().filter_map(compose).collect();
            drop(state);

            effective.retain(|inst| filters.iter().all(|f| f.accept(inst)));
            effective.extend(scoped);
            let mut seen = AHashSet::new();
            effective.retain(|inst| seen.insert(inst.id()));

            let state = instrument_update_state.lock();
            let terminal = closed_condition_ids.lock();
            if state.tick_revision == revision
                && Arc::ptr_eq(&cached, &instruments_cache.load())
                && *terminal == closed
            {
                break (state, terminal, cached, effective);
            }
        };

        ensure_request_active(&recovery.ctx.cancellation_token, description)?;
        let now_ns = clock.get_time_ns();

        let cached_count = if !publish || update_state.retired {
            0
        } else {
            let live: Vec<_> = effective_instruments
                .iter()
                .filter(|instrument| {
                    !is_instrument_expired_and_not_reported_open(instrument, now_ns)
                        && !extract_condition_id(&instrument.id())
                            .is_ok_and(|condition_id| terminal.contains(&condition_id))
                })
                .cloned()
                .collect();

            cache_instruments_unchecked(&instruments_cache, &token_meta, &live);
            for instrument in &live {
                if cached
                    .get(&instrument.id())
                    .is_none_or(|previous| !previous.same_definition(instrument))
                    && let Err(e) = sender.send(DataEvent::Data(instrument.clone().into()))
                {
                    log::warn!("Failed to publish instrument {}: {e}", instrument.id());
                }
            }

            live.len()
        };

        let skipped_count = effective_instruments.len() - cached_count;
        if skipped_count > 0 {
            log::debug!(
                "Skipped {skipped_count} instruments during request_instruments cache update"
            );
        }

        let response = DataResponse::Instruments(InstrumentsResponse::new(
            request_id,
            client_id,
            venue,
            effective_instruments,
            start_nanos,
            end_nanos,
            clock.get_time_ns(),
            params,
        ));

        if let Err(e) = sender.send(DataEvent::Response(response)) {
            log::error!("Failed to send instruments response: {e}");
        }

        recovery.schedule(checks);

        Ok(())
    })
}

pub(super) fn request_instrument(
    client: &PolymarketDataClient,
    request: RequestInstrument,
) -> anyhow::Result<()> {
    let instrument_id = request.single_instrument_id()?;
    let recovery = client.tick_recovery()?;
    let http = client.provider.http_client().clone();
    let sender = client.data_sender.clone();
    let instruments_cache = client.instruments.clone();
    let instrument_update_state = client.instrument_update_state.clone();
    let token_meta = client.subscriptions.token_meta.clone();
    let closed_condition_ids = client.subscriptions.closed_condition_ids.clone();
    let client_id = request.client_id.unwrap_or(client.client_id);
    let request_id = request.request_id;
    let start = request.start;
    let end = request.end;
    let publish = start.is_none() && end.is_none();
    let params = request.params;
    let clock = client.clock;
    let description = "instrument request";

    spawn_request(client, request_id, description, async move {
        let condition_id = extract_condition_id(&instrument_id)?;

        let query_params = crate::http::query::GetGammaMarketsParams {
            condition_ids: Some(vec![condition_id]),
            ..Default::default()
        };

        let snapshot = Arc::clone(&instruments_cache.load());

        let inst = http
            .request_instruments_by_params(query_params)
            .await
            .with_context(|| format!("failed to fetch instrument {instrument_id} from Gamma API"))?
            .into_iter()
            .find(|i| i.id() == instrument_id)
            .with_context(|| format!("instrument {instrument_id} not found on Polymarket"))?;

        let check = if publish {
            recovery.observe_batch(&snapshot, [&inst]).pop()
        } else {
            None
        };

        let inst = {
            let update_state = instrument_update_state.lock();
            ensure_request_active(&recovery.ctx.cancellation_token, description)?;
            let cached = instruments_cache.load();
            let inst = instrument_response_definition(
                inst,
                &snapshot,
                &cached,
                &closed_condition_ids.lock(),
            );

            let inst = update_state
                .compose_instrument(&inst, cached.get(&instrument_id))
                .with_context(|| {
                    format!("failed to apply live tick to instrument {instrument_id}")
                })?;

            if publish && is_instrument_expired_and_not_reported_open(&inst, clock.get_time_ns()) {
                log::debug!(
                    "Skipping expired instrument {instrument_id} during request_instrument cache update"
                );
            } else if publish {
                apply_live_instrument_locked(
                    &closed_condition_ids,
                    &update_state,
                    &instruments_cache,
                    &token_meta,
                    &inst,
                    |instrument| {
                        // Publish the definition so execution can update its token map
                        if let Err(e) = sender.send(DataEvent::Data(instrument.clone().into())) {
                            log::warn!("Failed to publish instrument {instrument_id}: {e}");
                        }
                    },
                );
            }

            inst
        };

        if let Some(check) = check {
            recovery.check(check).await;
        }

        let update_state = instrument_update_state.lock();
        let cached = instruments_cache.load();
        let terminal = closed_condition_ids.lock();
        ensure_request_active(&recovery.ctx.cancellation_token, description)?;
        let inst = instrument_response_definition(inst, &snapshot, &cached, &terminal);
        let inst = update_state
            .compose_instrument(&inst, cached.get(&instrument_id))
            .with_context(|| format!("failed to apply live tick to instrument {instrument_id}"))?;
        let start_nanos = datetime_to_unix_nanos(start);
        let end_nanos = datetime_to_unix_nanos(end);
        let response = DataResponse::Instrument(Box::new(InstrumentResponse::new(
            request_id,
            client_id,
            instrument_id,
            inst,
            start_nanos,
            end_nanos,
            clock.get_time_ns(),
            params,
        )));

        if let Err(e) = sender.send(DataEvent::Response(response)) {
            log::error!("Failed to send instrument response: {e}");
        }

        Ok(())
    })
}

pub(super) fn request_book_snapshot(
    client: &PolymarketDataClient,
    request: RequestBookSnapshot,
) -> anyhow::Result<()> {
    let instrument_id = request.single_instrument_id()?;
    let instrument = client.ensure_market_data_request_allowed(instrument_id)?;

    let token_id = instrument.raw_symbol().as_str().to_string();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let clob_client = client.clob_public_client.clone();
    let sender = client.data_sender.clone();
    let client_id = request.client_id.unwrap_or(client.client_id);
    let request_id = request.request_id;
    let params = request.params;
    let clock = client.clock;

    spawn_request(client, request_id, "book snapshot request", async move {
        let book = clob_client
            .request_book_snapshot(instrument_id, &token_id, price_precision, size_precision)
            .await
            .with_context(|| {
                format!("failed to request Polymarket book snapshot for {instrument_id}")
            })?;

        let response = DataResponse::Book(BookResponse::new(
            request_id,
            client_id,
            instrument_id,
            book,
            None,
            None,
            clock.get_time_ns(),
            params,
        ));

        if let Err(e) = sender.send(DataEvent::Response(response)) {
            log::error!("Failed to send book snapshot response: {e}");
        }

        Ok(())
    })
}

pub(super) fn request_trades(
    client: &PolymarketDataClient,
    request: RequestTrades,
) -> anyhow::Result<()> {
    let instrument_id = request.single_instrument_id()?;
    let instrument = client.ensure_market_data_request_allowed(instrument_id)?;

    let condition_id = extract_condition_id(&instrument_id)?;
    let token_id = instrument.raw_symbol().as_str().to_string();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let limit = request.limit.map(|n| n.get() as u32);

    let data_api_client = client.data_api_client.clone();
    let sender = client.data_sender.clone();
    let client_id = request.client_id.unwrap_or(client.client_id);
    let request_id = request.request_id;
    let params = request.params;
    let clock = client.clock;
    let start_nanos = datetime_to_unix_nanos(request.start);
    let end_nanos = datetime_to_unix_nanos(request.end);

    spawn_request(client, request_id, "trade request", async move {
        let trades = data_api_client
            .request_trades(
                instrument_id,
                &condition_id,
                &token_id,
                price_precision,
                size_precision,
                start_nanos,
                end_nanos,
                limit,
            )
            .await
            .with_context(|| {
                format!("failed to request trades for {instrument_id} from Polymarket Data API")
            })?;

        let response = DataResponse::Trades(TradesResponse::new(
            request_id,
            client_id,
            instrument_id,
            trades,
            start_nanos,
            end_nanos,
            clock.get_time_ns(),
            params,
        ));

        if let Err(e) = sender.send(DataEvent::Response(response)) {
            log::error!("Failed to send trades response: {e}");
        }

        Ok(())
    })
}

fn spawn_request(
    client: &PolymarketDataClient,
    request_id: UUID4,
    description: &'static str,
    request: impl Future<Output = anyhow::Result<()>> + Send + 'static,
) -> anyhow::Result<()> {
    let tasks = client.tasks.spawner()?;
    let cancelled = tasks.cancellation_token();
    let sender = client.data_sender.clone();

    tasks.spawn(async move {
        let result = tokio::select! {
            biased;
            () = cancelled.cancelled() => Err(request_cancelled(description)),
            result = request => result,
        };

        if let Err(e) = result {
            let event = DataEvent::RequestFailed(DataRequestFailed {
                request_id,
                reason: format!("{e:#}"),
                response: None,
            });

            if let Err(e) = sender.send(event) {
                log::error!("Failed to complete {description} {request_id}: {e}");
            }
        }
    })?;

    Ok(())
}

fn ensure_request_active(token: &CancellationToken, description: &str) -> anyhow::Result<()> {
    if token.is_cancelled() {
        anyhow::bail!(request_cancelled(description));
    }

    Ok(())
}

fn request_cancelled(description: &str) -> anyhow::Error {
    anyhow::anyhow!("Polymarket {description} cancelled")
}

fn instrument_response_definition(
    mut incoming: InstrumentAny,
    snapshot: &AHashMap<InstrumentId, InstrumentAny>,
    cached: &AHashMap<InstrumentId, InstrumentAny>,
    terminal: &AHashSet<String>,
) -> InstrumentAny {
    let id = incoming.id();
    let known_closed = extract_condition_id(&id).is_ok_and(|id| terminal.contains(&id))
        || cached.get(&id).and_then(market_closed) == Some(true);

    if ((known_closed && market_closed(&incoming) != Some(true))
        || definition_superseded(snapshot, cached, id))
        && let Some(current) = cached.get(&id)
    {
        incoming = current.clone();
    }

    if known_closed && let InstrumentAny::BinaryOption(binary) = &mut incoming {
        set_market_closed(binary, true);
        if binary.expiration_ns.as_u64() == 0
            && let Some(current) = cached.get(&id)
        {
            preserve_expiry(binary, current);
        }
    }

    incoming
}

#[cfg(test)]
mod tests {
    use std::{
        iter::from_fn,
        sync::{Arc, atomic::Ordering},
        time::Duration as StdDuration,
    };

    use axum::{Router, extract::RawQuery, response::Json, routing::get};
    use nautilus_common::{
        clients::DataClient,
        messages::{
            DataEvent, DataResponse,
            data::{RequestCustomData, RequestInstrument, RequestInstruments},
        },
        testing::wait_until_async,
    };
    use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos, time::AtomicTime};
    use nautilus_model::{
        data::{CustomData as ModelCustomData, Data as NautilusData, DataType},
        identifiers::{ClientId, PositionId},
        instruments::{Instrument, stubs::binary_option},
        types::{Price, Quantity},
    };
    use nautilus_network::retry::RetryConfig;
    use nautilus_testkit::events::collect_data_events_until_response;
    use rstest::rstest;
    use serde_json::{from_value, to_value};
    use ustr::Ustr;

    use super::{
        super::{instruments::cache_instrument_unchecked, test_fixtures::*},
        *,
    };
    use crate::{
        http::gamma::{PolymarketGammaHttpClient, parse_markets_with_transient},
        resolve::{
            PolymarketResolveRequestSummaryData, RESOLVE_REQUEST_TYPE_NAME,
            pause_resolve_watch_entries, upsert_resolve_watch_entry_from_instrument,
        },
    };

    #[rstest]
    #[case::stale_open(false, 200, 100)]
    #[case::confirmed_closed(true, 200, 200)]
    #[case::closed_without_expiry(true, 0, 100)]
    fn instrument_request_uses_fresh_confirmed_closed_metadata(
        #[case] closed: bool,
        #[case] incoming_expiry: u64,
        #[case] expected_expiry: u64,
    ) {
        let mut definition = binary_option();
        definition.id = InstrumentId::from("0xCOND-101.POLYMARKET");
        definition.expiration_ns = UnixNanos::from(100);
        definition.info = Some(Params::new(
            [(
                "end_date".into(),
                definition.expiration_ns.to_rfc3339().into(),
            )]
            .into(),
        ));
        set_market_closed(&mut definition, true);
        let cached = AHashMap::from([(
            definition.id,
            InstrumentAny::BinaryOption(definition.clone()),
        )]);
        let terminal = AHashSet::from([extract_condition_id(&definition.id).unwrap()]);
        definition.expiration_ns = UnixNanos::from(incoming_expiry);
        definition.info = (incoming_expiry != 0).then(|| {
            Params::new(
                [(
                    "end_date".into(),
                    definition.expiration_ns.to_rfc3339().into(),
                )]
                .into(),
            )
        });

        set_market_closed(&mut definition, closed);

        let response = instrument_response_definition(
            InstrumentAny::BinaryOption(definition),
            &cached,
            &cached,
            &terminal,
        );

        let expected_expiry = UnixNanos::from(expected_expiry);
        assert_eq!(response.expiration_ns(), Some(expected_expiry));
        assert_eq!(
            response.info().unwrap().get_str("end_date"),
            Some(expected_expiry.to_rfc3339().as_str())
        );
        assert_eq!(market_closed(&response), Some(true));
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_requests_skip_terminal_and_retired_cache_updates(
        #[values(false, true)] multiple: bool,
        #[values(false, true)] retired: bool,
    ) {
        let market = gamma_market_recheck_fixture_value();
        let mut expected_market = serde_json::from_value(market.clone()).unwrap();
        crate::http::parse::enrich_market_fee_schedule(&mut expected_market);

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        if retired {
            client.instrument_update_state.lock().retire_generation();
        } else {
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .insert(TEST_CONDITION_ID.to_string());
        }

        let instrument_id = fixture_yes_instrument_id();
        let request_id = UUID4::new();

        if multiple {
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    Some(client.client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        } else {
            client
                .request_instrument(RequestInstrument::new(
                    instrument_id,
                    None,
                    None,
                    Some(client.client_id),
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        }

        let events = nautilus_testkit::events::collect_data_events_until_response(
            &mut data_rx,
            request_id,
            StdDuration::from_secs(3),
        )
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Instruments(response)) => {
                    assert!(multiple);
                    assert_eq!(response.correlation_id, request_id);
                    Some(response.data.iter().collect::<Vec<_>>())
                }
                DataEvent::Response(DataResponse::Instrument(response)) => {
                    assert!(!multiple);
                    assert_eq!(response.correlation_id, request_id);
                    assert_eq!(response.instrument_id, instrument_id);
                    Some(vec![&response.data])
                }
                _ => None,
            })
            .expect("instrument response");

        assert_eq!(response.len(), if multiple { 2 } else { 1 });

        let (mut expected, _) = crate::http::gamma::parse_markets_with_transient(
            &[expected_market],
            response[0].ts_init(),
        );

        if !multiple {
            expected.retain(|instrument| instrument.id() == instrument_id);
        }

        for instrument in &mut expected {
            if !retired && let InstrumentAny::BinaryOption(binary) = instrument {
                set_market_closed(binary, true);
            }
        }

        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::to_value(expected).unwrap()
        );

        assert!(
            events
                .iter()
                .all(|event| !matches!(event, DataEvent::Data(NautilusData::Instrument(_))))
        );
        assert!(client.instruments.load().is_empty());
        assert!(client.subscriptions.token_meta.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_request_returns_definition_updated_during_fetch() {
        let market = gamma_market_recheck_fixture_value();
        let instrument_id = fixture_yes_instrument_id();
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([market.clone()]),
                release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let (initial, _) = parse_markets_with_transient(
            &[from_value(market.clone()).unwrap()],
            UnixNanos::default(),
        );
        let existing = initial
            .iter()
            .find(|instrument| instrument.id() == instrument_id)
            .unwrap();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            existing,
        );

        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(client.client_id),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        let mut refreshed_market = market;
        refreshed_market["endDate"] = serde_json::json!("2099-12-01T00:00:00Z");
        let (refreshed, _) = parse_markets_with_transient(
            &[from_value(refreshed_market).unwrap()],
            UnixNanos::from(25),
        );
        let refreshed = refreshed
            .iter()
            .find(|instrument| instrument.id() == instrument_id)
            .unwrap();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            refreshed,
        );
        release.add_permits(1);

        let events =
            collect_data_events_until_response(&mut data_rx, request_id, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("Expected instrument response");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(
            to_value(&response.data).unwrap(),
            to_value(refreshed).unwrap()
        );
        let cached = client.instruments.get_cloned(&instrument_id).unwrap();
        assert_eq!(cached.expiration_ns(), refreshed.expiration_ns());
    }

    #[rstest]
    #[case::instrument(false, "instrument request")]
    #[case::instruments(true, "instruments request")]
    #[tokio::test]
    async fn instrument_requests_fail_when_cancellation_prevents_tick_recovery(
        #[case] bulk: bool,
        #[case] description: &str,
    ) {
        let (mut client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.001], Router::new()).await;
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();

        client.cancellation_token.cancel();
        let instrument_id = fixture_yes_instrument_id();

        let request_id = if bulk {
            let request_id = UUID4::new();
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    Some(client.client_id),
                    None,
                    request_id,
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
            request_id
        } else {
            request_fixture_instrument(&client, instrument_id)
        };

        let event = tokio::time::timeout(StdDuration::from_secs(3), rx.recv())
            .await
            .expect("instrument request must complete")
            .expect("data channel must remain open");

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected failed instrument request, was {event:?}");
        };

        client.disconnect().await.unwrap();

        assert_eq!(failure.request_id, request_id);
        assert_eq!(
            failure.reason,
            format!("Polymarket {description} cancelled")
        );
        assert!(failure.response.is_none());
        assert_eq!(
            client.instruments.load()[&instrument_id].price_increment(),
            coarse
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_request_fails_when_tick_recovery_is_cancelled() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());

        let router = Router::new().route(
            "/book",
            get({
                let release = release.clone();
                move |RawQuery(query): RawQuery| {
                    started_tx.send(query_param(query, "token_id")).unwrap();
                    let release = release.clone();
                    async move {
                        release.notified().await;
                        Json(serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }
            }),
        );

        let (mut client, mut rx) = gamma_recovery_client(&[0.01, 0.001, 0.001], router).await;
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();

        let instrument_id = fixture_yes_instrument_id();
        let request_id = request_fixture_instrument(&client, instrument_id);
        let token = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .expect("tick lookup must start");
        assert_eq!(token.flatten().as_deref(), Some(TEST_TOKEN_ID_YES));

        // Isolate cancellation within recovery from the outer request task's cancellation
        client.cancellation_token.cancel();
        release.notify_one();

        let events = collect_events_until(&mut rx, StdDuration::from_secs(3), |events| {
            events
                .iter()
                .any(|event| matches!(event, DataEvent::RequestFailed(_) | DataEvent::Response(_)))
        })
        .await;

        client.disconnect().await.unwrap();

        let Some(DataEvent::RequestFailed(failure)) = events.last() else {
            panic!("expected failed instrument request");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "Polymarket instrument request cancelled");
        assert!(failure.response.is_none());
        assert_eq!(
            client.instruments.load()[&instrument_id].price_increment(),
            coarse
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_request_composes_live_tick_into_event_and_response() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument_id = fixture_yes_instrument_id();
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "0.005".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(client.client_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .expect("instrument request should start");

        let events = tokio::time::timeout(StdDuration::from_secs(3), async {
            let mut events = Vec::new();

            loop {
                let event = data_rx.recv().await.expect("data event channel closed");
                let is_response = matches!(event, DataEvent::Response(DataResponse::Instrument(_)));
                events.push(event);
                if is_response {
                    return events;
                }
            }
        })
        .await
        .expect("timed out waiting for instrument response");

        let published = events.iter().find_map(|event| match event {
            DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument.as_ref()),
            _ => None,
        });

        let response = events.iter().find_map(|event| match event {
            DataEvent::Response(DataResponse::Instrument(response)) => Some(&response.data),
            _ => None,
        });

        for instrument in [published, response] {
            let instrument = instrument.expect("composed instrument");
            assert_eq!(instrument.price_precision(), 4);
            assert_eq!(instrument.price_increment(), Price::from("0.005"));
            assert_eq!(instrument.price_increment().precision, 4);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn instrument_request_completes_when_live_tick_is_invalid() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "-0.01".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        let instrument_id = fixture_yes_instrument_id();
        let request_id = request_fixture_instrument(&client, instrument_id);
        let event = tokio::time::timeout(StdDuration::from_secs(3), data_rx.recv())
            .await
            .expect("instrument request must complete")
            .expect("data channel must remain open");

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected request failure, was {event:?}");
        };

        client.disconnect().await.unwrap();

        assert_eq!(failure.request_id, request_id);
        assert_eq!(
            failure.reason,
            format!(
                "failed to apply live tick to instrument {instrument_id}: Tick size -0.01 must be positive"
            )
        );
        assert!(failure.response.is_none());
        assert!(!client.instruments.load().contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn instruments_request_composes_live_tick_into_response_and_cache() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument_id = fixture_yes_instrument_id();
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "0.005".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id),
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .expect("instruments request should start");

        let response = tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                match data_rx.recv().await.expect("data event channel closed") {
                    DataEvent::Response(DataResponse::Instruments(response))
                        if response.correlation_id == request_id =>
                    {
                        return response;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for instruments response");

        let response_instrument = response
            .data
            .iter()
            .find(|instrument| instrument.id() == instrument_id)
            .expect("Yes instrument in response");
        let cached_instrument = client
            .instruments
            .get_cloned(&instrument_id)
            .expect("Yes instrument in cache");

        for instrument in [response_instrument, &cached_instrument] {
            assert_eq!(instrument.price_precision(), 4);
            assert_eq!(instrument.price_increment(), Price::from("0.005"));
            assert_eq!(instrument.price_increment().precision, 4);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn instruments_request_skips_invalid_live_tick_and_responds() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        client.instrument_update_state.lock().record_live_tick(
            Ustr::from(TEST_TOKEN_ID_YES),
            "-0.01".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id),
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .expect("instruments request should start");

        let response = tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                match data_rx.recv().await.expect("data event channel closed") {
                    DataEvent::Response(DataResponse::Instruments(response))
                        if response.correlation_id == request_id =>
                    {
                        return response;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for instruments response");

        assert_eq!(response.data.len(), 1);
        assert_eq!(response.data[0].id(), fixture_no_instrument_id());
        assert!(
            !client
                .instruments
                .load()
                .contains_key(&fixture_yes_instrument_id())
        );
        assert!(
            client
                .instruments
                .load()
                .contains_key(&fixture_no_instrument_id())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_manual_fallback_resolves_paused_entries() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(1_000_000_000);

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );
        client
            .subscriptions
            .ws_open_tokens
            .insert(Ustr::from(inst_yes.raw_symbol().as_str()));
        client
            .subscriptions
            .ws_open_tokens
            .insert(Ustr::from(inst_no.raw_symbol().as_str()));
        pause_resolve_watch_entries(
            &client.resolve_poll_watchlist,
            &["0xCOND-REQ".to_string()],
            UnixNanos::from(u64::MAX),
            DurationNanos::ZERO,
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-REQ".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 2
        })
        .await;

        assert!(
            events.iter().any(is_resolve_response),
            "expected custom data response, received: {events:?}"
        );

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        assert_eq!(custom.data_type.type_name(), RESOLVE_REQUEST_TYPE_NAME);
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert_eq!(
            summary.emitted_condition_ids,
            vec!["0xCOND-REQ".to_string()]
        );
        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 2);
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-REQ")
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        let terminal_instrument_id = InstrumentId::from("0xCOND-REQ-101.POLYMARKET");
        assert!(!client.subscriptions.add_resolution_subscription_intent(
            terminal_instrument_id,
            super::super::subscriptions::SubscriptionKind::Status,
        ));
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-REQ".to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_manual_fallback_with_auto_poll_disabled_resolves_expired_entries() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(60_000_000_000),
        );

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-REQ".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 2
        })
        .await;

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 2);
    }

    #[rstest]
    #[case(Some("v2"))]
    #[case(None)]
    #[case(Some("unknown"))]
    #[tokio::test]
    async fn gamma_protocol_evidence_cannot_fall_back_to_ctf(#[case] version: Option<&str>) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["version"] = serde_json::json!(version);
        market["positionIds"] = serde_json::json!(["101", "202"]);
        market["resolutionStatus"] = serde_json::json!("active");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        state.clob_market_by_condition.lock().await.insert(
            TEST_CONDITION_ID.into(),
            make_clob_market_value(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO, true),
        );
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let stats = fetch_and_apply_resolutions_by_condition_ids(
            client.provider.http_client(),
            &client.clob_public_client,
            &client.resolution_context(),
            &[TEST_CONDITION_ID.into()],
            ResolveBatchErrorMode::Continue,
            true,
            true,
        )
        .await;
        assert_eq!(stats.fetched_markets, 1);
        assert_eq!(stats.resolved_markets, 0);
        assert_eq!(stats.clob_fallback_successes, 0);
        assert!(
            !client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn resolution_fallback_backs_off_missing_markets(
        #[values("gamma", "clob", "manual")] recovery: &str,
    ) {
        let state = TestServerState::default();
        let mut missing = make_gamma_market_value_with_outcome_prices(
            "0xMISSING",
            "[\"101\",\"202\"]",
            None,
            Some(false),
            Some(false),
        );
        let mut healthy = missing.clone();
        healthy["conditionId"] = "0xHEALTHY".into();
        healthy["clobTokenIds"] = "[\"303\",\"404\"]".into();
        healthy["closed"] = true.into();
        healthy["outcomePrices"] = "[\"1\",\"0\"]".into();
        *state.gamma_response.lock().await = Some(serde_json::json!([healthy.clone()]));
        let addr = start_mock_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let clock = Box::leak(Box::new(AtomicTime::new(false, UnixNanos::default())));
        let mut ctx = client.resolution_context();
        ctx.clock = clock;

        for market in [missing.clone(), healthy] {
            let instrument = instrument_from_gamma_fixture(market);
            cache_instrument_unchecked(
                &ctx.instruments,
                &ctx.subscriptions.token_meta,
                &instrument,
            );
            upsert_resolve_watch_entry_from_instrument(
                &ctx.watchlist,
                &instrument,
                PositionId::new(instrument.raw_symbol().as_str()),
            );
        }

        let poll = async |backoff_clob| {
            let condition_ids = ctx.watchlist.read().keys().cloned().collect::<Vec<_>>();
            fetch_and_apply_resolutions_by_condition_ids(
                client.provider.http_client(),
                &client.clob_public_client,
                &ctx,
                &condition_ids,
                ResolveBatchErrorMode::Continue,
                false,
                backoff_clob,
            )
            .await
        };

        let stats = poll(true).await;
        assert_eq!(stats.emitted_condition_ids, vec!["0xHEALTHY"]);
        assert_eq!(stats.failed_condition_ids, vec!["0xMISSING"]);
        *state.gamma_response.lock().await = None;
        let second = DurationNanos::from_secs(1);
        for (attempt, delay) in [60, 120, 240, 480, 900, 900].into_iter().enumerate() {
            clock.increment_time(second * (delay - 1)).unwrap();
            poll(true).await;
            assert_eq!(state.clob_requests.load(Ordering::Relaxed), attempt + 1);
            clock.increment_time(second).unwrap();
            assert_eq!(poll(true).await.failed_condition_ids, vec!["0xMISSING"]);
            assert_eq!(state.clob_requests.load(Ordering::Relaxed), attempt + 2);
        }

        if recovery == "gamma" {
            missing["closed"] = true.into();
            missing["outcomePrices"] = "[\"1\",\"0\"]".into();
            *state.gamma_response.lock().await = Some(serde_json::json!([missing]));
        } else {
            state.clob_market_by_condition.lock().await.insert(
                "0xMISSING".into(),
                make_clob_market_value("0xMISSING", "101", "202", false),
            );

            if recovery == "clob" {
                clock.increment_time(second * 900).unwrap();
                assert!(poll(true).await.emitted_condition_ids.is_empty());
            }

            state.clob_market_by_condition.lock().await.insert(
                "0xMISSING".into(),
                make_clob_market_value("0xMISSING", "101", "202", true),
            );
        }

        assert_eq!(
            poll(recovery != "manual").await.emitted_condition_ids,
            vec!["0xMISSING"]
        );
        assert!(ctx.watchlist.read().is_empty());
        assert_eq!(
            count_instrument_close_events(&from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>()),
            2
        );
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_manual_fallback_uses_clob_when_gamma_is_not_strict() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"0.58\",\"0.42\"]"),
                Some(true),
                Some(false),
            )
        ]));
        state.clob_market_by_condition.lock().await.insert(
            "0xCOND-REQ".to_string(),
            make_clob_market_value("0xCOND-REQ", "101", "202", true),
        );

        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(60_000_000_000),
        );

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-REQ".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 2
        })
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert_eq!(summary.resolved_markets, 1);
        assert_eq!(summary.skipped_non_binary_markets, 1);
        assert_eq!(summary.clob_fallback_successes, 1);
        assert_eq!(
            summary.emitted_condition_ids,
            vec!["0xCOND-REQ".to_string()]
        );

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 2);
    }

    #[rstest]
    #[tokio::test]
    async fn resolve_fallback_clob_success_after_gamma_error_does_not_mark_failed() {
        let state = TestServerState::default();
        state.clob_market_by_condition.lock().await.insert(
            "0xCOND-REQ".to_string(),
            make_clob_market_value("0xCOND-REQ", "101", "202", true),
        );

        let addr = start_mock_server(state).await;
        let (client, _data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(60_000_000_000),
        );

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );

        let failing_gamma = PolymarketGammaHttpClient::new(
            Some("http://127.0.0.1:1".to_string()),
            1,
            RetryConfig {
                max_retries: 0,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                backoff_factor: 1.0,
                jitter_ms: 0,
                operation_timeout_ms: Some(200),
                immediate_first: true,
                max_elapsed_ms: Some(200),
            },
        )
        .expect("gamma client");

        let stats = fetch_and_apply_resolutions_by_condition_ids(
            &failing_gamma,
            &client.clob_public_client,
            &ws_ctx.resolve_context(),
            &["0xCOND-REQ".to_string()],
            ResolveBatchErrorMode::StopOnFirstError,
            true,
            true,
        )
        .await;

        assert_eq!(stats.resolved_markets, 1);
        assert_eq!(stats.clob_fallback_successes, 1);
        assert_eq!(stats.emitted_condition_ids, vec!["0xCOND-REQ".to_string()]);
        assert!(stats.failed_condition_ids.is_empty());
        assert_eq!(stats.error, None);
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_explicit_multiple_condition_ids_resolves_all_requested_conditions() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-A",
                "[\"301\",\"302\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            ),
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-B",
                "[\"401\",\"402\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(1_000_000_000);

        let instruments = [
            seed_instrument_with_context(
                &ws_ctx,
                "301",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-A"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
            seed_instrument_with_context(
                &ws_ctx,
                "302",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-A"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
            seed_instrument_with_context(
                &ws_ctx,
                "401",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-B"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
            seed_instrument_with_context(
                &ws_ctx,
                "402",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-B"),
                    expiration_ns: Some(expiration_ns),
                    ..SeedInstrumentContext::default()
                },
            ),
        ];

        for instrument in &instruments {
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                instrument,
                PositionId::new("P-1"),
            );
        }

        let params = Params::new(
            [(
                "condition_ids".to_string(),
                serde_json::json!(["0xCOND-A", "0xCOND-B"]),
            )]
            .into(),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(params),
        );

        client.request_data(request).expect("request_data");

        wait_until_async(
            || async {
                let watchlist = client.resolve_poll_watchlist.read();
                !watchlist.contains_key("0xCOND-A") && !watchlist.contains_key("0xCOND-B")
            },
            StdDuration::from_secs(5),
        )
        .await;

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response) && count_instrument_close_events(events) >= 4
        })
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert_eq!(
            summary.requested_condition_ids,
            vec!["0xCOND-A".to_string(), "0xCOND-B".to_string()]
        );
        assert_eq!(summary.resolved_markets, 2);
        assert_eq!(
            summary.emitted_condition_ids,
            vec!["0xCOND-A".to_string(), "0xCOND-B".to_string()]
        );

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 4);
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_fails_when_shutdown_interrupts_resolution_application() {
        let condition_id = "0xCOND-REQ";
        let market = make_gamma_market_value_with_outcome_prices(
            condition_id,
            "[\"301\",\"302\"]",
            Some("[\"1\",\"0\"]"),
            Some(true),
            Some(false),
        );

        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        let addr = start_mock_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let apply_mutex = client.resolve_watch_apply_mutex.clone();
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let lock_task = tokio::task::spawn_blocking(move || {
            let _guard = apply_mutex.lock();
            locked_tx.send(()).unwrap();
            let _ = release_rx.blocking_recv();
        });

        locked_rx.await.unwrap();
        let params = Params::new([("condition_id".to_string(), condition_id.into())].into());
        let data_type = DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None);
        let request_id = UUID4::new();

        let request = RequestCustomData::new(
            client.client_id,
            data_type,
            None,
            None,
            None,
            request_id,
            UnixNanos::default(),
            Some(params),
        );

        client.request_data(request).unwrap();
        wait_until_async(
            || async { client.pending_resolutions.contains_key(condition_id) },
            StdDuration::from_secs(3),
        )
        .await;

        client.stop().unwrap();
        release_tx.send(()).unwrap();
        lock_task.await.unwrap();
        client.disconnect().await.unwrap();

        let event = data_rx.try_recv().unwrap();

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected failed resolve request after shutdown, was {event:?}");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "Polymarket resolve request cancelled");
        assert!(failure.response.is_none());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn request_data_explicit_invalid_selector_does_not_fallback_to_watchlist() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-REQ",
                "[\"101\",\"202\"]",
                Some("[\"1\",\"0\"]"),
                Some(true),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state).await;
        let (client, mut data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);

        let expiration_ns = UnixNanos::from(1_000_000_000);

        let inst_yes = seed_instrument_with_context(
            &ws_ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        let inst_no = seed_instrument_with_context(
            &ws_ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-REQ"),
                expiration_ns: Some(expiration_ns),
                ..SeedInstrumentContext::default()
            },
        );

        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_yes,
            PositionId::new("P-1"),
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &inst_no,
            PositionId::new("P-2"),
        );
        pause_resolve_watch_entries(
            &client.resolve_poll_watchlist,
            &["0xCOND-REQ".to_string()],
            UnixNanos::from(u64::MAX),
            DurationNanos::ZERO,
        );

        let params = Params::new(
            [(
                "instrument_ids".to_string(),
                serde_json::json!(["BTCUSDT-PERP.BINANCE"]),
            )]
            .into(),
        );

        let request = RequestCustomData::new(
            ClientId::from("POLYMARKET"),
            DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(params),
        );

        client.request_data(request).expect("request_data");

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(2), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        let response = events
            .iter()
            .find_map(|event| match event {
                DataEvent::Response(DataResponse::Data(response)) => Some(response),
                _ => None,
            })
            .expect("expected custom data response");

        let custom = response
            .data
            .as_ref()
            .downcast_ref::<ModelCustomData>()
            .expect("expected CustomData response payload");
        let summary = custom
            .data
            .as_any()
            .downcast_ref::<PolymarketResolveRequestSummaryData>()
            .expect("expected resolve summary payload");
        assert!(!summary.used_watchlist_fallback);
        assert_eq!(summary.requested_condition_ids, Vec::<String>::new());
        assert!(summary.error.is_some());

        let closes = count_instrument_close_events(&events);
        assert_eq!(closes, 0);
        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-REQ".to_string())
        );
    }
}
