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
    collections::HashMap,
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::AHashSet;
use anyhow::Context;
use aws_lc_rs::digest::{SHA256, digest};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dashmap::{DashMap, DashSet, mapref::entry::Entry};
use indexmap::IndexMap;
use nautilus_common::cache::{Cache, fifo::FifoCacheMap};
use nautilus_live::{
    execution::failure::CommandFailure,
    task::{TaskRef, TaskSpawnError, TaskSpawner},
};
use nautilus_model::{events::OrderModifyRejected, instruments::Instrument, reports::FillReport};

use super::{
    BinanceCancelOrderListResponse, BinanceCancelOrderResponse, BinanceSpotExecutionReport,
    BinanceSpotExecutionType, BinanceSpotHttpClient, BinanceSpotWsTradingClient,
    BinanceSpotWsTradingMessage, CancelOrderParams, ClientOrderId, DEDUP_CAPACITY, Decimal,
    ExecutionEventEmitter, InstrumentId, ModifyOrder, Mutex, NewOrderParams, Order, OrderAny,
    OrderCanceled, OrderEventAny, OrderListIdentity, OrderModifyDenied, OrderStatus,
    OrderStatusReport, OrderUpdated, Price, Quantity, SbeOrderStatus, SpotReportClient, StrategyId,
    TradeId, UUID4, UnixNanos, VenueOrderId, WsDispatchState, cancel_execution,
    classify_spot_http_failure, classify_spot_submit_failure, classify_venue_failure,
    confirmed_order_backoff, dispatch_order_list_cancels, is_grouped_order,
    normalize_spot_order_status_report, parse_micros_or_init, prepare_cancel_all_orders,
    sanitize_reason, spawn_cancel_list_reconciliation,
};
use crate::{
    common::{
        consts::BINANCE_NAUTILUS_SPOT_BROKER_ID,
        encoder::{decode_client_order_id, encode_broker_id, legacy_client_order_id},
        parse::{
            map_order_side_sbe, map_order_type_sbe, map_time_in_force_sbe,
            parse_new_order_response_sbe, parse_order_status_report_sbe, sbe_mantissa_to_decimal,
        },
    },
    spot::http::{
        client::{BinanceRawSpotHttpClient, canceled_list_child},
        error::BinanceSpotHttpError,
        models::{BinanceCancelOpenOrdersResponse, BinanceNewOrderResponse, BinanceOrderResponse},
    },
};

const WS_REPLACEMENT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const PLACEMENT_TIMEOUT: Duration = Duration::from_secs(5);
const UNKNOWN_CANCEL_ORDER_CODE: i64 = -2011;
pub(super) const REPLACEMENT_CANCEL_PREFIX: &str = "MR-";

fn replacement_cancel_id(client_order_id: ClientOrderId, venue_order_id: VenueOrderId) -> String {
    let identity = format!("{venue_order_id}:{client_order_id}");
    let hash = digest(&SHA256, identity.as_bytes());
    let encoded = URL_SAFE_NO_PAD.encode(&hash.as_ref()[..24]);
    format!("{REPLACEMENT_CANCEL_PREFIX}{encoded}")
}

fn replacement_order_matches(order: &BinanceOrderResponse, client_order_id: ClientOrderId) -> bool {
    decode_client_order_id(&order.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
        .is_ok_and(|id| id == client_order_id)
        || (order.status == SbeOrderStatus::Canceled
            && order.client_order_id
                == replacement_cancel_id(
                    client_order_id,
                    VenueOrderId::new(order.order_id.to_string()),
                ))
}

#[derive(Debug, Default)]
pub(super) struct SpotDispatchState {
    orders: WsDispatchState,
    attempts: DashMap<ClientOrderId, Arc<ReplacementAttempt>>,
    responses: DashMap<String, tokio::sync::oneshot::Sender<BinanceSpotWsTradingMessage>>,
    projections: Mutex<FillProjections>,
    deferred_replacements: DashMap<ClientOrderId, DeferredReplacement>,
    queried_fills: DashSet<QueriedFillKey>,
}

type QueriedFillKey = (InstrumentId, VenueOrderId, Quantity, OrderStatus);

pub(super) struct QueriedFillRecovery<'a> {
    pending: &'a DashSet<QueriedFillKey>,
    key: QueriedFillKey,
}

impl Drop for QueriedFillRecovery<'_> {
    fn drop(&mut self) {
        self.pending.remove(&self.key);
    }
}

#[derive(Debug)]
struct DeferredReplacement {
    order: OrderAny,
    cancel_only: bool,
    canceled: Option<DeferredCancellation>,
    fills: IndexMap<TradeId, FillReport>,
    recovery_task: Option<TaskRef>,
    recheck: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeferredCancellation {
    venue_order_id: VenueOrderId,
    from_stream: bool,
    cancel_client_order_id: Option<ustr::Ustr>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DeferredOrderState {
    venue_order_id: Option<VenueOrderId>,
    cancel_only: bool,
    canceled: Option<DeferredCancellation>,
}

pub(super) struct CollectedReplacement {
    deferred: Option<DeferredOrderState>,
    recovery: ReplacementRecovery,
}

#[derive(Default)]
pub(super) struct FinishedReplacement {
    replaced: bool,
    pub(super) published: bool,
}

impl CollectedReplacement {
    pub(super) fn replaces_order(&self) -> bool {
        match &self.recovery {
            ReplacementRecovery::Restored(_) => true,
            ReplacementRecovery::History { history, .. } => !history.bindings.is_empty(),
            _ => false,
        }
    }

    pub(super) fn history_report(&self) -> Option<&OrderStatusReport> {
        match &self.recovery {
            ReplacementRecovery::History { history, .. } => Some(&history.report),
            _ => None,
        }
    }

    pub(super) fn recovered_order_id(&self) -> Option<VenueOrderId> {
        match &self.recovery {
            ReplacementRecovery::Restored(id) => Some(*id),
            ReplacementRecovery::History { history, .. } => Some(history.report.venue_order_id),
            _ => None,
        }
    }

    fn matches_deferred(&self, deferred: Option<DeferredOrderState>) -> bool {
        if self.deferred == deferred {
            return true;
        }

        let (Some(previous), Some(current), ReplacementRecovery::History { history, .. }) =
            (self.deferred, deferred, &self.recovery)
        else {
            return false;
        };

        previous.venue_order_id == current.venue_order_id
            && previous.cancel_only == current.cancel_only
            && current.canceled.is_some_and(|cancel| {
                history.report.venue_order_id == cancel.venue_order_id
                    && history.report.order_status == OrderStatus::Canceled
                    && previous.canceled.is_none_or(|evidence| {
                        evidence.venue_order_id == cancel.venue_order_id
                            && evidence
                                .cancel_client_order_id
                                .is_none_or(|id| cancel.cancel_client_order_id == Some(id))
                    })
            })
    }
}

enum ReplacementRecovery {
    Unchanged,
    Deferred {
        expected_successor: bool,
    },
    Restored(VenueOrderId),
    History {
        history: Box<ReplacementHistory>,
        defer: bool,
    },
}

struct ReplacementHistory {
    old_id: VenueOrderId,
    previous_orders: Vec<VenueOrderId>,
    prior: ReplacementFills,
    quantities: Vec<(VenueOrderId, Quantity)>,
    bindings: Vec<(
        ReplacementPlacement,
        ReplacementTerms,
        VenueOrderId,
        UnixNanos,
    )>,
    report: OrderStatusReport,
    fills: Vec<FillReport>,
}

impl DeferredCancellation {
    fn matches(self, order: &BinanceOrderResponse) -> bool {
        self.venue_order_id == VenueOrderId::new(order.order_id.to_string())
            && order.status == SbeOrderStatus::Canceled
            && self
                .cancel_client_order_id
                .is_some_and(|id| id.as_str() == order.client_order_id)
    }

    fn matches_cached_order(self, order: &OrderAny, venue_order: &BinanceOrderResponse) -> bool {
        order.venue_order_id() == Some(self.venue_order_id)
            && (!self.from_stream || order.venue_order_ids().len() > 1)
            && self.matches(venue_order)
    }
}

#[derive(Debug, Default)]
struct FillProjections {
    active: HashMap<ClientOrderId, FillProjection>,
    retired: FifoCacheMap<(InstrumentId, VenueOrderId), ReplacementFills, DEDUP_CAPACITY>,
    queued_recoveries: HashMap<ClientOrderId, QueuedRecovery>,
}

#[derive(Debug)]
struct FillProjection {
    instrument_id: InstrumentId,
    venue_order_id: VenueOrderId,
    previous_orders: Vec<VenueOrderId>,
    fills: ReplacementFills,
    known_filled_qty: Quantity,
    known_trade_ids: AHashSet<TradeId>,
}

#[derive(Debug)]
struct QueuedRecovery {
    instrument_id: InstrumentId,
    current_id: VenueOrderId,
    venue_order_ids: Vec<VenueOrderId>,
    trade_ids: Vec<TradeId>,
}

impl FillProjections {
    fn insert(&mut self, cid: ClientOrderId, projection: FillProjection) {
        self.retire(cid);
        self.active.insert(cid, projection);
    }

    fn retire(&mut self, cid: ClientOrderId) {
        if let Some(projection) = self.active.remove(&cid) {
            self.retired.insert(
                (projection.instrument_id, projection.venue_order_id),
                projection.fills,
            );
        }
    }
}

impl Deref for SpotDispatchState {
    type Target = WsDispatchState;

    fn deref(&self) -> &Self::Target {
        &self.orders
    }
}

impl SpotDispatchState {
    pub(super) fn begin_queried_fill_recovery(
        &self,
        report: &OrderStatusReport,
    ) -> Option<QueriedFillRecovery<'_>> {
        let key = (
            report.instrument_id,
            report.venue_order_id,
            report.filled_qty,
            report.order_status,
        );

        self.queried_fills.insert(key).then(|| QueriedFillRecovery {
            pending: &self.queried_fills,
            key,
        })
    }

    pub(super) async fn restore_projection(
        &self,
        client: &SpotReportClient,
        order: &OrderAny,
        size_precision: u8,
        report: Option<&OrderStatusReport>,
    ) -> anyhow::Result<()> {
        let Some(current_id) = order.venue_order_id() else {
            return Ok(());
        };

        let instrument_id = order.instrument_id();
        let cid = order.client_order_id();
        if self.projection(cid, instrument_id, current_id).is_some() {
            return Ok(());
        }

        if !order.events().into_iter().rev().any(|event| {
            matches!(event, OrderEventAny::Updated(updated)
                    if updated.venue_order_id == Some(current_id)
                        && (updated.causation_id.is_some() || updated.reconciliation))
        }) {
            return Ok(());
        }

        let previous_orders = order.venue_order_ids();
        if previous_orders.len() < 2 {
            return Ok(());
        }

        let current_quantity = if let Some(report) = report {
            report.quantity
        } else {
            let Some(current) = client
                .http_client
                .request_order_status_report(
                    client.account_id,
                    instrument_id,
                    Some(current_id),
                    None,
                )
                .await?
            else {
                return Ok(());
            };

            current.quantity
        };

        let previous_orders: Vec<_> = previous_orders.into_iter().copied().collect();

        let fills = if current_quantity == order.quantity() {
            ReplacementFills::default()
        } else {
            let (fills, _) = query_prior_fills(
                client.http_client.inner(),
                instrument_id,
                &previous_orders,
                current_id,
                size_precision,
            )
            .await?;
            fills
        };

        anyhow::ensure!(
            current_quantity.checked_add(fills.quantity) == Some(order.quantity()),
            "Binance Spot replacement {current_id} does not match the cached logical quantity",
        );

        self.projections.lock().insert(
            cid,
            FillProjection {
                instrument_id,
                venue_order_id: current_id,
                previous_orders,
                fills,
                known_filled_qty: order.filled_qty().saturating_sub(fills.quantity),
                known_trade_ids: order.trade_ids().into_iter().copied().collect(),
            },
        );

        Ok(())
    }

    pub(super) async fn restore_replacement(
        &self,
        client: &SpotReportClient,
        order: &OrderAny,
        old_id: VenueOrderId,
        expected: Option<VenueOrderId>,
    ) -> anyhow::Result<bool> {
        let collected = self
            .collect_replacement(client, order, old_id, expected, true)
            .await?;
        self.finish_replacement(client, order, collected)
            .map(|finished| finished.replaced)
    }

    pub(super) async fn collect_replacement(
        &self,
        client: &SpotReportClient,
        order: &OrderAny,
        old_id: VenueOrderId,
        expected: Option<VenueOrderId>,
        hold_before_trade_lookup: bool,
    ) -> anyhow::Result<CollectedReplacement> {
        let cid = order.client_order_id();
        let deferred = self.deferred_order_state(cid);
        let collected = |recovery| Ok(CollectedReplacement { deferred, recovery });

        if self.attempts.contains_key(&cid) || self.is_terminal(&cid) {
            return collected(ReplacementRecovery::Unchanged);
        }

        let (canceled, cancel_only) =
            deferred.map_or((None, false), |state| (state.canceled, state.cancel_only));
        let raw = client.http_client.inner();
        let instrument_id = order.instrument_id();
        let symbol = instrument_id.symbol.as_str();
        let old_number = old_id.as_str().parse::<i64>()?;

        let Some(old) = Self::query_predecessor(raw, order, old_number, expected.is_none()).await?
        else {
            let recovery = if Self::has_unbound_successor(raw, order, old_number).await? {
                ReplacementRecovery::Deferred {
                    expected_successor: false,
                }
            } else {
                ReplacementRecovery::Unchanged
            };

            return collected(recovery);
        };

        let named_order = replacement_order_matches(&old, cid);
        let confirmed_current =
            canceled.is_some_and(|evidence| evidence.matches_cached_order(order, &old));

        if old.status != SbeOrderStatus::Canceled || cancel_only {
            anyhow::ensure!(
                expected.is_none()
                    && (canceled.is_none() || old.status == SbeOrderStatus::Canceled),
                "Unconfirmed Binance Spot replacement predecessor {old_id}",
            );
            anyhow::ensure!(
                named_order || confirmed_current,
                "Unconfirmed Binance Spot order {old_id}"
            );

            return collected(
                Self::collect_predecessor(client, order, old, deferred.is_some()).await?,
            );
        }

        let latest =
            query_replacement_successor(raw, &old, cid, canceled, confirmed_current).await?;

        if !named_order && !confirmed_current {
            anyhow::ensure!(
                expected.is_none()
                    && latest.is_none()
                    && !old.client_order_id.starts_with(REPLACEMENT_CANCEL_PREFIX)
                    && canceled.is_none_or(|evidence| evidence.venue_order_id == old_id)
                    && map_order_side_sbe(old.side) == Some(order.order_side()),
                "Unconfirmed Binance Spot replacement predecessor {old_id}",
            );

            let deferred = if hold_before_trade_lookup && deferred.is_none() {
                let _guard = client.lifecycle_lock.lock();
                anyhow::ensure!(
                    !self.is_terminal(&cid) && !self.attempts.contains_key(&cid),
                    "Binance Spot order {cid} changed during replacement recovery",
                );
                self.defer_replacement(order, false);
                self.deferred_order_state(cid)
            } else {
                deferred
            };

            let history = Self::collect_replacement_history(client, order, old, None).await?;
            return Ok(CollectedReplacement {
                deferred,
                recovery: ReplacementRecovery::History {
                    history: Box::new(history),
                    defer: deferred.is_none(),
                },
            });
        }

        let Some(latest) = latest else {
            return collected(ReplacementRecovery::Deferred {
                expected_successor: expected.is_some(),
            });
        };

        if latest.order_id == old_number {
            anyhow::ensure!(
                expected.is_none(),
                "Binance Spot replacement for {cid} is not visible"
            );

            return collected(
                Self::collect_predecessor(client, order, old, deferred.is_some()).await?,
            );
        }

        let latest_id = VenueOrderId::new(latest.order_id.to_string());
        anyhow::ensure!(
            latest.symbol == symbol
                && (replacement_order_matches(&latest, cid)
                    || canceled.is_some_and(|cancel| cancel.matches(&latest)))
                && latest.order_id > old_number
                && expected.is_none_or(|id| id == latest_id),
            "Unconfirmed Binance Spot replacement successor for {cid}",
        );

        if self
            .projection(cid, order.instrument_id(), latest_id)
            .is_some()
            && !self.recovering_replacement(cid)
        {
            return collected(ReplacementRecovery::Restored(latest_id));
        }

        let history = Self::collect_replacement_history(client, order, old, Some(latest)).await?;
        collected(ReplacementRecovery::History {
            history: Box::new(history),
            defer: false,
        })
    }

    async fn collect_predecessor(
        client: &SpotReportClient,
        order: &OrderAny,
        predecessor: BinanceOrderResponse,
        deferred: bool,
    ) -> anyhow::Result<ReplacementRecovery> {
        if !deferred {
            return Ok(ReplacementRecovery::Unchanged);
        }

        let history = Self::collect_replacement_history(client, order, predecessor, None).await?;
        Ok(ReplacementRecovery::History {
            history: Box::new(history),
            defer: false,
        })
    }

    async fn query_predecessor(
        raw: &BinanceRawSpotHttpClient,
        order: &OrderAny,
        order_id: i64,
        missing_allowed: bool,
    ) -> anyhow::Result<Option<BinanceOrderResponse>> {
        let instrument_id = order.instrument_id();
        let symbol = instrument_id.symbol.as_str();
        match raw.query_order_exact(symbol, Some(order_id), None).await {
            Ok(predecessor) => {
                anyhow::ensure!(
                    predecessor.symbol == symbol && predecessor.order_id == order_id,
                    "Unexpected Binance Spot order returned for {order_id}",
                );
                Ok(Some(predecessor))
            }
            Err(e) if missing_allowed && BinanceSpotHttpClient::is_no_such_order_error(&e) => {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn has_unbound_successor(
        raw: &BinanceRawSpotHttpClient,
        order: &OrderAny,
        old_number: i64,
    ) -> anyhow::Result<bool> {
        let wire_id = encode_broker_id(&order.client_order_id(), BINANCE_NAUTILUS_SPOT_BROKER_ID);

        match raw
            .query_order(order.instrument_id().symbol.as_str(), None, Some(&wire_id))
            .await
        {
            Ok(report) => Ok(report.order_id != old_number),
            Err(e) if BinanceSpotHttpClient::is_no_such_order_error(&e) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn collect_replacement_history(
        client: &SpotReportClient,
        order: &OrderAny,
        old: BinanceOrderResponse,
        latest: Option<BinanceOrderResponse>,
    ) -> anyhow::Result<ReplacementHistory> {
        let cid = order.client_order_id();
        let instrument_id = order.instrument_id();
        let instrument = client
            .http_client
            .get_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| anyhow::anyhow!("Missing instrument {instrument_id}"))?;
        let size_precision = instrument.size_precision();
        let old_id = VenueOrderId::new(old.order_id.to_string());
        let raw = client.http_client.inner();
        let mut previous_orders: Vec<_> = order.venue_order_ids().into_iter().copied().collect();
        let (prior, mut quantities) =
            query_prior_fills(raw, instrument_id, &previous_orders, old_id, size_precision).await?;
        let mut totals = prior.add_order(&old, size_precision)?;
        quantities.push((old_id, totals.quantity.saturating_sub(prior.quantity)));

        let successors = match latest {
            Some(latest) => replacement_history(raw, &old, latest, cid).await?,
            None => Vec::new(),
        };

        let ts_init = client.clock.get_time_ns();
        let mut bindings = Vec::with_capacity(successors.len());
        let mut final_report = parse_order_status_report_sbe(
            &old,
            client.account_id,
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            ts_init,
        )?;

        for successor in &successors {
            let report = parse_order_status_report_sbe(
                successor,
                client.account_id,
                &instrument,
                BINANCE_NAUTILUS_SPOT_BROKER_ID,
                ts_init,
            )?;
            let quantity = report
                .quantity
                .checked_add(totals.quantity)
                .ok_or_else(|| anyhow::anyhow!("Binance Spot logical quantity overflow"))?;

            let terms = ReplacementTerms {
                quantity,
                price: report.price,
                trigger_price: report.trigger_price,
            };

            let placement = ReplacementPlacement {
                previous_orders: previous_orders.clone(),
                request: None,
                venue_order_id: None,
                ws_request_id: None,
                prior_fills: totals,
            };

            previous_orders.push(report.venue_order_id);
            bindings.push((placement, terms, report.venue_order_id, report.ts_accepted));
            totals = totals.add_order(successor, size_precision)?;
            quantities.push((report.venue_order_id, report.filled_qty));
            final_report = report;
        }

        let mut report = final_report;
        report.client_order_id = Some(cid);
        let venue_order_ids: Vec<_> = quantities.iter().map(|&(id, _)| id).collect();

        let fills = if totals.quantity.is_zero() {
            Vec::new()
        } else {
            client
                .collect_order_fills(
                    instrument_id,
                    Some(order.order_side()),
                    Some(cid),
                    &venue_order_ids,
                )
                .await?
        };

        Ok(ReplacementHistory {
            old_id,
            previous_orders,
            prior,
            quantities,
            bindings,
            report,
            fills,
        })
    }

    pub(super) fn finish_replacement(
        &self,
        client: &SpotReportClient,
        order: &OrderAny,
        collected: CollectedReplacement,
    ) -> anyhow::Result<FinishedReplacement> {
        if matches!(collected.recovery, ReplacementRecovery::Unchanged) {
            return Ok(FinishedReplacement::default());
        }

        let cid = order.client_order_id();
        let _guard = client.lifecycle_lock.lock();
        anyhow::ensure!(
            !self.is_terminal(&cid) && !self.attempts.contains_key(&cid),
            "Binance Spot order {cid} changed during replacement recovery",
        );

        let deferred = self.deferred_order_state(cid);
        if !collected.matches_deferred(deferred) {
            if deferred.is_none()
                && let Some(id) = collected.recovered_order_id()
                && self.is_current_replacement(cid, order.instrument_id(), id)
            {
                return Ok(FinishedReplacement {
                    replaced: collected.replaces_order(),
                    published: false,
                });
            }

            anyhow::bail!("Binance Spot order {cid} changed during replacement recovery");
        }

        match collected.recovery {
            ReplacementRecovery::Unchanged => Ok(FinishedReplacement::default()),
            ReplacementRecovery::Restored(_) => Ok(FinishedReplacement {
                replaced: true,
                published: false,
            }),
            ReplacementRecovery::Deferred { expected_successor } => {
                self.defer_replacement(order, false);
                anyhow::ensure!(
                    !expected_successor,
                    "Binance Spot replacement for {cid} is not visible"
                );
                Ok(FinishedReplacement::default())
            }
            ReplacementRecovery::History { history, defer } => {
                if defer {
                    self.defer_replacement(order, false);
                }

                let replaced = !history.bindings.is_empty();
                let published = self.apply_replacement_history(client, order, *history)?;
                Ok(FinishedReplacement {
                    replaced,
                    published,
                })
            }
        }
    }

    fn deferred_order_state(&self, cid: ClientOrderId) -> Option<DeferredOrderState> {
        self.deferred_replacements
            .get(&cid)
            .map(|entry| DeferredOrderState {
                venue_order_id: entry.order.venue_order_id(),
                cancel_only: entry.cancel_only,
                canceled: entry.canceled,
            })
    }

    fn apply_replacement_history(
        &self,
        client: &SpotReportClient,
        order: &OrderAny,
        history: ReplacementHistory,
    ) -> anyhow::Result<bool> {
        let ReplacementHistory {
            old_id,
            previous_orders,
            prior,
            quantities,
            bindings,
            mut report,
            mut fills,
        } = history;
        let cid = order.client_order_id();
        let instrument_id = order.instrument_id();
        let ts_init = report.ts_init;
        let venue_order_ids = quantities.iter().map(|&(id, _)| id).collect();
        self.merge_replacement_fills(&report, order, &quantities, &mut fills)?;

        if bindings.is_empty() {
            if !self.recovering_replacement(cid) {
                return Ok(false);
            }

            self.projections.lock().insert(
                cid,
                FillProjection {
                    instrument_id,
                    venue_order_id: old_id,
                    previous_orders,
                    fills: prior,
                    known_filled_qty: order.filled_qty().saturating_sub(prior.quantity),
                    known_trade_ids: order.trade_ids().into_iter().copied().collect(),
                },
            );
        } else if self
            .projection(cid, instrument_id, report.venue_order_id)
            .is_none()
        {
            let attempt =
                ReplacementAttempt::new(cid, instrument_id, order.strategy_id(), None, old_id);

            for (mut placement, terms, venue_order_id, ts_event) in bindings {
                self.publish_replacement(
                    cid,
                    &attempt,
                    &mut placement,
                    terms,
                    venue_order_id,
                    &client.emitter,
                    ts_event,
                    ts_init,
                );
            }
        } else if !self.recovering_replacement(cid) {
            return Ok(false);
        }

        self.deferred_replacements.remove(&cid);
        normalize_spot_order_status_report(&mut report, client.config.treat_expired_as_canceled);
        self.project_report(&mut report);
        let mut projections = self.projections.lock();
        projections.queued_recoveries.insert(
            cid,
            QueuedRecovery {
                instrument_id,
                current_id: report.venue_order_id,
                venue_order_ids,
                trade_ids: fills.iter().map(|fill| fill.trade_id).collect(),
            },
        );

        drop(projections);
        self.record_replacement_fills(cid, &fills);
        client.emitter.send_order_with_fills(report, fills);
        Ok(true)
    }

    pub(super) fn defer_replacement(&self, order: &OrderAny, cancel_only: bool) {
        let mut deferred = self
            .deferred_replacements
            .entry(order.client_order_id())
            .or_insert_with(|| DeferredReplacement {
                order: order.clone(),
                cancel_only: false,
                canceled: None,
                fills: IndexMap::new(),
                recovery_task: None,
                recheck: false,
            });

        deferred.cancel_only |= cancel_only;
    }

    pub(super) fn defer_fill(&self, cid: ClientOrderId, fill: FillReport) -> bool {
        if let Some(mut deferred) = self.deferred_replacements.get_mut(&cid)
            && deferred.order.instrument_id() == fill.instrument_id
            && deferred.order.order_side() == fill.order_side
            && let indexmap::map::Entry::Vacant(entry) = deferred.fills.entry(fill.trade_id)
        {
            entry.insert(fill);
            return true;
        }

        false
    }

    pub(super) fn spawn_deferred_recovery(
        &self,
        cid: ClientOrderId,
        tasks: &TaskSpawner,
        recover: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), TaskSpawnError> {
        let Some(mut deferred) = self.deferred_replacements.get_mut(&cid) else {
            return Ok(());
        };

        if deferred
            .recovery_task
            .as_ref()
            .is_some_and(TaskRef::is_active)
        {
            deferred.recheck = true;
            return Ok(());
        }

        deferred.recheck = false;
        deferred.recovery_task = Some(tasks.spawn_named("binance-spot-recover-order", recover)?);
        Ok(())
    }

    pub(super) fn recheck_deferred_recovery(&self, cid: ClientOrderId) -> bool {
        let Some(mut deferred) = self.deferred_replacements.get_mut(&cid) else {
            return false;
        };

        if std::mem::take(&mut deferred.recheck) {
            return true;
        }

        deferred.recovery_task = None;
        false
    }

    fn merge_replacement_fills(
        &self,
        report: &OrderStatusReport,
        order: &OrderAny,
        quantities: &[(VenueOrderId, Quantity)],
        fills: &mut Vec<FillReport>,
    ) -> anyhow::Result<()> {
        let cid = order.client_order_id();
        if let Some(deferred) = self.deferred_replacements.get(&cid) {
            if let Some(canceled) = deferred.canceled.map(|entry| entry.venue_order_id) {
                anyhow::ensure!(
                    quantities.iter().any(|(id, _)| *id == canceled)
                        && (report.venue_order_id != canceled
                            || report.order_status == super::OrderStatus::Canceled),
                    "Binance Spot cancellation for {canceled} is not visible in order history",
                );
            }

            for fill in deferred.fills.values() {
                anyhow::ensure!(
                    quantities.iter().any(|(id, _)| *id == fill.venue_order_id),
                    "Binance Spot fill {} has an unresolved venue order ID",
                    fill.trade_id,
                );

                if !fills.iter().any(|known| known.trade_id == fill.trade_id) {
                    fills.push(fill.clone());
                }
            }
        }

        for &(id, expected) in quantities {
            let total: Decimal = fills
                .iter()
                .filter(|fill| fill.venue_order_id == id)
                .map(|fill| fill.last_qty.as_decimal())
                .sum();
            anyhow::ensure!(
                total >= expected.as_decimal(),
                "Binance Spot replacement trades have not reached the confirmed quantity for {id}",
            );
        }

        fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id));
        Ok(())
    }

    pub(super) fn deferred_replacement(&self, cid: ClientOrderId) -> Option<OrderAny> {
        self.deferred_replacements
            .get(&cid)
            .map(|entry| entry.order.clone())
    }

    pub(super) fn confirm_deferred_cancel(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
        from_stream: bool,
        cancel_id: Option<&str>,
    ) -> bool {
        let Some(mut deferred) = self.deferred_replacements.get_mut(&cid) else {
            return false;
        };

        if deferred.order.instrument_id() != instrument_id {
            return false;
        }

        if let Some(cancel_id) = cancel_id.filter(|id| id.starts_with(REPLACEMENT_CANCEL_PREFIX))
            && (!deferred.cancel_only
                || deferred.order.venue_order_id() != Some(venue_order_id)
                || cancel_id != replacement_cancel_id(cid, venue_order_id))
        {
            return false;
        }

        let cancel_id = cancel_id.filter(|id| !id.is_empty()).map(ustr::Ustr::from);
        let previous = deferred.canceled;
        if previous.is_none_or(|id| {
            let current_id = id.venue_order_id.as_str().parse::<i64>().ok();
            let confirmed_id = venue_order_id.as_str().parse::<i64>().ok();
            (current_id, !id.from_stream) < (confirmed_id, !from_stream)
        }) {
            deferred.canceled = Some(DeferredCancellation {
                venue_order_id,
                from_stream,
                cancel_client_order_id: cancel_id.or_else(|| {
                    previous
                        .filter(|id| id.venue_order_id == venue_order_id)
                        .and_then(|id| id.cancel_client_order_id)
                }),
            });
        } else if let Some(evidence) = deferred.canceled.as_mut()
            && evidence.venue_order_id == venue_order_id
            && evidence.cancel_client_order_id.is_none()
        {
            evidence.cancel_client_order_id = cancel_id;
        }

        true
    }

    pub(super) fn recovering_replacement(&self, cid: ClientOrderId) -> bool {
        self.deferred_replacements.contains_key(&cid)
    }

    pub(super) fn replacement_history_complete(
        &self,
        unresolved: &AHashSet<(InstrumentId, VenueOrderId)>,
    ) -> bool {
        unresolved.is_empty()
            && !self
                .deferred_replacements
                .iter()
                .any(|entry| entry.canceled.is_some() || !entry.fills.is_empty())
    }

    pub(super) fn pending_recovery_orders(
        &self,
        cache: &Cache,
    ) -> HashMap<(InstrumentId, VenueOrderId), (ClientOrderId, VenueOrderId)> {
        let mut projections = self.projections.lock();
        let mut bindings = HashMap::new();

        for (&cid, projection) in &projections.active {
            let Some(order) = cache
                .order(&cid)
                .filter(|order| order.instrument_id() == projection.instrument_id)
            else {
                continue;
            };

            if order.venue_order_id() == Some(projection.venue_order_id) {
                continue;
            }

            for &id in projection
                .previous_orders
                .iter()
                .chain([&projection.venue_order_id])
            {
                bindings.insert(
                    (projection.instrument_id, id),
                    (cid, projection.venue_order_id),
                );
            }
        }

        projections.queued_recoveries.retain(|&cid, recovery| {
            let Some(order) = cache
                .order(&cid)
                .filter(|order| order.instrument_id() == recovery.instrument_id)
            else {
                return false;
            };

            let trade_ids = order.trade_ids();
            recovery.trade_ids.retain(|id| !trade_ids.contains(&id));

            if recovery.trade_ids.is_empty()
                && order.venue_order_ids().contains(&&recovery.current_id)
            {
                return false;
            }

            for &id in &recovery.venue_order_ids {
                bindings
                    .entry((recovery.instrument_id, id))
                    .or_insert((cid, recovery.current_id));
            }

            true
        });

        bindings
    }

    pub(super) fn register_replacement(
        self: &Arc<Self>,
        command: &ModifyOrder,
        venue_order_id: VenueOrderId,
    ) -> Option<FinishReplacement> {
        let client_order_id = command.client_order_id;

        let Entry::Vacant(entry) = self.attempts.entry(client_order_id) else {
            return None;
        };

        let attempt = Arc::new(ReplacementAttempt::new(
            client_order_id,
            command.instrument_id,
            command.strategy_id,
            Some(command.command_id),
            venue_order_id,
        ));

        entry.insert(attempt.clone());
        Some(FinishReplacement {
            attempt,
            state: self.clone(),
            client_order_id,
        })
    }

    pub(super) fn interrupt_replacement(
        &self,
        client_order_id: ClientOrderId,
    ) -> Option<Arc<ReplacementAttempt>> {
        let attempt = self.attempts.get(&client_order_id)?.clone();
        attempt.interrupted.store(true, Ordering::Relaxed);
        Some(attempt)
    }

    pub(super) fn observe_replacement_resolution(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
    ) {
        if let Some(attempt) = self.attempts.get(&cid)
            && attempt.instrument_id == instrument_id
            && venue_order_id == Some(attempt.venue_order_id)
        {
            attempt.resolved.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn interrupt_replacements(
        &self,
        instrument_id: InstrumentId,
    ) -> Vec<Arc<ReplacementAttempt>> {
        self.attempts
            .iter()
            .filter(|entry| entry.instrument_id == instrument_id)
            .filter_map(|entry| {
                entry.interrupted.store(true, Ordering::Relaxed);
                entry
                    .placement
                    .lock()
                    .is_some()
                    .then(|| entry.value().clone())
            })
            .collect()
    }

    pub(super) fn placement_wire_id(&self, client_order_id: ClientOrderId) -> Option<String> {
        let attempt = self.attempts.get(&client_order_id)?.clone();
        let placement = attempt.placement.lock();
        let (wire_id, _) = placement.as_ref()?.request.as_ref()?;
        Some(wire_id.clone())
    }

    pub(super) fn route_replacement_response(
        &self,
        message: BinanceSpotWsTradingMessage,
    ) -> Option<BinanceSpotWsTradingMessage> {
        use BinanceSpotWsTradingMessage::{
            AllOrdersCanceled, CancelRejected, OrderAccepted, OrderCanceled, OrderRejected,
            RequestFailed, RequestNotSent,
        };

        let request_id = match &message {
            OrderAccepted { request_id, .. }
            | OrderRejected { request_id, .. }
            | OrderCanceled { request_id, .. }
            | CancelRejected { request_id, .. }
            | AllOrdersCanceled { request_id, .. }
            | RequestNotSent { request_id, .. }
            | RequestFailed { request_id, .. } => request_id,
            _ => return Some(message),
        };

        let Some((_, response)) = self.responses.remove(request_id) else {
            return Some(message);
        };

        response.send(message).err()
    }

    pub(super) fn withhold_replacement_cancel(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        cancel_id: &str,
        ts_event: UnixNanos,
    ) -> bool {
        if self
            .projections
            .lock()
            .active
            .get(&client_order_id)
            .is_some_and(|projection| {
                projection.venue_order_id != venue_order_id
                    && projection.previous_orders.contains(&venue_order_id)
            })
        {
            return true;
        }

        let Some(attempt) = self.attempts.get(&client_order_id) else {
            return false;
        };

        if attempt.venue_order_id != venue_order_id {
            return false;
        }

        let matching_list = self
            .order_lists
            .get(&client_order_id)
            .is_some_and(|order| order.venue_order_id == venue_order_id);

        if !matching_list && attempt.cancel_id.as_deref() != Some(cancel_id) {
            return false;
        }

        let causation_id = (attempt.cancel_id.as_deref() == Some(cancel_id))
            .then_some(attempt.command_id)
            .flatten();
        *attempt.canceled_at.lock() = Some((ts_event, causation_id));
        true
    }

    pub(super) fn observe_replacement(
        &self,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        report: &BinanceSpotExecutionReport,
        emitter: &ExecutionEventEmitter,
        ts_init: UnixNanos,
    ) {
        let Some(attempt) = self
            .attempts
            .get(&client_order_id)
            .map(|attempt| attempt.clone())
        else {
            return;
        };

        let mut placement = attempt.placement.lock();

        let Some(placement) = placement.as_mut() else {
            return;
        };

        let Some((wire_id, terms)) = &placement.request else {
            return;
        };

        let terms = *terms;

        if wire_id != report.order_client_order_id()
            || placement.previous_orders.contains(&venue_order_id)
        {
            return;
        }

        match report.execution_type {
            BinanceSpotExecutionType::New
            | BinanceSpotExecutionType::Trade
            | BinanceSpotExecutionType::Expired
            | BinanceSpotExecutionType::Canceled
            | BinanceSpotExecutionType::TradePrevention => {
                let ts_event = super::parse_millis_or_init(
                    report.event_time,
                    "Spot replacement event time",
                    ts_init,
                );
                self.publish_replacement(
                    client_order_id,
                    &attempt,
                    placement,
                    terms,
                    venue_order_id,
                    emitter,
                    ts_event,
                    ts_init,
                );

                if attempt.finished.is_closed() {
                    self.attempts.remove(&client_order_id);
                }
            }
            _ => {}
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn publish_replacement(
        &self,
        client_order_id: ClientOrderId,
        attempt: &ReplacementAttempt,
        placement: &mut ReplacementPlacement,
        terms: ReplacementTerms,
        venue_order_id: VenueOrderId,
        emitter: &ExecutionEventEmitter,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) {
        if placement.venue_order_id.is_some() {
            return;
        }

        placement.venue_order_id = Some(venue_order_id);

        if self.record_order_update(
            client_order_id,
            venue_order_id,
            terms.quantity,
            terms.price.unwrap_or_else(|| Price::zero(0)),
            terms.trigger_price,
        ) != Some(true)
        {
            return;
        }

        self.projections.lock().insert(
            client_order_id,
            FillProjection {
                instrument_id: attempt.instrument_id,
                venue_order_id,
                previous_orders: placement.previous_orders.clone(),
                fills: placement.prior_fills,
                known_filled_qty: Quantity::zero(placement.prior_fills.quantity.precision),
                known_trade_ids: AHashSet::new(),
            },
        );

        self.order_lists.remove_if(&client_order_id, |_, list| {
            list.venue_order_id != venue_order_id
        });

        let updated = OrderUpdated::new(
            emitter.trader_id(),
            attempt.strategy_id,
            attempt.instrument_id,
            client_order_id,
            terms.quantity,
            UUID4::new(),
            ts_event,
            ts_init,
            placement.request.is_none(),
            Some(venue_order_id),
            Some(emitter.account_id()),
            terms.price,
            terms.trigger_price,
            None,
            false,
            attempt.command_id,
        );

        emitter.send_order_event(OrderEventAny::Updated(updated));
    }

    pub(super) fn is_current_replacement(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
    ) -> bool {
        self.current_replacement_id(cid, instrument_id) == Some(venue_order_id)
    }

    pub(super) fn current_replacement_id(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
    ) -> Option<VenueOrderId> {
        self.projections
            .lock()
            .active
            .get(&cid)
            .filter(|projection| projection.instrument_id == instrument_id)
            .map(|projection| projection.venue_order_id)
    }

    pub(super) fn record_replacement_fill(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
        trade_id: TradeId,
        quantity: Quantity,
    ) {
        let mut projections = self.projections.lock();
        if let Some(projection) = projections.active.get_mut(&cid)
            && projection.instrument_id == instrument_id
            && projection.venue_order_id == venue_order_id
            && let Some(total) = projection.known_filled_qty.checked_add(quantity)
            && projection.known_trade_ids.insert(trade_id)
        {
            projection.known_filled_qty = total;
        }
    }

    pub(super) fn record_replacement_fills(&self, cid: ClientOrderId, fills: &[FillReport]) {
        for fill in fills {
            self.record_replacement_fill(
                cid,
                fill.instrument_id,
                fill.venue_order_id,
                fill.trade_id,
                fill.last_qty,
            );
        }
    }

    pub(super) fn known_filled_qty_with(
        &self,
        report: &OrderStatusReport,
        trades: impl IntoIterator<Item = (TradeId, Quantity)>,
    ) -> Option<Decimal> {
        let cid = report.client_order_id?;
        let projections = self.projections.lock();
        let projection = projections.active.get(&cid)?;
        if projection.instrument_id != report.instrument_id
            || projection.venue_order_id != report.venue_order_id
        {
            return None;
        }

        let new_qty: Decimal = trades
            .into_iter()
            .filter(|(trade_id, _)| !projection.known_trade_ids.contains(trade_id))
            .map(|(_, qty)| qty.as_decimal())
            .sum();
        projection
            .known_filled_qty
            .as_decimal()
            .checked_add(new_qty)
    }

    pub(super) fn known_filled_qty(&self, report: &OrderStatusReport) -> Option<Quantity> {
        let cid = report.client_order_id?;
        let projections = self.projections.lock();
        let projection = projections.active.get(&cid)?;
        (projection.instrument_id == report.instrument_id
            && projection.venue_order_id == report.venue_order_id)
            .then_some(projection.known_filled_qty)
    }

    pub(super) fn replacement_predecessor_ids(
        &self,
        report: &OrderStatusReport,
    ) -> Option<Vec<VenueOrderId>> {
        let cid = report.client_order_id?;
        let projections = self.projections.lock();
        let projection = projections.active.get(&cid)?;
        (projection.instrument_id == report.instrument_id
            && projection.venue_order_id == report.venue_order_id)
            .then(|| projection.previous_orders.clone())
    }

    pub(super) fn pending_cancel_successor(
        &self,
        cid: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> Option<Arc<ReplacementAttempt>> {
        let attempt = self.attempts.get(&cid).map(|attempt| attempt.clone())?;

        let pending = attempt.placement.lock().as_ref().is_some_and(|placement| {
            placement.request.is_some()
                && venue_order_id != attempt.venue_order_id
                && !placement.previous_orders.contains(&venue_order_id)
                && placement
                    .venue_order_id
                    .is_none_or(|id| id == venue_order_id)
        });

        pending.then_some(attempt)
    }

    pub(super) fn bind_canceled_replacement(
        &self,
        attempt: &ReplacementAttempt,
        original_wire_id: &str,
        report: &OrderStatusReport,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        let cid = report
            .client_order_id
            .context("Missing Spot replacement client order ID")?;
        let venue_order_id = report.venue_order_id;
        let mut placement = attempt.placement.lock();
        let placement = placement
            .as_mut()
            .context("Missing pending Spot replacement")?;
        let (wire_id, terms) = placement
            .request
            .as_ref()
            .context("Missing Spot replacement request")?;

        anyhow::ensure!(
            original_wire_id == wire_id
                && report.instrument_id == attempt.instrument_id
                && venue_order_id != attempt.venue_order_id
                && !placement.previous_orders.contains(&venue_order_id)
                && report.quantity.checked_add(placement.prior_fills.quantity)
                    == Some(terms.quantity)
                && placement
                    .venue_order_id
                    .is_none_or(|id| id == venue_order_id),
            "Spot cancel acknowledgment did not match the pending replacement for {cid}",
        );
        let terms = *terms;

        self.publish_replacement(
            cid,
            attempt,
            placement,
            terms,
            venue_order_id,
            emitter,
            report.ts_last,
            report.ts_init,
        );
        self.attempts
            .remove_if(&cid, |_, current| std::ptr::eq(current.as_ref(), attempt));
        attempt.finished.close();
        Ok(())
    }

    pub(super) fn project_quantity(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
        quantity: Quantity,
    ) -> Option<Quantity> {
        match self.projection(cid, instrument_id, venue_order_id) {
            Some(prior) => quantity.checked_add(prior.quantity),
            None => Some(quantity),
        }
    }

    pub(super) fn reconcile_status(
        &self,
        report: &mut OrderStatusReport,
        emitter: &ExecutionEventEmitter,
    ) -> bool {
        if self.withholds_cancel(report) {
            return false;
        }

        if let Some(cid) = report.client_order_id {
            self.observe_status(cid, report, emitter);

            if self.recovering_replacement(cid) {
                return false;
            }
        }

        self.project_report(report);
        true
    }

    pub(super) fn withholds_cancel(&self, report: &OrderStatusReport) -> bool {
        report.order_status == super::OrderStatus::Canceled
            && (self.attempts.iter().any(|attempt| {
                attempt.instrument_id == report.instrument_id
                    && attempt.venue_order_id == report.venue_order_id
            }) || self.projections.lock().active.values().any(|projection| {
                projection.instrument_id == report.instrument_id
                    && projection.venue_order_id != report.venue_order_id
                    && projection.previous_orders.contains(&report.venue_order_id)
            }))
    }

    fn observe_status(
        &self,
        cid: ClientOrderId,
        report: &OrderStatusReport,
        emitter: &ExecutionEventEmitter,
    ) {
        let Some(attempt) = self.attempts.get(&cid).map(|attempt| attempt.clone()) else {
            return;
        };

        let mut placement = attempt.placement.lock();

        let Some(placement) = placement.as_mut() else {
            return;
        };

        if report.client_order_id != Some(cid)
            || report.instrument_id != attempt.instrument_id
            || report.order_status == super::OrderStatus::Rejected
            || report.venue_order_id == attempt.venue_order_id
            || placement.previous_orders.contains(&report.venue_order_id)
            || self.is_terminal(&cid)
        {
            return;
        }

        let Some(quantity) = report.quantity.checked_add(placement.prior_fills.quantity) else {
            return;
        };

        let Some((_, terms)) = placement
            .request
            .as_ref()
            .filter(|(_, terms)| terms.quantity == quantity)
        else {
            return;
        };

        let terms = *terms;

        self.publish_replacement(
            cid,
            &attempt,
            placement,
            terms,
            report.venue_order_id,
            emitter,
            report.ts_accepted,
            report.ts_init,
        );

        if attempt.finished.is_closed() {
            self.attempts.remove(&cid);
        }
    }

    pub(super) fn project_report(&self, report: &mut OrderStatusReport) {
        let projections = self.projections.lock();

        let matches_report = |projection: &FillProjection| {
            projection.instrument_id == report.instrument_id
                && projection.venue_order_id == report.venue_order_id
        };

        let active = report
            .client_order_id
            .and_then(|cid| projections.active.get_key_value(&cid))
            .filter(|(_, projection)| matches_report(projection));

        let active = active.or_else(|| {
            if report.order_status.is_closed() {
                projections
                    .active
                    .iter()
                    .find(|(_, projection)| matches_report(projection))
            } else {
                None
            }
        });

        let prior = active
            .map(|(cid, projection)| {
                report.client_order_id = Some(*cid);
                projection.fills
            })
            .or_else(|| {
                projections
                    .retired
                    .get(&(report.instrument_id, report.venue_order_id))
                    .copied()
            });

        drop(projections);

        let Some(prior) = prior else {
            return;
        };

        let qty = report.filled_qty.as_decimal();
        let prior_qty = prior.quantity.as_decimal();
        let avg_px = if qty.is_zero() {
            prior.quote.checked_div(prior_qty)
        } else {
            report
                .avg_px
                .and_then(|avg| avg.checked_mul(qty))
                .and_then(|quote| quote.checked_add(prior.quote))
                .and_then(|quote| quote.checked_div(qty + prior_qty))
        };

        if let (Some(quantity), Some(filled_qty)) = (
            report.quantity.checked_add(prior.quantity),
            report.filled_qty.checked_add(prior.quantity),
        ) {
            report.quantity = quantity;
            report.filled_qty = filled_qty;
            report.avg_px = avg_px;
        }
    }

    fn projection(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
    ) -> Option<ReplacementFills> {
        let projections = self.projections.lock();
        projections
            .active
            .get(&cid)
            .filter(|projection| {
                projection.instrument_id == instrument_id
                    && projection.venue_order_id == venue_order_id
            })
            .map(|projection| projection.fills)
            .or_else(|| {
                projections
                    .retired
                    .get(&(instrument_id, venue_order_id))
                    .copied()
            })
    }

    pub(super) fn cleanup_terminal(&self, cid: ClientOrderId) {
        self.projections.lock().retire(cid);
        self.orders.cleanup_terminal(cid);
    }

    pub(super) fn restore_terminal_fills(
        &self,
        reports: &IndexMap<VenueOrderId, OrderStatusReport>,
        fills: &[FillReport],
    ) {
        self.orders.restore_terminal_fills(reports, fills);
        let mut projections = self.projections.lock();

        for report in reports
            .values()
            .filter(|report| report.order_status.is_closed())
        {
            if let Some(cid) = report.client_order_id.filter(|cid| self.is_terminal(cid)) {
                projections.retire(cid);
            }
        }
    }

    async fn ws_response(
        &self,
        request_id: String,
        send: impl Future<Output = super::super::websocket::trading::error::BinanceWsApiResult<()>>,
    ) -> Result<BinanceSpotWsTradingMessage, CommandFailure> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.responses.insert(request_id.clone(), tx);

        let registration = WsResponseRegistration {
            responses: &self.responses,
            request_id,
        };

        send.await
            .map_err(|e| CommandFailure::NotSent(e.to_string()))?;
        let result = tokio::time::timeout(WS_REPLACEMENT_RESPONSE_TIMEOUT, rx).await;
        drop(registration);

        match result {
            Ok(Ok(response)) => Ok(response),
            _ => Err(CommandFailure::Ambiguous(
                "No WebSocket replacement response".into(),
            )),
        }
    }
}

struct WsResponseRegistration<'a> {
    responses: &'a DashMap<String, tokio::sync::oneshot::Sender<BinanceSpotWsTradingMessage>>,
    request_id: String,
}

impl Drop for WsResponseRegistration<'_> {
    fn drop(&mut self) {
        self.responses.remove(&self.request_id);
    }
}

#[derive(Debug)]
pub(super) struct ReplacementAttempt {
    instrument_id: InstrumentId,
    strategy_id: StrategyId,
    command_id: Option<UUID4>,
    venue_order_id: VenueOrderId,
    cancel_id: Option<String>,
    canceled_at: Mutex<Option<(UnixNanos, Option<UUID4>)>>,
    placement: Mutex<Option<ReplacementPlacement>>,
    interrupted: AtomicBool,
    resolved: AtomicBool,
    finished: tokio::sync::Semaphore,
}

impl ReplacementAttempt {
    fn new(
        client_order_id: ClientOrderId,
        instrument_id: InstrumentId,
        strategy_id: StrategyId,
        command_id: Option<UUID4>,
        venue_order_id: VenueOrderId,
    ) -> Self {
        Self {
            instrument_id,
            strategy_id,
            command_id,
            venue_order_id,
            cancel_id: command_id.map(|_| replacement_cancel_id(client_order_id, venue_order_id)),
            canceled_at: Mutex::new(None),
            placement: Mutex::new(None),
            interrupted: AtomicBool::new(false),
            resolved: AtomicBool::new(false),
            finished: tokio::sync::Semaphore::new(0),
        }
    }

    pub(super) async fn wait(&self) {
        let _ = self.finished.acquire().await;
    }

    pub(super) fn cancel_params(&self, symbol: &str) -> Option<CancelOrderParams> {
        let placement = self.placement.lock();
        let venue_order_id = match placement.as_ref() {
            None => self.venue_order_id,
            Some(placement) => match placement.venue_order_id {
                Some(id) => id,
                None => {
                    let (wire_id, _) = placement.request.as_ref()?;
                    return Some(CancelOrderParams::by_client_order_id(
                        symbol,
                        wire_id.clone(),
                    ));
                }
            },
        };

        let venue_order_id = venue_order_id.as_str().parse::<i64>().ok()?;
        Some(CancelOrderParams::by_order_id(symbol, venue_order_id))
    }
}

pub(super) struct FinishReplacement {
    attempt: Arc<ReplacementAttempt>,
    state: Arc<SpotDispatchState>,
    client_order_id: ClientOrderId,
}

impl Drop for FinishReplacement {
    fn drop(&mut self) {
        self.attempt.finished.close();
        let resolved = self
            .attempt
            .placement
            .lock()
            .as_ref()
            .is_none_or(|placement| placement.venue_order_id.is_some());

        if resolved {
            self.state
                .attempts
                .remove_if(&self.client_order_id, |_, attempt| {
                    Arc::ptr_eq(attempt, &self.attempt)
                });
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ReplacementFills {
    quantity: Quantity,
    quote: Decimal,
}

impl ReplacementFills {
    fn add_order(self, order: &BinanceOrderResponse, size_precision: u8) -> anyhow::Result<Self> {
        self.add_executed(
            size_precision,
            order.orig_qty_mantissa,
            order.executed_qty_mantissa,
            order.qty_exponent,
            order.cummulative_quote_qty_mantissa,
            order.price_exponent,
        )
    }

    fn add_executed(
        self,
        size_precision: u8,
        orig_qty: i64,
        executed_qty: i64,
        qty_exponent: i8,
        quote_qty: i64,
        price_exponent: i8,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (0..=orig_qty).contains(&executed_qty),
            "Invalid executed quantity in Binance Spot order response",
        );
        let value = sbe_mantissa_to_decimal(executed_qty, qty_exponent)?;
        let filled = Quantity::from_decimal_dp(value, size_precision)?;
        anyhow::ensure!(
            filled.as_decimal() == value,
            "Inexact executed quantity in Binance Spot order response"
        );
        let quantity = self
            .quantity
            .checked_add(filled)
            .ok_or_else(|| anyhow::anyhow!("Replacement fill quantity overflow"))?;

        let quote = if quote_qty < 0 {
            self.quote
        } else {
            let quote = decode_cumulative_quote(quote_qty, price_exponent, qty_exponent)?;
            self.quote
                .checked_add(quote)
                .context("Replacement cumulative quote quantity overflow")?
        };

        Ok(Self { quantity, quote })
    }
}

#[derive(Debug)]
struct ReplacementPlacement {
    previous_orders: Vec<VenueOrderId>,
    request: Option<(String, ReplacementTerms)>,
    venue_order_id: Option<VenueOrderId>,
    prior_fills: ReplacementFills,
    ws_request_id: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct ReplacementTerms {
    quantity: Quantity,
    price: Option<Price>,
    trigger_price: Option<Price>,
}

impl SpotReportClient {
    pub(super) fn finish_late_placement_failure(&self, request_id: &str) -> bool {
        let Some((cid, attempt)) = self.placement_for_ws_request(request_id) else {
            return false;
        };

        if let Some((ts_event, causation_id)) = *attempt.canceled_at.lock() {
            self.dispatch_state.attempts.remove(&cid);
            *attempt.placement.lock() = None;
            attempt.finished.close();

            if !self.dispatch_state.is_terminal(&cid) {
                self.close_replacement_predecessor(cid, &attempt, ts_event, causation_id);
            }
        }

        true
    }

    fn placement_for_ws_request(
        &self,
        request_id: &str,
    ) -> Option<(ClientOrderId, Arc<ReplacementAttempt>)> {
        self.dispatch_state.attempts.iter().find_map(|entry| {
            let matches = entry.placement.lock().as_ref().is_some_and(|placement| {
                placement.ws_request_id.as_deref() == Some(request_id)
                    && placement.venue_order_id.is_none()
            });

            matches.then(|| (*entry.key(), entry.value().clone()))
        })
    }

    pub(super) fn finish_late_placement_success(
        &self,
        request_id: &str,
        response: &BinanceNewOrderResponse,
        tasks: &TaskSpawner,
    ) -> bool {
        let cid = if let Some((cid, attempt)) = self.placement_for_ws_request(request_id) {
            if !self.bind_placement(
                cid,
                &attempt,
                response.order_id,
                &response.symbol,
                &response.client_order_id,
                response.transact_time,
            ) {
                return true;
            }

            cid
        } else {
            let Ok(cid) =
                decode_client_order_id(&response.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
            else {
                return false;
            };

            let instrument =
                InstrumentId::new(response.symbol.as_str().into(), *super::BINANCE_VENUE);
            let venue = VenueOrderId::new(response.order_id.to_string());

            if !self
                .dispatch_state
                .is_current_replacement(cid, instrument, venue)
            {
                return false;
            }

            cid
        };

        match self.placement_ack_status(cid, response) {
            Ok(Some(report)) => self.spawn_confirmed_order(report, tasks),
            Ok(None) => {}
            Err(e) => log::warn!("Could not reconcile Spot placement for {cid}: {e}"),
        }

        true
    }

    fn placement_ack_status(
        &self,
        cid: ClientOrderId,
        response: &BinanceNewOrderResponse,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        if !placement_status_needs_reconciliation(response.status, response.executed_qty_mantissa) {
            return Ok(None);
        }

        anyhow::ensure!(
            response.orig_qty_mantissa > 0
                && (0..=response.orig_qty_mantissa).contains(&response.executed_qty_mantissa),
            "Invalid Binance Spot placement quantities for {cid}",
        );
        let instrument = self
            .http_client
            .get_instrument(&response.symbol.as_str().into())
            .context("Missing instrument for Binance Spot replacement")?;
        let mut report = parse_new_order_response_sbe(
            response,
            self.account_id,
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            self.clock.get_time_ns(),
        )?;
        report.client_order_id = Some(cid);
        normalize_spot_order_status_report(&mut report, self.config.treat_expired_as_canceled);
        Ok(Some(report))
    }

    fn bind_placement(
        &self,
        cid: ClientOrderId,
        attempt: &ReplacementAttempt,
        order_id: i64,
        symbol: &str,
        client_order_id: &str,
        time: i64,
    ) -> bool {
        let mut placement = attempt.placement.lock();

        let Some(placement) = placement.as_mut() else {
            return false;
        };

        let Some((wire_id, terms)) = &placement.request else {
            return false;
        };

        let terms = *terms;

        let venue_order_id = VenueOrderId::new(order_id.to_string());

        if order_id < 0
            || symbol != attempt.instrument_id.symbol.as_str()
            || client_order_id != wire_id
            || placement.previous_orders.contains(&venue_order_id)
            || placement
                .venue_order_id
                .is_some_and(|id| id != venue_order_id)
        {
            return false;
        }

        let ts_init = self.clock.get_time_ns();
        let ts_event = parse_micros_or_init(time, "Spot replacement place time", ts_init);

        if !self.dispatch_state.is_terminal(&cid) {
            self.dispatch_state.publish_replacement(
                cid,
                attempt,
                placement,
                terms,
                venue_order_id,
                &self.emitter,
                ts_event,
                ts_init,
            );
        }

        self.dispatch_state
            .attempts
            .remove_if(&cid, |_, current| std::ptr::eq(current.as_ref(), attempt));
        attempt.finished.close();
        true
    }

    fn close_replacement_predecessor(
        &self,
        cid: ClientOrderId,
        attempt: &ReplacementAttempt,
        ts_event: UnixNanos,
        causation_id: Option<UUID4>,
    ) {
        let canceled = self
            .dispatch_state
            .reject_replace(cid, causation_id)
            .unwrap_or_else(|| {
                OrderCanceled::new(
                    self.emitter.trader_id(),
                    attempt.strategy_id,
                    attempt.instrument_id,
                    cid,
                    UUID4::new(),
                    ts_event,
                    self.clock.get_time_ns(),
                    false,
                    Some(attempt.venue_order_id),
                    Some(self.emitter.account_id()),
                    None,
                    causation_id,
                )
            });

        self.dispatch_state.cleanup_terminal(cid);
        self.emitter
            .send_order_event(OrderEventAny::Canceled(canceled));
    }

    pub(super) fn prepare_replacement_cancel(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        response: &BinanceCancelOrderResponse,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let venue_order_id = VenueOrderId::new(response.order_id.to_string());
        let current =
            self.dispatch_state
                .is_current_replacement(cid, instrument_id, venue_order_id);

        let attempt = self
            .dispatch_state
            .attempts
            .get(&cid)
            .map(|attempt| attempt.clone());

        let pending = attempt.as_ref().filter(|attempt| {
            attempt
                .placement
                .lock()
                .as_ref()
                .is_some_and(|placement| placement.request.is_some())
        });

        if !current && pending.is_none() {
            return Ok(None);
        }

        let report = self.canceled_replacement_report(cid, instrument_id, response)?;

        if !current && let Some(attempt) = pending {
            self.dispatch_state.bind_canceled_replacement(
                attempt,
                &response.orig_client_order_id,
                &report,
                &self.emitter,
            )?;
        }

        Ok(Some(report))
    }

    fn canceled_replacement_report(
        &self,
        cid: ClientOrderId,
        instrument_id: InstrumentId,
        response: &BinanceCancelOrderResponse,
    ) -> anyhow::Result<OrderStatusReport> {
        anyhow::ensure!(
            response.status == SbeOrderStatus::Canceled
                && response.order_id >= 0
                && response.symbol == instrument_id.symbol.as_str()
                && decode_client_order_id(
                    &response.orig_client_order_id,
                    BINANCE_NAUTILUS_SPOT_BROKER_ID
                )? == cid
                && (0..=response.orig_qty_mantissa).contains(&response.executed_qty_mantissa),
            "Spot cancel acknowledgment did not match the requested replacement for {cid}",
        );
        let instrument = self
            .http_client
            .get_instrument(&instrument_id.symbol.inner())
            .context("Missing instrument for Spot replacement cancellation")?;
        let venue_order_id = VenueOrderId::new(response.order_id.to_string());
        let (executed, avg_px) = cancel_execution(response)?;
        let orig_qty = sbe_mantissa_to_decimal(response.orig_qty_mantissa, response.qty_exponent)?;
        let ts_init = self.clock.get_time_ns();
        let ts_event = parse_micros_or_init(
            response.transact_time,
            "Spot replacement cancel time",
            ts_init,
        );

        let mut report = OrderStatusReport::new(
            self.account_id,
            instrument_id,
            Some(cid),
            venue_order_id,
            map_order_side_sbe(response.side),
            map_order_type_sbe(response.order_type)?,
            map_time_in_force_sbe(response.time_in_force)?,
            OrderStatus::Canceled,
            Quantity::from_decimal_dp(orig_qty, instrument.size_precision())?,
            Quantity::from_decimal_dp(executed, instrument.size_precision())?,
            UnixNanos::default(),
            ts_event,
            ts_init,
            None,
        );

        report.avg_px = avg_px;
        Ok(report)
    }
}

pub(super) struct ReplaceOrder {
    pub(super) command: ModifyOrder,
    pub(super) order: OrderAny,
    pub(super) previous_orders: Vec<VenueOrderId>,
    pub(super) quantity: Quantity,
    pub(super) display_qty: Option<Quantity>,
    pub(super) size_precision: u8,
    pub(super) price: Option<Price>,
    pub(super) trigger_price: Option<Price>,
    pub(super) params: NewOrderParams,
    pub(super) placement_deadline: tokio::time::Instant,
    pub(super) client: SpotReportClient,
    pub(super) tasks: TaskSpawner,
    pub(super) ws_client: Option<BinanceSpotWsTradingClient>,
}

impl ReplaceOrder {
    pub(super) async fn run(mut self, finish: FinishReplacement) {
        let attempt = &finish.attempt;
        let prior_fills = match self.prior_fills(attempt.venue_order_id).await {
            Ok(fills) => fills,
            Err(e) => {
                self.finish(attempt, Some(CommandFailure::NotSent(e.to_string())));
                return;
            }
        };

        let response = match self.cancel(attempt).await {
            Ok(response) => response,
            Err(CommandFailure::Ambiguous(reason)) => {
                self.recover_cancel(attempt, prior_fills, &reason).await;
                return;
            }
            Err(failure) => {
                self.finish(attempt, Some(failure));
                return;
            }
        };

        let ts_init = self.client.clock.get_time_ns();
        let ts_event = parse_micros_or_init(
            response.transact_time,
            "Spot replacement cancel time",
            ts_init,
        );
        *attempt.canceled_at.lock() = Some((ts_event, attempt.command_id));

        let fills = match prior_fills.add_executed(
            self.size_precision,
            response.orig_qty_mantissa,
            response.executed_qty_mantissa,
            response.qty_exponent,
            response.cummulative_quote_qty_mantissa,
            response.price_exponent,
        ) {
            Ok(fills) => fills,
            Err(e) => {
                self.finish(attempt, Some(CommandFailure::NotSent(e.to_string())));
                return;
            }
        };

        if let Err(e) = self.publish_missing_fills(fills.quantity).await {
            self.defer_cancel(attempt, &e.to_string());
            return;
        }

        let remainder = self.quantity.saturating_sub(fills.quantity);
        if remainder.is_zero() {
            self.finish(attempt, None);
            return;
        }

        let placement = ReplacementPlacement {
            previous_orders: std::mem::take(&mut self.previous_orders),
            request: Some((
                response.orig_client_order_id.clone(),
                ReplacementTerms {
                    quantity: self.quantity,
                    price: self.price,
                    trigger_price: self.trigger_price,
                },
            )),
            venue_order_id: None,
            ws_request_id: None,
            prior_fills: fills,
        };

        {
            let _lock = self.client.lifecycle_lock.lock();

            if !attempt.interrupted.load(Ordering::Relaxed)
                && !attempt.resolved.load(Ordering::Relaxed)
                && tokio::time::Instant::now() < self.placement_deadline
                && !self
                    .client
                    .dispatch_state
                    .is_terminal(&self.command.client_order_id)
            {
                self.client
                    .dispatch_state
                    .begin_replace(self.command.client_order_id, attempt.venue_order_id);
                *attempt.placement.lock() = Some(placement);
            }
        }

        if attempt.placement.lock().is_none() {
            self.finish(attempt, None);
            return;
        }

        self.params.quantity = Some(remainder.to_string());
        self.params.iceberg_qty = self
            .display_qty
            .filter(|qty| *qty < remainder)
            .map(|qty| qty.to_string());
        self.params.new_client_order_id = Some(response.orig_client_order_id);

        match self.place(attempt).await {
            Ok(response) => self.confirm_placement_ack(attempt, &response).await,
            Err(CommandFailure::Ambiguous(reason)) => {
                self.recover_placement(attempt, &reason).await;
            }
            Err(failure) => self.finish(attempt, Some(failure)),
        }
    }

    async fn confirm_placement_ack(
        &self,
        attempt: &ReplacementAttempt,
        response: &BinanceNewOrderResponse,
    ) {
        if !self.complete_placement(
            attempt,
            response.order_id,
            &response.symbol,
            &response.client_order_id,
            response.transact_time,
        ) {
            self.recover_placement(attempt, "Unexpected placement response")
                .await;
            return;
        }

        match self
            .client
            .placement_ack_status(self.command.client_order_id, response)
        {
            Ok(Some(report)) => self.client.publish_confirmed_order(report).await,
            Ok(None) => {}
            Err(e) => log::warn!(
                "Could not reconcile Spot placement for {}: {e}",
                self.command.client_order_id
            ),
        }
    }

    async fn recover_cancel(
        &self,
        attempt: &ReplacementAttempt,
        prior_fills: ReplacementFills,
        reason: &str,
    ) {
        let cid = self.order.client_order_id();

        let recovered = async {
            let order_id = attempt.venue_order_id.as_str().parse::<i64>()?;
            let symbol = self.command.instrument_id.symbol.as_str();
            let response = self
                .client
                .http_client
                .inner()
                .query_order_exact(symbol, Some(order_id), None)
                .await?;
            anyhow::ensure!(
                response.order_id == order_id
                    && response.symbol == symbol
                    && matches!(
                        response.status,
                        SbeOrderStatus::Canceled | SbeOrderStatus::Filled
                    )
                    && (Some(response.client_order_id.as_str()) == attempt.cancel_id.as_deref()
                        || decode_client_order_id(
                            &response.client_order_id,
                            BINANCE_NAUTILUS_SPOT_BROKER_ID
                        )
                        .is_ok_and(|id| id == cid)),
                "Binance Spot cancellation for {} is unconfirmed",
                attempt.venue_order_id,
            );
            let ts_init = self.client.clock.get_time_ns();
            let ts_event = parse_micros_or_init(
                response.update_time,
                "Spot replacement cancel time",
                ts_init,
            );
            let executed = prior_fills.add_order(&response, self.size_precision)?;
            let canceled = response.status == SbeOrderStatus::Canceled;
            if canceled {
                let causation_id = (Some(response.client_order_id.as_str())
                    == attempt.cancel_id.as_deref())
                .then_some(attempt.command_id)
                .flatten();
                *attempt.canceled_at.lock() = Some((ts_event, causation_id));
            } else {
                anyhow::ensure!(
                    executed.quantity == self.order.quantity(),
                    "Filled Binance Spot order does not match its logical quantity",
                );
            }

            self.publish_missing_fills(executed.quantity).await?;
            Ok::<_, anyhow::Error>(canceled)
        }
        .await;

        match recovered {
            Ok(true) => self.finish(attempt, None),
            Ok(false) => {
                let _guard = self.client.lifecycle_lock.lock();
                self.client.dispatch_state.mark_terminal(cid);
                self.client.dispatch_state.cleanup_terminal(cid);
            }
            Err(e) => {
                let confirmed = attempt.canceled_at.lock().is_some();
                if confirmed {
                    self.defer_cancel(attempt, &e.to_string());
                } else {
                    self.client
                        .dispatch_state
                        .defer_replacement(&self.order, true);
                    log::warn!("Ambiguous Spot cancellation for {cid}: {reason}, lookup: {e}");
                }
            }
        }
    }

    fn defer_cancel(&self, attempt: &ReplacementAttempt, reason: &str) {
        let _lock = self.client.lifecycle_lock.lock();
        let state = &self.client.dispatch_state;
        let cid = self.order.client_order_id();
        state.defer_replacement(&self.order, true);
        state.confirm_deferred_cancel(
            cid,
            self.order.instrument_id(),
            attempt.venue_order_id,
            false,
            None,
        );
        log::warn!("Deferring Binance Spot replacement for {cid}: {reason}");
    }

    async fn publish_missing_fills(&self, executed: Quantity) -> anyhow::Result<()> {
        if executed <= self.order.filled_qty() {
            return Ok(());
        }

        let expected = executed.as_decimal();
        let mut backoff = confirmed_order_backoff();

        let mut fills = loop {
            let result = self
                .client
                .collect_order_fills(
                    self.order.instrument_id(),
                    Some(self.order.order_side()),
                    Some(self.order.client_order_id()),
                    &self.previous_orders,
                )
                .await;

            let fills = match result {
                Ok(fills) => fills,
                Err(e) if super::is_retryable_reconciliation_error(&e) => {
                    tokio::time::sleep(backoff.next().unwrap()).await;
                    continue;
                }
                Err(e) => return Err(e),
            };

            let total: Decimal = fills.iter().map(|fill| fill.last_qty.as_decimal()).sum();
            anyhow::ensure!(
                total <= expected,
                "Binance Spot trades exceed the confirmed executed quantity",
            );

            if total == expected {
                break fills;
            }

            tokio::time::sleep(backoff.next().unwrap()).await;
        };

        fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id));
        let known: AHashSet<_> = self.order.trade_ids().into_iter().copied().collect();
        for fill in fills {
            if !known.contains(&fill.trade_id) {
                self.client.emitter.send_fill_report(fill);
            }
        }

        Ok(())
    }

    async fn prior_fills(&self, current_id: VenueOrderId) -> anyhow::Result<ReplacementFills> {
        let instrument_id = self.command.instrument_id;

        if let Some(fills) = self.client.dispatch_state.projection(
            self.command.client_order_id,
            instrument_id,
            current_id,
        ) {
            return Ok(fills);
        }

        query_prior_fills(
            &self.client.http_client.inner().for_command(false),
            instrument_id,
            &self.previous_orders,
            current_id,
            self.size_precision,
        )
        .await
        .map(|(fills, _)| fills)
    }

    async fn cancel(
        &self,
        attempt: &ReplacementAttempt,
    ) -> Result<BinanceCancelOrderResponse, CommandFailure> {
        self.check_cancel_eligibility(attempt)?;
        let order_id = attempt
            .venue_order_id
            .as_str()
            .parse::<i64>()
            .map_err(|e| CommandFailure::NotSent(format!("Invalid venue order ID: {e}")))?;
        let symbol = self.command.instrument_id.symbol.as_str();

        let cid = self.command.client_order_id;
        let wire_id = self.params.new_client_order_id.as_deref();
        if wire_id
            .is_some_and(|id| legacy_client_order_id(id, BINANCE_NAUTILUS_SPOT_BROKER_ID).is_some())
            || (is_grouped_order(&self.order)
                && !self.client.dispatch_state.order_lists.contains_key(&cid))
        {
            let order = self
                .client
                .http_client
                .inner()
                .for_command(false)
                .query_order(symbol, Some(order_id), wire_id)
                .await
                .map_err(|e| {
                    CommandFailure::NotSent(format!(
                        "Replacement identity lookup failed before submission: {e}"
                    ))
                })?;

            if order.order_id != order_id
                || order.symbol != symbol
                || !decode_client_order_id(&order.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
                    .is_ok_and(|cid| cid == self.command.client_order_id)
            {
                return Err(CommandFailure::NotSent(
                    "Replacement identity mismatch before submission".into(),
                ));
            }

            if let Some(order_list_id) = order.order_list_id {
                self.client.dispatch_state.order_lists.insert(
                    cid,
                    OrderListIdentity {
                        order_list_id,
                        venue_order_id: attempt.venue_order_id,
                        execution_report_seen: true,
                    },
                );
            }
        }

        let mut params = CancelOrderParams::by_order_id(symbol, order_id);
        params.new_client_order_id = attempt.cancel_id.clone();
        self.check_cancel_eligibility(attempt)?;

        let (response, order_list) = if let Some(ws_client) = &self.ws_client {
            self.cancel_ws(ws_client, params).await?
        } else {
            self.client
                .http_client
                .inner()
                .cancel_order_with_params(&params, None)
                .await
                .map_err(|e| match e {
                    BinanceSpotHttpError::BinanceError {
                        code: UNKNOWN_CANCEL_ORDER_CODE,
                        ..
                    } => CommandFailure::Ambiguous(e.to_string()),
                    _ => classify_spot_http_failure(&e),
                })?
        };

        self.validate_cancel_response(attempt, &response, order_id, order_list.is_some())?;

        if let Some(list) = order_list {
            let orders =
                prepare_cancel_all_orders([BinanceCancelOpenOrdersResponse::OrderList(list)])
                    .map_err(|e| CommandFailure::Ambiguous(e.to_string()))?;
            let at = self.client.clock.get_time_ns();

            let untracked = {
                let _guard = self.client.lifecycle_lock.lock();
                dispatch_order_list_cancels(
                    orders
                        .iter()
                        .filter(|order| order.venue_order_id != attempt.venue_order_id),
                    &self.client.emitter,
                    self.client.account_id,
                    &self.client.dispatch_state,
                    at,
                    None,
                )
            };

            spawn_cancel_list_reconciliation(untracked, &self.client, &self.tasks);
        }

        Ok(response)
    }

    fn check_cancel_eligibility(&self, attempt: &ReplacementAttempt) -> Result<(), CommandFailure> {
        let _guard = self.client.lifecycle_lock.lock();

        if attempt.interrupted.load(Ordering::Relaxed) || attempt.resolved.load(Ordering::Relaxed) {
            return Err(CommandFailure::NotSent("Replacement interrupted".into()));
        }

        if tokio::time::Instant::now() >= self.placement_deadline {
            return Err(CommandFailure::NotSent(
                "Replacement deadline reached".into(),
            ));
        }

        Ok(())
    }

    fn validate_cancel_response(
        &self,
        attempt: &ReplacementAttempt,
        response: &BinanceCancelOrderResponse,
        order_id: i64,
        is_list: bool,
    ) -> Result<(), CommandFailure> {
        let symbol = self.command.instrument_id.symbol.as_str();

        if response.order_id != order_id
            || response.status != SbeOrderStatus::Canceled
            || response.symbol != symbol
            || (!is_list && Some(response.client_order_id.as_str()) != attempt.cancel_id.as_deref())
            || !decode_client_order_id(
                &response.orig_client_order_id,
                BINANCE_NAUTILUS_SPOT_BROKER_ID,
            )
            .is_ok_and(|cid| cid == self.command.client_order_id)
            || self
                .client
                .dispatch_state
                .order_lists
                .get(&self.command.client_order_id)
                .is_some_and(|list| {
                    list.venue_order_id == attempt.venue_order_id
                        && response.order_list_id != Some(list.order_list_id)
                })
        {
            return Err(CommandFailure::Ambiguous(
                "Unexpected Binance Spot replacement cancel response".into(),
            ));
        }

        Ok(())
    }

    async fn cancel_ws(
        &self,
        ws_client: &BinanceSpotWsTradingClient,
        params: CancelOrderParams,
    ) -> Result<
        (
            BinanceCancelOrderResponse,
            Option<BinanceCancelOrderListResponse>,
        ),
        CommandFailure,
    > {
        let request_id = ws_client.next_request_id();
        let request = ws_client.cancel_order_with_id(request_id.clone(), params.clone());

        match self
            .client
            .dispatch_state
            .ws_response(request_id, request)
            .await?
        {
            BinanceSpotWsTradingMessage::OrderCanceled { response, .. } => Ok((response, None)),
            BinanceSpotWsTradingMessage::AllOrdersCanceled { responses, .. } => {
                let [BinanceCancelOpenOrdersResponse::OrderList(list)] = responses.as_slice()
                else {
                    return Err(CommandFailure::Ambiguous(
                        "Unexpected Binance Spot replacement order list response".into(),
                    ));
                };

                let child = canceled_list_child(list, &params, None)
                    .map_err(|e| CommandFailure::Ambiguous(e.to_string()))?;
                Ok((child.clone(), Some(list.clone())))
            }
            BinanceSpotWsTradingMessage::CancelRejected { code, msg, .. }
                if i64::from(code) == UNKNOWN_CANCEL_ORDER_CODE =>
            {
                Err(CommandFailure::Ambiguous(msg))
            }
            BinanceSpotWsTradingMessage::CancelRejected {
                code, status, msg, ..
            } => Err(classify_venue_failure(
                Some(i64::from(code)),
                Some(status),
                msg,
            )),
            message => Err(replacement_ws_failure(message)),
        }
    }

    async fn place(
        &self,
        attempt: &ReplacementAttempt,
    ) -> Result<BinanceNewOrderResponse, CommandFailure> {
        if let Some(ws_client) = &self.ws_client {
            let request_id = ws_client.next_request_id();
            let request = ws_client.place_order_with_id(request_id.clone(), self.params.clone());
            if let Some(placement) = attempt.placement.lock().as_mut() {
                placement.ws_request_id = Some(request_id.clone());
            }

            match self
                .client
                .dispatch_state
                .ws_response(request_id, request)
                .await?
            {
                BinanceSpotWsTradingMessage::OrderAccepted { response, .. } => Ok(response),
                BinanceSpotWsTradingMessage::OrderRejected {
                    code, status, msg, ..
                } => Err(classify_spot_submit_failure(
                    i64::from(code),
                    Some(status),
                    &msg,
                )),
                message => Err(replacement_ws_failure(message)),
            }
        } else {
            self.client
                .http_client
                .inner()
                .place_order(&self.params)
                .await
                .map_err(|e| super::classify_spot_http_submit_failure(&e))
        }
    }

    fn complete_placement(
        &self,
        attempt: &ReplacementAttempt,
        order_id: i64,
        symbol: &str,
        client_order_id: &str,
        time: i64,
    ) -> bool {
        let _lock = self.client.lifecycle_lock.lock();
        self.client.bind_placement(
            self.command.client_order_id,
            attempt,
            order_id,
            symbol,
            client_order_id,
            time,
        )
    }

    async fn recover_placement(&self, attempt: &ReplacementAttempt, reason: &str) {
        let Some(wire_id) = self.params.new_client_order_id.as_deref() else {
            return;
        };

        let symbol = self.command.instrument_id.symbol.as_str();

        match self
            .client
            .http_client
            .inner()
            .query_order_exact(symbol, None, Some(wire_id))
            .await
        {
            Ok(response)
                if self.complete_placement(
                    attempt,
                    response.order_id,
                    &response.symbol,
                    &response.client_order_id,
                    response.time,
                ) =>
            {
                if placement_status_needs_reconciliation(
                    response.status,
                    response.executed_qty_mantissa,
                ) && let Err(e) = self.reconcile_placement_status(&response).await
                {
                    log::warn!(
                        "Could not reconcile confirmed Binance Spot replacement {}: {e}",
                        response.order_id,
                    );
                }

                return;
            }
            Ok(_) => {}
            Err(e) => log::warn!(
                "Spot replacement status lookup failed for {}: {e}",
                self.command.client_order_id
            ),
        }

        log::warn!(
            "Ambiguous Spot replacement for {}, awaiting reconciliation: {reason}",
            self.command.client_order_id
        );
    }

    async fn reconcile_placement_status(
        &self,
        response: &BinanceOrderResponse,
    ) -> anyhow::Result<()> {
        let instrument_id = self.command.instrument_id;
        let instrument = self
            .client
            .http_client
            .get_instrument(&instrument_id.symbol.inner())
            .context("Missing Binance Spot instrument for replacement fills")?;
        let mut report = parse_order_status_report_sbe(
            response,
            self.client.account_id,
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            self.client.clock.get_time_ns(),
        )?;
        let order_side = Some(self.order.order_side());
        anyhow::ensure!(
            report.order_side == order_side,
            "Binance Spot replacement fill lookup returned the wrong side",
        );

        normalize_spot_order_status_report(
            &mut report,
            self.client.config.treat_expired_as_canceled,
        );
        self.client.publish_confirmed_order(report).await;
        Ok(())
    }

    fn finish(&self, attempt: &ReplacementAttempt, failure: Option<CommandFailure>) {
        let _lock = self.client.lifecycle_lock.lock();
        let cid = self.command.client_order_id;
        self.client.dispatch_state.attempts.remove(&cid);

        if self.client.dispatch_state.is_terminal(&cid)
            || attempt
                .placement
                .lock()
                .as_ref()
                .is_some_and(|placement| placement.venue_order_id.is_some())
        {
            return;
        }

        if let Some((ts_event, causation_id)) = *attempt.canceled_at.lock() {
            if let Some(failure) = failure {
                log::warn!(
                    "Spot replacement unavailable for {cid} after cancellation: {failure:?}"
                );
            }

            self.client
                .close_replacement_predecessor(cid, attempt, ts_event, causation_id);
        } else if let Some(failure) = failure
            && !attempt.resolved.load(Ordering::Relaxed)
        {
            emit_modify_failure(
                &self.command,
                failure,
                &self.client.emitter,
                self.client.clock.get_time_ns(),
            );
        }
    }
}

async fn query_replacement_successor(
    client: &BinanceRawSpotHttpClient,
    old: &BinanceOrderResponse,
    client_order_id: ClientOrderId,
    canceled: Option<DeferredCancellation>,
    confirmed_current: bool,
) -> anyhow::Result<Option<BinanceOrderResponse>> {
    let wire_id = if decode_client_order_id(&old.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
        .is_ok_and(|id| id == client_order_id)
    {
        old.client_order_id.clone()
    } else {
        encode_broker_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
    };

    let mut latest = match client.query_order(&old.symbol, None, Some(&wire_id)).await {
        Ok(latest) => {
            anyhow::ensure!(
                latest.client_order_id == wire_id
                    || legacy_client_order_id(&wire_id, BINANCE_NAUTILUS_SPOT_BROKER_ID).as_deref()
                        == Some(latest.client_order_id.as_str()),
                "Unconfirmed Binance Spot replacement successor for {client_order_id}",
            );
            Some(latest)
        }
        Err(e) if BinanceSpotHttpClient::is_no_such_order_error(&e) => None,
        Err(e) => return Err(e.into()),
    };

    if latest.is_none()
        && wire_id != old.client_order_id
        && wire_id != client_order_id.as_str()
        && client_order_id.as_str().len() <= 36
    {
        match client
            .query_order_exact(&old.symbol, None, Some(client_order_id.as_str()))
            .await
        {
            Ok(order) => {
                anyhow::ensure!(
                    order.client_order_id == client_order_id.as_str() && order.symbol == old.symbol,
                    "Unconfirmed Binance Spot replacement successor for {client_order_id}",
                );
                latest = Some(order);
            }
            Err(e) if BinanceSpotHttpClient::is_no_such_order_error(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }

    if let Some(canceled) = canceled {
        let id = canceled.venue_order_id.as_str().parse::<i64>()?;

        if latest.as_ref().is_some_and(|order| order.order_id > id) {
            return Ok(latest);
        }

        if canceled.from_stream
            && id <= old.order_id
            && !confirmed_current
            && !latest.as_ref().is_some_and(|order| order.order_id == id)
        {
            return Ok(None);
        }

        let latest = client
            .query_order_exact(&old.symbol, Some(id), None)
            .await?;
        anyhow::ensure!(
            latest.order_id == id
                && latest.symbol == old.symbol
                && (replacement_order_matches(&latest, client_order_id)
                    || canceled.matches(&latest))
                && latest.status == SbeOrderStatus::Canceled,
            "Binance Spot cancellation for {id} is not visible in order history",
        );
        return Ok(Some(latest));
    }

    Ok(latest)
}

async fn replacement_history(
    client: &BinanceRawSpotHttpClient,
    old: &BinanceOrderResponse,
    latest: BinanceOrderResponse,
    client_order_id: ClientOrderId,
) -> anyhow::Result<Vec<BinanceOrderResponse>> {
    const PAGE_LIMIT: u32 = 1_000;

    if latest.order_id == old.order_id {
        return Ok(Vec::new());
    }

    let mut cursor = old
        .order_id
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("Invalid order ID"))?;
    let mut history = IndexMap::new();

    while cursor <= latest.order_id {
        let page = client
            .all_orders_with_cursor(&old.symbol, Some(cursor), None, None, Some(PAGE_LIMIT))
            .await?;

        let Some(last_id) = page.iter().map(|order| order.order_id).max() else {
            break;
        };

        for order in page.into_iter().filter(|order| {
            (cursor..=latest.order_id).contains(&order.order_id)
                && (replacement_order_matches(order, client_order_id)
                    || (order.order_id == latest.order_id
                        && order.client_order_id == latest.client_order_id
                        && order.status == latest.status))
        }) {
            history.insert(order.order_id, order);
        }

        anyhow::ensure!(
            last_id >= cursor,
            "Binance Spot replacement history did not advance"
        );

        if last_id >= latest.order_id {
            break;
        }

        cursor = last_id + 1;
    }

    let Some(last) = history.get_mut(&latest.order_id) else {
        anyhow::bail!(
            "Binance Spot replacement history has not reached order {}",
            latest.order_id
        );
    };

    if last.update_time <= latest.update_time {
        *last = latest;
    }

    history.sort_unstable_keys();
    let mut predecessor = old;

    for order in history.values() {
        anyhow::ensure!(
            predecessor.status == SbeOrderStatus::Canceled
                && order.time >= predecessor.update_time
                && order.symbol == old.symbol
                && order.side == old.side
                && order.order_list_id.is_none(),
            "Binance Spot replacement history is inconsistent at order {}",
            order.order_id,
        );
        predecessor = order;
    }

    Ok(history.into_values().collect())
}

async fn query_prior_fills(
    http_client: &BinanceRawSpotHttpClient,
    instrument_id: InstrumentId,
    previous_orders: &[VenueOrderId],
    current_id: VenueOrderId,
    size_precision: u8,
) -> anyhow::Result<(ReplacementFills, Vec<(VenueOrderId, Quantity)>)> {
    let mut fills = ReplacementFills {
        quantity: Quantity::zero(size_precision),
        quote: Decimal::ZERO,
    };

    let mut quantities = Vec::new();

    for &venue_order_id in previous_orders {
        if venue_order_id == current_id {
            continue;
        }

        let order_id = venue_order_id.as_str().parse::<i64>()?;
        let response = http_client
            .query_order(instrument_id.symbol.as_str(), Some(order_id), None)
            .await?;
        anyhow::ensure!(
            response.order_id == order_id
                && response.symbol == instrument_id.symbol.as_str()
                && matches!(
                    response.status,
                    SbeOrderStatus::Canceled
                        | SbeOrderStatus::Filled
                        | SbeOrderStatus::Expired
                        | SbeOrderStatus::ExpiredInMatch
                ),
            "Unconfirmed terminal state for prior Binance Spot order {venue_order_id}",
        );
        let prior = fills.quantity;
        fills = fills.add_order(&response, size_precision)?;
        quantities.push((venue_order_id, fills.quantity.saturating_sub(prior)));
    }

    Ok((fills, quantities))
}

fn decode_cumulative_quote(
    mantissa: i64,
    price_exponent: i8,
    qty_exponent: i8,
) -> anyhow::Result<Decimal> {
    let exponent = price_exponent
        .checked_add(qty_exponent)
        .ok_or_else(|| anyhow::anyhow!("Binance Spot quote quantity exponent overflow"))?;
    sbe_mantissa_to_decimal(mantissa, exponent)
}

pub(super) fn emit_modify_failure(
    command: &ModifyOrder,
    failure: CommandFailure,
    emitter: &ExecutionEventEmitter,
    ts_init: UnixNanos,
) {
    let event = match failure {
        CommandFailure::NotSent(reason) => {
            let event = OrderModifyDenied::new(
                emitter.trader_id(),
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                format!("modify-order-error: {}", sanitize_reason(&reason)).into(),
                UUID4::new(),
                ts_init,
                ts_init,
                command.venue_order_id,
                Some(emitter.account_id()),
                Some(command.command_id),
            );

            OrderEventAny::ModifyDenied(event)
        }
        CommandFailure::VenueRejected(reason) => {
            let event = OrderModifyRejected::new(
                emitter.trader_id(),
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                format!("modify-order-error: {}", sanitize_reason(&reason)).into(),
                UUID4::new(),
                ts_init,
                ts_init,
                false,
                command.venue_order_id,
                Some(emitter.account_id()),
                Some(command.command_id),
            );

            OrderEventAny::ModifyRejected(event)
        }
        CommandFailure::Ambiguous(reason) => {
            log::warn!(
                "Ambiguous Spot modify for {}, awaiting reconciliation: {reason}",
                command.client_order_id
            );
            return;
        }
    };

    emitter.send_order_event(event);
}

fn placement_status_needs_reconciliation(status: SbeOrderStatus, executed_qty: i64) -> bool {
    executed_qty > 0
        || matches!(
            status,
            SbeOrderStatus::Filled
                | SbeOrderStatus::Canceled
                | SbeOrderStatus::Expired
                | SbeOrderStatus::ExpiredInMatch,
        )
}

fn replacement_ws_failure(message: BinanceSpotWsTradingMessage) -> CommandFailure {
    match message {
        BinanceSpotWsTradingMessage::RequestNotSent { msg, .. } => CommandFailure::NotSent(msg),
        BinanceSpotWsTradingMessage::RequestFailed { msg, .. } => CommandFailure::Ambiguous(msg),
        _ => CommandFailure::Ambiguous("Unexpected Spot WebSocket replacement response".into()),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_common::messages::{ExecutionEvent, ExecutionReport};
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_execution::reconciliation::reconcile_fill_report;
    use nautilus_live::task::TaskGroup;
    use nautilus_model::{
        enums::{OrderStatus, OrderType, TimeInForce},
        identifiers::{AccountId, PositionId, StrategyId, TradeId},
        instruments::Instrument,
        orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
    };
    use rstest::rstest;

    use super::*;
    use crate::common::testing::load_fixture_string;

    #[rstest]
    #[case::matching_cancel(true, "12345", true, true)]
    #[case::startup_recovery(false, "12345", true, false)]
    #[case::superseded_leg(true, "12344", true, false)]
    #[case::wrong_cancel_id(true, "12345", false, false)]
    fn test_confirms_private_cancel_for_deferred_replacement(
        #[case] cancel_only: bool,
        #[case] canceled_id: &str,
        #[case] matching_cancel_id: bool,
        #[case] expected: bool,
    ) {
        let state = SpotDispatchState::default();
        let account_id = AccountId::from("BINANCE-001");
        let cid = ClientOrderId::from("deferred-replacement");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let predecessor = VenueOrderId::from("12345");
        let canceled_id = VenueOrderId::from(canceled_id);
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("2500.00"))
            .build();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                predecessor,
            ))
            .unwrap();
        state.defer_replacement(&order, cancel_only);

        let cancel_id = if matching_cancel_id {
            replacement_cancel_id(cid, canceled_id)
        } else {
            replacement_cancel_id(ClientOrderId::from("another-order"), canceled_id)
        };

        let confirmed =
            state.confirm_deferred_cancel(cid, instrument_id, canceled_id, true, Some(&cancel_id));

        assert_eq!(confirmed, expected);
        assert_eq!(
            state
                .deferred_replacements
                .get(&cid)
                .unwrap()
                .canceled
                .map(|entry| { (entry.venue_order_id, entry.from_stream) }),
            expected.then_some((predecessor, true)),
        );
    }

    #[rstest]
    #[case::ack_only(None, Some("renamed-successor"))]
    #[case::stream_then_ack(Some("renamed-successor"), None)]
    fn test_deferred_cancel_ack_preserves_renamed_order_id(
        #[case] stream_id: Option<&str>,
        #[case] ack_id: Option<&str>,
    ) {
        let state = SpotDispatchState::default();
        let cid = ClientOrderId::from("renamed-cancel-order");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let venue_order_id = VenueOrderId::from("12345");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("2500.00"))
            .build();
        state.defer_replacement(&order, false);

        if stream_id.is_some() {
            assert!(state.confirm_deferred_cancel(
                cid,
                instrument_id,
                venue_order_id,
                true,
                stream_id
            ));
        }

        assert!(state.confirm_deferred_cancel(cid, instrument_id, venue_order_id, false, ack_id));

        let deferred = state.deferred_replacements.get(&cid).unwrap();
        let evidence = deferred.canceled.unwrap();
        assert_eq!(evidence.venue_order_id, venue_order_id);
        assert!(!evidence.from_stream);
        assert_eq!(
            evidence.cancel_client_order_id,
            Some(ustr::Ustr::from("renamed-successor"))
        );
    }

    #[rstest]
    fn test_queued_recovery_survives_terminal_cleanup() {
        let state = SpotDispatchState::default();
        let http = super::super::tests::create_test_http_client(get_atomic_clock_realtime());
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let instrument = http.get_instrument(&instrument_id.symbol.inner()).unwrap();
        let cid = ClientOrderId::from("retired-recovery-test");
        let venue_order_id = VenueOrderId::from("12345678");
        let trade_id = TradeId::from("101");
        let account_id = AccountId::from("BINANCE-001");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("2500.00"))
            .build();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                venue_order_id,
            ))
            .unwrap();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(trade_id),
            None,
            Some(Price::from("2500.00")),
            Some(Quantity::from("0.4")),
            None,
            None,
            None,
            Some(account_id),
        );
        let mut cache = Cache::default();
        cache.add_order(order, None, None, false).unwrap();

        {
            let mut projections = state.projections.lock();
            projections.insert(
                cid,
                FillProjection {
                    instrument_id,
                    venue_order_id,
                    previous_orders: Vec::new(),
                    fills: ReplacementFills::default(),
                    known_filled_qty: Quantity::zero(0),
                    known_trade_ids: AHashSet::new(),
                },
            );

            projections.queued_recoveries.insert(
                cid,
                QueuedRecovery {
                    instrument_id,
                    current_id: venue_order_id,
                    venue_order_ids: vec![venue_order_id],
                    trade_ids: vec![trade_id],
                },
            );
        }

        state.cleanup_terminal(cid);
        assert_eq!(
            state.pending_recovery_orders(&cache),
            HashMap::from([((instrument_id, venue_order_id), (cid, venue_order_id))]),
        );
        cache.update_order(&fill).unwrap();
        assert!(state.pending_recovery_orders(&cache).is_empty());
        assert!(state.projections.lock().queued_recoveries.is_empty());
    }

    #[tokio::test]
    async fn test_deferred_recovery_rechecks_new_evidence() {
        let state = Arc::new(SpotDispatchState::default());
        let cid = ClientOrderId::from("deferred-recovery-test");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(cid)
            .instrument_id(InstrumentId::from("ETHUSDT.BINANCE"))
            .quantity(Quantity::from("1"))
            .price(Price::from("100"))
            .build();
        state.defer_replacement(&order, false);
        let group = TaskGroup::new();
        let tasks = group.spawner().unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let recovery = state.clone();
        state
            .spawn_deferred_recovery(cid, &tasks, async move {
                release_rx.await.unwrap();
                result_tx
                    .send(recovery.recheck_deferred_recovery(cid))
                    .unwrap();
            })
            .unwrap();

        state
            .spawn_deferred_recovery(cid, &tasks, async {
                panic!("A second task ran before the first attempt finished");
            })
            .unwrap();

        release_tx.send(()).unwrap();
        assert!(result_rx.await.unwrap());
        assert!(!state.recheck_deferred_recovery(cid));

        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        state
            .spawn_deferred_recovery(cid, &tasks, async move {
                result_tx.send(()).unwrap();
            })
            .unwrap();

        result_rx.await.unwrap();
    }

    #[rstest]
    fn test_authenticated_cancel_id_requires_cached_successor() {
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let cid = ClientOrderId::from("held-successor");
        let predecessor = VenueOrderId::from("12345");
        let successor = VenueOrderId::from("12346");
        let account = AccountId::from("BINANCE-001");
        let qty = Quantity::from("1");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(cid)
            .instrument_id(instrument_id)
            .price(Price::from("100.00"))
            .quantity(qty)
            .build();
        order
            .apply(TestOrderEventStubs::accepted(&order, account, predecessor))
            .unwrap();

        let updated = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            instrument_id,
            cid,
            qty,
            UUID4::new(),
            UnixNanos::from(5),
            UnixNanos::from(5),
            true,
            Some(successor),
            Some(account),
            Some(Price::from("110.00")),
            None,
            None,
            false,
            None,
        );

        let evidence = DeferredCancellation {
            venue_order_id: successor,
            from_stream: true,
            cancel_client_order_id: Some(ustr::Ustr::from("verified-cancel-id")),
        };

        let mut venue = BinanceOrderResponse {
            price_exponent: -2,
            qty_exponent: -3,
            order_id: 12346,
            order_list_id: None,
            price_mantissa: 11_000,
            orig_qty_mantissa: 1_000,
            executed_qty_mantissa: 0,
            cummulative_quote_qty_mantissa: 0,
            status: SbeOrderStatus::Canceled,
            time_in_force: crate::spot::sbe::spot::time_in_force::TimeInForce::Gtc,
            order_type: crate::spot::sbe::spot::order_type::OrderType::Limit,
            side: crate::spot::sbe::spot::order_side::OrderSide::Buy,
            stop_price_mantissa: None,
            iceberg_qty_mantissa: None,
            time: 1_734_300_001_000_000,
            update_time: 1_734_300_001_500_000,
            is_working: false,
            working_time: None,
            orig_quote_order_qty_mantissa: 0,
            self_trade_prevention_mode:
                crate::spot::sbe::spot::self_trade_prevention_mode::SelfTradePreventionMode::None,
            client_order_id: "verified-cancel-id".into(),
            symbol: instrument_id.symbol.to_string(),
            expiry_reason: None,
        };

        assert!(!evidence.matches_cached_order(&order, &venue));
        order.apply(OrderEventAny::Updated(updated)).unwrap();
        assert!(evidence.matches_cached_order(&order, &venue));
        venue.client_order_id = "different-cancel-id".into();
        assert!(!evidence.matches_cached_order(&order, &venue));
    }

    #[tokio::test]
    async fn test_confirmed_cancel_uses_already_delivered_successor_fills() {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut events) = super::super::tests::create_test_emitter(clock);
        let http = BinanceSpotHttpClient::new(
            crate::common::enums::BinanceEnvironment::Live,
            clock,
            Some("test-key".into()),
            Some("test-secret".into()),
            Some("http://127.0.0.1:0".into()),
            None,
            None,
            None,
        )
        .unwrap();
        let state = Arc::new(SpotDispatchState::default());
        let client = super::super::tests::test_report_client(http, &emitter, state.clone());
        let cid = ClientOrderId::from("already-filled-successor");
        let venue_order_id = VenueOrderId::from("12346");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let filled = Quantity::from("0.500");
        let ts = clock.get_time_ns();
        state.projections.lock().insert(
            cid,
            FillProjection {
                instrument_id,
                venue_order_id,
                previous_orders: vec![VenueOrderId::from("12345")],
                fills: ReplacementFills::default(),
                known_filled_qty: Quantity::zero(3),
                known_trade_ids: AHashSet::new(),
            },
        );

        let trade_id = TradeId::from("101");
        state.record_replacement_fill(cid, instrument_id, venue_order_id, trade_id, filled);
        state.record_replacement_fill(cid, instrument_id, venue_order_id, trade_id, filled);

        let report = OrderStatusReport::new(
            client.account_id,
            instrument_id,
            Some(cid),
            venue_order_id,
            Some(super::super::OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Canceled,
            Quantity::from("1.000"),
            filled,
            ts,
            ts,
            ts,
            None,
        );

        assert_eq!(state.known_filled_qty(&report), Some(filled));
        assert_eq!(
            state.known_filled_qty_with(&report, [(trade_id, filled)]),
            Some(Decimal::from_str_exact("0.500").unwrap()),
        );
        let another_trade = TradeId::from("102");
        assert_eq!(
            state.known_filled_qty_with(
                &report,
                [(trade_id, filled), (another_trade, Quantity::from("0.125"))]
            ),
            Some(Decimal::from_str_exact("0.625").unwrap()),
        );

        tokio::time::timeout(
            Duration::from_secs(1),
            client.publish_confirmed_order(report),
        )
        .await
        .expect("Already delivered trades suffice without a REST trade lookup");

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = events.try_recv().unwrap()
        else {
            panic!("Expected the native cancellation status with no trade replay");
        };

        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.quantity, Quantity::from("1.000"));
        assert_eq!(report.filled_qty, filled);
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    #[case::accepted(true)]
    #[case::rejected(false)]
    fn test_late_placement_reply_resolves_replacement(#[case] accepted: bool) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut events) = super::super::tests::create_test_emitter(clock);
        let http = super::super::tests::create_test_http_client(clock);
        let cid = ClientOrderId::from("late-reject");
        let predecessor = VenueOrderId::from("12345");
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");

        let command = ModifyOrder::new(
            emitter.trader_id(),
            None,
            StrategyId::from("TEST-STRATEGY"),
            instrument_id,
            cid,
            Some(predecessor),
            None,
            Some(Price::from("100")),
            None,
            UUID4::new(),
            clock.get_time_ns(),
            None,
            None,
            None,
        );

        let state = Arc::new(SpotDispatchState::default());
        let client = super::super::tests::test_report_client(http, &emitter, state.clone());
        let finish = state.register_replacement(&command, predecessor).unwrap();
        let canceled_at = clock.get_time_ns();
        *finish.attempt.canceled_at.lock() = Some((canceled_at, finish.attempt.command_id));
        *finish.attempt.placement.lock() = Some(ReplacementPlacement {
            previous_orders: vec![predecessor],
            request: Some((
                cid.to_string(),
                ReplacementTerms {
                    quantity: Quantity::from("1"),
                    price: command.price,
                    trigger_price: None,
                },
            )),
            venue_order_id: None,
            prior_fills: ReplacementFills::default(),
            ws_request_id: Some("req-late-place".into()),
        });

        let old_attempt = finish.attempt.clone();
        drop(finish);

        assert!(!client.finish_late_placement_failure("unrelated"));
        assert!(events.try_recv().is_err());

        if accepted {
            let response = BinanceNewOrderResponse {
                price_exponent: -2,
                qty_exponent: -3,
                order_id: 12346,
                order_list_id: None,
                transact_time: 1_734_300_001_000_000,
                price_mantissa: 10_000,
                orig_qty_mantissa: 1_000,
                executed_qty_mantissa: 0,
                cummulative_quote_qty_mantissa: 0,
                status: SbeOrderStatus::New,
                order_type: crate::spot::sbe::spot::order_type::OrderType::Limit,
                side: crate::spot::sbe::spot::order_side::OrderSide::Buy,
                time_in_force: crate::spot::sbe::spot::time_in_force::TimeInForce::Gtc,
                self_trade_prevention_mode: crate::spot::sbe::spot::self_trade_prevention_mode::SelfTradePreventionMode::None,
                stop_price_mantissa: None,
                working_time: None,
                client_order_id: cid.to_string(),
                symbol: instrument_id.symbol.to_string(),
                fills: Vec::new(),
                expiry_reason: None,
            };

            let group = TaskGroup::new();
            let spawner = group.spawner().unwrap();
            assert!(client.finish_late_placement_success("req-late-place", &response, &spawner));

            let ExecutionEvent::Order(OrderEventAny::Updated(event)) = events.try_recv().unwrap()
            else {
                panic!("Expected successor binding after the definitive late response");
            };

            assert_eq!(event.client_order_id, cid);
            assert_eq!(event.venue_order_id, Some(VenueOrderId::from("12346")));
            assert_eq!(event.instrument_id, instrument_id);
            assert_eq!(event.strategy_id, command.strategy_id);
            assert_eq!(event.causation_id, Some(command.command_id));
            assert_eq!(event.quantity, Quantity::from("1"));
            assert_eq!(event.price, command.price);
            assert!(!state.attempts.contains_key(&cid));
            let successor = VenueOrderId::from("12346");
            let next = state.register_replacement(&command, successor).unwrap();
            assert!(client.bind_placement(
                cid,
                &old_attempt,
                response.order_id,
                &response.symbol,
                &response.client_order_id,
                response.transact_time,
            ));
            assert!(Arc::ptr_eq(
                state.attempts.get(&cid).unwrap().value(),
                &next.attempt
            ));
            assert!(client.finish_late_placement_success("req-late-place", &response, &spawner));
            assert!(events.try_recv().is_err());
            return;
        }

        assert!(client.finish_late_placement_failure("req-late-place"));

        let ExecutionEvent::Order(OrderEventAny::Canceled(event)) = events.try_recv().unwrap()
        else {
            panic!("Expected predecessor cancellation after the definitive late response");
        };

        assert_eq!(event.client_order_id, cid);
        assert_eq!(event.venue_order_id, Some(predecessor));
        assert_eq!(event.ts_event, canceled_at);
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(event.strategy_id, command.strategy_id);
        assert!(!state.attempts.contains_key(&cid));
        assert!(!client.finish_late_placement_failure("req-late-place"));
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    #[case::old_fill_first(true)]
    #[case::new_fill_first(false)]
    fn test_replacement_preserves_order_and_position_fills(#[case] old_fill_first: bool) {
        let clock = get_atomic_clock_realtime();
        let (emitter, mut rx) = super::super::tests::create_test_emitter(clock);
        let http = super::super::tests::create_test_http_client(clock);
        let instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
        let instrument = http.get_instrument(&instrument_id.symbol.inner()).unwrap();
        let cid = ClientOrderId::from("replacement-test");
        let old_id = VenueOrderId::from("12345678");
        let new_id = VenueOrderId::from("12345679");
        let old_qty = Quantity::from("1.00000");
        let logical_qty = Quantity::from("2.00000");
        let price = Price::from("2500.00");
        let strategy_id = StrategyId::from("TEST-STRATEGY");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(cid)
            .strategy_id(strategy_id)
            .quantity(old_qty)
            .price(price)
            .build();
        let accepted = TestOrderEventStubs::accepted(&order, emitter.account_id(), old_id);
        order.apply(accepted).unwrap();
        let state = Arc::new(SpotDispatchState::default());
        state.restore_order(&order, None, instrument.price_precision());
        let ts_init = clock.get_time_ns();

        let command = ModifyOrder::new(
            emitter.trader_id(),
            None,
            strategy_id,
            instrument_id,
            cid,
            Some(old_id),
            Some(logical_qty),
            Some(price),
            None,
            UUID4::new(),
            ts_init,
            None,
            None,
            None,
        );

        let command_id = command.command_id;
        let finish = state.register_replacement(&command, old_id).unwrap();
        let attempt = &finish.attempt;

        let json = load_fixture_string("spot/user_data_json/execution_report_trade.json");
        let mut old_fill: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();
        old_fill.client_order_id = cid.to_string();
        old_fill.order_id = 12_345_678;
        old_fill.trade_id = 101;
        old_fill.original_qty = "1.00000".into();
        old_fill.last_filled_qty = "0.40000".into();
        old_fill.cumulative_filled_qty = "0.40000".into();
        old_fill.order_status = super::super::BinanceOrderStatus::PartiallyFilled;
        let mut new_fill = old_fill.clone();
        new_fill.order_id = 12_345_679;
        new_fill.trade_id = 102;
        new_fill.original_qty = "1.60000".into();
        new_fill.last_filled_qty = "1.60000".into();
        new_fill.cumulative_filled_qty = "1.60000".into();
        new_fill.order_status = super::super::BinanceOrderStatus::Filled;

        let seen = state.seen_trade_ids();

        let dispatch = |report: &BinanceSpotExecutionReport| {
            super::super::dispatch_execution_report(
                report,
                &emitter,
                &http,
                emitter.account_id(),
                false,
                &state,
                &seen,
                ts_init,
            );
        };

        if old_fill_first {
            dispatch(&old_fill);
        }

        assert!(state.withhold_replacement_cancel(
            cid,
            old_id,
            attempt.cancel_id.as_deref().unwrap(),
            ts_init
        ));
        *attempt.placement.lock() = Some(ReplacementPlacement {
            previous_orders: vec![old_id],
            request: Some((
                cid.to_string(),
                ReplacementTerms {
                    quantity: logical_qty,
                    price: Some(price),
                    trigger_price: None,
                },
            )),
            venue_order_id: None,
            ws_request_id: None,
            prior_fills: ReplacementFills {
                quantity: Quantity::from("0.40000"),
                quote: Decimal::from(1000),
            },
        });

        dispatch(&new_fill);

        if !old_fill_first {
            dispatch(&old_fill);
        }

        dispatch(&old_fill);
        dispatch(&new_fill);

        let mut snapshot = new_fill;
        snapshot.order_status = super::super::BinanceOrderStatus::PartiallyFilled;
        snapshot.cumulative_filled_qty = "0.40000".into();
        snapshot.cumulative_quote_qty = "1040.00".into();
        let mut snapshot = super::super::parse_spot_exec_report_to_order_status(
            &snapshot,
            instrument_id,
            instrument.price_precision(),
            instrument.size_precision(),
            emitter.account_id(),
            false,
            ts_init,
        )
        .unwrap();
        state.project_report(&mut snapshot);

        let pos_id = PositionId::from("replacement-position");
        let mut fills = Vec::new();
        let mut updates = Vec::new();

        while let Ok(event) = rx.try_recv() {
            match event {
                ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
                    updates.push((event.venue_order_id, event.quantity, event.causation_id));
                    order.apply(OrderEventAny::Updated(event)).unwrap();
                }
                ExecutionEvent::Order(OrderEventAny::Filled(mut fill)) => {
                    fill.position_id = Some(pos_id);
                    order.apply(OrderEventAny::Filled(fill.clone())).unwrap();
                    fills.push(fill);
                }
                ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
                    let fill = reconcile_fill_report(&order, &report, &instrument, ts_init, false)
                        .unwrap();

                    let OrderEventAny::Filled(mut fill) = fill else {
                        panic!("Expected historical fill");
                    };

                    fill.position_id = Some(pos_id);
                    order.apply(OrderEventAny::Filled(fill.clone())).unwrap();
                    fills.push(fill);
                }
                event => panic!("Unexpected execution event: {event:?}"),
            }
        }

        let mut position = Position::new(&instrument, fills[0].clone());
        position.apply(&fills[1]);

        assert_eq!(updates, vec![(Some(new_id), logical_qty, Some(command_id))]);
        assert_eq!(fills.len(), 2);
        assert_eq!(order.venue_order_id(), Some(new_id));
        assert_eq!(order.quantity(), logical_qty);
        assert_eq!(order.filled_qty(), logical_qty);
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(snapshot.quantity, logical_qty);
        assert_eq!(snapshot.filled_qty, Quantity::from("0.80000"));
        assert_eq!(snapshot.avg_px, Some(Decimal::from(2550)));
        // The fixture charges a 0.001 ETH commission on each buy
        assert_eq!(position.quantity, Quantity::from("1.99800"));
        assert_eq!(
            position.trade_ids,
            [TradeId::from("101"), TradeId::from("102")]
                .into_iter()
                .collect()
        );
    }
}
