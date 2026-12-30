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
    collections::{BTreeSet, hash_map::Entry},
    future::Future,
    sync::Arc,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::{
    cache::Cache,
    enums::LogLevel,
    live::{runner::try_get_data_event_sender, sender::EventSender},
    messages::{
        DataEvent, ExecutionReport,
        execution::{
            GenerateFillReports, GenerateOrderStatusReports, GeneratePositionStatusReports,
            QueryOrder,
        },
    },
    msgbus,
    msgbus::TypedHandler,
};
use nautilus_core::{
    UUID4, UnixNanos, datetime::unix_nanos_to_iso8601, string::secret::SecretString,
    time::AtomicTime,
};
use nautilus_execution::reconciliation::inferred_reconciliation_trade_ids;
use nautilus_live::{ExecutionClientCore, ExecutionEventEmitter};
use nautilus_model::{
    enums::{OrderSide, OrderStatus, PositionSide},
    events::OrderEventAny,
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::Order,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::Quantity,
};
use rust_decimal::Decimal;
use zeroize::Zeroizing;

use super::{
    LOG_TARGET, LighterExecutionClient, ORDER_EVENTS_PATTERN,
    binary_options::{
        BinaryOptionExecutionState, is_binary_option_in_payout, is_binary_option_instrument,
        is_binary_option_market, is_binary_option_order, is_binary_option_settlement_trade,
        is_binary_option_trade, mark_missing_payout_cached_bo_positions_skipped,
        recover_binary_option_instrument_if_needed, recover_binary_option_markets,
        recover_missing_bo_trade_markets, retain_valid_bo_position_reports,
        scope_includes_market_id, sync_binary_option_rest_order_collateral,
    },
    probes::{
        AckedOrderProbe, AckedOrderProbeContext, pending_modify_report_ready,
        query_unanswered_create, recover_modify_from_order,
    },
    recovery::{
        bind_cached_child_order, cached_child_evidence_pending, child_fill_from_report,
        order_matches_identity, position_deferred_fills_pending, position_fills_pending,
        record_child_order_fills, record_observed_order_version, recover_report_fills,
        recover_terminal_reports, request_child_report_recoveries, spawn_child_recoveries,
        spawn_child_recovery,
    },
    startup::startup_status_revision,
    stream::{refresh_swept_terminal, store_pending_modify_order},
};
use crate::{
    common::{
        credential::{Credential, scrub_auth},
        enums::LighterOrderStatus,
        parse::parse_optional_millis_to_nanos,
        symbol::MarketRegistry,
    },
    http::{
        client::{LIGHTER_REST_PAGE_SIZE, LighterHttpClient},
        models::{LighterOrder, LighterTrade},
        query::{
            LighterAccountActiveOrdersQuery, LighterAccountInactiveOrdersQuery,
            LighterSortDirection, LighterTradeSortBy, LighterTradesQuery,
        },
    },
    signing::auth_token::build_auth_token_for,
    websocket::{
        client::LighterWebSocketClient,
        dispatch::{
            DeferredOrderEvents, LIGHTER_INSTRUMENT_CACHE, MAX_RECONCILIATION_PAGES,
            ObservedChildFill, OrderIdentity, OrderReportLookup, PositionSnapshotCoverage,
            TradeDedupSource, UnownedTrade, WsDispatchState, collect_order, fills_for_order,
            parse_http_order_to_report,
        },
        parse::{
            LighterCommissionError, parse_lighter_trade_id, parse_optional_order_timestamp,
            parse_ws_fill_report, trade_venue_order_id,
        },
    },
};

/// Format a `start_secs-end_secs` window for Lighter's `between_timestamps`
/// query parameter. The venue excludes the upper second, while the report
/// command includes its end timestamp.
pub(super) fn format_between_timestamps(
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
    ts_now: UnixNanos,
) -> Option<String> {
    let (start, end) = match (start, end) {
        (None, None) => return None,
        (Some(s), Some(e)) => (s, e),
        (Some(s), None) => (s, ts_now),
        (None, Some(e)) => (UnixNanos::from(0), e),
    };

    let start_secs = start.as_seconds();
    let end_secs = end.as_seconds() + 1;
    Some(format!("{start_secs}-{end_secs}"))
}

pub(super) fn outside_report_window(
    timestamp: UnixNanos,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> bool {
    start.is_some_and(|start| timestamp < start) || end.is_some_and(|end| timestamp > end)
}

#[derive(Debug)]
pub(super) struct AppliedFillSubscription(pub(super) TypedHandler<OrderEventAny>);

impl Drop for AppliedFillSubscription {
    fn drop(&mut self) {
        msgbus::unsubscribe_order_events(ORDER_EVENTS_PATTERN.into(), &self.0);
    }
}

// `covers_window` is only meaningful for an account-wide sweep. Retention is per
// account, so a market-scoped sweep can serve nothing while older trades for that
// market have already been evicted by newer trades in other markets.
pub(super) struct FillSweep {
    pub(super) reports: Vec<FillReport>,
    pub(super) trade_metadata: AHashMap<TradeId, RestTradeMetadata>,
    pub(super) covers_window: bool,
    pub(super) oldest_served: Option<UnixNanos>,
    pub(super) withheld_instruments: AHashSet<InstrumentId>,
}

#[derive(Clone, Debug)]
pub(super) struct RestTradeMetadata {
    pub(super) order_version: Option<u64>,
    pub(super) position_before: Option<Decimal>,
}

#[derive(Debug, thiserror::Error)]
#[error("incomplete Lighter order reports: {detail}")]
struct IncompleteOrderReports {
    reports: Vec<OrderStatusReport>,
    withheld_instruments: AHashSet<InstrumentId>,
    detail: String,
}

fn incomplete_order_reports(
    reports: Vec<OrderStatusReport>,
    detail: impl Into<String>,
    withheld_instruments: AHashSet<InstrumentId>,
) -> anyhow::Error {
    anyhow::Error::new(IncompleteOrderReports {
        reports,
        withheld_instruments,
        detail: detail.into(),
    })
}

fn partial_order_reports(error: &anyhow::Error) -> Vec<OrderStatusReport> {
    error
        .downcast_ref::<IncompleteOrderReports>()
        .map_or_default(|incomplete| incomplete.reports.clone())
}

fn withheld_order_instruments(error: &anyhow::Error) -> AHashSet<InstrumentId> {
    error
        .downcast_ref::<IncompleteOrderReports>()
        .map_or_default(|incomplete| incomplete.withheld_instruments.clone())
}

pub(super) fn is_commission_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<LighterCommissionError>().is_some())
}

fn fill_reports_for_mass_status(result: anyhow::Result<FillSweep>) -> anyhow::Result<FillSweep> {
    match result {
        Err(e) if is_commission_error(&e) => Err(e),
        Err(e) => {
            log::warn!(
                target: LOG_TARGET, "Lighter fill report generation failed: {}",
                scrub_auth(&format!("{e:#}")),
            );
            Ok(FillSweep {
                reports: Vec::new(),
                trade_metadata: AHashMap::new(),
                covers_window: false,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            })
        }
        Ok(sweep) => Ok(sweep),
    }
}

impl LighterExecutionClient {
    pub(super) fn includes_instrument(&self, instrument_id: InstrumentId) -> bool {
        self.binary_options_config().is_some() || !is_binary_option_instrument(instrument_id)
    }

    fn is_eligible_flat_position_product(
        &self,
        instrument_id: InstrumentId,
        is_bo: bool,
        payout_check_ts: UnixNanos,
    ) -> bool {
        if !is_bo {
            return true;
        }

        self.binary_options_config().is_some()
            && !is_binary_option_in_payout(
                &self.binary_option_state,
                &self.dispatch,
                &self.registry,
                instrument_id,
                payout_check_ts,
            )
    }

    pub(super) fn add_flat_mass_status_positions(
        &self,
        position_reports: &mut Vec<PositionStatusReport>,
        position_coverage: &PositionSnapshotCoverage,
        touched: impl Iterator<Item = InstrumentId>,
        ts_init: UnixNanos,
        payout_check_ts: UnixNanos,
    ) -> bool {
        let touched_instruments: AHashSet<_> = touched.collect();
        if touched_instruments.is_empty() {
            return true;
        }

        let position_instruments: AHashSet<InstrumentId> = position_reports
            .iter()
            .map(|report| report.instrument_id)
            .collect();
        let cache = self.core.cache();
        let mut touched_instruments: Vec<InstrumentId> = touched_instruments.into_iter().collect();
        let mut complete = true;
        touched_instruments.sort_unstable();

        for instrument_id in touched_instruments {
            let Some((is_perp, is_bo, size_precision)) =
                cached_position_product(&cache, &instrument_id)
            else {
                complete = false;
                continue;
            };

            if (!is_perp && !is_bo)
                || !self.is_eligible_flat_position_product(instrument_id, is_bo, payout_check_ts)
            {
                continue;
            }

            let Some(market_id) = self.registry.market_index(&instrument_id) else {
                complete = false;
                continue;
            };

            if !position_coverage.covers_market(market_id, is_bo) {
                complete = false;
                continue;
            }

            if position_instruments.contains(&instrument_id) {
                continue;
            }

            position_reports.push(PositionStatusReport::new(
                self.core.account_id,
                instrument_id,
                PositionSide::Flat,
                Quantity::zero(size_precision),
                ts_init,
                ts_init,
                Some(UUID4::new()),
                None,
                None,
            ));
        }

        complete
    }

    pub(super) async fn collect_mass_status_reports(
        &self,
        order_cmd: &GenerateOrderStatusReports,
        fill_cmd: &GenerateFillReports,
        startup_markets: &AHashSet<InstrumentId>,
    ) -> anyhow::Result<(Vec<OrderStatusReport>, FillSweep, bool)> {
        let mut fills = fill_reports_for_mass_status(
            self.paginate_fill_reports(fill_cmd, Some(startup_markets))
                .await,
        )
        .context("Lighter fill reconciliation failed")?;

        if self.binary_options_config().is_none() {
            fills
                .reports
                .retain(|report| !is_binary_option_instrument(report.instrument_id));
            fills
                .withheld_instruments
                .retain(|id| !is_binary_option_instrument(*id));
        }

        let fill_reports = &fills.reports;
        let withheld_instruments = &mut fills.withheld_instruments;
        Self::log_report_receipt(fill_reports.len(), "FillReport", fill_cmd.log_receipt_level);

        self.recover_startup_bo_markets(startup_markets).await;

        let mut order_scope = if startup_markets.is_empty() {
            vec![None]
        } else {
            startup_markets
                .iter()
                .filter(|id| {
                    self.includes_instrument(**id) && self.registry.market_index(id).is_some()
                })
                .map(|id| Some(*id))
                .collect::<Vec<_>>()
        };

        order_scope.sort_unstable();

        let mut order_reports = Vec::new();
        let mut reports_complete = true;
        if !startup_markets.is_empty()
            && startup_markets
                .iter()
                .any(|id| self.includes_instrument(*id) && self.registry.market_index(id).is_none())
        {
            reports_complete = false;
        }

        for instrument_id in order_scope {
            let mut order_cmd = order_cmd.clone();
            order_cmd.instrument_id = instrument_id;
            let (reports, complete) = self
                .collect_mass_status_orders(&order_cmd, fill_reports, withheld_instruments)
                .await;
            order_reports.extend(reports);
            reports_complete &= complete;
        }

        reports_complete &= self
            .collect_missing_fill_market_orders(
                order_cmd,
                fill_reports,
                &mut order_reports,
                withheld_instruments,
            )
            .await;

        let mut fills =
            self.recheck_mass_status_reports(&mut order_reports, fills, &mut reports_complete);
        link_fill_client_order_ids(&order_reports, &mut fills.reports);

        if !startup_markets.is_empty() {
            order_reports.retain(|report| startup_markets.contains(&report.instrument_id));
            fills
                .withheld_instruments
                .retain(|id| startup_markets.contains(id));
        }

        Ok((order_reports, fills, reports_complete))
    }

    async fn collect_missing_fill_market_orders(
        &self,
        order_cmd: &GenerateOrderStatusReports,
        fill_reports: &[FillReport],
        order_reports: &mut Vec<OrderStatusReport>,
        withheld_instruments: &mut AHashSet<InstrumentId>,
    ) -> bool {
        let mut reported_orders: AHashSet<VenueOrderId> = order_reports
            .iter()
            .map(|report| report.venue_order_id)
            .collect();
        let mut fill_markets: Vec<i64> = fill_reports
            .iter()
            .filter(|report| !reported_orders.contains(&report.venue_order_id))
            .filter_map(|report| self.registry.market_index(&report.instrument_id))
            .collect::<AHashSet<_>>()
            .into_iter()
            .collect();
        fill_markets.sort_unstable();

        let mut complete = true;

        for market_index in fill_markets {
            let Some(instrument_id) = self.registry.instrument_id(market_index) else {
                complete = false;
                continue;
            };

            let mut market_cmd = GenerateOrderStatusReports::new(
                UUID4::new(),
                order_cmd.ts_init,
                false,
                Some(instrument_id),
                order_cmd.start,
                None,
                None,
                None,
                None,
            );

            market_cmd.log_receipt_level = LogLevel::Debug;

            let order_result = self
                .collect_order_reports(&market_cmd, Some(fill_reports))
                .await;
            complete &= order_result.is_ok();

            let reports = match order_result {
                Ok(reports) => reports,
                Err(e) => {
                    withheld_instruments.extend(withheld_order_instruments(&e));
                    log::warn!(
                        target: LOG_TARGET, "Lighter order report generation failed: {}",
                        scrub_auth(&format!("{e:#}")),
                    );
                    partial_order_reports(&e)
                }
            };

            reported_orders.extend(reports.iter().map(|report| report.venue_order_id));
            order_reports.extend(reports);
        }

        if fill_reports
            .iter()
            .any(|report| !reported_orders.contains(&report.venue_order_id))
        {
            complete = false;
        }

        complete
    }

    async fn collect_mass_status_orders(
        &self,
        order_cmd: &GenerateOrderStatusReports,
        fill_reports: &[FillReport],
        withheld_instruments: &mut AHashSet<InstrumentId>,
    ) -> (Vec<OrderStatusReport>, bool) {
        // Preserve successful reports if a later market or history page fails.
        // Retry the active leg only when the failed request produced nothing.
        let order_result = self
            .collect_order_reports(order_cmd, Some(fill_reports))
            .await;

        match order_result {
            Ok(reports) => (reports, true),
            Err(e) => {
                withheld_instruments.extend(withheld_order_instruments(&e));
                log::warn!(
                    target: LOG_TARGET, "Lighter order report generation failed: {}",
                    scrub_auth(&format!("{e:#}")),
                );
                let partial = partial_order_reports(&e);
                let reports = if partial.is_empty() {
                    let mut active_cmd = GenerateOrderStatusReports::new(
                        UUID4::new(),
                        order_cmd.ts_init,
                        true,
                        order_cmd.instrument_id,
                        None,
                        None,
                        None,
                        None,
                        None,
                    );

                    active_cmd.log_receipt_level = LogLevel::Debug;
                    let active_result = self
                        .collect_order_reports(&active_cmd, Some(fill_reports))
                        .await;

                    match active_result {
                        Ok(reports) => reports,
                        Err(e) => {
                            withheld_instruments.extend(withheld_order_instruments(&e));
                            log::warn!(
                                target: LOG_TARGET, "Lighter active order report generation incomplete: {}",
                                scrub_auth(&format!("{e:#}")),
                            );
                            partial_order_reports(&e)
                        }
                    }
                } else {
                    partial
                };

                (reports, false)
            }
        }
    }

    pub(super) fn verify_report_api_key(&self) -> impl Future<Output = anyhow::Result<()>> + use<> {
        let unverified = self
            .credential
            .as_ref()
            .filter(|credential| {
                !self.core.session_established() && credential.ecdsa_key().is_some()
            })
            .map(|credential| (self.http_client.clone(), credential.clone()));

        async move {
            if let Some((client, credential)) = unverified {
                client.verify_ecdsa_api_key(Some(&credential)).await?;
            }

            Ok(())
        }
    }

    pub(super) async fn collect_order_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
        fills: Option<&[FillReport]>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let mut client = self.report_client();
        client.exclude_binary_options = fills.is_some() && self.binary_options_config().is_none();
        let sweep = client.collect_order_status_reports(cmd).await;
        if let Some(context) = self.child_probe_context() {
            request_child_report_recoveries(&self.core, &context, &sweep, fills);

            if fills.is_none() {
                recover_terminal_reports(&sweep, &context).await;
            }
        }

        finish_order_reports(&self.core, &self.dispatch, sweep, cmd, fills)
    }

    fn recheck_mass_status_reports(
        &self,
        orders: &mut Vec<OrderStatusReport>,
        fills: FillSweep,
        reports_complete: &mut bool,
    ) -> FillSweep {
        let mut fills = filter_fill_reports(&self.core, &self.dispatch, fills);
        *reports_complete &= fills.covers_window;
        self.retain_mass_status_orders(orders, &mut fills, reports_complete);
        fills
    }

    pub(super) fn retain_mass_status_orders(
        &self,
        orders: &mut Vec<OrderStatusReport>,
        fills: &mut FillSweep,
        reports_complete: &mut bool,
    ) {
        orders.retain(|report| {
            if order_report_ready(&self.core, &self.dispatch, report, &fills.reports) {
                return true;
            }

            *reports_complete = false;
            fills.withheld_instruments.insert(report.instrument_id);
            false
        });
    }

    pub(super) fn publish_terminal_fill_bundles(
        &self,
        orders: &mut Vec<OrderStatusReport>,
        fills: &[FillReport],
        position_coverage: &PositionSnapshotCoverage,
        payout_check_ts: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut bundled = AHashSet::new();

        for report in orders.iter() {
            let skip_bo_bundle = is_binary_option_instrument(report.instrument_id)
                && (is_binary_option_in_payout(
                    &self.binary_option_state,
                    &self.dispatch,
                    &self.registry,
                    report.instrument_id,
                    payout_check_ts,
                ) || !self
                    .registry
                    .market_index(&report.instrument_id)
                    .is_some_and(|market_id| position_coverage.covers_market(market_id, true)));

            if !matches!(
                report.order_status,
                OrderStatus::Canceled | OrderStatus::Expired
            ) || skip_bo_bundle
                || report
                    .client_order_id
                    .and_then(|id| self.dispatch.order_identity(&id))
                    .is_none()
                || !order_report_ready(&self.core, &self.dispatch, report, fills)
                || !fills_for_order(report, fills).any(|fill| fill.ts_event > report.ts_last)
            {
                continue;
            }

            // The mass reconciler sorts timestamps; the paired path applies real fills first
            let paired = fills_for_order(report, fills).cloned().collect();
            let bundle = ExecutionReport::OrderWithFills(Box::new(report.clone()), paired);
            self.emitter.try_send_execution_report(bundle)?;
            bundled.insert(report.venue_order_id);
        }

        orders.retain(|report| !bundled.contains(&report.venue_order_id));
        Ok(())
    }

    pub(super) fn report_client(&self) -> LighterReportClient {
        let cache = self.core.cache();
        for order in cache.orders_open_refs(
            Some(&self.core.venue),
            None,
            None,
            Some(&self.core.account_id),
            None,
        ) {
            bind_cached_child_order(&self.dispatch, &order, self.core.account_id);
        }

        self.order_report_client()
    }

    pub(super) fn order_report_client(&self) -> LighterReportClient {
        LighterReportClient {
            http_client: self.http_client.clone(),
            ws_client: self.ws_client.clone(),
            data_sender: try_get_data_event_sender(),
            binary_option_state: self.binary_option_state.clone(),
            credential: self.credential.clone(),
            account_id: self.core.account_id,
            registry: Arc::clone(&self.registry),
            clock: self.clock,
            markets: self.dispatch.active_markets.clone(),
            dispatch: self.dispatch.clone(),
            binary_options_enabled: self.binary_options_config().is_some(),
            exclude_binary_options: false,
        }
    }

    pub(super) fn report_instruments(
        &self,
        instrument_id: Option<InstrumentId>,
    ) -> AHashMap<InstrumentId, InstrumentAny> {
        let cache = self.core.cache();
        let mut map: AHashMap<InstrumentId, InstrumentAny> = match instrument_id {
            Some(instrument_id) => cache
                .instrument(&instrument_id)
                .map(|instrument| (instrument_id, instrument.clone()))
                .into_iter()
                .collect(),
            None => cache
                .instruments(&self.core.venue, None)
                .into_iter()
                .map(|instrument| (instrument.id(), instrument.clone()))
                .collect(),
        };

        match instrument_id {
            Some(instrument_id) => {
                if !map.contains_key(&instrument_id)
                    && let Some(instrument) = LIGHTER_INSTRUMENT_CACHE.get(&instrument_id)
                {
                    map.insert(instrument_id, instrument.value().clone());
                }
            }
            None => {
                for entry in LIGHTER_INSTRUMENT_CACHE.iter() {
                    if entry.key().venue == self.core.venue {
                        map.entry(*entry.key())
                            .or_insert_with(|| entry.value().clone());
                    }
                }
            }
        }

        map
    }

    pub(super) fn cached_position_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<(Vec<PositionStatusReport>, bool, PositionSnapshotCoverage)> {
        cached_position_reports(
            &self.core,
            &self.dispatch,
            &self.registry,
            cmd,
            self.binary_options_config()
                .is_some()
                .then_some(&self.binary_option_state),
            self.clock.get_time_ns(),
        )
    }

    pub(super) async fn paginate_fill_reports(
        &self,
        cmd: &GenerateFillReports,
        changed_markets: Option<&AHashSet<InstrumentId>>,
    ) -> anyhow::Result<FillSweep> {
        let mut client = self.report_client();
        client.exclude_binary_options =
            changed_markets.is_some() && self.binary_options_config().is_none();
        let mut instruments = self.report_instruments(cmd.instrument_id);
        let mut markets = BTreeSet::new();
        let result = client
            .collect_fill_reports(cmd, &mut instruments, &mut markets, changed_markets)
            .await;
        let result = finish_fill_reports(&self.core, &self.dispatch, markets, result);

        if let Some(context) = self.child_probe_context() {
            spawn_child_recoveries(&context);
        }

        result
    }
}

pub(super) struct LighterReportClient {
    pub(super) http_client: LighterHttpClient,
    ws_client: LighterWebSocketClient,
    data_sender: Option<EventSender<DataEvent>>,
    binary_option_state: BinaryOptionExecutionState,
    credential: Option<Credential>,
    account_id: AccountId,
    pub(super) registry: Arc<MarketRegistry>,
    clock: &'static AtomicTime,
    markets: Arc<dashmap::DashSet<i64>>,
    pub(super) dispatch: WsDispatchState,
    binary_options_enabled: bool,
    exclude_binary_options: bool,
}

#[derive(Default)]
pub(super) struct OrderReportSweep {
    pub(super) orders: Vec<(i64, OrderStatusReport, Option<u64>)>,
    pub(super) reductions: AHashMap<VenueOrderId, Decimal>,
    pub(super) markets: BTreeSet<i64>,
    pub(super) error: Option<anyhow::Error>,
    pub(super) partial: bool,
}

impl LighterReportClient {
    pub(super) fn publish_recovered_instrument(&self, instrument: &InstrumentAny) {
        LighterExecutionClient::apply_instrument(
            &self.registry,
            &self.ws_client,
            instrument.clone(),
        );

        if let Some(sender) = &self.data_sender {
            let _ = sender.send(DataEvent::Data(instrument.clone().into()));
        }
    }

    pub(super) async fn query_order(
        &self,
        cmd: &QueryOrder,
        emitter: &ExecutionEventEmitter,
        child_context: Option<&AckedOrderProbeContext>,
    ) -> anyhow::Result<()> {
        if let Some(context) = child_context
            && let Some(probe) = AckedOrderProbe::for_query(cmd, &self.dispatch)
        {
            return query_unanswered_create(cmd, &probe, context).await;
        }

        let credential = self
            .credential
            .as_ref()
            .context("Lighter query_order requires credentials")?;

        if self.binary_options_enabled {
            recover_binary_option_instrument_if_needed(
                &self.http_client,
                &self.registry,
                &self.ws_client,
                self.data_sender.as_ref(),
                Some(&self.binary_option_state),
                cmd.instrument_id,
                None,
            )
            .await;
        }

        let lookup = OrderReportLookup::new(
            &self.registry,
            &self.dispatch,
            Some(cmd.instrument_id),
            Some(&cmd.client_order_id),
            cmd.venue_order_id.as_ref(),
        )?;

        let order = collect_order(&self.http_client, &self.registry, credential, &lookup).await?;

        let Some(order) = order else {
            dispatch_query_order_report(None, cmd, &self.dispatch, emitter);
            return Ok(());
        };

        self.publish_queried_order(cmd, &order, &lookup, credential, emitter, child_context)
            .await
    }

    async fn publish_queried_order(
        &self,
        cmd: &QueryOrder,
        order: &LighterOrder,
        lookup: &OrderReportLookup,
        credential: &Credential,
        emitter: &ExecutionEventEmitter,
        child_context: Option<&AckedOrderProbeContext>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            order.owner_account_index == credential.account_index()
                && self.registry.instrument_id(order.market_index) == Some(cmd.instrument_id),
            "Lighter order lookup returned a different account or instrument"
        );

        let venue_order_id = VenueOrderId::new(&order.order_id);

        if !self.dispatch.restore_cached_order(
            venue_order_id,
            order.client_order_index,
            cmd.instrument_id,
        ) {
            return Ok(());
        }

        let child = self
            .dispatch
            .order_identity(&cmd.client_order_id)
            .filter(|identity| identity.child_fill_baseline().is_some());

        if child.as_ref().is_some_and(|identity| {
            !order_matches_identity(
                order,
                identity.instrument_id,
                identity.venue_order_id(),
                &self.registry,
                credential,
            )
        }) {
            return Ok(());
        }

        record_child_order_fills(&self.dispatch, &self.registry, credential, order);
        record_observed_order_version(order, &self.dispatch, &self.registry, credential);

        if let Some(context) = child_context {
            self.buffer_terminal_modify_query(cmd, order, venue_order_id);

            if recover_modify_from_order(order, context) {
                return Ok(());
            }

            recover_report_fills(order, context, true).await?;
        }

        let verified_local_cloid = Some(cmd.client_order_id).filter(|cloid| {
            self.dispatch.client_order_index(cloid) == Some(order.client_order_index)
        });

        sync_binary_option_rest_order_collateral(
            order,
            verified_local_cloid,
            &self.dispatch,
            &self.registry,
        );

        let parsed = lookup.parse(
            order,
            &self.registry,
            self.account_id,
            self.clock.get_time_ns(),
            &self.dispatch,
        )?;

        if child.is_some() && !self.dispatch.has_pending_modify(&cmd.client_order_id) {
            if let Some(context) = child_context {
                spawn_child_recovery(cmd.client_order_id, order.filled_base_amount, context);
            }

            return Ok(());
        }

        let report = lookup.translate(&self.dispatch, parsed);
        dispatch_query_order_report(
            Some((order.client_order_index, report)),
            cmd,
            &self.dispatch,
            emitter,
        );
        Ok(())
    }

    fn buffer_terminal_modify_query(
        &self,
        cmd: &QueryOrder,
        order: &LighterOrder,
        venue_order_id: VenueOrderId,
    ) {
        if !order.status.is_terminal()
            || order.order_id.parse::<i64>().ok() != Some(order.order_index)
            || self
                .dispatch
                .resolve_client_order_index_for_venue(order.client_order_index, venue_order_id)
                != Some(cmd.client_order_id)
        {
            return;
        }

        let mut events = self.dispatch.order_events.lock();
        if self.dispatch.has_pending_modify(&cmd.client_order_id) {
            store_pending_modify_order(events.entry(cmd.client_order_id).or_default(), order, None);
        }
    }

    pub(super) async fn collect_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> OrderReportSweep {
        let mut sweep = OrderReportSweep {
            markets: self.markets.iter().map(|market| *market).collect(),
            ..Default::default()
        };

        if self.exclude_binary_options && cmd.instrument_id.is_none() {
            sweep
                .markets
                .retain(|market_id| !is_binary_option_market(&self.registry, *market_id));
        }

        sweep.error = self.collect_orders(cmd, &mut sweep).await.err();
        sweep
    }

    async fn collect_orders(
        &self,
        cmd: &GenerateOrderStatusReports,
        sweep: &mut OrderReportSweep,
    ) -> anyhow::Result<()> {
        let Some(credential) = &self.credential else {
            log::warn!(target: LOG_TARGET, "Lighter generate_order_status_reports: no credentials");

            return Ok(());
        };

        let auth = build_auth_token_for(credential)
            .context("failed to mint Lighter auth token for report fetch")?;
        let ts_init = self.clock.get_time_ns();

        let (market_indices, unregistered_markets) = self
            .resolve_order_report_markets(cmd, credential, &auth, ts_init, sweep)
            .await?;

        if market_indices.is_empty() {
            if !unregistered_markets.is_empty() {
                sweep.partial = true;
                anyhow::bail!(
                    "unregistered Lighter market_ids skipped in order reports: {unregistered_markets:?}",
                );
            }

            log::debug!(
                target: LOG_TARGET, "Lighter generate_order_status_reports: no active markets yet; returning empty",
            );

            return Ok(());
        }

        sweep.partial = true;
        self.collect_orders_active(market_indices, credential, &auth, ts_init, sweep)
            .await?;

        // Inactive orders (filled / canceled) are required when the engine
        // asks for non-`open_only` reports during a wider reconciliation.
        // Pagination is followed because a single market can hold more than
        // 200 historical inactive orders for a long-running account. The
        // venue-side `between_timestamps` window is set when `cmd.start`
        // / `cmd.end` are present so the venue, not the client, scopes the
        // pagination: important under the 60 req/min REST quota.
        if !cmd.open_only {
            self.collect_orders_inactive(cmd, credential, &auth, ts_init, sweep)
                .await?;
        }

        if !unregistered_markets.is_empty() {
            log::warn!(
                target: LOG_TARGET, "Skipped unregistered Lighter market_ids in order reports: {unregistered_markets:?}",
            );
            anyhow::bail!(
                "unregistered Lighter market_ids skipped in order reports: {unregistered_markets:?}",
            );
        }

        Ok(())
    }

    async fn resolve_order_report_markets(
        &self,
        cmd: &GenerateOrderStatusReports,
        credential: &Credential,
        auth: &SecretString,
        ts_init: UnixNanos,
        sweep: &mut OrderReportSweep,
    ) -> anyhow::Result<(Vec<i64>, Vec<i64>)> {
        // Lighter exposes accountActiveOrders only per-market. Mass-status
        // requests with no scope iterate over account-active markets rather
        // than fanning out to every registered market, since the venue's REST
        // rate limit (60 req/min) would make a 180-market fan-out take
        // minutes. Account streams seed this set from live order, trade, and
        // position frames; if startup reconciliation reaches this path before
        // any market is known, one unscoped inactive-order page walk seeds it
        // from historical account activity.
        if cmd.instrument_id.is_none() && sweep.markets.is_empty() {
            self.collect_active_markets_from_inactive_orders(
                &mut sweep.markets,
                credential,
                auth,
                cmd,
                ts_init,
            )
            .await?;
        }

        sweep
            .markets
            .extend(self.markets.iter().map(|market| *market));
        self.recover_order_report_bo_markets(cmd.instrument_id, &sweep.markets)
            .await;

        if let Some(id) = cmd.instrument_id {
            let idx = self.registry.market_index(&id).ok_or_else(|| {
                anyhow::anyhow!("no Lighter market_index for order report instrument {id}")
            })?;

            return Ok((vec![idx], Vec::new()));
        }

        if self.exclude_binary_options {
            sweep
                .markets
                .retain(|market_id| !is_binary_option_market(&self.registry, *market_id));
        }

        let mut unregistered_markets = Vec::new();

        if self.binary_options_enabled {
            sweep.markets.retain(|market_id| {
                let registered = self.registry.instrument_id(*market_id).is_some();
                if !registered {
                    unregistered_markets.push(*market_id);
                }

                registered
            });
        }

        Ok((
            sweep.markets.iter().copied().collect(),
            unregistered_markets,
        ))
    }

    async fn recover_order_report_bo_markets(
        &self,
        instrument_id: Option<InstrumentId>,
        markets: &BTreeSet<i64>,
    ) {
        if !self.binary_options_enabled {
            return;
        }

        if let Some(id) = instrument_id {
            recover_binary_option_instrument_if_needed(
                &self.http_client,
                &self.registry,
                &self.ws_client,
                self.data_sender.as_ref(),
                Some(&self.binary_option_state),
                id,
                None,
            )
            .await;
            return;
        }

        let missing_ids: Vec<i64> = markets
            .iter()
            .copied()
            .filter(|&market_id| market_id > 0 && self.registry.instrument_id(market_id).is_none())
            .collect();

        if !missing_ids.is_empty()
            && let Err(e) = recover_binary_option_markets(
                &self.http_client,
                &self.registry,
                &self.ws_client,
                self.data_sender.as_ref(),
                Some(&self.binary_option_state),
                &missing_ids,
                None,
                None,
            )
            .await
        {
            log::warn!(
                target: LOG_TARGET, "Failed to recover Lighter binary option instruments for order reports: {e:?}",
            );
        }
    }

    async fn collect_orders_active(
        &self,
        market_indices: Vec<i64>,
        credential: &Credential,
        auth: &SecretString,
        ts_init: UnixNanos,
        sweep: &mut OrderReportSweep,
    ) -> anyhow::Result<()> {
        let mut active_errors = Vec::new();

        // Active orders are by definition still open. Returning them
        // unconditionally even when `cmd.start` is set: an open order's
        // last activity can predate the lookback window without changing
        // the fact that the order is currently live and reconciliation
        // needs to know about it.
        for market_index in market_indices {
            let query = Zeroizing::new(LighterAccountActiveOrdersQuery {
                authorization: None,
                auth: Some(auth.clone()),
                account_index: credential.account_index(),
                market_id: market_index,
                market_type: None,
            });

            let active = match self.http_client.get_account_active_orders(&query).await {
                Ok(response) => response,
                Err(e) => {
                    let detail = format!(
                        "failed to fetch Lighter active orders for market_index={market_index}: {}",
                        scrub_auth(&format!("{e:#}")),
                    );
                    log::warn!(target: LOG_TARGET, "{detail}",);
                    active_errors.push(detail);
                    continue;
                }
            };

            active_errors.extend(self.collect_active_order_page(
                &active.orders,
                credential,
                ts_init,
                sweep,
                market_index,
            ));
        }

        if !active_errors.is_empty() {
            anyhow::bail!(active_errors.join("; "));
        }

        Ok(())
    }

    fn collect_active_order_page(
        &self,
        orders: &[LighterOrder],
        credential: &Credential,
        ts_init: UnixNanos,
        sweep: &mut OrderReportSweep,
        market_index: i64,
    ) -> Vec<String> {
        let mut active_errors = Vec::new();

        for order in orders {
            if self.exclude_binary_options && is_binary_option_order(order) {
                continue;
            }

            let report = match validate_order_report_owner(order, credential).and_then(|()| {
                sync_binary_option_rest_order_collateral(
                    order,
                    None,
                    &self.dispatch,
                    &self.registry,
                );
                sweep.markets.insert(order.market_index);
                record_child_order_fills(&self.dispatch, &self.registry, credential, order);
                self.parse_sweep_order(order, ts_init, "active", market_index)
            }) {
                Ok(report) => report,
                Err(e) => {
                    log::warn!(target: LOG_TARGET, "Skipping Lighter active order: {e:#}");
                    active_errors.push(e.to_string());
                    continue;
                }
            };

            let reduced_qty = order.initial_base_amount - report.quantity.as_decimal();
            if reduced_qty > Decimal::ZERO {
                sweep.reductions.insert(report.venue_order_id, reduced_qty);
            }

            sweep
                .orders
                .push((order.client_order_index, report, order.order_version));
        }

        active_errors
    }

    async fn collect_active_markets_from_inactive_orders(
        &self,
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

            let response = self
                .http_client
                .get_account_inactive_orders(&query)
                .await
                .context("failed to seed Lighter active markets from inactive orders")?;

            for order in &response.orders {
                if self.exclude_binary_options && is_binary_option_order(order) {
                    continue;
                }

                record_child_order_fills(&self.dispatch, &self.registry, credential, order);

                if cmd.end.is_some_and(|end| {
                    parse_optional_order_timestamp(order.updated_at).is_ok_and(|ts| ts > end)
                }) {
                    continue;
                }

                markets.insert(order.market_index);
                orders_seen += 1;
            }

            let Some(next) = response.next_cursor.filter(|cursor| !cursor.is_empty()) else {
                break;
            };

            anyhow::ensure!(
                seen_cursors.insert(next.clone()),
                "Lighter active-market seed repeated cursor `{next}`",
            );
            cursor = Some(next);
        }

        if orders_seen > 0 {
            log::debug!(
                target: LOG_TARGET, "Seeded Lighter active markets from {orders_seen} inactive order report(s)"
            );
        }

        Ok(())
    }

    async fn collect_orders_inactive(
        &self,
        cmd: &GenerateOrderStatusReports,
        credential: &Credential,
        auth: &SecretString,
        ts_init: UnixNanos,
        sweep: &mut OrderReportSweep,
    ) -> anyhow::Result<()> {
        sweep
            .markets
            .extend(self.markets.iter().map(|market| *market));

        if self.exclude_binary_options && cmd.instrument_id.is_none() {
            sweep
                .markets
                .retain(|market_id| !is_binary_option_market(&self.registry, *market_id));
        }

        let inactive_markets: Vec<i64> = match cmd.instrument_id {
            Some(id) => self.registry.market_index(&id).map_or_default(|m| vec![m]),
            None => sweep.markets.iter().copied().collect::<Vec<_>>(),
        };

        let between_timestamps = format_between_timestamps(cmd.start, cmd.end, ts_init);
        let mut inactive_errors = Vec::new();

        for market_id in inactive_markets {
            let mut cursor: Option<String> = None;
            let mut seen_cursors = AHashSet::new();
            let mut pages = 0_usize;
            loop {
                pages += 1;

                if pages > MAX_RECONCILIATION_PAGES {
                    anyhow::bail!(
                        "Lighter inactive-order reconciliation exceeded {MAX_RECONCILIATION_PAGES} pages for market_index={market_id}",
                    );
                }

                let query = Zeroizing::new(LighterAccountInactiveOrdersQuery {
                    authorization: None,
                    auth: Some(auth.clone()),
                    account_index: credential.account_index(),
                    market_id: Some(market_id),
                    market_type: None,
                    ask_filter: None,
                    between_timestamps: between_timestamps.clone(),
                    cursor: cursor.clone(),
                    limit: LIGHTER_REST_PAGE_SIZE,
                });

                let inactive = self.http_client.get_account_inactive_orders(&query).await.map_err(|e| {
                    anyhow::anyhow!(
                        "failed to fetch Lighter inactive orders for market_index={market_id}: {}",
                        scrub_auth(&format!("{e:#}")),
                    )
                })?;

                inactive_errors.extend(self.collect_inactive_order_page(
                    &inactive.orders,
                    credential,
                    ts_init,
                    cmd,
                    sweep,
                    market_id,
                ));

                let Some(next) = inactive.next_cursor.filter(|cursor| !cursor.is_empty()) else {
                    break;
                };

                anyhow::ensure!(
                    seen_cursors.insert(next.clone()),
                    "Lighter inactive-order reconciliation repeated cursor `{next}` for market_index={market_id}",
                );
                cursor = Some(next);
            }
        }

        if !inactive_errors.is_empty() {
            anyhow::bail!(inactive_errors.join("; "));
        }

        Ok(())
    }

    fn collect_inactive_order_page(
        &self,
        orders: &[LighterOrder],
        credential: &Credential,
        ts_init: UnixNanos,
        cmd: &GenerateOrderStatusReports,
        sweep: &mut OrderReportSweep,
        market_index: i64,
    ) -> Vec<String> {
        let mut inactive_errors = Vec::new();

        for order in orders {
            if self.exclude_binary_options && is_binary_option_order(order) {
                continue;
            }

            record_child_order_fills(&self.dispatch, &self.registry, credential, order);

            let owner = validate_order_report_owner(order, credential);
            if owner.is_ok() {
                sync_binary_option_rest_order_collateral(
                    order,
                    None,
                    &self.dispatch,
                    &self.registry,
                );
            }

            if parse_optional_order_timestamp(order.updated_at)
                .is_ok_and(|ts| outside_report_window(ts, cmd.start, cmd.end))
            {
                continue;
            }

            let report = match owner
                .and_then(|()| self.parse_sweep_order(order, ts_init, "inactive", market_index))
            {
                Ok(report) => report,
                Err(e) => {
                    log::warn!(target: LOG_TARGET, "Skipping Lighter inactive order: {e:#}");
                    inactive_errors.push(e.to_string());
                    continue;
                }
            };

            refresh_swept_terminal(&self.dispatch, order);
            sweep.markets.insert(order.market_index);
            sweep
                .orders
                .push((order.client_order_index, report, order.order_version));
        }

        inactive_errors
    }

    fn parse_sweep_order(
        &self,
        order: &LighterOrder,
        ts_init: UnixNanos,
        stream: &str,
        market_index: i64,
    ) -> anyhow::Result<OrderStatusReport> {
        parse_http_order_to_report(
            order,
            &self.registry,
            self.account_id,
            ts_init,
            &self.dispatch,
        )
        .with_context(|| {
            format!(
                "failed to parse Lighter {stream} order {} for market_index={market_index}",
                order.order_id,
            )
        })
    }

    pub(super) async fn collect_fill_reports(
        &self,
        cmd: &GenerateFillReports,
        instruments: &mut AHashMap<InstrumentId, InstrumentAny>,
        markets: &mut BTreeSet<i64>,
        scope: Option<&AHashSet<InstrumentId>>,
    ) -> anyhow::Result<FillSweep> {
        let Some(credential) = &self.credential else {
            log::warn!(target: LOG_TARGET, "Lighter generate_fill_reports: no credentials");
            return Ok(FillSweep {
                reports: Vec::new(),
                trade_metadata: AHashMap::new(),
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            });
        };

        let ws_client = self.binary_options_enabled.then_some(&self.ws_client);
        let bo_state = self
            .binary_options_enabled
            .then_some(&self.binary_option_state);
        collect_fill_reports(
            &self.http_client,
            ws_client,
            self.data_sender.as_ref(),
            bo_state,
            &self.registry,
            &self.dispatch,
            credential,
            self.account_id,
            self.clock,
            cmd,
            instruments,
            markets,
            None,
            scope,
            self.exclude_binary_options,
        )
        .await
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "order report lookup resolves optional binary option recovery before building lookup"
)]
pub(super) async fn resolve_order_report_lookup(
    http_client: &LighterHttpClient,
    registry: &Arc<MarketRegistry>,
    ws_client: Option<&LighterWebSocketClient>,
    data_sender: Option<&EventSender<DataEvent>>,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    dispatch: &WsDispatchState,
    instrument_id: Option<InstrumentId>,
    client_order_id: Option<&ClientOrderId>,
    venue_order_id: Option<&VenueOrderId>,
) -> anyhow::Result<OrderReportLookup> {
    if let Some(ws_client) = ws_client
        && let Some(instrument_id) = instrument_id
    {
        recover_binary_option_instrument_if_needed(
            http_client,
            registry,
            ws_client,
            data_sender,
            binary_option_state,
            instrument_id,
            None,
        )
        .await;
    }

    OrderReportLookup::new(
        registry,
        dispatch,
        instrument_id,
        client_order_id,
        venue_order_id,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "ordinary and child-scoped recovery share authenticated fill pagination"
)]
pub(super) async fn collect_fill_reports(
    http_client: &LighterHttpClient,
    ws_client: Option<&LighterWebSocketClient>,
    data_sender: Option<&EventSender<DataEvent>>,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    registry: &Arc<MarketRegistry>,
    dispatch: &WsDispatchState,
    credential: &Credential,
    account_id: AccountId,
    clock: &AtomicTime,
    cmd: &GenerateFillReports,
    instruments: &mut AHashMap<InstrumentId, InstrumentAny>,
    markets: &mut BTreeSet<i64>,
    order_index: Option<i64>,
    scope: Option<&AHashSet<InstrumentId>>,
    exclude_binary_options: bool,
) -> anyhow::Result<FillSweep> {
    if let Some(ws_client) = ws_client
        && let Some(instrument_id) = cmd.instrument_id
    {
        recover_binary_option_instrument_if_needed(
            http_client,
            registry,
            ws_client,
            data_sender,
            binary_option_state,
            instrument_id,
            Some(instruments),
        )
        .await;
    }

    let market_id = match cmd.instrument_id {
        Some(instrument_id) => Some(registry.market_index(&instrument_id).ok_or_else(|| {
            anyhow::anyhow!("no Lighter market_index for fill instrument {instrument_id}",)
        })?),
        None => None,
    };

    let auth = build_auth_token_for(credential)
        .context("failed to mint Lighter auth token for fill fetch")?;

    let ts_init = clock.get_time_ns();
    let mut reports = Vec::new();
    let mut trade_metadata = AHashMap::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = AHashSet::new();
    let mut attempted_bo_recovery = AHashSet::new();
    let mut pages = 0_usize;
    let mut oldest_served: Option<UnixNanos> = None;
    let mut covers_window = true;
    let scope = scope.filter(|ids| !ids.is_empty());

    loop {
        pages += 1;
        anyhow::ensure!(
            pages <= MAX_RECONCILIATION_PAGES,
            "Lighter fill reconciliation exceeded {MAX_RECONCILIATION_PAGES} pages",
        );

        let query = Zeroizing::new(LighterTradesQuery {
            auth: Some(auth.clone()),
            market_id,
            account_index: Some(credential.account_index()),
            order_index,
            sort_by: LighterTradeSortBy::Timestamp,
            sort_dir: Some(LighterSortDirection::Desc),
            cursor: cursor.clone(),
            // The venue's `from` parameter is not a timestamp lower bound
            // and can omit the newest trades when given an epoch value.
            limit: LIGHTER_REST_PAGE_SIZE,
            ..Default::default()
        });

        let response = match http_client.get_trades(&query).await {
            Ok(response) => response,
            Err(e) => {
                // `{e:#}` preserves the venue's status/body across the
                // outer context wrap; `scrub_auth` redacts any `auth=`
                // query value the HTTP layer's error included.
                log::warn!(
                    target: LOG_TARGET, "Lighter get_trades failed (market_id={:?}, account_index={}, cursor={:?}): {}",
                    query.market_id,
                    credential.account_index(),
                    cursor,
                    scrub_auth(&format!("{e:#}")),
                );
                return Err(anyhow::Error::new(e).context("failed to fetch Lighter fills"));
            }
        };

        if let Some(ws_client) = ws_client {
            recover_missing_bo_trade_markets(
                http_client,
                registry,
                ws_client,
                data_sender,
                binary_option_state,
                &response.trades,
                instruments,
                &mut attempted_bo_recovery,
                scope,
                cmd.start,
                cmd.end,
            )
            .await;
        }

        for trade in &response.trades {
            collect_fill_report_from_trade(
                trade,
                registry,
                dispatch,
                instruments,
                credential.account_index(),
                account_id,
                ts_init,
                scope,
                cmd.start,
                cmd.end,
                exclude_binary_options,
                &mut trade_metadata,
                markets,
                &mut reports,
                &mut covers_window,
            )?;
        }

        let page_oldest = response
            .trades
            .iter()
            .filter_map(|trade| u64::try_from(trade.timestamp).ok())
            .map(|timestamp_ms| UnixNanos::from(timestamp_ms.saturating_mul(1_000_000)))
            .min();

        if let Some(page_oldest) = page_oldest {
            oldest_served = Some(oldest_served.map_or(page_oldest, |ts| ts.min(page_oldest)));
        }

        let reached_start_boundary = cmd
            .start
            .is_some_and(|start| page_oldest.is_some_and(|oldest| oldest < start));

        if reached_start_boundary {
            break;
        }

        match response.next_cursor {
            Some(next) if !next.is_empty() => {
                anyhow::ensure!(
                    seen_cursors.insert(next.clone()),
                    "Lighter fill reconciliation repeated cursor `{next}`",
                );
                cursor = Some(next);
            }
            _ => {
                // The venue retains a bounded number of recent trades per account,
                // so an exhausted cursor ends the retained history rather than the
                // account's. Only a trade older than `start` proves the requested
                // window was served in full; an account-wide sweep that served
                // nothing has no history to retain.
                if let (Some(start), Some(oldest)) = (cmd.start, oldest_served) {
                    covers_window = false;

                    log::warn!(
                        target: LOG_TARGET, "Lighter fill reports do not cover {} to {}: trade pagination exhausted before the requested start; the venue `export` endpoint serves full history",
                        unix_nanos_to_iso8601(start),
                        unix_nanos_to_iso8601(oldest),
                    );
                }

                break;
            }
        }
    }

    Ok(FillSweep {
        reports,
        trade_metadata,
        covers_window,
        oldest_served,
        withheld_instruments: AHashSet::new(),
    })
}

fn cached_position_product(
    cache: &Cache,
    instrument_id: &InstrumentId,
) -> Option<(bool, bool, u8)> {
    if let Some(instrument) = cache.instrument(instrument_id) {
        return Some((
            matches!(instrument, InstrumentAny::CryptoPerpetual(_)),
            matches!(instrument, InstrumentAny::BinaryOption(_)),
            instrument.size_precision(),
        ));
    }

    LIGHTER_INSTRUMENT_CACHE
        .get(instrument_id)
        .map(|instrument| {
            (
                matches!(instrument.value(), InstrumentAny::CryptoPerpetual(_)),
                matches!(instrument.value(), InstrumentAny::BinaryOption(_)),
                instrument.value().size_precision(),
            )
        })
}

fn link_fill_client_order_ids(
    order_reports: &[OrderStatusReport],
    fill_reports: &mut [FillReport],
) {
    let mut client_orders = AHashMap::new();
    for report in order_reports {
        client_orders
            .entry(report.venue_order_id)
            .or_insert(report.client_order_id);
    }

    for fill_report in fill_reports {
        if let Some(client_order_id) = client_orders
            .get(&fill_report.venue_order_id)
            .copied()
            .flatten()
        {
            fill_report.client_order_id = Some(client_order_id);
        }
    }
}

pub(super) fn collect_bundled_startup_statuses(
    live: &AHashMap<TradeId, UnownedTrade>,
) -> AHashMap<(VenueOrderId, InstrumentId, Option<OrderSide>), &OrderStatusReport> {
    let mut bundled = AHashMap::<_, &OrderStatusReport>::new();

    for report in live
        .values()
        .filter_map(|trade| trade.paired_status.as_deref())
    {
        let key = (
            report.venue_order_id,
            report.instrument_id,
            report.order_side,
        );

        bundled
            .entry(key)
            .and_modify(|current| {
                if startup_status_revision(report) > startup_status_revision(current) {
                    *current = report;
                }
            })
            .or_insert(report);
    }

    bundled
}

pub(super) fn record_settlement_if_owned(
    dispatch: &WsDispatchState,
    trade: &LighterTrade,
    account_index: Option<i64>,
) -> bool {
    account_index
        .is_some_and(|index| trade.bid_account_id == index || trade.ask_account_id == index)
        && dispatch.record_binary_option_settlement_receipt(trade)
}

#[expect(
    clippy::too_many_arguments,
    reason = "per-trade fill processing updates pagination accumulators without extra structs"
)]
fn collect_fill_report_from_trade(
    trade: &LighterTrade,
    registry: &Arc<MarketRegistry>,
    dispatch: &WsDispatchState,
    instruments: &AHashMap<InstrumentId, InstrumentAny>,
    account_index: i64,
    account_id: AccountId,
    ts_init: UnixNanos,
    scope: Option<&AHashSet<InstrumentId>>,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
    exclude_binary_options: bool,
    trade_metadata: &mut AHashMap<TradeId, RestTradeMetadata>,
    markets: &mut BTreeSet<i64>,
    reports: &mut Vec<FillReport>,
    covers_window: &mut bool,
) -> anyhow::Result<()> {
    if exclude_binary_options
        && (is_binary_option_trade(trade) || is_binary_option_market(registry, trade.market_id))
    {
        return Ok(());
    }

    if scope.is_some_and(|ids| !scope_includes_market_id(registry, ids, trade.market_id)) {
        return Ok(());
    }

    let outside_window = parse_optional_millis_to_nanos(trade.timestamp)
        .ok()
        .flatten()
        .is_some_and(|ts| outside_report_window(ts, start, end));

    if is_binary_option_settlement_trade(registry, trade) {
        record_settlement_if_owned(dispatch, trade, Some(account_index));
        return Ok(());
    }

    // Skip an unrecoverable binary option book rather than aborting other markets,
    // while marking window coverage incomplete.
    if !outside_window
        && is_binary_option_trade(trade)
        && registry.instrument_id(trade.market_id).is_none()
    {
        log::warn!(
            target: LOG_TARGET, "Skipping Lighter fill {} for unrecoverable binary option market_id={}",
            trade.trade_id,
            trade.market_id,
        );
        *covers_window = false;
        return Ok(());
    }

    let Some(report) = collect_scoped_fill_report(
        trade,
        registry,
        dispatch,
        instruments,
        account_index,
        account_id,
        ts_init,
        outside_window,
    )?
    else {
        return Ok(());
    };

    let Entry::Vacant(metadata) = trade_metadata.entry(report.trade_id) else {
        log::debug!(
            target: LOG_TARGET, "Lighter duplicate trade {} ignored within HTTP fill pagination",
            report.trade_id,
        );
        return Ok(());
    };

    let user_is_bidder = trade.bid_account_id == account_index;
    metadata.insert(RestTradeMetadata {
        order_version: trade_order_version(trade, user_is_bidder),
        position_before: trade_position_before(trade, user_is_bidder),
    });

    markets.insert(trade.market_id);
    reports.push(report);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "observe child fills independently of the report window"
)]
pub(super) fn collect_scoped_fill_report(
    trade: &LighterTrade,
    registry: &MarketRegistry,
    dispatch: &WsDispatchState,
    instruments: &AHashMap<InstrumentId, InstrumentAny>,
    account_index: i64,
    account_id: AccountId,
    ts_init: UnixNanos,
    outside_window: bool,
) -> anyhow::Result<Option<FillReport>> {
    // Binary option settlement rows have zero order IDs and are not order fills.
    if is_binary_option_settlement_trade(registry, trade) {
        record_settlement_if_owned(dispatch, trade, Some(account_index));
        return Ok(None);
    }

    let instrument_id = registry.instrument_id(trade.market_id);

    let user_is_bidder = trade.bid_account_id == account_index;
    if let Some(instrument_id) = instrument_id
        && trade.size > Decimal::ZERO
        && (user_is_bidder || trade.ask_account_id == account_index)
        && let Ok(trade_id) = parse_lighter_trade_id(trade)
    {
        let client_order_index = if user_is_bidder {
            trade.bid_client_id
        } else {
            trade.ask_client_id
        };

        let venue_order_id = trade_venue_order_id(trade, user_is_bidder);
        dispatch.record_fill_order_version(
            client_order_index,
            venue_order_id,
            instrument_id,
            trade_order_version(trade, user_is_bidder),
        );
        dispatch.record_child_fill_evidence(
            client_order_index,
            venue_order_id,
            instrument_id,
            ObservedChildFill::Trade(trade_id),
        );
    }

    if outside_window {
        return Ok(None);
    }

    let instrument_id = instrument_id.with_context(|| {
        format!(
            "no Lighter instrument registered for fill market_index={}",
            trade.market_id
        )
    })?;

    let instrument = instruments
        .get(&instrument_id)
        .with_context(|| format!("Lighter fill instrument {instrument_id} missing from cache"))?;
    parse_ws_fill_report(trade, account_index, instrument, account_id, ts_init)
        .context("failed to parse Lighter fill report")
}

pub(super) fn trade_order_version(trade: &LighterTrade, user_is_bidder: bool) -> Option<u64> {
    if user_is_bidder {
        trade.bid_order_version
    } else {
        trade.ask_order_version
    }
}

pub(super) fn trade_position_before(trade: &LighterTrade, user_is_bidder: bool) -> Option<Decimal> {
    if user_is_bidder == trade.is_maker_ask {
        trade.taker_position_size_before
    } else {
        trade.maker_position_size_before
    }
}

pub(super) fn cached_position_reports(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    registry: &Arc<MarketRegistry>,
    cmd: &GeneratePositionStatusReports,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    now: UnixNanos,
) -> anyhow::Result<(Vec<PositionStatusReport>, bool, PositionSnapshotCoverage)> {
    // Lighter has no REST position source. The latest complete WebSocket
    // snapshot is authoritative per product, while a skipped or malformed row
    // keeps the retained cache available only as explicitly incomplete data.
    let (reports, coverage) = dispatch.snapshot_positions_with_coverage();
    filter_position_snapshot(
        core,
        dispatch,
        registry,
        cmd,
        reports,
        coverage,
        binary_option_state,
        now,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "position snapshot filtering combines dispatch coverage, pending orders, and BO payout state"
)]
fn filter_position_snapshot(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    registry: &Arc<MarketRegistry>,
    cmd: &GeneratePositionStatusReports,
    mut reports: Vec<PositionStatusReport>,
    mut coverage: PositionSnapshotCoverage,
    binary_option_state: Option<&BinaryOptionExecutionState>,
    now: UnixNanos,
) -> anyhow::Result<(Vec<PositionStatusReport>, bool, PositionSnapshotCoverage)> {
    let binary_options_enabled = binary_option_state.is_some();
    let pending = execution_instruments_pending(core, dispatch);
    reports.retain(|report| !pending.contains(&report.instrument_id));

    for id in &pending {
        if let Some(market_id) = registry.market_index(id) {
            coverage.mark_market_skipped(market_id, is_binary_option_instrument(*id));
        }
    }

    retain_valid_bo_position_reports(
        dispatch,
        registry,
        binary_option_state,
        &mut reports,
        &mut coverage,
    );

    if let Some(bo_state) = binary_option_state
        && let Some(target_id) = cmd.instrument_id
    {
        mark_missing_payout_cached_bo_positions_skipped(
            core,
            dispatch,
            registry,
            bo_state,
            target_id,
            &reports,
            &mut coverage,
            now,
        );
    }

    let complete = match cmd.instrument_id {
        Some(instrument_id) => {
            let is_bo = is_binary_option_instrument(instrument_id);
            anyhow::ensure!(
                !is_bo || binary_options_enabled,
                "Lighter binary option position reports require binary_options config for {instrument_id}",
            );

            let market_id = registry.market_index(&instrument_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "no Lighter market_index for position report instrument {instrument_id}",
                )
            })?;

            reports.retain(|report| report.instrument_id == instrument_id);
            !pending.contains(&instrument_id) && coverage.covers_market(market_id, is_bo)
        }
        None => {
            let relevant_pending = pending
                .iter()
                .any(|id| binary_options_enabled || !is_binary_option_instrument(*id));
            !relevant_pending && coverage.is_complete_unscoped(binary_options_enabled)
        }
    };

    Ok((reports, complete, coverage))
}

pub(super) fn execution_instruments_pending(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
) -> AHashSet<InstrumentId> {
    let events = dispatch.order_events.lock();
    execution_instruments_pending_with_events(core, dispatch, &events)
}

pub(super) fn execution_instruments_pending_with_events(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
) -> AHashSet<InstrumentId> {
    let cache = core.cache();
    let mut pending = AHashSet::new();
    dispatch.any_order_identity(|cloid, identity, retired| {
        if (identity.has_inferred_fills()
            && cache.order(cloid).map_or(!retired, |order| {
                !order.is_closed() || inferred_reconciliation_trade_ids(&order).is_err()
            }))
            || dispatch.has_pending_modify(cloid)
            || dispatch.terminals_pending.lock().contains_key(cloid)
            || events.get(cloid).is_some_and(|deferred| {
                !deferred.fills.is_empty()
                    || identity.child_fill_evidence_pending(deferred)
                    || deferred
                        .order
                        .as_ref()
                        .is_some_and(|order| order.status.is_terminal())
                    || deferred.recovery_epoch.is_some()
            })
            || identity.publication_pending(cache.order(cloid).as_deref())
        {
            pending.insert(identity.instrument_id);
        }

        false
    });

    for (cloid, deferred) in events {
        if dispatch.order_identity(cloid).is_none()
            && let Some(order) = cache.order(cloid)
            && order.parent_order_id().is_some()
            && !order.is_closed()
            && cached_child_evidence_pending(&order, deferred)
        {
            pending.insert(order.instrument_id());
        }
    }

    pending
}

fn dispatch_query_order_report(
    report: Option<(i64, OrderStatusReport)>,
    cmd: &QueryOrder,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let events = dispatch.order_events.lock();
    let cloid = &cmd.client_order_id;
    let identity = dispatch.order_identity(cloid);
    let pending_modify = dispatch.has_pending_modify(cloid);

    if dispatch.terminals_pending.lock().contains_key(cloid)
        || events.get(cloid).is_some_and(|deferred| {
            deferred
                .order
                .as_ref()
                .is_some_and(|order| order.status.is_terminal())
        })
        || identity.as_ref().is_some_and(|identity| {
            (!pending_modify && identity.child_fill_baseline().is_some())
                || dispatch.position_modify_pending(identity, Some(cloid))
                || position_deferred_fills_pending(identity, &events, dispatch)
                || dispatch.any_order_publication(|_, other| {
                    other.strategy_id == identity.strategy_id
                        && other.instrument_id == identity.instrument_id
                        && other.has_publication()
                })
        })
    {
        return;
    }

    match report {
        Some((index, report)) => {
            if pending_modify && !pending_modify_report_ready(cloid, index, &report, dispatch) {
                return;
            }

            if is_unowned_child_cancel(dispatch, index, &report)
                || is_unowned_plain_child_cancel(&report, || {
                    dispatch
                        .resolve_local_order_binding(index, report.venue_order_id)
                        .is_some()
                })
            {
                return;
            }

            if identity.is_some_and(|identity| !identity.report_fills_covered(&report, &[])) {
                return;
            }

            log::debug!(
                target: LOG_TARGET, "Lighter query_order returning report for {}",
                cmd.client_order_id
            );
            let report = dispatch.preserve_pending_order_status(report);
            dispatch.seed_accepted_from_report(&report);
            emitter.send_order_status_report(report);
        }
        None => {
            log::warn!(
                target: LOG_TARGET, "Lighter query_order: no order found for {}",
                cmd.client_order_id,
            );
        }
    }
}

pub(super) async fn collect_order_for_report(
    http: &LighterHttpClient,
    registry: &Arc<MarketRegistry>,
    dispatch: &WsDispatchState,
    credential: &Credential,
    lookup: &OrderReportLookup,
    child_context: Option<&AckedOrderProbeContext>,
) -> anyhow::Result<Option<LighterOrder>> {
    let order = collect_order(http, registry, credential, lookup).await?;
    if let Some(order) = &order {
        validate_order_report_owner(order, credential)?;
        record_child_order_fills(dispatch, registry, credential, order);

        if let Some(context) = child_context {
            recover_report_fills(order, context, false).await?;
        }
    }

    Ok(order)
}

fn validate_order_report_owner(
    order: &LighterOrder,
    credential: &Credential,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        order.owner_account_index == credential.account_index(),
        "Lighter order {} has a mismatched owner",
        order.order_id,
    );
    Ok(())
}

pub(super) fn finish_order_reports(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    sweep: OrderReportSweep,
    cmd: &GenerateOrderStatusReports,
    fills: Option<&[FillReport]>,
) -> anyhow::Result<Vec<OrderStatusReport>> {
    for market in sweep.markets {
        dispatch.note_active_market(market);
    }

    let mut withheld = AHashSet::new();
    let mut reports = Vec::with_capacity(sweep.orders.len());

    for (client_order_index, report, order_version) in sweep.orders {
        let pending_cloid = core
            .cache()
            .client_order_id(&report.venue_order_id)
            .copied()
            .or_else(|| {
                dispatch
                    .resolve_client_order_index_for_venue(client_order_index, report.venue_order_id)
            });

        let pending_shape = pending_cloid
            .as_ref()
            .is_some_and(|cloid| order_shape_pending(core, dispatch, cloid));

        if !pending_shape {
            restore_reconciled_order(
                core,
                dispatch,
                report.venue_order_id,
                client_order_index,
                report.order_status.is_closed(),
            );
        }

        dispatch.record_order_version(
            client_order_index,
            report.venue_order_id,
            report.instrument_id,
            order_version,
        );

        if pending_shape {
            withheld.insert(report.instrument_id);
            continue;
        }

        if let Some(reduced_qty) = sweep.reductions.get(&report.venue_order_id) {
            dispatch.record_order_reduction(
                client_order_index,
                report.venue_order_id,
                *reduced_qty,
            );
        }

        let report = dispatch.translate_order_cloid(report);
        if is_unowned_child_cancel(dispatch, client_order_index, &report)
            || is_unowned_plain_child_cancel(&report, || pending_cloid.is_some())
        {
            continue;
        }

        if report
            .client_order_id
            .as_ref()
            .is_some_and(|cloid| order_shape_pending(core, dispatch, cloid))
        {
            withheld.insert(report.instrument_id);
            continue;
        }

        let instrument_id = report.instrument_id;

        let Some(report) = prepare_collected_order_report(core, dispatch, report, fills) else {
            withheld.insert(instrument_id);
            continue;
        };

        dispatch.seed_accepted_from_report(&report);
        reports.push(report);
    }

    match sweep.error {
        Some(e) if sweep.partial => {
            return Err(incomplete_order_reports(reports, e.to_string(), withheld));
        }
        Some(e) => return Err(e),
        None if !withheld.is_empty() => {
            return Err(incomplete_order_reports(
                reports,
                "Lighter execution confirmation is pending".to_string(),
                withheld,
            ));
        }
        None => {}
    }

    LighterExecutionClient::log_report_receipt(
        reports.len(),
        "OrderStatusReport",
        cmd.log_receipt_level,
    );
    Ok(reports)
}

pub(super) fn is_unowned_child_cancel(
    dispatch: &WsDispatchState,
    client_order_index: i64,
    report: &OrderStatusReport,
) -> bool {
    report.cancel_reason.as_deref() == LighterOrderStatus::CanceledChild.as_cancel_reason()
        && is_zero_qty_child_cancel(report)
        && dispatch
            .resolve_client_order_index_for_venue(client_order_index, report.venue_order_id)
            .is_none()
}

pub(super) fn is_unowned_plain_child_cancel(
    report: &OrderStatusReport,
    is_owned: impl FnOnce() -> bool,
) -> bool {
    report.cancel_reason.is_none() && is_zero_qty_child_cancel(report) && !is_owned()
}

fn is_zero_qty_child_cancel(report: &OrderStatusReport) -> bool {
    report.order_status == OrderStatus::Canceled
        && report.parent_order_id.is_some()
        && report.quantity.is_zero()
        && report.filled_qty.is_zero()
}

pub(super) fn finish_fill_reports(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    markets: BTreeSet<i64>,
    result: anyhow::Result<FillSweep>,
) -> anyhow::Result<FillSweep> {
    for market in markets {
        dispatch.note_active_market(market);
    }

    Ok(filter_fill_reports(core, dispatch, result?))
}

pub(super) fn filter_fill_reports(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    mut sweep: FillSweep,
) -> FillSweep {
    let mut reports = Vec::with_capacity(sweep.reports.len());

    for mut report in sweep.reports {
        let order_version = sweep
            .trade_metadata
            .get(&report.trade_id)
            .and_then(|metadata| metadata.order_version);
        report.client_order_id = defer_reconciled_fill(core, dispatch, &report, order_version);

        if report.client_order_id.as_ref().is_some_and(|cloid| {
            order_shape_pending_for_report(core, dispatch, cloid, true)
                || (dispatch
                    .order_identity(cloid)
                    .is_some_and(|identity| identity.child_fill_baseline().is_some())
                    && core
                        .cache()
                        .order(cloid)
                        .is_none_or(|order| !order.is_closed()))
        }) {
            sweep.covers_window = false;
            sweep.withheld_instruments.insert(report.instrument_id);
            continue;
        }

        if dispatch
            .trade_source(report.trade_id)
            .as_ref()
            .is_some_and(TradeDedupSource::is_live)
        {
            log::debug!(
                target: LOG_TARGET, "Lighter trade {} ignored in HTTP fill reports after live delivery",
                report.trade_id
            );
            continue;
        }

        reports.push(report);
    }

    sweep.reports = reports;
    sweep
}

pub(super) fn defer_reconciled_fill(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: &FillReport,
    order_version: Option<u64>,
) -> Option<ClientOrderId> {
    let (cloid, identity) = resolve_fill_identity(core, dispatch, report)?;
    if let Some(identity) = identity {
        if order_version.is_some()
            && let Some(active) = dispatch.order_identities.get(&cloid)
        {
            active.record_order_version(report.venue_order_id, order_version);
        }

        defer_owned_reconciled_fill(core, dispatch, report, &identity, cloid);
    }

    Some(cloid)
}

fn defer_owned_reconciled_fill(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: &FillReport,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
) {
    if identity.has_inferred_fills() {
        return;
    }

    let mut events = dispatch.order_events.lock();
    let baseline = identity.child_fill_baseline();
    if baseline
        .as_ref()
        .is_some_and(|baseline| baseline.trade_ids.contains(&report.trade_id))
    {
        return;
    }

    if baseline.is_some() && identity.venue_order_id().is_none() {
        events
            .entry(cloid)
            .or_default()
            .record_child_recovery_fills(ObservedChildFill::Trade(report.trade_id));
        return;
    }

    let Some(mut fill) = child_fill_from_report(report, cloid, identity, core.trader_id) else {
        return;
    };

    if core
        .cache()
        .order(&cloid)
        .is_some_and(|order| order.is_duplicate_fill(&fill))
    {
        return;
    }

    if baseline.is_some()
        || dispatch.has_pending_modify(&cloid)
        || position_fills_pending(identity, &events, dispatch)
    {
        fill.reconciliation = true;
        let deferred = events.entry(cloid).or_default();
        if baseline.is_some() {
            deferred.record_child_recovery_fills(ObservedChildFill::Trade(fill.trade_id));
        }

        dispatch.defer_fill(deferred, fill);
    }
}

fn restore_cached_fill_identity(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: &FillReport,
) -> Option<(ClientOrderId, OrderIdentity)> {
    if report.account_id != core.account_id {
        return None;
    }

    let cached_order = {
        let cache = core.cache();
        cache
            .client_order_id(&report.venue_order_id)
            .and_then(|cloid| cache.order_owned(cloid))
            .filter(|order| {
                !order.strategy_id().is_external()
                    && order.instrument_id() == report.instrument_id
                    && order.account_id() == Some(report.account_id)
            })
    };

    if let Some(order) = cached_order {
        let cloid = order.client_order_id();
        if dispatch.order_identity(&cloid).is_none() {
            let index = report
                .client_order_id
                .and_then(|id| id.as_str().parse::<i64>().ok())
                .unwrap_or(0);
            dispatch.seed_order_restoration(order);
            dispatch.restore_cached_order(report.venue_order_id, index, report.instrument_id);
        }

        return dispatch
            .order_identity(&cloid)
            .filter(|identity| identity.instrument_id == report.instrument_id)
            .map(|identity| (cloid, identity));
    }

    None
}

fn resolve_fill_identity(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: &FillReport,
) -> Option<(ClientOrderId, Option<OrderIdentity>)> {
    if let Some((cloid, identity)) = restore_cached_fill_identity(core, dispatch, report) {
        return Some((cloid, Some(identity)));
    }

    let reported = report.client_order_id?;
    let owned_account = report.account_id == core.account_id;
    let active_identity = |cloid| {
        if !owned_account {
            return None;
        }

        dispatch
            .order_identities
            .get(&cloid)
            .filter(|identity| {
                !identity.strategy_id.is_external()
                    && identity.instrument_id == report.instrument_id
                    && identity.matches_venue_order_id(report.venue_order_id)
            })
            .map(|identity| identity.value().clone())
    };

    if let Some(identity) = active_identity(reported) {
        return Some((reported, Some(identity)));
    }

    let (cloid, venue_bound) = dispatch.resolve_fill_cloid(reported, report.venue_order_id);
    let identity = venue_bound.then_some(cloid).and_then(active_identity);
    Some((cloid, identity))
}

pub(super) fn ensure_order_report_ready(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: OrderStatusReport,
) -> anyhow::Result<OrderStatusReport> {
    prepare_collected_order_report(core, dispatch, report, None)
        .context("Lighter order report deferred until execution state is applied")
}

pub(super) fn ensure_order_absence_ready(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: Option<VenueOrderId>,
) -> anyhow::Result<()> {
    let cloid = venue_order_id
        .and_then(|id| core.cache().client_order_id(&id).copied())
        .or(client_order_id);
    anyhow::ensure!(
        cloid.is_none_or(|cloid| !order_shape_pending(core, dispatch, &cloid)),
        "Lighter order absence is unconfirmed while execution recovery is pending"
    );
    Ok(())
}

pub(super) fn prepare_collected_order_report(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    mut report: OrderStatusReport,
    fills: Option<&[FillReport]>,
) -> Option<OrderStatusReport> {
    let terminal = report.order_status.is_closed();
    if !terminal {
        report = dispatch.preserve_pending_order_status(report);
    }

    if !order_report_collectible(core, dispatch, &report, fills) {
        return None;
    }

    if terminal {
        report = dispatch.preserve_pending_order_status(report);
    }

    Some(report)
}

fn order_report_collectible(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: &OrderStatusReport,
    fills: Option<&[FillReport]>,
) -> bool {
    // Native targeted reconciliation fetches companion fills only for cancellations and expiries
    if fills.is_none()
        && matches!(
            report.order_status,
            OrderStatus::Canceled | OrderStatus::Expired
        )
    {
        order_report_shape_ready(core, dispatch, report)
    } else {
        order_report_ready(core, dispatch, report, fills.unwrap_or_default())
    }
}

pub(super) fn order_report_ready(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: &OrderStatusReport,
    fills: &[FillReport],
) -> bool {
    order_report_shape_ready(core, dispatch, report)
        && report
            .client_order_id
            .and_then(|cloid| dispatch.order_identity(&cloid))
            .is_none_or(|identity| identity.report_fills_covered(report, fills))
}

fn order_report_shape_ready(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    report: &OrderStatusReport,
) -> bool {
    let cached_child = if report.order_status.is_closed() && report.filled_qty.is_zero() {
        let cache = core.cache();
        cache
            .client_order_id(&report.venue_order_id)
            .copied()
            .filter(|cloid| {
                cache.order(cloid).is_some_and(|order| {
                    order.parent_order_id().is_some()
                        && order.instrument_id() == report.instrument_id
                        && order.account_id() == Some(report.account_id)
                })
            })
    } else {
        None
    };

    let Some(cloid) = cached_child.or(report.client_order_id) else {
        return true;
    };

    let pending = order_shape_pending(core, dispatch, &cloid);

    if let Some(identity) = dispatch.order_identity(&cloid)
        && identity.child_fill_baseline().is_some()
        && (core
            .cache()
            .order(&cloid)
            .is_none_or(|order| report.filled_qty != order.filled_qty())
            || child_report_conflicts_with_fills(&identity, report, || {
                dispatch
                    .order_events
                    .lock()
                    .get(&cloid)
                    .is_some_and(DeferredOrderEvents::child_recovery_has_fills)
            }))
    {
        return false;
    }

    if !pending {
        return true;
    }

    report.order_status == OrderStatus::PendingUpdate
        && core.cache().order(&cloid).is_some_and(|order| {
            order.quantity() == report.quantity
                && order.price() == report.price
                && order.trigger_price() == report.trigger_price
                && order.filled_qty() == report.filled_qty
        })
}

pub(super) fn child_report_conflicts_with_fills(
    identity: &OrderIdentity,
    report: &OrderStatusReport,
    deferred_has_fills: impl FnOnce() -> bool,
) -> bool {
    report.order_status.is_closed()
        && report.filled_qty.is_zero()
        && identity.child_fill_baseline().is_some()
        && (!identity.filled_qty().is_zero() || deferred_has_fills())
}

pub(super) fn order_shape_pending(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    cloid: &ClientOrderId,
) -> bool {
    order_shape_pending_for_report(core, dispatch, cloid, false)
}

fn order_shape_pending_for_report(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    cloid: &ClientOrderId,
    fill_report: bool,
) -> bool {
    let events = dispatch.order_events.lock();

    if dispatch.has_pending_modify(cloid) {
        return true;
    }

    let Some(identity) = dispatch.order_identity(cloid) else {
        return false;
    };

    if let Some(order) = core.cache().order(cloid) {
        identity.sync_fills(&order);
    }

    if identity.has_inferred_fills() {
        return true;
    }

    let terminal = dispatch
        .terminals_pending
        .lock()
        .get(cloid)
        .map(|terminal| {
            !fill_report
                || !terminal.requires_complete_fills()
                || terminal.order.status == LighterOrderStatus::Filled
        });

    if terminal == Some(true) {
        return true;
    }

    if position_fills_pending(&identity, &events, dispatch) {
        return true;
    }

    let cache = core.cache();

    if dispatch.any_order_publication(|id, other| {
        other.strategy_id == identity.strategy_id
            && other.instrument_id == identity.instrument_id
            && other.publication_pending(cache.order(id).as_deref())
    }) {
        return true;
    }

    let order = cache.order(cloid);
    let pending = identity.publication_pending(order.as_deref());
    if !pending && terminal.is_none() && order.as_ref().is_some_and(|order| order.is_closed()) {
        dispatch.retire_order_identity(cloid);
    }

    pending
}

pub(super) fn restore_reconciled_order(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    venue_order_id: VenueOrderId,
    client_order_index: i64,
    terminal: bool,
) {
    let cached_order = {
        let cache = core.cache();

        let Some(cloid) = cache.client_order_id(&venue_order_id).copied() else {
            return;
        };

        let Some(order) = cache.order_owned(&cloid) else {
            log::warn!(
                target: LOG_TARGET, "Ignoring reconciled Lighter order missing from cache: cloid={cloid}, venue_order_id={venue_order_id}",
            );
            return;
        };

        order
    };

    if cached_order.instrument_id().venue != core.venue
        || cached_order.account_id() != Some(core.account_id)
    {
        log::warn!(
            target: LOG_TARGET, "Ignoring reconciled Lighter order outside this client: cloid={}, venue_order_id={venue_order_id}",
            cached_order.client_order_id(),
        );
        return;
    }

    if order_shape_pending(core, dispatch, &cached_order.client_order_id()) {
        return;
    }

    let terminal =
        terminal && (cached_order.parent_order_id().is_none() || cached_order.is_closed());

    if let Err(e) = dispatch.restore_reconciled_order(
        &cached_order,
        client_order_index,
        venue_order_id,
        terminal,
    ) {
        log::warn!(
            target: LOG_TARGET, "Ignoring conflicting Lighter reconciliation identity: cloid={}, venue_order_id={venue_order_id}, client_order_index={}, error={e}",
            cached_order.client_order_id(),
            client_order_index,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::BTreeSet,
        rc::Rc,
        str::FromStr,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::{AHashMap, AHashSet};
    use axum::{Router, extract::Query, response::IntoResponse, routing::get};
    use nautilus_common::{
        cache::Cache,
        clients::ExecutionClient,
        messages::{
            ExecutionEvent, ExecutionReport,
            execution::{
                GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
                GeneratePositionStatusReports, QueryOrder,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{UUID4, UnixNanos, time::AtomicTime};
    use nautilus_model::{
        enums::{ContingencyType, OrderSide, OrderStatus, OrderType, PositionSide},
        events::{OrderCanceled, OrderEventAny, OrderSubmitted, OrderTriggered},
        identifiers::{ClientOrderId, InstrumentId, TradeId, VenueOrderId},
        orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
        reports::PositionStatusReport,
        types::{Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::{
        super::{
            fixtures::{
                ChildFillEvidence, TEST_ACCOUNT_INDEX_I64, TEST_MARKET_INDEX,
                TEST_SUBMISSION_NONCE, account_id, acked_probe_context, cache_accepted_order,
                cache_order, child_recovery_routes, child_report_replay, child_status_command,
                client_id, create_execution_client, create_execution_client_with_config,
                dispatcher_rig, dispatcher_test_order, dispatcher_test_trade, drain_events,
                enqueue_batch_tx, enqueue_modify, forced_probed_index, later_order,
                reconciliation_fill_report, reconciliation_raw_order, register_identity,
                register_test_instrument, serve_child_order, serve_child_reports,
                serve_order_history, strategy_id, test_config, test_credential, test_limit_order,
                test_native_group, test_order_factory, trader_id,
            },
            recovery::recover_child_order,
            stream::{dispatch_lighter_order, dispatch_lighter_trade, publish_unowned_fill},
        },
        FillSweep, OrderReportSweep, RestTradeMetadata, dispatch_query_order_report,
        fill_reports_for_mass_status, filter_fill_reports, finish_order_reports,
        format_between_timestamps, is_commission_error, restore_reconciled_order,
    };
    use crate::{
        common::enums::{
            LighterGroupingType, LighterOrderKind, LighterOrderStatus, LighterOrderTimeInForce,
            LighterProductType, LighterTriggerStatus,
        },
        config::LighterExecutionClientConfig,
        http::models::{LighterOrder, LighterOrders, LighterTrade},
        websocket::{
            dispatch::{
                DeferredOrderEvents, OrderIdentity, OrderReportLookup, WsDispatchState,
                collect_order_while_pending, parse_http_order_to_report,
            },
            parse::{LighterCommissionError, parse_lighter_trade_id, trade_venue_order_id},
        },
    };

    #[rstest]
    fn format_between_timestamps_uses_lighter_seconds_range() {
        let start = UnixNanos::from(1_700_000_000_123_456_789);
        let end = UnixNanos::from(1_700_003_600_987_654_321);
        let now = UnixNanos::from(1_700_007_200_000_000_000);

        assert_eq!(
            format_between_timestamps(Some(start), Some(end), now),
            Some("1700000000-1700003601".to_string()),
        );
        assert_eq!(
            format_between_timestamps(Some(start), None, now),
            Some("1700000000-1700007201".to_string()),
        );
        assert_eq!(
            format_between_timestamps(None, Some(end), now),
            Some("0-1700003601".to_string()),
        );
        assert_eq!(format_between_timestamps(None, None, now), None);
    }

    #[rstest]
    #[case::before_exact_start(1_795_830_982_314, 0)]
    #[case::after_exact_start(1_795_830_982_714, 1)]
    #[tokio::test]
    async fn bounded_mass_status_pairs_whole_second_order_with_subsecond_fill(
        #[case] fill_millis: i64,
        #[case] standalone_fills: usize,
    ) {
        static CLOCK: std::sync::LazyLock<AtomicTime> = std::sync::LazyLock::new(|| {
            AtomicTime::new(false, UnixNanos::from_millis(1_795_831_162_625))
        });
        let (mut client, cache, _) = create_execution_client();
        register_test_instrument(&client, &cache);
        client.clock = &CLOCK;
        client.dispatch.note_active_market(TEST_MARKET_INDEX);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);
        let rig = dispatcher_rig("BOUNDED-ORDER");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Filled);
        let mut trade = dispatcher_test_trade(&rig, true);
        order.created_at = 1_795_830_982;
        order.updated_at = order.created_at;
        order.remaining_base_amount = Decimal::ZERO;
        order.filled_base_amount = order.initial_base_amount;
        order.filled_quote_amount = order.filled_base_amount * order.price;
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        trade.timestamp = fill_millis;
        trade.size = order.filled_base_amount;
        trade.usd_amount = order.filled_quote_amount;
        let venue_order_id = VenueOrderId::new(&order.order_id);
        let server = serve_order_history(&mut client, order, vec![trade]).await;

        let mass = client.generate_mass_status(Some(3)).await.unwrap().unwrap();
        let precise_start = UnixNanos::from_millis(1_795_830_982_625);
        let orders = client
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                CLOCK.get_time_ns(),
                false,
                None,
                Some(precise_start),
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap();
        let fills = client
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
                CLOCK.get_time_ns(),
                None,
                Some(venue_order_id),
                Some(precise_start),
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap();
        server.abort();

        assert_eq!(
            mass.order_reports()
                .get(&venue_order_id)
                .map(|order| order.order_status),
            Some(OrderStatus::Filled)
        );
        assert_eq!(mass.fill_reports()[&venue_order_id].len(), 1);
        assert_eq!(
            mass.fill_reports()[&venue_order_id][0].ts_event,
            UnixNanos::from_millis(fill_millis as u64)
        );
        assert_eq!(
            mass.lookback_start(),
            Some(UnixNanos::from_seconds(1_795_830_982))
        );
        assert!(orders.is_empty());
        assert_eq!(fills.len(), standalone_fills);
    }

    #[rstest]
    fn mass_status_propagates_commission_error_and_downgrades_other_fill_errors() {
        let e = anyhow::Error::new(LighterCommissionError::new("invalid precision"))
            .context("failed to parse Lighter fill report");
        let withheld = AHashSet::from([InstrumentId::from("ETH-PERP.LIGHTER")]);

        let commission_error = fill_reports_for_mass_status(Err(e))
            .err()
            .expect("commission construction must fail mass status");
        let ordinary_error = fill_reports_for_mass_status(Err(anyhow::anyhow!("transport failed")))
            .expect("ordinary source errors make mass status incomplete");

        let complete = fill_reports_for_mass_status(Ok(FillSweep {
            reports: Vec::new(),
            trade_metadata: AHashMap::new(),
            covers_window: true,
            oldest_served: None,
            withheld_instruments: AHashSet::new(),
        }))
        .expect("complete fill sweep");

        let partial = fill_reports_for_mass_status(Ok(FillSweep {
            reports: Vec::new(),
            trade_metadata: AHashMap::new(),
            covers_window: false,
            oldest_served: None,
            withheld_instruments: withheld.clone(),
        }))
        .expect("partial fill sweep");

        assert!(is_commission_error(&commission_error));
        assert!(ordinary_error.reports.is_empty());
        assert!(!ordinary_error.covers_window);
        assert!(ordinary_error.withheld_instruments.is_empty());
        assert!(complete.reports.is_empty());
        assert!(complete.covers_window);
        assert!(complete.withheld_instruments.is_empty());
        assert!(partial.reports.is_empty());
        assert!(!partial.covers_window);
        assert_eq!(partial.withheld_instruments, withheld);
    }

    #[rstest]
    #[case::deferred(true, false, false, true)]
    #[case::absent(false, false, false, false)]
    #[case::absent_during_publication(false, false, false, true)]
    #[case::account_orders_failure(true, true, false, true)]
    #[case::ambiguous_account_orders(true, false, true, true)]
    #[tokio::test]
    async fn single_order_lookup_distinguishes_deferred_report_from_absence(
        #[case] present: bool,
        #[case] account_orders_fails: bool,
        #[case] duplicate: bool,
        #[case] publication_pending: bool,
        #[values(false, true)] worker: bool,
    ) {
        let rig = dispatcher_rig("DEFERRED-PROBE");
        register_identity(&rig);
        let order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let venue_order_id = VenueOrderId::from(order.order_id.as_str());

        if !duplicate {
            rig.dispatch.observe_create_submission(
                &rig.cloid,
                order.client_order_index,
                TEST_SUBMISSION_NONCE,
                venue_order_id,
            );
        }

        if publication_pending {
            let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
            rig.dispatch
                .publish_update(rig.cloid, &identity, UUID4::new());
        }

        let response = LighterOrders {
            code: 200,
            message: None,
            next_cursor: None,
            orders: if duplicate {
                vec![order.clone(), order]
            } else if present {
                vec![order]
            } else {
                Vec::new()
            },
        };

        let body = serde_json::to_string(&response).unwrap();
        let account_orders_calls = Arc::new(AtomicUsize::new(0));
        let active_calls = Arc::new(AtomicUsize::new(0));
        let inactive_calls = Arc::new(AtomicUsize::new(0));

        let app = Router::new()
            .route(
                "/api/v1/accountOrders",
                get({
                    let body = body.clone();
                    let calls = Arc::clone(&account_orders_calls);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let body = body.clone();

                        async move {
                            if account_orders_fails {
                                (axum::http::StatusCode::SERVICE_UNAVAILABLE, body).into_response()
                            } else {
                                (axum::http::StatusCode::OK, body).into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get({
                    let body = body.clone();
                    let calls = Arc::clone(&active_calls);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let body = body.clone();
                        async move { body }
                    }
                }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get({
                    let calls = Arc::clone(&inactive_calls);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);

                        async move {
                            axum::Json(LighterOrders {
                                code: 200,
                                message: None,
                                next_cursor: None,
                                orders: Vec::new(),
                            })
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let config = LighterExecutionClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            ..test_config()
        };

        let (mut client, _cache, mut rx) = create_execution_client_with_config(config);
        client.registry = rig.registry;
        client.dispatch = rig.dispatch;

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from(1),
            Some(rig.instrument_id),
            Some(rig.cloid),
            if duplicate {
                None
            } else {
                Some(venue_order_id)
            },
            None,
            None,
            None,
        );

        let result = if worker {
            let task = client.generate_order_status_report_task(&command).unwrap();
            task.collection.await;
            (task.finish)()
        } else {
            client.generate_order_status_report(&command).await
        };

        server.abort();
        let _ = server.await;

        assert_eq!(
            account_orders_calls.load(Ordering::SeqCst),
            if account_orders_fails { 4 } else { 1 }
        );
        assert_eq!(
            active_calls.load(Ordering::SeqCst),
            usize::from(!present || account_orders_fails)
        );
        assert_eq!(inactive_calls.load(Ordering::SeqCst), usize::from(!present));

        if duplicate {
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("ambiguous Lighter account-order lookup"),
                "unexpected error: {error:#}"
            );
        } else if publication_pending {
            let expected = if present {
                "Lighter order report deferred until execution state is applied"
            } else {
                "Lighter order absence is unconfirmed while execution recovery is pending"
            };

            assert_eq!(result.unwrap_err().to_string(), expected);
        } else {
            assert_eq!(result.unwrap(), None);
        }

        assert_eq!(
            client
                .dispatch
                .order_identity(&rig.cloid)
                .unwrap()
                .has_publication(),
            publication_pending
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::other_market(LighterOrderStatus::Open, 999, false, false, false, 0)]
    #[case::terminal(
        LighterOrderStatus::Canceled,
        TEST_MARKET_INDEX,
        false,
        false,
        false,
        0
    )]
    #[case::pending_flip(LighterOrderStatus::Open, TEST_MARKET_INDEX, true, false, false, 0)]
    #[case::direct_open(LighterOrderStatus::Open, TEST_MARKET_INDEX, false, true, false, 0)]
    #[case::known_terminal(LighterOrderStatus::Canceled, TEST_MARKET_INDEX, false, true, true, 0)]
    #[case::known_other_market(LighterOrderStatus::Open, 999, false, false, true, 1)]
    #[tokio::test]
    async fn client_order_lookup_filters_market_status_and_pending(
        #[case] status: LighterOrderStatus,
        #[case] market_index: i64,
        #[case] stop_pending_after_response: bool,
        #[case] expect_present: bool,
        #[case] known_venue: bool,
        #[case] expected_inactive_calls: usize,
    ) {
        let rig = dispatcher_rig("FILTERED-PROBE");
        register_identity(&rig);
        let mut order = dispatcher_test_order(&rig, status);
        order.market_index = market_index;
        let venue_order_id = known_venue.then(|| VenueOrderId::from(order.order_id.as_str()));
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        rig.dispatch
            .publish_update(rig.cloid, &identity, UUID4::new());

        let account_orders_body = serde_json::to_string(&LighterOrders {
            code: 200,
            message: None,
            next_cursor: None,
            orders: vec![order],
        })
        .unwrap();

        let empty_body = serde_json::to_string(&LighterOrders {
            code: 200,
            message: None,
            next_cursor: None,
            orders: Vec::new(),
        })
        .unwrap();

        let account_orders_calls = Arc::new(AtomicUsize::new(0));
        let active_calls = Arc::new(AtomicUsize::new(0));
        let inactive_calls = Arc::new(AtomicUsize::new(0));
        let pending = Arc::new(AtomicBool::new(true));

        let app = Router::new()
            .route(
                "/api/v1/accountOrders",
                get({
                    let body = account_orders_body.clone();
                    let calls = Arc::clone(&account_orders_calls);
                    let pending = Arc::clone(&pending);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let body = body.clone();
                        let pending = Arc::clone(&pending);

                        async move {
                            if stop_pending_after_response {
                                pending.store(false, Ordering::Release);
                            }

                            body
                        }
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get({
                    let body = empty_body.clone();
                    let calls = Arc::clone(&active_calls);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let body = body.clone();
                        async move { body }
                    }
                }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get({
                    let calls = Arc::clone(&inactive_calls);
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let body = empty_body.clone();
                        async move { body }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let config = LighterExecutionClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            ..test_config()
        };

        let (mut client, _cache, _rx) = create_execution_client_with_config(config);
        client.registry = rig.registry;
        client.dispatch = rig.dispatch;
        let credential = test_credential();
        let lookup = OrderReportLookup::new(
            &client.registry,
            &client.dispatch,
            Some(rig.instrument_id),
            Some(&rig.cloid),
            venue_order_id.as_ref(),
        )
        .unwrap();
        let result = collect_order_while_pending(
            &client.http_client,
            &client.registry,
            &credential,
            &lookup,
            || pending.load(Ordering::Acquire),
        )
        .await;
        server.abort();
        let _ = server.await;

        assert_eq!(account_orders_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            active_calls.load(Ordering::SeqCst),
            usize::from(!expect_present && !stop_pending_after_response)
        );
        assert_eq!(
            inactive_calls.load(Ordering::SeqCst),
            expected_inactive_calls
        );

        if expect_present {
            assert!(result.unwrap().is_some());
        } else {
            assert_eq!(result.unwrap(), None);
        }
    }

    #[rstest]
    fn native_group_reports_keep_client_links_and_held_quantities() {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        let plan = client.prepare_create_group_plan(&orders, None).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let signed = context.sign_create_group(&plan).unwrap();
        enqueue_batch_tx(&context, &signed);

        let venues = [
            VenueOrderId::from("281477001"),
            VenueOrderId::from("281477002"),
            VenueOrderId::from("281477003"),
        ];

        let indices: Vec<_> = signed
            .pending
            .kind
            .creates()
            .map(|(_, index)| index)
            .collect();

        for (index, order) in orders.iter().enumerate() {
            assert!(client.dispatch.observe_create_submission(
                &order.client_order_id(),
                indices[index],
                signed.pending.nonce,
                venues[index]
            ));
        }

        let mut parent = reconciliation_raw_order(indices[0], venues[0], LighterOrderStatus::Open);
        parent.to_trigger_order_id_0 = venues[1].to_string();
        parent.to_trigger_order_id_1 = venues[2].to_string();
        let parent_report = parse_http_order_to_report(
            &parent,
            &client.registry,
            account_id(),
            UnixNanos::from(7),
            &client.dispatch,
        )
        .unwrap();
        let parent_report = client.dispatch.translate_order_cloid(parent_report);
        let mut child =
            reconciliation_raw_order(indices[1], venues[1], LighterOrderStatus::Pending);
        child.order_type = LighterOrderKind::StopLossLimit;
        child.parent_order_id = venues[0].to_string();
        child.to_cancel_order_id_0 = venues[2].to_string();
        child.initial_base_amount = Decimal::ZERO;
        child.filled_base_amount = Decimal::ZERO;
        child.trigger_price = Decimal::from(2200);
        let child_report = parse_http_order_to_report(
            &child,
            &client.registry,
            account_id(),
            UnixNanos::from(8),
            &client.dispatch,
        )
        .unwrap();
        let child_report = client.dispatch.translate_order_cloid(child_report);
        client
            .dispatch
            .retire_order_identity(&orders[0].client_order_id());
        child.parent_order_id = "0".to_string();
        child.to_cancel_order_id_0 = "0".to_string();
        child.status = LighterOrderStatus::Open;
        child.trigger_status = LighterTriggerStatus::Na;
        child.trigger_price = Decimal::ZERO;
        child.initial_base_amount = Decimal::from_str("0.0400").unwrap();
        child.remaining_base_amount = child.initial_base_amount;
        let activated = parse_http_order_to_report(
            &child,
            &client.registry,
            account_id(),
            UnixNanos::from(9),
            &client.dispatch,
        )
        .unwrap();
        let activated = client.dispatch.translate_order_cloid(activated);
        assert_eq!(
            parent_report.client_order_id,
            Some(orders[0].client_order_id())
        );
        assert_eq!(parent_report.contingency_type, Some(ContingencyType::Oto));
        assert_eq!(
            parent_report.linked_order_ids,
            Some(vec![
                orders[1].client_order_id(),
                orders[2].client_order_id()
            ])
        );
        assert_eq!(parent_report.parent_order_id, None);
        assert_eq!(
            child_report.client_order_id,
            Some(orders[1].client_order_id())
        );
        assert_eq!(child_report.contingency_type, Some(ContingencyType::Oco));
        assert_eq!(
            child_report.linked_order_ids,
            Some(vec![orders[2].client_order_id()])
        );
        assert_eq!(
            child_report.parent_order_id,
            Some(orders[0].client_order_id())
        );
        assert_eq!(child_report.quantity, Quantity::from("0.1000"));
        assert_eq!(activated.order_type, OrderType::StopLimit);
        assert_eq!(activated.order_status, OrderStatus::Triggered);
        assert_eq!(activated.trigger_price, Some(Price::from("2200.00")));
        assert_eq!(activated.quantity, Quantity::from("0.0400"));
        assert_eq!(activated.parent_order_id, Some(orders[0].client_order_id()));
        assert_eq!(
            activated.linked_order_ids,
            Some(vec![orders[2].client_order_id()])
        );
    }

    #[rstest]
    #[case::unactivated(LighterOrderStatus::CanceledChild, "0.0000", "0.0000", true, true)]
    #[case::activated(LighterOrderStatus::CanceledChild, "0.0400", "0.0000", true, false)]
    #[case::filled(LighterOrderStatus::CanceledChild, "0.0000", "0.0200", true, false)]
    #[case::no_parent(LighterOrderStatus::CanceledChild, "0.0000", "0.0000", false, false)]
    #[case::other_cancel(LighterOrderStatus::CanceledOco, "0.0000", "0.0000", true, false)]
    #[case::plain_activated(LighterOrderStatus::Canceled, "0.0400", "0.0000", true, false)]
    #[case::plain_filled(LighterOrderStatus::Canceled, "0.0000", "0.0200", true, false)]
    #[case::plain_parentless(LighterOrderStatus::Canceled, "0.0000", "0.0000", false, false)]
    fn unowned_child_cancel_filters_only_unactivated_children(
        #[case] status: LighterOrderStatus,
        #[case] initial: &str,
        #[case] filled: &str,
        #[case] has_parent: bool,
        #[case] filtered: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        register_test_instrument(&client, &cache);
        let mut raw = reconciliation_raw_order(42, VenueOrderId::from("281477004"), status);
        raw.order_type = LighterOrderKind::StopLossLimit;
        raw.initial_base_amount = Decimal::from_str(initial).unwrap();
        raw.remaining_base_amount = Decimal::ZERO;
        raw.filled_base_amount = Decimal::from_str(filled).unwrap();
        raw.parent_order_id = if has_parent { "281477001" } else { "0" }.to_string();
        raw.to_cancel_order_id_0 = "281477005".to_string();
        let report = parse_http_order_to_report(
            &raw,
            &client.registry,
            account_id(),
            UnixNanos::from(2),
            &client.dispatch,
        )
        .unwrap();

        let cmd = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from(3),
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reports = finish_order_reports(
            &client.core,
            &client.dispatch,
            OrderReportSweep {
                orders: vec![(raw.client_order_index, report, raw.order_version)],
                ..Default::default()
            },
            &cmd,
            Some(&[]),
        )
        .unwrap();

        dispatch_lighter_order(
            &raw,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(4),
        );
        let mut events = drain_events(&mut rx);

        if !raw.filled_base_amount.is_zero() {
            assert!(events.is_empty());

            let fill = reconciliation_fill_report(
                client.registry.instrument_id(raw.market_index).unwrap(),
                raw.client_order_index,
                VenueOrderId::new(&raw.order_id),
                "CHILD-NATIVE-FILL",
            );
            let mut fill = fill;
            fill.last_qty = Quantity::from_decimal(raw.filled_base_amount).unwrap();
            publish_unowned_fill(&fill, None, &client.dispatch, &client.emitter).unwrap();
            events = drain_events(&mut rx);

            let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(order, fills))] =
                events.as_slice()
            else {
                panic!("expected the canceled child with its native trade");
            };

            assert_eq!(order.order_status, OrderStatus::Canceled);
            assert_eq!(fills, &[fill]);
        }

        assert_eq!(reports.len(), usize::from(!filtered));
        assert_eq!(events.len(), usize::from(!filtered));

        if !filtered {
            let report = &reports[0];
            assert_eq!(
                report.quantity.as_decimal(),
                Decimal::from_str(initial).unwrap()
            );
            assert_eq!(
                report.filled_qty.as_decimal(),
                Decimal::from_str(filled).unwrap()
            );
            assert_eq!(report.order_status, OrderStatus::Canceled);
            assert_eq!(report.cancel_reason.as_deref(), status.as_cancel_reason());
            assert_eq!(
                report.parent_order_id,
                has_parent.then(|| ClientOrderId::from("281477001"))
            );
            assert_eq!(
                report.linked_order_ids,
                Some(vec![ClientOrderId::from("281477005")])
            );
        }
    }

    #[rstest]
    #[case::plain(LighterOrderStatus::Canceled, Some(OrderStatus::Canceled), None)]
    #[case::child(LighterOrderStatus::CanceledChild, None, None)]
    #[case::oco(
        LighterOrderStatus::CanceledOco,
        Some(OrderStatus::Canceled),
        Some(OrderStatus::Canceled)
    )]
    #[case::post_only(
        LighterOrderStatus::CanceledPostOnly,
        Some(OrderStatus::Rejected),
        Some(OrderStatus::Rejected)
    )]
    #[case::expiry(
        LighterOrderStatus::CanceledExpired,
        Some(OrderStatus::Expired),
        Some(OrderStatus::Expired)
    )]
    #[tokio::test]
    async fn unowned_zero_qty_child_cancel_report_paths(
        #[case] status: LighterOrderStatus,
        #[case] returned_status: Option<OrderStatus>,
        #[case] emitted_status: Option<OrderStatus>,
        #[values(LighterOrderKind::StopLoss, LighterOrderKind::TakeProfit)] kind: LighterOrderKind,
    ) {
        let (mut client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let venue = VenueOrderId::from("281477004");
        let cloid = ClientOrderId::new(venue.as_str());
        let index = client.dispatch.derive_client_order_index(&cloid);
        let mut raw = reconciliation_raw_order(index, venue, status);
        raw.order_type = kind;
        raw.time_in_force = LighterOrderTimeInForce::ImmediateOrCancel;
        raw.trigger_status = LighterTriggerStatus::ParentOrder;
        raw.trigger_price = Decimal::from(2200);
        raw.reduce_only = true;
        raw.initial_base_amount = Decimal::ZERO;
        raw.remaining_base_amount = Decimal::ZERO;
        raw.base_size = 0;
        raw.parent_order_index = 281_477_001;
        raw.parent_order_id = "281477001".to_string();
        raw.to_cancel_order_id_0 = "281477005".to_string();

        let response = raw.clone();
        let app = Router::new().route(
            "/api/v1/accountOrders",
            get(move || {
                let response = response.clone();
                async move { axum::Json(serde_json::json!({"code":200,"orders":[response]})) }
            }),
        );

        let server = serve_child_reports(&mut client, app).await;

        let report_cmd = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from(2),
            Some(instrument_id),
            Some(cloid),
            Some(venue),
            None,
            None,
            None,
        );

        let query_cmd = QueryOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cloid,
            Some(venue),
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
            None,
        );

        let direct_report = client
            .generate_order_status_report(&report_cmd)
            .await
            .unwrap();
        let task = client
            .generate_order_status_report_task(&report_cmd)
            .unwrap();
        task.collection.await;
        let task_report = (task.finish)().unwrap();
        let child_context = client.child_probe_context();
        client
            .order_report_client()
            .query_order(&query_cmd, &client.emitter, child_context.as_ref())
            .await
            .unwrap();
        let query_events = drain_events(&mut rx);

        let mut dispatch_frame = |order: &LighterOrder, ts_init| {
            dispatch_lighter_order(
                order,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                ts_init,
            );
            drain_events(&mut rx)
        };

        let ws_events = dispatch_frame(&raw, UnixNanos::from(4));
        server.abort();

        let event_report = |events: Vec<ExecutionEvent>| match events.as_slice() {
            [] => None,
            [ExecutionEvent::Report(ExecutionReport::Order(report))] => Some((**report).clone()),
            _ => panic!("expected at most one order report: {events:?}"),
        };

        for (path, report, expected_status) in [
            ("direct", direct_report, returned_status),
            ("task", task_report, returned_status),
            ("query", event_report(query_events), emitted_status),
            ("websocket", event_report(ws_events), emitted_status),
        ] {
            assert_eq!(
                report.as_ref().map(|report| report.order_status),
                expected_status,
                "{path}"
            );

            if let Some(report) = report {
                assert_eq!(report.client_order_id, Some(cloid));
                assert_eq!(report.venue_order_id, venue);
                assert_eq!(report.cancel_reason.as_deref(), status.as_cancel_reason());
                assert_eq!(report.quantity, Quantity::zero(4));
                assert_eq!(report.filled_qty, Quantity::zero(4));
                assert_eq!(
                    report.parent_order_id,
                    Some(ClientOrderId::from("281477001"))
                );
            }
        }

        if status == LighterOrderStatus::Canceled {
            let mut pending = raw.clone();
            pending.status = LighterOrderStatus::Pending;
            let events = dispatch_frame(&pending, UnixNanos::from(5));
            let report = event_report(events).unwrap();
            assert_eq!(report.order_status, OrderStatus::Accepted);
            assert_eq!(report.quantity, Quantity::zero(4));
            assert_eq!(client.dispatch.lookup_venue_order_id(&cloid), Some(venue));

            let events = dispatch_frame(&raw, UnixNanos::from(6));
            assert!(events.is_empty(), "unexpected terminal report: {events:?}");
            assert_eq!(client.dispatch.lookup_venue_order_id(&cloid), None);
        }
    }

    #[rstest]
    #[case::normal_index(Some(42))]
    #[case::zero_index(Some(0))]
    #[case::dispatch_only(None)]
    fn unowned_child_cancel_preserves_known_children(
        #[case] cache_index: Option<i64>,
        #[values(LighterOrderStatus::CanceledChild, LighterOrderStatus::Canceled)]
        status: LighterOrderStatus,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        let mut child = orders[1].clone();
        let child_id = child.client_order_id();
        let venue = VenueOrderId::from("281477004");
        let index = if let Some(index) = cache_index {
            cache_accepted_order(&cache, child.clone(), venue, Some(client_id()));
            index
        } else {
            cache_order(&cache, child.clone());

            // Keep the translated quantity at zero so the report reaches the ownership filter
            child.set_quantity(Quantity::zero(4));
            let index = client.dispatch.register_create_identity(&child).unwrap();
            let identity = client.dispatch.order_identity(&child_id).unwrap();
            assert!(identity.bind_confirmed_venue_order_id(venue));
            assert_eq!(cache.borrow().client_order_id(&venue), None);
            index
        };

        let mut raw = reconciliation_raw_order(index, venue, status);
        raw.order_type = LighterOrderKind::StopLossLimit;
        raw.initial_base_amount = Decimal::ZERO;
        raw.remaining_base_amount = Decimal::ZERO;
        raw.parent_order_id = "281477001".to_string();
        raw.to_cancel_order_id_0 = "281477005".to_string();
        let report = parse_http_order_to_report(
            &raw,
            &client.registry,
            account_id(),
            UnixNanos::from(2),
            &client.dispatch,
        )
        .unwrap();

        let mut swept_orders = Vec::new();

        if cache_index.is_none() {
            let mut echoed_index = report.clone();
            echoed_index.venue_order_id = VenueOrderId::from("281477006");
            echoed_index.report_id = UUID4::new();
            swept_orders.push((index, echoed_index, None));
        }

        swept_orders.push((index, report, None));

        let cmd = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from(3),
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reports = finish_order_reports(
            &client.core,
            &client.dispatch,
            OrderReportSweep {
                orders: swept_orders,
                ..Default::default()
            },
            &cmd,
            Some(&[]),
        )
        .unwrap();

        let [report] = reports.as_slice() else {
            panic!("expected one owned child cancellation: {reports:?}");
        };

        assert_eq!(report.venue_order_id, venue);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        let expected_reason = (status == LighterOrderStatus::CanceledChild).then_some("child");
        assert_eq!(report.cancel_reason.as_deref(), expected_reason);
        assert_eq!(report.filled_qty, Quantity::zero(4));
        assert_eq!(
            client
                .dispatch
                .resolve_client_order_index_for_venue(index, venue),
            Some(child_id),
        );

        if index != 0 {
            let expected_qty = cache_index.map_or(Quantity::zero(4), |_| child.quantity());
            assert_eq!(report.quantity, expected_qty);
            assert_eq!(report.client_order_id, Some(child_id));
            assert_eq!(report.parent_order_id, Some(orders[0].client_order_id()));
            assert_eq!(
                report.linked_order_ids,
                Some(vec![orders[2].client_order_id()])
            );
        }

        if cache_index.is_none() {
            client.dispatch.retire_order_identity(&child_id);

            let query = QueryOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument,
                ClientOrderId::new(venue.as_str()),
                Some(venue),
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
                None,
            );

            let queried = Some((index, report.clone()));
            dispatch_query_order_report(queried, &query, &client.dispatch, &client.emitter);
            dispatch_lighter_order(
                &raw,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(2),
            );
            let events = drain_events(&mut rx);

            let [
                ExecutionEvent::Report(ExecutionReport::Order(query_report)),
                ExecutionEvent::Report(ExecutionReport::Order(ws_report)),
            ] = events.as_slice()
            else {
                panic!("expected query and WebSocket cancellation reports: {events:?}");
            };

            let mut expected = report.clone();
            expected.report_id = ws_report.report_id;
            assert_eq!(query_report.as_ref(), report);
            assert_eq!(ws_report.as_ref(), &expected);
        }
    }

    #[rstest]
    fn reconciliation_restores_active_collision_probed_identity() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-RECON-ACTIVE");
        let cloid = order.client_order_id();
        let venue_order_id = VenueOrderId::from("281476929510110");
        cache_accepted_order(&cache, order, venue_order_id, None);
        let (base_index, client_order_index) = forced_probed_index(cloid);
        let raw =
            reconciliation_raw_order(client_order_index, venue_order_id, LighterOrderStatus::Open);

        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(raw.order_id.as_str()),
            raw.client_order_index,
            false,
        );
        let report = parse_http_order_to_report(
            &raw,
            &client.registry,
            account_id(),
            UnixNanos::from(1),
            &client.dispatch,
        )
        .unwrap();
        let translated = client.dispatch.translate_order_cloid(report);
        let replacement = ClientOrderId::from("O-RECON-ACTIVE-REPLACEMENT");
        let replacement_index = client
            .dispatch
            .register_cloid(client_order_index, replacement)
            .unwrap();
        let wrong_venue_order_id = VenueOrderId::from("281476929510111");
        let wrong_raw = reconciliation_raw_order(
            client_order_index,
            wrong_venue_order_id,
            LighterOrderStatus::Open,
        );
        let wrong_report = parse_http_order_to_report(
            &wrong_raw,
            &client.registry,
            account_id(),
            UnixNanos::from(2),
            &client.dispatch,
        )
        .unwrap();
        let wrong_translated = client.dispatch.translate_order_cloid(wrong_report);

        assert_ne!(client_order_index, base_index);
        assert_eq!(
            client.dispatch.client_order_index(&cloid),
            Some(client_order_index),
        );
        assert_eq!(
            client
                .dispatch
                .resolve_client_order_index(client_order_index),
            Some(cloid),
        );
        assert_eq!(
            client.dispatch.lookup_venue_order_id(&cloid),
            Some(venue_order_id),
        );
        assert!(client.dispatch.order_identities.contains_key(&cloid));
        assert!(client.dispatch.accepted_was_emitted(&cloid));
        assert_eq!(translated.client_order_id, Some(cloid));
        assert_eq!(translated.venue_order_id, venue_order_id);
        assert_ne!(replacement_index, client_order_index);
        assert_eq!(
            client
                .dispatch
                .resolve_client_order_index(replacement_index),
            Some(replacement),
        );
        assert_eq!(
            wrong_translated.client_order_id,
            Some(ClientOrderId::new(wrong_venue_order_id.as_str())),
        );
        assert_eq!(wrong_translated.venue_order_id, wrong_venue_order_id);
    }

    #[rstest]
    fn reconciliation_retires_stale_active_cache_from_terminal_report() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-RECON-FILLED");
        let cloid = order.client_order_id();
        let venue_order_id = VenueOrderId::from("281476929510119");
        cache_accepted_order(&cache, order, venue_order_id, None);
        let (_, client_order_index) = forced_probed_index(cloid);
        let raw = reconciliation_raw_order(
            client_order_index,
            venue_order_id,
            LighterOrderStatus::Filled,
        );

        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(raw.order_id.as_str()),
            raw.client_order_index,
            true,
        );
        let fill = client
            .dispatch
            .translate_fill_cloid(reconciliation_fill_report(
                instrument_id,
                client_order_index,
                venue_order_id,
                "19209006919",
            ));

        assert!(!client.dispatch.cloid_map.contains_key(&client_order_index));
        assert!(!client.dispatch.order_identities.contains_key(&cloid));
        assert_eq!(
            client.dispatch.client_order_index(&cloid),
            Some(client_order_index),
        );
        assert_eq!(fill.client_order_id, Some(cloid));
        assert_eq!(fill.venue_order_id, venue_order_id);
    }

    #[rstest]
    fn reconciliation_restores_reused_retired_index_for_fill_translation() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let first_order = test_limit_order(&mut factory, instrument_id, "O-RECON-RETIRED-A");
        let second_order = test_limit_order(&mut factory, instrument_id, "O-RECON-RETIRED-B");
        let first_cloid = first_order.client_order_id();
        let second_cloid = second_order.client_order_id();
        let first_venue_order_id = VenueOrderId::from("281476929510120");
        let second_venue_order_id = VenueOrderId::from("281476929510121");
        cache_canceled_order(&cache, first_order, first_venue_order_id);
        cache_canceled_order(&cache, second_order, second_venue_order_id);
        let (_, client_order_index) = forced_probed_index(first_cloid);
        let first_raw = reconciliation_raw_order(
            client_order_index,
            first_venue_order_id,
            LighterOrderStatus::Canceled,
        );
        let second_raw = reconciliation_raw_order(
            client_order_index,
            second_venue_order_id,
            LighterOrderStatus::Canceled,
        );

        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(first_raw.order_id.as_str()),
            first_raw.client_order_index,
            true,
        );
        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(second_raw.order_id.as_str()),
            second_raw.client_order_index,
            true,
        );
        let first_fill = client
            .dispatch
            .translate_fill_cloid(reconciliation_fill_report(
                instrument_id,
                client_order_index,
                first_venue_order_id,
                "19209006920",
            ));
        let second_fill = client
            .dispatch
            .translate_fill_cloid(reconciliation_fill_report(
                instrument_id,
                client_order_index,
                second_venue_order_id,
                "19209006921",
            ));
        let replacement = ClientOrderId::from("O-RECON-RETIRED-REPLACEMENT");
        let replacement_index = client
            .dispatch
            .register_cloid(client_order_index, replacement)
            .unwrap();

        assert!(!client.dispatch.cloid_map.contains_key(&client_order_index));
        assert!(!client.dispatch.order_identities.contains_key(&first_cloid));
        assert!(!client.dispatch.order_identities.contains_key(&second_cloid));
        assert_eq!(
            client.dispatch.client_order_index(&first_cloid),
            Some(client_order_index),
        );
        assert_eq!(
            client.dispatch.client_order_index(&second_cloid),
            Some(client_order_index),
        );
        assert_eq!(
            client
                .dispatch
                .resolve_client_order_index(client_order_index),
            None,
        );
        assert_eq!(first_fill.client_order_id, Some(first_cloid));
        assert_eq!(first_fill.venue_order_id, first_venue_order_id);
        assert_eq!(second_fill.client_order_id, Some(second_cloid));
        assert_eq!(second_fill.venue_order_id, second_venue_order_id);
        assert_ne!(replacement_index, client_order_index);
        assert_eq!(
            client
                .dispatch
                .resolve_client_order_index(replacement_index),
            Some(replacement),
        );
    }

    #[rstest]
    #[case::cacheless(false)]
    #[case::cached(true)]
    #[tokio::test]
    async fn reconciliation_fill_retains_retired_id_and_version(#[case] cached: bool) {
        let (mut client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-RECON-RETIRED");
        let cloid = order.client_order_id();
        let index = 42;
        let mut trade = dispatcher_test_trade(&dispatcher_rig("RETIRED-FILL"), true);
        let venue_order_id = trade_venue_order_id(&trade, true);
        trade.bid_client_id = index;
        trade.bid_client_id_str = Some(index.to_string());
        trade.bid_order_version = Some(92);
        let trade_id = parse_lighter_trade_id(&trade).unwrap();

        let identity = OrderIdentity::new(
            instrument_id,
            strategy_id(),
            OrderSide::Buy,
            OrderType::Limit,
            index,
        );

        assert!(identity.bind_confirmed_venue_order_id(venue_order_id));
        identity.record_order_version(venue_order_id, Some(91));
        client.dispatch.register_cloid(index, cloid).unwrap();
        client
            .dispatch
            .register_order_identity(cloid, identity.clone());
        client.dispatch.retire_order_identity(&cloid);

        if cached {
            cache_canceled_order(&cache, order, venue_order_id);
        }

        let app =
            Router::new().route(
                "/api/v1/trades",
                get(move || async move {
                    axum::Json(serde_json::json!({"code": 200, "trades": [trade]}))
                }),
            );

        let server = serve_child_reports(&mut client, app).await;
        let reports = client
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(instrument_id),
                Some(venue_order_id),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, Some(cloid));
        assert_eq!(reports[0].venue_order_id, venue_order_id);
        assert_eq!(reports[0].trade_id, trade_id);
        assert_eq!(identity.order_version(venue_order_id), Some(91));
        server.abort();
    }

    #[rstest]
    fn reconciliation_fill_version_requires_bound_client_index() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let venue_order_id = VenueOrderId::from("281476929510120");
        let cloid = ClientOrderId::new(venue_order_id.as_str());

        let identity = OrderIdentity::new(
            instrument_id,
            strategy_id(),
            OrderSide::Buy,
            OrderType::Limit,
            42,
        );

        assert!(identity.bind_confirmed_venue_order_id(venue_order_id));
        client.dispatch.register_cloid(42, cloid).unwrap();
        client
            .dispatch
            .register_order_identity(cloid, identity.clone());

        let unbound = reconciliation_fill_report(instrument_id, 43, venue_order_id, "19209006920");
        let bound = reconciliation_fill_report(instrument_id, 42, venue_order_id, "19209006921");

        let trade_metadata = [(unbound.trade_id, 92), (bound.trade_id, 91)]
            .into_iter()
            .map(|(id, version)| {
                let metadata = RestTradeMetadata {
                    order_version: Some(version),
                    position_before: None,
                };

                (id, metadata)
            })
            .collect();

        let sweep = filter_fill_reports(
            &client.core,
            &client.dispatch,
            FillSweep {
                reports: vec![unbound, bound],
                trade_metadata,
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            },
        );

        assert_eq!(
            sweep
                .reports
                .iter()
                .map(|report| report.client_order_id)
                .collect::<Vec<_>>(),
            [Some(cloid), Some(cloid)],
        );
        assert_eq!(identity.order_version(venue_order_id), Some(91));
    }

    #[rstest]
    fn reconciliation_restores_triggered_marker() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = factory
            .stop_limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2290.00"))
            .trigger_price(Price::from("2300.00"))
            .client_order_id(ClientOrderId::from("O-RECON-TRIGGERED"))
            .call();
        let cloid = order.client_order_id();
        let venue_order_id = VenueOrderId::from("281476929510124");
        cache_accepted_order(&cache, order, venue_order_id, None);
        let triggered = OrderEventAny::Triggered(OrderTriggered::new(
            trader_id(),
            strategy_id(),
            instrument_id,
            cloid,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            false,
            Some(venue_order_id),
            Some(account_id()),
            None,
        ));
        cache.borrow_mut().update_order(&triggered).unwrap();
        let (_, client_order_index) = forced_probed_index(cloid);
        let raw =
            reconciliation_raw_order(client_order_index, venue_order_id, LighterOrderStatus::Open);

        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(raw.order_id.as_str()),
            raw.client_order_index,
            false,
        );

        assert!(client.dispatch.order_identities.contains_key(&cloid));
        assert!(client.dispatch.accepted_was_emitted(&cloid));
        assert!(client.dispatch.triggered_was_emitted(&cloid));
    }

    #[rstest]
    fn reconciliation_routes_reused_index_by_exact_venue_order_id() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let active_order = test_limit_order(&mut factory, instrument_id, "O-RECON-LIVE-ACTIVE");
        let retired_order = test_limit_order(&mut factory, instrument_id, "O-RECON-LIVE-RETIRED");
        let active_cloid = active_order.client_order_id();
        let retired_cloid = retired_order.client_order_id();
        let active_venue_order_id = VenueOrderId::from("281476929510125");
        let retired_venue_order_id = VenueOrderId::from("281476929510126");
        cache_accepted_order(
            &cache,
            active_order,
            active_venue_order_id,
            Some(client_id()),
        );
        cache_canceled_order(&cache, retired_order, retired_venue_order_id);
        let (_, client_order_index) = forced_probed_index(active_cloid);
        let active_raw = reconciliation_raw_order(
            client_order_index,
            active_venue_order_id,
            LighterOrderStatus::Open,
        );
        let retired_raw = reconciliation_raw_order(
            client_order_index,
            retired_venue_order_id,
            LighterOrderStatus::Canceled,
        );
        let raw_client_id = client_order_index.to_string();

        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(active_raw.order_id.as_str()),
            active_raw.client_order_index,
            false,
        );
        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(retired_raw.order_id.as_str()),
            retired_raw.client_order_index,
            true,
        );

        assert_eq!(
            client
                .dispatch
                .resolve_live_order_cloid(&raw_client_id, active_venue_order_id,),
            Some(active_cloid),
        );
        assert_eq!(
            client
                .dispatch
                .resolve_live_order_cloid(&raw_client_id, retired_venue_order_id,),
            Some(retired_cloid),
        );
        assert_eq!(
            client
                .dispatch
                .resolve_live_trade_cloid(&raw_client_id, active_venue_order_id),
            Some(active_cloid),
        );
        assert_eq!(
            client
                .dispatch
                .resolve_live_trade_cloid(&raw_client_id, retired_venue_order_id),
            Some(retired_cloid),
        );
    }

    #[rstest]
    fn reconciliation_does_not_restore_from_numeric_client_index_alone() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-RECON-NUMERIC-ONLY");
        let cloid = order.client_order_id();
        let client_order_index = client.dispatch.derive_client_order_index(&cloid);
        let venue_order_id = VenueOrderId::from("281476929510130");
        cache_order(&cache, order);
        let raw =
            reconciliation_raw_order(client_order_index, venue_order_id, LighterOrderStatus::Open);

        restore_reconciled_order(
            &client.core,
            &client.dispatch,
            VenueOrderId::new(raw.order_id.as_str()),
            raw.client_order_index,
            false,
        );
        let report = parse_http_order_to_report(
            &raw,
            &client.registry,
            account_id(),
            UnixNanos::from(1),
            &client.dispatch,
        )
        .unwrap();
        let translated = client.dispatch.translate_order_cloid(report);

        assert_eq!(client.dispatch.client_order_index(&cloid), None);
        assert_eq!(
            client
                .dispatch
                .resolve_client_order_index(client_order_index),
            None,
        );
        assert!(!client.dispatch.order_identities.contains_key(&cloid));
        assert_eq!(
            translated.client_order_id,
            Some(ClientOrderId::new(venue_order_id.as_str())),
        );
        assert_eq!(translated.venue_order_id, venue_order_id);
    }

    #[rstest]
    #[case::known_partner(true)]
    #[case::external_partner(false)]
    fn lookup_after_restart_preserves_collision_partner(#[case] partner_cached: bool) {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-UNACKNOWLEDGED-PROBED");
        let cloid = order.client_order_id();
        let partner = test_limit_order(&mut factory, instrument_id, "O-COLLISION-PARTNER");
        let partner_cloid = partner.client_order_id();
        let venue_order_id = VenueOrderId::from("281476929510140");
        let source = WsDispatchState::new();
        let base_index = source.derive_client_order_index(&cloid);
        source.register_cloid(base_index, partner_cloid).unwrap();
        let selected_index = source.register_cloid(base_index, cloid).unwrap();
        cache_order(&cache, order);

        let submitted = OrderSubmitted::new(
            trader_id(),
            strategy_id(),
            instrument_id,
            cloid,
            account_id(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            None,
        );

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();

        if partner_cached {
            cache_accepted_order(&cache, partner, venue_order_id, Some(client_id()));
            restore_reconciled_order(
                &client.core,
                &client.dispatch,
                venue_order_id,
                base_index,
                false,
            );
        }

        let raw = reconciliation_raw_order(base_index, venue_order_id, LighterOrderStatus::Open);
        let lookup = OrderReportLookup::new(
            &client.registry,
            &client.dispatch,
            Some(instrument_id),
            Some(&cloid),
            None,
        )
        .unwrap();
        let parsed = lookup
            .parse(
                &raw,
                &client.registry,
                account_id(),
                UnixNanos::from(3),
                &client.dispatch,
            )
            .unwrap();

        let expected_cloid = if partner_cached {
            partner_cloid
        } else {
            ClientOrderId::new(venue_order_id.as_str())
        };

        let expected = parsed.0.clone().with_client_order_id(expected_cloid);
        let report = lookup.translate(&client.dispatch, parsed);
        let cached = cache.borrow().order_owned(&cloid).unwrap();

        assert_eq!(selected_index, base_index + 1);
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(cached.status(), OrderStatus::Submitted);
        assert_eq!(cached.venue_order_id(), None);
        assert_eq!(client.dispatch.client_order_index(&cloid), None);
    }

    fn cache_canceled_order(
        cache: &Rc<RefCell<Cache>>,
        order: OrderAny,
        venue_order_id: VenueOrderId,
    ) {
        let (instrument_id, client_order_id) =
            cache_accepted_order(cache, order, venue_order_id, Some(client_id()));
        let canceled = OrderEventAny::Canceled(OrderCanceled::new(
            trader_id(),
            strategy_id(),
            instrument_id,
            client_order_id,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            false,
            Some(venue_order_id),
            Some(account_id()),
            None,
            None,
        ));
        cache.borrow_mut().update_order(&canceled).unwrap();
    }

    #[rstest]
    #[case::modify("modify", false)]
    #[case::terminal("terminal", false)]
    #[case::fill("fill", false)]
    #[case::update("update", false)]
    #[case::retired_fill("fill", true)]
    #[case::retired_update("update", true)]
    fn position_reports_wait_for_execution(#[case] hold: &str, #[case] retired: bool) {
        let (client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "POSITION-HOLD");
        let cloid = order.client_order_id();
        client.dispatch.register_create_identity(&order).unwrap();
        let identity = client.dispatch.order_identity(&cloid).unwrap();

        match hold {
            "modify" => {
                enqueue_modify(&client, instrument_id, cloid, VenueOrderId::new("700"), 23);
            }
            "terminal" => {
                let rig = dispatcher_rig("POSITION-TERMINAL");
                client
                    .dispatch
                    .order_events
                    .lock()
                    .entry(cloid)
                    .or_default()
                    .order = Some(dispatcher_test_order(&rig, LighterOrderStatus::Canceled));
            }
            "update" => client
                .dispatch
                .publish_update(cloid, &identity, UUID4::new()),
            "fill" => {
                let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();

                let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
                    &order,
                    &instrument,
                    Some(TradeId::new("HELD-FILL")),
                    None,
                    Some(Price::from("2360.00")),
                    Some(Quantity::from("0.0050")),
                    None,
                    Some(Money::from("0.01000000 USDC")),
                    None,
                    Some(account_id()),
                ) else {
                    unreachable!()
                };

                client.dispatch.publish_fill(&identity, &fill);
            }
            _ => unreachable!(),
        }

        if retired {
            client.dispatch.retire_order_identity(&cloid);
        }

        let report = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Long,
            Quantity::from("0.0050"),
            UnixNanos::from(4),
            UnixNanos::from(5),
            None,
            None,
            Some(Decimal::from_str("2360.00").unwrap()),
        );

        client
            .dispatch
            .replace_position_snapshot(std::slice::from_ref(&report), &[], &[]);

        let cmd = GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(6),
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
        );

        let (reports, complete, coverage) = client.cached_position_reports(&cmd).unwrap();
        assert!(reports.is_empty());
        assert!(!complete);
        assert_eq!(
            coverage.perp,
            Some(AHashSet::from_iter([TEST_MARKET_INDEX]))
        );
        let other_id = client.registry.insert(1, "BTC", LighterProductType::Perp);
        let mut other_cmd = cmd;
        other_cmd.instrument_id = Some(other_id);
        let (reports, complete, _) = client.cached_position_reports(&other_cmd).unwrap();
        assert!(reports.is_empty());
        assert!(complete);
    }

    #[rstest]
    fn resting_child_does_not_withhold_position_reports() {
        let (client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("RESTING-POSITION");
        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2300.00"))
            .trigger_price(Price::from("2301.00"))
            .parent_order_id(ClientOrderId::new("RESTING-PARENT"))
            .reduce_only(true)
            .build();
        client.dispatch.register_create_identity(&order).unwrap();
        client
            .dispatch
            .order_events
            .lock()
            .entry(rig.cloid)
            .or_default()
            .order = Some(dispatcher_test_order(&rig, LighterOrderStatus::Pending));

        let report = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Long,
            Quantity::from("0.1000"),
            UnixNanos::from(4),
            UnixNanos::from(5),
            None,
            None,
            Some(Decimal::from_str("2360.00").unwrap()),
        );

        client
            .dispatch
            .replace_position_snapshot(std::slice::from_ref(&report), &[], &[]);

        let cmd = GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(6),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let (reports, complete, coverage) = client.cached_position_reports(&cmd).unwrap();
        assert_eq!(reports, vec![report]);
        assert!(complete);
        assert_eq!(coverage.perp, Some(AHashSet::new()));
    }

    #[rstest]
    #[case::active(true, true)]
    #[case::inactive_before_restoration(false, false)]
    #[tokio::test]
    async fn order_sweep_records_child_fills_before_waiting(
        #[case] open_only: bool,
        #[case] restored: bool,
    ) {
        let (mut client, rig, mut frame, _) = child_report_replay(restored);

        frame.status = if open_only {
            LighterOrderStatus::Open
        } else {
            LighterOrderStatus::Canceled
        };

        frame.filled_base_amount = Decimal::new(10, 4);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;
        let second_market = (frame.market_index + 1).to_string();

        if open_only {
            client.dispatch.note_active_market(frame.market_index + 1);
        }

        let waiting = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let (page_path, empty_path) = if open_only {
            (
                "/api/v1/accountActiveOrders",
                "/api/v1/accountInactiveOrders",
            )
        } else {
            (
                "/api/v1/accountInactiveOrders",
                "/api/v1/accountActiveOrders",
            )
        };

        let app = Router::new()
            .route(empty_path, get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }))
            .route(page_path, get({
                let waiting = waiting.clone();
                let release = release.clone();
                move |Query(query): Query<AHashMap<String, String>>| {
                    let block = query.contains_key("cursor") || query.get("market_id") == Some(&second_market);
                    let frame = frame.clone();
                    let waiting = waiting.clone();
                    let release = release.clone();

                    async move {
                        if block {
                            waiting.notify_one();
                            release.notified().await;
                            axum::Json(serde_json::json!({"code":200,"orders":[]}))
                        } else {
                            axum::Json(serde_json::json!({"code":200,"orders":[frame],"next_cursor":(!open_only).then_some("later")}))
                        }
                    }
                }
            }));

        let server = serve_child_reports(&mut client, app).await;
        let report_client = client.report_client();

        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from(4),
            open_only,
            None,
            None,
            (!open_only).then_some(UnixNanos::from(1)),
            None,
            None,
            None,
        );

        let collection =
            tokio::spawn(async move { report_client.collect_order_status_reports(&command).await });
        tokio::time::timeout(Duration::from_secs(2), waiting.notified())
            .await
            .unwrap();
        let observed = client
            .dispatch
            .order_events
            .lock()
            .get(&rig.cloid)
            .is_some_and(DeferredOrderEvents::child_recovery_has_fills);
        release.notify_one();
        let sweep = collection.await.unwrap();
        assert!(sweep.error.is_none());
        assert_eq!(sweep.orders.len(), usize::from(open_only));
        assert!(observed);
        server.abort();
    }

    #[rstest]
    #[case::active_sweep(false)]
    #[case::scoped_recovery(true)]
    #[tokio::test]
    async fn malformed_child_report_still_records_fill_evidence(#[case] scoped: bool) {
        let (mut client, rig, mut frame, _) = child_report_replay(true);
        frame.filled_base_amount = Decimal::new(1, 3);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount -= frame.filled_base_amount;
        frame.time_in_force = LighterOrderTimeInForce::Unknown;

        let path = if scoped {
            "/api/v1/accountOrders"
        } else {
            "/api/v1/accountActiveOrders"
        };

        let server = serve_child_reports(
            &mut client,
            Router::new().route(
                path,
                get(move || {
                    let frame = frame.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[frame]})) }
                }),
            ),
        )
        .await;

        if scoped {
            let error = recover_child_order(rig.cloid, 0, &acked_probe_context(&client))
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Lighter unknown time-in-force has no Nautilus equivalent"
            );
        } else {
            let cmd = GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(4),
                true,
                Some(rig.instrument_id),
                None,
                None,
                None,
                None,
                None,
            );

            let sweep = client
                .report_client()
                .collect_order_status_reports(&cmd)
                .await;
            assert!(sweep.orders.is_empty());
            assert!(sweep.partial);
            assert!(
                sweep
                    .error
                    .unwrap()
                    .to_string()
                    .contains("failed to parse Lighter active order")
            );
        }

        let identity = client.dispatch.order_identity(&rig.cloid).unwrap();
        let events = client.dispatch.order_events.lock();
        assert!(identity.child_fill_evidence_pending(&events[&rig.cloid]));
        server.abort();
    }

    #[rstest]
    #[case::active(true)]
    #[case::inactive(false)]
    #[tokio::test]
    async fn child_order_sweep_rejects_wrong_owner(#[case] open_only: bool) {
        let (mut client, rig, mut frame, _) = child_report_replay(true);
        frame.filled_base_amount = Decimal::new(1, 3);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;
        frame.owner_account_index += 1;

        let (wrong_path, empty_path) = if open_only {
            (
                "/api/v1/accountActiveOrders",
                "/api/v1/accountInactiveOrders",
            )
        } else {
            frame.status = LighterOrderStatus::Canceled;

            (
                "/api/v1/accountInactiveOrders",
                "/api/v1/accountActiveOrders",
            )
        };

        let app = Router::new()
            .route(
                wrong_path,
                get(move || {
                    let frame = frame.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[frame]})) }
                }),
            )
            .route(
                empty_path,
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            );

        let server = serve_child_reports(&mut client, app).await;

        let cmd = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from(4),
            open_only,
            Some(rig.instrument_id),
            None,
            None,
            None,
            None,
            None,
        );

        let sweep = client
            .report_client()
            .collect_order_status_reports(&cmd)
            .await;
        assert!(sweep.orders.is_empty());
        assert!(sweep.partial);
        assert!(
            sweep
                .error
                .unwrap()
                .to_string()
                .contains("mismatched owner")
        );
        assert!(!client.dispatch.order_events.lock().contains_key(&rig.cloid));
        server.abort();
    }

    #[rstest]
    #[case::cached("LATER-SAME-STRATEGY", false, false)]
    #[case::numeric_cloid("4294967296", false, false)]
    #[case::acceptance_pending("LATER-SAME-STRATEGY", true, false)]
    #[case::recovery_during_retry("LATER-SAME-STRATEGY", false, true)]
    #[tokio::test]
    async fn mass_status_rechecks_earlier_collected_fills_after_order_sweep(
        #[case] later_id: &str,
        #[case] acceptance_pending: bool,
        #[case] recover_during_retry: bool,
    ) {
        let (mut client, mut rig, mut frame, cache) = child_report_replay(true);
        let later_id = ClientOrderId::new(later_id);
        let later_venue = VenueOrderId::new("710103");
        let later = later_order(rig.instrument_id, later_id);
        let later_index = if acceptance_pending {
            let index = client.dispatch.register_create_identity(&later).unwrap();
            client.dispatch.mark_order_submission(&later_id, 21);
            assert_eq!(
                client
                    .dispatch
                    .resolve_live_trade_cloid(&index.to_string(), later_venue),
                Some(later_id),
            );
            cache
                .borrow_mut()
                .add_order(later, None, Some(client_id()), true)
                .unwrap();
            assert_eq!(cache.borrow().client_order_id(&later_venue), None);
            index
        } else {
            cache_accepted_order(&cache, later, later_venue, Some(client_id()));
            103
        };

        let mut trade = dispatcher_test_trade(&rig, true);
        let mut first = trade.clone();
        first.bid_id = frame.order_index;
        first.bid_id_str = Some(frame.order_id.clone());
        first.bid_client_id = frame.client_order_index;
        first.bid_client_id_str = Some(frame.client_order_id.clone());
        first.size = Decimal::new(1, 3);
        first.usd_amount = first.size * first.price;
        first.timestamp -= 10;
        let mut last = first.clone();
        last.trade_id += 1;
        last.trade_id_str = Some(last.trade_id.to_string());
        last.timestamp += 20;
        trade.trade_id += 2;
        trade.trade_id_str = Some(trade.trade_id.to_string());
        trade.bid_id = later_venue.as_str().parse().unwrap();
        trade.bid_id_str = Some(later_venue.to_string());
        trade.bid_client_id = later_index;
        trade.bid_client_id_str = Some(later_index.to_string());
        let trade_id = parse_lighter_trade_id(&trade).unwrap();

        let expected = [
            parse_lighter_trade_id(&first).unwrap(),
            trade_id,
            parse_lighter_trade_id(&last).unwrap(),
        ];

        frame.filled_base_amount = first.size + last.size;
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount -= frame.filled_base_amount;
        let app = mass_status_child_recovery_routes(
            frame,
            trade,
            [last, first],
            recover_during_retry,
            rig.cloid,
            client.dispatch.clone(),
        );
        let server = serve_child_reports(&mut client, app).await;
        let mass = client.generate_mass_status(None).await.unwrap().unwrap();

        assert!(!mass.reports_complete());
        assert!(mass.fill_reports().is_empty());
        assert!(mass.order_reports().is_empty());
        assert!(mass.position_reports().is_empty());
        let events = drain_events(&mut rig.rx);
        if recover_during_retry {
            let fills: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(fill.trade_id),
                    _ => None,
                })
                .collect();

            assert_eq!(fills, expected);
        } else {
            assert!(events.is_empty());
            assert_eq!(
                client.dispatch.order_events.lock()[&later_id].fills[0].trade_id,
                trade_id,
            );
        }

        server.abort();
    }

    fn mass_status_child_recovery_routes(
        frame: LighterOrder,
        later: LighterTrade,
        child: [LighterTrade; 2],
        recover_during_retry: bool,
        cloid: ClientOrderId,
        dispatch: WsDispatchState,
    ) -> Router {
        let mut terminal = frame.clone();
        terminal.status = LighterOrderStatus::Canceled;
        terminal.remaining_base_amount = Decimal::ZERO;
        let active_calls = Arc::new(AtomicUsize::new(0));

        Router::new()
            .route(
                "/api/v1/trades",
                get(move |Query(query): Query<AHashMap<String, String>>| {
                    let trades = if query.contains_key("order_index") {
                        child.to_vec()
                    } else {
                        vec![later.clone()]
                    };

                    async move { axum::Json(serde_json::json!({"code":200,"trades":trades})) }
                }),
            )
            .route(
                "/api/v1/accountOrders",
                get(move || {
                    let orders = recover_during_retry
                        .then(|| terminal.clone())
                        .into_iter()
                        .collect::<Vec<_>>();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":orders})) }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(move |Query(query): Query<AHashMap<String, String>>| {
                    let scoped = query.contains_key("order_index");
                    let retry = !scoped && active_calls.fetch_add(1, Ordering::Relaxed) > 0;
                    let frame = frame.clone();
                    let dispatch = dispatch.clone();

                    async move {
                        if recover_during_retry && retry {
                            wait_until_async(
                                || async {
                                    dispatch
                                        .order_identity(&cloid)
                                        .is_some_and(|identity| identity.has_child_publication())
                                },
                                Duration::from_secs(2),
                            )
                            .await;
                        }

                        axum::Json(serde_json::json!({"code":200,"orders":[frame]}))
                    }
                }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
    }

    #[tokio::test]
    async fn targeted_collection_records_partial_child_fill_before_handoff() {
        let (mut client, rig, mut frame, _) = child_report_replay(false);
        frame.filled_base_amount = Decimal::new(10, 4);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;
        let venue = VenueOrderId::new(&frame.order_id);
        let server = serve_child_order(&mut client, frame).await;
        let task = client
            .generate_order_status_report_task(&child_status_command(&rig, venue))
            .unwrap();
        task.collection.await;
        assert!(client.dispatch.order_identity(&rig.cloid).is_none());
        assert!(client.dispatch.order_events.lock()[&rig.cloid].child_recovery_has_fills());
        server.abort();
    }

    #[rstest]
    #[case::direct_time_in_force(false, false, false)]
    #[case::worker_time_in_force(true, false, false)]
    #[case::direct_status(false, true, false)]
    #[case::worker_status(true, true, false)]
    #[case::direct_restoration_seed(false, false, true)]
    #[case::worker_restoration_seed(true, false, true)]
    #[tokio::test]
    async fn malformed_single_order_report_keeps_cached_child_fill_evidence(
        #[case] worker: bool,
        #[case] unknown_status: bool,
        #[case] seeded: bool,
    ) {
        let (mut client, mut rig, mut frame, _) = child_report_replay(false);
        let order = client.core.cache().order_owned(&rig.cloid).unwrap();
        let venue = order.venue_order_id().unwrap();

        if !seeded {
            client.dispatch = WsDispatchState::new();
            frame.client_order_index = client.dispatch.register_create_identity(&order).unwrap();
            frame.client_order_id = frame.client_order_index.to_string();
        }

        let index = frame.client_order_index;
        assert_eq!(
            client.dispatch.seeded_child_order(&rig.cloid).is_some(),
            seeded
        );
        assert_eq!(
            client
                .dispatch
                .order_identity(&rig.cloid)
                .and_then(|identity| identity.venue_order_id()),
            None
        );

        frame.status = LighterOrderStatus::Canceled;
        frame.filled_base_amount = Decimal::new(1, 3);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = Decimal::ZERO;

        if unknown_status {
            frame.status = LighterOrderStatus::Unknown;
        } else {
            frame.time_in_force = LighterOrderTimeInForce::Unknown;
        }

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.bid_client_id = index;
        trade.bid_client_id_str = Some(index.to_string());
        trade.size = frame.filled_base_amount;
        trade.usd_amount = trade.size * trade.price;
        let hits = Arc::new(AtomicUsize::new(0));
        let routes = child_recovery_routes(
            frame,
            trade,
            ChildFillEvidence::MalformedThenStale,
            hits.clone(),
        );
        let server = serve_child_reports(&mut client, routes).await;
        let mut command = child_status_command(&rig, venue);
        command.venue_order_id = None;

        let error = if worker {
            let task = client.generate_order_status_report_task(&command).unwrap();
            task.collection.await;
            (task.finish)().unwrap_err()
        } else {
            client
                .generate_order_status_report(&command)
                .await
                .unwrap_err()
        };

        assert!(
            error
                .to_string()
                .contains("failed to parse matching Lighter order")
        );

        if seeded {
            assert!(client.dispatch.order_identity(&rig.cloid).is_none());
            assert!(
                client
                    .dispatch
                    .restore_cached_order(venue, index, rig.instrument_id)
            );
        }

        let context = acked_probe_context(&client);
        assert!(!recover_child_order(rig.cloid, 0, &context).await.unwrap());
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert!(drain_events(&mut rig.rx).is_empty());
        server.abort();
    }

    #[rstest]
    #[case::restoration_seed(false, false)]
    #[case::first_live_trade(true, false)]
    #[case::cached_binding_page_error(false, true)]
    #[tokio::test]
    async fn trade_sweep_records_child_fills_before_waiting(
        #[case] first_live: bool,
        #[case] page_error: bool,
    ) {
        let (mut client, rig, frame, _) = child_report_replay(false);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id);
        trade.size = Decimal::new(10, 4);
        trade.usd_amount = trade.size * trade.price;

        if first_live || page_error {
            client.dispatch = WsDispatchState::new();
            let order = client.core.cache().order_owned(&rig.cloid).unwrap();
            let index = client.dispatch.register_create_identity(&order).unwrap();
            trade.bid_client_id = index;
            trade.bid_client_id_str = Some(index.to_string());
        }

        if first_live {
            client.dispatch.mark_order_submission(&rig.cloid, 11);
            dispatch_lighter_trade(
                &trade,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                account_id(),
                trader_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(3),
            );
            assert_eq!(client.dispatch.lookup_venue_order_id(&rig.cloid), None);
            trade.trade_id += 1;
            trade.trade_id_str = Some(trade.trade_id.to_string());
        }

        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let waiting = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let app = Router::new().route("/api/v1/trades", get({
            let waiting = waiting.clone();
            let release = release.clone();
            move |Query(query): Query<AHashMap<String, String>>| {
                let trade = trade.clone();
                let waiting = waiting.clone();
                let release = release.clone();

                async move {
                    if query.contains_key("cursor") {
                        waiting.notify_one();
                        release.notified().await;

                        if page_error {
                            axum::Json(serde_json::json!({"code":21100,"message":"account not found"}))
                        } else {
                            axum::Json(serde_json::json!({"code":200,"trades":[]}))
                        }
                    } else {
                        axum::Json(serde_json::json!({"code":200,"trades":[trade],"next_cursor":"later"}))
                    }
                }
            }
        }));

        let server = serve_child_reports(&mut client, app).await;
        let report_client = client.report_client();
        let mut instruments = client.report_instruments(Some(rig.instrument_id));

        let command = GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::from(4),
            Some(rig.instrument_id),
            None,
            None,
            Some(UnixNanos::from(1)),
            None,
            None,
            None,
        );

        let collection = tokio::spawn(async move {
            report_client
                .collect_fill_reports(&command, &mut instruments, &mut BTreeSet::new(), None)
                .await
        });

        tokio::time::timeout(Duration::from_secs(2), waiting.notified())
            .await
            .unwrap();

        let observed = client
            .dispatch
            .order_events
            .lock()
            .get(&rig.cloid)
            .is_some_and(|deferred| {
                deferred.child_fill_evidence_pending(Decimal::MAX, |id| *id != trade_id)
            });

        release.notify_one();
        let result = collection.await.unwrap();

        if page_error {
            assert_eq!(
                result.err().unwrap().to_string(),
                "failed to fetch Lighter fills"
            );
        } else {
            assert!(result.unwrap().reports.is_empty());
        }

        assert!(observed);
        server.abort();
    }
}
