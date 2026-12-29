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
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use dashmap::DashMap;
use nautilus_common::{
    live::{dst::time, runner::try_get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent,
        execution::{GenerateOrderStatusReports, ModifyOrder},
    },
};
use nautilus_core::{
    UnixNanos,
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{ExecutionClientCore, ExecutionEventEmitter, task::TaskSpawner};
use nautilus_model::{
    enums::{OrderType, PositionSide, TimeInForce},
    events::OrderDeniedReason,
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Price, Quantity},
};
use rust_decimal::Decimal;
use zeroize::Zeroizing;

use super::{
    LOG_TARGET, LighterExecutionClient,
    orders::{is_grouped_order, unsupported_order_type_denial},
    recovery::record_child_order_fills,
    reports::{
        LighterReportClient, format_between_timestamps, outside_report_window,
        record_settlement_if_owned,
    },
    stream::emit_lighter_position_reports,
};
use crate::{
    collateral::{CollateralOrderKey, CollateralOrderUpdate},
    common::{
        credential::Credential,
        enums::{
            LighterMarketStatus, LighterOrderStatus, LighterOrderTimeInForce, LighterProductType,
            LighterTradeType, order_side_from_is_ask,
        },
        parse::parse_optional_millis_to_nanos,
        symbol::{
            MARKET_ID_INFO_KEY, MarketRegistry, binary_option_market_id_from_instrument_id,
            product_type_from_instrument_id,
        },
    },
    config::LighterBinaryOptionsConfig,
    http::{
        client::{LIGHTER_REST_PAGE_SIZE, LighterHttpClient},
        models::{
            LighterAccountDetail, LighterBinaryOptionMarketStats, LighterBinaryOptionPosition,
            LighterBinaryOptionPositions, LighterOrder, LighterTrade, parse_taker_delay_ms,
        },
        parse::BinaryOptionBookLifecycle,
        query::{
            LighterAccountInactiveOrdersQuery, LighterOrderMarketType, LighterSortDirection,
            LighterTradeMarketType, LighterTradeSortBy, LighterTradesQuery,
        },
    },
    signing::auth_token::build_auth_token_for,
    websocket::{
        client::LighterWebSocketClient,
        dispatch::{
            LIGHTER_INSTRUMENT_CACHE, MAX_RECONCILIATION_PAGES, PositionSnapshotCoverage,
            WsDispatchState,
        },
        parse::{
            binary_option_full_payout, binary_option_settlement_cap, parse_optional_order_timestamp,
        },
    },
};

const BINARY_OPTIONS_STARTUP_RECOVERY_TIMEOUT: Duration = Duration::from_secs(10);

const BINARY_OPTIONS_STARTUP_HISTORY_MAX_PAGES: usize = 5;

// Default Lighter Core mainnet taker delay when event metadata sets no ActiveDelay
const BINARY_OPTION_DEFAULT_TAKER_DELAY_MS: u64 = 140;

// Defensive ceiling on venue- or metadata-supplied taker-delay headroom (operator max is 5s)
pub(super) const MAX_TAKER_DELAY_MS: u64 = 15_000;

const BINARY_OPTION_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

impl LighterExecutionClient {
    pub(super) async fn recover_account_binary_options(
        &self,
        detail: Option<&LighterAccountDetail>,
    ) {
        if self.binary_options_config().is_none() {
            return;
        }

        let mut missing_ids = Vec::new();

        match detail.and_then(|detail| detail.bo_positions.as_ref()) {
            Some(LighterBinaryOptionPositions::Positions(positions)) => {
                self.dispatch.bo_collateral.apply_positions(positions, true);

                for pos in positions {
                    if pos.market_id > 0 && self.registry.instrument_id(pos.market_id).is_none() {
                        missing_ids.push(pos.market_id);
                    }
                }
            }
            Some(LighterBinaryOptionPositions::Malformed(_)) => {
                log::warn!(
                    target: LOG_TARGET, "Lighter account detail returned malformed bo_positions; skipping binary option position recovery",
                );
            }
            None => {}
        }

        let Some(credential) = self.credential.as_ref() else {
            return;
        };

        let data_sender = try_get_data_event_sender();
        let result = time::timeout(
            BINARY_OPTIONS_STARTUP_RECOVERY_TIMEOUT,
            self.recover_account_binary_options_inner(
                credential,
                data_sender.as_ref(),
                &mut missing_ids,
            ),
        )
        .await;

        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                log::warn!(
                    target: LOG_TARGET, "Failed to recover Lighter binary option instruments during connect: {e:?}",
                );
            }
            Err(_) => {
                log::warn!(target: LOG_TARGET, "Timed out recovering Lighter binary option instruments during connect");
            }
        }
    }

    async fn recover_account_binary_options_inner(
        &self,
        credential: &Credential,
        data_sender: Option<&EventSender<DataEvent>>,
        missing_ids: &mut Vec<i64>,
    ) -> anyhow::Result<()> {
        // Recover known held bo_positions markets first so slow history probes cannot starve them.
        if !missing_ids.is_empty() {
            if let Err(e) = recover_binary_option_markets(
                &self.http_client,
                &self.registry,
                &self.ws_client,
                data_sender,
                Some(&self.binary_option_state),
                missing_ids,
                None,
                None,
            )
            .await
            {
                log::warn!(
                    target: LOG_TARGET, "Failed to recover held Lighter binary option markets during connect: {e:?}",
                );
            }

            missing_ids.clear();
        }

        if let Ok(auth) = build_auth_token_for(credential) {
            self.seed_bo_markets_from_inactive_orders(credential, &auth, missing_ids)
                .await;
            self.seed_bo_markets_from_trades(credential, &auth, missing_ids)
                .await;
        }

        if missing_ids.is_empty() {
            return Ok(());
        }

        recover_binary_option_markets(
            &self.http_client,
            &self.registry,
            &self.ws_client,
            data_sender,
            Some(&self.binary_option_state),
            missing_ids,
            None,
            None,
        )
        .await
    }

    async fn seed_bo_markets_from_inactive_orders(
        &self,
        credential: &Credential,
        auth: &SecretString,
        missing_ids: &mut Vec<i64>,
    ) {
        let mut cursor: Option<String> = None;
        let mut seen_cursors = AHashSet::new();

        for _ in 0..BINARY_OPTIONS_STARTUP_HISTORY_MAX_PAGES {
            let inactive_query = Zeroizing::new(LighterAccountInactiveOrdersQuery {
                authorization: None,
                auth: Some(auth.clone()),
                account_index: credential.account_index(),
                market_id: None,
                market_type: Some(LighterOrderMarketType::BinaryOptions),
                ask_filter: None,
                between_timestamps: None,
                cursor: cursor.clone(),
                limit: LIGHTER_REST_PAGE_SIZE,
            });

            let Ok(inactive) = self
                .http_client
                .get_account_inactive_orders(&inactive_query)
                .await
            else {
                return;
            };

            for order in &inactive.orders {
                if order.market_index > 0
                    && self.registry.instrument_id(order.market_index).is_none()
                {
                    missing_ids.push(order.market_index);
                }
            }

            match inactive.next_cursor {
                Some(next) if !next.is_empty() && seen_cursors.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
    }

    async fn seed_bo_markets_from_trades(
        &self,
        credential: &Credential,
        auth: &SecretString,
        missing_ids: &mut Vec<i64>,
    ) {
        let mut cursor: Option<String> = None;
        let mut seen_cursors = AHashSet::new();

        for _ in 0..BINARY_OPTIONS_STARTUP_HISTORY_MAX_PAGES {
            let trades_query = Zeroizing::new(LighterTradesQuery {
                authorization: None,
                auth: Some(auth.clone()),
                account_index: Some(credential.account_index()),
                market_id: None,
                sort_by: LighterTradeSortBy::Timestamp,
                sort_dir: Some(LighterSortDirection::Desc),
                cursor: cursor.clone(),
                limit: LIGHTER_REST_PAGE_SIZE,
                ..Default::default()
            });

            let Ok(trades) = self.http_client.get_trades(&trades_query).await else {
                return;
            };

            for trade in &trades.trades {
                if is_binary_option_settlement_trade(&self.registry, trade) {
                    record_settlement_if_owned(
                        &self.dispatch,
                        trade,
                        Some(credential.account_index()),
                    );
                }

                if is_binary_option_trade(trade)
                    && trade.market_id > 0
                    && self.registry.instrument_id(trade.market_id).is_none()
                {
                    missing_ids.push(trade.market_id);
                }
            }

            match trades.next_cursor {
                Some(next) if !next.is_empty() && seen_cursors.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
    }

    pub(super) async fn recover_startup_bo_markets(
        &self,
        startup_markets: &AHashSet<InstrumentId>,
    ) {
        if self.binary_options_config().is_none() {
            return;
        }

        let data_sender = try_get_data_event_sender();

        for &instrument_id in startup_markets {
            recover_binary_option_instrument_if_needed(
                &self.http_client,
                &self.registry,
                &self.ws_client,
                data_sender.as_ref(),
                Some(&self.binary_option_state),
                instrument_id,
                None,
            )
            .await;
        }
    }

    pub(super) fn validate_binary_option_market(
        &self,
        instrument: &InstrumentAny,
    ) -> anyhow::Result<BinaryOptionMarketState> {
        anyhow::ensure!(
            self.binary_options_config().is_some(),
            "Lighter execution client requires `binary_options` configuration to submit or modify binary option orders ({})",
            instrument.id(),
        );

        let state = self
            .binary_option_state
            .resolve(instrument)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Lighter binary option market state unavailable for {}",
                    instrument.id(),
                )
            })?;

        let now_ms = self.clock.get_time_ms() as i64;
        validate_binary_option_tradable(instrument, &state, now_ms)?;
        Ok(state)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "BO position snapshot updates collateral, dispatch state, payout filter, and emitter"
)]
pub(super) fn handle_ws_bo_position_snapshot(
    reports: Vec<PositionStatusReport>,
    positions: &[LighterBinaryOptionPosition],
    closed_market_ids: &[i64],
    skipped_market_ids: &[i64],
    binary_option_state: &BinaryOptionExecutionState,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    now: UnixNanos,
) {
    dispatch
        .bo_collateral
        .apply_positions_with_skipped(positions, true, skipped_market_ids);

    for report in &reports {
        if let Some(idx) = registry.market_index(&report.instrument_id) {
            dispatch.note_active_market(idx);
        }
    }

    let retained_positions: Vec<InstrumentId> = skipped_market_ids
        .iter()
        .filter_map(|market_id| registry.instrument_id(*market_id))
        .filter(|id| is_binary_option_instrument(*id))
        .collect();
    let closed_positions: Vec<InstrumentId> = closed_market_ids
        .iter()
        .filter_map(|market_id| registry.instrument_id(*market_id))
        .filter(|id| is_binary_option_instrument(*id))
        .collect();
    let removed =
        dispatch.replace_bo_position_snapshot(&reports, &retained_positions, skipped_market_ids);
    let mut flat_emissions: Vec<InstrumentId> = removed
        .into_iter()
        .chain(closed_positions)
        .collect::<AHashSet<_>>()
        .into_iter()
        .filter(|&id| !is_binary_option_in_payout(binary_option_state, dispatch, registry, id, now))
        .collect();
    flat_emissions.sort_unstable();
    log::debug!(
        target: LOG_TARGET, "Lighter binary option position snapshot: positions={}, closed_markets={}, skipped_markets={}, removed={}",
        reports.len(),
        closed_market_ids.len(),
        skipped_market_ids.len(),
        flat_emissions.len(),
    );
    emit_lighter_position_reports(reports, flat_emissions, emitter, account_id, now);
}

#[expect(
    clippy::too_many_arguments,
    reason = "BO position update updates collateral, dispatch state, payout filter, and emitter"
)]
pub(super) fn handle_ws_bo_position_update(
    reports: Vec<PositionStatusReport>,
    positions: &[LighterBinaryOptionPosition],
    closed_market_ids: &[i64],
    skipped_market_ids: &[i64],
    binary_option_state: &BinaryOptionExecutionState,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    now: UnixNanos,
) {
    dispatch.bo_collateral.apply_positions(positions, false);

    let mut covered_market_ids = closed_market_ids.to_vec();

    for report in &reports {
        if let Some(market_id) = registry.market_index(&report.instrument_id) {
            dispatch.note_active_market(market_id);
            covered_market_ids.push(market_id);
        }
    }

    let closed_positions: Vec<InstrumentId> = closed_market_ids
        .iter()
        .filter_map(|market_id| registry.instrument_id(*market_id))
        .filter(|id| is_binary_option_instrument(*id))
        .collect();
    let removed = dispatch.apply_bo_position_update(
        &reports,
        &closed_positions,
        &covered_market_ids,
        skipped_market_ids,
    );
    let mut flat_emissions: Vec<InstrumentId> = removed
        .into_iter()
        .chain(closed_positions)
        .collect::<AHashSet<_>>()
        .into_iter()
        .filter(|&id| !is_binary_option_in_payout(binary_option_state, dispatch, registry, id, now))
        .collect();
    flat_emissions.sort_unstable();
    log::debug!(
        target: LOG_TARGET, "Lighter binary option position update: positions={}, closed_markets={}, skipped_markets={}, removed={}",
        reports.len(),
        closed_market_ids.len(),
        skipped_market_ids.len(),
        flat_emissions.len(),
    );
    emit_lighter_position_reports(reports, flat_emissions, emitter, account_id, now);
}

async fn refresh_binary_option_markets(
    http_client: &LighterHttpClient,
    registry: &MarketRegistry,
    ws_client: &LighterWebSocketClient,
    binary_option_state: &BinaryOptionExecutionState,
    bo_config: &LighterBinaryOptionsConfig,
    clock: &'static AtomicTime,
) -> anyhow::Result<usize> {
    let mut seen_market_ids = AHashSet::new();
    let mut count = apply_refreshed_binary_option_batch(
        http_client,
        registry,
        ws_client,
        binary_option_state,
        bo_config,
        clock,
        &mut seen_market_ids,
    )
    .await?;

    // Refresh any non-settled recovered markets registered outside the discovery filters
    let missing_ids: Vec<i64> = binary_option_state
        .markets
        .iter()
        .filter(|entry| {
            entry.market_id > 0
                && entry.status != LighterMarketStatus::Settled
                && !seen_market_ids.contains(&entry.market_id)
        })
        .map(|entry| entry.market_id)
        .collect();

    if let Some(recovery_config) = LighterBinaryOptionsConfig::for_recovery_market_ids(&missing_ids)
    {
        count += apply_refreshed_binary_option_batch(
            http_client,
            registry,
            ws_client,
            binary_option_state,
            &recovery_config,
            clock,
            &mut seen_market_ids,
        )
        .await?;
    }

    Ok(count)
}

async fn apply_refreshed_binary_option_batch(
    http_client: &LighterHttpClient,
    registry: &MarketRegistry,
    ws_client: &LighterWebSocketClient,
    binary_option_state: &BinaryOptionExecutionState,
    config: &LighterBinaryOptionsConfig,
    clock: &'static AtomicTime,
    seen_market_ids: &mut AHashSet<i64>,
) -> anyhow::Result<usize> {
    let requested_at = clock.get_time_ns();
    let rest_fetch_epoch = binary_option_state.current_epoch();
    let events = http_client
        .fetch_binary_option_events(config)
        .await
        .context("failed to refresh Lighter binary option events")?;
    let parsed = http_client.parse_binary_option_events_with_lifecycle_at(
        &events,
        Some(config),
        false,
        requested_at,
    )?;
    let count = parsed.len();
    let data_sender = try_get_data_event_sender();

    for (instrument, lifecycle) in parsed {
        seen_market_ids.insert(lifecycle.market_id);

        if !binary_option_state.record_lifecycle(
            &instrument,
            lifecycle,
            requested_at,
            rest_fetch_epoch,
        ) {
            continue;
        }

        LighterExecutionClient::apply_instrument(registry, ws_client, instrument.clone());
        if let Some(sender) = &data_sender {
            let _ = sender.send(DataEvent::Data(instrument.into()));
        }
    }

    Ok(count)
}

pub(super) fn spawn_binary_option_reconnect_refresh(
    bo_config: Option<&LighterBinaryOptionsConfig>,
    http_client: &LighterHttpClient,
    registry: &Arc<MarketRegistry>,
    ws_client: &LighterWebSocketClient,
    binary_option_state: &BinaryOptionExecutionState,
    clock: &'static AtomicTime,
    pending_tasks: &TaskSpawner,
) {
    let Some(bo_config) = bo_config.cloned() else {
        return;
    };

    let http_client = http_client.clone();
    let registry = Arc::clone(registry);
    let ws_client = ws_client.clone();
    let binary_option_state = binary_option_state.clone();

    let _ = pending_tasks.spawn(async move {
        if let Err(e) = refresh_binary_option_markets(
            &http_client,
            &registry,
            &ws_client,
            &binary_option_state,
            &bo_config,
            clock,
        )
        .await
        {
            log::warn!(target: LOG_TARGET, "Failed to refresh Lighter binary option events after reconnect: {e:#}");
        }
    });
}

pub(super) fn spawn_binary_option_periodic_refresh(client: &LighterExecutionClient) {
    let Some(bo_config) = client.binary_options_config().cloned() else {
        return;
    };

    let http_client = client.http_client.clone();
    let registry = Arc::clone(&client.registry);
    let ws_client = client.ws_client.clone();
    let binary_option_state = client.binary_option_state.clone();
    let clock = client.clock;
    let cancellation_token = client.cancellation_token.clone();

    if let Err(e) = client.pending_tasks.spawn(async move {
        loop {
            tokio::select! {
                biased;
                () = cancellation_token.cancelled() => return,
                () = time::sleep(BINARY_OPTION_REFRESH_INTERVAL) => {}
            }

            if let Err(e) = refresh_binary_option_markets(
                &http_client,
                &registry,
                &ws_client,
                &binary_option_state,
                &bo_config,
                clock,
            )
            .await
            {
                log::warn!(target: LOG_TARGET, "Failed periodic Lighter binary option events refresh: {e:#}");
            }
        }
    }) {
        log::warn!(target: LOG_TARGET, "Skipping Lighter binary option periodic refresh task: {e}");
    }
}

impl LighterExecutionClient {
    pub(super) fn invalidate_settled_bo_positions(
        &self,
        position_reports: &mut Vec<PositionStatusReport>,
        position_coverage: &mut PositionSnapshotCoverage,
    ) {
        let mut settled_markets = Vec::new();
        position_reports.retain(|report| {
            if !is_binary_option_settled(
                Some(&self.binary_option_state),
                &self.dispatch,
                &self.registry,
                report.instrument_id,
            ) {
                return true;
            }

            if let Some(market_id) = self.registry.market_index(&report.instrument_id) {
                settled_markets.push(market_id);
            }

            false
        });

        for market_id in settled_markets {
            position_coverage.mark_market_skipped(market_id, true);
        }
    }

    pub(super) fn withhold_late_uncached_bo_reports(
        &self,
        pre_existing_bo_ids: &AHashSet<InstrumentId>,
        order_reports: &mut Vec<OrderStatusReport>,
        fill_reports: &mut Vec<FillReport>,
        position_reports: &mut Vec<PositionStatusReport>,
        position_coverage: &mut PositionSnapshotCoverage,
    ) -> bool {
        let cache = self.core.cache();

        let late_uncached: AHashSet<InstrumentId> = order_reports
            .iter()
            .map(|report| report.instrument_id)
            .chain(fill_reports.iter().map(|report| report.instrument_id))
            .chain(position_reports.iter().map(|report| report.instrument_id))
            .filter(|id| {
                is_binary_option_instrument(*id)
                    && !pre_existing_bo_ids.contains(id)
                    && cache.instrument(id).is_none()
            })
            .collect();

        drop(cache);

        if late_uncached.is_empty() {
            return true;
        }

        order_reports.retain(|report| !late_uncached.contains(&report.instrument_id));
        fill_reports.retain(|report| !late_uncached.contains(&report.instrument_id));
        position_reports.retain(|report| !late_uncached.contains(&report.instrument_id));

        for id in &late_uncached {
            if let Some(market_id) = self.registry.market_index(id) {
                position_coverage.mark_market_skipped(market_id, true);
            }
        }

        log::warn!(
            target: LOG_TARGET, "Withholding startup mass status reports for {} late-discovered binary option instrument(s) pending node cache delivery",
            late_uncached.len(),
        );
        false
    }

    // Settlement replays this history with its payout, so mass status must not apply it first
    pub(super) fn withhold_payout_bo_reports(
        &self,
        order_reports: &mut Vec<OrderStatusReport>,
        fill_reports: &mut Vec<FillReport>,
        position_reports: &[PositionStatusReport],
        payout_check_ts: UnixNanos,
    ) {
        let open_positions = open_bo_positions(position_reports);

        let withheld: AHashSet<_> = order_reports
            .iter()
            .map(|report| report.instrument_id)
            .chain(fill_reports.iter().map(|report| report.instrument_id))
            .filter(|id| {
                !open_positions.contains(id)
                    && is_binary_option_in_payout(
                        &self.binary_option_state,
                        &self.dispatch,
                        &self.registry,
                        *id,
                        payout_check_ts,
                    )
            })
            .collect();

        fill_reports.retain(|report| !withheld.contains(&report.instrument_id));
        order_reports.retain(|report| {
            report.filled_qty.is_zero() || !withheld.contains(&report.instrument_id)
        });
    }

    pub(super) fn reconcile_unbounded_bo_mass_status(
        &self,
        order_reports: &mut Vec<OrderStatusReport>,
        fill_reports: &mut Vec<FillReport>,
        position_reports: &mut Vec<PositionStatusReport>,
        position_coverage: &PositionSnapshotCoverage,
        ts_init: UnixNanos,
        payout_check_ts: UnixNanos,
    ) -> bool {
        let open_positions = open_bo_positions(position_reports);
        let mut uncovered_active = AHashSet::new();

        let should_withhold_history = |id: InstrumentId, uncovered: &mut AHashSet<InstrumentId>| {
            if !is_binary_option_instrument(id) || open_positions.contains(&id) {
                return false;
            }

            let covered = self
                .registry
                .market_index(&id)
                .is_some_and(|market_id| position_coverage.covers_market(market_id, true));

            if !covered {
                uncovered.insert(id);
                return true;
            }

            false
        };

        fill_reports
            .retain(|report| !should_withhold_history(report.instrument_id, &mut uncovered_active));
        order_reports.retain(|report| {
            report.filled_qty.is_zero()
                || !should_withhold_history(report.instrument_id, &mut uncovered_active)
        });

        let touched_bo = order_reports
            .iter()
            .map(|report| report.instrument_id)
            .chain(fill_reports.iter().map(|report| report.instrument_id))
            .filter(|id| is_binary_option_instrument(*id));

        let flats_complete = self.add_flat_mass_status_positions(
            position_reports,
            position_coverage,
            touched_bo,
            ts_init,
            payout_check_ts,
        );

        uncovered_active.is_empty() && flats_complete
    }
}

fn open_bo_positions(position_reports: &[PositionStatusReport]) -> AHashSet<InstrumentId> {
    position_reports
        .iter()
        .filter(|report| {
            report.position_side != PositionSide::Flat
                && is_binary_option_instrument(report.instrument_id)
        })
        .map(|report| report.instrument_id)
        .collect()
}

pub(super) fn is_binary_option_trade(trade: &LighterTrade) -> bool {
    trade.market_kind.is_some_and(|kind| {
        kind.as_str()
            .eq_ignore_ascii_case(LighterTradeMarketType::BinaryOptions.as_ref())
    })
}

pub(super) fn is_binary_option_order(order: &LighterOrder) -> bool {
    order.market_kind.is_some_and(|kind| {
        kind.as_str()
            .eq_ignore_ascii_case(LighterTradeMarketType::BinaryOptions.as_ref())
    })
}

pub(super) fn is_binary_option_settlement_trade(
    registry: &MarketRegistry,
    trade: &LighterTrade,
) -> bool {
    trade.trade_type == LighterTradeType::MarketSettlement
        && (is_binary_option_trade(trade) || is_binary_option_market(registry, trade.market_id))
}

pub(super) fn scope_includes_market_id(
    registry: &MarketRegistry,
    scope: &AHashSet<InstrumentId>,
    market_id: i64,
) -> bool {
    scope.iter().any(|id| {
        id.venue == registry.venue()
            && registry
                .market_index(id)
                .or_else(|| binary_option_market_id_from_instrument_id(id))
                == Some(market_id)
    })
}

pub(super) async fn recover_binary_option_instrument_if_needed(
    http_client: &LighterHttpClient,
    registry: &MarketRegistry,
    ws_client: &LighterWebSocketClient,
    data_sender: Option<&EventSender<DataEvent>>,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    instrument_id: InstrumentId,
    local_instruments: Option<&mut AHashMap<InstrumentId, InstrumentAny>>,
) {
    if instrument_id.venue != registry.venue() {
        return;
    }

    let Some(market_id) = binary_option_market_id_from_instrument_id(&instrument_id) else {
        return;
    };

    let needs_registry = registry.market_index(&instrument_id).is_none();
    let needs_local = local_instruments
        .as_deref()
        .is_some_and(|local| !local.contains_key(&instrument_id));

    if !needs_registry && !needs_local {
        return;
    }

    let Some(recovery_config) = LighterBinaryOptionsConfig::for_recovery_market_ids(&[market_id])
    else {
        return;
    };

    let requested_at = get_atomic_clock_realtime().get_time_ns();
    let rest_fetch_epoch = binary_option_state.map_or(0, BinaryOptionExecutionState::current_epoch);

    let events = match http_client
        .fetch_binary_option_events(&recovery_config)
        .await
    {
        Ok(events) => events,
        Err(e) => {
            log::warn!(target: LOG_TARGET, "Failed to recover Lighter binary option instrument {instrument_id}: {e:?}");
            return;
        }
    };

    let parsed = match http_client.parse_binary_option_events_with_lifecycle_at(
        &events,
        Some(&recovery_config),
        false,
        requested_at,
    ) {
        Ok(parsed) => parsed,
        Err(e) => {
            log::warn!(target: LOG_TARGET, "Failed to parse Lighter binary option instrument {instrument_id}: {e:?}");
            return;
        }
    };

    let Some((instrument, lifecycle)) = parsed
        .into_iter()
        .find(|(instrument, _)| instrument.id() == instrument_id)
    else {
        return;
    };

    if let Some(state) = binary_option_state {
        state.record_lifecycle(&instrument, lifecycle, requested_at, rest_fetch_epoch);
    }

    LighterExecutionClient::apply_instrument(registry, ws_client, instrument.clone());
    let fallback_sender;

    let sender = match data_sender {
        Some(sender) => Some(sender),
        None => {
            fallback_sender = try_get_data_event_sender();
            fallback_sender.as_ref()
        }
    };

    if let Some(sender) = sender {
        let data = instrument.clone().into();
        let _ = sender.send(DataEvent::Data(data));
    }

    if let Some(local) = local_instruments {
        local.insert(instrument_id, instrument);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "market recovery updates registry, ws cache, lifecycle state, and optional local map"
)]
pub(super) async fn recover_binary_option_markets(
    http_client: &LighterHttpClient,
    registry: &MarketRegistry,
    ws_client: &LighterWebSocketClient,
    data_sender: Option<&EventSender<DataEvent>>,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    market_ids: &[i64],
    allowed_ids: Option<&AHashSet<InstrumentId>>,
    mut local_instruments: Option<&mut AHashMap<InstrumentId, InstrumentAny>>,
) -> anyhow::Result<()> {
    let Some(recovery_config) = LighterBinaryOptionsConfig::for_recovery_market_ids(market_ids)
    else {
        return Ok(());
    };

    let requested_at = get_atomic_clock_realtime().get_time_ns();
    let rest_fetch_epoch = binary_option_state.map_or(0, BinaryOptionExecutionState::current_epoch);
    let events = http_client
        .fetch_binary_option_events(&recovery_config)
        .await?;
    let parsed = http_client.parse_binary_option_events_with_lifecycle_at(
        &events,
        Some(&recovery_config),
        false,
        requested_at,
    )?;
    let fallback_sender;

    let sender = match data_sender {
        Some(sender) => Some(sender),
        None => {
            fallback_sender = try_get_data_event_sender();
            fallback_sender.as_ref()
        }
    };

    for (instrument, lifecycle) in parsed {
        let id = instrument.id();

        if allowed_ids.is_some_and(|ids| !ids.contains(&id)) {
            continue;
        }

        if let Some(state) = binary_option_state {
            state.record_lifecycle(&instrument, lifecycle, requested_at, rest_fetch_epoch);
        }

        LighterExecutionClient::apply_instrument(registry, ws_client, instrument.clone());
        if let Some(sender) = sender {
            let data = instrument.clone().into();
            let _ = sender.send(DataEvent::Data(data));
        }

        if let Some(local) = local_instruments.as_deref_mut() {
            local.insert(id, instrument);
        }
    }

    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "fill pagination passes scope, time bounds, and dedup state for on-demand recovery"
)]
pub(super) async fn recover_missing_bo_trade_markets(
    http_client: &LighterHttpClient,
    registry: &MarketRegistry,
    ws_client: &LighterWebSocketClient,
    data_sender: Option<&EventSender<DataEvent>>,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    trades: &[LighterTrade],
    instruments: &mut AHashMap<InstrumentId, InstrumentAny>,
    attempted: &mut AHashSet<i64>,
    scope: Option<&AHashSet<InstrumentId>>,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) {
    let mut missing_bo_ids = Vec::new();

    for trade in trades {
        if !is_binary_option_trade(trade) || trade.market_id <= 0 {
            continue;
        }

        if scope.is_some_and(|ids| !scope_includes_market_id(registry, ids, trade.market_id)) {
            continue;
        }

        let outside_window = parse_optional_millis_to_nanos(trade.timestamp)
            .ok()
            .flatten()
            .is_some_and(|ts| outside_report_window(ts, start, end));

        if outside_window {
            continue;
        }

        let missing_instrument = match registry.instrument_id(trade.market_id) {
            Some(id) => !instruments.contains_key(&id),
            None => true,
        };

        if missing_instrument && attempted.insert(trade.market_id) {
            missing_bo_ids.push(trade.market_id);
        }
    }

    if !missing_bo_ids.is_empty()
        && let Err(e) = recover_binary_option_markets(
            http_client,
            registry,
            ws_client,
            data_sender,
            binary_option_state,
            &missing_bo_ids,
            scope,
            Some(instruments),
        )
        .await
    {
        log::warn!(target: LOG_TARGET, "Failed to recover Lighter binary option instruments for fill history: {e:?}",);
    }
}

pub(super) fn is_binary_option_instrument(instrument_id: InstrumentId) -> bool {
    product_type_from_instrument_id(&instrument_id) == Some(LighterProductType::BinaryOptions)
}

pub(super) fn is_binary_option_market(registry: &MarketRegistry, market_id: i64) -> bool {
    registry
        .instrument_id(market_id)
        .is_some_and(is_binary_option_instrument)
}

fn is_binary_option_settled(
    binary_option_state: Option<&BinaryOptionExecutionState>,
    dispatch: &WsDispatchState,
    registry: &MarketRegistry,
    instrument_id: InstrumentId,
) -> bool {
    if !is_binary_option_instrument(instrument_id) {
        return false;
    }

    let market_id = registry
        .market_index(&instrument_id)
        .or_else(|| binary_option_market_id_from_instrument_id(&instrument_id));

    if market_id.is_some_and(|id| dispatch.has_binary_option_settlement_receipt(id)) {
        return true;
    }

    let status = binary_option_state
        .and_then(|state| state.markets.get(&instrument_id).map(|entry| entry.status))
        .or_else(|| {
            LIGHTER_INSTRUMENT_CACHE
                .get(&instrument_id)
                .and_then(|inst| BinaryOptionMarketState::from_instrument(inst.value()))
                .map(|state| state.status)
        });

    status.is_some_and(|status| binary_option_settlement_rank(status) >= 4)
}

pub(super) fn is_binary_option_in_payout(
    binary_option_state: &BinaryOptionExecutionState,
    dispatch: &WsDispatchState,
    registry: &MarketRegistry,
    instrument_id: InstrumentId,
    now: UnixNanos,
) -> bool {
    if !is_binary_option_instrument(instrument_id) {
        return false;
    }

    let market_id = registry
        .market_index(&instrument_id)
        .or_else(|| binary_option_market_id_from_instrument_id(&instrument_id));

    if market_id.is_some_and(|id| dispatch.has_binary_option_settlement_receipt(id)) {
        return true;
    }

    let (status, expired) = if let Some(entry) = binary_option_state.markets.get(&instrument_id) {
        let expired = entry.end_ms > 0 && now >= UnixNanos::from_millis(entry.end_ms as u64);
        (Some(entry.status), expired)
    } else if let Some(inst) = LIGHTER_INSTRUMENT_CACHE.get(&instrument_id) {
        let expired = match inst.value() {
            InstrumentAny::BinaryOption(bo) => {
                bo.expiration_ns > UnixNanos::default() && now >= bo.expiration_ns
            }
            _ => false,
        };

        let status = BinaryOptionMarketState::from_instrument(inst.value()).map(|s| s.status);
        (status, expired)
    } else {
        (None, false)
    };

    expired || status.is_some_and(|status| binary_option_settlement_rank(status) >= 2)
}

pub(super) fn retain_valid_bo_position_reports(
    dispatch: &WsDispatchState,
    registry: &MarketRegistry,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    reports: &mut Vec<PositionStatusReport>,
    coverage: &mut PositionSnapshotCoverage,
) {
    let mut settled_dropped_markets = Vec::new();
    reports.retain(|report| {
        if !is_binary_option_instrument(report.instrument_id) {
            return true;
        }

        if binary_option_state.is_none() {
            return false;
        }

        let Some(market_id) = registry.market_index(&report.instrument_id) else {
            return false;
        };

        if is_binary_option_settled(
            binary_option_state,
            dispatch,
            registry,
            report.instrument_id,
        ) {
            settled_dropped_markets.push(market_id);
            return false;
        }

        coverage.covers_market(market_id, true)
    });

    for market_id in settled_dropped_markets {
        coverage.mark_market_skipped(market_id, true);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "scoped payout check inspects cache, dispatch, registry, BO state, and coverage"
)]
pub(super) fn mark_missing_payout_cached_bo_positions_skipped(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    registry: &MarketRegistry,
    binary_option_state: &BinaryOptionExecutionState,
    target_id: InstrumentId,
    reports: &[PositionStatusReport],
    coverage: &mut PositionSnapshotCoverage,
    now: UnixNanos,
) {
    if !is_binary_option_instrument(target_id)
        || reports
            .iter()
            .any(|report| report.instrument_id == target_id)
        || !is_binary_option_in_payout(binary_option_state, dispatch, registry, target_id, now)
    {
        return;
    }

    let has_open_cached_position = !core
        .cache()
        .positions_open(
            Some(&core.venue),
            Some(&target_id),
            None,
            Some(&core.account_id),
            None,
        )
        .is_empty();

    if has_open_cached_position && let Some(market_id) = registry.market_index(&target_id) {
        coverage.mark_market_skipped(market_id, true);
    }
}

pub(super) fn binary_option_submit_denial_reason(order: &OrderAny) -> Option<anyhow::Error> {
    if !matches!(order.order_type(), OrderType::Limit | OrderType::Market) {
        return Some(unsupported_order_type_denial(
            order.order_type(),
            "Lighter binary option markets support only MARKET and LIMIT orders",
        ));
    }

    let detail = if order.is_reduce_only() {
        "Lighter binary option markets do not support reduce_only orders"
    } else if order.trigger_price().is_some() {
        "Lighter binary option markets do not support trigger orders"
    } else if is_grouped_order(order) || order.linked_order_ids().is_some_and(|ids| !ids.is_empty())
    {
        "Lighter binary option markets do not support conditional or linked order groups"
    } else if order.is_post_only()
        && (order.order_type() != OrderType::Limit
            || !matches!(
                order.time_in_force(),
                TimeInForce::Gtc | TimeInForce::Gtd | TimeInForce::Day
            ))
    {
        "Lighter binary option post_only orders require a resting LIMIT time in force (GTC, GTD, or DAY)"
    } else {
        return None;
    };

    Some(anyhow::anyhow!(
        OrderDeniedReason::ValidationFailed {
            detail: detail.to_string(),
        }
        .to_string(),
    ))
}

pub(super) fn is_lighter_binary_option_order(
    order: &OrderAny,
    instrument: Option<&InstrumentAny>,
) -> bool {
    instrument.is_some_and(|instrument| matches!(instrument, InstrumentAny::BinaryOption(_)))
        || product_type_from_instrument_id(&order.instrument_id())
            == Some(LighterProductType::BinaryOptions)
}

#[derive(Clone, Debug)]
pub(super) struct BinaryOptionMarketState {
    market_id: i64,
    status: LighterMarketStatus,
    is_frozen: bool,
    start_ms: i64,
    end_ms: i64,
    price_decimals: u8,
    pub(super) settlement_cap: i32,
    taker_delay_ms: Option<u64>,
    last_ws_status_epoch: u64,
    last_instrument_ts_init: UnixNanos,
    pub(super) instrument: InstrumentAny,
}

impl BinaryOptionMarketState {
    fn from_lifecycle(
        instrument: InstrumentAny,
        lifecycle: BinaryOptionBookLifecycle,
        ts_init: UnixNanos,
    ) -> Self {
        Self {
            market_id: lifecycle.market_id,
            status: lifecycle.status,
            is_frozen: lifecycle.is_frozen,
            start_ms: lifecycle.start_ms,
            end_ms: lifecycle.end_ms,
            price_decimals: lifecycle.price_decimals,
            settlement_cap: lifecycle.settlement_cap,
            taker_delay_ms: lifecycle.taker_delay_ms,
            last_ws_status_epoch: 0,
            last_instrument_ts_init: ts_init,
            instrument,
        }
    }

    fn from_instrument(instrument: &InstrumentAny) -> Option<Self> {
        let InstrumentAny::BinaryOption(bo) = instrument else {
            return None;
        };

        let info = bo.info.as_ref();
        let market_id = info
            .and_then(|params| params.get_i64(MARKET_ID_INFO_KEY))
            .or_else(|| binary_option_market_id_from_instrument_id(&bo.id))?;
        let status = info
            .and_then(|params| params.get_str("status"))
            .and_then(|raw| raw.parse::<LighterMarketStatus>().ok())
            .unwrap_or(LighterMarketStatus::Unknown);
        let is_frozen = info
            .and_then(|params| params.get_bool("is_frozen"))
            .unwrap_or(false);
        let start_ms = info
            .and_then(|params| params.get_i64("start_timestamp"))
            .unwrap_or_else(|| (bo.activation_ns.as_u64() / 1_000_000) as i64);
        let end_ms = info
            .and_then(|params| params.get_i64("end_timestamp"))
            .unwrap_or_else(|| (bo.expiration_ns.as_u64() / 1_000_000) as i64);

        let settlement_cap = binary_option_settlement_cap(bo).unwrap_or(0);

        let taker_delay_ms = info
            .and_then(|params| params.get_u64("taker_delay_ms"))
            .or_else(|| {
                info.and_then(|params| params.get("event_metadata"))
                    .and_then(parse_taker_delay_ms)
            });

        Some(Self {
            market_id,
            status,
            is_frozen,
            start_ms,
            end_ms,
            price_decimals: bo.price_precision,
            settlement_cap,
            taker_delay_ms,
            last_ws_status_epoch: 0,
            last_instrument_ts_init: bo.ts_init,
            instrument: instrument.clone(),
        })
    }

    pub(super) fn effective_taker_delay_ms(&self) -> u64 {
        self.taker_delay_ms
            .unwrap_or(BINARY_OPTION_DEFAULT_TAKER_DELAY_MS)
            .min(MAX_TAKER_DELAY_MS)
    }

    pub(super) fn full_payout(&self) -> Decimal {
        Decimal::new(
            i64::from(self.settlement_cap),
            u32::from(self.price_decimals),
        )
    }

    fn update_from(&mut self, incoming: &Self, rest_fetch_epoch: Option<u64>) -> bool {
        if incoming.last_instrument_ts_init < self.last_instrument_ts_init {
            return false;
        }

        let incoming_rank = binary_option_settlement_rank(incoming.status);
        let current_rank = binary_option_settlement_rank(self.status);
        let in_settlement = current_rank >= 2;
        let strictly_newer_snapshot =
            incoming.last_instrument_ts_init > self.last_instrument_ts_init;
        let post_ws_rest = self.last_ws_status_epoch == 0
            || rest_fetch_epoch.is_some_and(|epoch| epoch >= self.last_ws_status_epoch);

        if incoming_rank > current_rank {
            if incoming_rank >= 2 || post_ws_rest {
                self.status = incoming.status;
            }
        } else if !in_settlement {
            if incoming.status != LighterMarketStatus::Active {
                if post_ws_rest || strictly_newer_snapshot {
                    self.status = incoming.status;
                }
            } else if post_ws_rest {
                self.status = incoming.status;
            }
        }

        self.market_id = incoming.market_id;
        self.is_frozen = incoming.is_frozen;
        self.start_ms = incoming.start_ms;
        self.end_ms = incoming.end_ms;
        self.price_decimals = incoming.price_decimals;
        self.settlement_cap = incoming.settlement_cap;
        self.taker_delay_ms = incoming.taker_delay_ms;
        self.last_instrument_ts_init = incoming.last_instrument_ts_init;
        self.instrument = incoming.instrument.clone();
        true
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct BinaryOptionExecutionState {
    markets: Arc<DashMap<InstrumentId, BinaryOptionMarketState>>,
    status_epoch: Arc<AtomicU64>,
}

impl BinaryOptionExecutionState {
    pub(super) fn current_epoch(&self) -> u64 {
        self.status_epoch.load(Ordering::Acquire)
    }

    pub(super) fn record_lifecycle(
        &self,
        instrument: &InstrumentAny,
        lifecycle: BinaryOptionBookLifecycle,
        ts_init: UnixNanos,
        rest_fetch_epoch: u64,
    ) -> bool {
        let instrument_id = instrument.id();
        let incoming =
            BinaryOptionMarketState::from_lifecycle(instrument.clone(), lifecycle, ts_init);
        let mut applied = true;
        self.markets
            .entry(instrument_id)
            .and_modify(|existing| {
                applied = existing.update_from(&incoming, Some(rest_fetch_epoch));
            })
            .or_insert(incoming);

        applied
    }

    pub(super) fn record_instrument(&self, instrument: &InstrumentAny) {
        let Some(incoming) = BinaryOptionMarketState::from_instrument(instrument) else {
            return;
        };

        self.markets
            .entry(instrument.id())
            .and_modify(|existing| {
                existing.update_from(&incoming, None);
            })
            .or_insert(incoming);
    }

    pub(super) fn validate_live_signing_state(
        &self,
        instrument_id: InstrumentId,
        now_ms: i64,
    ) -> anyhow::Result<BinaryOptionMarketState> {
        let state = self
            .markets
            .get(&instrument_id)
            .map(|entry| entry.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Lighter binary option market state unavailable for {instrument_id}"
                )
            })?;

        validate_binary_option_tradable_state(instrument_id, &state, now_ms)?;
        Ok(state)
    }

    pub(super) fn apply_market_stats(
        &self,
        instrument_id: InstrumentId,
        stats: &LighterBinaryOptionMarketStats,
    ) {
        if !self.markets.contains_key(&instrument_id)
            && let Some(cached) = LIGHTER_INSTRUMENT_CACHE.get(&instrument_id)
        {
            self.record_instrument(cached.value());
        }

        if !self.markets.contains_key(&instrument_id) {
            return;
        }

        let ws_epoch = self.status_epoch.fetch_add(1, Ordering::AcqRel) + 1;

        if let Some(mut entry) = self.markets.get_mut(&instrument_id) {
            let incoming_rank = binary_option_settlement_rank(stats.status);
            let current_rank = binary_option_settlement_rank(entry.status);
            if incoming_rank >= current_rank || current_rank < 2 {
                entry.status = stats.status;
                entry.last_ws_status_epoch = ws_epoch;
            }
        }
    }

    fn resolve(&self, instrument: &InstrumentAny) -> Option<BinaryOptionMarketState> {
        if let Some(existing) = self.markets.get(&instrument.id())
            && instrument.ts_init() <= existing.last_instrument_ts_init
        {
            return Some(existing.clone());
        }

        self.record_instrument(instrument);
        self.markets
            .get(&instrument.id())
            .map(|entry| entry.clone())
    }
}

const fn binary_option_settlement_rank(status: LighterMarketStatus) -> u8 {
    match status {
        LighterMarketStatus::Unknown => 0,
        LighterMarketStatus::Inactive | LighterMarketStatus::Active => 1,
        LighterMarketStatus::WaitingForSettlement => 2,
        LighterMarketStatus::InSettlement => 3,
        LighterMarketStatus::Settled => 4,
    }
}

pub(super) fn validate_binary_option_modify_order(
    order: &OrderAny,
    cmd: &ModifyOrder,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        order.order_type() == OrderType::Limit,
        "Lighter binary option markets support modifying only LIMIT orders, was {:?}",
        order.order_type(),
    );
    anyhow::ensure!(
        !order.is_reduce_only(),
        "Lighter binary option markets do not support reduce_only orders",
    );
    anyhow::ensure!(
        cmd.trigger_price.is_none() && order.trigger_price().is_none(),
        "Lighter binary option markets do not support trigger orders",
    );
    anyhow::ensure!(
        !is_grouped_order(order) && order.linked_order_ids().is_none_or(|ids| ids.is_empty()),
        "Lighter binary option markets do not support conditional or linked order groups",
    );
    Ok(())
}

fn validate_binary_option_tradable(
    instrument: &InstrumentAny,
    state: &BinaryOptionMarketState,
    now_ms: i64,
) -> anyhow::Result<()> {
    validate_binary_option_tradable_state(instrument.id(), state, now_ms)
}

fn validate_binary_option_tradable_state(
    instrument_id: InstrumentId,
    state: &BinaryOptionMarketState,
    now_ms: i64,
) -> anyhow::Result<()> {
    match state.status {
        LighterMarketStatus::Active => {}
        LighterMarketStatus::Inactive => {
            anyhow::bail!(
                "Lighter binary option market {instrument_id} is inactive (trading has not opened)",
            );
        }
        LighterMarketStatus::WaitingForSettlement => {
            anyhow::bail!(
                "Lighter binary option market {instrument_id} is waiting for settlement (cancel-only)",
            );
        }
        LighterMarketStatus::InSettlement => {
            anyhow::bail!(
                "Lighter binary option market {instrument_id} is in settlement (cancel-only)",
            );
        }
        LighterMarketStatus::Settled => {
            anyhow::bail!("Lighter binary option market {instrument_id} is settled");
        }
        LighterMarketStatus::Unknown => {
            anyhow::bail!("Lighter binary option market {instrument_id} status is unknown");
        }
    }

    anyhow::ensure!(
        !state.is_frozen,
        "Lighter binary option market {instrument_id} is frozen (cancel-only)",
    );

    if state.start_ms > 0 {
        anyhow::ensure!(
            now_ms >= state.start_ms,
            "Lighter binary option market {instrument_id} is before trading window start ({now_ms} < {})",
            state.start_ms,
        );
    }

    anyhow::ensure!(
        state.end_ms > 0 && now_ms < state.end_ms,
        "Lighter binary option market {instrument_id} trading window has ended ({now_ms} >= {})",
        state.end_ms,
    );

    Ok(())
}

pub(super) fn validate_binary_option_signing_precision(
    instrument: &InstrumentAny,
    planned_price_precision: u8,
    planned_size_precision: u8,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        instrument.price_precision() == planned_price_precision
            && instrument.size_precision() == planned_size_precision,
        "Lighter binary option precision changed before signing for {} (planned price={planned_price_precision}, size={planned_size_precision}; live price={}, size={})",
        instrument.id(),
        instrument.price_precision(),
        instrument.size_precision(),
    );

    Ok(())
}

pub(super) fn validate_binary_option_increments_and_price(
    instrument: &InstrumentAny,
    quantity: Quantity,
    limit_price: Option<Price>,
    price_ticks: u32,
    settlement_cap: i32,
) -> anyhow::Result<()> {
    let size_inc = instrument.size_increment().as_decimal();
    anyhow::ensure!(
        size_inc > Decimal::ZERO && (quantity.as_decimal() % size_inc).is_zero(),
        "quantity `{quantity}` is not a multiple of size_increment `{size_inc}` for {}",
        instrument.id(),
    );

    if let Some(price) = limit_price {
        let price_inc = instrument.price_increment().as_decimal();
        anyhow::ensure!(
            price_inc > Decimal::ZERO && (price.as_decimal() % price_inc).is_zero(),
            "price `{price}` is not a multiple of price_increment `{price_inc}` for {}",
            instrument.id(),
        );
    }

    anyhow::ensure!(
        settlement_cap > 1,
        "binary option settlement_cap `{settlement_cap}` must exceed 1 tick for {}",
        instrument.id(),
    );
    let cap_u32 =
        u32::try_from(settlement_cap).context("binary option settlement_cap exceeds u32 range")?;
    anyhow::ensure!(
        price_ticks > 0 && price_ticks < cap_u32,
        "binary option price ticks `{price_ticks}` must be strictly inside (0, {cap_u32}) for {}",
        instrument.id(),
    );

    Ok(())
}

pub(super) async fn collect_active_markets_from_inactive_orders(
    client: &LighterReportClient,
    markets: &mut BTreeSet<i64>,
    credential: &Credential,
    auth: &SecretString,
    cmd: &GenerateOrderStatusReports,
    ts_init: UnixNanos,
) -> anyhow::Result<()> {
    let between_timestamps = format_between_timestamps(cmd.start, cmd.end, ts_init);
    let mut cursor: Option<String> = None;
    let mut seen_cursors = AHashSet::new();
    let mut orders_seen = 0_usize;
    let mut pages = 0_usize;
    loop {
        pages += 1;
        anyhow::ensure!(
            pages <= MAX_RECONCILIATION_PAGES,
            "Lighter active-market seed exceeded {MAX_RECONCILIATION_PAGES} pages",
        );

        let query = Zeroizing::new(LighterAccountInactiveOrdersQuery {
            authorization: None,
            auth: Some(auth.clone()),
            account_index: credential.account_index(),
            market_id: None,
            market_type: None,
            ask_filter: None,
            between_timestamps: between_timestamps.clone(),
            cursor: cursor.clone(),
            limit: LIGHTER_REST_PAGE_SIZE,
        });

        let response = client
            .http_client
            .get_account_inactive_orders(&query)
            .await
            .context("failed to seed Lighter active markets from inactive orders")?;

        for order in &response.orders {
            if client.exclude_binary_options && is_binary_option_order(order) {
                continue;
            }

            record_child_order_fills(&client.dispatch, &client.registry, credential, order);

            if cmd.end.is_some_and(|end| {
                parse_optional_order_timestamp(order.updated_at).is_ok_and(|ts| ts > end)
            }) {
                continue;
            }

            markets.insert(order.market_index);
            orders_seen += 1;
        }

        match response.next_cursor {
            Some(next) if !next.is_empty() => {
                anyhow::ensure!(
                    seen_cursors.insert(next.clone()),
                    "Lighter active-market seed repeated cursor `{next}`",
                );
                cursor = Some(next);
            }
            _ => break,
        }
    }

    if orders_seen > 0 {
        log::debug!(target: LOG_TARGET, "Seeded Lighter active markets from {orders_seen} inactive order report(s)");
    }

    Ok(())
}

pub(super) fn sync_binary_option_rest_order_collateral(
    order: &LighterOrder,
    explicit_cloid: Option<ClientOrderId>,
    dispatch: &WsDispatchState,
    registry: &Arc<MarketRegistry>,
) {
    if order.status == LighterOrderStatus::Unknown
        || (!is_binary_option_order(order)
            && !is_binary_option_market(registry, order.market_index))
    {
        return;
    }

    let instrument_id = registry.instrument_id(order.market_index);
    let venue_order_id = VenueOrderId::new(order.order_id.as_str());

    let local_cloid = if order.status.is_terminal() {
        explicit_cloid
            .filter(|cloid| {
                dispatch
                    .order_identity(cloid)
                    .is_some_and(|identity| identity.matches_venue_order_id(venue_order_id))
            })
            .or_else(|| {
                dispatch
                    .resolve_client_order_index_for_venue(order.client_order_index, venue_order_id)
            })
    } else {
        explicit_cloid.or_else(|| {
            dispatch.resolve_client_order_index_for_market(
                order.client_order_index,
                venue_order_id,
                instrument_id,
            )
        })
    };

    if order.status.is_terminal()
        && local_cloid
            .as_ref()
            .is_some_and(|cloid| dispatch.has_pending_modify(cloid))
    {
        return;
    }

    let instrument = instrument_id.and_then(|id| LIGHTER_INSTRUMENT_CACHE.get(&id));

    sync_binary_option_order_collateral(
        order,
        local_cloid,
        instrument.as_deref(),
        dispatch,
        registry,
    );
}

pub(super) fn sync_binary_option_order_collateral(
    order: &LighterOrder,
    local_cloid: Option<ClientOrderId>,
    instrument: Option<&InstrumentAny>,
    dispatch: &WsDispatchState,
    registry: &Arc<MarketRegistry>,
) {
    if !is_binary_option_order(order) && !is_binary_option_market(registry, order.market_index) {
        return;
    }

    let venue_order_id = VenueOrderId::new(order.order_id.as_str());
    let key = local_cloid.map_or(
        CollateralOrderKey::External(venue_order_id),
        CollateralOrderKey::Local,
    );

    let full_payout = instrument
        .and_then(binary_option_full_payout)
        .unwrap_or(Decimal::ONE);

    let is_resting = order.time_in_force != LighterOrderTimeInForce::ImmediateOrCancel;
    let is_open = !order.status.is_terminal();

    let updated_at_ns = crate::websocket::parse::parse_optional_order_timestamp(order.updated_at)
        .map_or(0, |ts| ts.as_u64());

    let update = CollateralOrderUpdate {
        key,
        venue_order_id: Some(venue_order_id),
        market_id: order.market_index,
        side: order_side_from_is_ask(order.is_ask),
        remaining_qty: order.remaining_base_amount,
        price: order.price,
        full_payout,
        order_version: order.order_version,
        updated_at_ns,
        is_resting,
        is_open,
    };

    dispatch.bo_collateral.apply_order_update(update);
}

#[cfg(test)]
mod tests {
    use std::{
        str::FromStr,
        sync::{
            Arc,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::AHashMap;
    use axum::{Router, routing::get};
    use nautilus_common::{
        clients::ExecutionClient,
        messages::{
            ExecutionEvent, ExecutionReport,
            execution::{
                CancelOrder, GenerateOrderStatusReport, GenerateOrderStatusReports, ModifyOrder,
                SubmitOrder,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{UUID4, UnixNanos, time::AtomicTime};
    use nautilus_model::{
        accounts::{Account, MarginAccount},
        data::QuoteTick,
        enums::{
            AccountType, ContingencyType, OrderSide, OrderType, PositionSide, TimeInForce,
            TrailingOffsetType,
        },
        events::{AccountState, OrderEventAny},
        identifiers::{AccountId, ClientOrderId, InstrumentId, OrderListId, VenueOrderId},
        instruments::{Instrument, InstrumentAny},
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{AccountBalance, Currency, Money, Price, Quantity},
    };
    use nautilus_testkit::clock::with_clock_hold;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::{
        super::{
            fixtures::{
                TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, TEST_NEXT_NONCE, account_id,
                acked_probe_context, binary_option_fixture_instrument, binary_option_test_client,
                cache_accepted_order, client_id, create_execution_client_with_config, drain_events,
                handle_send_tx_ack, seed_usdc_account_state, spawn_local_exec_mock_server,
                strategy_id, submit_order_list_command, test_config, trader_id,
            },
            orders::local_submit_denial_reason,
            probes::{
                ACKED_ORDER_LOOKUP_DELAY, AckedOrderProbe, confirm_modify_order,
                handle_send_tx_ack_with_delay, run_order_probe,
            },
            stream::{dispatch_lighter_order, dispatch_lighter_trade},
            transactions::{
                BatchOrderPlan, CreateOrderPlan, DEFAULT_TX_EXPIRY_MS, PreparedBatchTx,
                refresh_nonce_baseline,
            },
        },
        BinaryOptionExecutionState, MAX_TAKER_DELAY_MS, refresh_binary_option_markets,
        sync_binary_option_order_collateral,
    };
    use crate::{
        common::enums::{
            LighterEnvironment, LighterMarketStatus, LighterOrderSide, LighterOrderStatus,
            LighterOrderTimeInForce, LighterTxStatus, LighterTxType,
        },
        config::LighterBinaryOptionsConfig,
        http::{
            client::{LighterHttpClient, LighterRawHttpClient},
            models::{LighterBinaryOptionMarketStats, LighterOrder, LighterOrders, LighterTrade},
        },
        websocket::dispatch::{
            CLOID_INDEX_PROBE_LIMIT, PendingSendTx, PendingSendTxKind, VenueOrderBinding,
        },
    };

    fn binary_option_test_order(
        order_index: i64,
        client_order_index: i64,
        status: &str,
        price: &str,
        initial_base: &str,
        remaining_base: &str,
        nonce: i64,
    ) -> LighterOrder {
        let base_price = (Decimal::from_str(price).unwrap() * dec!(100))
            .trunc()
            .to_string()
            .parse::<i64>()
            .unwrap();
        let base_size = (Decimal::from_str(initial_base).unwrap() * dec!(10_000))
            .trunc()
            .to_string()
            .parse::<i64>()
            .unwrap();

        serde_json::from_value(serde_json::json!({
            "order_index": order_index,
            "client_order_index": client_order_index,
            "order_id": order_index.to_string(),
            "client_order_id": client_order_index.to_string(),
            "market_index": 17_815,
            "market_kind": "bo",
            "owner_account_index": TEST_ACCOUNT_INDEX_I64,
            "initial_base_amount": initial_base,
            "price": price,
            "nonce": nonce,
            "remaining_base_amount": remaining_base,
            "is_ask": false,
            "base_size": base_size,
            "base_price": base_price,
            "filled_base_amount": "0.0000",
            "filled_quote_amount": "0.000000",
            "side": "",
            "type": "limit",
            "time_in_force": "good-till-time",
            "reduce_only": false,
            "trigger_price": "0.00",
            "order_expiry": 1_800_000_000_000_i64,
            "status": status,
            "trigger_status": "na",
            "trigger_time": 0,
            "parent_order_index": 0,
            "parent_order_id": "0",
            "to_trigger_order_id_0": "0",
            "to_trigger_order_id_1": "0",
            "to_cancel_order_id_0": "0",
            "block_height": 1,
            "timestamp": 1_797_490_000,
            "created_at": 1_797_490_000,
            "updated_at": 1_797_490_000,
            "transaction_time": 1_797_490_000_000_000_i64,
            "integrator_fee_collector_index": "0",
            "integrator_taker_fee": "0",
            "integrator_maker_fee": "0"
        }))
        .unwrap()
    }

    #[rstest]
    #[case::buy_limit_gtc(
        OrderSide::Buy,
        OrderType::Limit,
        TimeInForce::Gtc,
        false,
        Some("0.51"),
        (51, 0, 1)
    )]
    #[case::sell_limit_gtc(
        OrderSide::Sell,
        OrderType::Limit,
        TimeInForce::Gtc,
        false,
        Some("0.62"),
        (62, 0, 1)
    )]
    #[case::buy_limit_ioc(
        OrderSide::Buy,
        OrderType::Limit,
        TimeInForce::Ioc,
        false,
        Some("0.51"),
        (51, 0, 0)
    )]
    #[case::sell_limit_post_only(
        OrderSide::Sell,
        OrderType::Limit,
        TimeInForce::Gtc,
        true,
        Some("0.49"),
        (49, 0, 2)
    )]
    #[case::buy_limit_gtd(
        OrderSide::Buy,
        OrderType::Limit,
        TimeInForce::Gtd,
        false,
        Some("0.55"),
        (55, 0, 1)
    )]
    #[case::buy_market_ioc(
        OrderSide::Buy,
        OrderType::Market,
        TimeInForce::Ioc,
        false,
        None,
        (52, 1, 0)
    )]
    #[case::sell_market_gtc(
        OrderSide::Sell,
        OrderType::Market,
        TimeInForce::Gtc,
        false,
        None,
        (48, 1, 0)
    )]
    fn binary_option_create_order_signed_fields_for_buy_and_sell(
        #[case] side: OrderSide,
        #[case] order_type: OrderType,
        #[case] tif: TimeInForce,
        #[case] post_only: bool,
        #[case] price: Option<&str>,
        #[case] expected: (u64, u64, u64),
    ) {
        let (expected_price_ticks, expected_order_type, expected_tif) = expected;
        let now_ms = 1_797_485_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(2_000),
        );

        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("0.49"),
            Price::from("0.51"),
            Quantity::from("100.0000"),
            Quantity::from("100.0000"),
            UnixNanos::from_millis(now_ms),
            UnixNanos::from_millis(now_ms),
        );

        cache.borrow_mut().add_quote(quote).unwrap();

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(instrument.id())
            .side(side)
            .quantity(Quantity::from("10.0000"))
            .time_in_force(tif)
            .post_only(post_only);

        if let Some(px) = price {
            builder.price(Price::from(px));
        }

        if tif == TimeInForce::Gtd {
            builder.expire_time(UnixNanos::from_millis(now_ms + 600_000));
        }

        let order = builder.build();

        assert!(local_submit_denial_reason(&order, Some(&instrument)).is_none());

        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        assert_eq!(plan.own_delay_ms, if post_only { 0 } else { 2_000 });

        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();
        let prepared = context.sign_create_order(&plan).unwrap();
        let signed: serde_json::Value = serde_json::from_str(prepared.tx_info.get()).unwrap();

        assert_eq!(signed["MarketIndex"], 17_815);
        assert_eq!(signed["BaseAmount"], 100_000);
        assert_eq!(signed["Price"], expected_price_ticks);
        assert_eq!(signed["IsAsk"], u64::from(side == OrderSide::Sell));
        assert_eq!(signed["Type"], expected_order_type);
        assert_eq!(signed["TimeInForce"], expected_tif);
        assert_eq!(signed["ReduceOnly"], 0);
        assert_eq!(signed["TriggerPrice"], 0);
        assert_eq!(signed["Nonce"], TEST_NEXT_NONCE);

        if expected_tif == 0 {
            assert_eq!(signed["OrderExpiry"], 0);
        } else if tif == TimeInForce::Gtd {
            assert_eq!(signed["OrderExpiry"], now_ms + 600_000);
        } else {
            assert!(signed["OrderExpiry"].as_i64().unwrap() > now_ms as i64);
        }
    }

    #[rstest]
    #[case::reduce_only_buy_limit(OrderSide::Buy, OrderType::Limit, TimeInForce::Gtc, false, true)]
    #[case::reduce_only_sell_limit(
        OrderSide::Sell,
        OrderType::Limit,
        TimeInForce::Gtc,
        false,
        true
    )]
    #[case::reduce_only_sell_market(
        OrderSide::Sell,
        OrderType::Market,
        TimeInForce::Ioc,
        false,
        true
    )]
    #[case::stop_market(OrderSide::Buy, OrderType::StopMarket, TimeInForce::Gtc, false, false)]
    #[case::stop_limit(OrderSide::Sell, OrderType::StopLimit, TimeInForce::Gtc, false, false)]
    #[case::market_if_touched(
        OrderSide::Buy,
        OrderType::MarketIfTouched,
        TimeInForce::Gtc,
        false,
        false
    )]
    #[case::limit_if_touched(
        OrderSide::Sell,
        OrderType::LimitIfTouched,
        TimeInForce::Gtc,
        false,
        false
    )]
    #[case::trailing_stop_market(
        OrderSide::Buy,
        OrderType::TrailingStopMarket,
        TimeInForce::Gtc,
        false,
        false
    )]
    #[case::post_only_ioc(OrderSide::Buy, OrderType::Limit, TimeInForce::Ioc, true, false)]
    #[case::post_only_at_the_open(
        OrderSide::Buy,
        OrderType::Limit,
        TimeInForce::AtTheOpen,
        true,
        false
    )]
    #[case::post_only_at_the_close(
        OrderSide::Buy,
        OrderType::Limit,
        TimeInForce::AtTheClose,
        true,
        false
    )]
    #[case::limit_fok(OrderSide::Buy, OrderType::Limit, TimeInForce::Fok, false, false)]
    #[case::market_fok(OrderSide::Buy, OrderType::Market, TimeInForce::Fok, false, false)]
    fn binary_option_rejects_unsupported_orders_and_flags_without_consuming_nonce(
        #[case] side: OrderSide,
        #[case] order_type: OrderType,
        #[case] tif: TimeInForce,
        #[case] post_only: bool,
        #[case] reduce_only: bool,
    ) {
        let now_ms = 1_797_485_000_000_u64;
        let (client, instrument, cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(140),
        );

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(instrument.id())
            .side(side)
            .quantity(Quantity::from("10.0000"))
            .time_in_force(tif)
            .post_only(post_only)
            .reduce_only(reduce_only);

        if matches!(
            order_type,
            OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
        ) {
            builder.price(Price::from("0.51"));
        }

        if matches!(
            order_type,
            OrderType::StopMarket
                | OrderType::StopLimit
                | OrderType::MarketIfTouched
                | OrderType::LimitIfTouched
                | OrderType::TrailingStopMarket
        ) {
            let trigger_px = if order_type == OrderType::LimitIfTouched {
                "0.55"
            } else {
                "0.50"
            };

            builder.trigger_price(Price::from(trigger_px));
        }

        if order_type == OrderType::TrailingStopMarket {
            builder
                .trailing_offset(dec!(0.05))
                .trailing_offset_type(TrailingOffsetType::Price);
        }

        if tif == TimeInForce::Gtd {
            builder.expire_time(UnixNanos::from_millis(now_ms + 600_000));
        }

        let order = builder.build();
        let cloid = order.client_order_id();
        let init_event = order.init_event().clone();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let cmd = SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            cloid,
            init_event,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms),
            None,
        );

        client.submit_order(cmd).unwrap();

        let event = rx.try_recv().expect("expected OrderDenied event");
        match event {
            ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                if post_only {
                    assert!(
                        denied.reason.as_str().contains("post_only"),
                        "expected post_only reason, was: {}",
                        denied.reason,
                    );
                }
            }
            other => panic!("expected OrderDenied, was {other:?}"),
        }

        let next_nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap()
            .nonce;
        assert_eq!(next_nonce, TEST_NEXT_NONCE);
    }

    #[rstest]
    fn binary_option_submit_order_list_rejects_oco_oto_and_bracket_groups_without_consuming_nonce()
    {
        let now_ms = 1_797_485_000_000_u64;
        let (client, instrument, cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(140),
        );

        let parent_id = ClientOrderId::from("BO-PARENT-1");
        let sl_id = ClientOrderId::from("BO-SL-1");
        let tp_id = ClientOrderId::from("BO-TP-1");
        let list_id = OrderListId::from("BO-BRACKET-1");

        let parent = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(parent_id)
            .order_list_id(list_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![sl_id, tp_id])
            .build();
        let sl = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(sl_id)
            .order_list_id(list_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.40"))
            .parent_order_id(parent_id)
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![tp_id])
            .build();
        let tp = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(tp_id)
            .order_list_id(list_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.70"))
            .parent_order_id(parent_id)
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![sl_id])
            .build();

        let orders = vec![parent, sl, tp];
        for order in &orders {
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }

        let cmd = submit_order_list_command(&orders, "BO-BRACKET-1");
        client.submit_order_list(cmd).unwrap();

        let mut denied_ids = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                    assert!(denied.reason.as_str().contains("conditional or linked"));
                    denied_ids.push(denied.client_order_id);
                }
                other => panic!("expected OrderDenied, was {other:?}"),
            }
        }

        assert_eq!(denied_ids, vec![parent_id, sl_id, tp_id]);

        // Reject a standalone 2-leg OCO list and a single linked order via submit_order
        let oco_a_id = ClientOrderId::from("BO-OCO-A");
        let oco_b_id = ClientOrderId::from("BO-OCO-B");
        let oco_list_id = OrderListId::from("BO-OCO-LIST");
        let oco_a = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(oco_a_id)
            .order_list_id(oco_list_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.40"))
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![oco_b_id])
            .build();
        let oco_b = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(oco_b_id)
            .order_list_id(oco_list_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.70"))
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![oco_a_id])
            .build();
        let oco_orders = vec![oco_a, oco_b];
        for order in &oco_orders {
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }

        client
            .submit_order_list(submit_order_list_command(&oco_orders, "BO-OCO-LIST"))
            .unwrap();
        let mut oco_denied = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                    assert!(denied.reason.as_str().contains("conditional or linked"));
                    oco_denied.push(denied.client_order_id);
                }
                other => panic!("expected OrderDenied, was {other:?}"),
            }
        }

        assert_eq!(oco_denied, vec![oco_a_id, oco_b_id]);

        let linked_single = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-LINKED-SINGLE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .linked_order_ids(vec![ClientOrderId::from("BO-PEER")])
            .build();
        let linked_id = linked_single.client_order_id();
        let linked_init = linked_single.init_event().clone();
        cache
            .borrow_mut()
            .add_order(linked_single, None, None, false)
            .unwrap();
        client
            .submit_order(SubmitOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument.id(),
                linked_id,
                linked_init,
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::from_millis(now_ms),
                None,
            ))
            .unwrap();

        match rx
            .try_recv()
            .expect("expected OrderDenied for linked order")
        {
            ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                assert!(denied.reason.as_str().contains("conditional or linked"));
            }
            other => panic!("expected OrderDenied, was {other:?}"),
        }

        let next_nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap()
            .nonce;
        assert_eq!(next_nonce, TEST_NEXT_NONCE);
    }

    #[rstest]
    #[case::inactive_status(
        LighterMarketStatus::Inactive,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "0.51",
        "inactive"
    )]
    #[case::waiting_for_settlement(
        LighterMarketStatus::WaitingForSettlement,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "0.51",
        "waiting for settlement"
    )]
    #[case::in_settlement(
        LighterMarketStatus::InSettlement,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "0.51",
        "in settlement"
    )]
    #[case::settled(
        LighterMarketStatus::Settled,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "0.51",
        "settled"
    )]
    #[case::frozen(
        LighterMarketStatus::Active,
        true,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "0.51",
        "frozen"
    )]
    #[case::before_window(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_482_699_999,
        "10.0000",
        "0.51",
        "before trading window start"
    )]
    #[case::at_window_end(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_490_800_000,
        "10.0000",
        "0.51",
        "trading window has ended"
    )]
    #[case::off_tick_price(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "0.515",
        "price_increment"
    )]
    #[case::off_step_quantity(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.00005",
        "0.51",
        "size_increment"
    )]
    #[case::price_at_zero(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "0.00",
        "strictly inside"
    )]
    #[case::price_at_cap(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "10.0000",
        "1.00",
        "strictly inside"
    )]
    #[case::below_min_quantity(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "4.0000",
        "0.51",
        "min_base_amount"
    )]
    #[case::below_min_notional(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "5.0000",
        "0.10",
        "min_quote_amount"
    )]
    #[case::above_order_quote_limit(
        LighterMarketStatus::Active,
        false,
        (1_797_482_700_000, 1_797_490_800_000),
        1_797_485_000_000,
        "200.0000",
        "0.60",
        "order_quote_limit"
    )]
    fn binary_option_pre_sign_validation_rejects_create_and_modify_without_consuming_nonce(
        #[case] status: LighterMarketStatus,
        #[case] is_frozen: bool,
        #[case] window_ms: (i64, i64),
        #[case] now_ms: u64,
        #[case] qty: &str,
        #[case] px: &str,
        #[case] expected_error: &str,
    ) {
        let (start_ms, end_ms) = window_ms;
        let (client, instrument, cache, mut rx) = binary_option_test_client(
            status,
            is_frozen,
            start_ms,
            end_ms,
            now_ms,
            "100.000000",
            Some(140),
        );

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-VAL-CREATE"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(qty))
            .price(Price::from(px))
            .build();
        let cloid = order.client_order_id();
        let init_event = order.init_event().clone();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        client
            .submit_order(SubmitOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument.id(),
                cloid,
                init_event,
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::from_millis(now_ms),
                None,
            ))
            .unwrap();

        match rx.try_recv().expect("expected create OrderDenied") {
            ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                assert!(
                    denied.reason.as_str().contains(expected_error),
                    "expected `{expected_error}`, was `{}`",
                    denied.reason,
                );
            }
            other => panic!("expected OrderDenied, was {other:?}"),
        }

        // Test modify_order against the exact same invalid condition
        let open_id = ClientOrderId::from("BO-VAL-OPEN");
        let venue_id = VenueOrderId::from("77001");
        let mut open_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(open_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.50"))
            .build();
        open_order
            .apply(TestOrderEventStubs::submitted(&open_order, account_id()))
            .unwrap();
        open_order
            .apply(TestOrderEventStubs::accepted(
                &open_order,
                account_id(),
                venue_id,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(open_order, None, None, false)
            .unwrap();

        client
            .modify_order(ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument.id(),
                open_id,
                Some(venue_id),
                Some(Quantity::from(qty)),
                Some(Price::from(px)),
                None,
                UUID4::new(),
                UnixNanos::from_millis(now_ms),
                None,
                None,
            ))
            .unwrap();

        match rx.try_recv().expect("expected OrderModifyDenied") {
            ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) => {
                assert!(
                    denied.reason.as_str().contains(expected_error),
                    "expected `{expected_error}`, was `{}`",
                    denied.reason,
                );
            }
            other => panic!("expected OrderModifyDenied, was {other:?}"),
        }

        // Neither rejected create nor rejected modify consumed a nonce
        let next_nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap()
            .nonce;
        assert_eq!(next_nonce, TEST_NEXT_NONCE);
    }

    #[rstest]
    fn binary_option_market_order_clamps_worst_price_inside_payout_and_accepts_edge_limits() {
        let now_ms = 1_797_485_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(140),
        );

        // Edge-valid quotes (0.01 bid, 0.99 ask) with 50 bps slippage would otherwise
        // underflow to 0 ticks on sell and overflow to 100 ticks on buy.
        cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                instrument.id(),
                Price::from("0.01"),
                Price::from("0.99"),
                Quantity::from("200.0000"),
                Quantity::from("200.0000"),
                UnixNanos::from_millis(now_ms),
                UnixNanos::from_millis(now_ms),
            ))
            .unwrap();

        let buy_market = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        let buy_plan = client.prepare_create_order_plan(&buy_market, None).unwrap();
        assert_eq!(buy_plan.price, 99);

        let sell_market = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("100.0000"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        let sell_plan = client
            .prepare_create_order_plan(&sell_market, None)
            .unwrap();
        assert_eq!(sell_plan.price, 1);

        // Exact boundary limit prices 0.01 (1 tick) and 0.99 (99 ticks) are accepted
        let min_limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.01"))
            .build();
        assert_eq!(
            client
                .prepare_create_order_plan(&min_limit, None)
                .unwrap()
                .price,
            1,
        );

        let max_limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.99"))
            .build();
        assert_eq!(
            client
                .prepare_create_order_plan(&max_limit, None)
                .unwrap()
                .price,
            99,
        );

        // Zero start_timestamp (open from listing) and zero order_quote_limit (unlimited) are allowed
        let (unbounded_client, unbounded_inst, _unbounded_cache, _unbounded_rx) =
            binary_option_test_client(
                LighterMarketStatus::Active,
                false,
                0,
                1_797_490_800_000,
                now_ms,
                "0.000000",
                Some(0),
            );
        let large_limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(unbounded_inst.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("5000.0000"))
            .price(Price::from("0.50"))
            .build();
        let plan = unbounded_client
            .prepare_create_order_plan(&large_limit, None)
            .unwrap();
        assert_eq!(plan.price, 50);
        assert_eq!(plan.own_delay_ms, 0);
    }

    #[rstest]
    fn binary_option_state_tracks_live_freeze_delay_updates_and_preserves_monotonic_settlement() {
        let now_ms = 1_797_485_000_000_u64;
        let (mut client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(140),
        );

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .build();

        assert_eq!(
            client
                .prepare_create_order_plan(&order, None)
                .unwrap()
                .own_delay_ms,
            140,
        );

        // Refreshed instrument freezes market and switches ActiveDelay to 3500ms
        let (frozen_inst, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            true,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(3_500),
            UnixNanos::from_millis(now_ms + 1_000),
        );
        client.on_instrument(frozen_inst.clone());
        cache.borrow_mut().add_instrument(frozen_inst).unwrap();
        let err = client
            .prepare_create_order_plan(&order, None)
            .err()
            .expect("expected frozen rejection");
        assert!(err.to_string().contains("frozen"));

        // Refreshed instrument unfreezes market while keeping 3500ms ActiveDelay
        let (unfrozen_inst, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(3_500),
            UnixNanos::from_millis(now_ms + 2_000),
        );
        client.on_instrument(unfrozen_inst.clone());
        cache.borrow_mut().add_instrument(unfrozen_inst).unwrap();
        assert_eq!(
            client
                .prepare_create_order_plan(&order, None)
                .unwrap()
                .own_delay_ms,
            3_500,
        );

        // Live bo_market_stats moves market to waiting-for-settlement; a later Active
        // instrument refresh must not regress settlement status back to Active.
        let stats = LighterBinaryOptionMarketStats {
            symbol: Ustr::from("ETH-UPDOWN-15M-1797489900"),
            market_id: 17_815,
            mid_price: None,
            best_ask_price: None,
            best_bid_price: None,
            last_trade_price: dec!(0.51),
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            lifetime_quote_token_volume: Decimal::ZERO,
            lifetime_base_token_volume: None,
            open_interest: Decimal::ZERO,
            status: LighterMarketStatus::WaitingForSettlement,
            outcome: 0,
        };

        client
            .binary_option_state
            .apply_market_stats(instrument.id(), &stats);
        let (stale_active, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(3_500),
            UnixNanos::from_millis(now_ms + 3_000),
        );
        client.on_instrument(stale_active.clone());
        cache.borrow_mut().add_instrument(stale_active).unwrap();
        let err = client
            .prepare_create_order_plan(&order, None)
            .err()
            .expect("expected waiting-for-settlement rejection");
        assert!(err.to_string().contains("waiting for settlement"));
    }

    #[tokio::test(start_paused = true)]
    async fn binary_option_modify_probe_respects_predicted_execution_time_extension() {
        let start_ms = 1_797_485_000_000_u64;
        let (mut client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            start_ms,
            "1000.000000",
            Some(140),
        );

        let tx_lookups = Arc::new(AtomicUsize::new(0));
        let tx_lookups_route = Arc::clone(&tx_lookups);
        let tx_requested = Arc::new(tokio::sync::Notify::new());
        let tx_requested_route = Arc::clone(&tx_requested);

        let app = Router::new()
            .route(
                "/api/v1/tx",
                get(move || {
                    let count = Arc::clone(&tx_lookups_route);
                    let notify = Arc::clone(&tx_requested_route);

                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        notify.notify_one();
                        axum::Json(serde_json::json!({"code": 21500, "message": "not found"}))
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code": 200, "orders": []})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code": 200, "orders": []})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();

        let cloid = ClientOrderId::from("BO-MODIFY-DELAY-EXT");
        let venue_id = VenueOrderId::from("77055");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.50"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id()))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id(),
                venue_id,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let modify_cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            cloid,
            Some(venue_id),
            Some(Quantity::from("10.0000")),
            Some(Price::from("0.55")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(start_ms),
            None,
            None,
        );

        assert!(client.admit_modify_order(&modify_cmd));
        client
            .dispatch
            .set_pending_modify_nonce(&cloid, modify_cmd.command_id, 0, TEST_NEXT_NONCE);

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: modify_cmd.command_id,
                strategy_id: strategy_id(),
                instrument_id: instrument.id(),
                client_order_id: cloid,
                venue_order_id: Some(venue_id),
            },
            submitted_at: UnixNanos::from_millis(start_ms),
            expected_delay_ms: 140,
            nonce: TEST_NEXT_NONCE,
            nonce_hold_until: Some(start_ms as i64 + DEFAULT_TX_EXPIRY_MS),
            nonce_allocation_id: 1,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "modify-delay-ext-hash".to_string(),
        };

        client.dispatch.enqueue_pending_sendtx(pending.clone());

        let probe_task = tokio::spawn(run_order_probe(
            Some(pending.clone()),
            None,
            acked_probe_context(&client),
        ));
        tokio::task::yield_now().await;

        // SendTxAck arrives with predicted_execution_time_ms = start + 5000ms (ActiveDelay raised)
        let ack_now = UnixNanos::from_millis(start_ms + 50);
        let acked = handle_send_tx_ack_with_delay(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            0,
            200,
            Some(&pending.tx_hash),
            Some((start_ms + 5_000) as i64),
            ack_now,
        );
        assert!(acked.is_some());

        // Advance past original 140ms + 2000ms probe delay (2.5s): probe must still wait for 5s
        tokio::time::advance(Duration::from_millis(2_500)).await;
        tokio::task::yield_now().await;
        assert_eq!(tx_lookups.load(Ordering::SeqCst), 0);

        // Advance past extended predicted execution deadline (total 7.5s) so probe runs
        tokio::time::advance(Duration::from_millis(5_000)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(2), tx_requested.notified())
            .await
            .unwrap();
        assert!(tx_lookups.load(Ordering::SeqCst) >= 1);

        client.cancellation_token.cancel();
        probe_task.await.unwrap();
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    fn binary_option_cancel_allowed_during_freeze_and_after_trading_ends() {
        let now_ms = 1_797_485_000_000_u64;
        let (mut client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            true, // frozen
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(140),
        );

        let cloid = ClientOrderId::from("BO-CANCEL-FROZEN");
        let venue_id = VenueOrderId::from("77002");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.50"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id()))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id(),
                venue_id,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        let cancel_cmd = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            cloid,
            Some(venue_id),
            UUID4::new(),
            UnixNanos::from_millis(now_ms),
            None,
            None,
        );

        // Frozen market: create/modify fail while cancel plan succeeds
        assert!(client.prepare_create_order_plan(&order, None).is_err());
        let cancel_plan = client.prepare_cancel_order_plan(&cancel_cmd).unwrap();
        assert_eq!(cancel_plan.market_index, 17_815);
        assert_eq!(cancel_plan.venue_index, 77_002);

        // Post-window and waiting-for-settlement via live bo_market_stats: cancel still succeeds
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from_millis(1_797_495_000_000),
        )));

        let stats = LighterBinaryOptionMarketStats {
            symbol: Ustr::from("ETH-UPDOWN-15M-1797489900"),
            market_id: 17_815,
            mid_price: None,
            best_ask_price: None,
            best_bid_price: None,
            last_trade_price: dec!(0.50),
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            lifetime_quote_token_volume: Decimal::ZERO,
            lifetime_base_token_volume: None,
            open_interest: Decimal::ZERO,
            status: LighterMarketStatus::WaitingForSettlement,
            outcome: 0,
        };

        client
            .binary_option_state
            .apply_market_stats(instrument.id(), &stats);

        assert!(client.prepare_create_order_plan(&order, None).is_err());
        let post_window_cancel = client.prepare_cancel_order_plan(&cancel_cmd).unwrap();
        assert_eq!(post_window_cancel.venue_index, 77_002);
    }

    #[tokio::test(start_paused = true)]
    async fn binary_option_delayed_taker_probe_waits_for_delay_and_resolves_fill_without_duplicate()
    {
        let start_ms = 1_797_485_000_000_u64;
        let (mut client, instrument, cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            start_ms,
            "1000.000000",
            Some(3_000),
        );

        let tx_lookups = Arc::new(AtomicUsize::new(0));
        let tx_lookups_route = Arc::clone(&tx_lookups);
        let app = Router::new()
            .route(
                "/api/v1/tx",
                get(move || {
                    let count = Arc::clone(&tx_lookups_route);
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code": 21500, "message": "not found"}))
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code": 200, "orders": []})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code": 200, "orders": []})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-DELAYED-FILL"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        let cloid = order.client_order_id();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Create {
                order: Box::new(order.clone()),
                client_order_index,
            },
            submitted_at: UnixNanos::from_millis(start_ms),
            expected_delay_ms: 3_000,
            nonce: TEST_NEXT_NONCE,
            nonce_hold_until: Some(start_ms as i64 + DEFAULT_TX_EXPIRY_MS),
            nonce_allocation_id: 1,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "delayed-taker-fill-hash".to_string(),
        };

        client.dispatch.enqueue_pending_sendtx(pending.clone());

        let acked = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some(&pending.tx_hash),
        )
        .unwrap();

        let probe_ctx = acked_probe_context(&client);

        let probe_task = tokio::spawn(run_order_probe(
            None,
            AckedOrderProbe::from_pending(&acked),
            probe_ctx,
        ));
        tokio::task::yield_now().await;

        // Advance past ACKED_ORDER_LOOKUP_DELAY (2s) while still inside 3s taker delay + 2s lookup
        tokio::time::advance(ACKED_ORDER_LOOKUP_DELAY + Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        assert_eq!(tx_lookups.load(Ordering::SeqCst), 0);

        // Delayed fill arrives after 3s taker delay: partial fill (4) + remaining fill (6)
        let ts_fill = UnixNanos::from_millis(start_ms + 3_100);
        let venue_order_id = VenueOrderId::from("88001");
        let mut ws_order = binary_option_test_order(
            88_001,
            client_order_index,
            "open",
            "0.51",
            "10.0000",
            "6.0000",
            TEST_NEXT_NONCE,
        );
        ws_order.market_kind = None;
        ws_order.filled_base_amount = dec!(4.0000);
        ws_order.filled_quote_amount = dec!(2.040000);
        ws_order.side = Some(LighterOrderSide::Buy);
        ws_order.time_in_force = LighterOrderTimeInForce::ImmediateOrCancel;
        ws_order.order_expiry = 0;
        ws_order.timestamp = (start_ms + 3_100) as i64;
        ws_order.created_at = (start_ms + 3_100) as i64;
        ws_order.updated_at = (start_ms + 3_100) as i64;
        ws_order.transaction_time = (start_ms + 3_100) as i64;

        dispatch_lighter_order(
            &ws_order,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            ts_fill,
        );

        let partial_trade: LighterTrade = serde_json::from_value(serde_json::json!({
            "trade_id": 990_001,
            "tx_hash": "delayed-taker-fill-hash",
            "type": "trade",
            "market_id": 17815,
            "size": "4.0000",
            "price": "0.51",
            "usd_amount": "2.040000",
            "ask_id": 1001,
            "bid_id": 88001,
            "ask_client_id": 55,
            "bid_client_id": client_order_index,
            "ask_account_id": 99999,
            "bid_account_id": TEST_ACCOUNT_INDEX_I64,
            "is_maker_ask": true,
            "block_height": 1,
            "timestamp": (start_ms + 3_100) as i64,
            "transaction_time": (start_ms + 3_100) as i64,
            "taker_fee": 4900,
            "maker_fee": 0
        }))
        .unwrap();
        dispatch_lighter_trade(
            &partial_trade,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            ts_fill,
        );

        ws_order.remaining_base_amount = Decimal::ZERO;
        ws_order.filled_base_amount = dec!(10.0000);
        ws_order.status = LighterOrderStatus::Filled;
        dispatch_lighter_order(
            &ws_order,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            ts_fill,
        );
        let final_trade: LighterTrade = serde_json::from_value(serde_json::json!({
            "trade_id": 990_002,
            "tx_hash": "delayed-taker-fill-hash",
            "type": "trade",
            "market_id": 17815,
            "size": "6.0000",
            "price": "0.51",
            "usd_amount": "3.060000",
            "ask_id": 1002,
            "bid_id": 88001,
            "ask_client_id": 56,
            "bid_client_id": client_order_index,
            "ask_account_id": 99999,
            "bid_account_id": TEST_ACCOUNT_INDEX_I64,
            "is_maker_ask": true,
            "block_height": 2,
            "timestamp": (start_ms + 3_150) as i64,
            "transaction_time": (start_ms + 3_150) as i64,
            "taker_fee": 4900,
            "maker_fee": 0
        }))
        .unwrap();
        dispatch_lighter_trade(
            &final_trade,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            ts_fill,
        );

        // Advance past full delayed probe deadline: probe sees confirmed create and makes 0 REST calls
        tokio::time::advance(Duration::from_secs(4)).await;
        probe_task.await.unwrap();
        assert_eq!(tx_lookups.load(Ordering::SeqCst), 0);

        let mut accepted_count = 0;
        let mut fill_qtys = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => {
                    assert_eq!(accepted.client_order_id, cloid);
                    assert_eq!(accepted.venue_order_id, venue_order_id);
                    accepted_count += 1;
                }
                ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
                    assert_eq!(fill.client_order_id, cloid);
                    fill_qtys.push(fill.last_qty);
                }
                other => panic!("unexpected event {other:?}"),
            }
        }

        assert_eq!(accepted_count, 1);
        assert_eq!(
            fill_qtys,
            vec![Quantity::from("4.0000"), Quantity::from("6.0000")]
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test(start_paused = true)]
    async fn binary_option_cancellation_during_taker_delay_preserves_nonce_order_and_resolves() {
        let start_ms = 1_797_485_000_000_u64;
        let (client, instrument, cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            start_ms,
            "1000.000000",
            Some(3_000),
        );

        // Resting order already open on the book
        let resting_cloid = ClientOrderId::from("BO-RESTING-OPEN");
        let resting_venue_id = VenueOrderId::from("77010");
        let mut resting_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(resting_cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.50"))
            .build();
        resting_order
            .apply(TestOrderEventStubs::submitted(&resting_order, account_id()))
            .unwrap();
        resting_order
            .apply(TestOrderEventStubs::accepted(
                &resting_order,
                account_id(),
                resting_venue_id,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(resting_order.clone(), None, None, false)
            .unwrap();
        let resting_index = client
            .dispatch
            .register_create_identity(&resting_order)
            .unwrap();
        client
            .dispatch
            .order_identity(&resting_cloid)
            .unwrap()
            .bind_confirmed_venue_order_id(resting_venue_id);
        client.dispatch.claim_accepted_emission(&resting_cloid);
        client
            .dispatch
            .venue_id_map
            .insert(resting_cloid, VenueOrderBinding::Local(resting_venue_id));

        // Sign delayed taker create (nonce N) and reserve API-key delay window (3000ms)
        let taker_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-TAKER-FIRST"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();
        let taker_plan = client
            .prepare_create_order_plan(&taker_order, None)
            .unwrap();
        let taker_prepared = context.sign_create_order(&taker_plan).unwrap();
        assert_eq!(taker_prepared.nonce, TEST_NEXT_NONCE);

        let taker_delay = client.dispatch.reserve_api_key_delay_ms(
            TEST_ACCOUNT_INDEX_I64,
            TEST_API_KEY_INDEX,
            start_ms as i64,
            taker_prepared.own_delay_ms,
        );
        assert_eq!(taker_delay, 3_000);

        // During the taker delay (+200ms), prepare and sign a cancel on the same API key
        let cancel_cmd = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            resting_cloid,
            Some(resting_venue_id),
            UUID4::new(),
            UnixNanos::from_millis(start_ms + 200),
            None,
            None,
        );

        let cancel_plan = client.prepare_cancel_order_plan(&cancel_cmd).unwrap();
        let cancel_prepared = context.sign_cancel_order(&cancel_plan).unwrap();
        // Strict sequential nonce ordering behind the delayed taker order
        assert_eq!(cancel_prepared.nonce, TEST_NEXT_NONCE + 1);

        // Cancel inherits remaining head-of-line delay (2800ms) on the same API key
        let cancel_delay = client.dispatch.reserve_api_key_delay_ms(
            TEST_ACCOUNT_INDEX_I64,
            TEST_API_KEY_INDEX,
            (start_ms + 200) as i64,
            0,
        );
        assert_eq!(cancel_delay, 2_800);

        client
            .dispatch
            .register_cancel_command(resting_cloid, cancel_cmd.command_id, false);
        client.dispatch.promote_pending_cancel(
            &resting_cloid,
            cancel_cmd.command_id,
            0,
            cancel_prepared.nonce,
            false,
        );

        let cancel_pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(cancel_cmd.command_id),
                emit_cancel_rejected: false,
                strategy_id: strategy_id(),
                instrument_id: instrument.id(),
                client_order_id: resting_cloid,
                venue_order_id: Some(resting_venue_id),
            },
            submitted_at: UnixNanos::from_millis(start_ms + 200),
            expected_delay_ms: cancel_delay,
            nonce: cancel_prepared.nonce,
            nonce_hold_until: Some((start_ms + 200) as i64 + DEFAULT_TX_EXPIRY_MS),
            nonce_allocation_id: cancel_prepared.send_reservation.allocation.id,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: cancel_prepared.tx_hash.clone(),
        };

        let probe_ctx = acked_probe_context(&client);
        let probe_task = tokio::spawn(run_order_probe(Some(cancel_pending), None, probe_ctx));

        // Cancel completes via WebSocket during the head-of-line window
        let mut canceled_frame = binary_option_test_order(
            77_010,
            resting_index,
            "canceled",
            "0.50",
            "10.0000",
            "10.0000",
            cancel_prepared.nonce,
        );
        canceled_frame.market_kind = None;
        canceled_frame.side = Some(LighterOrderSide::Buy);
        canceled_frame.order_expiry = (start_ms + 600_000) as i64;
        canceled_frame.block_height = 3;
        canceled_frame.timestamp = (start_ms + 600) as i64;
        canceled_frame.created_at = start_ms as i64;
        canceled_frame.updated_at = (start_ms + 600) as i64;
        canceled_frame.transaction_time = (start_ms + 600) as i64;

        dispatch_lighter_order(
            &canceled_frame,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(start_ms + 600),
        );

        // Advance past probe sleep; cancel token already cleared so probe exits without REST calls
        tokio::time::advance(ACKED_ORDER_LOOKUP_DELAY + Duration::from_secs(4)).await;
        probe_task.await.unwrap();

        let event = rx.try_recv().expect("expected OrderCanceled");
        assert!(matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled))
                if canceled.client_order_id == resting_cloid
        ));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_binary_option_modify_rejects_linked_order_without_nonce() {
        let now_ms = 1_797_489_450_000_u64;
        let (client, instrument, cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_000_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            None,
        );
        let bo_id = instrument.id();
        let venue_id = VenueOrderId::from("77001");
        let mut linked = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(bo_id)
            .client_order_id(ClientOrderId::from("BO-LINKED-MOD-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.55"))
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![ClientOrderId::from("BO-LINKED-CHILD-1")])
            .build();
        let cloid = linked.client_order_id();
        linked
            .apply(TestOrderEventStubs::submitted(&linked, account_id()))
            .unwrap();
        linked
            .apply(TestOrderEventStubs::accepted(
                &linked,
                account_id(),
                venue_id,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(linked, None, None, false)
            .unwrap();

        client
            .modify_order(ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                bo_id,
                cloid,
                Some(venue_id),
                Some(Quantity::from("12.0000")),
                Some(Price::from("0.56")),
                None,
                UUID4::new(),
                UnixNanos::from_millis(now_ms),
                None,
                None,
            ))
            .unwrap();

        match rx.try_recv().expect("expected OrderModifyDenied") {
            ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) => {
                assert!(denied.reason.as_str().contains("linked order groups"));
            }
            other => panic!("expected OrderModifyDenied, was {other:?}"),
        }

        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap()
                .nonce,
            TEST_NEXT_NONCE,
        );
    }

    #[rstest]
    fn test_binary_option_record_instrument_does_not_overwrite_newer_ws_inactive_status() {
        let now_ms = 1_797_489_450_000_u64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_000_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            None,
        );
        let bo_id = instrument.id();

        // Live bo_market_stats marks market Inactive
        let inactive_stats = LighterBinaryOptionMarketStats {
            symbol: Ustr::from("ETH-UPDOWN-15M-1797489900"),
            market_id: 17_815,
            mid_price: None,
            best_ask_price: None,
            best_bid_price: None,
            last_trade_price: dec!(0.51),
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            lifetime_quote_token_volume: Decimal::ZERO,
            lifetime_base_token_volume: None,
            open_interest: Decimal::ZERO,
            status: LighterMarketStatus::Inactive,
            outcome: 0,
        };

        client
            .binary_option_state
            .apply_market_stats(bo_id, &inactive_stats);

        // Out-of-band REST instrument refresh arrives with newer ts_init and Active status
        let (stale_active, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_489_000_000,
            1_797_490_800_000,
            "1000.000000",
            Some(2_000),
            UnixNanos::from_millis(now_ms + 500),
        );
        client.binary_option_state.record_instrument(&stale_active);

        // Live WS Inactive status is preserved while metadata (ActiveDelay) still updates
        let state = client.binary_option_state.markets.get(&bo_id).unwrap();
        assert_eq!(state.status, LighterMarketStatus::Inactive);
        assert_eq!(state.taker_delay_ms, Some(2_000));
    }

    #[rstest]
    fn test_binary_option_batch_signing_revalidates_live_freeze_without_consuming_nonce() {
        let now_ms = 1_797_489_450_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_000_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            None,
        );
        let bo_id = instrument.id();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(bo_id)
            .client_order_id(ClientOrderId::from("BO-BATCH-REVAL-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.55"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();

        // Freeze market after planning and before signing
        let (frozen, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            true,
            1_797_489_000_000,
            1_797_490_800_000,
            "1000.000000",
            None,
            UnixNanos::from_millis(now_ms + 1_000),
        );
        client.binary_option_state.record_instrument(&frozen);

        let err = context
            .sign_batch_plan(&BatchOrderPlan::Create(Box::new(plan)))
            .err()
            .expect("frozen binary option must fail batch signing");
        assert!(err.to_string().contains("frozen"));
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap()
                .nonce,
            TEST_NEXT_NONCE,
        );
    }

    #[tokio::test(start_paused = true)]
    async fn binary_option_reconnect_with_outstanding_delayed_taker_order_preserves_nonce_and_recovers()
     {
        let start_ms = 1_797_485_000_000_u64;
        let (mut client, instrument, cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            start_ms,
            "1000.000000",
            Some(3_000),
        );

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-RECONNECT-DELAY"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        let cloid = order.client_order_id();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();
        let tx_hash = "delayed-reconnect-hash".to_string();
        let next_nonce_value = Arc::new(AtomicU64::new(TEST_NEXT_NONCE as u64));
        let next_nonce_route = Arc::clone(&next_nonce_value);
        let tx_requested = Arc::new(tokio::sync::Notify::new());
        let tx_requested_route = Arc::clone(&tx_requested);
        let tx_hash_route = tx_hash.clone();

        let tx_info_json = serde_json::json!({
            "AccountIndex": TEST_ACCOUNT_INDEX_I64,
            "ApiKeyIndex": TEST_API_KEY_INDEX,
            "MarketIndex": 17815,
            "ClientOrderIndex": client_order_index,
            "BaseAmount": 100_000,
            "Price": 51,
            "IsAsk": 0,
            "Type": 0,
            "TimeInForce": 0,
            "ReduceOnly": 0,
            "TriggerPrice": 0,
            "OrderExpiry": 0,
            "Nonce": TEST_NEXT_NONCE
        })
        .to_string();
        let event_info_json = serde_json::json!({
            "m": 17815,
            "ae": "",
            "to": {
                "i": 99123,
                "u": client_order_index,
                "a": TEST_ACCOUNT_INDEX_I64
            }
        })
        .to_string();

        let app = Router::new()
            .route(
                "/api/v1/nextNonce",
                get(move || {
                    let nonce = Arc::clone(&next_nonce_route);

                    async move {
                        axum::Json(serde_json::json!({
                            "code": 200,
                            "nonce": nonce.load(Ordering::SeqCst) as i64,
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/tx",
                get(move || {
                    let notify = Arc::clone(&tx_requested_route);
                    let hash = tx_hash_route.clone();
                    let info = tx_info_json.clone();
                    let event_info = event_info_json.clone();

                    async move {
                        notify.notify_one();
                        axum::Json(serde_json::json!({
                            "code": 200,
                            "hash": hash,
                            "type": LighterTxType::CreateOrder as u8,
                            "info": info,
                            "event_info": event_info,
                            "status": LighterTxStatus::Executed as i32,
                            "account_index": TEST_ACCOUNT_INDEX_I64,
                            "api_key_index": TEST_API_KEY_INDEX,
                            "nonce": TEST_NEXT_NONCE,
                            "block_height": 42
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Create {
                order: Box::new(order),
                client_order_index,
            },
            submitted_at: UnixNanos::from_millis(start_ms),
            expected_delay_ms: 3_000,
            nonce: TEST_NEXT_NONCE,
            nonce_hold_until: Some(start_ms as i64 + DEFAULT_TX_EXPIRY_MS),
            nonce_allocation_id: 1,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: tx_hash.clone(),
        };

        let exec_until_ms = (start_ms + 3_000) as i64;
        client.dispatch.enqueue_pending_sendtx(pending);
        client
            .dispatch
            .ack_pending_sendtx_with_delay(
                Some(TEST_ACCOUNT_INDEX_I64),
                0,
                Some(&tx_hash),
                Some(exec_until_ms),
                UnixNanos::from_millis(start_ms),
                MAX_TAKER_DELAY_MS,
            )
            .unwrap();

        let reconnect_now = UnixNanos::from_millis(start_ms + 500);
        let reconnect_ms = (start_ms + 500) as i64;
        let to_probe = client
            .dispatch
            .take_acked_delayed_txs_to_probe(0, reconnect_ms);
        assert_eq!(to_probe.len(), 1);
        let (mut reprobe_pending, reprobe_until_ms) = to_probe.into_iter().next().unwrap();
        assert_eq!(reprobe_until_ms, exec_until_ms);

        let credential = client.credential.as_ref().unwrap();
        let err = with_clock_hold(
            "refresh nonce with unresolved transaction",
            refresh_nonce_baseline(
                &client.dispatch,
                &client.http_client,
                credential,
                1,
                reconnect_now,
            ),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("waiting for unresolved transactions")
        );

        reprobe_pending.submitted_at = reconnect_now;
        reprobe_pending.expected_delay_ms = 2_500;
        let mut probe = AckedOrderProbe::from_pending(&reprobe_pending).unwrap();
        probe.connection_epoch = None;
        client.clock = Box::leak(Box::new(AtomicTime::new(false, reconnect_now)));
        with_clock_hold("delayed order receipt probe", async {
            let context = acked_probe_context(&client);
            let mut stale_probe = probe.clone();
            stale_probe.connection_epoch = Some(context.connection_epoch.load(Ordering::Acquire) + 1);

            let mut stale_task = Box::pin(run_order_probe(None, Some(stale_probe), context.clone()));
            let mut probe_task = Box::pin(run_order_probe(None, Some(probe), context));
            assert!(futures_util::poll!(&mut stale_task).is_pending());
            assert!(futures_util::poll!(&mut probe_task).is_pending());
            client.clock.set_time(UnixNanos::from_millis(start_ms + 5_000));
            let delay = Duration::from_millis(2_500) + ACKED_ORDER_LOOKUP_DELAY;
            tokio::time::advance(delay.checked_sub(Duration::from_millis(1)).unwrap()).await;
            assert!(futures_util::poll!(&mut stale_task).is_pending());

            tokio::time::advance(Duration::from_millis(1)).await;
            stale_task.await;
            tokio::select! {
                biased;
                () = tx_requested.notified() => {},
                () = &mut probe_task => panic!("probe returned before the venue observed the transaction lookup"),
            }
            probe_task.await;
        }).await;
        tokio::time::resume();

        match rx.try_recv().expect("expected OrderAccepted from receipt") {
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => {
                assert_eq!(accepted.client_order_id, cloid);
                assert_eq!(accepted.venue_order_id, VenueOrderId::from("99123"));
            }
            other => panic!("expected OrderAccepted, was {other:?}"),
        }

        assert!(rx.try_recv().is_err());

        next_nonce_value.store((TEST_NEXT_NONCE + 1) as u64, Ordering::SeqCst);
        let refreshed = tokio::time::timeout(
            Duration::from_secs(60),
            refresh_nonce_baseline(
                &client.dispatch,
                &client.http_client,
                credential,
                1,
                UnixNanos::from_millis(start_ms + 3_500),
            ),
        )
        .await
        .expect("nonce refresh did not complete")
        .unwrap();
        assert_eq!(refreshed, TEST_NEXT_NONCE + 1);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap()
                .nonce,
            TEST_NEXT_NONCE + 1,
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_binary_option_modify_probe_rechecks_late_predicted_execution_time_between_attempts()
     {
        let start_ms = 1_797_489_450_000_u64;
        let tx_lookups = Arc::new(AtomicUsize::new(0));
        let first_lookup_done = Arc::new(tokio::sync::Notify::new());
        let second_lookup_done = Arc::new(tokio::sync::Notify::new());
        let tx_lookups_route = Arc::clone(&tx_lookups);
        let first_notify = Arc::clone(&first_lookup_done);
        let second_notify = Arc::clone(&second_lookup_done);

        let app = Router::new()
            .route(
                "/api/v1/tx",
                get(move || {
                    let tx_lookups = Arc::clone(&tx_lookups_route);
                    let first_notify = Arc::clone(&first_notify);
                    let second_notify = Arc::clone(&second_notify);

                    async move {
                        let count = tx_lookups.fetch_add(1, Ordering::SeqCst) + 1;
                        if count == 1 {
                            first_notify.notify_one();
                        } else if count == 2 {
                            second_notify.notify_one();
                        }

                        axum::Json(serde_json::json!({"code": 21500, "message": "tx not found"}))
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code": 200, "orders": []})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code": 200, "orders": []})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (mut client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_000_000,
            1_797_490_800_000,
            start_ms,
            "1000.000000",
            Some(140),
        );
        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();

        let cloid = ClientOrderId::from("BO-MOD-LATE-ACK-1");
        let venue_id = VenueOrderId::from("88123");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.50"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id()))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id(),
                venue_id,
            ))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let modify_cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            cloid,
            Some(venue_id),
            Some(Quantity::from("10.0000")),
            Some(Price::from("0.55")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(start_ms),
            None,
            None,
        );

        assert!(client.admit_modify_order(&modify_cmd));
        client
            .dispatch
            .set_pending_modify_nonce(&cloid, modify_cmd.command_id, 0, TEST_NEXT_NONCE);

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: modify_cmd.command_id,
                client_order_id: cloid,
                strategy_id: strategy_id(),
                instrument_id: instrument.id(),
                venue_order_id: Some(venue_id),
            },
            submitted_at: UnixNanos::from_millis(start_ms),
            expected_delay_ms: 140,
            nonce: TEST_NEXT_NONCE,
            nonce_hold_until: Some(start_ms as i64 + DEFAULT_TX_EXPIRY_MS),
            nonce_allocation_id: 1,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "modify-late-ack-hash".to_string(),
        };

        client.dispatch.enqueue_pending_sendtx(pending.clone());

        let probe_task = tokio::spawn(run_order_probe(
            Some(pending.clone()),
            None,
            acked_probe_context(&client),
        ));
        tokio::task::yield_now().await;

        // First probe attempt fires after initial 140ms + 2s delay
        tokio::time::advance(Duration::from_millis(2_200)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(2), first_lookup_done.notified())
            .await
            .unwrap();
        assert_eq!(tx_lookups.load(Ordering::SeqCst), 1);

        // Late SendTxAck arrives after attempt 1 with predicted_execution_time_ms = start + 8000ms
        tokio::time::pause();
        let ack_now = UnixNanos::from_millis(start_ms + 2_200);
        client.clock.set_time(ack_now);
        let acked = handle_send_tx_ack_with_delay(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            0,
            200,
            Some(&pending.tx_hash),
            Some((start_ms + 8_000) as i64),
            ack_now,
        );
        assert!(acked.is_some());

        // Advance past normal 2s retry interval (to +4.5s): attempt 2 must still wait for +8s
        client
            .clock
            .set_time(UnixNanos::from_millis(start_ms + 4_500));
        tokio::time::advance(Duration::from_millis(2_300)).await;
        tokio::task::yield_now().await;
        assert_eq!(tx_lookups.load(Ordering::SeqCst), 1);

        // Advance past +8s deadline so attempt 2 runs
        client
            .clock
            .set_time(UnixNanos::from_millis(start_ms + 8_500));
        tokio::time::advance(Duration::from_millis(4_000)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(2), second_lookup_done.notified())
            .await
            .unwrap();
        assert!(tx_lookups.load(Ordering::SeqCst) >= 2);

        client.cancellation_token.cancel();
        probe_task.await.unwrap();
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn test_binary_option_standalone_refresh_updates_freeze_and_taker_delay() {
        let now_ms = 1_797_489_450_000_i64;

        let app = Router::new().route(
            "/api/v1/events",
            get(move || async move {
                let mut page: serde_json::Value = serde_json::from_str(include_str!(
                    "../../test_data/http_binary_option_events.json"
                ))
                .unwrap();
                page["next_cursor"] = serde_json::json!(0);
                let event = &mut page["events"][1];
                event["metadata"]["DelayMsOptions"] =
                    serde_json::json!({"normal": 140, "news": 3200});
                event["metadata"]["ActiveDelay"] = serde_json::json!("news");
                let book = &mut event["order_books"][0];
                book["status"] = serde_json::json!("active");
                book["is_frozen"] = serde_json::json!(true);
                book["start_timestamp"] = serde_json::json!(now_ms - 60_000);
                book["end_timestamp"] = serde_json::json!(now_ms + 300_000);
                book["stats"]["status"] = serde_json::json!("active");
                axum::Json(page)
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (mut client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            now_ms - 60_000,
            now_ms + 300_000,
            now_ms as u64,
            "1000.000000",
            None,
        );
        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        let bo_config = LighterBinaryOptionsConfig::builder().build();

        let count = refresh_binary_option_markets(
            &client.http_client,
            &client.registry,
            &client.ws_client,
            &client.binary_option_state,
            &bo_config,
            client.clock,
        )
        .await
        .unwrap();
        assert!(count >= 1);
        let state = client
            .binary_option_state
            .markets
            .get(&instrument.id())
            .expect("refreshed binary option market");
        assert!(state.is_frozen);
        assert_eq!(state.taker_delay_ms, Some(3_200));
        drop(state);

        // An older overlapping refresh started before the freeze must not undo it
        let older_ts = UnixNanos::from_millis((now_ms - 1_000) as u64);
        let (unfrozen, unfrozen_lifecycle) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            now_ms - 60_000,
            now_ms + 300_000,
            "1000.000000",
            Some(140),
            older_ts,
        );
        client.binary_option_state.record_lifecycle(
            &unfrozen,
            unfrozen_lifecycle,
            older_ts,
            client.binary_option_state.current_epoch(),
        );
        let state_after = client
            .binary_option_state
            .markets
            .get(&instrument.id())
            .unwrap();
        assert!(state_after.is_frozen);
        assert_eq!(state_after.taker_delay_ms, Some(3_200));

        server.abort();
        let _ = server.await;
    }

    #[rstest]
    fn test_binary_option_batch_signing_revalidates_native_gtd_expiry_without_nonce() {
        let now_ms = 1_797_489_450_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_000_000,
            1_797_495_000_000,
            now_ms,
            "1000.000000",
            None,
        );
        // Valid native GTD at planning time (5m + 2s ahead)
        let expire_ns = UnixNanos::from_millis(now_ms + 302_000);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-GTD-SIGN-EXPIRY"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.55"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(expire_ns)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();

        // Advance clock by 2 seconds during batch ACK wait so remaining GTD lifetime < 5m + 1s
        client
            .clock
            .set_time(UnixNanos::from_millis(now_ms + 2_000));
        let err = context
            .sign_create_order(&plan)
            .err()
            .expect("stale native GTD must fail signing");
        assert!(err.to_string().contains("at least 5 minutes"));

        // With use_gtd=false, an elapsed locally managed GTD deadline must also fail signing
        let mut local_gtd_context = context;
        local_gtd_context.use_gtd = false;
        client
            .clock
            .set_time(UnixNanos::from_millis(now_ms + 305_000));
        let err = local_gtd_context
            .sign_batch_plan(&BatchOrderPlan::Create(Box::new(plan)))
            .err()
            .expect("elapsed locally managed GTD must fail signing");
        assert!(err.to_string().contains("already elapsed"));

        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap()
                .nonce,
            TEST_NEXT_NONCE,
        );
    }

    #[tokio::test]
    async fn test_binary_option_refresh_updates_recovered_market_outside_discovery_filter() {
        let now_ms = 1_797_489_450_000_i64;

        let app = Router::new().route(
            "/api/v1/events",
            get(
                move |axum::extract::Query(params): axum::extract::Query<
                    AHashMap<String, String>,
                >| async move {
                    let mut page: serde_json::Value = serde_json::from_str(include_str!(
                        "../../test_data/http_binary_option_events.json"
                    ))
                    .unwrap();
                    page["next_cursor"] = serde_json::json!(0);
                    if params.get("market_ids").map(String::as_str) == Some("17815") {
                        let event = &mut page["events"][1];
                        event["metadata"]["DelayMsOptions"] =
                            serde_json::json!({"normal": 140, "news": 4100});
                        event["metadata"]["ActiveDelay"] = serde_json::json!("news");
                        let book = &mut event["order_books"][0];
                        book["status"] = serde_json::json!("active");
                        book["is_frozen"] = serde_json::json!(true);
                        book["start_timestamp"] = serde_json::json!(now_ms - 60_000);
                        book["end_timestamp"] = serde_json::json!(now_ms + 300_000);
                        book["stats"]["status"] = serde_json::json!("active");
                    } else {
                        page["events"] = serde_json::json!([]);
                    }

                    axum::Json(page)
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (mut client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            now_ms - 60_000,
            now_ms + 300_000,
            now_ms as u64,
            "1000.000000",
            Some(140),
        );
        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();

        // Discovery filter does not return market 17815; follow-up recovery batch must refresh it
        let bo_config = LighterBinaryOptionsConfig::builder()
            .tag("other-category".to_string())
            .build();
        let count = refresh_binary_option_markets(
            &client.http_client,
            &client.registry,
            &client.ws_client,
            &client.binary_option_state,
            &bo_config,
            client.clock,
        )
        .await
        .unwrap();
        assert_eq!(count, 1);
        let state = client
            .binary_option_state
            .markets
            .get(&instrument.id())
            .expect("recovered binary option market refreshed");
        assert!(state.is_frozen);
        assert_eq!(state.taker_delay_ms, Some(4_100));

        server.abort();
        let _ = server.await;
    }

    #[rstest]
    fn test_binary_option_queued_create_and_modify_revalidate_limits_increments_and_precision_at_signing()
     {
        let now_ms = 1_797_485_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "100.000000",
            Some(140),
        );

        let create_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-Q-REVAL-CREATE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.55"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let create_plan = client
            .prepare_create_order_plan(&create_order, None)
            .unwrap();

        let existing = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-Q-REVAL-MOD"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.60"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let mod_cloid = existing.client_order_id();
        cache
            .borrow_mut()
            .add_order(existing, None, None, false)
            .unwrap();

        let modify_cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            mod_cloid,
            Some(VenueOrderId::from("88441")),
            Some(Quantity::from("10.0000")),
            Some(Price::from("0.55")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms),
            None,
            None,
        );

        let modify_plan = client.prepare_modify_order_plan(&modify_cmd).unwrap();

        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();

        // 1. Lower order_quote_limit to 5.000000 before signing queued create and modify
        let (tight_limit_inst, tight_limit_lc) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "5.000000",
            Some(140),
            UnixNanos::from_millis(now_ms + 1_000),
        );
        assert!(client.binary_option_state.record_lifecycle(
            &tight_limit_inst,
            tight_limit_lc,
            UnixNanos::from_millis(now_ms + 1_000),
            client.binary_option_state.current_epoch(),
        ));

        let create_err = context
            .sign_batch_plan(&BatchOrderPlan::Create(Box::new(CreateOrderPlan {
                order: create_plan.order.clone(),
                ..create_plan
            })))
            .err()
            .expect("queued create exceeding lowered order_quote_limit must fail");

        assert!(create_err.to_string().contains("order_quote_limit"));

        let mod_err = context
            .sign_batch_plan(&BatchOrderPlan::Modify(modify_plan.clone()))
            .err()
            .expect("queued modify exceeding lowered order_quote_limit must fail");
        assert!(mod_err.to_string().contains("order_quote_limit"));

        // 2. Widen size_increment on newer instrument snapshot
        let InstrumentAny::BinaryOption(mut widened_bo) = instrument.clone() else {
            panic!("expected BinaryOption");
        };

        widened_bo.size_increment = Quantity::from("3.0000");
        widened_bo.ts_init = UnixNanos::from_millis(now_ms + 2_000);
        client
            .binary_option_state
            .record_instrument(&InstrumentAny::BinaryOption(widened_bo));

        let create_err = context
            .sign_batch_plan(&BatchOrderPlan::Create(Box::new(CreateOrderPlan {
                order: create_plan.order.clone(),
                ..create_plan
            })))
            .err()
            .expect("queued create off updated size_increment must fail");

        assert!(create_err.to_string().contains("size_increment"));

        let mod_err = context
            .sign_batch_plan(&BatchOrderPlan::Modify(modify_plan.clone()))
            .err()
            .expect("queued modify off updated size_increment must fail");
        assert!(mod_err.to_string().contains("size_increment"));

        // 3. Change price_precision on newer instrument snapshot
        let InstrumentAny::BinaryOption(mut reprec_bo) = instrument else {
            panic!("expected BinaryOption");
        };

        reprec_bo.price_precision = 3;
        reprec_bo.price_increment = Price::from("0.001");
        reprec_bo.ts_init = UnixNanos::from_millis(now_ms + 3_000);
        client
            .binary_option_state
            .record_instrument(&InstrumentAny::BinaryOption(reprec_bo));

        let create_err = context
            .sign_batch_plan(&BatchOrderPlan::Create(Box::new(create_plan)))
            .err()
            .expect("queued create with stale precision must fail");
        assert!(create_err.to_string().contains("precision changed"));

        let mod_err = context
            .sign_batch_plan(&BatchOrderPlan::Modify(modify_plan))
            .err()
            .expect("queued modify with stale precision must fail");
        assert!(mod_err.to_string().contains("precision changed"));

        // None of the 6 rejected signing attempts may consume a nonce
        let next_nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap()
            .nonce;
        assert_eq!(next_nonce, TEST_NEXT_NONCE);
    }

    #[rstest]
    fn test_binary_option_status_merge_fails_closed_on_inactive_and_unknown_across_ws_and_rest() {
        let now_ms = 1_797_485_000_000_u64;
        let state = BinaryOptionExecutionState::default();

        let (active_t0, active_lc_t0) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(140),
            UnixNanos::from_millis(now_ms),
        );
        let id = active_t0.id();
        state.record_lifecycle(&active_t0, active_lc_t0, UnixNanos::from_millis(now_ms), 0);

        let make_stats = |status| LighterBinaryOptionMarketStats {
            symbol: Ustr::from("ETH-UPDOWN-15M-1797489900"),
            market_id: 17_815,
            mid_price: Some(Decimal::ZERO),
            best_ask_price: Some(Decimal::ZERO),
            best_bid_price: Some(Decimal::ZERO),
            last_trade_price: Decimal::ZERO,
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            lifetime_quote_token_volume: Decimal::ZERO,
            lifetime_base_token_volume: Some(Decimal::ZERO),
            open_interest: Decimal::ZERO,
            status,
            outcome: 0,
        };

        // 1. WS Active followed by strictly newer record_instrument(Inactive) must fail closed
        state.apply_market_stats(id, &make_stats(LighterMarketStatus::Active));
        let (inactive_t1, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Inactive,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(140),
            UnixNanos::from_millis(now_ms + 1_000),
        );
        state.record_instrument(&inactive_t1);
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::Inactive
        );

        // 2. Subsequent record_instrument(Active) without post-WS REST epoch must NOT reopen
        let (active_t2, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(140),
            UnixNanos::from_millis(now_ms + 2_000),
        );
        state.record_instrument(&active_t2);
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::Inactive
        );

        // 3. Post-WS REST Active can reopen, then WS Unknown must fail closed
        let epoch_before_reopen = state.current_epoch();
        let (active_t3, active_lc_t3) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(140),
            UnixNanos::from_millis(now_ms + 3_000),
        );
        state.record_lifecycle(
            &active_t3,
            active_lc_t3,
            UnixNanos::from_millis(now_ms + 3_000),
            epoch_before_reopen,
        );
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::Active
        );

        state.apply_market_stats(id, &make_stats(LighterMarketStatus::Unknown));
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::Unknown
        );

        // 4. Stale record_instrument(Active) cannot reopen WS Unknown; WS Active can
        let (active_t4, _) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "1000.000000",
            Some(140),
            UnixNanos::from_millis(now_ms + 4_000),
        );
        state.record_instrument(&active_t4);
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::Unknown
        );

        state.apply_market_stats(id, &make_stats(LighterMarketStatus::Active));
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::Active
        );

        // 5. Post-WS REST Unknown fails closed
        let epoch_after_ws = state.current_epoch();
        let mut unknown_lc = active_lc_t3;
        unknown_lc.status = LighterMarketStatus::Unknown;
        state.record_lifecycle(
            &active_t4,
            unknown_lc,
            UnixNanos::from_millis(now_ms + 5_000),
            epoch_after_ws,
        );
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::Unknown
        );

        // 6. Settlement remains strictly monotonic against WS Unknown/Inactive/Active
        state.apply_market_stats(id, &make_stats(LighterMarketStatus::WaitingForSettlement));
        state.apply_market_stats(id, &make_stats(LighterMarketStatus::Unknown));
        state.apply_market_stats(id, &make_stats(LighterMarketStatus::Inactive));
        state.apply_market_stats(id, &make_stats(LighterMarketStatus::Active));
        assert_eq!(
            state.markets.get(&id).unwrap().status,
            LighterMarketStatus::WaitingForSettlement
        );
    }

    #[rstest]
    fn test_binary_option_single_modify_revalidates_against_newer_execution_instrument() {
        let now_ms = 1_797_485_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "100.000000",
            Some(140),
        );

        let existing = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-SINGLE-MOD-REVAL"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.55"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let cloid = existing.client_order_id();
        cache
            .borrow_mut()
            .add_order(existing, None, None, false)
            .unwrap();

        // Update execution-side binary option state with a tighter quote limit without yet updating core cache
        let (tight_inst, tight_lc) = binary_option_fixture_instrument(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            "5.000000",
            Some(140),
            UnixNanos::from_millis(now_ms + 1_000),
        );
        assert!(client.binary_option_state.record_lifecycle(
            &tight_inst,
            tight_lc,
            UnixNanos::from_millis(now_ms + 1_000),
            client.binary_option_state.current_epoch(),
        ));

        let modify_cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            cloid,
            Some(VenueOrderId::from("88442")),
            Some(Quantity::from("10.0000")),
            Some(Price::from("0.55")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms + 1_500),
            None,
            None,
        );

        let credential = client.credential.as_ref().unwrap();
        let err = client
            .prepare_signed_modify_order(&modify_cmd, credential)
            .err()
            .expect("single modify must reject against newer execution-side order_quote_limit");
        assert!(err.to_string().contains("order_quote_limit"));

        let next_nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap()
            .nonce;
        assert_eq!(next_nonce, TEST_NEXT_NONCE);
    }

    #[rstest]
    fn test_binary_option_create_and_modify_denied_without_binary_options_config_while_cancel_allowed()
     {
        let now_ms = 1_797_485_000_000_u64;
        let (mut client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(140),
        );
        // Disable execution-side binary_options config (simulating data-only discovery)
        client.config.binary_options = None;

        let create_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-NO-CFG-CREATE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let create_err = client
            .prepare_create_order_plan(&create_order, None)
            .err()
            .expect("binary option create must fail without execution binary_options config");
        assert!(create_err.to_string().contains("binary_options"));

        let existing = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-NO-CFG-MOD"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.60"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let mod_cloid = existing.client_order_id();
        cache
            .borrow_mut()
            .add_order(existing, None, None, false)
            .unwrap();

        let modify_cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            mod_cloid,
            Some(VenueOrderId::from("88443")),
            Some(Quantity::from("10.0000")),
            Some(Price::from("0.58")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms),
            None,
            None,
        );

        let mod_err = client
            .prepare_modify_order_plan(&modify_cmd)
            .err()
            .expect("binary option modify must fail without execution binary_options config");
        assert!(mod_err.to_string().contains("binary_options"));

        // Neither rejected create nor modify consumed a nonce
        let cancel_cmd = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            mod_cloid,
            Some(VenueOrderId::from("88443")),
            UUID4::new(),
            UnixNanos::from_millis(now_ms),
            None,
            None,
        );

        let cancel_plan = client
            .prepare_cancel_order_plan(&cancel_cmd)
            .expect("cancellations must remain allowed without binary_options config");
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();
        let prepared_cancel = context.sign_cancel_order(&cancel_plan).unwrap();
        assert_eq!(prepared_cancel.nonce, TEST_NEXT_NONCE);
    }

    #[rstest]
    #[case::buy_below_min_quote(OrderSide::Buy, "5.0000", "0.10", false)]
    #[case::sell_below_min_quote_despite_high_no_cost(OrderSide::Sell, "5.0000", "0.10", false)]
    #[case::buy_at_min_quote(OrderSide::Buy, "5.0000", "0.20", true)]
    #[case::sell_at_min_quote(OrderSide::Sell, "5.0000", "0.20", true)]
    fn test_binary_option_min_quote_uses_yes_notional_on_both_sides(
        #[case] side: OrderSide,
        #[case] qty: &str,
        #[case] price: &str,
        #[case] expected_ok: bool,
    ) {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-MINQ-1"))
            .side(side)
            .quantity(Quantity::from(qty))
            .price(Price::from(price))
            .time_in_force(TimeInForce::Gtc)
            .build();

        let result = client.prepare_create_order_plan(&order, None);
        if expected_ok {
            let plan = result.expect("order at min_quote_amount must pass");
            let credential = client.credential.as_ref().unwrap();
            let context = client.fanout_dispatch_context(credential).unwrap();
            let prepared = context.sign_create_order(&plan).unwrap();
            assert_eq!(prepared.nonce, TEST_NEXT_NONCE);
        } else {
            let err = result
                .err()
                .expect("order with P * Q < min_quote_amount must fail");
            assert!(
                err.to_string().contains("min_quote_amount"),
                "expected min_quote_amount error, was: {err}",
            );
        }
    }

    #[rstest]
    fn test_binary_option_margin_account_retains_venue_balance_and_avoids_side_agnostic_denial() {
        let now_ms = 1_797_490_000_000_u64;
        let (_client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );

        let usdc = Currency::USDC();
        let forty = Money::from("40.000000 USDC");

        let state = AccountState::new(
            AccountId::from("LIGHTER-001"),
            AccountType::Margin,
            vec![AccountBalance::new(forty, Money::zero(usdc), forty)],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        let account = MarginAccount::new(state, false);
        assert_eq!(account.account_type(), AccountType::Margin);
        assert!(!account.calculated_account_state());
        assert_eq!(account.balance_free(Some(usdc)), Some(forty));

        // BinaryOption keeps margin_init == 0 so side-agnostic MarginAccount::calculate_initial_margin
        // does not falsely deny a 100 @ 0.65 opening Sell (35 USDC actual cost <= 40 USDC free)
        assert_eq!(instrument.margin_init(), Decimal::ZERO);
        let qty = Quantity::from("100.0000");
        let price = Price::from("0.65");

        let initial_margin = match &instrument {
            InstrumentAny::BinaryOption(bo) => account
                .calculate_initial_margin(bo, qty, price, None)
                .unwrap(),
            other => panic!("expected BinaryOption, was {other:?}"),
        };

        assert_eq!(initial_margin, Money::zero(usdc));

        // Shared notional calculation remains P * Q for min_notional validation on both sides
        let notional = instrument
            .try_calculate_notional_value(qty, price, Some(true))
            .unwrap();
        assert_eq!(notional, Money::from("65.000000 USDC"));
    }

    #[rstest]
    fn test_binary_option_opening_buy_65_and_sell_35_insufficient_funds_consumes_zero_nonces() {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();

        // With 40 USDC free, 100 @ 0.65 BUY (65 USDC) fails without consuming a nonce
        seed_usdc_account_state(&client.dispatch, "40.000000");
        let buy_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-OPEN-BUY-65"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let buy_plan = client.prepare_create_order_plan(&buy_order, None).unwrap();
        let buy_err = context
            .sign_create_order(&buy_plan)
            .err()
            .expect("65 USDC buy must fail with 40 USDC free");
        assert!(
            buy_err
                .to_string()
                .contains("insufficient Lighter USDC collateral"),
            "unexpected error: {buy_err}",
        );

        // 100 @ 0.65 SELL (35 USDC) succeeds and receives the very first nonce
        let sell_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-OPEN-SELL-35"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let sell_plan = client.prepare_create_order_plan(&sell_order, None).unwrap();
        let prepared_sell = context.sign_create_order(&sell_plan).unwrap();
        assert_eq!(prepared_sell.nonce, TEST_NEXT_NONCE);

        // An extra 15 @ 0.65 SELL (5.25 USDC -> 40.25 > 40) is denied, confirming exact 35 USDC reserve
        let extra_sell = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-OPEN-SELL-OVER"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("15.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let extra_sell_plan = client.prepare_create_order_plan(&extra_sell, None).unwrap();
        let extra_err = context
            .sign_create_order(&extra_sell_plan)
            .err()
            .expect("40.25 USDC total sell reserve must fail with 40 USDC free");
        assert!(
            extra_err
                .to_string()
                .contains("insufficient Lighter USDC collateral"),
            "unexpected error: {extra_err}",
        );
    }

    #[rstest]
    fn test_binary_option_competing_orders_modify_cancel_and_position_offsets() {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();
        seed_usdc_account_state(&client.dispatch, "65.000000");

        let buy_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-COMP-BUY"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let buy_cloid = buy_order.client_order_id();
        cache
            .borrow_mut()
            .add_order(buy_order.clone(), None, None, false)
            .unwrap();
        let buy_plan = client.prepare_create_order_plan(&buy_order, None).unwrap();
        let _prepared_buy = context.sign_create_order(&buy_plan).unwrap();

        let sell_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-COMP-SELL"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let sell_plan = client.prepare_create_order_plan(&sell_order, None).unwrap();
        let _prepared_sell = context.sign_create_order(&sell_plan).unwrap();

        let last_issued_before_modify = client
            .dispatch
            .nonce_manager
            .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX);
        let buy_voi = VenueOrderId::from("77001");
        client
            .dispatch
            .venue_id_map
            .insert(buy_cloid, VenueOrderBinding::Observed(buy_voi));

        let modify_up = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            buy_cloid,
            Some(buy_voi),
            Some(Quantity::from("100.0000")),
            Some(Price::from("0.70")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms),
            None,
            None,
        );

        let mod_err = client
            .prepare_signed_modify_order(&modify_up, credential)
            .err()
            .expect("modify above free balance must fail");
        assert!(
            mod_err
                .to_string()
                .contains("insufficient Lighter USDC collateral"),
            "unexpected modify error: {mod_err}",
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            last_issued_before_modify,
        );

        let buy_client_order_index = client
            .dispatch
            .order_identity(&buy_cloid)
            .unwrap()
            .client_order_index;
        let canceled_buy = binary_option_test_order(
            77_001,
            buy_client_order_index,
            "canceled",
            "0.65",
            "100.0000",
            "0.0000",
            1,
        );
        sync_binary_option_order_collateral(
            &canceled_buy,
            Some(buy_cloid),
            Some(&instrument),
            &client.dispatch,
            &client.registry,
        );

        let extra_sell = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-COMP-SELL-EXTRA"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("85.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let extra_plan = client.prepare_create_order_plan(&extra_sell, None).unwrap();
        let _prepared_extra = context.sign_create_order(&extra_plan).unwrap();

        let over_sell = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-COMP-SELL-OVER"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("5.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let over_plan = client.prepare_create_order_plan(&over_sell, None).unwrap();
        let over_err = context
            .sign_create_order(&over_plan)
            .err()
            .expect("66.50 USDC total sell reserve must fail with 65 USDC free");
        assert!(
            over_err
                .to_string()
                .contains("insufficient Lighter USDC collateral"),
            "unexpected error: {over_err}",
        );
    }

    #[tokio::test]
    async fn sync_binary_option_rest_collateral_classifies_external_orders_separately() {
        let now_ms = 1_797_490_000_000_u64;
        let (mut client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        seed_usdc_account_state(&client.dispatch, "65.000000");

        // Register local order (64 USDC: 100 @ 0.64) in cache + dispatch; leave 95999 (1 USDC: 10 @ 0.10) unknown.
        let local_cloid = ClientOrderId::from("BO-REST-LOCAL");
        let local_nautilus_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(local_cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.64"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let local_cloid_idx = client
            .dispatch
            .register_create_identity(&local_nautilus_order)
            .unwrap();
        cache_accepted_order(
            &cache,
            local_nautilus_order,
            VenueOrderId::from("77100"),
            Some(client_id()),
        );
        client.dispatch.venue_id_map.insert(
            local_cloid,
            VenueOrderBinding::Observed(VenueOrderId::from("77100")),
        );

        let local_row = binary_option_test_order(
            77_100,
            local_cloid_idx,
            "open",
            "0.64",
            "100.0000",
            "100.0000",
            1,
        );
        let external_row =
            binary_option_test_order(95_999, 95_999, "open", "0.10", "10.0000", "10.0000", 1);

        let active_body = serde_json::to_string(&LighterOrders {
            code: 200,
            message: None,
            next_cursor: None,
            orders: vec![local_row, external_row],
        })
        .unwrap();

        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(move || {
                    let body = active_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/api/v1/accountOrders",
                get(|| async { r#"{"code":200,"orders":[]}"# }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let raw = LighterRawHttpClient::new(
            client.config.environment,
            Some(format!("http://{addr}")),
            client.config.http_timeout_secs,
            None,
        )
        .unwrap();
        client.http_client =
            LighterHttpClient::from_raw_with_registry(raw, Arc::clone(&client.registry));

        // Drive both the bulk and single-order REST reporting paths so each classifies local vs
        // external rows itself (single-order translation carries a fallback client ID for 95999).
        let reports = client
            .collect_order_reports(
                &GenerateOrderStatusReports::new(
                    UUID4::new(),
                    UnixNanos::from_millis(now_ms),
                    true,
                    Some(instrument.id()),
                    None,
                    None,
                    None,
                    None,
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(reports.len(), 2);

        let single_report = client
            .generate_order_status_report(&GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::from_millis(now_ms),
                Some(instrument.id()),
                None,
                Some(VenueOrderId::from("95999")),
                None,
                None,
            ))
            .await
            .unwrap()
            .expect("single-order report for external order 95999");
        assert_eq!(single_report.venue_order_id, VenueOrderId::from("95999"));

        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();

        let one_usdc_buy = |id: &str| {
            OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id())
                .client_order_id(ClientOrderId::from(id))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("10.0000"))
                .price(Price::from("0.10"))
                .time_in_force(TimeInForce::Gtc)
                .build()
        };

        // 64 local + 1 external + 1 new = 66 > 65 -> denied
        let denied_order = one_usdc_buy("BO-REST-DENIED-1");
        let denied_plan = client
            .prepare_create_order_plan(&denied_order, None)
            .unwrap();
        assert!(
            context
                .sign_create_order(&denied_plan)
                .err()
                .expect("66 USDC must fail with 65 USDC free")
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // Clearing external reserves drops only the external 1 USDC while preserving the local 64 USDC
        client.dispatch.bo_collateral.clear_external_orders();

        // 64 local + 2 new = 66 > 65 -> still denied, proving local 64 USDC stayed intact
        let two_usdc_buy = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-REST-DENIED-2"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("20.0000"))
            .price(Price::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let two_plan = client
            .prepare_create_order_plan(&two_usdc_buy, None)
            .unwrap();
        assert!(
            context
                .sign_create_order(&two_plan)
                .err()
                .expect("66 USDC must still fail after clearing external orders")
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // 64 local + 1 new = 65 <= 65 -> succeeds
        let allowed_order = one_usdc_buy("BO-REST-ALLOWED-1");
        let allowed_plan = client
            .prepare_create_order_plan(&allowed_order, None)
            .unwrap();
        let _prepared = context.sign_create_order(&allowed_plan).unwrap();

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_ws_bo_position_snapshot_and_update_sync_collateral_ledger() {
        let mock = spawn_local_exec_mock_server().await;
        let now_ms = nautilus_core::time::get_atomic_clock_realtime().get_time_ms() as i64;
        let events_fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_events.json"
        ))
        .unwrap();
        let mut active_event = events_fixture["events"][1].clone();
        let mut book_a = active_event["order_books"][0].clone();
        book_a["market_id"] = serde_json::json!(17_815);
        book_a["symbol"] = serde_json::json!("ETH-UPDOWN-15M-1797489900");
        book_a["status"] = serde_json::json!("active");
        book_a["is_frozen"] = serde_json::json!(false);
        book_a["start_timestamp"] = serde_json::json!(now_ms - 60_000);
        book_a["end_timestamp"] = serde_json::json!(now_ms + 900_000);
        book_a["min_base_amount"] = serde_json::json!("5.0000");
        book_a["min_quote_amount"] = serde_json::json!("1.000000");
        book_a["order_quote_limit"] = serde_json::json!("1000.000000");
        book_a["stats"]["market_id"] = serde_json::json!(17_815);
        book_a["stats"]["status"] = serde_json::json!("active");

        let mut book_b = book_a.clone();
        book_b["market_id"] = serde_json::json!(17_816);
        book_b["symbol"] = serde_json::json!("BTC-UPDOWN-15M-1797489900");
        book_b["stats"]["market_id"] = serde_json::json!(17_816);
        active_event["order_books"] = serde_json::json!([book_a, book_b]);
        *mock.events_response.lock().await = serde_json::json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        });

        // 1. Initial subscribed/account_all_positions snapshot opens 17815 (35) and 17816 (12)
        *mock.bo_positions_snapshot.lock().await = serde_json::json!({
            "17815": {
                "market_id": 17_815,
                "sign": -1,
                "size": "100.0000",
                "entry_quote": "35.000000",
                "avg_entry_price": "0.35",
            },
            "17816": {
                "market_id": 17_816,
                "sign": 1,
                "size": "20.0000",
                "entry_quote": "12.000000",
                "avg_entry_price": "0.60",
            },
        });

        let mut config = test_config();
        config.base_url_http = Some(format!("http://{}", mock.addr));
        config.base_url_ws = Some(format!("ws://{}/stream", mock.addr));
        config.binary_options = Some(LighterBinaryOptionsConfig::default());
        let reconnect_registry = nautilus_live::SocketReconnectRegistry::default();
        let (mut client, _cache, mut rx) =
            reconnect_registry.scope(|| create_execution_client_with_config(config));
        client.connect().await.unwrap();

        wait_until_async(
            || async {
                client.dispatch.bo_collateral.position_entry_quote(17_815) == Some(dec!(35))
                    && client.dispatch.bo_collateral.position_entry_quote(17_816) == Some(dec!(12))
            },
            Duration::from_secs(3),
        )
        .await;

        let channel = format!("account_all_positions:{TEST_ACCOUNT_INDEX_I64}");

        // 2. Partial reduction on 17815 omits 17816 -> 17816 entry_quote is retained
        let _ = mock.ws_push_tx.send(serde_json::json!({
            "type": "update/account_all_positions",
            "channel": channel,
            "positions": {},
            "bo_positions": {
                "17815": {
                    "market_id": 17_815,
                    "sign": -1,
                    "size": "40.0000",
                    "entry_quote": "14.000000",
                    "avg_entry_price": "0.35",
                },
            },
        }));
        wait_until_async(
            || async {
                client.dispatch.bo_collateral.position_entry_quote(17_815) == Some(dec!(14))
            },
            Duration::from_secs(3),
        )
        .await;

        assert_eq!(
            client.dispatch.bo_collateral.position_entry_quote(17_816),
            Some(dec!(12)),
        );

        // 3. Reversal on 17815 to Long YES (17.5 USDC)
        let _ = mock.ws_push_tx.send(serde_json::json!({
            "type": "update/account_all_positions",
            "channel": channel,
            "positions": {},
            "bo_positions": {
                "17815": {
                    "market_id": 17_815,
                    "sign": 1,
                    "size": "25.0000",
                    "entry_quote": "17.500000",
                    "avg_entry_price": "0.70",
                },
            },
        }));
        wait_until_async(
            || async {
                client.dispatch.bo_collateral.position_entry_quote(17_815) == Some(dec!(17.5))
            },
            Duration::from_secs(3),
        )
        .await;

        // 4. Explicit zero on 17815 clears its entry_quote while 17816 stays open
        let _ = mock.ws_push_tx.send(serde_json::json!({
            "type": "update/account_all_positions",
            "channel": channel,
            "positions": {},
            "bo_positions": {
                "17815": {
                    "market_id": 17_815,
                    "sign": 1,
                    "size": "0.0000",
                    "entry_quote": "0.000000",
                    "avg_entry_price": "0.00",
                },
            },
        }));
        wait_until_async(
            || async {
                client
                    .dispatch
                    .bo_collateral
                    .position_entry_quote(17_815)
                    .is_none()
            },
            Duration::from_secs(3),
        )
        .await;

        assert_eq!(
            client.dispatch.bo_collateral.position_entry_quote(17_816),
            Some(dec!(12)),
        );

        while rx.try_recv().is_ok() {}

        // 5. Real WS reconnect delivers replacement subscribed/account_all_positions snapshot
        //    with Short NO 10 @ 0.35 (3.50 USDC) on 17815 and omits 17816.
        *mock.bo_positions_snapshot.lock().await = serde_json::json!({
            "17815": {
                "market_id": 17_815,
                "sign": -1,
                "size": "10.0000",
                "entry_quote": "3.500000",
                "avg_entry_price": "0.35",
            },
        });
        let handle = reconnect_registry
            .handle(client_id(), Ustr::from("lighter-user-streams"))
            .unwrap();
        assert_eq!(
            handle.request_reconnect(),
            nautilus_live::SocketReconnectRequestOutcome::Accepted,
        );

        let bo_a = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");

        let report = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(ExecutionEvent::Report(ExecutionReport::Position(report))) =
                    rx.recv().await
                    && report.instrument_id == bo_a
                    && report.quantity == Quantity::from("10.0000")
                {
                    break report;
                }
            }
        })
        .await
        .expect("reconnect snapshot must emit Short 10 BO position report");

        assert_eq!(report.position_side, PositionSide::Short);
        assert_eq!(report.avg_px_open, Some(dec!(0.65)));
        assert_eq!(
            client.dispatch.bo_collateral.position_entry_quote(17_815),
            Some(dec!(3.50)),
        );
        assert_eq!(
            client.dispatch.bo_collateral.position_entry_quote(17_816),
            None,
        );

        client.disconnect().await.unwrap();
        mock.server.abort();
    }

    #[rstest]
    fn test_binary_option_dispatch_ignores_stale_version_retired_replay_and_tracks_uncached_bo() {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();
        seed_usdc_account_state(&client.dispatch, "85.000000");

        // Create and bind a resting Buy 100 @ 0.80 (80 USDC) at order_version 2
        let buy_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-VER-BUY"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.80"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let buy_cloid = buy_order.client_order_id();
        cache
            .borrow_mut()
            .add_order(buy_order.clone(), None, None, false)
            .unwrap();
        let buy_plan = client.prepare_create_order_plan(&buy_order, None).unwrap();
        let prepared = context.sign_create_order(&buy_plan).unwrap();
        let identity = client.dispatch.order_identity(&buy_cloid).unwrap();
        let buy_cloid_idx = identity.client_order_index;
        client.dispatch.enqueue_pending_sendtx_with_delay(
            TEST_ACCOUNT_INDEX_I64,
            PendingSendTx {
                batch_id: None,
                connection_epoch: 0,
                kind: PendingSendTxKind::Create {
                    order: Box::new(buy_order),
                    client_order_index: buy_cloid_idx,
                },
                submitted_at: UnixNanos::from_millis(now_ms),
                expected_delay_ms: 0,
                nonce: prepared.nonce,
                nonce_hold_until: None,
                nonce_allocation_id: prepared.send_reservation.allocation.id,
                api_key_index: prepared.api_key_index,
                tx_hash: prepared.tx_hash,
            },
            now_ms as i64,
            0,
        );

        // 1. Live working frame at order_version 2 binds venue_order_id at 0.80 (80 USDC),
        // then an out-of-order stale working frame (order_version 1, cheaper 0.40) must NOT lower reserve
        let mut open_v2 = binary_option_test_order(
            77_010,
            buy_cloid_idx,
            "open",
            "0.80",
            "100.0000",
            "100.0000",
            1,
        );
        open_v2.order_version = Some(2);
        dispatch_lighter_order(
            &open_v2,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms),
        );

        let mut stale_frame = open_v2;
        stale_frame.price = dec!(0.40);
        stale_frame.base_price = 40;
        stale_frame.order_version = Some(1);
        dispatch_lighter_order(
            &stale_frame,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms),
        );

        // Extra 20 @ 0.50 (10 USDC -> 80 + 10 = 90 > 85) must still be denied
        let extra = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-VER-EXTRA"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("20.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let extra_plan = client.prepare_create_order_plan(&extra, None).unwrap();
        assert!(
            context
                .sign_create_order(&extra_plan)
                .err()
                .unwrap()
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // 2. Retire local order -> late Open replay must NOT re-insert it into collateral
        client.dispatch.retire_order_identity(&buy_cloid);
        let mut late_open = stale_frame.clone();
        late_open.order_version = Some(3);
        dispatch_lighter_order(
            &late_open,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms + 1),
        );

        // 3. Uncached external BO market (market_index=19999) reserves 50 USDC (100 @ 0.50)
        let mut uncached_bo = stale_frame;
        uncached_bo.order_index = 88_010;
        uncached_bo.order_id = "88010".to_string();
        uncached_bo.client_order_index = 999_999;
        uncached_bo.client_order_id = "999999".to_string();
        uncached_bo.market_index = 19_999;
        uncached_bo.price = dec!(0.50);
        uncached_bo.order_version = None;
        dispatch_lighter_order(
            &uncached_bo,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms + 2),
        );

        // 50 USDC reserved by uncached market + 40 USDC buy (80 @ 0.50) = 90 > 85 must fail
        let over = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-UNCACHED-OVER"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("80.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let over_plan = client.prepare_create_order_plan(&over, None).unwrap();
        assert!(
            context
                .sign_create_order(&over_plan)
                .err()
                .unwrap()
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // While 35 USDC buy (70 @ 0.50 -> 50 + 35 = 85 <= 85) succeeds, confirming late_open did not leak
        let fits = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-UNCACHED-FITS"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("70.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let fits_plan = client.prepare_create_order_plan(&fits, None).unwrap();
        let _prepared_fits = context.sign_create_order(&fits_plan).unwrap();
    }

    #[rstest]
    fn test_binary_option_confirm_modify_commits_collateral_before_clearing_pending() {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();
        seed_usdc_account_state(&client.dispatch, "85.000000");

        // Resting Buy 100 @ 0.50 (50 USDC)
        let buy_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-REST-MOD"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let buy_cloid = buy_order.client_order_id();
        cache
            .borrow_mut()
            .add_order(buy_order.clone(), None, None, false)
            .unwrap();
        let buy_plan = client.prepare_create_order_plan(&buy_order, None).unwrap();
        let mut prepared_buy = context.sign_create_order(&buy_plan).unwrap();
        prepared_buy.rollback_guard.disarm();
        let buy_cloid_idx = client
            .dispatch
            .order_identity(&buy_cloid)
            .unwrap()
            .client_order_index;
        let buy_voi = VenueOrderId::from("77020");
        client
            .dispatch
            .venue_id_map
            .insert(buy_cloid, VenueOrderBinding::Observed(buy_voi));

        // Modify upward to 100 @ 0.80 (80 USDC) through full admission + pending tx registration
        let cmd_id = UUID4::new();

        let modify_cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            buy_cloid,
            Some(buy_voi),
            Some(Quantity::from("100.0000")),
            Some(Price::from("0.80")),
            None,
            cmd_id,
            UnixNanos::from_millis(now_ms),
            None,
            None,
        );

        assert!(client.admit_modify_order(&modify_cmd));
        let mut prepared_mod = client
            .prepare_signed_modify_order(&modify_cmd, credential)
            .unwrap();

        // Seed initial working order in millisecond-scale `updated_at` (`1_797_490_000_000`) with `Some(0)`
        // so REST confirmation in second-scale `updated_at` (`1_797_490_001`) exercises ms -> s normalization
        let mut initial_ws = binary_option_test_order(
            77_020,
            buy_cloid_idx,
            "open",
            "0.50",
            "100.0000",
            "100.0000",
            prepared_mod.nonce - 1,
        );
        initial_ws.updated_at = 1_797_490_000_000_i64;
        initial_ws.order_version = Some(0);
        dispatch_lighter_order(
            &initial_ws,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms),
        );

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: prepared_mod.send_reservation.connection_epoch,
            kind: PendingSendTxKind::Modify {
                command_id: cmd_id,
                strategy_id: strategy_id(),
                instrument_id: instrument.id(),
                client_order_id: buy_cloid,
                venue_order_id: Some(buy_voi),
            },
            submitted_at: UnixNanos::from_millis(now_ms),
            expected_delay_ms: 0,
            nonce: prepared_mod.nonce,
            nonce_hold_until: None,
            nonce_allocation_id: prepared_mod.send_reservation.allocation.id,
            api_key_index: prepared_mod.api_key_index,
            tx_hash: prepared_mod.tx_hash.clone(),
        };

        client.dispatch.enqueue_pending_sendtx_with_delay(
            credential.account_index(),
            pending.clone(),
            now_ms as i64,
            0,
        );
        prepared_mod.rollback_guard.disarm();
        assert!(client.dispatch.has_pending_modify(&buy_cloid));

        // REST probe confirms the executed modification (100 @ 0.80) using second-scale `updated_at`
        // (`1_797_490_001` > `1_797_490_000_000` once normalized to nanos) and explicit `order_version: Some(0)`
        let mut confirmed_order = initial_ws.clone();
        confirmed_order.price = dec!(0.80);
        confirmed_order.base_price = 80;
        confirmed_order.nonce = prepared_mod.nonce;
        confirmed_order.block_height = 2;
        confirmed_order.timestamp = 1_797_490_001;
        confirmed_order.updated_at = 1_797_490_001;
        confirmed_order.transaction_time = 1_797_490_001_000_000_i64;

        confirm_modify_order(&pending, &acked_probe_context(&client), &confirmed_order).unwrap();
        assert!(
            !client.dispatch.has_pending_modify(&buy_cloid),
            "confirm_modify_order must clear pending modify state",
        );
        let events = drain_events(&mut rx);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, ExecutionEvent::Order(OrderEventAny::Updated(_)))),
            "expected OrderUpdated event from REST modify confirmation, was {events:?}",
        );

        // Delayed pre-modify WS row in millisecond-scale `updated_at` (`1_797_490_000_000` < `1_797_490_001`s)
        // with `order_version: Some(0)` must NOT reduce committed 80 USDC reserve back to 50 USDC (s -> ms)
        initial_ws.updated_at = 1_797_490_000_000_i64;
        dispatch_lighter_order(
            &initial_ws,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms + 2),
        );

        // Reserve must stay at 80 USDC (NOT revert to 50): a 20 @ 0.50 buy (+10 -> 90 > 85) fails
        let extra = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-POST-REST-MOD-OVER"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("20.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let extra_plan = client.prepare_create_order_plan(&extra, None).unwrap();
        let err = context
            .sign_create_order(&extra_plan)
            .err()
            .expect("80 + 10 = 90 > 85 must fail after REST-confirmed upward modify");
        assert!(
            err.to_string()
                .contains("insufficient Lighter USDC collateral"),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    fn test_binary_option_unowned_stale_report_and_cached_modify_keep_exact_collateral() {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();
        seed_usdc_account_state(&client.dispatch, "100.000000");

        let voi = VenueOrderId::from("77030");
        let cached_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-CACHED-UNOWNED"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let (_, cloid) = cache_accepted_order(&cache, cached_order, voi, Some(client_id()));

        // 1. Newer unowned working report at 80 @ 0.80 (64 USDC) with partial fill buffered in pending_status
        let mut newer_unowned =
            binary_option_test_order(77_030, 990_030, "open", "0.80", "100.0000", "80.0000", 1);
        newer_unowned.filled_base_amount = dec!(20.0000);
        newer_unowned.filled_quote_amount = dec!(16.000000);
        newer_unowned.block_height = 2;
        newer_unowned.timestamp = 1_797_490_005;
        newer_unowned.updated_at = 1_797_490_005;
        newer_unowned.transaction_time = 1_797_490_005_000_000_i64;
        dispatch_lighter_order(
            &newer_unowned,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms + 5),
        );

        // 2. Older unowned report (`updated_at = 1_797_490_001`) discarded by publish_unowned_status must NOT reduce reserve (64 -> 40)
        let mut older_unowned = newer_unowned.clone();
        older_unowned.price = dec!(0.50);
        older_unowned.base_price = 50;
        older_unowned.timestamp = 1_797_490_001;
        older_unowned.updated_at = 1_797_490_001;
        older_unowned.transaction_time = 1_797_490_001_000_000_i64;
        dispatch_lighter_order(
            &older_unowned,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms + 6),
        );

        // 64 USDC (80 @ 0.80) + 40 USDC (80 @ 0.50) = 104 > 100 must fail (proves reserve stayed at 64, not 40)
        let over = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-STALE-CHECK-OVER"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("80.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let over_plan = client.prepare_create_order_plan(&over, None).unwrap();
        assert!(
            context
                .sign_create_order(&over_plan)
                .err()
                .unwrap()
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        // 3. Versionless modify on cached unowned order (80 @ 0.85 = 68 USDC) followed by unowned WS working + terminal
        let cmd_id = UUID4::new();

        let modify_cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            cloid,
            Some(voi),
            Some(Quantity::from("100.0000")),
            Some(Price::from("0.85")),
            None,
            cmd_id,
            UnixNanos::from_millis(now_ms + 10),
            None,
            None,
        );

        assert!(client.admit_modify_order(&modify_cmd));
        let _prepared_mod = client
            .prepare_signed_modify_order(&modify_cmd, credential)
            .unwrap();

        // Unowned WS working frame arrives for the same voi: must NOT double-count (68 + 64 = 132)
        let mut working_after_mod = newer_unowned;
        working_after_mod.updated_at = 1_797_490_006;
        working_after_mod.timestamp = 1_797_490_006;
        working_after_mod.transaction_time = 1_797_490_006_000_000_i64;
        dispatch_lighter_order(
            &working_after_mod,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms + 11),
        );

        // 100 - 68 = 32 USDC free -> a 20 @ 0.50 buy (10 USDC) must succeed (would fail if double-counted)
        let fits = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-NO-DOUBLE-COUNT"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("20.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let fits_plan = client.prepare_create_order_plan(&fits, None).unwrap();
        let _prepared_fits = context.sign_create_order(&fits_plan).unwrap();

        // Unowned WS terminal cancel for voi must release the promoted Local(cloid) reserve completely
        let mut terminal_unowned = working_after_mod;
        terminal_unowned.status = LighterOrderStatus::Canceled;
        terminal_unowned.remaining_base_amount = Decimal::ZERO;
        terminal_unowned.updated_at = 1_797_490_007;
        terminal_unowned.timestamp = 1_797_490_007;
        terminal_unowned.transaction_time = 1_797_490_007_000_000_i64;
        dispatch_lighter_order(
            &terminal_unowned,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            client.core.account_id,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from_millis(now_ms + 12),
        );

        // Remaining reserve is only 10 USDC (`fits`), so an 85 USDC buy (100 @ 0.85) now fits (95 <= 100)
        let after_cancel = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-AFTER-UNOWNED-CANCEL"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.85"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let after_plan = client
            .prepare_create_order_plan(&after_cancel, None)
            .unwrap();
        let _prepared_after = context.sign_create_order(&after_plan).unwrap();
    }

    #[rstest]
    #[case::index_probe_exhausted(true)]
    #[case::nonce_refresh(false)]
    fn binary_option_failed_create_preparation_releases_reservations(
        #[case] exhaust_client_indexes: bool,
    ) {
        let (client, instrument, _, _) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            1_797_490_000_000,
            "1000.000000",
            Some(0),
        );
        seed_usdc_account_state(&client.dispatch, "65.000000");
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-CREATE-PREPARATION"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let cloid = order.client_order_id();
        let index = client.dispatch.derive_client_order_index(&cloid);

        let occupied = if exhaust_client_indexes {
            (0..=CLOID_INDEX_PROBE_LIMIT)
                .map(|attempt| {
                    let cloid = ClientOrderId::new(format!("BO-COLLISION-{attempt}"));
                    (client.dispatch.register_cloid(index, cloid).unwrap(), cloid)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let nonce_refresh =
            (!exhaust_client_indexes).then(|| client.nonce_submission_gate.try_write().unwrap());

        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        let error = context.sign_create_order(&plan).err().unwrap();
        drop(nonce_refresh);

        let expected = if exhaust_client_indexes {
            format!(
                "Lighter client_order_index probe exhausted after {} attempts for cloid {cloid}",
                CLOID_INDEX_PROBE_LIMIT + 1,
            )
        } else {
            "Lighter nonce refresh is in progress".to_string()
        };

        assert_eq!(error.to_string(), expected);
        assert!(!client.dispatch.order_identities.contains_key(&cloid));
        assert_eq!(client.dispatch.cloid_map.len(), occupied.len());

        for (index, cloid) in occupied {
            assert_eq!(
                client
                    .dispatch
                    .cloid_map
                    .get(&index)
                    .map(|entry| *entry.value()),
                Some(cloid),
            );
        }

        let replacement = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-CREATE-AFTER-PREPARATION-FAILURE"))
            .side(OrderSide::Buy)
            .quantity(order.quantity())
            .price(order.price().unwrap())
            .time_in_force(TimeInForce::Gtc)
            .build();
        let plan = client
            .prepare_create_order_plan(&replacement, None)
            .unwrap();
        let prepared = context.sign_create_order(&plan).unwrap();
        assert_eq!(prepared.nonce, TEST_NEXT_NONCE);
    }

    #[tokio::test]
    async fn test_binary_option_aborted_send_before_tx_releases_collateral() {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        let credential = client.credential.as_ref().unwrap().clone();
        let context = client.fanout_dispatch_context(&credential).unwrap();
        seed_usdc_account_state(&client.dispatch, "65.000000");

        // Hold sequencer turn 0 so the BO create task blocks inside `send_reservation.wait_for_turn()`
        let blocker = context.build_tx_context().unwrap();

        let buy_1 = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-ABORTED-BEFORE-SEND"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let plan_1 = client.prepare_create_order_plan(&buy_1, None).unwrap();
        let prepared_1 = context.sign_create_order(&plan_1).unwrap();

        let send_ctx = client.fanout_dispatch_context(&credential).unwrap();
        let handle = tokio::spawn(async move {
            send_ctx.send_create_order(prepared_1).await;
        });

        tokio::task::yield_now().await;

        // Abort before transmission (simulating shutdown during `wait_for_turn`)
        handle.abort();
        let _ = handle.await;
        drop(blocker);

        // Aborted order's 65 USDC collateral reservation must have been released on drop
        let buy_2 = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-AFTER-ABORT-FITS"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.65"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let plan_2 = client.prepare_create_order_plan(&buy_2, None).unwrap();
        let _prepared_2 = context.sign_create_order(&plan_2).unwrap();
    }

    #[tokio::test]
    async fn test_binary_option_aborted_modify_before_tx_restores_original_collateral() {
        let now_ms = 1_797_490_000_000_u64;
        let (client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_489_900_000,
            1_797_490_800_000,
            now_ms,
            "1000.000000",
            Some(0),
        );
        let credential = client.credential.as_ref().unwrap().clone();
        let context = client.fanout_dispatch_context(&credential).unwrap();
        seed_usdc_account_state(&client.dispatch, "85.000000");

        // Resting Buy 100 @ 0.50 (50 USDC)
        let buy_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-MOD-ABORT-BASE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let buy_cloid = buy_order.client_order_id();
        let buy_voi = VenueOrderId::from("77050");
        cache
            .borrow_mut()
            .add_order(buy_order.clone(), None, None, false)
            .unwrap();
        let buy_plan = client.prepare_create_order_plan(&buy_order, None).unwrap();
        let mut prepared_buy = context.sign_create_order(&buy_plan).unwrap();
        prepared_buy.rollback_guard.disarm();
        prepared_buy.send_reservation.release();
        client
            .dispatch
            .venue_id_map
            .insert(buy_cloid, VenueOrderBinding::Observed(buy_voi));

        // 1. Single modify upward 50 -> 80 USDC aborted while waiting for sequencer turn
        let blocker = context.build_tx_context().unwrap();
        let cmd_id_1 = UUID4::new();

        let modify_1 = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            buy_cloid,
            Some(buy_voi),
            Some(Quantity::from("100.0000")),
            Some(Price::from("0.80")),
            None,
            cmd_id_1,
            UnixNanos::from_millis(now_ms + 1),
            None,
            None,
        );

        assert!(client.admit_modify_order(&modify_1));
        let prepared_mod_1 = client
            .prepare_signed_modify_order(&modify_1, &credential)
            .unwrap();

        let mod_res = prepared_mod_1.send_reservation;
        let mod_guard = prepared_mod_1.rollback_guard;
        let handle = tokio::spawn(async move {
            let _guard = mod_guard;
            mod_res.wait_for_turn().await;
        });

        tokio::task::yield_now().await;
        handle.abort();
        let _ = handle.await;
        drop(blocker);

        assert!(!client.dispatch.has_pending_modify(&buy_cloid));

        // 2. Batch modify upward 50 -> 80 USDC dropped before enqueue also rolls back cleanly
        let cmd_id_2 = UUID4::new();

        let modify_2 = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument.id(),
            buy_cloid,
            Some(buy_voi),
            Some(Quantity::from("100.0000")),
            Some(Price::from("0.80")),
            None,
            cmd_id_2,
            UnixNanos::from_millis(now_ms + 2),
            None,
            None,
        );

        assert!(client.admit_modify_order(&modify_2));
        let prepared_mod_2 = client
            .prepare_signed_modify_order(&modify_2, &credential)
            .unwrap();
        let batch_tx = PreparedBatchTx::from(prepared_mod_2);
        drop(batch_tx);

        assert!(!client.dispatch.has_pending_modify(&buy_cloid));

        // 50 USDC original resting reserve stays intact: 70 @ 0.50 (+35 -> 85 <= 85) fits,
        // whereas 80 @ 0.50 (+40 -> 90 > 85) is denied (proves original 50 USDC reserve was preserved)
        let over = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-AFTER-MOD-ABORT-OVER"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("80.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let over_plan = client.prepare_create_order_plan(&over, None).unwrap();
        assert!(
            context
                .sign_create_order(&over_plan)
                .err()
                .unwrap()
                .to_string()
                .contains("insufficient Lighter USDC collateral")
        );

        let fits = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-AFTER-MOD-ABORT-FITS"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("70.0000"))
            .price(Price::from("0.50"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let fits_plan = client.prepare_create_order_plan(&fits, None).unwrap();
        let _prepared_fits = context.sign_create_order(&fits_plan).unwrap();
    }
}
