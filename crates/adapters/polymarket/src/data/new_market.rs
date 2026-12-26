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

//! WebSocket new-market discovery dispatch for the Polymarket data client.

use std::sync::Arc;

use ahash::AHashMap;
use dashmap::DashMap;
use nautilus_common::messages::DataEvent;
use nautilus_model::{
    data::{Data as NautilusData, InstrumentStatus},
    enums::MarketStatusAction,
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};
use tokio_util::sync::CancellationToken;

use super::{
    NEW_MARKET_EMPTY_RECHECK_DELAY, NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS,
    dispatch::WsMessageContext,
    instruments::{SelectedInstrument, apply_live_instrument, select_current_instrument},
    runtime::is_instrument_expired_and_not_reported_open,
    spawn_task,
    tick_recovery::TickRecovery,
};
use crate::{
    filters::{InstrumentFilter, market_closed},
    http::{gamma::PolymarketGammaHttpClient, query::GetGammaMarketsParams},
    websocket::messages::PolymarketNewMarket,
};

struct NewMarketInflightGuard {
    inflight_keys: Arc<DashMap<String, ()>>,
    key: String,
}

impl NewMarketInflightGuard {
    fn new(inflight_keys: Arc<DashMap<String, ()>>, key: String) -> Self {
        Self { inflight_keys, key }
    }
}

impl Drop for NewMarketInflightGuard {
    fn drop(&mut self) {
        self.inflight_keys.remove(&self.key);
    }
}

fn new_market_dedupe_key(nm: &PolymarketNewMarket) -> String {
    let condition_id = nm.condition_id.trim();
    if !condition_id.is_empty() {
        return format!("cond:{condition_id}");
    }

    let market_id = nm.market.trim();
    if !market_id.is_empty() {
        return format!("market:{market_id}");
    }

    format!("slug:{}", nm.slug.trim())
}

fn new_market_fetch_condition_id(nm: &PolymarketNewMarket) -> Option<String> {
    let condition_id = nm.condition_id.trim();
    if !condition_id.is_empty() {
        return Some(condition_id.to_string());
    }

    let market_id = nm.market.trim();
    if !market_id.is_empty() {
        return Some(market_id.to_string());
    }

    None
}

pub(super) fn handle_new_market(nm: PolymarketNewMarket, ctx: &WsMessageContext) {
    if !ctx.subscriptions.subscribe_new_markets {
        log::trace!("Ignoring new market event (subscribe_new_markets=false)");
        return;
    }

    if let Some(ref nf) = ctx.new_market_filter
        && !nf.accept_new_market(&nm)
    {
        log::debug!("New market slug={} rejected by new_market_filter", nm.slug);
        return;
    }

    let dedupe_key = new_market_dedupe_key(&nm);
    let fetch_condition_id = new_market_fetch_condition_id(&nm);
    let slug = nm.slug;

    if ctx
        .new_market_inflight_keys
        .insert(dedupe_key.clone(), ())
        .is_some()
    {
        log::debug!(
            "Deduped new market event key='{dedupe_key}' slug='{slug}' (fetch already in-flight)",
        );
        return;
    }

    let recovery = TickRecovery {
        clob: ctx.clob_client.clone(),
        ctx: ctx.resolve_context(),
        state: ctx.instrument_update_state.clone(),
        tasks: ctx.tasks.clone(),
        book_timeout: ctx.book_snapshot_timeout,
    };

    let gamma_client = ctx.gamma_client.clone();
    let filters = ctx.filters.clone();
    let inflight_keys = ctx.new_market_inflight_keys.clone();
    let fetch_semaphore = ctx.new_market_fetch_semaphore.clone();

    let action = if nm.active {
        MarketStatusAction::Trading
    } else {
        MarketStatusAction::PreOpen
    };

    let tasks = ctx.tasks.clone();

    let inflight_guard = NewMarketInflightGuard::new(inflight_keys, dedupe_key.clone());
    let future = async move {
        let _inflight_guard = inflight_guard;
        let cancellation = &recovery.ctx.cancellation_token;
        let _permit = tokio::select! {
            permit = fetch_semaphore.clone().acquire_owned() => {
                match permit {
                    Ok(permit) => permit,
                    Err(_) => {
                        log::debug!("New market fetch semaphore closed");
                        return;
                    }
                }
            }
            () = cancellation.cancelled() => {
                log::debug!("New market fetch for '{slug}' cancelled before acquire");
                return;
            }
        };

        let snapshot = Arc::clone(&recovery.ctx.instruments.load());

        let result = fetch_new_market_instruments(
            &gamma_client,
            cancellation,
            &dedupe_key,
            &slug,
            fetch_condition_id,
        )
        .await;

        match result {
            Ok(Some(new_instruments)) => {
                publish_new_market_instruments(
                    &recovery,
                    &snapshot,
                    new_instruments,
                    &filters,
                    action,
                );
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("Failed to fetch instruments for new market slug '{slug}': {e}");
            }
        }
    };

    spawn_task(&tasks, future);
}

async fn fetch_new_market_instruments(
    gamma_client: &PolymarketGammaHttpClient,
    cancellation: &CancellationToken,
    dedupe_key: &str,
    slug: &str,
    fetch_condition_id: Option<String>,
) -> anyhow::Result<Option<Vec<InstrumentAny>>> {
    if let Some(condition_id) = fetch_condition_id {
        let mut attempt = 0_usize;

        loop {
            let params = GetGammaMarketsParams {
                condition_ids: Some(vec![condition_id.clone()]),
                ..Default::default()
            };

            let fetch = gamma_client.request_instruments_by_params_with_transient(params);

            let attempt_result = tokio::select! {
                r = fetch => r,
                () = cancellation.cancelled() => {
                    log::debug!("New market fetch for '{slug}' cancelled during shutdown");
                    return Ok(None);
                }
            };

            match attempt_result {
                Ok((instruments, transient)) => {
                    if !instruments.is_empty() {
                        return Ok(Some(instruments));
                    }

                    let transient_hit = transient.iter().any(|cid| cid == &condition_id);

                    if attempt < NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS {
                        attempt += 1;

                        let reason = if transient_hit {
                            "transient hydration"
                        } else {
                            "empty result"
                        };

                        log::debug!(
                            "New market empty fetch retry {attempt}/{NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS} for key='{dedupe_key}' slug='{slug}' ({reason})",
                        );

                        tokio::select! {
                            () = tokio::time::sleep(NEW_MARKET_EMPTY_RECHECK_DELAY) => {}
                            () = cancellation.cancelled() => {
                                log::debug!("New market fetch for '{slug}' cancelled during retry delay");
                                return Ok(None);
                            }
                        }
                        continue;
                    }

                    log::warn!(
                        "New market fetch returned no instruments for key='{dedupe_key}' slug='{slug}' after {NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS} recheck attempt(s)",
                    );
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
    } else {
        log::warn!(
            "New market slug='{slug}' missing condition identifiers; falling back to slug query",
        );
        tokio::select! {
            r = gamma_client.request_instruments_by_slugs_with_retry(vec![slug.to_string()]) => r.map(Some),
            () = cancellation.cancelled() => {
                log::debug!("New market slug fallback fetch for '{slug}' cancelled during shutdown");
                Ok(None)
            }
        }
    }
}

fn publish_new_market_instruments(
    recovery: &TickRecovery,
    snapshot: &AHashMap<InstrumentId, InstrumentAny>,
    new_instruments: Vec<InstrumentAny>,
    filters: &[Arc<dyn InstrumentFilter>],
    action: MarketStatusAction,
) {
    let ctx = &recovery.ctx;
    let checks = recovery.observe_batch(snapshot, &new_instruments);

    for inst in new_instruments {
        if ctx.cancellation_token.is_cancelled() {
            log::debug!("New market processing cancelled during shutdown");
            return;
        }

        let instrument_id = inst.id();
        let fetched_closed = market_closed(&inst) == Some(true);

        let Ok(SelectedInstrument {
            update_state,
            instrument,
            replace,
        }) = select_current_instrument(
            &recovery.state,
            &ctx.instruments,
            snapshot,
            &inst,
            |instrument| filters.iter().all(|f| f.accept(instrument)),
            &ctx.cancellation_token,
        )
        else {
            log::debug!("New market instrument {instrument_id} not admitted");
            continue;
        };

        if is_instrument_expired_and_not_reported_open(&instrument, ctx.clock.get_time_ns()) {
            log::debug!(
                "Skipping expired new market instrument {} during cache update",
                instrument.id()
            );
            continue;
        }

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
                    log::error!("Failed to emit new market instrument {instrument_id}: {e}");
                }

                if fetched_closed {
                    return;
                }

                let ts_now = ctx.clock.get_time_ns();

                let status = InstrumentStatus::new(
                    instrument_id,
                    action,
                    ts_now,
                    ts_now,
                    None,
                    None,
                    None,
                    None,
                    None,
                );

                if let Err(e) = ctx
                    .data_sender
                    .send(DataEvent::Data(NautilusData::InstrumentStatus(status)))
                {
                    log::error!("Failed to emit instrument status for {instrument_id}: {e}");
                }
            },
        );
    }

    recovery.schedule(checks);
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
        extract::{RawQuery, State},
        response::Json,
        routing::get,
    };
    use nautilus_common::{messages::DataEvent, testing::wait_until_async};
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::Data as NautilusData, enums::MarketStatusAction, instruments::Instrument,
    };
    use parking_lot::Mutex;
    use rstest::rstest;
    use serde_json::{Value, from_value};
    use ustr::Ustr;

    use super::{
        super::{
            dispatch::handle_market_message, instruments::cache_instrument_unchecked,
            test_fixtures::*,
        },
        *,
    };
    use crate::{
        filters::PredicateFilter, http::gamma::parse_markets_with_transient,
        websocket::messages::MarketWsMessage,
    };

    #[derive(Clone, Default)]
    struct NewMarketFetchTestServerState {
        total_requests: Arc<AtomicUsize>,
        inflight_requests: Arc<AtomicUsize>,
        max_inflight_requests: Arc<AtomicUsize>,
        seen_condition_ids: Arc<Mutex<Vec<Option<String>>>>,
        seen_slugs: Arc<Mutex<Vec<Option<String>>>>,
        empty_then_success_condition_id: Arc<Mutex<Option<String>>>,
        empty_then_success_payload: Arc<Mutex<Option<Value>>>,
        per_condition_requests: Arc<Mutex<AHashMap<String, usize>>>,
        response_delay_ms: u64,
    }

    async fn handle_new_market_gamma_markets(
        RawQuery(raw_query): RawQuery,
        State(state): State<NewMarketFetchTestServerState>,
    ) -> Json<Value> {
        state.total_requests.fetch_add(1, Ordering::SeqCst);
        let inflight = state.inflight_requests.fetch_add(1, Ordering::SeqCst) + 1;
        let condition_id = query_param(raw_query.clone(), "condition_ids");
        let slug = query_param(raw_query, "slug");

        state.seen_condition_ids.lock().push(condition_id.clone());
        state.seen_slugs.lock().push(slug);
        loop {
            let prev = state.max_inflight_requests.load(Ordering::SeqCst);
            if inflight <= prev {
                break;
            }

            if state
                .max_inflight_requests
                .compare_exchange(prev, inflight, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break;
            }
        }

        if state.response_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(state.response_delay_ms)).await;
        }

        let response = if let Some(ref cid) = condition_id {
            let next_count = {
                let mut counts = state.per_condition_requests.lock();
                let next = counts.get(cid).copied().unwrap_or(0) + 1;
                counts.insert(cid.clone(), next);
                next
            };

            let target_cid = state.empty_then_success_condition_id.lock().clone();
            if target_cid.as_deref() == Some(cid.as_str()) && next_count >= 2 {
                state
                    .empty_then_success_payload
                    .lock()
                    .clone()
                    .unwrap_or_else(|| serde_json::json!([]))
            } else {
                serde_json::json!([])
            }
        } else {
            serde_json::json!([])
        };

        state.inflight_requests.fetch_sub(1, Ordering::SeqCst);
        Json(response)
    }

    async fn handle_new_market_gamma_markets_keyset(
        raw_query: RawQuery,
        state: State<NewMarketFetchTestServerState>,
    ) -> Json<Value> {
        let Json(markets) = handle_new_market_gamma_markets(raw_query, state).await;
        Json(serde_json::json!({"markets": markets}))
    }

    async fn start_new_market_test_server(state: NewMarketFetchTestServerState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind failed");
        let addr = listener.local_addr().expect("local_addr");
        let router = Router::new()
            .route("/markets", get(handle_new_market_gamma_markets))
            .route(
                "/markets/keyset",
                get(handle_new_market_gamma_markets_keyset),
            )
            .with_state(state);

        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
        addr
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_condition_empty_then_success_recheck_loads_instrument() {
        let state = NewMarketFetchTestServerState::default();
        let target_condition = "0xcondition-recheck";
        *state.empty_then_success_condition_id.lock() = Some(target_condition.to_string());
        *state.empty_then_success_payload.lock() =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));

        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, mut data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_ids(
                "btc-updown-5m-recheck",
                target_condition,
                target_condition,
                true,
            ),
            &ctx,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= 2
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty()
                && !ctx.instruments.load().is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for empty-then-success recheck flow",
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let seen_condition_ids = state.seen_condition_ids.lock().clone();
        assert!(
            seen_condition_ids
                .iter()
                .all(|cid| cid.as_deref() == Some(target_condition)),
            "all requests should query target condition_id, saw: {seen_condition_ids:?}",
        );
        assert_eq!(
            state.total_requests.load(Ordering::SeqCst),
            2,
            "single recheck policy should perform exactly two condition fetch attempts",
        );

        let mut emitted_instrument = false;

        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(200), data_rx.recv()).await
        {
            if matches!(event, DataEvent::Data(NautilusData::Instrument(_))) {
                emitted_instrument = true;
                break;
            }
        }

        assert!(
            emitted_instrument,
            "expected emitted DataEvent::Data(NautilusData::Instrument(...)) after successful recheck"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_does_not_restore_terminal_condition_live_state() {
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let mut ctx = make_client_ws_ctx(&client);
        ctx.subscriptions.subscribe_new_markets = true;
        client
            .subscriptions
            .closed_condition_ids
            .lock()
            .insert(TEST_CONDITION_ID.to_string());

        handle_market_message(
            make_new_market_with_condition("terminal-condition", TEST_CONDITION_ID, true),
            &ctx,
        );

        wait_until_async(
            || {
                let state = state.clone();
                let ctx = &ctx;
                async move {
                    !state.queries.lock().is_empty() && ctx.new_market_inflight_keys.is_empty()
                }
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(ctx.instruments.load().is_empty());
        assert!(ctx.subscriptions.token_meta.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::open(false, false, false, MarketStatusAction::Trading)]
    #[case::pre_open(false, false, false, MarketStatusAction::PreOpen)]
    #[case::terminal(true, false, false, MarketStatusAction::Trading)]
    #[case::filtered(false, true, false, MarketStatusAction::Trading)]
    #[case::fetched_closed(false, false, true, MarketStatusAction::Trading)]
    #[tokio::test]
    async fn new_market_emits_status_after_definition_is_superseded(
        #[case] terminal: bool,
        #[case] reject_current: bool,
        #[case] fetched_closed: bool,
        #[case] expected_action: MarketStatusAction,
    ) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let market = if fetched_closed {
            let mut market = gamma_market_expired_fixture_value();
            market["closed"] = true.into();
            market
        } else {
            gamma_market_recheck_fixture_value()
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([market.clone()]),
                release.clone(),
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let mut ctx = make_client_ws_ctx(&client);
        ctx.subscriptions.subscribe_new_markets = true;
        let expiry = "2099-12-01T00:00:00Z".parse().unwrap();

        if reject_current {
            ctx.filters.push(Arc::new(PredicateFilter::new(
                "reject-corrected-expiry",
                move |instrument| instrument.expiration_ns() != Some(expiry),
            )));
        }

        handle_market_message(
            make_new_market_with_condition(
                "superseded-definition",
                TEST_CONDITION_ID,
                expected_action == MarketStatusAction::Trading,
            ),
            &ctx,
        );
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        let mut newer = market;
        newer["closed"] = false.into();
        newer["endDate"] = serde_json::json!("2099-12-01T00:00:00Z");
        let current =
            parse_markets_with_transient(&[from_value(newer).unwrap()], UnixNanos::from(25)).0;

        for instrument in &current {
            cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, instrument);
        }

        if terminal {
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .insert(TEST_CONDITION_ID.into());
        }

        release.add_permits(1);
        wait_until_async(
            || async { ctx.new_market_inflight_keys.is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        let mut delivered = AHashSet::new();

        while let Ok(event) = data_rx.try_recv() {
            let DataEvent::Data(NautilusData::InstrumentStatus(status)) = event else {
                panic!("expected only instrument status, was {event:?}");
            };

            assert_eq!(status.action, expected_action);
            assert!(delivered.insert(status.instrument_id));
        }

        let expected = if terminal || reject_current || fetched_closed {
            AHashSet::new()
        } else {
            current.iter().map(Instrument::id).collect()
        };

        assert_eq!(delivered, expected);

        for instrument in &current {
            assert_eq!(
                ctx.instruments.load()[&instrument.id()].expiration_ns(),
                instrument.expiration_ns()
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_past_end_honors_gamma_closure(#[values(false, true)] closed: bool) {
        let mut market = gamma_market_expired_fixture_value();
        market["closed"] = closed.into();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let mut ctx = make_client_ws_ctx(&client);
        ctx.subscriptions.subscribe_new_markets = true;

        handle_market_message(
            make_new_market_with_condition("past-end", TEST_CONDITION_ID, true),
            &ctx,
        );
        wait_until_async(
            || async {
                !state.queries.lock().is_empty() && ctx.new_market_inflight_keys.is_empty()
            },
            StdDuration::from_secs(3),
        )
        .await;

        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        let published = events
            .iter()
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument),
                _ => None,
            })
            .collect::<Vec<_>>();

        let expected = if closed { 0 } else { 2 };

        assert_eq!(client.instruments.load().len(), expected);
        assert_eq!(client.subscriptions.token_meta.len(), expected);
        assert_eq!(published.len(), expected);

        for instrument in published {
            assert_eq!(crate::filters::market_closed(instrument), Some(false));
            assert_eq!(
                client.instruments.get_cloned(&instrument.id()),
                Some(instrument.as_ref().clone())
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_canceled_registration_cleans_inflight_key() {
        let (mut ctx, _data_rx) = make_ws_ctx();
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.task_group
            .as_ref()
            .expect("owned task group")
            .begin_shutdown();

        handle_market_message(make_new_market("btc-updown-5m-1", true), &ctx);

        assert!(
            ctx.task_group
                .as_ref()
                .expect("owned task group")
                .is_empty()
        );
        assert!(ctx.new_market_inflight_keys.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_dedupes_same_slug_and_cleans_inflight_on_cancel() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(0));

        handle_market_message(make_new_market("btc-updown-5m-1", true), &ctx);
        handle_market_message(make_new_market("btc-updown-5m-1", true), &ctx);

        assert_eq!(state.total_requests.load(Ordering::SeqCst), 0);
        assert_eq!(ctx.new_market_inflight_keys.len(), 1);
        assert!(
            ctx.new_market_inflight_keys
                .contains_key("cond:cond-btc-updown-5m-1")
        );
        assert_eq!(ctx.task_group.as_ref().expect("owned task group").len(), 1);

        let task_group = ctx.task_group.as_ref().expect("owned task group");
        task_group.begin_shutdown();
        task_group
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(1))
            .await
            .expect("new market fetch shutdown");

        assert!(task_group.is_empty());
        assert!(ctx.new_market_inflight_keys.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_fetches_respect_global_concurrency_cap() {
        let state = NewMarketFetchTestServerState {
            response_delay_ms: 150,
            ..NewMarketFetchTestServerState::default()
        };

        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        let slug_count = 6_usize;
        for idx in 0..slug_count {
            let slug = format!("asset-{idx}-updown-5m-1");
            handle_market_message(make_new_market(&slug, true), &ctx);
        }

        let expected_requests = slug_count * (1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= expected_requests
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for new market fetch tasks to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            state.total_requests.load(Ordering::SeqCst),
            expected_requests,
        );
        assert_eq!(state.max_inflight_requests.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_same_slug_can_refetch_after_previous_completion() {
        let state = NewMarketFetchTestServerState {
            response_delay_ms: 50,
            ..NewMarketFetchTestServerState::default()
        };

        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        let slug = "btc-updown-5m-2";
        let dedupe_key = "cond:cond-btc-updown-5m-2";
        handle_market_message(make_new_market(slug, true), &ctx);

        let per_fetch_requests = 1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS;
        let deadline_first = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let first_done = state.total_requests.load(Ordering::SeqCst) >= per_fetch_requests
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && !ctx.new_market_inflight_keys.contains_key(dedupe_key);

            if first_done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline_first,
                "timed out waiting for first slug fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        handle_market_message(make_new_market(slug, true), &ctx);

        let deadline_second = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let second_done = state.total_requests.load(Ordering::SeqCst) >= per_fetch_requests * 2
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && !ctx.new_market_inflight_keys.contains_key(dedupe_key);

            if second_done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline_second,
                "timed out waiting for second slug fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            state.total_requests.load(Ordering::SeqCst),
            per_fetch_requests * 2,
        );
    }

    #[rstest]
    #[case::condition_id(TEST_CONDITION_ID, Some(TEST_CONDITION_ID))]
    #[case::slug("", None)]
    #[tokio::test]
    async fn new_market_cancellation_during_fetch_cleans_inflight_slug(
        #[case] condition_id: &str,
        #[case] expected_condition_id: Option<&str>,
    ) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([market]),
                release,
            )],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.gamma_client = gated_gamma_client(addr);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_condition("eth-updown-5m-cancel", condition_id, true),
            &ctx,
        );
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(5),
        )
        .await;

        assert_eq!(ctx.new_market_inflight_keys.len(), 1);
        assert_eq!(ctx.new_market_fetch_semaphore.available_permits(), 0);

        ctx.cancellation_token.cancel();
        wait_until_async(
            || async {
                ctx.task_group
                    .as_ref()
                    .expect("owned task group")
                    .all_finished()
            },
            StdDuration::from_secs(5),
        )
        .await;

        let queries = state.queries.lock();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].condition_ids.as_deref(), expected_condition_id);
        assert!(ctx.new_market_inflight_keys.is_empty());
        assert_eq!(ctx.new_market_fetch_semaphore.available_permits(), 1);
        assert!(ctx.instruments.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_dedupes_mixed_slugs_when_condition_id_matches() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(0));

        let condition_id = "0xabc123";
        handle_market_message(
            make_new_market_with_condition("btc-updown-5m-window-a", condition_id, true),
            &ctx,
        );
        handle_market_message(
            make_new_market_with_condition("btc-updown-5m-window-b", condition_id, true),
            &ctx,
        );

        assert_eq!(state.total_requests.load(Ordering::SeqCst), 0);
        assert_eq!(ctx.new_market_inflight_keys.len(), 1);
        assert!(
            ctx.new_market_inflight_keys.contains_key("cond:0xabc123"),
            "mixed slug events with same condition_id should dedupe to one in-flight fetch",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_fetch_prefers_condition_id_query_over_slug_query() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_ids(
                "btc-updown-5m-query-check",
                "0xmarket-condition-query",
                "0xcondition-query",
                true,
            ),
            &ctx,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= 1
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for condition_id query fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let condition_ids = state.seen_condition_ids.lock();
        let slugs = state.seen_slugs.lock();
        assert_eq!(
            condition_ids.len(),
            1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS,
        );
        assert_eq!(slugs.len(), 1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS);
        assert!(
            condition_ids
                .iter()
                .all(|cid| cid.as_deref() == Some("0xcondition-query")),
        );
        assert_eq!(
            slugs.iter().filter(|slug| slug.is_none()).count(),
            1 + NEW_MARKET_EMPTY_RECHECK_MAX_ATTEMPTS,
            "condition-aware path should not send slug query for new_market fetch"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn new_market_fetch_falls_back_to_slug_when_identifiers_missing() {
        let state = NewMarketFetchTestServerState::default();
        let addr = start_new_market_test_server(state.clone()).await;
        let gamma_base_url = format!("http://{addr}");
        let (mut ctx, _data_rx) = make_ws_ctx_with_gamma_base_url(&gamma_base_url);
        ctx.subscriptions.subscribe_new_markets = true;
        ctx.new_market_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(1));

        handle_market_message(
            make_new_market_with_ids("btc-updown-5m-slug-fallback", "", "", true),
            &ctx,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

        loop {
            let done = state.total_requests.load(Ordering::SeqCst) >= 1
                && state.inflight_requests.load(Ordering::SeqCst) == 0
                && ctx.new_market_inflight_keys.is_empty();

            if done {
                break;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for slug fallback fetch to complete"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let condition_ids = state.seen_condition_ids.lock();
        let slugs = state.seen_slugs.lock();
        assert_eq!(condition_ids.len(), 1);
        assert_eq!(slugs.len(), 1);
        assert_eq!(condition_ids[0], None);
        assert_eq!(slugs[0].as_deref(), Some("btc-updown-5m-slug-fallback"));
    }

    #[rstest]
    fn new_market_dedupe_key_prefers_condition_then_market_then_slug() {
        let MarketWsMessage::NewMarket(mut nm) =
            make_new_market_with_condition("btc-updown-5m-window-a", "0xcond123", true)
        else {
            panic!("expected new_market message");
        };

        assert_eq!(new_market_dedupe_key(&nm), "cond:0xcond123");

        nm.condition_id.clear();
        nm.market = Ustr::from("0xmarket456");
        assert_eq!(new_market_dedupe_key(&nm), "market:0xmarket456");

        nm.market = Ustr::from("");
        nm.slug = "btc-updown-5m-window-b".to_string();
        assert_eq!(new_market_dedupe_key(&nm), "slug:btc-updown-5m-window-b");
    }
}
