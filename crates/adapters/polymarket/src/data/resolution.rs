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

//! WebSocket market-resolution dispatch for the Polymarket data client.

use ahash::AHashSet;
use nautilus_model::instruments::Instrument;
use tokio_util::sync::CancellationToken;

use super::dispatch::WsMessageContext;
use crate::{
    common::{
        consts::{MARKET_VERSION_KEY, SUPPORTED_MARKET_VERSION},
        parse::validate_outcome_ids,
    },
    http::{error::Error as HttpError, gamma::PolymarketGammaHttpClient},
    providers::{extract_condition_id, extract_token_id},
    resolve::{
        PendingResolutionGuard, ResolveApplyResult, StrictResolvedMarket,
        apply_condition_resolution_with_assets, request_resolution_markets, validate_ws_resolution,
    },
    websocket::messages::PolymarketMarketResolved,
};

pub(super) fn handle_market_resolution(resolved: PolymarketMarketResolved, ctx: &WsMessageContext) {
    let Some((pending_guard, requires_gamma)) = claim_market_resolution(&resolved, ctx) else {
        return;
    };

    let condition_id = resolved.market.to_string();
    let winning_asset_id = resolved.winning_asset_id;
    let winning_outcome = resolved.winning_outcome;
    let gamma_client = ctx.gamma_client.clone();
    let resolve_ctx = ctx.resolve_context();
    let tasks = ctx.tasks.clone();
    let asset_ids = resolved.assets_ids;

    let future = async move {
        let _pending_guard = pending_guard;
        let mut evidence = None;

        if requires_gamma {
            let resolution = match verify_market_resolution(
                &gamma_client,
                &resolve_ctx.cancellation_token,
                &condition_id,
                &asset_ids,
                &winning_asset_id,
                &winning_outcome,
            )
            .await
            {
                Ok(resolution) => resolution,
                Err(e) => {
                    log::warn!("Failed to verify market resolution for {condition_id}: {e}");
                    return;
                }
            };

            evidence = Some(resolution);
        }

        let result = apply_condition_resolution_with_assets(
            &resolve_ctx,
            &condition_id,
            &winning_asset_id,
            &winning_outcome,
            &asset_ids,
            evidence
                .as_ref()
                .map_or(SUPPORTED_MARKET_VERSION, |resolved| {
                    resolved.market_version.as_str()
                }),
            evidence.as_ref(),
        )
        .await;

        if let ResolveApplyResult::Applied { emitted_closes } = result
            && emitted_closes > 0
        {
            log::debug!(
                "Applied market_resolved for condition_id={condition_id} winner={winning_asset_id} ({winning_outcome}) instrument_closes={emitted_closes}",
            );
        }
    };

    if let Err(e) = tasks.spawn(future) {
        log::debug!("Skipping Polymarket data task after shutdown began: {e}");
    }
}

async fn verify_market_resolution(
    gamma_client: &PolymarketGammaHttpClient,
    cancellation_token: &CancellationToken,
    condition_id: &str,
    asset_ids: &[String],
    winning_asset_id: &str,
    winning_outcome: &str,
) -> Result<StrictResolvedMarket, HttpError> {
    let condition_ids = [condition_id.to_string()];
    gamma_client
        .retry_manager()
        .invocation(
            "gamma_verify_resolution",
            || async {
                let lookup = request_resolution_markets(gamma_client, &condition_ids, false)
                    .await
                    .map_err(|e| {
                        e.downcast::<HttpError>()
                            .unwrap_or_else(|e| HttpError::transport(e.to_string()))
                    })?;

                lookup
                    .markets
                    .iter()
                    .find(|market| market.condition_id == condition_id)
                    .and_then(|market| {
                        validate_ws_resolution(
                            market,
                            condition_id,
                            asset_ids,
                            winning_asset_id,
                            winning_outcome,
                        )
                    })
                    .ok_or_else(|| {
                        HttpError::transport("Gamma resolution metadata is missing or not final")
                    })
            },
            HttpError::is_retryable,
            |e| HttpError::transport(e.to_string()),
        )
        .cancellation_token(cancellation_token)
        .execute()
        .await
}

fn claim_market_resolution(
    resolved: &PolymarketMarketResolved,
    ctx: &WsMessageContext,
) -> Option<(PendingResolutionGuard, bool)> {
    let condition_id = resolved.market.as_str();
    let distinct_assets: AHashSet<&str> = resolved.assets_ids.iter().map(String::as_str).collect();

    if validate_outcome_ids(&resolved.assets_ids).is_err()
        || resolved.winning_outcome.trim().is_empty()
        || resolved.winning_asset_id.is_empty()
        || !distinct_assets.contains(resolved.winning_asset_id.as_str())
    {
        log::warn!(
            "Ignoring invalid market_resolved for condition_id={condition_id}: winner={} assets={:?}",
            resolved.winning_asset_id,
            resolved.assets_ids,
        );
        return None;
    }

    let _guard = ctx.resolve_watch_apply_mutex.lock();

    let resolution_instrument_ids = {
        ctx.subscriptions
            .active_instrument_status_subs
            .iter()
            .chain(ctx.subscriptions.active_instrument_close_subs.iter())
            .map(|id| *id)
            .filter(|instrument_id| {
                extract_condition_id(instrument_id).is_ok_and(|candidate| candidate == condition_id)
            })
            .collect::<AHashSet<_>>()
    };

    if !ctx.resolve_poll_watchlist.read().contains_key(condition_id)
        && resolution_instrument_ids.is_empty()
    {
        return None;
    }

    let watch_entry = ctx.resolve_poll_watchlist.read().get(condition_id).cloned();
    if watch_entry.as_ref().is_some_and(|entry| {
        entry
            .tracked
            .values()
            .any(|tracked| !distinct_assets.contains(tracked.token_id.as_str()))
    }) {
        log::warn!(
            "Ignoring market_resolved for condition_id={condition_id}: payload assets conflict with known resolution owners"
        );
        return None;
    }

    let watch_matches_asset = watch_entry.as_ref().is_some_and(|entry| {
        entry
            .tracked
            .values()
            .any(|tracked| distinct_assets.contains(tracked.token_id.as_str()))
    });

    let loaded = ctx.instruments.load();
    let intent_matches_asset = resolution_instrument_ids.iter().any(|instrument_id| {
        let token_id = loaded
            .get(instrument_id)
            .map(|instrument| instrument.raw_symbol().as_str().to_string())
            .or_else(|| extract_token_id(instrument_id).ok());
        token_id.is_some_and(|token_id| distinct_assets.contains(token_id.as_str()))
    });

    let owners: AHashSet<_> = resolution_instrument_ids
        .iter()
        .copied()
        .chain(
            watch_entry
                .iter()
                .flat_map(|entry| entry.tracked.values().map(|tracked| tracked.instrument_id)),
        )
        .collect();

    let versions: Vec<_> = owners
        .iter()
        .filter_map(|id| {
            if let Some(instrument) = loaded.get(id) {
                Some(
                    instrument
                        .info()
                        .and_then(|info| info.get_str(MARKET_VERSION_KEY))
                        .unwrap_or("missing"),
                )
            } else {
                watch_entry.as_ref().and_then(|entry| {
                    entry
                        .tracked
                        .values()
                        .find(|tracked| tracked.instrument_id == *id)
                        .map(|tracked| tracked.market_version.as_str())
                })
            }
        })
        .collect();

    let requires_gamma = versions.is_empty()
        || versions
            .iter()
            .any(|version| *version != SUPPORTED_MARKET_VERSION);
    drop(loaded);

    if !watch_matches_asset && !intent_matches_asset {
        log::warn!(
            "Ignoring market_resolved for condition_id={condition_id}: payload assets do not match local resolution owners"
        );
        return None;
    }

    let pending_guard = PendingResolutionGuard::try_claim(
        ctx.pending_resolutions.clone(),
        condition_id.to_string(),
        &resolved.winning_asset_id,
        &resolved.winning_outcome,
        false,
    )?;

    Some((pending_guard, requires_gamma))
}

#[cfg(test)]
mod tests {
    use std::{
        iter::from_fn,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc::{Receiver, SyncSender, sync_channel},
        },
        task::{Context, Wake, Waker},
        thread::spawn,
        time::Duration as StdDuration,
    };

    use nautilus_common::{
        clients::DataClient,
        messages::{
            DataEvent,
            data::{
                RequestCustomData, SubscribeInstrumentClose, SubscribeInstrumentStatus,
                SubscribeQuotes, UnsubscribeInstrumentClose, UnsubscribeInstrumentStatus,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_live::task::TaskGroup;
    use nautilus_model::{
        data::{Data as NautilusData, DataType},
        enums::{InstrumentCloseType, MarketStatusAction, OrderSide, PositionSide},
        events::{PositionEvent, PositionOpened},
        identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TraderId},
        instruments::{Instrument, InstrumentAny},
        types::{Currency, Price, Quantity},
    };
    use nautilus_network::retry::RetryConfig;
    use parking_lot::Mutex;
    use rstest::rstest;
    use serde_json::{Value, from_str, to_string};
    use tokio::spawn as spawn_async; // tokio-import-ok
    use ustr::Ustr;

    use super::{
        super::{
            dispatch::handle_market_message,
            instruments::{apply_live_instrument, cache_instrument_unchecked},
            test_fixtures::*,
        },
        *,
    };
    use crate::{
        filters::set_market_closed,
        http::clob::PolymarketClobPublicClient,
        resolve::{
            RESOLVE_REQUEST_TYPE_NAME, ResolveApplyResult, ResolveBatchErrorMode,
            apply_condition_resolution, fetch_and_apply_resolutions_by_condition_ids,
            update_resolve_watchlist_from_position_event_serialized,
            upsert_data_resolve_watch_entry_from_instrument,
            upsert_resolve_watch_entry_from_instrument,
        },
        websocket::messages::MarketWsMessage,
    };

    fn stub_position_opened_event_with_position_id(
        instrument_id: InstrumentId,
        position_id: &str,
    ) -> PositionEvent {
        PositionEvent::PositionOpened(PositionOpened {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("STRATEGY-001"),
            instrument_id,
            position_id: PositionId::new(position_id),
            account_id: AccountId::from("ACCOUNT-001"),
            opening_order_id: ClientOrderId::from("ENTRY-1"),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: 1.into(),
            quantity: Quantity::from("1"),
            last_qty: Quantity::from("1"),
            last_px: Price::from("0.75"),
            currency: Currency::pUSD(),
            avg_px_open: "0.75".parse().unwrap(),
            realized_pnl: None,
            event_id: UUID4::new(),
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        })
    }

    fn stub_position_opened_event(instrument_id: InstrumentId) -> PositionEvent {
        stub_position_opened_event_with_position_id(instrument_id, "P-1")
    }

    #[rstest]
    #[case("inactive", false)]
    #[case("active", false)]
    #[case("resolved", true)]
    #[tokio::test]
    async fn v2_websocket_resolution_requires_gamma_finality(
        #[case] status: &str,
        #[case] expected: bool,
        #[values(false, true)] closed: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["closed"] = serde_json::json!(closed);
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        let outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["clobTokenIds"] = serde_json::json!("[\"101\",\"202\"]");
        market["resolutionStatus"] = serde_json::json!(status);
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let instrument = instrument_from_gamma_fixture(market.clone());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(if closed {
                serde_json::json!([])
            } else {
                serde_json::json!([market.clone()])
            })],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([market]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (ctx, mut data_rx) = make_ws_ctx_with_gamma_base_url(&format!("http://{addr}"));
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);

        let MarketWsMessage::MarketResolved(mut message) =
            make_market_resolved(TEST_CONDITION_ID, &ids[0], &ids[1])
        else {
            unreachable!()
        };

        message.winning_outcome = outcomes[0].clone();
        handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
        wait_until_async(
            || async { ctx.task_group.as_ref().unwrap().all_finished() },
            StdDuration::from_secs(3),
        )
        .await;
        let mut events = Vec::new();
        while let Ok(event) = data_rx.try_recv() {
            events.push(event);
        }

        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(expected)
        );
        assert_eq!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID),
            expected
        );
        assert_eq!(state.queries.lock().len(), if closed { 2 } else { 1 });
    }

    #[rstest]
    #[case(vec!["101", ""] , "Yes")]
    #[case(vec!["101", "202", "202"], "Yes")]
    #[case(vec!["101", "202"], "")]
    #[case(vec!["101", "0x02"], "Yes")]
    #[case(vec!["101", "101"], "Yes")]
    #[tokio::test]
    async fn market_resolved_rejects_invalid_outcome_mapping(
        #[case] ids: Vec<&str>,
        #[case] outcome: &str,
    ) {
        let (ctx, mut data_rx, instrument_id) = resolution_context("101");
        let instrument = ctx.instruments.get_cloned(&instrument_id).unwrap();
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument_id);
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);

        let MarketWsMessage::MarketResolved(mut message) =
            make_market_resolved("0xCOND-BTC", "101", "202")
        else {
            unreachable!()
        };

        message.assets_ids = ids.into_iter().map(str::to_string).collect();
        message.winning_outcome = outcome.into();
        handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
        ctx.wait_for_tasks().await;
        assert!(data_rx.try_recv().is_err());
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(ctx.resolve_poll_watchlist.read().contains_key("0xCOND-BTC"));
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_emits_grouped_close_and_removes_watch_entry() {
        let (ctx, mut data_rx) = make_ws_ctx();
        let expiration_ns = UnixNanos::from(1_000_000_000);

        let yes = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        let no = seed_instrument_with_context(
            &ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &yes);
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &no);
        for instrument_id in [yes.id(), no.id()] {
            ctx.subscriptions
                .active_instrument_status_subs
                .insert(instrument_id);
            ctx.subscriptions
                .active_instrument_close_subs
                .insert(instrument_id);
        }

        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);
        ctx.wait_for_tasks().await;

        let events: Vec<DataEvent> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();
        let statuses = events
            .iter()
            .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
            .count();
        assert_eq!(statuses, 2);
        assert!(ctx.subscriptions.active_instrument_status_subs.is_empty());
        assert!(ctx.subscriptions.active_instrument_close_subs.is_empty());

        let mut yes_close = None;
        let mut no_close = None;

        for event in events {
            if let DataEvent::Data(NautilusData::InstrumentClose(close)) = event {
                if close.instrument_id == yes.id() {
                    yes_close = Some(close);
                } else if close.instrument_id == no.id() {
                    no_close = Some(close);
                }
            }
        }

        let yes_close = yes_close.expect("expected yes close");
        let no_close = no_close.expect("expected no close");
        assert_eq!(yes_close.close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(no_close.close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(
            yes_close.close_price.as_decimal(),
            rust_decimal::Decimal::ONE
        );
        assert_eq!(
            no_close.close_price.as_decimal(),
            rust_decimal::Decimal::ZERO
        );
        assert!(
            !ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_without_local_watch_does_not_record_terminal_state() {
        let (ctx, mut data_rx) = make_ws_ctx();

        handle_market_message(make_market_resolved("0xCOND-UNRELATED", "101", "202"), &ctx);
        tokio::task::yield_now().await;

        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-UNRELATED")
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_blocks_following_data_and_deduplicates_pending_tasks() {
        let asset_id = "101";
        let loser_asset_id = "202";
        let (ctx, mut data_rx, instrument_id) = resolution_context(asset_id);
        let instrument = ctx
            .instruments
            .get_cloned(&instrument_id)
            .expect("cached instrument");
        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument_id);
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let ws_sub_mutex = ctx.subscriptions.ws_sub_mutex.clone();
        let guard = ws_sub_mutex.lock().await;
        let resolved = make_market_resolved("0xCOND-BTC", asset_id, loser_asset_id);
        for _ in 0..8 {
            handle_market_message(resolved.clone(), &ctx);
        }

        handle_market_message(
            make_best_bid_ask("0xCOND-BTC", asset_id, "0.49", "0.51"),
            &ctx,
        );

        assert_eq!(
            ctx.task_group.as_ref().map_or(0, TaskGroup::len),
            1,
            "duplicate resolution messages should share one pending task",
        );
        assert!(emitted_quotes(&mut data_rx).is_empty());

        drop(guard);
        ctx.wait_for_tasks().await;
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_clears_pending_claim_when_forced_cancelled() {
        let (ctx, _data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let _guard = ctx.subscriptions.ws_sub_mutex.lock().await;
        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);
        assert!(ctx.pending_resolutions.contains_key("0xCOND-BTC"));

        ctx.task_group.as_ref().expect("task group").abort();
        ctx.wait_for_tasks().await;

        assert!(ctx.pending_resolutions.is_empty());
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_clears_pending_claim_when_cancelled_before_apply() {
        let asset_id = "101";
        let (ctx, mut data_rx, instrument_id) = resolution_context(asset_id);
        let instrument = ctx.instruments.get_cloned(&instrument_id).unwrap();
        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument_id);
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        // A queued task may first poll after graceful cancellation, while admission is separate
        ctx.cancellation_token.cancel();
        handle_market_message(make_market_resolved("0xCOND-BTC", asset_id, "202"), &ctx);
        ctx.wait_for_tasks().await;

        assert!(ctx.pending_resolutions.is_empty());
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(
            ctx.subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id)
        );
        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_rolls_back_pending_claim_when_task_admission_is_closed() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_status_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));
        ctx.task_group
            .as_ref()
            .expect("task group")
            .begin_shutdown();

        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);

        assert!(ctx.pending_resolutions.is_empty());
        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_rejects_winner_outside_payload_assets() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let MarketWsMessage::MarketResolved(mut resolved) =
            make_market_resolved("0xCOND-BTC", "101", "202")
        else {
            panic!("expected market_resolved")
        };

        resolved.winning_asset_id = "0xTOKEN_FOREIGN".to_string();

        handle_market_message(MarketWsMessage::MarketResolved(resolved), &ctx);
        tokio::task::yield_now().await;

        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(ctx.pending_resolutions.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_rejects_assets_unrelated_to_local_condition() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let instrument = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &instrument,
        ));

        let MarketWsMessage::MarketResolved(mut resolved) =
            make_market_resolved("0xCOND-BTC", "0xTOKEN_FOREIGN_A", "0xTOKEN_FOREIGN_B")
        else {
            panic!("expected market_resolved")
        };

        resolved.winning_asset_id = "0xTOKEN_FOREIGN_A".to_string();

        handle_market_message(MarketWsMessage::MarketResolved(resolved), &ctx);
        tokio::task::yield_now().await;

        assert!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
        assert!(
            !ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(ctx.pending_resolutions.is_empty());
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_does_not_settle_pending_intent_outside_payload_assets() {
        let yes_token = "101";
        let (ctx, mut data_rx, instrument_id) = resolution_context(yes_token);
        let instrument = ctx.instruments.get_cloned(&instrument_id).unwrap();
        let missing = InstrumentId::from("0xCOND-BTC-0xTOKEN_MISSING.POLYMARKET");
        for id in [instrument_id, missing] {
            ctx.subscriptions.active_instrument_status_subs.insert(id);
            ctx.subscriptions.active_instrument_close_subs.insert(id);
        }

        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);
        handle_market_message(make_market_resolved("0xCOND-BTC", yes_token, "202"), &ctx);
        ctx.wait_for_tasks().await;
        let events: Vec<_> = std::iter::from_fn(|| data_rx.try_recv().ok()).collect();

        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| match event {
            DataEvent::Data(NautilusData::InstrumentStatus(status)) =>
                status.instrument_id == instrument_id,
            DataEvent::Data(NautilusData::InstrumentClose(close)) => {
                close.instrument_id == instrument_id
                    && close.close_price.as_decimal() == rust_decimal::Decimal::ONE
            }
            _ => false,
        }));
        assert!(ctx.subscriptions.active_instrument_status_subs.is_empty());
        assert!(ctx.subscriptions.active_instrument_close_subs.is_empty());
        assert!(ctx.resolve_poll_watchlist.read().is_empty());
        assert!(ctx.pending_resolutions.is_empty());
    }

    #[rstest]
    #[case::partial(false, false)]
    #[case::known_pair(true, false)]
    #[case::pair_loaded_while_pending(true, true)]
    #[tokio::test]
    async fn market_resolved_validates_all_known_legs_at_application(
        #[case] sibling_known: bool,
        #[case] load_sibling_while_pending: bool,
    ) {
        let yes_token = "101";
        let (ctx, mut data_rx, instrument_id) = resolution_context(yes_token);
        let yes = ctx.instruments.get_cloned(&instrument_id).unwrap();
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument_id);
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &yes);

        let add_sibling = || {
            let no = seed_instrument_with_context(
                &ctx,
                "202",
                Price::from("0.001"),
                Quantity::from("0.01"),
                SeedInstrumentContext {
                    condition_id: Some("0xCOND-BTC"),
                    ..SeedInstrumentContext::default()
                },
            );

            let _guard = ctx.resolve_watch_apply_mutex.lock();
            upsert_resolve_watch_entry_from_instrument(
                &ctx.resolve_poll_watchlist,
                &no,
                PositionId::new("P-KNOWN-NO"),
            );
        };

        if sibling_known && !load_sibling_while_pending {
            add_sibling();
        }

        let guard = ctx.subscriptions.ws_sub_mutex.lock().await;

        let MarketWsMessage::MarketResolved(mut resolved) =
            make_market_resolved("0xCOND-BTC", yes_token, "303")
        else {
            panic!("expected market_resolved")
        };

        resolved.winning_asset_id = "303".to_string();
        resolved.winning_outcome = "No".to_string();
        handle_market_message(MarketWsMessage::MarketResolved(resolved), &ctx);

        if load_sibling_while_pending {
            assert!(ctx.pending_resolutions.contains_key("0xCOND-BTC"));
            add_sibling();
        }

        drop(guard);
        ctx.wait_for_tasks().await;

        assert!(ctx.pending_resolutions.is_empty());

        if sibling_known {
            assert!(
                !ctx.subscriptions
                    .closed_condition_ids
                    .lock()
                    .contains("0xCOND-BTC")
            );
            assert_eq!(
                ctx.resolve_poll_watchlist
                    .read()
                    .get(&"0xCOND-BTC".to_string())
                    .unwrap()
                    .tracked
                    .len(),
                2
            );
            assert!(
                ctx.subscriptions
                    .active_instrument_close_subs
                    .contains(&instrument_id)
            );
            assert!(data_rx.try_recv().is_err());
        } else {
            let DataEvent::Data(NautilusData::InstrumentClose(close)) = data_rx.try_recv().unwrap()
            else {
                panic!("expected close for the known losing leg")
            };

            assert_eq!(close.instrument_id, instrument_id);
            assert_eq!(close.close_price.as_decimal(), rust_decimal::Decimal::ZERO);
            assert!(
                ctx.subscriptions
                    .closed_condition_ids
                    .lock()
                    .contains("0xCOND-BTC")
            );
            assert!(data_rx.try_recv().is_err());
        }
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_reconciles_normal_data_sibling_token() {
        let (ctx, _data_rx) = make_ws_ctx();
        let yes = seed_resolution_instrument(&ctx, "101", UnixNanos::from(1_000_000_000));
        let no = seed_resolution_instrument(&ctx, "202", UnixNanos::from(1_000_000_000));

        ctx.subscriptions
            .active_instrument_status_subs
            .insert(yes.id());
        ctx.subscriptions.active_quote_subs.insert(no.id());
        ctx.subscriptions.active_delta_subs.insert(no.id());
        let closed_recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, no.id())
            .unwrap();
        let other_id = InstrumentId::from("0xOTHER-0xTOKEN.POLYMARKET");
        ctx.subscriptions.active_delta_subs.insert(other_id);
        let other_recovery = ctx
            .subscriptions
            .book_sync
            .claim_recovery_if_subscribed(&ctx.subscriptions.active_delta_subs, other_id)
            .unwrap();
        ctx.subscriptions
            .book_integrity
            .lock()
            .entry(no.id())
            .or_default();
        ctx.subscriptions
            .book_integrity
            .lock()
            .entry(other_id)
            .or_default();
        assert!(upsert_data_resolve_watch_entry_from_instrument(
            &ctx.resolve_poll_watchlist,
            &yes,
        ));

        for token_id in [yes.raw_symbol().as_str(), no.raw_symbol().as_str()] {
            ctx.subscriptions
                .ws_open_tokens
                .insert(Ustr::from(token_id));
        }

        handle_market_message(
            make_market_resolved(
                "0xCOND-BTC",
                yes.raw_symbol().as_str(),
                no.raw_symbol().as_str(),
            ),
            &ctx,
        );
        ctx.wait_for_tasks().await;

        assert!(ctx.subscriptions.ws_open_tokens.is_empty());
        assert!(!ctx.subscriptions.active_quote_subs.contains(&no.id()));
        assert!(!ctx.subscriptions.active_delta_subs.contains(&no.id()));
        assert!(closed_recovery.cancellation.is_cancelled());
        assert!(!other_recovery.cancellation.is_cancelled());
        assert_eq!(
            ctx.subscriptions
                .book_integrity
                .lock()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![other_id],
        );
        assert!(ctx.subscriptions.active_delta_subs.contains(&other_id));
        assert!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
    }

    #[rstest]
    #[tokio::test]
    async fn unsubscribing_untracked_sibling_during_resolution_is_safe() {
        let state = TestServerState::default();
        let addr = start_mock_server(state).await;
        let (mut client, _data_rx) = create_test_client(addr);
        let ws_ctx = make_client_ws_ctx(&client);
        let watched = seed_resolution_instrument(&ws_ctx, "101", UnixNanos::from(1_000_000_000));
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &watched,
            PositionId::new("P-PENDING-UNSUBSCRIBE"),
        );
        let pending_id = InstrumentId::from("0xCOND-BTC-0xTOKEN_PENDING.POLYMARKET");
        client
            .subscriptions
            .active_instrument_status_subs
            .insert(pending_id);

        handle_market_message(
            make_market_resolved("0xCOND-BTC", watched.raw_symbol().as_str(), "202"),
            &ws_ctx,
        );
        client
            .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                pending_id,
                Some(client.client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("unsubscribe pending status");
        wait_until_async(
            || {
                let client = &client;
                async move { !client.pending_resolutions.contains_key("0xCOND-BTC") }
            },
            StdDuration::from_secs(2),
        )
        .await;

        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains("0xCOND-BTC")
        );
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-BTC".to_string())
        );
    }

    #[rstest]
    #[tokio::test]
    async fn duplicate_market_resolved_after_watch_removal_is_a_noop() {
        let (ctx, mut data_rx) = make_ws_ctx();

        let yes = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                condition_id: Some("0xCOND-BTC"),
                expiration_ns: Some(UnixNanos::from(1_000_000_000)),
                ..SeedInstrumentContext::default()
            },
        );

        update_resolve_watchlist_from_position_event_serialized(
            &ctx.resolve_watch_apply_mutex,
            &ctx.subscriptions.closed_condition_ids,
            &ctx.resolve_poll_watchlist,
            &ctx.instruments,
            None,
            &stub_position_opened_event(yes.id()),
        );

        let resolved = make_market_resolved("0xCOND-BTC", "101", "202");
        handle_market_message(resolved.clone(), &ctx);
        ctx.wait_for_tasks().await;
        let _ = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        handle_market_message(resolved, &ctx);
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn market_resolved_emit_failure_merges_watch_entry_back() {
        let (ctx, data_rx) = make_ws_ctx();
        let expiration_ns = UnixNanos::from(1_000_000_000);

        let yes = seed_instrument_with_context(
            &ctx,
            "101",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        let no = seed_instrument_with_context(
            &ctx,
            "202",
            Price::from("0.001"),
            Quantity::from("0.01"),
            SeedInstrumentContext {
                market_slug: Some("btc-updown-5m"),
                market_id: Some("1778973900"),
                condition_id: Some("0xCOND-BTC"),
                min_order_size: None,
                neg_risk: None,
                expiration_ns: Some(expiration_ns),
                market_closed: None,
            },
        );

        update_resolve_watchlist_from_position_event_serialized(
            &ctx.resolve_watch_apply_mutex,
            &ctx.subscriptions.closed_condition_ids,
            &ctx.resolve_poll_watchlist,
            &ctx.instruments,
            None,
            &stub_position_opened_event(yes.id()),
        );
        update_resolve_watchlist_from_position_event_serialized(
            &ctx.resolve_watch_apply_mutex,
            &ctx.subscriptions.closed_condition_ids,
            &ctx.resolve_poll_watchlist,
            &ctx.instruments,
            None,
            &stub_position_opened_event(no.id()),
        );

        drop(data_rx);

        handle_market_message(make_market_resolved("0xCOND-BTC", "101", "202"), &ctx);
        ctx.wait_for_tasks().await;

        let watchlist = ctx.resolve_poll_watchlist.read();
        let entry = watchlist
            .get("0xCOND-BTC")
            .expect("expected watch entry restored after emit failure");
        assert_eq!(entry.tracked.len(), 2);
    }

    #[rstest]
    #[tokio::test]
    async fn resolve_poll_task_emits_grouped_close_for_expired_watch_entries() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([
            make_gamma_market_value_with_outcome_prices(
                "0xCOND-POLL",
                "[\"101\",\"202\"]",
                None,
                Some(false),
                Some(false),
            )
        ]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;

        let ws_ctx = make_client_ws_ctx(&client);
        let expiration_ns = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_sub(1_000_000_000),
        );
        let market = state.gamma_response.lock().await.as_ref().unwrap()[0].clone();
        let mut instruments = instruments_from_gamma_fixture(market);
        for instrument in &mut instruments {
            if let InstrumentAny::BinaryOption(binary) = instrument {
                binary.expiration_ns = expiration_ns;
                set_market_closed(binary, false);
            }

            cache_instrument_unchecked(
                &ws_ctx.instruments,
                &ws_ctx.subscriptions.token_meta,
                instrument,
            );
        }

        let inst_yes = instruments.remove(0);
        let inst_no = instruments.remove(0);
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

        client.register_resolve_poll_task().unwrap();
        tokio::time::sleep(StdDuration::from_millis(200)).await;
        state.gamma_response.lock().await.as_mut().unwrap()[0]["closed"] = true.into();

        wait_until_async(
            || async {
                let loaded = client.instruments.load();
                let closed = loaded
                    .get(&inst_yes.id())
                    .map(crate::filters::market_closed);
                closed == Some(Some(true))
            },
            StdDuration::from_secs(5),
        )
        .await;

        state.gamma_response.lock().await.as_mut().unwrap()[0]["outcomePrices"] =
            serde_json::json!("[1,0]");

        wait_until_async(
            || async {
                !client
                    .resolve_poll_watchlist
                    .read()
                    .contains_key(&"0xCOND-POLL".to_string())
            },
            StdDuration::from_secs(5),
        )
        .await;

        client.cancellation_token.cancel();
        client
            .await_tasks_with_timeout(tokio::time::Duration::from_secs(1))
            .await
            .expect("new market fetch tasks terminated");

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(1), |events| {
            count_instrument_close_events(events) >= 2
        })
        .await;

        let closes = count_instrument_close_events(&events);

        assert_eq!(closes, 2);
        assert!(
            !client
                .resolve_poll_watchlist
                .read()
                .contains_key(&"0xCOND-POLL".to_string())
        );
    }

    #[tokio::test]
    async fn default_resolution_subscription_does_not_open_websocket() {
        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                gamma_market_recheck_fixture_value()
            ]))],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client(addr);
        client.config.auto_load_debounce_ms = 0;
        client.config.auto_load_max_retries = 0;
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                fixture_yes_instrument_id(),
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
            StdDuration::from_secs(5),
        )
        .await;

        assert!(
            client
                .resolve_poll_watchlist
                .read()
                .contains_key(&TEST_CONDITION_ID.to_string())
        );
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[case::status(true, false)]
    #[case::close(false, true)]
    #[case::both(true, true)]
    #[tokio::test]
    async fn cached_expired_resolution_subscription_preserves_deadline_and_delivery(
        #[case] status_intent: bool,
        #[case] close_intent: bool,
        #[values(false, true)] timed_out: bool,
        #[values(None, Some(true))] reported_closed: Option<bool>,
    ) {
        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                market.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        let mut instrument = instrument_from_gamma_fixture(market);

        let expiration = if timed_out {
            UnixNanos::from(1)
        } else {
            UnixNanos::from(client.clock.get_time_ns().as_u64() - 1_000_000_000)
        };

        if let InstrumentAny::BinaryOption(binary) = &mut instrument {
            binary.expiration_ns = expiration;
            if let Some(closed) = reported_closed {
                crate::filters::set_market_closed(binary, closed);
            }
        }

        let instrument_id = instrument.id();
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );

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
                .expect("expired metadata still supports a status owner");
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
                .expect("expired metadata still supports a close owner");
        }

        assert_eq!(
            client
                .resolve_poll_watchlist
                .read()
                .get(&TEST_CONDITION_ID.to_string())
                .unwrap()
                .expiration_ns,
            expiration
        );
        assert!(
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
                .is_err()
        );
        client.register_resolve_poll_task().unwrap();

        if timed_out {
            wait_until_async(
                || async {
                    client
                        .resolve_poll_watchlist
                        .read()
                        .get(&TEST_CONDITION_ID.to_string())
                        .is_some_and(|entry| entry.paused)
                },
                StdDuration::from_secs(3),
            )
            .await;

            assert_eq!(
                client
                    .resolve_poll_watchlist
                    .read()
                    .get(&TEST_CONDITION_ID.to_string())
                    .unwrap()
                    .expiration_ns,
                expiration
            );
            assert!(data_rx.try_recv().is_err());
            client
                .request_data(RequestCustomData::new(
                    client.client_id,
                    DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                    None,
                    None,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        }

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            if timed_out {
                events.iter().any(is_resolve_response)
            } else {
                events
                    .iter()
                    .filter(|event| {
                        matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_)))
                    })
                    .count()
                    == usize::from(status_intent)
                    && count_instrument_close_events(events) == usize::from(close_intent)
            }
        })
        .await;

        client.stop_client();
        client
            .await_tasks_with_timeout(StdDuration::from_secs(2))
            .await
            .unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            usize::from(status_intent)
        );
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(close_intent)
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
    #[case::gamma(false)]
    #[case::clob(true)]
    #[tokio::test]
    async fn data_only_resolution_delivers_with_default_discovery_disabled(
        #[case] clob_fallback: bool,
    ) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        client.connect().await.unwrap();
        assert_eq!(client.ws_client.connection_count(), 0);

        let instrument_ids = [
            fixture_yes_instrument_id(),
            fixture_instrument_id(TEST_CONDITION_ID, TEST_TOKEN_ID_NO),
        ];

        for instrument_id in instrument_ids {
            subscribe_test_resolution(&mut client, instrument_id);
        }

        wait_until_async(
            || async {
                client
                    .resolve_poll_watchlist
                    .read()
                    .get(&TEST_CONDITION_ID.to_string())
                    .is_some_and(|entry| entry.tracked.len() == 2)
            },
            StdDuration::from_secs(3),
        )
        .await;

        let mut market = gamma_market_future_closed_fixture_value();

        if clob_fallback {
            state.clob_market_by_condition.lock().await.insert(
                TEST_CONDITION_ID.to_string(),
                make_clob_market_value(
                    TEST_CONDITION_ID,
                    TEST_TOKEN_ID_YES,
                    TEST_TOKEN_ID_NO,
                    true,
                ),
            );
        } else {
            market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        }

        *state.gamma_response.lock().await = Some(serde_json::json!([market]));

        {
            let mut entries = client.resolve_poll_watchlist.write();
            let entry = entries.get_mut(TEST_CONDITION_ID).unwrap();
            entry.expiration_ns =
                UnixNanos::from(client.clock.get_time_ns().as_u64() - 1_000_000_000);
            assert!(
                entry
                    .tracked
                    .values()
                    .all(|tracked| tracked.open_position_ids.is_empty())
            );
        }

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            count_instrument_close_events(events) == 2
        })
        .await;

        client.disconnect().await.unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            2
        );
        assert_eq!(count_instrument_close_events(&events), 2);

        for event in events {
            if let DataEvent::Data(NautilusData::InstrumentClose(close)) = event {
                assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
                assert_eq!(
                    close.close_price.as_decimal(),
                    if close.instrument_id == instrument_ids[0] {
                        rust_decimal::Decimal::ONE
                    } else {
                        rust_decimal::Decimal::ZERO
                    }
                );
            }
        }

        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(
            client
                .subscriptions
                .active_instrument_status_subs
                .is_empty()
        );
        assert!(client.subscriptions.active_instrument_close_subs.is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(state.market_payloads.lock().await.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn v2_resolution_queries_closed_markets_when_open_query_is_empty(
        #[values(false, true)] closed: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        market["positionIds"] = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["clobTokenIds"] = serde_json::json!("[\"101\",\"202\"]");
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        market["closed"] = serde_json::json!(closed);

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::ok(if closed {
                serde_json::json!([])
            } else {
                serde_json::json!([market.clone()])
            })],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                market.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(market);
        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &instrument,
        );
        client
            .subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        upsert_data_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &instrument,
        );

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
        assert_eq!(stats.resolved_markets, 1);
        assert_eq!(stats.clob_fallback_successes, 0);
        assert!(stats.failed_condition_ids.is_empty());
        assert_eq!(
            stats.emitted_condition_ids,
            vec![TEST_CONDITION_ID.to_string()]
        );

        let DataEvent::Data(NautilusData::InstrumentClose(close)) = data_rx.try_recv().unwrap()
        else {
            panic!("expected close")
        };

        assert_eq!(close.instrument_id, instrument.id());
        assert_eq!(close.close_price, Price::from("1.000"));
        assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
        assert!(data_rx.try_recv().is_err());
        assert_eq!(
            *state.queries.lock(),
            if closed {
                vec![
                    ExpiredAutoLoadQuery {
                        condition_ids: Some(TEST_CONDITION_ID.into()),
                        closed: None,
                    },
                    ExpiredAutoLoadQuery {
                        condition_ids: Some(TEST_CONDITION_ID.into()),
                        closed: Some("true".into()),
                    },
                ]
            } else {
                vec![ExpiredAutoLoadQuery {
                    condition_ids: Some(TEST_CONDITION_ID.into()),
                    closed: None,
                }]
            }
        );
    }

    struct ResolutionPublicationGate {
        channels: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
    }

    impl Wake for ResolutionPublicationGate {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            if let Some((entered, release)) = self.channels.lock().take() {
                entered.send(()).expect("publication reached");
                release.recv().expect("publication released");
            }
        }
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolution_serializes_mapping_validation_and_publication() {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let original = instrument_from_gamma_fixture(market.clone());
        let mut outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        outcomes.swap(0, 1);
        market["outcomes"] = serde_json::json!(to_string(&outcomes).unwrap());
        let replacement = instrument_from_gamma_fixture(market);
        let (ctx, mut data_rx) = make_ws_ctx();
        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &original);
        ctx.subscriptions
            .active_instrument_status_subs
            .insert(original.id());
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(original.id());
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &original);

        let evidence = StrictResolvedMarket {
            market_version: "v2".into(),
            condition_id: TEST_CONDITION_ID.into(),
            asset_ids: ids.clone(),
            outcomes: vec![outcomes[1].clone(), outcomes[0].clone()],
            winning_asset_id: ids[0].clone(),
            winning_outcome: outcomes[1].clone(),
        };

        let (entered_tx, entered_rx) = sync_channel(0);
        let (release_tx, release_rx) = sync_channel(0);

        let waker = Waker::from(Arc::new(ResolutionPublicationGate {
            channels: Mutex::new(Some((entered_tx, release_rx))),
        }));

        assert!(
            data_rx
                .poll_recv(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let resolve_ctx = ctx.resolve_context();

        let resolution = spawn_async(async move {
            apply_condition_resolution_with_assets(
                &resolve_ctx,
                &evidence.condition_id,
                &evidence.winning_asset_id,
                &evidence.winning_outcome,
                &evidence.asset_ids,
                "v2",
                Some(&evidence),
            )
            .await
        });

        entered_rx
            .recv_timeout(StdDuration::from_secs(5))
            .expect("status publication");
        let terminal_locked = ctx.subscriptions.closed_condition_ids.try_lock().is_none();
        let closed = ctx.subscriptions.closed_condition_ids.clone();
        let instruments = ctx.instruments.clone();
        let update_state = ctx.instrument_update_state.clone();
        let token_meta = ctx.subscriptions.token_meta.clone();
        let data_sender = ctx.data_sender.clone();

        let refresh = spawn(move || {
            apply_live_instrument(
                &closed,
                &update_state.lock(),
                &instruments,
                &token_meta,
                true,
                &replacement,
                |instrument| {
                    data_sender
                        .send(DataEvent::Data(instrument.unwrap().clone().into()))
                        .unwrap();
                },
            )
        });

        release_tx.send(()).expect("release publication");
        let applied = resolution.await.unwrap();
        let refreshed = refresh.join().unwrap();
        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        assert!(terminal_locked);
        assert_eq!(applied, ResolveApplyResult::Applied { emitted_closes: 1 });
        assert!(!refreshed);
        assert_eq!(
            ctx.instruments.get_cloned(&original.id()),
            Some(original.clone())
        );
        assert_eq!(events.len(), 2);

        let DataEvent::Data(NautilusData::InstrumentStatus(status)) = &events[0] else {
            panic!("expected status");
        };

        assert_eq!(status.instrument_id, original.id());
        assert_eq!(status.action, MarketStatusAction::Close);

        let DataEvent::Data(NautilusData::InstrumentClose(close)) = &events[1] else {
            panic!("expected close");
        };

        assert_eq!(close.instrument_id, original.id());
        assert_eq!(close.close_price, Price::from("1.000"));
        assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
    }

    #[rstest]
    #[case::initial_failure(true)]
    #[case::closed_followup_failure(false)]
    #[tokio::test]
    async fn v2_resolution_reports_gamma_failures_without_discarding_partial_results(
        #[case] initial_failure: bool,
        #[values(
            ResolveBatchErrorMode::Continue,
            ResolveBatchErrorMode::StopOnFirstError
        )]
        error_mode: ResolveBatchErrorMode,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        market["positionIds"] = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");

        let attempts = usize::try_from(RetryConfig::default().max_retries).unwrap() + 1;

        let open_replies = if initial_failure {
            vec![ScriptedAutoLoadReply::failed(); attempts]
        } else {
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                market.clone()
            ]))]
        };

        let state = ScriptedAutoLoadServerState::new(
            open_replies,
            vec![ScriptedAutoLoadReply::failed(); attempts],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (client, mut data_rx) = create_test_client(addr);

        for condition_id in [TEST_CONDITION_ID, "0xMISSING"] {
            let mut owned = market.clone();
            owned["conditionId"] = serde_json::json!(condition_id);
            let instrument = instrument_from_gamma_fixture(owned);
            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                &instrument,
            );
            client
                .subscriptions
                .active_instrument_close_subs
                .insert(instrument.id());
            upsert_data_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                &instrument,
            );
        }

        let stats = fetch_and_apply_resolutions_by_condition_ids(
            client.provider.http_client(),
            &client.clob_public_client,
            &client.resolution_context(),
            &[TEST_CONDITION_ID.into(), "0xMISSING".into()],
            error_mode,
            true,
            true,
        )
        .await;
        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        let mut failed = if initial_failure {
            vec![TEST_CONDITION_ID.to_string(), "0xMISSING".into()]
        } else {
            vec!["0xMISSING".into()]
        };

        failed.sort();

        assert_eq!(stats.failed_condition_ids, failed);
        assert!(stats.error.as_ref().unwrap().contains("500"));
        assert_eq!(stats.fetched_markets, usize::from(!initial_failure));
        assert_eq!(stats.resolved_markets, usize::from(!initial_failure));
        assert_eq!(stats.clob_fallback_successes, 0);
        assert_eq!(
            stats.emitted_condition_ids,
            if initial_failure {
                vec![]
            } else {
                vec![TEST_CONDITION_ID.to_string()]
            }
        );
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(!initial_failure)
        );
        assert_eq!(
            state.queries.lock().len(),
            if initial_failure {
                attempts
            } else {
                attempts + 1
            }
        );
    }

    #[rstest]
    #[case::indexing_lag(false, true)]
    #[case::transport_failure(true, true)]
    #[case::exhausted(false, false)]
    #[tokio::test]
    async fn websocket_resolution_retries_gamma_until_final(
        #[case] transport_failure: bool,
        #[case] final_metadata: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        let outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let instrument = instrument_from_gamma_fixture(market.clone());
        let mut pending = market.clone();
        pending["resolutionStatus"] = serde_json::json!("active");

        let initial_reply = if transport_failure {
            ScriptedAutoLoadReply::failed()
        } else {
            ScriptedAutoLoadReply::ok(serde_json::json!([pending.clone()]))
        };

        let state = ScriptedAutoLoadServerState::new(
            vec![
                initial_reply,
                ScriptedAutoLoadReply::ok(serde_json::json!([if final_metadata {
                    market
                } else {
                    pending
                }])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut ctx, mut data_rx) = make_ws_ctx();
        ctx.gamma_client = PolymarketGammaHttpClient::new(
            Some(format!("http://{addr}")),
            2,
            RetryConfig {
                max_retries: 1,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                jitter_ms: 0,
                immediate_first: true,
                ..Default::default()
            },
        )
        .unwrap();

        cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, &instrument);
        ctx.subscriptions
            .active_instrument_close_subs
            .insert(instrument.id());
        upsert_data_resolve_watch_entry_from_instrument(&ctx.resolve_poll_watchlist, &instrument);

        let MarketWsMessage::MarketResolved(mut message) =
            make_market_resolved(TEST_CONDITION_ID, &ids[0], &ids[1])
        else {
            unreachable!()
        };

        message.winning_outcome = outcomes[0].clone();
        handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
        ctx.wait_for_tasks().await;
        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        assert_eq!(state.queries.lock().len(), 2);
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(final_metadata)
        );
        assert_eq!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID),
            final_metadata,
        );
        assert!(ctx.pending_resolutions.is_empty());
        assert_eq!(ctx.resolve_poll_watchlist.read().is_empty(), final_metadata);
    }

    #[rstest]
    #[tokio::test]
    async fn v2_resolution_rejects_cached_outcome_conflicts(
        #[values("unchanged", "swapped", "loser")] conflict: &str,
        #[values(false, true)] websocket: bool,
    ) {
        let mut market = gamma_market_recheck_fixture_value();
        market["version"] = serde_json::json!("v2");
        let ids: Vec<String> = from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
        market["positionIds"] = serde_json::json!(ids);
        market["resolutionStatus"] = serde_json::json!("resolved");
        market["outcomePrices"] = serde_json::json!("[\"1\",\"0\"]");
        let instruments = instruments_from_gamma_fixture(market.clone());
        let mut outcomes: Vec<String> = from_str(market["outcomes"].as_str().unwrap()).unwrap();
        match conflict {
            "swapped" => outcomes.swap(0, 1),
            "loser" => outcomes[1] = "Conflicting loser".into(),
            _ => {}
        }

        market["outcomes"] = serde_json::json!(to_string(&outcomes).unwrap());
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        let addr = start_mock_server(state).await;
        let (ctx, mut data_rx) = make_ws_ctx_with_gamma_base_url(&format!("http://{addr}"));
        for instrument in &instruments {
            cache_instrument_unchecked(&ctx.instruments, &ctx.subscriptions.token_meta, instrument);
            ctx.subscriptions
                .active_instrument_close_subs
                .insert(instrument.id());
            upsert_data_resolve_watch_entry_from_instrument(
                &ctx.resolve_poll_watchlist,
                instrument,
            );
        }

        if websocket {
            let MarketWsMessage::MarketResolved(mut message) =
                make_market_resolved(TEST_CONDITION_ID, &ids[0], &ids[1])
            else {
                unreachable!()
            };

            message.winning_outcome = outcomes[0].clone();
            handle_market_message(MarketWsMessage::MarketResolved(message), &ctx);
            wait_until_async(
                || async { ctx.task_group.as_ref().unwrap().all_finished() },
                StdDuration::from_secs(3),
            )
            .await;
        } else {
            let clob = PolymarketClobPublicClient::new(Some(format!("http://{addr}")), 5).unwrap();
            fetch_and_apply_resolutions_by_condition_ids(
                &ctx.gamma_client,
                &clob,
                &ctx.resolve_context(),
                &[TEST_CONDITION_ID.into()],
                ResolveBatchErrorMode::Continue,
                false,
                true,
            )
            .await;
        }

        let events = from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();
        let expected = conflict == "unchanged";
        assert_eq!(
            count_instrument_close_events(&events),
            if expected { 2 } else { 0 }
        );
        assert_eq!(
            ctx.subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID),
            expected
        );
        assert_eq!(
            ctx.resolve_poll_watchlist
                .read()
                .contains_key(TEST_CONDITION_ID),
            !expected
        );

        if !expected {
            assert!(events.is_empty());
        }
    }

    #[derive(Clone, Copy)]
    enum DeferredResolutionAction {
        Unsubscribe,
        Reset,
        Reconnect,
        Retire,
    }

    #[rstest]
    #[case::rejected(false)]
    #[case::accepted(true)]
    #[tokio::test]
    async fn automatic_poll_waits_for_pending_sibling_admission(#[case] accepted: bool) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let mut resolved = gamma_market_future_closed_fixture_value();
        resolved["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());

        let state = ScriptedAutoLoadServerState::new(
            vec![ScriptedAutoLoadReply::gated(
                serde_json::json!([gamma_market_recheck_fixture_value()]),
                release.clone(),
            )],
            vec![ScriptedAutoLoadReply::ok(serde_json::json!([
                resolved.clone()
            ]))],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.config.resolve_poll_enabled = true;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        client.connect().await.unwrap();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "pending-sibling-admission",
            move |_| accepted,
        )));
        let mut sibling = instruments_from_gamma_fixture(resolved)
            .into_iter()
            .find(|instrument| instrument.id() == fixture_no_instrument_id())
            .unwrap();

        if let InstrumentAny::BinaryOption(binary) = &mut sibling {
            binary.expiration_ns =
                UnixNanos::from(client.clock.get_time_ns().as_u64() - 1_000_000_000);
        }

        cache_instrument_unchecked(
            &client.instruments,
            &client.subscriptions.token_meta,
            &sibling,
        );
        upsert_resolve_watch_entry_from_instrument(
            &client.resolve_poll_watchlist,
            &sibling,
            PositionId::new("P-POLL-ADMISSION"),
        );
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async {
                state
                    .queries
                    .lock()
                    .iter()
                    .any(|query| query.closed.is_none())
            },
            StdDuration::from_secs(3),
        )
        .await;

        let mut events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            count_instrument_close_events(events) >= 1
        })
        .await;

        assert!(
            matches!(events.as_slice(), [DataEvent::Data(NautilusData::InstrumentStatus(status)), DataEvent::Data(NautilusData::InstrumentClose(close))]
            if status.instrument_id == sibling.id() && close.instrument_id == sibling.id())
        );

        let admission_started_at = client.clock.get_time_ns();
        release.add_permits(1);
        wait_until_async(
            || async {
                !client
                    .subscriptions
                    .active_instrument_close_subs
                    .contains(&fixture_yes_instrument_id())
            },
            StdDuration::from_secs(3),
        )
        .await;

        let admitted_id = fixture_yes_instrument_id();
        assert!(!client.instruments.contains_key(&admitted_id));
        assert!(!client.subscriptions.is_token_open(TEST_TOKEN_ID_YES));
        client.disconnect().await.unwrap();
        events.extend(std::iter::from_fn(|| data_rx.try_recv().ok()));

        if accepted {
            let [
                _,
                _,
                DataEvent::Data(NautilusData::Instrument(published)),
                DataEvent::Data(NautilusData::InstrumentStatus(status)),
                DataEvent::Data(NautilusData::InstrumentClose(close)),
            ] = events.as_slice()
            else {
                panic!("Expected admitted instrument, status and close events, was {events:?}");
            };

            let observed_at = status.ts_init;
            assert!(observed_at > admission_started_at);
            assert_eq!(published.id(), admitted_id);
            assert_eq!(status.instrument_id, published.id());
            assert_eq!(close.instrument_id, published.id());
            assert_eq!(published.ts_init(), observed_at);
            assert_eq!(published.ts_event(), observed_at);
            assert_eq!(crate::filters::market_closed(published), Some(true));
            assert_eq!(status.ts_event, observed_at);
            assert_eq!(close.ts_init, observed_at);
            assert_eq!(close.ts_event, observed_at);
        }

        assert_eq!(
            count_instrument_close_events(&events),
            1 + usize::from(accepted)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1 + usize::from(accepted)
        );
        assert!(client.deferred_resolutions.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
    }

    #[rstest]
    #[case::unsubscribe(DeferredResolutionAction::Unsubscribe)]
    #[case::reset(DeferredResolutionAction::Reset)]
    #[case::reconnect(DeferredResolutionAction::Reconnect)]
    #[case::retire(DeferredResolutionAction::Retire)]
    #[tokio::test]
    async fn deferred_resolution_respects_owner_lifecycle(
        #[case] action: DeferredResolutionAction,
    ) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let market = gamma_market_recheck_fixture_value();

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::gated(serde_json::json!([market.clone()]), release.clone()),
                ScriptedAutoLoadReply::ok(serde_json::json!([market.clone()])),
                ScriptedAutoLoadReply::ok(serde_json::json!([market])),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        // Zero debounce would let the auto-load task drain between the paired
        // resolution subscribes and misalign the positional scripted replies.
        client.config.auto_load_debounce_ms = 100;
        client.connect().await.unwrap();
        let instrument_id = fixture_yes_instrument_id();
        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;

        if matches!(action, DeferredResolutionAction::Retire) {
            let mut instrument =
                instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());

            if let InstrumentAny::BinaryOption(binary) = &mut instrument {
                binary.expiration_ns = UnixNanos::from(1);
                crate::filters::set_market_closed(binary, true);
            }

            cache_instrument_unchecked(
                &client.instruments,
                &client.subscriptions.token_meta,
                &instrument,
            );
        }

        let ctx = make_client_ws_ctx(&client);

        for _ in 0..2 {
            handle_market_message(
                make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
                &ctx,
            );
        }

        wait_until_async(
            || async {
                client.deferred_resolutions.contains_key(&instrument_id)
                    && !client.pending_resolutions.contains_key(TEST_CONDITION_ID)
            },
            StdDuration::from_secs(3),
        )
        .await;

        assert!(data_rx.try_recv().is_err());

        match action {
            DeferredResolutionAction::Unsubscribe => {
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
                assert!(client.deferred_resolutions.contains_key(&instrument_id));
                client
                    .unsubscribe_instrument_close(&UnsubscribeInstrumentClose::new(
                        instrument_id,
                        Some(client.client_id),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                    ))
                    .unwrap();
                assert!(client.deferred_resolutions.is_empty());
                release.add_permits(1);
            }
            DeferredResolutionAction::Reset => {
                client.reset().unwrap();
                release.add_permits(1);
                client.connect().await.unwrap();
            }
            DeferredResolutionAction::Reconnect => {
                client.disconnect().await.unwrap();
                release.add_permits(1);
                client.connect().await.unwrap();
            }
            DeferredResolutionAction::Retire => {
                client
                    .subscriptions
                    .retire_expired(client.clock.get_time_ns())
                    .await;
                release.add_permits(1);
            }
        }

        let expected_closes = usize::from(matches!(
            action,
            DeferredResolutionAction::Reconnect | DeferredResolutionAction::Retire
        ));

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(3), |events| {
            if expected_closes == 1 {
                count_instrument_close_events(events) == 1
            } else {
                state.completed_replies.load(Ordering::SeqCst) >= 1
            }
        })
        .await;

        client.disconnect().await.unwrap();

        assert_eq!(count_instrument_close_events(&events), expected_closes);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            expected_closes
        );
        assert!(client.deferred_resolutions.is_empty());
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
    #[case::rejected(false)]
    #[case::accepted(true)]
    #[tokio::test]
    async fn websocket_resolution_waits_for_instrument_filter_admission(#[case] accepted: bool) {
        let release = Arc::new(tokio::sync::Semaphore::new(0));

        let state = ScriptedAutoLoadServerState::new(
            vec![
                ScriptedAutoLoadReply::gated(
                    serde_json::json!([gamma_market_recheck_fixture_value()]),
                    release.clone(),
                ),
                ScriptedAutoLoadReply::ok(serde_json::json!(
                    [gamma_market_recheck_fixture_value()]
                )),
            ],
            vec![],
        );

        let addr = start_scripted_auto_load_test_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.auto_load_debounce_ms = 0;
        client.connect().await.unwrap();
        let filter_calls = Arc::new(AtomicUsize::new(0));
        let calls = filter_calls.clone();
        client.add_instrument_filter(Arc::new(crate::filters::PredicateFilter::new(
            "resolution-admission",
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                accepted
            },
        )));

        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        wait_until_async(
            || async { !state.queries.lock().is_empty() },
            StdDuration::from_secs(3),
        )
        .await;
        let ctx = make_client_ws_ctx(&client);
        handle_market_message(
            make_market_resolved(TEST_CONDITION_ID, TEST_TOKEN_ID_YES, TEST_TOKEN_ID_NO),
            &ctx,
        );
        wait_until_async(
            || async { !client.pending_resolutions.contains_key(TEST_CONDITION_ID) },
            StdDuration::from_secs(3),
        )
        .await;
        let early_events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
        assert_eq!(count_instrument_close_events(&early_events), 0);
        assert!(early_events.is_empty());

        release.add_permits(1);
        wait_until_async(
            || async {
                !client
                    .subscriptions
                    .active_instrument_close_subs
                    .contains(&fixture_yes_instrument_id())
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.disconnect().await.unwrap();
        let events = std::iter::from_fn(|| data_rx.try_recv().ok()).collect::<Vec<_>>();

        assert!(filter_calls.load(Ordering::SeqCst) > 0);
        assert_eq!(
            count_instrument_close_events(&events),
            usize::from(accepted)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            usize::from(accepted)
        );
        assert!(client.deferred_resolutions.is_empty());
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::open(false)]
    #[case::closed_auto_load(true)]
    #[tokio::test]
    async fn resolution_websocket_delivers_on_enabled_wire_and_unsubscribes(
        #[case] closed_auto_load: bool,
    ) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await = Some(if closed_auto_load {
            serde_json::json!([])
        } else {
            serde_json::json!([gamma_market_recheck_fixture_value()])
        });

        *state.resolution_on_subscribe.lock() = Some(
            serde_json::to_value(make_market_resolved(
                TEST_CONDITION_ID,
                TEST_TOKEN_ID_YES,
                TEST_TOKEN_ID_NO,
            ))
            .unwrap(),
        );
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.connect().await.unwrap();

        if closed_auto_load {
            *state.gamma_response.lock().await = Some(serde_json::json!([
                gamma_market_future_closed_fixture_value()
            ]));
        }

        let guard = client.subscriptions.ws_sub_mutex.clone().lock_owned().await;
        subscribe_test_resolution(&mut client, fixture_yes_instrument_id());
        drop(guard);

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            count_instrument_close_events(events) == 1
        })
        .await;

        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["operation"] == "unsubscribe")
            },
            StdDuration::from_secs(3),
        )
        .await;

        let payloads = state.market_payloads.lock().await.clone();
        client.disconnect().await.unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1
        );
        assert_eq!(count_instrument_close_events(&events), 1);
        assert!(payloads.iter().any(|payload| {
            payload["custom_feature_enabled"] == true
                && payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES])
        }));
        assert!(
            client
                .subscriptions
                .closed_condition_ids
                .lock()
                .contains(TEST_CONDITION_ID)
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
    }

    #[rstest]
    #[case::automatic(true)]
    #[case::manual_only(false)]
    #[tokio::test]
    async fn resolution_timeout_releases_wire_and_preserves_manual_recovery(
        #[case] polling: bool,
        #[values(false, true)] keep_quotes: bool,
    ) {
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.resolve_poll_enabled = polling;
        client.config.resolve_poll_interval_secs = 1;
        client.config.resolve_poll_grace_secs = 0;
        client.config.resolve_poll_max_wait_secs = 300;
        client.connect().await.unwrap();
        let instrument_id = fixture_yes_instrument_id();
        subscribe_test_resolution(&mut client, instrument_id);
        if keep_quotes {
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
        }

        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES]))
            },
            StdDuration::from_secs(3),
        )
        .await;

        {
            let mut entries = client.resolve_poll_watchlist.write();
            entries.get_mut(TEST_CONDITION_ID).unwrap().expiration_ns = UnixNanos::default();
        }

        wait_until_async(
            || async {
                client
                    .resolve_poll_watchlist
                    .read()
                    .get(&TEST_CONDITION_ID.to_string())
                    .unwrap()
                    .paused
            },
            StdDuration::from_secs(3),
        )
        .await;

        if !keep_quotes {
            wait_until_async(
                || async {
                    state
                        .market_payloads
                        .lock()
                        .await
                        .iter()
                        .any(|payload| payload["operation"] == "unsubscribe")
                },
                StdDuration::from_secs(3),
            )
            .await;
        }

        assert_eq!(
            client
                .subscriptions
                .ws_open_tokens
                .contains(&Ustr::from(TEST_TOKEN_ID_YES)),
            keep_quotes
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

        let mut market = gamma_market_future_closed_fixture_value();
        market["outcomePrices"] = Value::String("[\"1\",\"0\"]".to_string());
        *state.gamma_response.lock().await = Some(serde_json::json!([market]));
        client
            .request_data(RequestCustomData::new(
                client.client_id,
                DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        client.disconnect().await.unwrap();

        assert_eq!(count_instrument_close_events(&events), 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
                .count(),
            1
        );
        assert!(client.resolve_poll_watchlist.read().is_empty());
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert!(
            !client
                .subscriptions
                .active_quote_subs
                .contains(&instrument_id)
        );
    }

    #[rstest]
    #[case::data_only(false)]
    #[case::position_owned(true)]
    #[tokio::test]
    async fn resolution_unsubscribe_removes_data_owner_without_cached_instrument(
        #[case] position_owned: bool,
    ) {
        let state = TestServerState::default();
        let addr = start_mock_server(state.clone()).await;
        let (mut client, _data_rx) = create_test_client_with_new_markets(addr, true);
        client.ws_client.connect().await.unwrap();
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        client.instruments.insert(instrument_id, instrument.clone());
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
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES]))
            },
            StdDuration::from_secs(3),
        )
        .await;

        if position_owned {
            upsert_resolve_watch_entry_from_instrument(
                &client.resolve_poll_watchlist,
                &instrument,
                PositionId::new("P-1"),
            );
        }

        client.instruments.remove(&instrument_id);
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
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["operation"] == "unsubscribe")
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.disconnect().await.unwrap();

        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned();
        assert_eq!(watch.is_some(), position_owned);
        assert!(client.subscriptions.ws_open_tokens.is_empty());

        if let Some(watch) = watch {
            let tracked = watch.tracked.get(TEST_TOKEN_ID_YES).unwrap();
            assert!(!tracked.has_data_subscription);
            assert_eq!(tracked.open_position_ids.len(), 1);
        }
    }

    #[rstest]
    #[case::remove_status(true)]
    #[case::remove_close(false)]
    #[tokio::test]
    async fn resolution_unsubscribe_preserves_the_other_event_type(
        #[case] remove_status: bool,
        #[values(false, true)] evict_cache: bool,
    ) {
        let state = TestServerState::default();
        let addr = start_mock_server(state).await;
        let (mut client, mut data_rx) = create_test_client(addr);
        let instrument = instrument_from_gamma_fixture(gamma_market_recheck_fixture_value());
        let instrument_id = instrument.id();
        client.instruments.insert(instrument_id, instrument);
        subscribe_test_resolution(&mut client, instrument_id);
        if evict_cache {
            client.instruments.remove(&instrument_id);
        }

        if remove_status {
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
        } else {
            client
                .unsubscribe_instrument_close(&UnsubscribeInstrumentClose::new(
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

        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned()
            .unwrap();
        assert!(
            watch
                .tracked
                .get(TEST_TOKEN_ID_YES)
                .unwrap()
                .has_data_subscription
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_status_subs
                .contains(&instrument_id),
            !remove_status
        );
        assert_eq!(
            client
                .subscriptions
                .active_instrument_close_subs
                .contains(&instrument_id),
            remove_status
        );

        apply_condition_resolution(
            &client.resolution_context(),
            TEST_CONDITION_ID,
            TEST_TOKEN_ID_YES,
            "Yes",
        )
        .await;
        let mut statuses = 0;
        let mut closes = 0;

        while let Ok(event) = data_rx.try_recv() {
            match event {
                DataEvent::Data(NautilusData::InstrumentStatus(status)) => {
                    assert_eq!(status.instrument_id, instrument_id);
                    statuses += 1;
                }
                DataEvent::Data(NautilusData::InstrumentClose(close)) => {
                    assert_eq!(close.instrument_id, instrument_id);
                    assert_eq!(close.close_price.as_decimal(), rust_decimal::Decimal::ONE);
                    closes += 1;
                }
                _ => {}
            }
        }

        assert_eq!(statuses, usize::from(!remove_status));
        assert_eq!(closes, usize::from(remove_status));
        assert!(client.resolve_poll_watchlist.read().is_empty());
    }

    #[tokio::test]
    async fn manual_resolution_selection_pauses_and_releases_wire() {
        let state = TestServerState::default();
        *state.gamma_response.lock().await =
            Some(serde_json::json!([gamma_market_recheck_fixture_value()]));
        let addr = start_mock_server(state.clone()).await;
        let (mut client, mut data_rx) = create_test_client_with_new_markets(addr, true);
        client.config.resolve_poll_enabled = true;
        let instrument_id = fixture_yes_instrument_id();
        // Connect only the transport, without starting the automatic poll task
        client.ws_client.connect().await.unwrap();
        subscribe_test_resolution(&mut client, instrument_id);
        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["assets_ids"] == serde_json::json!([TEST_TOKEN_ID_YES]))
            },
            StdDuration::from_secs(3),
        )
        .await;

        {
            let mut entries = client.resolve_poll_watchlist.write();
            entries.get_mut(TEST_CONDITION_ID).unwrap().expiration_ns = UnixNanos::default();
        }

        client
            .request_data(RequestCustomData::new(
                client.client_id,
                DataType::new(RESOLVE_REQUEST_TYPE_NAME, None, None),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        let events = collect_events_until(&mut data_rx, StdDuration::from_secs(5), |events| {
            events.iter().any(is_resolve_response)
        })
        .await;

        wait_until_async(
            || async {
                state
                    .market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload["operation"] == "unsubscribe")
            },
            StdDuration::from_secs(3),
        )
        .await;

        client.disconnect().await.unwrap();

        let watch = client
            .resolve_poll_watchlist
            .read()
            .get(&TEST_CONDITION_ID.to_string())
            .cloned()
            .unwrap();
        assert!(watch.paused);
        assert_eq!(watch.expiration_ns, UnixNanos::default());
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
        assert!(client.subscriptions.ws_open_tokens.is_empty());
        assert_eq!(count_instrument_close_events(&events), 0);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, DataEvent::Data(NautilusData::InstrumentStatus(_))))
        );
    }
}
