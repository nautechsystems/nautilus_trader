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

use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use ahash::AHashMap;
use futures_util::stream::{self, StreamExt};
use nautilus_common::messages::DataEvent;
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_live::task::TaskSpawner;
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use serde::{Deserialize, de::IgnoredAny};
use ustr::Ustr;

use super::{
    PolymarketDataClient,
    instruments::{InstrumentUpdateState, cache_instrument_unchecked, definition_superseded},
};
use crate::{
    book::integrity::BookIntegrity,
    filters::market_closed,
    http::{clob::PolymarketClobPublicClient, parse::rebuild_instrument_with_tick_size},
    providers::extract_condition_id,
    resolve::ResolveContext,
    websocket::parse::parse_timestamp_ms,
};

const TICK_RECOVERY_GRACE: DurationNanos = DurationNanos::from_mins(10);
const TICK_RECOVERY_CONCURRENCY: usize = 8;

#[derive(Debug)]
pub(super) struct TickDisagreement {
    proposed: Decimal,
    next_check: UnixNanos,
    // A canceled request releases its ticket. A WS event or a new proposal
    // removes the entry so that a late HTTP response cannot change the grid.
    request: Weak<()>,
}

#[derive(Debug)]
pub(super) struct TickCheck {
    id: InstrumentId,
    token: Ustr,
    proposed: Decimal,
    ticket: Arc<()>,
}

#[derive(Deserialize)]
struct GammaTick {
    #[serde(rename = "orderPriceMinTickSize")]
    tick: Option<IgnoredAny>,
}

#[derive(Clone)]
pub(super) struct TickRecovery {
    pub(super) clob: PolymarketClobPublicClient,
    pub(super) ctx: ResolveContext,
    pub(super) state: Arc<Mutex<InstrumentUpdateState>>,
    pub(super) tasks: TaskSpawner,
    pub(super) book_timeout: Duration,
}

impl PolymarketDataClient {
    pub(super) fn tick_recovery(&self) -> anyhow::Result<TickRecovery> {
        Ok(TickRecovery {
            clob: self.clob_public_client.clone(),
            ctx: self.resolution_context(),
            state: self.instrument_update_state.clone(),
            tasks: self.tasks.spawner()?,
            book_timeout: Duration::from_secs(self.config.book_snapshot_timeout_secs),
        })
    }
}

impl TickRecovery {
    pub(super) fn observe_batch<'a>(
        &self,
        snapshot: &AHashMap<InstrumentId, InstrumentAny>,
        instruments: impl IntoIterator<Item = &'a InstrumentAny>,
    ) -> Vec<TickCheck> {
        let observations = Self::observations(instruments);
        self.observe_locked(snapshot, observations, &mut self.state.lock())
    }

    pub(super) fn observations<'a>(
        instruments: impl IntoIterator<Item = &'a InstrumentAny>,
    ) -> Vec<(&'a InstrumentAny, bool)> {
        let mut latest = AHashMap::new();

        for gamma in instruments {
            let reported = gamma
                .info()
                .and_then(|info| info.get_str("gamma_market"))
                .and_then(|raw| serde_json::from_str::<GammaTick>(raw).ok())
                .is_some_and(|raw| raw.tick.is_some());

            // An omitted tick on an open row cannot contradict a reported tick or closure
            let priority = (
                reported || market_closed(gamma) == Some(true),
                gamma.ts_init(),
            );

            let current = latest
                .entry(gamma.raw_symbol().inner())
                .or_insert((priority, gamma, reported));
            if priority >= current.0 {
                *current = (priority, gamma, reported);
            }
        }

        latest
            .into_values()
            .map(|(_, gamma, reported)| (gamma, reported))
            .collect()
    }

    pub(super) fn observe_locked<'a>(
        &self,
        snapshot: &AHashMap<InstrumentId, InstrumentAny>,
        observations: impl IntoIterator<Item = (&'a InstrumentAny, bool)>,
        state: &mut InstrumentUpdateState,
    ) -> Vec<TickCheck> {
        if state.retired || self.ctx.cancellation_token.is_cancelled() {
            return Vec::new();
        }

        let cache = self.ctx.instruments.load();
        let terminal = self.ctx.subscriptions.lock_closed_conditions();
        observations
            .into_iter()
            .filter_map(|(gamma, reported)| {
                let id = gamma.id();
                if extract_condition_id(&id).is_ok_and(|id| terminal.contains(&id)) {
                    return None;
                }

                // A superseded row cannot start a check, but its tick still contradicts a
                // pending proposal, so it invalidates the lookup rather than letting it apply.
                if definition_superseded(snapshot, &cache, id) {
                    let token = gamma.raw_symbol().inner();
                    let proposed = gamma.price_increment().as_decimal();

                    if reported
                        && state
                            .disagreements
                            .get(&token)
                            .is_some_and(|pending| pending.proposed != proposed)
                    {
                        state.disagreements.remove(&token);
                    }

                    return None;
                }

                self.begin_check(gamma, cache.get(&id), reported, state)
            })
            .collect()
    }

    pub(super) fn schedule(&self, checks: Vec<TickCheck>) {
        if checks.is_empty() {
            return;
        }

        let recovery = self.clone();

        let result = self.tasks.spawn(async move {
            stream::iter(checks)
                .for_each_concurrent(TICK_RECOVERY_CONCURRENCY, |check| recovery.check(check))
                .await;
        });

        if let Err(e) = result {
            log::debug!("Skipping Polymarket tick checks after shutdown began: {e}");
        }
    }

    fn begin_check(
        &self,
        gamma: &InstrumentAny,
        cached: Option<&InstrumentAny>,
        reported: bool,
        state: &mut InstrumentUpdateState,
    ) -> Option<TickCheck> {
        let token = gamma.raw_symbol().inner();
        let id = gamma.id();

        let Some(cached) = cached else {
            state.disagreements.remove(&token);
            return None;
        };

        if market_closed(cached) == Some(true) || market_closed(gamma) == Some(true) {
            state.disagreements.remove(&token);
            return None;
        }

        if !reported {
            return None;
        }

        if cached.price_increment() == gamma.price_increment() {
            state.disagreements.remove(&token);
            return None;
        }

        let proposed = gamma.price_increment().as_decimal();
        let now = self.ctx.clock.get_time_ns();
        let next_check = now.saturating_add(TICK_RECOVERY_GRACE);

        let fresh = || TickDisagreement {
            proposed,
            next_check,
            request: Weak::new(),
        };

        let pending = state.disagreements.entry(token).or_insert_with(fresh);
        if pending.proposed != proposed {
            *pending = fresh();
        }

        if now < pending.next_check || pending.request.upgrade().is_some() {
            return None;
        }

        let ticket = Arc::new(());
        pending.request = Arc::downgrade(&ticket);
        Some(TickCheck {
            id,
            token,
            proposed,
            ticket,
        })
    }

    pub(super) async fn check(&self, check: TickCheck) {
        let TickCheck {
            id,
            token,
            proposed,
            ticket,
        } = check;
        let request = Arc::downgrade(&ticket);

        if self
            .advance_check(&mut self.state.lock(), token, &request)
            .is_none()
        {
            return;
        }

        let result = self.clob.get_book_tick(token.as_str()).await;
        let mut state = self.state.lock();

        let Some(now) = self.advance_check(&mut state, token, &request) else {
            return;
        };

        let ts_event = match result {
            Ok(reply) if reply.tick_size == proposed => {
                match parse_timestamp_ms(&reply.timestamp) {
                    Ok(timestamp) => timestamp,
                    Err(e) => {
                        log::warn!("Invalid CLOB book timestamp for {id}: {e}");
                        return;
                    }
                }
            }
            Ok(_) => return,
            Err(e) => {
                log::warn!("Could not recover tick size for {id}: {e}");
                return;
            }
        };

        if state.is_stale_tick(&token, ts_event)
            || self
                .ctx
                .subscriptions
                .last_snapshot_ticks
                .get(&id)
                .is_some_and(|last| last.is_stale(ts_event))
        {
            return;
        }

        let _owners = self.ctx.apply_mutex.lock();
        let terminal = self.ctx.subscriptions.lock_closed_conditions();
        let current = self.ctx.instruments.load();

        let Some(cached) = current.get(&id) else {
            return;
        };

        if market_closed(cached) == Some(true)
            || extract_condition_id(&id).is_ok_and(|c| {
                terminal.contains(&c) || self.ctx.pending_resolutions.contains_key(&c)
            })
        {
            return;
        }

        let rebuilt =
            match rebuild_instrument_with_tick_size(cached, &proposed.to_string(), ts_event, now) {
                Ok(instrument) => instrument,
                Err(e) => {
                    log::warn!("Failed to recover tick size for {id}: {e}");
                    return;
                }
            };

        let integrity = self.ctx.subscriptions.book_integrity.lock();
        state.record_recovered_tick(token, ts_event);
        cache_instrument_unchecked(
            &self.ctx.instruments,
            &self.ctx.subscriptions.token_meta,
            &rebuilt,
        );

        if let Err(e) = self.ctx.data_sender.send(DataEvent::Data(rebuilt.into())) {
            log::warn!("Failed to publish recovered instrument {id}: {e}");
        }

        let mut expected = BookIntegrity::expect_confirmed_tick(proposed, ts_event);
        if let Some(previous) = integrity.get(&id) {
            expected.preserve_publication(previous);
        }

        self.ctx.subscriptions.reset_tick_book(
            id,
            token.as_str(),
            expected,
            self.book_timeout,
            &self.tasks,
            integrity,
        );
    }

    fn advance_check(
        &self,
        state: &mut InstrumentUpdateState,
        token: Ustr,
        request: &Weak<()>,
    ) -> Option<UnixNanos> {
        if state.retired || self.ctx.cancellation_token.is_cancelled() {
            return None;
        }

        let pending = state.disagreements.get_mut(&token)?;
        if !pending.request.ptr_eq(request) {
            return None;
        }

        let now = self.ctx.clock.get_time_ns();
        pending.next_check = now.saturating_add(TICK_RECOVERY_GRACE);
        Some(now)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Duration as StdDuration},
    };

    use axum::{Router, extract::RawQuery, response::Json, routing::get};
    use nautilus_common::{
        clients::DataClient,
        messages::{
            DataEvent, DataResponse,
            data::{RequestInstrument, RequestInstruments},
        },
    };
    use nautilus_core::{DurationNanos, UUID4, UnixNanos, time::AtomicTime};
    use nautilus_model::{
        data::Data as NautilusData,
        instruments::Instrument,
        types::{Price, Quantity},
    };
    use nautilus_testkit::events::collect_data_events_until_response;
    use rstest::rstest;
    use serde_json::{Value, from_value};
    use ustr::Ustr;

    use super::super::{
        SubscriptionKind,
        dispatch::{handle_market_message, handle_ws_message},
        instruments::{apply_live_instrument, cache_instrument_unchecked},
        test_fixtures::*,
    };
    use crate::{
        common::enums::PolymarketOrderSide,
        http::{
            clob::PolymarketClobPublicClient, gamma::parse_markets_with_transient,
            parse::rebuild_instrument_with_tick_size,
        },
        websocket::{
            handler::{CycleMarketOutcome, HandlerCommand},
            messages::{MarketWsMessage, PolymarketWsMessage},
            parse::parse_timestamp_ms,
            pool::PolymarketMarketPoolHandle,
        },
    };

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_missing_tick_preserves_pending_proposal_and_current_metadata() {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(serde_json::json!({"tick_size": "0.01", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
            }),
        );

        let dates = ["2099-01-01T00:00:00Z", "2099-02-01T00:00:00Z"];

        let markets = [
            (Some(0.001), dates[0]),
            (Some(0.01), dates[0]),
            (None, dates[0]),
            (Some(0.01), dates[1]),
        ]
        .map(|(tick, expiry)| {
            let mut market = gamma_market_recheck_fixture_value();
            market["orderPriceMinTickSize"] = serde_json::json!(tick);
            market["endDate"] = serde_json::json!(expiry);
            market
        });

        let (client, mut rx) = gamma_recovery_market_client(markets, router).await;
        let id = fixture_yes_instrument_id();
        let fine = Price::from("0.001");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);

        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);

        let request_id = request_fixture_instrument(&client, id);
        let events =
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;

        let [
            DataEvent::Data(NautilusData::Instrument(refreshed)),
            DataEvent::Data(NautilusData::Instrument(recovered)),
            DataEvent::Response(DataResponse::Instrument(response)),
        ] = events.as_slice()
        else {
            panic!("expected metadata, recovered tick, and response");
        };

        let expiry = UnixNanos::from(4_073_587_200_000_000_000);
        assert_eq!(refreshed.expiration_ns(), Some(expiry));
        assert_eq!(refreshed.price_increment(), fine);
        assert_eq!(recovered.expiration_ns(), Some(expiry));
        assert_eq!(recovered.price_increment(), Price::from("0.01"));
        assert_eq!(recovered.ts_init(), client.clock.get_time_ns());
        assert!(response.data.same_definition(recovered));
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_bulk_records_agreement_before_waiting_for_other_tokens() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let release_yes = Arc::new(tokio::sync::Notify::new());
        let release_no = Arc::new(tokio::sync::Notify::new());

        let router = {
            let release_yes = release_yes.clone();
            let release_no = release_no.clone();
            Router::new().route(
                "/book",
                get(move |RawQuery(query): RawQuery| {
                    let token = query_param(query, "token_id").unwrap();
                    let yes = token == TEST_TOKEN_ID_YES;
                    let release = if yes {
                        release_yes.clone()
                    } else {
                        release_no.clone()
                    };

                    started_tx.send(token).unwrap();

                    async move {
                        release.notified().await;

                        let tick = if yes { "0.001" } else { "0.01" };
                        Json(serde_json::json!({"tick_size": tick, "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }),
            )
        };

        let (client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.01, 0.001, 0.01, 0.001], router).await;
        let yes = fixture_yes_instrument_id();
        let no = fixture_no_instrument_id();
        for id in [yes, no, no, yes] {
            let request_id = request_fixture_instrument(&client, id);
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;
        }

        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        let no_request = request_fixture_instrument(&client, no);
        let started = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .unwrap();
        assert_eq!(started.as_deref(), Some(TEST_TOKEN_ID_NO));

        let bulk = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client.client_id),
                None,
                bulk,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let events =
            collect_data_events_until_response(&mut rx, bulk, StdDuration::from_secs(3)).await;

        let Some(DataEvent::Response(DataResponse::Instruments(response))) = events.last() else {
            panic!("expected bulk response before CLOB reply");
        };

        assert_eq!(response.data.len(), 2);
        let started = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .unwrap();
        assert_eq!(started.as_deref(), Some(TEST_TOKEN_ID_YES));

        release_no.notify_one();
        let events =
            collect_data_events_until_response(&mut rx, no_request, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response");
        };

        assert_eq!(response.data.price_increment(), Price::from("0.001"));
        assert_eq!(
            client.instruments.load()[&no].price_increment(),
            Price::from("0.001")
        );
        assert_eq!(
            client.instruments.load()[&yes].price_increment(),
            Price::from("0.01")
        );
        release_yes.notify_one();
    }

    #[rstest]
    #[case::retire(None)]
    #[case::corrected(Some(("0.001", "1")))]
    #[case::invalid_size(Some(("0.001", "bad size")))]
    #[case::same_tick(Some(("0.01", "1")))]
    #[tokio::test]
    async fn gamma_recovery_retires_pending_disagreement(#[case] snapshot: Option<(&str, &str)>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let router = Router::new().route(
            "/book",
            get(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(serde_json::json!({"tick_size": "0.001", "timestamp": "1699999999999"}))
                }
            }),
        );
        let (client, mut rx) = gamma_recovery_client(&[0.01, 0.001, 0.001], router).await;
        let id = fixture_yes_instrument_id();
        let token = Ustr::from(TEST_TOKEN_ID_YES);
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert!(
            client
                .instrument_update_state
                .lock()
                .disagreements
                .contains_key(&token)
        );

        if let Some((tick, size)) = snapshot {
            let MarketWsMessage::Book(mut book) =
                make_snapshot(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, &[("0.5", size)])
            else {
                unreachable!()
            };

            book.tick_size = Some(tick.to_string());
            client.subscriptions.active_trade_subs.insert(id);
            handle_market_message(MarketWsMessage::Book(book), &make_client_ws_ctx(&client));
        } else {
            client.subscriptions.retire_instrument(id).await;
        }

        let same_tick = snapshot == Some(("0.01", "1"));
        if same_tick {
            client
                .clock
                .increment_time(DurationNanos::from_secs(601))
                .unwrap();
            assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
            assert!(
                !client
                    .instrument_update_state
                    .lock()
                    .contains_live_tick(&token)
            );
        }

        assert_eq!(hits.load(Ordering::SeqCst), usize::from(same_tick));
        assert_eq!(
            client
                .instrument_update_state
                .lock()
                .disagreements
                .contains_key(&token),
            same_tick || snapshot == Some(("0.001", "bad size"))
        );
        assert_eq!(
            client.instruments.get_cloned(&id).is_some(),
            snapshot.is_some()
        );
    }

    #[rstest]
    #[case::before_subscription(serde_json::json!("0.001"), true)]
    #[case::missed_after_previous_ws(serde_json::json!("0.01"), false)]
    #[case::malformed_clob_response(Value::Null, false)]
    #[tokio::test]
    async fn gamma_recovery_checks_persistent_disagreement(
        #[case] first_clob_tick: Value,
        #[case] confirmed: bool,
    ) {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();

        let router = Router::new().route(
            "/book",
            get(move |RawQuery(query): RawQuery| {
                assert_eq!(
                    query_param(query, "token_id").as_deref(),
                    Some(TEST_TOKEN_ID_YES)
                );

                let tick = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    first_clob_tick.clone()
                } else {
                    serde_json::json!("0.001")
                };

                async move { Json(serde_json::json!({"tick_size": tick, "timestamp": RECOVERY_BOOK_TIMESTAMP})) }
            }),
        );

        let (client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.001, 0.001, 0.001, 0.001], router).await;
        let clock = client.clock;
        let coarse = Price::from("0.01");
        let fine = Price::from("0.001");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);

        if !confirmed {
            let mut ctx = make_client_ws_ctx(&client);
            ctx.compute_effective_deltas = true;
            handle_market_message(
                make_tick_change(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, "0.001", "0.01"),
                &ctx,
            );
            ctx.subscriptions
                .active_delta_subs
                .insert(fixture_yes_instrument_id());
            handle_market_message(
                make_snapshot(
                    TEST_CONDITION_ID,
                    TEST_TOKEN_ID_YES,
                    &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
                ),
                &ctx,
            );
            assert!(
                ctx.subscriptions
                    .order_books
                    .contains_key(&fixture_yes_instrument_id())
            );
        }

        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        clock.increment_time(DurationNanos::from_secs(599)).unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        clock.increment_time(DurationNanos::from_secs(2)).unwrap();

        let expected = if confirmed { fine } else { coarse };
        assert_eq!(request_fixture_tick(&client, &mut rx).await, expected);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        clock.increment_time(DurationNanos::from_secs(599)).unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, expected);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        clock.increment_time(DurationNanos::from_secs(2)).unwrap();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, fine);
        assert_eq!(hits.load(Ordering::SeqCst), if confirmed { 1 } else { 2 });

        if !confirmed {
            assert!(
                !client
                    .subscriptions
                    .order_books
                    .contains_key(&fixture_yes_instrument_id())
            );
            assert!(
                client
                    .subscriptions
                    .book_sync
                    .book_gated(fixture_yes_instrument_id())
            );
        }
    }

    #[rstest]
    #[case::active_book(true)]
    #[case::late_book(false)]
    #[tokio::test]
    async fn gamma_recovery_preserves_grid_across_buffered_ticks_and_reconnect(
        #[case] active_book: bool,
    ) {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(
                    serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}),
                )
            }),
        );

        let (client, mut rx) = gamma_recovery_client(&[0.01, 0.001, 0.001], router).await;
        let clock = client.clock;
        let id = fixture_yes_instrument_id();
        let mut ctx = make_client_ws_ctx(&client);
        ctx.compute_effective_deltas = true;
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );

        let snapshot_at = |timestamp: UnixNanos| {
            let MarketWsMessage::Book(mut snapshot) = make_snapshot(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                &[("0.50", "10"), ("0.54", "5"), ("0.56", "8"), ("0.59", "12")],
            ) else {
                panic!("expected snapshot");
            };

            snapshot.timestamp = (timestamp.as_u64() / 1_000_000).to_string();
            MarketWsMessage::Book(snapshot)
        };

        let buffered = snapshot_at(clock.get_time_ns());
        ctx.subscriptions.active_quote_subs.insert(id);
        if active_book {
            ctx.subscriptions.active_delta_subs.insert(id);
            handle_market_message(snapshot_at(clock.get_time_ns()), &ctx);
            assert!(ctx.subscriptions.order_books.contains_key(&id));
        }

        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );

        // Own the recovery episode so the test controls when the replacement snapshot arrives
        let claim_recovery = || {
            ctx.subscriptions
                .book_sync
                .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, id)
                .expect("pre-claim recovery");
        };

        if active_book {
            claim_recovery();
        }

        clock.increment_time(DurationNanos::from_secs(601)).unwrap();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        assert!(!ctx.subscriptions.order_books.contains_key(&id));

        if active_book {
            assert!(ctx.subscriptions.book_sync.book_gated(id));
        } else {
            assert!(ctx.subscriptions.add_delta_subscription_intent(id, false));
            assert_eq!(
                ctx.subscriptions
                    .unsubscribe(id, SubscriptionKind::Deltas)
                    .as_deref(),
                Some(TEST_TOKEN_ID_YES),
            );
            assert!(ctx.subscriptions.add_delta_subscription_intent(id, false));
            claim_recovery();
        }

        handle_market_message(
            make_tick_change_at(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                "0.001",
                "0.01",
                "1800000000500",
            ),
            &ctx,
        );
        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.001")
        );

        handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);
        handle_market_message(buffered, &ctx);
        assert!(!ctx.subscriptions.order_books.contains_key(&id));
        assert!(ctx.subscriptions.book_sync.book_gated(id));

        if !active_book {
            dispatch_nex(
                &ctx,
                &serde_json::json!({
                    "event_type": "price_change",
                    "market": TEST_CONDITION_ID,
                    "timestamp": "1800000001600",
                    "price_changes": [nex_change(TEST_TOKEN_ID_YES, "0.50", "27", "BUY", 42)],
                }),
            );

            let MarketWsMessage::Book(mut before_confirmation) =
                snapshot_at(parse_timestamp_ms("1800000000999").unwrap())
            else {
                panic!("expected snapshot");
            };

            before_confirmation.tick_size = Some("0.001".to_string());
            handle_market_message(MarketWsMessage::Book(before_confirmation), &ctx);
            assert!(!ctx.subscriptions.order_books.contains_key(&id));
            assert!(ctx.subscriptions.book_sync.book_gated(id));
        }

        let venue_snapshot_time = parse_timestamp_ms("1800000001500").unwrap();

        let MarketWsMessage::Book(mut old_grid) = snapshot_at(venue_snapshot_time) else {
            panic!("expected snapshot");
        };

        old_grid.tick_size = Some("0.01".to_owned());
        handle_market_message(MarketWsMessage::Book(old_grid), &ctx);
        assert!(!ctx.subscriptions.order_books.contains_key(&id));
        assert!(ctx.subscriptions.book_sync.book_gated(id));

        assert!(venue_snapshot_time < clock.get_time_ns());
        handle_market_message(snapshot_at(venue_snapshot_time), &ctx);
        assert!(ctx.subscriptions.order_books.contains_key(&id));
        assert!(!ctx.subscriptions.book_sync.book_gated(id));

        handle_market_message(
            make_tick_change_at(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                "0.001",
                "0.01",
                "1800000002000",
            ),
            &ctx,
        );
        assert_eq!(
            ctx.instruments.load()[&id].price_increment(),
            Price::from("0.01")
        );
        assert!(!ctx.subscriptions.order_books.contains_key(&id));
        assert!(ctx.subscriptions.book_sync.book_gated(id));
    }

    #[rstest]
    #[case::snapshot(true, None, false)]
    #[case::delta(false, None, false)]
    #[case::reconnect_off_grid(true, Some(RECOVERY_BOOK_TIMESTAMP), false)]
    #[case::reconnect_on_grid(false, Some(RECOVERY_BOOK_TIMESTAMP), false)]
    #[case::reconnect_newer_replay(true, Some("1800000001002"), false)]
    #[case::reconnect_after_newer_delta(true, Some("1800000001002"), true)]
    #[tokio::test]
    async fn gamma_recovery_rejects_off_grid_frame_at_reseed_timestamp(
        #[case] snapshot: bool,
        #[case] reconnect_replay: Option<&str>,
        #[case] newer_delta: bool,
    ) {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(serde_json::json!({"tick_size": "0.01", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
            }),
        );

        let (client, mut rx) = gamma_recovery_client(&[0.001, 0.01, 0.01], router).await;
        let id = fixture_yes_instrument_id();
        let mut ctx = make_client_ws_ctx(&client);
        ctx.compute_effective_deltas = true;
        ctx.book_snapshot_timeout = Duration::ZERO;
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );
        ctx.subscriptions.active_delta_subs.insert(id);

        let snapshot_at = |bid, timestamp: &str| {
            let MarketWsMessage::Book(mut book) = make_snapshot(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                &[(bid, "10"), ("0.56", "8")],
            ) else {
                panic!("expected snapshot");
            };

            book.timestamp = timestamp.to_string();
            MarketWsMessage::Book(book)
        };

        let change_at = |price, timestamp: &str| {
            let MarketWsMessage::PriceChange(mut change) =
                make_price_change(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, price, "12")
            else {
                panic!("expected price change");
            };

            change.timestamp = timestamp.to_string();
            let level = &mut change.price_changes[0];
            if price == "0.995" {
                level.side = PolymarketOrderSide::Sell;
                level.best_bid = Some("0.50".to_string());
                level.best_ask = Some(price.to_string());
            } else {
                level.best_bid = Some(price.to_string());
                level.best_ask = Some("0.56".to_string());
            }

            MarketWsMessage::PriceChange(change)
        };

        handle_market_message(snapshot_at("0.50", RECOVERY_BOOK_TIMESTAMP), &ctx);
        let seeded = ctx.subscriptions.order_books.get(&id).unwrap().clone();
        assert_eq!(seeded.best_bid_price(), Some(Price::from("0.50")));
        assert!(!ctx.subscriptions.book_sync.book_gated(id));
        assert!(matches!(
            rx.try_recv(),
            Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
        ));

        if let Some(replay_time) = reconnect_replay {
            let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
            ctx.subscriptions.ws_client =
                PolymarketMarketPoolHandle::test_single_shard(ws_tx, &[TEST_TOKEN_ID_YES]);
            handle_market_message(snapshot_at("0.50", "1800000001001"), &ctx);
            assert!(rx.try_recv().is_err());

            if newer_delta {
                handle_market_message(change_at("0.51", "1800000001001"), &ctx);
                assert!(matches!(
                    rx.try_recv(),
                    Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
                ));
            }

            handle_ws_message(PolymarketWsMessage::Reconnected { shard_id: None }, &ctx);
            assert!(!ctx.subscriptions.order_books.contains_key(&id));

            let replay_bid = if snapshot { "0.505" } else { "0.50" };
            handle_market_message(snapshot_at(replay_bid, replay_time), &ctx);
            assert!(rx.try_recv().is_err());
            assert!(!ctx.subscriptions.order_books.contains_key(&id));
            assert!(ctx.subscriptions.book_sync.book_gated(id));
            let command = tokio::time::timeout(StdDuration::from_secs(3), ws_rx.recv())
                .await
                .expect("stale replay must request recovery without a snapshot timeout")
                .unwrap();

            let HandlerCommand::CycleMarketSubscription {
                asset_ids,
                gate,
                responder,
                ..
            } = command
            else {
                panic!("expected a replacement subscription");
            };

            assert_eq!(asset_ids, vec![TEST_TOKEN_ID_YES.to_string()]);
            gate.open();
            responder.send(CycleMarketOutcome::Completed).unwrap();
            handle_market_message(snapshot_at("0.50", "1800000001003"), &ctx);
            assert!(matches!(
                rx.try_recv(),
                Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
            ));
            assert!(!ctx.subscriptions.book_sync.book_gated(id));
            return;
        }

        ctx.subscriptions.active_quote_subs.insert(id);

        let stale = if snapshot {
            snapshot_at("0.505", RECOVERY_BOOK_TIMESTAMP)
        } else {
            change_at("0.995", RECOVERY_BOOK_TIMESTAMP)
        };

        handle_market_message(stale, &ctx);
        assert_eq!(
            ctx.subscriptions
                .order_books
                .get(&id)
                .unwrap()
                .best_bid_price(),
            Some(Price::from("0.50"))
        );
        assert!(!ctx.subscriptions.book_sync.book_gated(id));
        assert!(rx.try_recv().is_err());

        for (price, timestamp) in [("0.51", RECOVERY_BOOK_TIMESTAMP), ("0.52", "1800000001001")] {
            handle_market_message(change_at(price, timestamp), &ctx);
            assert_eq!(
                ctx.subscriptions
                    .order_books
                    .get(&id)
                    .unwrap()
                    .best_bid_price(),
                Some(Price::from(price))
            );
            assert!(matches!(
                rx.try_recv(),
                Ok(DataEvent::Data(NautilusData::BookDeltas(_)))
            ));

            let DataEvent::Data(NautilusData::Quote(quote)) = rx.try_recv().unwrap() else {
                panic!("expected quote on the recovered grid");
            };

            assert_eq!(quote.instrument_id, id);
            assert_eq!(quote.bid_price, Price::from(price));
            assert_eq!(quote.ask_price, Price::from("0.56"));
            assert_eq!(quote.bid_size, Quantity::from("12"));
            assert_eq!(quote.ask_size, Quantity::zero(6));
            assert_eq!(quote.ts_event, parse_timestamp_ms(timestamp).unwrap());
            assert_eq!(quote.ts_init, client.clock.get_time_ns());
        }
    }

    #[rstest]
    #[case::websocket_duplicate(true)]
    #[case::gamma_agreement(false)]
    #[tokio::test]
    async fn gamma_recovery_discards_invalidated_lookup(#[case] websocket: bool) {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let hits = Arc::new(AtomicUsize::new(0));

        let router = {
            let started = started.clone();
            let release = release.clone();
            let hits = hits.clone();
            Router::new().route(
                "/book",
                get(move || {
                    let release = release.clone();
                    let first = hits.fetch_add(1, Ordering::SeqCst) == 0;
                    started.notify_one();

                    async move {
                        if first {
                            release.notified().await;
                        }

                        Json(serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }),
            )
        };

        let overlap_tick = if websocket { 0.001 } else { 0.01 };
        let (client, mut rx) =
            gamma_recovery_client(&[0.01, 0.001, 0.001, overlap_tick, 0.001, 0.001], router).await;
        let clock = client.clock;
        let coarse = Price::from("0.01");
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        clock.increment_time(DurationNanos::from_secs(601)).unwrap();
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                fixture_yes_instrument_id(),
                None,
                None,
                Some(client.client_id),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        tokio::select! {
            () = started.notified() => {}
            _ = collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3)) => panic!("overdue request returned without checking the CLOB"),
        }
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        if websocket {
            let ctx = make_client_ws_ctx(&client);
            handle_market_message(
                make_tick_change(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, "0.01", "0.01"),
                &ctx,
            );
        }

        release.notify_one();
        let events =
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response")
        };

        assert_eq!(response.data.price_increment(), coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        clock.increment_time(DurationNanos::from_secs(601)).unwrap();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_superseded_response_invalidates_lookup() {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let router = {
            let started = started.clone();
            let release = release.clone();
            Router::new().route(
                "/book",
                get(move || {
                    let release = release.clone();
                    started.notify_one();

                    async move {
                        release.notified().await;
                        Json(serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}))
                    }
                }),
            )
        };

        let (client, mut rx) = gamma_recovery_client(&[0.01, 0.001, 0.001], router).await;
        let coarse = Price::from("0.01");
        let id = fixture_yes_instrument_id();
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        assert_eq!(request_fixture_tick(&client, &mut rx).await, coarse);
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();
        let request_id = request_fixture_instrument(&client, id);
        started.notified().await;

        // A response fetched before another refresh changed the metadata reports the cached tick
        let snapshot = client.instruments.load().as_ref().clone();
        let gamma = gamma_market_recheck_fixture_value();
        let mut refreshed = gamma.clone();
        refreshed["question"] = serde_json::json!("Refreshed question");
        let refreshed =
            parse_markets_with_transient(&[from_value(refreshed).unwrap()], UnixNanos::default()).0;
        super::super::instruments::cache_instruments_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &refreshed,
        );
        let overlapping =
            parse_markets_with_transient(&[from_value(gamma).unwrap()], UnixNanos::default()).0;
        let recovery = client.tick_recovery().unwrap();
        assert!(recovery.observe_batch(&snapshot, &overlapping).is_empty());

        release.notify_one();
        let events =
            collect_data_events_until_response(&mut rx, request_id, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response")
        };

        assert_eq!(response.data.price_increment(), coarse);
        assert_eq!(client.instruments.load()[&id].price_increment(), coarse);
    }

    #[rstest]
    #[tokio::test]
    async fn gamma_recovery_keeps_fresh_metadata_after_confirmation_publishes_first() {
        let router = Router::new().route(
            "/book",
            get(|| async {
                Json(
                    serde_json::json!({"tick_size": "0.001", "timestamp": RECOVERY_BOOK_TIMESTAMP}),
                )
            }),
        );

        let market = |tick: f64| {
            let mut market = gamma_market_recheck_fixture_value();
            market["orderPriceMinTickSize"] = serde_json::json!(tick);
            market
        };

        let mut refreshed = market(0.001);
        refreshed["question"] = serde_json::json!("Refreshed question");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::ok(serde_json::json!([market(0.01)])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market(0.001)])),
                ScriptedAutoLoadReply::gated(serde_json::json!([refreshed]), gate.clone()),
                ScriptedAutoLoadReply::ok(serde_json::json!([market(0.001)])),
            ],
            vec![],
        );

        let queries = state.queries.clone();
        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut rx) = create_test_client(addr);
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from(1_800_000_000_000_000_000),
        )));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let clob_addr = listener.local_addr().unwrap();
        client.clob_public_client =
            PolymarketClobPublicClient::new(Some(format!("http://{clob_addr}")), 2).unwrap();

        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let id = fixture_yes_instrument_id();
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );
        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.01")
        );
        client
            .clock
            .increment_time(DurationNanos::from_secs(601))
            .unwrap();

        // This fetch starts first but returns after the overdue check publishes
        let fresh_request = request_fixture_instrument(&client, id);

        while queries.lock().len() < 3 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            request_fixture_tick(&client, &mut rx).await,
            Price::from("0.001")
        );

        gate.add_permits(1);
        let events =
            collect_data_events_until_response(&mut rx, fresh_request, StdDuration::from_secs(3))
                .await;

        let Some(DataEvent::Response(DataResponse::Instrument(response))) = events.last() else {
            panic!("expected instrument response")
        };

        let cached = client.instruments.load()[&id].clone();
        assert_eq!(response.data.price_increment(), Price::from("0.001"));
        assert_eq!(cached.price_increment(), Price::from("0.001"));
        assert!(
            cached.info().unwrap()["gamma_market"]
                .as_str()
                .unwrap()
                .contains("Refreshed question")
        );
    }

    #[rstest]
    fn reset_client_clears_live_tick_state() {
        let mut client = make_local_test_client();
        let token_id = Ustr::from("0xTOKEN_RESET_TICK");
        client.instrument_update_state.lock().record_live_tick(
            token_id,
            "0.005".parse().expect("tick size"),
            UnixNanos::from(1_700_000_001_000_000_000),
        );

        client.reset_client();

        let update_state = client.instrument_update_state.lock();
        assert!(!update_state.contains_live_tick(&token_id));
    }

    #[rstest]
    #[case::gamma_then_websocket(false)]
    #[case::websocket_then_gamma(true)]
    fn live_tick_wins_both_gamma_websocket_arrival_orders(#[case] websocket_first: bool) {
        let asset_id = "0xTOKEN_ORDERING";
        let market = "0xMARKET";
        let (ctx, mut data_rx) = make_ws_ctx();
        let gamma_instrument =
            seed_instrument(&ctx, asset_id, Price::from("0.01"), Quantity::from("0.01"));

        let apply_gamma = || {
            apply_live_instrument(
                &ctx.subscriptions.closed_condition_ids,
                &ctx.instrument_update_state.lock(),
                &ctx.instruments,
                &ctx.subscriptions.token_meta,
                true,
                &gamma_instrument,
                |instrument| {
                    ctx.data_sender
                        .send(DataEvent::Data(instrument.unwrap().clone().into()))
                        .expect("data event receiver");
                },
            )
        };

        if websocket_first {
            handle_market_message(make_tick_change(market, asset_id, "0.01", "0.005"), &ctx);
            assert!(apply_gamma());
        } else {
            assert!(apply_gamma());
            handle_market_message(make_tick_change(market, asset_id, "0.01", "0.005"), &ctx);
        }

        let effective = ctx
            .instruments
            .get_cloned(&gamma_instrument.id())
            .expect("effective instrument");

        let published = std::iter::from_fn(|| data_rx.try_recv().ok())
            .filter_map(|event| match event {
                DataEvent::Data(NautilusData::Instrument(instrument)) => Some(instrument),
                _ => None,
            })
            .last()
            .expect("published instrument");

        for instrument in [&effective, &published] {
            assert_eq!(instrument.price_precision(), 4);
            assert_eq!(instrument.price_increment(), Price::from("0.005"));
            assert_eq!(instrument.price_increment().precision, 4);
        }
    }

    #[rstest]
    #[case::best_bid_ask(true)]
    #[case::price_change(false)]
    fn quote_waits_for_confirmed_tick_publication(#[case] best_bid_ask: bool) {
        let asset_id_str = "0xTOKEN-GRID";
        let market = "0xMARKET";

        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.drop_quotes_missing_side = false;
        let coarse = seed_instrument(
            &ctx,
            asset_id_str,
            Price::from("0.01"),
            Quantity::from("0.01"),
        );
        let id = coarse.id();
        ctx.subscriptions.active_quote_subs.insert(id);

        let message = if best_bid_ask {
            make_best_bid_ask(market, asset_id_str, "0.5", "")
        } else {
            make_price_change(market, asset_id_str, "0.5", "20")
        };

        let subscriptions = ctx.subscriptions.clone();
        let instruments = ctx.instruments.clone();
        let data_sender = ctx.data_sender.clone();

        // A confirmed CLOB tick updates the cache and publishes under this lock
        let publication = subscriptions.book_integrity.lock();
        std::thread::scope(|scope| {
            let handler = scope.spawn(move || handle_market_message(message, &ctx));
            std::thread::sleep(StdDuration::from_millis(50));
            assert!(
                data_rx.try_recv().is_err(),
                "quote published before the tick"
            );

            let fine = rebuild_instrument_with_tick_size(
                &coarse,
                "0.001",
                UnixNanos::default(),
                UnixNanos::default(),
            )
            .unwrap();
            cache_instrument_unchecked(&instruments, &subscriptions.token_meta, &fine);
            data_sender.send(DataEvent::Data(fine.into())).unwrap();
            drop(publication);
            handler.join().unwrap();
        });

        let Ok(DataEvent::Data(NautilusData::Instrument(updated))) = data_rx.try_recv() else {
            panic!("expected instrument before quote");
        };

        assert_eq!(updated.price_increment(), Price::from("0.001"));
        let quotes = emitted_quotes(&mut data_rx);
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].ask_price, Price::from("0.999"));
    }
}
