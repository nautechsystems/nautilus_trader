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
    collections::{BTreeSet, hash_map::Entry},
    sync::Arc,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::{
    cache::Cache,
    live::dst::time,
    messages::{ExecutionReport, execution::GeneratePositionStatusReports},
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{OrderSide, OrderStatus},
    identifiers::{InstrumentId, TradeId, VenueOrderId},
    instruments::InstrumentAny,
    orders::{Order, OrderAny},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::Quantity,
};
use rust_decimal::Decimal;

use super::{
    LOG_TARGET, LighterExecutionClient,
    binary_options::{is_binary_option_in_payout, is_binary_option_instrument},
    probes::AckedOrderProbeContext,
    recovery::{TERMINAL_FILL_DELAY, collect_order_trades},
    reports::{
        FillSweep, RestTradeMetadata, collect_bundled_startup_statuses, trade_order_version,
        trade_position_before,
    },
    stream::retain_order_shape,
};
use crate::{
    common::credential::scrub_auth,
    websocket::{
        dispatch::{
            LIGHTER_INSTRUMENT_CACHE, PositionSnapshotCoverage, TradeDedupSource, UnownedTrade,
            fill_signed_qty, fills_for_order,
        },
        parse::parse_ws_fill_report,
    },
};

struct StartupTradeRecovery {
    cutoff: UnixNanos,
    history_start: Option<UnixNanos>,
    deadline: time::Instant,
    attempted: AHashSet<VenueOrderId>,
}

fn fill_in_startup_window(
    fill: &FillReport,
    ts_start: UnixNanos,
    initial: Option<&PositionStatusReport>,
    current: Decimal,
    position_before: Option<Decimal>,
) -> bool {
    if let (Some(initial), Some(before)) = (initial, position_before) {
        let opening = initial.signed_decimal_qty;
        let after = before + fill_signed_qty(fill);
        if current == after && opening == after {
            return false;
        }
    }

    fill.ts_event >= ts_start
}

fn position_change_fills(
    fills: &mut [(&FillReport, Option<Decimal>)],
    opening: Decimal,
    mut current: Decimal,
) -> Option<AHashSet<TradeId>> {
    if opening == current {
        return None;
    }

    fills.sort_unstable_by_key(|(fill, _)| std::cmp::Reverse(fill.ts_event));
    let mut matched = AHashSet::new();
    let mut ordered = fills.iter().peekable();
    while let Some(&(fill, before)) = ordered.next() {
        let before = before?;
        if before + fill_signed_qty(fill) != current
            || ordered
                .peek()
                .is_some_and(|(next, _)| next.ts_event == fill.ts_event)
        {
            return None;
        }

        matched.insert(fill.trade_id);

        if before == opening {
            return Some(matched);
        }

        current = before;
    }

    None
}

fn rest_position_changes(
    fills: &[&FillReport],
    metadata: &AHashMap<TradeId, RestTradeMetadata>,
    baseline: &AHashMap<InstrumentId, &PositionStatusReport>,
    positions: &[PositionStatusReport],
    live: &AHashMap<InstrumentId, Option<&UnownedTrade>>,
    included: &AHashMap<InstrumentId, UnixNanos>,
) -> AHashMap<InstrumentId, AHashSet<TradeId>> {
    let mut by_market = AHashMap::new();

    for &fill in fills {
        let id = fill.instrument_id;

        let Some(initial) = baseline.get(&id) else {
            continue;
        };

        let opening = initial.signed_decimal_qty;
        let opening = match (live.get(&id), included.get(&id)) {
            (None, _) => opening,
            (Some(_), Some(ts)) if fill.ts_event > *ts => opening,
            (Some(Some(trade)), None)
                if trade.position_before == Some(opening)
                    && fill.ts_event >= trade.fill.ts_event =>
            {
                opening + trade.signed_qty()
            }
            _ => continue,
        };

        let before = metadata
            .get(&fill.trade_id)
            .and_then(|trade| trade.position_before);
        let (_, fills) = by_market.entry(id).or_insert_with(|| (opening, Vec::new()));
        fills.push((fill, before));
    }

    by_market
        .into_iter()
        .filter_map(|(id, (opening, mut fills))| {
            let current = position_exposure(positions, id);
            position_change_fills(&mut fills, opening, current).map(|matched| (id, matched))
        })
        .collect()
}

fn single_startup_trades(
    live: &AHashMap<TradeId, UnownedTrade>,
) -> AHashMap<InstrumentId, Option<&UnownedTrade>> {
    let mut by_market = AHashMap::new();
    for trade in live.values() {
        by_market
            .entry(trade.fill.instrument_id)
            .and_modify(|single| *single = None)
            .or_insert(Some(trade));
    }

    by_market
}

fn startup_trades_by_market(
    live: &AHashMap<TradeId, UnownedTrade>,
) -> AHashMap<InstrumentId, Vec<&UnownedTrade>> {
    let mut by_market = AHashMap::new();
    for trade in live.values() {
        by_market
            .entry(trade.fill.instrument_id)
            .or_insert_with(Vec::new)
            .push(trade);
    }

    by_market
}

fn startup_trade_chain(mut trades: Vec<&UnownedTrade>) -> Option<(Decimal, Decimal, UnixNanos)> {
    trades.sort_unstable_by_key(|trade| trade.fill.ts_event);
    let (first, rest) = trades.split_first()?;
    let before = first.position_before?;
    let mut after = before + first.signed_qty();
    let mut timestamp = first.fill.ts_event;
    for trade in rest {
        if trade.fill.ts_event == timestamp || trade.position_before != Some(after) {
            return None;
        }

        after += trade.signed_qty();
        timestamp = trade.fill.ts_event;
    }

    Some((before, after, timestamp))
}

fn position_exposure(reports: &[PositionStatusReport], instrument: InstrumentId) -> Decimal {
    reports
        .iter()
        .find(|report| report.instrument_id == instrument)
        .map_or(Decimal::ZERO, |report| report.signed_decimal_qty)
}

fn combine_startup_fills(
    orders: &[OrderStatusReport],
    executed: &mut AHashMap<InstrumentId, Decimal>,
    live: &mut AHashMap<TradeId, UnownedTrade>,
    included: &AHashMap<InstrumentId, UnixNanos>,
) -> Vec<Arc<FillReport>> {
    if included.is_empty()
        && !live
            .values()
            .any(|trade| executed.contains_key(&trade.fill.instrument_id))
    {
        return Vec::new();
    }

    let orders: AHashMap<_, _> = orders
        .iter()
        .map(|order| (order.venue_order_id, order))
        .collect();

    let unpaired: AHashSet<_> = live
        .values()
        .filter(|trade| {
            orders.get(&trade.fill.venue_order_id).is_none_or(|order| {
                fills_for_order(order, std::iter::once(trade.fill.as_ref()))
                    .next()
                    .is_none()
            })
        })
        .map(|trade| trade.fill.instrument_id)
        .collect();

    let mut combined = Vec::new();
    live.retain(|_, trade| {
        let market = trade.fill.instrument_id;
        if unpaired.contains(&market) {
            return true;
        }

        if !included.contains_key(&market) {
            let Some(exposure) = executed.get_mut(&market) else {
                return true;
            };

            *exposure += trade.signed_qty();
        }

        combined.push(Arc::clone(&trade.fill));
        false
    });

    combined
}

pub(super) fn startup_status_revision(report: &OrderStatusReport) -> (UnixNanos, bool, Decimal) {
    (
        report.ts_last,
        report.order_status.is_closed(),
        report.filled_qty.as_decimal(),
    )
}

fn startup_order_needs_history(
    report: &OrderStatusReport,
    recovery: &StartupTradeRecovery,
    streamed_orders: &AHashSet<VenueOrderId>,
) -> bool {
    let older = recovery
        .history_start
        .is_none_or(|start| report.ts_accepted < start);
    older
        && (startup_has_current_terminal(report, recovery.cutoff, streamed_orders)
            || (report.order_status == OrderStatus::PartiallyFilled
                && streamed_orders.contains(&report.venue_order_id)))
}

fn startup_has_current_terminal(
    report: &OrderStatusReport,
    cutoff: UnixNanos,
    streamed_orders: &AHashSet<VenueOrderId>,
) -> bool {
    report.order_status == OrderStatus::Filled
        && (report.ts_last >= cutoff || streamed_orders.contains(&report.venue_order_id))
}

fn merge_startup_order_status(
    current: &mut OrderStatusReport,
    streamed: &OrderStatusReport,
    ts_start: UnixNanos,
    recover_partial: bool,
) -> bool {
    if streamed.order_status != OrderStatus::Filled
        && !(recover_partial && streamed.order_status == OrderStatus::PartiallyFilled)
    {
        return false;
    }

    if !current.order_status.is_closed()
        && streamed.filled_qty >= current.filled_qty
        && startup_status_revision(streamed) > startup_status_revision(current)
    {
        let client_order_id = current.client_order_id.or(streamed.client_order_id);
        *current = streamed.clone();
        current.client_order_id = client_order_id;
        return true;
    }

    current.order_status == OrderStatus::Filled
        && streamed.order_status == OrderStatus::Filled
        && streamed.ts_init >= ts_start
}

fn startup_fills_missing<'a>(
    report: &'a OrderStatusReport,
    order: Option<&OrderAny>,
    fills: impl Iterator<Item = &'a FillReport>,
) -> bool {
    let mut seen = AHashSet::new();

    let native: Decimal = fills_for_order(report, fills)
        .filter(|fill| {
            order.is_none_or(|order| !order.trade_ids().contains(&&fill.trade_id))
                && seen.insert(fill.trade_id)
        })
        .map(|fill| fill.last_qty.as_decimal())
        .sum();

    let booked = order.map_or(Decimal::ZERO, |order| order.filled_qty().as_decimal());
    report.filled_qty.as_decimal() > native + booked
}

impl LighterExecutionClient {
    async fn recover_startup_trade_history(
        &self,
        recovery: &mut StartupTradeRecovery,
        live: &AHashMap<TradeId, UnownedTrade>,
        streamed_orders: &AHashSet<VenueOrderId>,
        orders: &[OrderStatusReport],
        fills: &mut FillSweep,
    ) -> bool {
        if time::Instant::now() >= recovery.deadline {
            return false;
        }

        let candidates = {
            let cache = self.core.cache();
            orders
                .iter()
                .filter(|report| {
                    !recovery.attempted.contains(&report.venue_order_id)
                        && startup_order_needs_history(report, recovery, streamed_orders)
                })
                .filter(|report| {
                    let order = cache
                        .client_order_id(&report.venue_order_id)
                        .and_then(|id| cache.order(id));
                    order
                        .as_ref()
                        .is_none_or(|order| order.strategy_id().is_external())
                        && !report
                            .client_order_id
                            .is_some_and(|id| self.dispatch.order_identity(&id).is_some())
                        && startup_fills_missing(
                            report,
                            order.as_deref(),
                            fills
                                .reports
                                .iter()
                                .chain(live.values().map(|trade| trade.fill.as_ref())),
                        )
                })
                .collect::<Vec<_>>()
        };

        if candidates.is_empty() {
            return false;
        }

        let Some(context) = self.child_probe_context() else {
            return false;
        };

        let deadline = recovery.deadline;

        let lookup = async {
            for report in candidates {
                if !recovery.attempted.insert(report.venue_order_id) {
                    continue;
                }

                if let Err(e) = self
                    .collect_startup_order_trades(report, fills, &context)
                    .await
                {
                    log::warn!(
                        target: LOG_TARGET, "Lighter startup trade lookup failed for {}: {}",
                        report.venue_order_id,
                        scrub_auth(&format!("{e:#}")),
                    );
                }
            }
        };

        tokio::select! {
            biased;
            () = lookup => {}
            () = time::sleep_until(deadline) => {
                log::warn!(target: LOG_TARGET, "Lighter startup trade lookup timed out");
            }
        }

        true
    }

    async fn collect_startup_order_trades(
        &self,
        report: &OrderStatusReport,
        fills: &mut FillSweep,
        context: &AckedOrderProbeContext,
    ) -> anyhow::Result<()> {
        let market_index = self
            .registry
            .market_index(&report.instrument_id)
            .context("missing Lighter market for startup trade lookup")?;

        let instrument = self
            .core
            .cache()
            .instrument(&report.instrument_id)
            .cloned()
            .or_else(|| {
                LIGHTER_INSTRUMENT_CACHE
                    .get(&report.instrument_id)
                    .map(|entry| entry.value().clone())
            })
            .context("missing Lighter instrument for startup trade lookup")?;

        let order_index = report.venue_order_id.as_str().parse()?;
        let account_index = context.credential.account_index();
        let trades = collect_order_trades(market_index, order_index, context).await?;
        for trade in trades {
            let mut fill = parse_ws_fill_report(
                &trade,
                account_index,
                &instrument,
                report.account_id,
                report.ts_init,
            )?
            .context("startup trade does not belong to the Lighter account")?;
            anyhow::ensure!(
                fills_for_order(report, std::iter::once(&fill))
                    .next()
                    .is_some(),
                "startup trade does not match Lighter order {}",
                report.venue_order_id,
            );
            fill.client_order_id = report.client_order_id.or(fill.client_order_id);

            if let Entry::Vacant(entry) = fills.trade_metadata.entry(fill.trade_id) {
                let user_is_bidder = trade.bid_account_id == account_index;
                entry.insert(RestTradeMetadata {
                    order_version: trade_order_version(&trade, user_is_bidder),
                    position_before: trade_position_before(&trade, user_is_bidder),
                });

                fills.reports.push(fill);
            }
        }

        Ok(())
    }

    pub(super) async fn startup_positions(
        &self,
        cmd: &GeneratePositionStatusReports,
        initial: &(Vec<PositionStatusReport>, PositionSnapshotCoverage),
        history_start: Option<UnixNanos>,
        scope: &AHashSet<InstrumentId>,
        orders: &mut Vec<OrderStatusReport>,
        fills: &mut FillSweep,
    ) -> anyhow::Result<(Vec<PositionStatusReport>, bool, PositionSnapshotCoverage)> {
        let mut recovery = StartupTradeRecovery {
            cutoff: UnixNanos::from_seconds(cmd.ts_init.as_seconds()),
            history_start,
            deadline: time::Instant::now() + TERMINAL_FILL_DELAY,
            attempted: AHashSet::new(),
        };

        let converged = loop {
            let notifier = self.dispatch.startup_evidence_changed.notified();
            tokio::pin!(notifier);
            notifier.as_mut().enable();

            let rest_count = fills.reports.len();
            fills.reports.retain(|fill| {
                !matches!(
                    self.dispatch.trade_source(fill.trade_id),
                    Some(TradeDedupSource::Live)
                )
            });

            let (positions, mut complete, coverage) = self.cached_position_reports(cmd)?;
            if fills.reports.len() != rest_count {
                self.retain_mass_status_orders(orders, fills, &mut complete);
            }

            let mut live_fills = self.startup_live_fills(scope);
            let streamed_orders = self.recover_startup_orders(
                orders,
                &fills.reports,
                &live_fills,
                scope,
                cmd.ts_init,
                &recovery,
            );

            if self
                .recover_startup_trade_history(
                    &mut recovery,
                    &live_fills,
                    &streamed_orders,
                    orders,
                    fills,
                )
                .await
            {
                continue;
            }

            let mut included = self.startup_included_positions(initial, &coverage, &live_fills);
            let (mut executed, unmatched) = self.startup_rest_executions(
                cmd.ts_init,
                initial,
                &positions,
                orders,
                fills,
                &live_fills,
                &included,
            );
            self.retain_startup_inclusions(
                &mut included,
                &initial.0,
                &positions,
                &executed,
                &fills.reports,
                &live_fills,
            );

            let paired = combine_startup_fills(orders, &mut executed, &mut live_fills, &included);
            let paired_ids: AHashSet<_> = paired.iter().map(|fill| fill.trade_id).collect();
            let opening =
                self.startup_opening_positions(initial, &positions, &coverage, &live_fills);
            let queued = live_fills
                .values()
                .map(|trade| trade.fill.instrument_id)
                .collect();

            let gap = unmatched
                .or_else(|| {
                    self.startup_order_gap(
                        &recovery,
                        orders,
                        fills
                            .reports
                            .iter()
                            .filter(|fill| !paired_ids.contains(&fill.trade_id))
                            .chain(paired.iter().map(AsRef::as_ref)),
                        &live_fills,
                        &streamed_orders,
                    )
                })
                .or_else(|| {
                    self.startup_position_gap(
                        &initial.0, &positions, &coverage, &executed, &queued, scope,
                    )
                })
                .or_else(|| {
                    self.startup_queued_position_gap(
                        initial,
                        &positions,
                        &coverage,
                        &live_fills,
                        &opening,
                    )
                });

            if let Some(instrument) = gap {
                anyhow::ensure!(
                    time::Instant::now() < recovery.deadline,
                    "Lighter startup requires matching position and trade evidence for {instrument}",
                );
                tokio::select! {
                    biased;
                    () = notifier => {}
                    () = time::sleep_until(recovery.deadline) => {}
                }
                continue;
            }

            break StartupConvergedPositions {
                positions,
                complete,
                coverage,
                paired,
                paired_ids,
                opening,
                queued,
                live_fills,
            };
        };

        self.finalize_startup_positions(cmd.ts_init, scope, orders, fills, converged)
    }

    fn finalize_startup_positions(
        &self,
        ts_init: UnixNanos,
        scope: &AHashSet<InstrumentId>,
        orders: &mut Vec<OrderStatusReport>,
        fills: &mut FillSweep,
        converged: StartupConvergedPositions<'_>,
    ) -> anyhow::Result<(Vec<PositionStatusReport>, bool, PositionSnapshotCoverage)> {
        let StartupConvergedPositions {
            mut positions,
            mut complete,
            mut coverage,
            paired,
            paired_ids,
            mut opening,
            queued,
            live_fills,
        } = converged;

        // A retained perpetual row is not a current position; payouts need the binary option row
        let mut omitted = BTreeSet::new();

        let mut keep_current = |id: InstrumentId| {
            let keep = is_binary_option_instrument(id) || self.covers_startup_market(&coverage, id);
            if !keep && (scope.is_empty() || scope.contains(&id)) {
                omitted.insert(id);
            }

            keep
        };

        positions.retain(|report| keep_current(report.instrument_id));
        opening.retain(|report| keep_current(report.instrument_id));

        if !omitted.is_empty() {
            complete = false;
            log::warn!(
                target: LOG_TARGET, "Lighter startup omits positions without current venue data: {}",
                omitted.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "),
            );
        }

        let touched = paired.iter().map(|fill| fill.instrument_id);
        complete &= self.add_flat_mass_status_positions(
            &mut positions,
            &coverage,
            touched,
            ts_init,
            self.clock.get_time_ns(),
        );
        fills
            .reports
            .retain(|fill| !paired_ids.contains(&fill.trade_id));
        fills
            .reports
            .extend(paired.iter().map(|fill| fill.as_ref().clone()));

        if !queued.is_empty() {
            complete = false;
            self.retain_startup_history(orders, fills, &live_fills)?;
            positions.retain(|report| !queued.contains(&report.instrument_id));
            positions.extend(opening.into_iter().cloned());

            for market in &queued {
                if let Some(market_id) = self.registry.market_index(market) {
                    coverage.mark_market_skipped(market_id, is_binary_option_instrument(*market));
                }
            }
        }

        if !scope.is_empty() {
            positions.retain(|report| scope.contains(&report.instrument_id));
        }

        Ok((positions, complete, coverage))
    }

    fn retain_startup_inclusions(
        &self,
        included: &mut AHashMap<InstrumentId, UnixNanos>,
        initial: &[PositionStatusReport],
        positions: &[PositionStatusReport],
        executed: &AHashMap<InstrumentId, Decimal>,
        fills: &[FillReport],
        live: &AHashMap<TradeId, UnownedTrade>,
    ) {
        included.retain(|market, streamed_at| {
            let unchanged =
                position_exposure(initial, *market) == position_exposure(positions, *market);

            match executed.get(market) {
                Some(delta) if delta.is_zero() => true,
                Some(_) if unchanged => self
                    .startup_rest_fills(fills, live)
                    .filter(|fill| fill.instrument_id == *market)
                    .any(|fill| fill.ts_event >= *streamed_at),
                Some(_) => true,
                None => unchanged,
            }
        });
    }

    fn recover_startup_orders(
        &self,
        orders: &mut Vec<OrderStatusReport>,
        fills: &[FillReport],
        live: &AHashMap<TradeId, UnownedTrade>,
        scope: &AHashSet<InstrumentId>,
        ts_start: UnixNanos,
        recovery: &StartupTradeRecovery,
    ) -> AHashSet<VenueOrderId> {
        let unowned = self.dispatch.unowned_orders.lock();
        let mut streamed_orders: AHashSet<_> = live
            .values()
            .map(|trade| trade.fill.venue_order_id)
            .collect();

        if unowned.is_empty() && live.is_empty() {
            return streamed_orders;
        }

        let bundled = collect_bundled_startup_statuses(live);

        let latest = |key: (VenueOrderId, InstrumentId, Option<OrderSide>), account_id| {
            let pending = unowned
                .get(&key)
                .and_then(|order| order.pending_status.as_deref());
            pending
                .into_iter()
                .chain(bundled.get(&key).copied())
                .filter(|report| report.account_id == account_id)
                .max_by_key(|report| startup_status_revision(report))
        };

        let updated: Vec<_> = orders
            .iter_mut()
            .filter_map(|current| {
                let key = (
                    current.venue_order_id,
                    current.instrument_id,
                    current.order_side,
                );

                let report = latest(key, current.account_id)?;
                let recover_partial =
                    startup_order_needs_history(report, recovery, &streamed_orders);
                merge_startup_order_status(current, report, ts_start, recover_partial)
                    .then_some(current.venue_order_id)
            })
            .collect();

        streamed_orders.extend(updated);

        let mut reported: AHashSet<_> = orders.iter().map(|report| report.venue_order_id).collect();

        let pending = unowned
            .iter()
            .filter_map(|(_, order)| order.pending_status.as_deref())
            .filter(|report| {
                self.includes_instrument(report.instrument_id)
                    && report.order_status == OrderStatus::Filled
                    && report.ts_init >= ts_start
                    && report.account_id == self.core.account_id
                    && (scope.is_empty() || scope.contains(&report.instrument_id))
            });

        orders.extend(
            pending
                .filter(|report| reported.insert(report.venue_order_id))
                .inspect(|report| {
                    streamed_orders.insert(report.venue_order_id);
                })
                .cloned(),
        );

        for fill in fills
            .iter()
            .chain(live.values().map(|trade| trade.fill.as_ref()))
        {
            if reported.contains(&fill.venue_order_id) {
                continue;
            }

            let key = (
                fill.venue_order_id,
                fill.instrument_id,
                Some(fill.order_side),
            );

            let Some(report) = latest(key, fill.account_id) else {
                continue;
            };

            if report.order_status == OrderStatus::Filled && report.ts_init >= ts_start {
                streamed_orders.insert(report.venue_order_id);
            }

            reported.insert(fill.venue_order_id);
            orders.push(report.clone());
        }

        streamed_orders
    }

    fn retain_startup_history(
        &self,
        orders: &mut Vec<OrderStatusReport>,
        fills: &mut FillSweep,
        live: &AHashMap<TradeId, UnownedTrade>,
    ) -> anyhow::Result<()> {
        let mut by_order = AHashMap::new();

        for trade in live.values() {
            let status = trade
                .paired_status
                .as_ref()
                .map(|status| (status.ts_last, status.order_status.is_closed()));
            let (paired_status, qty, latest_trade) = by_order
                .entry((trade.fill.venue_order_id, trade.fill.instrument_id))
                .or_insert((status, Decimal::ZERO, trade.fill.ts_event));
            *paired_status = paired_status
                .zip(status)
                .map(|(previous, current)| previous.max(current));
            *qty += trade.fill.last_qty.as_decimal();
            *latest_trade = (*latest_trade).max(trade.fill.ts_event);
        }

        fills
            .reports
            .retain(|fill| !live.contains_key(&fill.trade_id));
        let cache = self.core.cache();

        for mut report in std::mem::take(orders) {
            let Some(&(paired_status, queued_qty, last_trade)) =
                by_order.get(&(report.venue_order_id, report.instrument_id))
            else {
                orders.push(report);
                continue;
            };

            let order = cache
                .client_order_id(&report.venue_order_id)
                .and_then(|id| cache.order(id));

            let replay_qty: Decimal = fills_for_order(&report, &fills.reports)
                .filter(|fill| {
                    order
                        .as_ref()
                        .is_none_or(|order| !order.trade_ids().contains(&&fill.trade_id))
                })
                .map(|fill| fill.last_qty.as_decimal())
                .sum();

            let booked = order
                .as_ref()
                .map_or(Decimal::ZERO, |order| order.filled_qty().as_decimal());

            let (previous_ts, previous_closed) = paired_status.unwrap_or((last_trade, false));
            let terminal_ts = report.ts_last;
            let previous_ts = if terminal_ts == UnixNanos::from_seconds(terminal_ts.as_seconds()) {
                UnixNanos::from_seconds(previous_ts.as_seconds())
            } else {
                previous_ts
            };

            if matches!(
                report.order_status,
                OrderStatus::Canceled | OrderStatus::Expired
            ) && (previous_ts, previous_closed) < (terminal_ts, true)
                && report.filled_qty.as_decimal() == booked + replay_qty + queued_qty
            {
                let event = ExecutionReport::Order(Box::new(report.clone()));
                self.emitter.try_send_execution_report(event)?;
            }

            if replay_qty.is_zero() && (paired_status.is_some() || order.is_some()) {
                continue;
            }

            retain_order_shape(&mut report);

            if !replay_qty.is_zero() {
                let filled_qty =
                    Quantity::from_decimal_dp(booked + replay_qty, report.filled_qty.precision)?;
                anyhow::ensure!(
                    filled_qty < report.quantity,
                    "Lighter earlier fills leave no room for the queued trade on {}",
                    report.venue_order_id,
                );
                report.filled_qty = filled_qty;
                report.order_status = OrderStatus::PartiallyFilled;
            }

            orders.push(report);
        }

        Ok(())
    }

    fn startup_queued_position_gap(
        &self,
        initial: &(Vec<PositionStatusReport>, PositionSnapshotCoverage),
        positions: &[PositionStatusReport],
        coverage: &PositionSnapshotCoverage,
        live: &AHashMap<TradeId, UnownedTrade>,
        opening_positions: &[&PositionStatusReport],
    ) -> Option<InstrumentId> {
        let cache = self.core.cache();
        startup_trades_by_market(live)
            .into_iter()
            .find_map(|(id, trades)| {
                let is_tracked_position_product = self.is_tracked_startup_position_product(
                    &cache,
                    id,
                    !is_binary_option_instrument(id),
                );

                if !is_tracked_position_product {
                    return None;
                }

                let initial_covered = self.covers_startup_market(&initial.1, id);
                let covered = self.covers_startup_market(coverage, id);
                let opening = position_exposure(&initial.0, id);
                let current = position_exposure(positions, id);
                let qty: Decimal = trades.iter().map(|trade| trade.signed_qty()).sum();
                if opening_positions
                    .iter()
                    .any(|report| report.instrument_id == id)
                {
                    let disagrees = covered && current != opening && current != opening + qty;
                    return disagrees.then_some(id);
                }

                let cached = self.cached_position_exposure(&cache, id);
                if current != cached {
                    return (!covered || current != cached + qty).then_some(id);
                }

                let agrees = (initial_covered && opening == cached) || (covered && qty.is_zero());
                let starts_at_cache = trades.len() == 1
                    || startup_trade_chain(trades).is_some_and(|(before, _, _)| before == cached);
                (!(agrees && starts_at_cache)).then_some(id)
            })
    }

    fn startup_opening_positions<'a>(
        &self,
        initial: &'a (Vec<PositionStatusReport>, PositionSnapshotCoverage),
        positions: &[PositionStatusReport],
        coverage: &PositionSnapshotCoverage,
        live: &AHashMap<TradeId, UnownedTrade>,
    ) -> Vec<&'a PositionStatusReport> {
        initial
            .0
            .iter()
            .filter(|report| {
                let id = report.instrument_id;
                if !self.covers_startup_market(&initial.1, id) {
                    return false;
                }

                let mut fills = live.values().filter(|trade| trade.fill.instrument_id == id);

                let Some(first) = fills.next() else {
                    return false;
                };

                let opening = report.signed_decimal_qty;
                if fills.clone().next().is_none()
                    && let Some(before) = first.position_before
                {
                    return opening == before;
                }

                let delta =
                    fills.map(UnownedTrade::signed_qty).sum::<Decimal>() + first.signed_qty();
                !delta.is_zero()
                    && self.covers_startup_market(coverage, id)
                    && position_exposure(positions, id) == opening + delta
            })
            .collect()
    }

    fn startup_included_positions(
        &self,
        initial: &(Vec<PositionStatusReport>, PositionSnapshotCoverage),
        coverage: &PositionSnapshotCoverage,
        live: &AHashMap<TradeId, UnownedTrade>,
    ) -> AHashMap<InstrumentId, UnixNanos> {
        let cache = self.core.cache();
        startup_trades_by_market(live)
            .into_iter()
            .filter_map(|(id, trades)| {
                let (before, after, timestamp) = startup_trade_chain(trades)?;

                let tracked_product = self.is_tracked_startup_position_product(&cache, id, false);
                let covered = tracked_product
                    && self.covers_startup_market(&initial.1, id)
                    && self.covers_startup_market(coverage, id);

                (covered && before != after && position_exposure(&initial.0, id) == after)
                    .then_some((id, timestamp))
            })
            .collect()
    }

    fn startup_live_fills(
        &self,
        scope: &AHashSet<InstrumentId>,
    ) -> AHashMap<TradeId, UnownedTrade> {
        let _events = self.dispatch.order_events.lock();
        let cache = self.core.cache();
        self.dispatch
            .unowned_live_trades()
            .into_iter()
            .filter(|(_, trade)| self.includes_instrument(trade.fill.instrument_id))
            .filter(|(_, trade)| scope.is_empty() || scope.contains(&trade.fill.instrument_id))
            .filter(|(trade_id, trade)| {
                cache
                    .client_order_id(&trade.fill.venue_order_id)
                    .and_then(|id| cache.order(id))
                    .is_none_or(|order| {
                        order.account_id() != Some(self.core.account_id)
                            || order.instrument_id() != trade.fill.instrument_id
                            || !order.trade_ids().contains(&trade_id)
                    })
            })
            .collect()
    }

    fn startup_order_gap<'a>(
        &self,
        recovery: &StartupTradeRecovery,
        orders: &[OrderStatusReport],
        fills: impl Iterator<Item = &'a FillReport>,
        live: &'a AHashMap<TradeId, UnownedTrade>,
        streamed_orders: &AHashSet<VenueOrderId>,
    ) -> Option<InstrumentId> {
        let cache = self.core.cache();
        let live_orders: AHashSet<_> = live
            .values()
            .map(|trade| (trade.fill.venue_order_id, trade.fill.instrument_id))
            .collect();
        let mut fills_by_order = AHashMap::new();
        for fill in fills.chain(live.values().map(|trade| trade.fill.as_ref())) {
            fills_by_order
                .entry(fill.venue_order_id)
                .or_insert_with(Vec::new)
                .push(fill);
        }

        orders.iter().find_map(|report| {
            let recent = report.ts_last >= recovery.cutoff;

            if report.filled_qty.is_zero()
                || report
                    .client_order_id
                    .is_some_and(|id| self.dispatch.order_identity(&id).is_some())
            {
                return None;
            }

            let order = cache
                .client_order_id(&report.venue_order_id)
                .and_then(|id| cache.order(id));

            if order
                .as_ref()
                .is_some_and(|order| !order.strategy_id().is_external())
            {
                return None;
            }

            let covered = recovery
                .history_start
                .is_some_and(|start| report.ts_accepted >= start);

            let needs_native_fills = match report.order_status {
                OrderStatus::Filled
                    if startup_has_current_terminal(report, recovery.cutoff, streamed_orders) =>
                {
                    true
                }
                OrderStatus::Canceled | OrderStatus::Expired
                    if streamed_orders.contains(&report.venue_order_id) =>
                {
                    true
                }
                OrderStatus::PartiallyFilled
                    if startup_order_needs_history(report, recovery, streamed_orders) =>
                {
                    true
                }
                _ if live_orders.contains(&(report.venue_order_id, report.instrument_id)) => false,
                OrderStatus::Filled => covered,
                OrderStatus::PartiallyFilled if recent => {
                    covered
                        || order.as_ref().is_some_and(|order| {
                            order.is_open() && report.ts_last >= order.ts_last()
                        })
                }
                _ => recent && covered,
            };

            if !needs_native_fills {
                return None;
            }

            let matching_order_fills = fills_by_order
                .get(&report.venue_order_id)
                .into_iter()
                .flatten()
                .copied();

            startup_fills_missing(report, order.as_deref(), matching_order_fills)
                .then_some(report.instrument_id)
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "startup evidence ties native fills to their orders and both position snapshots"
    )]
    fn startup_rest_executions(
        &self,
        ts_start: UnixNanos,
        initial: &(Vec<PositionStatusReport>, PositionSnapshotCoverage),
        positions: &[PositionStatusReport],
        orders: &[OrderStatusReport],
        fills: &FillSweep,
        live_fills: &AHashMap<TradeId, UnownedTrade>,
        included: &AHashMap<InstrumentId, UnixNanos>,
    ) -> (AHashMap<InstrumentId, Decimal>, Option<InstrumentId>) {
        let cache = self.core.cache();
        let orders: AHashMap<_, _> = orders.iter().map(|r| (r.venue_order_id, r)).collect();
        let baseline: AHashMap<_, _> = initial
            .0
            .iter()
            .filter(|report| self.covers_startup_market(&initial.1, report.instrument_id))
            .map(|report| (report.instrument_id, report))
            .collect();
        let mut executed = AHashMap::<InstrumentId, Decimal>::new();
        let mut unmatched = None;
        let mut earlier = AHashMap::<InstrumentId, Decimal>::new();
        let live_markets = single_startup_trades(live_fills);
        let retained_markets: AHashSet<_> = initial
            .0
            .iter()
            .map(|report| report.instrument_id)
            .collect();

        let rest_fills: Vec<_> = self
            .startup_rest_fills(&fills.reports, live_fills)
            .collect();
        let transitions = rest_position_changes(
            &rest_fills,
            &fills.trade_metadata,
            &baseline,
            positions,
            &live_markets,
            included,
        );

        for fill in rest_fills {
            let id = fill.instrument_id;

            let order = cache
                .client_order_id(&fill.venue_order_id)
                .and_then(|id| cache.order(id))
                .filter(|order| {
                    order.account_id() == Some(fill.account_id)
                        && order.instrument_id() == id
                        && order.order_side() == fill.order_side
                });

            if order
                .as_ref()
                .is_some_and(|order| order.trade_ids().contains(&&fill.trade_id))
            {
                continue;
            }

            let position_before = fills
                .trade_metadata
                .get(&fill.trade_id)
                .and_then(|metadata| metadata.position_before);
            let exposure = position_exposure(positions, id);

            let recent = transitions.get(&id).map_or_else(
                || {
                    fill_in_startup_window(
                        fill,
                        ts_start,
                        baseline.get(&id).copied(),
                        exposure,
                        position_before,
                    )
                },
                |matched| matched.contains(&fill.trade_id),
            );

            let has_order = order.is_some()
                || orders.get(&fill.venue_order_id).is_some_and(|report| {
                    fills_for_order(report, std::iter::once(fill))
                        .next()
                        .is_some()
                });

            if !has_order {
                unmatched = (recent || fill.ts_event >= ts_start)
                    .then_some(id)
                    .or(unmatched);
                continue;
            }

            if recent {
                *executed.entry(id).or_default() += fill_signed_qty(fill);
            } else if !retained_markets.contains(&id)
                && !live_markets.contains_key(&id)
                && !exposure.is_zero()
            {
                *earlier.entry(id).or_default() += fill_signed_qty(fill);
            }
        }

        for (instrument, qty) in earlier {
            executed.entry(instrument).or_insert(qty);
        }

        (executed, unmatched)
    }

    fn is_tracked_startup_position_product(
        &self,
        cache: &Cache,
        instrument_id: InstrumentId,
        default_if_missing: bool,
    ) -> bool {
        let classify = |instrument: &InstrumentAny| match instrument {
            InstrumentAny::CryptoPerpetual(_) => true,
            InstrumentAny::BinaryOption(_) => {
                self.binary_options_config().is_some()
                    && !is_binary_option_in_payout(
                        &self.binary_option_state,
                        &self.dispatch,
                        &self.registry,
                        instrument_id,
                        self.clock.get_time_ns(),
                    )
            }
            _ => false,
        };

        if let Some(instrument) = cache.instrument(&instrument_id) {
            classify(instrument)
        } else if let Some(instrument) = LIGHTER_INSTRUMENT_CACHE.get(&instrument_id) {
            classify(instrument.value())
        } else {
            default_if_missing
        }
    }

    fn startup_rest_fills<'a>(
        &'a self,
        fills: &'a [FillReport],
        live_fills: &'a AHashMap<TradeId, UnownedTrade>,
    ) -> impl Iterator<Item = &'a FillReport> {
        let cache = self.core.cache();
        fills.iter().filter(move |fill| {
            !live_fills.contains_key(&fill.trade_id)
                && self.is_tracked_startup_position_product(&cache, fill.instrument_id, false)
        })
    }

    fn covers_startup_market(&self, coverage: &PositionSnapshotCoverage, id: InstrumentId) -> bool {
        self.registry
            .market_index(&id)
            .is_some_and(|market| coverage.covers_market(market, is_binary_option_instrument(id)))
    }

    fn startup_position_gap(
        &self,
        initial: &[PositionStatusReport],
        positions: &[PositionStatusReport],
        coverage: &PositionSnapshotCoverage,
        executed: &AHashMap<InstrumentId, Decimal>,
        queued: &AHashSet<InstrumentId>,
        scope: &AHashSet<InstrumentId>,
    ) -> Option<InstrumentId> {
        let cache = self.core.cache();
        let mut check: BTreeSet<_> = executed.keys().copied().collect();

        for position in initial.iter().chain(positions) {
            let id = position.instrument_id;
            if position_exposure(initial, id) != position_exposure(positions, id)
                && self.covers_startup_market(coverage, id)
                && !is_binary_option_in_payout(
                    &self.binary_option_state,
                    &self.dispatch,
                    &self.registry,
                    id,
                    self.clock.get_time_ns(),
                )
            {
                check.insert(id);
            }
        }

        check
            .into_iter()
            .filter(|id| scope.is_empty() || scope.contains(id))
            .find(|id| {
                let initial_qty = position_exposure(initial, *id);
                let exposure = position_exposure(positions, *id);
                let cached = self.cached_position_exposure(&cache, *id);
                let covered = self.covers_startup_market(coverage, *id);

                let Some(change) = executed.get(id).copied() else {
                    return !queued.contains(id) && exposure != cached;
                };

                !covered
                    || queued.contains(id)
                    || (exposure != cached + change && exposure != initial_qty + change)
            })
    }

    fn cached_position_exposure(&self, cache: &Cache, instrument_id: InstrumentId) -> Decimal {
        cache
            .positions_open_refs(
                None,
                Some(&instrument_id),
                None,
                Some(&self.core.account_id),
                None,
            )
            .into_iter()
            .map(|position| position.signed_decimal_qty())
            .sum()
    }
}

struct StartupConvergedPositions<'a> {
    positions: Vec<PositionStatusReport>,
    complete: bool,
    coverage: PositionSnapshotCoverage,
    paired: Vec<Arc<FillReport>>,
    paired_ids: AHashSet<TradeId>,
    opening: Vec<&'a PositionStatusReport>,
    queued: AHashSet<InstrumentId>,
    live_fills: AHashMap<TradeId, UnownedTrade>,
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::{AHashMap, AHashSet};
    use axum::{Router, extract::Query, response::IntoResponse, routing::get};
    use futures_util::FutureExt;
    use nautilus_common::{
        cache::Cache,
        clients::ExecutionClient,
        clock::{Clock, VirtualClock},
        messages::{
            ExecutionEvent,
            execution::{
                GenerateFillReports, GenerateOrderStatusReport, GeneratePositionStatusReports,
                QueryOrder,
            },
        },
        msgbus,
        msgbus::TypedHandler,
    };
    use nautilus_core::{
        DurationNanos, UUID4, UnixNanos,
        time::{AtomicTime, get_atomic_clock_realtime},
    };
    use nautilus_execution::engine::ExecutionEngine;
    use nautilus_live::manager::{ExecutionManager, ExecutionManagerConfig};
    use nautilus_model::{
        accounts::AccountAny,
        enums::{
            ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType,
            PositionSide,
        },
        events::OrderEventAny,
        identifiers::{ClientOrderId, InstrumentId, PositionId, TradeId, VenueOrderId},
        instruments::{Instrument, InstrumentAny, stubs::currency_pair_ethusdt},
        orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        reports::{ExecutionMassStatus, FillReport, PositionStatusReport},
        types::{Currency, Money, Price, Quantity},
    };
    use nautilus_testkit::clock::with_clock_hold;
    use parking_lot::Mutex;
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::{
        super::{
            LighterExecutionClient, ORDER_EVENTS_PATTERN,
            fixtures::{
                DispatcherRig, TEST_ACCOUNT_INDEX_I64, TEST_MARKET_INDEX, account_id,
                binary_option_fixture_instrument, cache_accepted_order, client_id,
                consume_reduce_events, create_execution_client, create_execution_client_with_cache,
                dispatch_reduce_frame, dispatcher_rig, dispatcher_test_order,
                dispatcher_test_trade, drain_events, forced_probed_index,
                reconciliation_fill_report, reconciliation_raw_order, reduce_order_replay,
                register_test_instrument, replay_startup_execution, replay_startup_trade,
                serve_child_reports, startup_sell_fill, strategy_id, test_margin_account,
                test_native_group, trader_id,
            },
            recovery::TERMINAL_FILL_DELAY,
            reports::{AppliedFillSubscription, FillSweep, RestTradeMetadata},
            stream::{dispatch_lighter_order, dispatch_lighter_trade},
        },
        position_change_fills, startup_status_revision,
    };
    use crate::{
        common::{
            consts::DISCONNECT_TIMEOUT,
            enums::{
                LighterEnvironment, LighterGroupingType, LighterMarketStatus, LighterOrderKind,
                LighterOrderSide, LighterOrderStatus, LighterOrderTimeInForce, LighterProductType,
                LighterTriggerStatus,
            },
        },
        config::LighterBinaryOptionsConfig,
        http::{
            client::LighterHttpClient,
            models::{LighterOrder, LighterTrade},
        },
        websocket::{
            dispatch::{
                LIGHTER_INSTRUMENT_CACHE, PositionSnapshotCoverage, UnownedTrade,
                parse_http_order_to_report,
            },
            parse::{parse_lighter_trade_id, parse_ws_fill_report, parse_ws_order_status_report},
        },
    };

    #[tokio::test]
    async fn native_group_canceled_children_do_not_reappear_after_restart() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument_id,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );

        let venues = [
            VenueOrderId::from("281477001"),
            VenueOrderId::from("281477002"),
            VenueOrderId::from("281477003"),
        ];

        let mut history = native_group_canceled_orders(&orders, &venues);
        for (i, (order, raw)) in orders.iter().zip(&history).enumerate() {
            cache_accepted_order(&cache, order.clone(), venues[i], Some(client_id()));
            let cached = cache
                .borrow()
                .order_owned(&order.client_order_id())
                .unwrap();
            client
                .dispatch
                .restore_reconciled_order(&cached, raw.client_order_index, venues[i], false)
                .unwrap();

            for _ in 0..2 {
                dispatch_lighter_order(
                    raw,
                    &client.dispatch,
                    &client.emitter,
                    &client.registry,
                    account_id(),
                    Some(TEST_ACCOUNT_INDEX_I64),
                    UnixNanos::from(2),
                );
            }
        }

        let events = drain_events(&mut rx);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
        let applied = Rc::new(RefCell::new(Vec::new()));
        let captured = applied.clone();
        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            captured.borrow_mut().push(event.clone());
        });

        msgbus::subscribe_order_events(ORDER_EVENTS_PATTERN.into(), handler.clone(), None);
        let subscription = AppliedFillSubscription(handler);

        for event in events {
            match event {
                ExecutionEvent::Order(event) => engine.process(&event),
                ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
                other => panic!("unexpected cancellation event: {other:?}"),
            }
        }

        let applied = applied.take();
        assert_eq!(applied.len(), 3, "applied cancellation events: {applied:?}");

        for (event, order) in applied.iter().zip(&orders) {
            assert_eq!(event.client_order_id(), order.client_order_id());
            assert!(matches!(event, OrderEventAny::Canceled(_)));
            assert_eq!(
                cache
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .status(),
                OrderStatus::Canceled
            );
        }

        drop(subscription);

        let (mut fresh, fresh_cache, mut fresh_rx) = create_execution_client();
        register_test_instrument(&fresh, &fresh_cache);
        fresh.dispatch.note_active_market(TEST_MARKET_INDEX);
        fresh.dispatch.replace_position_snapshot(&[], &[], &[]);

        for raw in &history[1..] {
            dispatch_lighter_order(
                raw,
                &fresh.dispatch,
                &fresh.emitter,
                &fresh.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(3),
            );
        }

        for (index, venue, sibling, kind) in [
            (45, "281477005", "281477006", LighterOrderKind::StopLoss),
            (46, "281477006", "281477005", LighterOrderKind::TakeProfit),
        ] {
            let mut raw = reconciliation_raw_order(
                index,
                VenueOrderId::from(venue),
                LighterOrderStatus::Canceled,
            );
            raw.order_type = kind;
            raw.time_in_force = LighterOrderTimeInForce::ImmediateOrCancel;
            raw.trigger_status = LighterTriggerStatus::ParentOrder;
            raw.reduce_only = true;
            raw.initial_base_amount = Decimal::ZERO;
            raw.remaining_base_amount = Decimal::ZERO;
            raw.base_size = 0;
            raw.parent_order_index = 281_477_004;
            raw.parent_order_id = "281477004".to_string();
            raw.to_cancel_order_id_0 = sibling.to_string();
            history.push(raw);
        }

        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let history = history.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":history})) }
                }),
            )
            .route(
                "/api/v1/trades",
                get(|| async { axum::Json(serde_json::json!({"code":200,"trades":[]})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        fresh.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        let first = fresh.generate_mass_status(None).await.unwrap().unwrap();
        let second = fresh.generate_mass_status(None).await.unwrap().unwrap();

        let parent_cmd = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from(4),
            Some(instrument_id),
            None,
            Some(venues[0]),
            None,
            None,
            None,
        );

        let parent_report = fresh
            .generate_order_status_report(&parent_cmd)
            .await
            .unwrap()
            .unwrap();

        for venue in &venues[1..] {
            let cmd = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::from(4),
                Some(instrument_id),
                None,
                Some(*venue),
                None,
                None,
                None,
            );

            assert_eq!(
                fresh.generate_order_status_report(&cmd).await.unwrap(),
                None
            );
            let task = fresh.generate_order_status_report_task(&cmd).unwrap();
            task.collection.await;
            assert_eq!((task.finish)().unwrap(), None);
            fresh
                .query_order(QueryOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument_id,
                    ClientOrderId::from(venue.as_str()),
                    Some(*venue),
                    UUID4::new(),
                    UnixNanos::from(5),
                    None,
                    None,
                    None,
                ))
                .unwrap();
        }

        fresh.pending_tasks.begin_shutdown();
        fresh
            .pending_tasks
            .finish_shutdown(Duration::from_secs(2), DISCONNECT_TIMEOUT)
            .await
            .unwrap();
        server.abort();
        let _ = server.await;
        let mut expected_parent = first.order_reports()[&venues[0]].clone();
        expected_parent.report_id = parent_report.report_id;
        expected_parent.ts_init = parent_report.ts_init;
        assert_eq!(parent_report, expected_parent);

        for mass in [&first, &second] {
            assert!(mass.reports_complete());
            assert_eq!(mass.order_reports().len(), 1);
            let parent = &mass.order_reports()[&venues[0]];
            assert_eq!(parent.order_status, OrderStatus::Canceled);
            assert_eq!(parent.quantity, orders[0].quantity());
            assert_eq!(parent.filled_qty, Quantity::from("0.0000"));
            assert_eq!(
                parent.linked_order_ids,
                Some(vec![
                    ClientOrderId::from("281477002"),
                    ClientOrderId::from("281477003")
                ])
            );
            assert!(mass.fill_reports().is_empty());
            assert!(mass.position_reports().is_empty());
        }

        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let mut engine = ExecutionEngine::new(clock.clone(), fresh_cache.clone(), None);
        engine.register_client(Box::new(fresh)).unwrap();
        let engine = Rc::new(RefCell::new(engine));
        let mut manager = ExecutionManager::new(
            clock,
            fresh_cache.clone(),
            ExecutionManagerConfig::default(),
        )
        .unwrap();
        let applied = Rc::new(RefCell::new(Vec::new()));
        let captured = applied.clone();

        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            if matches!(event, OrderEventAny::Canceled(_) | OrderEventAny::Filled(_)) {
                captured.borrow_mut().push(event.clone());
            }
        });

        msgbus::subscribe_order_events(ORDER_EVENTS_PATTERN.into(), handler.clone(), None);
        let subscription = AppliedFillSubscription(handler);
        manager.reconcile_execution_mass_status(&first, &engine);
        manager.reconcile_execution_mass_status(&second, &engine);
        drop(subscription);
        let applied = applied.take();
        assert_eq!(applied.len(), 1, "fresh reconciliation events: {applied:?}");

        let OrderEventAny::Canceled(canceled) = &applied[0] else {
            panic!("expected the parent cancellation");
        };

        assert_eq!(
            canceled.client_order_id,
            ClientOrderId::from(venues[0].as_str())
        );
        assert_eq!(canceled.venue_order_id, Some(venues[0]));
        assert_eq!(
            fresh_cache
                .borrow()
                .orders_total_count(None, None, None, None, None),
            1
        );
        assert!(drain_events(&mut fresh_rx).is_empty());
    }

    fn native_group_canceled_orders(
        orders: &[OrderAny],
        venues: &[VenueOrderId; 3],
    ) -> Vec<LighterOrder> {
        let mut history = Vec::new();

        for (i, order) in orders.iter().enumerate() {
            let mut raw = reconciliation_raw_order(
                42 + i as i64,
                venues[i],
                LighterOrderStatus::CanceledChild,
            );

            raw.initial_base_amount = Decimal::ZERO;
            raw.remaining_base_amount = Decimal::ZERO;
            raw.price = order.price().unwrap().as_decimal();
            raw.trigger_price = order
                .trigger_price()
                .map_or(Decimal::ZERO, |price| price.as_decimal());
            raw.is_ask = i > 0;
            raw.side = Some(if i == 0 {
                LighterOrderSide::Buy
            } else {
                LighterOrderSide::Sell
            });

            raw.reduce_only = i > 0;

            if i == 0 {
                raw.status = LighterOrderStatus::Canceled;
                raw.initial_base_amount = order.quantity().as_decimal();
                raw.to_trigger_order_id_0 = venues[1].to_string();
                raw.to_trigger_order_id_1 = venues[2].to_string();
            } else {
                raw.order_type = if i == 1 {
                    LighterOrderKind::StopLossLimit
                } else {
                    LighterOrderKind::TakeProfitLimit
                };

                raw.parent_order_id = venues[0].to_string();
                raw.to_cancel_order_id_0 = venues[3 - i].to_string();
            }

            history.push(raw);
        }

        history
    }

    #[rstest]
    fn native_group_restores_held_child_before_first_stream_frame() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        let child = orders[1].clone();
        let venue = VenueOrderId::from("281477004");
        cache_accepted_order(&cache, child.clone(), venue, Some(client_id()));
        let cached = cache
            .borrow()
            .order_owned(&child.client_order_id())
            .unwrap();
        client.dispatch.seed_order_restorations(vec![cached]);
        let (_, index) = forced_probed_index(child.client_order_id());
        let mut raw = reconciliation_raw_order(index, venue, LighterOrderStatus::Pending);
        raw.order_type = LighterOrderKind::StopLossLimit;
        raw.initial_base_amount = Decimal::ZERO;
        raw.filled_base_amount = Decimal::ZERO;
        raw.is_ask = true;
        raw.side = Some(LighterOrderSide::Sell);
        raw.reduce_only = true;
        raw.price = Decimal::from(2190);
        raw.trigger_price = Decimal::from(2200);
        dispatch_lighter_order(
            &raw,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let events = drain_events(&mut rx);
        let report = parse_http_order_to_report(
            &raw,
            &client.registry,
            account_id(),
            UnixNanos::from(2),
            &client.dispatch,
        )
        .unwrap();
        let report = client.dispatch.translate_order_cloid(report);
        assert!(
            events.is_empty(),
            "restored pending frame must be a tracked replay: {events:?}"
        );
        assert_eq!(
            cache
                .borrow()
                .order(&child.client_order_id())
                .unwrap()
                .quantity(),
            Quantity::from("0.1000")
        );
        assert_eq!(
            client.dispatch.client_order_index(&child.client_order_id()),
            Some(index)
        );
        assert_eq!(report.client_order_id, Some(child.client_order_id()));
        assert_eq!(report.quantity, Quantity::from("0.1000"));
        assert_eq!(report.parent_order_id, Some(orders[0].client_order_id()));
        assert_eq!(
            report.linked_order_ids,
            Some(vec![orders[2].client_order_id()])
        );
        assert_eq!(report.contingency_type, Some(ContingencyType::Oco));
        assert_eq!(report.order_type, OrderType::StopLimit);
        assert_eq!(report.trigger_price, Some(Price::from("2200.00")));
        assert_eq!(report.price, Some(Price::from("2190.00")));
        assert_eq!(report.order_side, Some(OrderSide::Sell));
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert!(report.reduce_only);
    }

    #[rstest]
    #[case::rest(false, false, false, false)]
    #[case::status_first(true, true, false, false)]
    #[case::trade_first(true, false, false, false)]
    #[case::late_trade(true, true, true, false)]
    #[case::position_first(true, true, false, true)]
    #[tokio::test(start_paused = true)]
    async fn mass_status_reconciles_resting_order_filled_during_startup(
        #[case] queued: bool,
        #[case] status_first: bool,
        #[case] late: bool,
        #[case] position_first: bool,
    ) {
        let mut rig = dispatcher_rig("STARTUP-FILL");
        let (open, terminal, trade) = startup_sell_fill(&rig);
        let venue_order_id = VenueOrderId::new(&open.order_id);
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .unwrap()
            .value()
            .clone();
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache.borrow_mut().add_instrument(instrument).unwrap();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        let mut client = create_execution_client_with_cache(cache.clone());
        client.registry = rig.registry.clone();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();

        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(&mut client, ts_fill);

        let position = PositionStatusReport::new(
            account_id(),
            rig.instrument_id,
            PositionSide::Short,
            Quantity::from("0.0050"),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trade.price),
        );

        let cloid = (!queued)
            .then(|| cache_startup_resting_order(&mut rig, &cache, &engine, &open, venue_order_id));
        let dispatch = client.dispatch.clone();
        dispatch.replace_position_snapshot(&[], &[], &[]);

        if status_first {
            dispatch_reduce_frame(&rig, &terminal, false);
            assert!(drain_events(&mut rig.rx).is_empty());
        }

        if late {
            tokio::time::advance(TERMINAL_FILL_DELAY).await;
        }

        let emitter = rig.emitter.clone();
        let registry = rig.registry.clone();
        let trade_frame = trade.clone();
        let terminal_frame = terminal.clone();
        let trades = (!position_first).then_some(trade).into_iter().collect();

        let server = startup_fill_server(&mut client, vec![terminal], trades, move || {
            if !queued || position_first {
                dispatch.replace_position_snapshot(std::slice::from_ref(&position), &[], &[]);
            }

            if !queued {
                return;
            }

            let dispatch = dispatch.clone();
            let emitter = emitter.clone();
            let registry = registry.clone();
            let trade_frame = trade_frame.clone();
            let terminal_frame = terminal_frame.clone();

            let publish = move || {
                replay_startup_trade(
                    &trade_frame,
                    (!status_first).then_some(&terminal_frame),
                    &dispatch,
                    &emitter,
                    &registry,
                    ts_fill,
                );
            };

            if position_first {
                tokio::spawn(async move {
                    tokio::time::sleep(TERMINAL_FILL_DELAY / 2).await;
                    publish();
                });
            } else {
                publish();
            }
        })
        .await;

        let mass = if position_first {
            client.generate_mass_status(Some(60)).await
        } else {
            with_clock_hold("startup mass status", client.generate_mass_status(Some(60))).await
        }
        .unwrap()
        .unwrap();

        server.abort();
        let _ = server.await;

        assert_startup_mass_status(&mass, queued, !status_first, venue_order_id, trade_id);
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        manager.reconcile_execution_mass_status(&mass, &engine);

        let paired_status = status_first.then_some(OrderStatus::Filled);

        replay_startup_execution(&mut rig, &engine, paired_status, trade_id);

        let cache = cache.borrow();
        let orders = cache.orders_refs(None, None, None, None, None);
        assert_eq!(orders.len(), 1);
        let order = &orders[0];
        assert_eq!(order.venue_order_id(), Some(venue_order_id));

        if let Some(cloid) = cloid {
            assert_eq!(order.client_order_id(), cloid);
        }

        assert_eq!(order.order_type(), OrderType::Limit);
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.trade_ids(), vec![&trade_id]);

        let fills: Vec<_> = order
            .events_ref()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some((fill.last_qty, fill.commission)),
                _ => None,
            })
            .collect();

        assert_eq!(
            fills,
            [(
                Quantity::from("0.0050"),
                Some(Money::from("0.00230568 USDC"))
            )]
        );
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].signed_decimal_qty(), Decimal::new(-50, 4));
    }

    fn assert_startup_mass_status(
        mass: &ExecutionMassStatus,
        queued: bool,
        expects_shape: bool,
        venue_order_id: VenueOrderId,
        trade_id: TradeId,
    ) {
        if queued {
            assert!(!mass.reports_complete());

            if expects_shape {
                assert_eq!(
                    mass.order_reports()[&venue_order_id].order_status,
                    OrderStatus::Accepted
                );
                assert_eq!(
                    mass.order_reports()[&venue_order_id].filled_qty,
                    Quantity::from("0.0000")
                );
            } else {
                assert!(mass.order_reports().is_empty());
            }

            assert!(mass.fill_reports().is_empty());
            assert!(mass.position_reports().is_empty());
        } else {
            assert_eq!(
                mass.order_reports()[&venue_order_id].order_status,
                OrderStatus::Filled
            );
            assert_eq!(mass.fill_reports()[&venue_order_id][0].trade_id, trade_id);
        }
    }

    #[rstest]
    #[case::matching(false, false)]
    #[case::changed_without_trade(true, false)]
    #[case::flat_with_history(false, true)]
    #[tokio::test]
    async fn mass_status_retains_native_history_before_queued_close(
        #[case] position_gap: bool,
        #[case] flat_with_history: bool,
    ) {
        let mut rig = dispatcher_rig("STARTUP-COLD-CLOSE");
        let (_, terminal, mut close) = startup_sell_fill(&rig);
        close.taker_position_size_before = Some(if flat_with_history {
            Decimal::ZERO
        } else {
            Decimal::ONE
        });

        let close_id = parse_lighter_trade_id(&close).unwrap();
        let close_order = VenueOrderId::new(&terminal.order_id);
        let earlier = startup_prior_open(&rig, close.timestamp - 2_000);
        let open_id = parse_lighter_trade_id(&earlier.1).unwrap();
        let open_order = VenueOrderId::new(&earlier.0.order_id);

        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();

        let ts_fill = UnixNanos::from_millis(close.timestamp as u64);
        let ts_baseline = UnixNanos::from_millis(close.timestamp as u64 - 1_000);
        set_startup_test_clock(&mut client, ts_fill);

        let initial = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Long,
            Quantity::from("1.0000"),
            ts_baseline,
            ts_baseline,
            None,
            None,
            Some(earlier.1.price),
        );

        let baseline = (!flat_with_history)
            .then_some(initial)
            .into_iter()
            .collect::<Vec<_>>();
        rig.dispatch.replace_position_snapshot(&baseline, &[], &[]);
        dispatch_reduce_frame(&rig, &terminal, false);
        let dispatch = rig.dispatch.clone();
        let emitter = rig.emitter.clone();
        let registry = rig.registry.clone();
        let mut fills = vec![close.clone(), earlier.1];
        let mut orders = vec![terminal, earlier.0];

        if flat_with_history {
            let historical_close = startup_prior_close(&rig, close.timestamp - 1_500);
            orders.push(historical_close.0);
            fills.push(historical_close.1);
        }

        let next_position = match (flat_with_history, position_gap) {
            (true, _) => Some((PositionSide::Short, "0.0050")),
            (_, true) => Some((PositionSide::Long, "1.0050")),
            _ => None,
        };

        let server = startup_fill_server(&mut client, orders, fills, move || {
            if let Some((side, quantity)) = next_position {
                let latest = PositionStatusReport::new(
                    account_id(),
                    instrument_id,
                    side,
                    Quantity::from(quantity),
                    ts_fill,
                    ts_fill,
                    None,
                    None,
                    Some(close.price),
                );

                dispatch.replace_position_snapshot(&[latest], &[], &[]);
            }

            replay_startup_trade(&close, None, &dispatch, &emitter, &registry, ts_fill);
        })
        .await;

        let mass = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_mass_status(Some(60)),
        )
        .await
        .expect("startup mass status did not complete");
        server.abort();
        let _ = server.await;

        if position_gap {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
            return;
        }

        let mass = mass.unwrap().unwrap();

        let historical_orders = if flat_with_history { 2 } else { 1 };
        assert_eq!(mass.order_reports().len(), historical_orders);
        assert_eq!(mass.fill_reports().len(), historical_orders);
        assert_eq!(mass.fill_reports()[&open_order][0].trade_id, open_id);
        let baseline_qty = mass
            .position_reports()
            .get(&instrument_id)
            .map(|reports| reports[0].quantity);
        assert_eq!(
            baseline_qty,
            (!flat_with_history).then(|| Quantity::from("1.0000"))
        );

        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        manager.reconcile_execution_mass_status(&mass, &engine);
        replay_startup_execution(&mut rig, &engine, Some(OrderStatus::Filled), close_id);

        let cache = cache.borrow();
        assert_eq!(
            cache
                .order(cache.client_order_id(&open_order).unwrap())
                .unwrap()
                .trade_ids(),
            vec![&open_id]
        );
        assert_eq!(
            cache
                .order(cache.client_order_id(&close_order).unwrap())
                .unwrap()
                .trade_ids(),
            vec![&close_id]
        );
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);

        let exposure = if flat_with_history {
            Decimal::new(-50, 4)
        } else {
            Decimal::new(9950, 4)
        };

        assert_eq!(positions[0].signed_decimal_qty(), exposure);
    }

    #[rstest]
    #[case::later_timestamp(100, true, false, false, None)]
    #[case::same_timestamp(0, true, false, false, None)]
    #[case::fill_first_cold(100, false, false, false, None)]
    #[case::fill_first_warm(100, false, true, false, None)]
    #[case::whole_second_cancel(100, false, false, true, None)]
    #[case::earlier_rest_fill(100, false, false, false, Some(true))]
    #[case::missing_earlier_fill(100, false, false, false, Some(false))]
    #[tokio::test]
    async fn mass_status_preserves_newer_rest_cancel_after_queued_fill(
        #[case] delay_ms: i64,
        #[case] status_first: bool,
        #[case] warm: bool,
        #[case] whole_second_cancel: bool,
        #[case] earlier_rest_fill: Option<bool>,
    ) {
        let mut rig = dispatcher_rig("STARTUP-QUEUED-CANCEL");
        let (mut open, mut cancel, mut trade) = startup_sell_fill(&rig);
        cancel.status = LighterOrderStatus::Canceled;
        cancel.initial_base_amount = trade.size * Decimal::TWO;
        cancel.remaining_base_amount = trade.size;

        if whole_second_cancel {
            let second = trade.timestamp.div_euclid(1_000);
            trade.timestamp = second * 1_000 + 750;
            cancel.updated_at = second;
        } else {
            cancel.updated_at += delay_ms;
        }

        let mut rest_trades = Vec::new();
        let mut trade_ids = Vec::new();
        let mut opening = Vec::new();

        if let Some(available) = earlier_rest_fill {
            trade.taker_position_size_before = Some(-trade.size);
            let mut earlier = trade.clone();
            earlier.trade_id -= 1;
            earlier.trade_id_str = Some(earlier.trade_id.to_string());
            earlier.timestamp -= if available { 1_000 } else { 7_200_000 };
            earlier.taker_position_size_before = Some(Decimal::ZERO);
            let ts_earlier = UnixNanos::from_millis(earlier.timestamp as u64);
            opening.push(PositionStatusReport::new(
                account_id(),
                rig.instrument_id,
                PositionSide::Short,
                Quantity::from("0.0050"),
                ts_earlier,
                ts_earlier,
                None,
                None,
                Some(earlier.price),
            ));
            trade_ids.push(parse_lighter_trade_id(&earlier).unwrap());
            cancel.created_at = earlier.timestamp - 1_000;
            rest_trades.extend(available.then_some(earlier));
            cancel.initial_base_amount += trade.size;
            cancel.filled_base_amount += trade.size;
            cancel.filled_quote_amount += trade.usd_amount;
        }

        open.initial_base_amount = cancel.initial_base_amount;
        open.remaining_base_amount = open.initial_base_amount;
        let mut partial = cancel.clone();
        partial.status = LighterOrderStatus::Open;
        partial.updated_at = trade.timestamp;
        let venue_order_id = VenueOrderId::new(&cancel.order_id);
        trade_ids.push(parse_lighter_trade_id(&trade).unwrap());
        rest_trades.push(trade.clone());

        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(&mut client, ts_fill);
        client
            .dispatch
            .replace_position_snapshot(&opening, &[], &[]);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        if warm {
            cache_startup_resting_order(&mut rig, &cache, &engine, &open, venue_order_id);
        }

        if status_first {
            dispatch_reduce_frame(&rig, &partial, false);
        }

        let dispatch = rig.dispatch.clone();
        let registry = rig.registry.clone();
        let emitter = rig.emitter.clone();
        let server = startup_fill_server(&mut client, vec![cancel], rest_trades, move || {
            replay_startup_trade(&trade, None, &dispatch, &emitter, &registry, ts_fill);
        })
        .await;

        let mass = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_mass_status(Some(60)),
        )
        .await
        .expect("startup mass status did not complete");
        server.abort();
        let _ = server.await;

        if earlier_rest_fill == Some(false) {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
            return;
        }

        let mass = mass.unwrap().unwrap();
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert!(result.unresolved_positions.is_empty());

        for event in drain_events(&mut rig.rx) {
            let ExecutionEvent::Report(report) = event else {
                panic!("expected a Lighter execution report");
            };

            manager.reconcile_execution_report(&report, &engine);
        }

        let cache = cache.borrow();
        let order = cache
            .order(cache.client_order_id(&venue_order_id).unwrap())
            .unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.trade_ids(), trade_ids.iter().collect::<Vec<_>>());

        let expected_qty = if earlier_rest_fill.is_some() {
            "0.0100"
        } else {
            "0.0050"
        };

        assert_eq!(order.filled_qty(), Quantity::from(expected_qty));
        let positions = cache.positions_open_refs(None, Some(&instrument_id), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(
            positions[0].signed_decimal_qty(),
            -Quantity::from(expected_qty).as_decimal(),
        );
    }

    #[rstest]
    #[case::streamed_only(false, true, Decimal::ZERO, (1, false), "0.0100", true)]
    #[case::streamed_also_in_rest(true, true, Decimal::ZERO, (1, false), "0.0100", true)]
    #[case::streamed_order_missing_in_rest(false, false, Decimal::ZERO, (1, false), "0.0100", true)]
    #[case::opening_includes_streamed(false, true, Decimal::new(-50, 4), (1, false), "0.0100", true)]
    #[case::position_returns_to_opening(false, true, Decimal::ONE, (-1, false), "1.0000", true)]
    #[case::queued_then_offsetting_rest(false, true, Decimal::ONE, (100, true), "1.0000", true)]
    #[case::queued_then_offsetting_rest_same_ms(false, true, Decimal::ONE, (0, true), "1.0000", true)]
    #[case::snapshot_still_predates_later_rest(false, true, Decimal::ONE, (1, false), "1.0000", false)]
    #[case::position_missing_trade(false, true, Decimal::ZERO, (1, false), "0.0050", false)]
    #[tokio::test]
    async fn mass_status_reconciles_rest_and_queued_fills_on_same_market(
        #[case] also_in_rest: bool,
        #[case] streamed_order_in_rest: bool,
        #[case] opening_exposure: Decimal,
        #[case] rest_timing: (i64, bool),
        #[case] position_qty: &str,
        #[case] expect_complete_position: bool,
    ) {
        let (rest_offset_ms, queued_starts_round_trip) = rest_timing;
        let mut rig = dispatcher_rig("STARTUP-MIXED-FILLS");
        let (_, mut streamed_order, mut streamed_trade) = startup_sell_fill(&rig);
        let mut rest_order = streamed_order.clone();
        rest_order.order_index += 1;
        rest_order.order_id = rest_order.order_index.to_string();
        rest_order.updated_at += rest_offset_ms;
        let mut rest_trade = streamed_trade.clone();
        rest_trade.trade_id += 1;
        rest_trade.trade_id_str = Some(rest_trade.trade_id.to_string());
        rest_trade.ask_id = rest_order.order_index;
        rest_trade.ask_id_str = Some(rest_order.order_id.clone());
        rest_trade.timestamp = rest_order.updated_at;

        let round_trip = opening_exposure > Decimal::ZERO;
        if round_trip {
            startup_round_trip_trades(
                &mut streamed_order,
                &mut streamed_trade,
                &mut rest_trade,
                queued_starts_round_trip,
            );
        } else if !opening_exposure.is_zero() {
            streamed_trade.taker_position_size_before = Some(Decimal::ZERO);
            rest_trade.taker_position_size_before = Some(Decimal::new(-50, 4));
        }

        let expected_trades = [
            (
                VenueOrderId::new(&streamed_order.order_id),
                parse_lighter_trade_id(&streamed_trade).unwrap(),
            ),
            (
                VenueOrderId::new(&rest_order.order_id),
                parse_lighter_trade_id(&rest_trade).unwrap(),
            ),
        ];

        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        let ts_fill = UnixNanos::from_millis(streamed_trade.timestamp as u64);

        let side = if round_trip {
            PositionSide::Long
        } else {
            PositionSide::Short
        };

        if opening_exposure.is_zero() {
            set_startup_test_clock(&mut client, ts_fill);
            client.dispatch.replace_position_snapshot(&[], &[], &[]);
        } else {
            let ts_snapshot = if round_trip {
                UnixNanos::from_millis(rest_trade.timestamp as u64)
            } else {
                UnixNanos::from_millis(ts_fill.as_millis() + 1_000)
            };

            set_startup_test_clock(&mut client, ts_snapshot);

            let opening = PositionStatusReport::new(
                account_id(),
                instrument_id,
                side,
                Quantity::from_decimal_dp(opening_exposure.abs(), 4).unwrap(),
                ts_snapshot,
                ts_snapshot,
                None,
                None,
                Some(streamed_trade.price),
            );

            client
                .dispatch
                .replace_position_snapshot(&[opening], &[], &[]);
        }

        dispatch_reduce_frame(&rig, &streamed_order, false);

        let dispatch = rig.dispatch.clone();
        let registry = rig.registry.clone();
        let emitter = rig.emitter.clone();
        let ts_position = ts_fill.max(UnixNanos::from_millis(rest_trade.timestamp as u64));

        let position = PositionStatusReport::new(
            account_id(),
            instrument_id,
            side,
            Quantity::from(position_qty),
            ts_position,
            ts_position,
            None,
            None,
            Some(rest_trade.price),
        );

        let mut rest_fills = vec![rest_trade];
        if also_in_rest {
            rest_fills.push(streamed_trade.clone());
        }

        let mut rest_orders = vec![rest_order];
        if streamed_order_in_rest {
            rest_orders.push(streamed_order);
        }

        let server = startup_fill_server(&mut client, rest_orders, rest_fills, move || {
            replay_startup_trade(
                &streamed_trade,
                None,
                &dispatch,
                &emitter,
                &registry,
                ts_fill,
            );
            dispatch.replace_position_snapshot(std::slice::from_ref(&position), &[], &[]);
        })
        .await;

        let mass = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_mass_status(Some(60)),
        )
        .await
        .expect("startup mass status did not complete");
        server.abort();
        let _ = server.await;

        if !expect_complete_position {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
            return;
        }

        let mass = mass.unwrap().unwrap();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert!(result.unresolved_positions.is_empty());
        replay_startup_execution(
            &mut rig,
            &engine,
            Some(OrderStatus::Filled),
            expected_trades[0].1,
        );

        let cache = cache.borrow();
        for (venue_order_id, trade_id) in &expected_trades {
            let order = cache
                .order(cache.client_order_id(venue_order_id).unwrap())
                .unwrap();
            assert_eq!(order.status(), OrderStatus::Filled);
            assert_eq!(order.trade_ids(), vec![trade_id]);
        }

        let positions = cache.positions_open_refs(None, Some(&instrument_id), None, None, None);
        assert_eq!(positions.len(), 1);

        assert_eq!(positions[0].side, side);
        assert_eq!(positions[0].quantity, Quantity::from(position_qty));

        if queued_starts_round_trip {
            let opening = &positions[0].events[0];
            assert_eq!(opening.order_side, OrderSide::Buy);
            assert_eq!(opening.last_qty, Quantity::from("1.0000"));
            assert_startup_round_trip_fills(&cache, &mass, &expected_trades);
        }
    }

    fn startup_round_trip_trades(
        streamed_order: &mut LighterOrder,
        streamed_trade: &mut LighterTrade,
        rest_trade: &mut LighterTrade,
        queued_starts_round_trip: bool,
    ) {
        streamed_order.is_ask = false;
        streamed_order.side = Some(LighterOrderSide::Buy);
        streamed_trade.ask_account_id = streamed_trade.bid_account_id;
        streamed_trade.bid_account_id = TEST_ACCOUNT_INDEX_I64;
        streamed_trade.bid_id = streamed_order.order_index;
        streamed_trade.bid_id_str = Some(streamed_order.order_id.clone());
        streamed_trade.bid_client_id = 0;
        streamed_trade.bid_client_id_str = Some("0".to_string());

        let (before_buy, before_sell) = if queued_starts_round_trip {
            (Decimal::ONE, Decimal::new(10050, 4))
        } else {
            (Decimal::new(9950, 4), Decimal::ONE)
        };

        streamed_trade.maker_position_size_before = Some(before_buy);
        rest_trade.taker_position_size_before = Some(before_sell);
    }

    fn assert_startup_round_trip_fills(
        cache: &Cache,
        mass: &ExecutionMassStatus,
        expected_trades: &[(VenueOrderId, TradeId); 2],
    ) {
        let fill_reports = mass.fill_reports();

        let expected_commissions = [
            Money::from("0.00032938 USDC"),
            Money::from("0.00230568 USDC"),
        ];

        for ((venue_order_id, trade_id), commission) in
            expected_trades.iter().zip(expected_commissions)
        {
            let [report] = fill_reports[venue_order_id].as_slice() else {
                panic!("expected one native fill for {venue_order_id}");
            };

            assert_eq!(report.trade_id, *trade_id);
            assert_eq!(report.commission, commission);

            let order = cache
                .order(cache.client_order_id(venue_order_id).unwrap())
                .unwrap();

            let fill = order
                .events()
                .iter()
                .find_map(|event| match event {
                    OrderEventAny::Filled(fill) => Some(fill),
                    _ => None,
                })
                .unwrap();

            assert_eq!(fill.trade_id, *trade_id);
            assert_eq!(fill.last_qty, Quantity::from("0.0050"));
            assert_eq!(fill.commission, Some(commission));
        }
    }

    #[rstest]
    #[case::snapshot_includes_trade(Some(Decimal::ONE), Some(Decimal::new(9950, 4)), false)]
    #[case::snapshot_includes_close(Some(Decimal::new(50, 4)), Some(Decimal::ZERO), false)]
    #[case::snapshot_includes_two_closing_fills(
        Some(Decimal::new(50, 4)),
        Some(Decimal::ZERO),
        true
    )]
    #[case::ambiguous_two_closing_fills(None, None, true)]
    #[case::no_opening_evidence(None, None, false)]
    #[tokio::test(start_paused = true)]
    async fn mass_status_checks_queued_fill_against_position_before_trade(
        #[case] position_before: Option<Decimal>,
        #[case] expected_exposure: Option<Decimal>,
        #[case] two_fills: bool,
    ) {
        let mut rig = dispatcher_rig("STARTUP-FILL-IN-POSITION");
        let (_, mut terminal, mut trade) = startup_sell_fill(&rig);
        trade.taker_position_size_before = position_before;
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let mut trades = Vec::new();

        if two_fills {
            let mut earlier = trade.clone();
            earlier.trade_id -= 1;
            earlier.trade_id_str = Some(earlier.trade_id.to_string());
            earlier.timestamp -= 1;
            earlier.taker_position_size_before = position_before.map(|before| before + trade.size);
            terminal.initial_base_amount *= Decimal::TWO;
            terminal.filled_base_amount *= Decimal::TWO;
            terminal.filled_quote_amount *= Decimal::TWO;
            trades.push(earlier);
        }

        trades.push(trade);
        let trade_ids = trades
            .iter()
            .map(|trade| parse_lighter_trade_id(trade).unwrap())
            .collect::<Vec<_>>();
        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        let ts_fill = UnixNanos::from_millis(trades[0].timestamp as u64);
        set_startup_test_clock(&mut client, ts_fill);

        let exposure = if two_fills {
            Decimal::ZERO
        } else {
            expected_exposure.unwrap_or(Decimal::new(9950, 4))
        };

        let position = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Long,
            Quantity::from_decimal_dp(exposure, 4).unwrap(),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trades[0].price),
        );

        let snapshot: Vec<_> = (!exposure.is_zero())
            .then_some(position)
            .into_iter()
            .collect();
        client
            .dispatch
            .replace_position_snapshot(&snapshot, &[], &[]);
        dispatch_reduce_frame(&rig, &terminal, false);

        for trade in &trades {
            replay_startup_trade(
                trade,
                None,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                ts_fill,
            );
        }

        let server = startup_fill_server(&mut client, vec![terminal], Vec::new(), || {}).await;
        let lookback = (!exposure.is_zero() || two_fills).then_some(60);
        let mass = if expected_exposure.is_some() {
            with_clock_hold("startup mass status", client.generate_mass_status(lookback)).await
        } else {
            tokio::time::resume();
            tokio::time::timeout(
                Duration::from_secs(60),
                client.generate_mass_status(lookback),
            )
            .await
            .expect("startup mass status did not complete")
        };

        server.abort();
        let _ = server.await;

        let Some(expected_exposure) = expected_exposure else {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
            return;
        };

        let mass = mass.unwrap().unwrap();
        assert_eq!(
            mass.fill_reports()[&venue_order_id]
                .iter()
                .map(|fill| fill.trade_id)
                .collect::<AHashSet<_>>(),
            trade_ids.iter().copied().collect::<AHashSet<_>>()
        );
        assert_eq!(
            mass.position_reports()[&instrument_id][0].signed_decimal_qty,
            expected_exposure,
        );
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert!(result.unresolved_positions.is_empty());
        replay_startup_execution(
            &mut rig,
            &engine,
            (!two_fills).then_some(OrderStatus::Filled),
            trade_id,
        );

        let cache = cache.borrow();
        let order = cache
            .order(cache.client_order_id(&venue_order_id).unwrap())
            .unwrap();
        assert_eq!(order.trade_ids(), trade_ids.iter().collect::<Vec<_>>());
        assert_eq!(
            order
                .events_ref()
                .iter()
                .filter_map(|event| match event {
                    OrderEventAny::Filled(fill) => Some(fill.commission),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![Some(Money::from("0.00230568 USDC")); trade_ids.len()]
        );
        let positions = cache.positions_open_refs(None, Some(&instrument_id), None, None, None);
        assert_eq!(positions.len(), usize::from(!expected_exposure.is_zero()));
        let exposure: Decimal = positions
            .iter()
            .map(|position| position.signed_decimal_qty())
            .sum();
        assert_eq!(exposure, expected_exposure);
    }

    #[rstest]
    fn startup_queued_spot_fill_needs_no_venue_position() {
        let (client, cache, _) = create_execution_client();
        let mut spot = currency_pair_ethusdt();
        spot.id = InstrumentId::from("ETH-USDT.LIGHTER");
        let instrument = InstrumentAny::CurrencyPair(spot);
        let instrument_id = instrument.id();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000"))
            .price(Price::from("2352.73"))
            .build();
        let opening = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::new("SPOT-OPENING")),
            Some(PositionId::new("SPOT-POSITION")),
            Some(Price::from("2352.73")),
            Some(Quantity::from("1.00000")),
            Some(LiquiditySide::Taker),
            None,
            Some(UnixNanos::from(1)),
            Some(account_id()),
        );

        let OrderEventAny::Filled(opening) = opening else {
            unreachable!()
        };

        let position = Position::new(&instrument, opening);
        cache.borrow_mut().add_instrument(instrument).unwrap();
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();

        let trade_id = TradeId::new("SPOT-ADDING");

        let fill = FillReport::new(
            account_id(),
            instrument_id,
            VenueOrderId::new("SPOT-ORDER"),
            trade_id,
            OrderSide::Buy,
            Quantity::from("1.00000"),
            Price::from("2352.73"),
            Money::zero(Currency::from("USDT")),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(2),
            UnixNanos::from(2),
            None,
        );

        let live = AHashMap::from_iter([(
            trade_id,
            UnownedTrade {
                fill: Arc::new(fill),
                paired_status: None,
                position_before: None,
            },
        )]);

        let coverage = PositionSnapshotCoverage {
            perp: Some(AHashSet::new()),
            bo: None,
        };

        let gap = client.startup_queued_position_gap(
            &(Vec::new(), coverage),
            &[],
            &PositionSnapshotCoverage::default(),
            &live,
            &[],
        );

        assert_eq!(gap, None);
    }

    fn startup_prior_open(rig: &DispatcherRig, timestamp: i64) -> (LighterOrder, LighterTrade) {
        let mut trade = dispatcher_test_trade(rig, true);
        trade.trade_id += 1;
        trade.trade_id_str = Some(trade.trade_id.to_string());
        trade.timestamp = timestamp;
        trade.size = Decimal::ONE;
        trade.usd_amount = trade.size * trade.price;
        trade.bid_client_id = 0;
        trade.bid_client_id_str = Some("0".to_string());

        let mut order = dispatcher_test_order(rig, LighterOrderStatus::Filled);
        order.order_index = trade.bid_id;
        order.order_id = order.order_index.to_string();
        order.client_order_index = 0;
        order.client_order_id = "0".to_string();
        order.initial_base_amount = trade.size;
        order.filled_base_amount = trade.size;
        order.filled_quote_amount = trade.usd_amount;
        order.remaining_base_amount = Decimal::ZERO;
        order.created_at = timestamp - 1_000;
        order.updated_at = timestamp;

        (order, trade)
    }

    fn startup_prior_close(rig: &DispatcherRig, timestamp: i64) -> (LighterOrder, LighterTrade) {
        let (_, mut order, mut trade) = startup_sell_fill(rig);
        order.order_index += 1;
        order.order_id = order.order_index.to_string();
        order.initial_base_amount = Decimal::ONE;
        order.filled_base_amount = Decimal::ONE;
        order.filled_quote_amount = trade.price;
        order.created_at = timestamp - 100;
        order.updated_at = timestamp;
        trade.trade_id += 2;
        trade.trade_id_str = Some(trade.trade_id.to_string());
        trade.ask_id = order.order_index;
        trade.ask_id_str = Some(order.order_id.clone());
        trade.timestamp = timestamp;
        trade.size = Decimal::ONE;
        trade.usd_amount = trade.price;

        (order, trade)
    }

    #[rstest]
    #[case::current(0, Some(60), None, true)]
    #[case::earlier_covered(10_000, Some(60), None, true)]
    #[case::earlier_retained(10_000, None, Some(30_000), true)]
    #[case::at_retention_boundary(10_000, None, Some(2_000), false)]
    #[case::earlier_unknown_coverage(10_000, None, None, false)]
    #[tokio::test]
    async fn mass_status_requires_native_trade_for_covered_filled_order(
        #[case] delay_ms: u64,
        #[case] lookback_mins: Option<u64>,
        #[case] retained_age_ms: Option<i64>,
        #[case] expect_missing_trade: bool,
    ) {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("REST-STATUS-FIRST");
        let (_, terminal, trade) = startup_sell_fill(&rig);
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(
            &mut client,
            UnixNanos::from_millis(ts_fill.as_millis() + delay_ms),
        );

        let position = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Short,
            Quantity::from("0.0050"),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trade.price),
        );

        client
            .dispatch
            .replace_position_snapshot(&[position], &[], &[]);

        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let mut orders = vec![terminal];
        let mut trades = Vec::new();

        if let Some(retained_age_ms) = retained_age_ms {
            let (earlier, trade) = startup_prior_open(&rig, trade.timestamp - retained_age_ms);
            orders.push(earlier);
            trades.push(trade);
        }

        let server = startup_fill_server(&mut client, orders, trades, || {}).await;
        let mass = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_mass_status(lookback_mins),
        )
        .await
        .expect("startup mass status did not complete");
        server.abort();
        let _ = server.await;

        if expect_missing_trade {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
        } else {
            let mass = mass.unwrap().unwrap();
            assert_eq!(
                mass.order_reports()[&venue_order_id].order_status,
                OrderStatus::Filled
            );
            assert!(!mass.fill_reports().contains_key(&venue_order_id));
        }
    }

    #[tokio::test]
    async fn mass_status_requires_native_trade_when_cached_external_order_partially_fills() {
        let mut rig = dispatcher_rig("REST-OLD-ORDER-PARTIAL");
        let (mut open, mut partial, trade) = startup_sell_fill(&rig);
        open.created_at = trade.timestamp - 7_200_000;
        open.updated_at = open.created_at;
        open.initial_base_amount = trade.size * Decimal::TWO;
        open.remaining_base_amount = open.initial_base_amount;
        partial.status = LighterOrderStatus::Open;
        partial.created_at = open.created_at;
        partial.initial_base_amount = open.initial_base_amount;
        partial.remaining_base_amount = trade.size;
        let venue_order_id = VenueOrderId::new(&open.order_id);
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(&mut client, ts_fill);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock, cache.clone(), None));
        cache_startup_resting_order(&mut rig, &cache, &engine, &open, venue_order_id);
        let server = startup_fill_server(&mut client, vec![partial], Vec::new(), || {}).await;
        let mass = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_mass_status(Some(60)),
        )
        .await
        .expect("startup mass status did not complete");
        server.abort();
        let _ = server.await;

        assert_eq!(
            mass.unwrap_err().to_string(),
            format!(
                "Lighter startup requires matching position and trade evidence for {instrument_id}"
            )
        );
    }

    #[rstest]
    #[case::historical(120 * 60 * 1_000, false)]
    #[case::within_lookback(30 * 60 * 1_000, true)]
    #[tokio::test]
    async fn mass_status_uses_order_history_for_partial_cancel(
        #[case] order_age_ms: i64,
        #[case] expect_missing_trade: bool,
    ) {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("REST-PARTIAL-CANCEL");
        let (_, mut terminal, trade) = startup_sell_fill(&rig);
        terminal.status = LighterOrderStatus::Canceled;
        terminal.initial_base_amount = trade.size * Decimal::TWO;
        terminal.remaining_base_amount = trade.size;
        terminal.created_at = terminal.updated_at - order_age_ms;
        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let ts_cancel = UnixNanos::from_millis(terminal.updated_at as u64);
        set_startup_test_clock(&mut client, ts_cancel);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);

        let server = startup_fill_server(&mut client, vec![terminal], Vec::new(), || {}).await;
        let mass = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_mass_status(Some(60)),
        )
        .await
        .expect("startup mass status did not complete");
        server.abort();
        let _ = server.await;

        if expect_missing_trade {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
        } else {
            let mass = mass.unwrap().unwrap();
            let reports = mass.order_reports();
            assert_eq!(reports[&venue_order_id].order_status, OrderStatus::Canceled);
            assert_eq!(
                reports[&venue_order_id].filled_qty,
                Quantity::from("0.0050")
            );
            assert!(mass.fill_reports().is_empty());
        }
    }

    #[tokio::test]
    async fn mass_status_matches_rest_trade_to_streamed_order() {
        let mut rig = dispatcher_rig("STARTUP-WS-ORDER");
        let (_, terminal, trade) = startup_sell_fill(&rig);
        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        set_startup_test_clock(&mut client, ts_fill);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);

        let position = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Short,
            Quantity::from("0.0050"),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trade.price),
        );

        let dispatch = client.dispatch.clone();
        dispatch_reduce_frame(&rig, &terminal, false);
        assert!(drain_events(&mut rig.rx).is_empty());

        let server = startup_fill_server(&mut client, Vec::new(), vec![trade], move || {
            dispatch.replace_position_snapshot(std::slice::from_ref(&position), &[], &[]);
        })
        .await;

        let mass = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_mass_status(Some(60)),
        )
        .await
        .expect("startup mass status did not complete");
        server.abort();
        let _ = server.await;

        let mass = mass.unwrap().unwrap();
        assert_eq!(
            mass.order_reports()[&venue_order_id].order_status,
            OrderStatus::Filled
        );
        assert_eq!(mass.fill_reports()[&venue_order_id][0].trade_id, trade_id);
        assert_eq!(
            mass.position_reports()[&instrument_id][0].signed_decimal_qty,
            Decimal::new(-50, 4),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn mass_status_preserves_late_native_trade_for_older_filled_order() {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut rig = dispatcher_rig("OLDER-REST-STATUS-FIRST");
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();

        let (_, terminal, trade) = startup_sell_fill(&rig);
        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(
            &mut client,
            UnixNanos::from_millis(ts_fill.as_millis() + 10_000),
        );

        let position = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Short,
            Quantity::from("0.0050"),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trade.price),
        );

        client
            .dispatch
            .replace_position_snapshot(&[position], &[], &[]);
        dispatch_reduce_frame(&rig, &terminal, false);
        assert!(drain_events(&mut rig.rx).is_empty());

        let ts_init = client.clock.get_time_ns();
        let lookback_start = ts_init.saturating_sub(DurationNanos::try_from_mins(60).unwrap());

        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            ts_init,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let (reports, _, coverage) = client.cached_position_reports(&command).unwrap();
        let initial = (reports, coverage);
        let scope = AHashSet::new();
        let mut orders = vec![
            parse_http_order_to_report(
                &terminal,
                &client.registry,
                account_id(),
                ts_init,
                &client.dispatch,
            )
            .unwrap(),
        ];

        let mut fills = FillSweep {
            reports: Vec::new(),
            trade_metadata: AHashMap::new(),
            covers_window: true,
            oldest_served: None,
            withheld_instruments: AHashSet::new(),
        };

        let (positions, complete, _) = {
            let mut startup = std::pin::pin!(client.startup_positions(
                &command,
                &initial,
                Some(lookback_start),
                &scope,
                &mut orders,
                &mut fills,
            ));
            assert!(futures_util::poll!(startup.as_mut()).is_pending());

            replay_startup_trade(
                &trade,
                None,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                ts_fill,
            );
            startup.await.unwrap()
        };

        let mut mass = ExecutionMassStatus::new(
            client.core.client_id,
            client.core.account_id,
            client.core.venue,
            ts_init,
            None,
        );

        mass.set_report_window(Some(lookback_start), complete);
        mass.add_order_reports(orders);
        mass.add_fill_reports(fills.reports);
        mass.add_position_reports(positions);
        assert_startup_mass_status(&mass, true, false, venue_order_id, trade_id);

        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        manager.reconcile_execution_mass_status(&mass, &engine);
        replay_startup_execution(&mut rig, &engine, Some(OrderStatus::Filled), trade_id);

        let cache = cache.borrow();
        let orders = cache.orders_refs(None, None, None, None, None);
        assert_eq!(orders.len(), 1);
        let order = &orders[0];
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.venue_order_id(), Some(venue_order_id));
        assert_eq!(order.trade_ids(), vec![&trade_id]);

        let OrderEventAny::Filled(fill) = order.last_event() else {
            panic!("expected the native fill as the final order event");
        };

        assert_eq!(fill.commission, Some(Money::from("0.00230568 USDC")));
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].signed_decimal_qty(), Decimal::new(-50, 4));
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum StartupFillEvidence {
        Queued,
        StatusOnly,
        DuringWait,
        BeforeCutoff,
        PendingWithoutRest,
        DuplicateRestReports,
        DelayedHistory,
        Working,
    }

    #[rstest]
    #[case::queued(false, true, (false, false), StartupFillEvidence::Queued)]
    #[case::in_snapshot(true, true, (false, false), StartupFillEvidence::Queued)]
    #[case::missing_history(false, false, (false, false), StartupFillEvidence::Queued)]
    #[case::stale_rest_order(false, true, (true, false), StartupFillEvidence::Queued)]
    #[case::failed_bulk_trade_query(false, true, (false, true), StartupFillEvidence::Queued)]
    #[case::failed_bulk_and_missing_history(false, false, (false, true), StartupFillEvidence::Queued)]
    #[case::status_without_trade(true, true, (true, false), StartupFillEvidence::StatusOnly)]
    #[case::status_and_trade_during_wait(false, true, (true, false), StartupFillEvidence::DuringWait)]
    #[case::older_venue_timestamp(false, true, (false, false), StartupFillEvidence::BeforeCutoff)]
    #[case::pending_without_rest(true, true, (true, false), StartupFillEvidence::PendingWithoutRest)]
    #[case::duplicate_rest_reports(false, true, (true, false), StartupFillEvidence::DuplicateRestReports)]
    #[case::stalled_history(false, false, (false, false), StartupFillEvidence::DelayedHistory)]
    #[case::history_before_deadline(false, true, (false, false), StartupFillEvidence::DelayedHistory)]
    #[case::working(false, true, (false, false), StartupFillEvidence::Working)]
    #[case::working_missing_history(false, false, (false, false), StartupFillEvidence::Working)]
    #[case::working_stale_rest(false, true, (true, false), StartupFillEvidence::Working)]
    #[case::working_stale_rest_missing_history(false, false, (true, false), StartupFillEvidence::Working)]
    #[tokio::test(start_paused = true)]
    async fn mass_status_recovers_earlier_fill_for_older_order(
        #[case] snapshot_includes_fill: bool,
        #[case] history_available: bool,
        #[case] rest_state: (bool, bool),
        #[case] evidence: StartupFillEvidence,
    ) {
        let mut rig = dispatcher_rig("STARTUP-OLDER-ORDER-PARTIAL");
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        let working = evidence == StartupFillEvidence::Working;
        if working {
            client.subscribe_applied_fills();
        }

        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();

        let (_, mut terminal, mut trade) = startup_sell_fill(&rig);
        terminal.client_order_index = 777;
        terminal.client_order_id = "777".to_string();
        trade.ask_client_id = 777;
        trade.ask_client_id_str = Some(terminal.client_order_id.clone());
        terminal.created_at = trade.timestamp - 7_200_000;
        terminal.initial_base_amount = trade.size * Decimal::TWO;
        terminal.filled_base_amount = terminal.initial_base_amount;
        terminal.filled_quote_amount = trade.usd_amount * Decimal::TWO;

        let later_cancel = working.then(|| {
            terminal.status = LighterOrderStatus::Open;
            terminal.initial_base_amount *= Decimal::TWO;
            terminal.remaining_base_amount = terminal.filled_base_amount;
            let mut cancel = terminal.clone();
            cancel.status = LighterOrderStatus::Canceled;
            cancel.updated_at += 1_000;
            cancel
        });

        trade.taker_position_size_before = Some(-trade.size);
        let mut earlier = trade.clone();
        earlier.trade_id -= 1;
        earlier.trade_id_str = Some(earlier.trade_id.to_string());
        earlier.timestamp -= 4_200_000;
        earlier.taker_position_size_before = Some(Decimal::ZERO);

        let trade_ids = [
            parse_lighter_trade_id(&earlier).unwrap(),
            parse_lighter_trade_id(&trade).unwrap(),
        ];

        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        let ts_start = if evidence == StartupFillEvidence::BeforeCutoff {
            UnixNanos::from_millis(ts_fill.as_millis() + 2_000)
        } else {
            ts_fill
        };

        set_startup_test_clock(&mut client, ts_start);

        let quantity = if snapshot_includes_fill {
            "0.0100"
        } else {
            "0.0050"
        };

        let position = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Short,
            Quantity::from(quantity),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trade.price),
        );

        client
            .dispatch
            .replace_position_snapshot(&[position], &[], &[]);
        client.dispatch.note_active_market(terminal.market_index);
        let reads = Arc::new(AtomicUsize::new(0));
        let history_requested = Arc::new(tokio::sync::Notify::new());
        let history_ready = Arc::new(tokio::sync::Notify::new());
        let app = startup_older_order_routes(
            &rig,
            terminal,
            earlier,
            trade,
            history_available,
            rest_state,
            evidence,
            reads.clone(),
            (history_requested.clone(), history_ready.clone()),
            ts_fill,
        );
        let server = serve_child_reports(&mut client, app).await;
        let scope = [instrument_id];

        let mass = if evidence == StartupFillEvidence::DelayedHistory {
            with_clock_hold("startup history deadline", async {
                let start = tokio::time::Instant::now();
                let mut request = std::pin::pin!(client.generate_startup_mass_status(Some(60), &scope));
                tokio::select! {
                    result = &mut request => panic!("request returned before requesting scoped history: {result:?}"),
                    () = history_requested.notified() => {}
                }
                let before_deadline = TERMINAL_FILL_DELAY.checked_sub(Duration::from_millis(1)).unwrap();
                tokio::time::advance(before_deadline).await;
                assert!(futures_util::poll!(&mut request).is_pending());

                let expected_elapsed = if history_available {
                    history_ready.notify_one();
                    before_deadline
                } else {
                    tokio::time::advance(Duration::from_millis(1)).await;
                    TERMINAL_FILL_DELAY
                };

                let mass = request.await;
                assert_eq!(start.elapsed(), expected_elapsed);
                mass
            }).await
        } else if evidence == StartupFillEvidence::DuringWait {
            client.generate_startup_mass_status(Some(60), &scope).await
        } else if history_available {
            with_clock_hold(
                "startup history recovery",
                client.generate_startup_mass_status(Some(60), &scope),
            )
            .await
        } else {
            tokio::time::resume();
            tokio::time::timeout(
                Duration::from_secs(60),
                client.generate_startup_mass_status(Some(60), &scope),
            )
            .await
            .expect("scoped startup mass status did not complete")
        };

        server.abort();
        let _ = server.await;

        assert_eq!(reads.load(Ordering::Relaxed), 1);

        if !history_available {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
            return;
        }

        let mass = mass.unwrap().unwrap();
        let cloid = Some(ClientOrderId::new(venue_order_id.as_str()));
        assert_eq!(mass.order_reports()[&venue_order_id].client_order_id, cloid);
        assert!(
            mass.fill_reports()[&venue_order_id]
                .iter()
                .all(|fill| fill.client_order_id == cloid)
        );
        reconcile_older_startup_order(
            client,
            &cache,
            &mut rig,
            &mass,
            venue_order_id,
            trade_ids,
            later_cancel.as_ref(),
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "fixture controls independent REST and WebSocket startup observations"
    )]
    fn startup_older_order_routes(
        rig: &DispatcherRig,
        terminal: LighterOrder,
        earlier: LighterTrade,
        trade: LighterTrade,
        history_available: bool,
        rest_state: (bool, bool),
        evidence: StartupFillEvidence,
        reads: Arc<AtomicUsize>,
        history: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>),
        ts_fill: UnixNanos,
    ) -> Router {
        let order_index = terminal.order_id.clone();
        let dispatch = rig.dispatch.clone();
        let registry = rig.registry.clone();
        let emitter = rig.emitter.clone();
        let queued = trade.clone();
        let (history_requested, history_ready) = history;
        let (stale_rest_order, bulk_query_fails) = rest_state;
        let instrument_id = rig.instrument_id;
        let mut stale = terminal.clone();
        stale.status = LighterOrderStatus::Open;
        stale.filled_base_amount = earlier.size;
        stale.filled_quote_amount = earlier.usd_amount;
        stale.remaining_base_amount = stale.initial_base_amount - earlier.size;
        stale.updated_at = earlier.timestamp;

        let active = match evidence {
            StartupFillEvidence::Working if !stale_rest_order => Some(terminal.clone()),
            StartupFillEvidence::PendingWithoutRest => None,
            _ => stale_rest_order.then_some(stale),
        };

        let include_inactive = match evidence {
            StartupFillEvidence::Working => false,
            StartupFillEvidence::DuplicateRestReports => true,
            _ => !stale_rest_order,
        };

        Router::new()
            .route(
                "/api/v1/trades",
                get(move |Query(query): Query<AHashMap<String, String>>| {
                    let order_index = order_index.clone();
                    let reads = reads.clone();
                    let history_requested = history_requested.clone();
                    let history_ready = history_ready.clone();
                    let earlier = earlier.clone();
                    let trade = trade.clone();

                    async move {
                        let trades = if let Some(target) = query.get("order_index") {
                            assert_eq!(target, &order_index);
                            reads.fetch_add(1, Ordering::Relaxed);

                            if evidence == StartupFillEvidence::DelayedHistory {
                                history_requested.notify_one();
                                history_ready.notified().await;
                            }

                            let mut trades = vec![trade];
                            trades.extend(history_available.then_some(earlier));
                            trades
                        } else if bulk_query_fails {
                            return axum::http::StatusCode::BAD_REQUEST.into_response();
                        } else {
                            vec![earlier]
                        };

                        axum::Json(serde_json::json!({"code": 200, "trades": trades}))
                            .into_response()
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(move || {
                    let orders = active.clone();

                    async move {
                        axum::Json(serde_json::json!({"code": 200, "orders": orders.as_slice()}))
                    }
                }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let streamed = terminal.clone();
                    let queued = queued.clone();
                    let dispatch = dispatch.clone();
                    let changed_dispatch = dispatch.clone();
                    let price = queued.price;
                    let emitter = emitter.clone();
                    let registry = registry.clone();
                    let orders = include_inactive
                        .then(|| terminal.clone())
                        .into_iter()
                        .collect::<Vec<_>>();

                    async move {
                        let publish = move || {
                            dispatch_lighter_order(
                                &streamed,
                                &dispatch,
                                &emitter,
                                &registry,
                                account_id(),
                                Some(TEST_ACCOUNT_INDEX_I64),
                                get_atomic_clock_realtime().get_time_ns(),
                            );

                            if !matches!(
                                evidence,
                                StartupFillEvidence::StatusOnly
                                    | StartupFillEvidence::PendingWithoutRest
                            ) {
                                replay_startup_trade(
                                    &queued, None, &dispatch, &emitter, &registry, ts_fill,
                                );
                            }
                        };

                        if evidence == StartupFillEvidence::DuringWait {
                            let current = PositionStatusReport::new(
                                account_id(),
                                instrument_id,
                                PositionSide::Short,
                                Quantity::from("0.0100"),
                                ts_fill,
                                ts_fill,
                                None,
                                None,
                                Some(price),
                            );

                            tokio::spawn(async move {
                                tokio::time::sleep(TERMINAL_FILL_DELAY / 4).await;
                                publish();
                            });

                            // The fixture publishes the changed exposure before delayed order evidence.
                            changed_dispatch.replace_position_snapshot(&[current], &[], &[]);
                        } else {
                            publish();
                        }

                        axum::Json(serde_json::json!({"code": 200, "orders": orders}))
                    }
                }),
            )
    }

    fn reconcile_older_startup_order(
        client: LighterExecutionClient,
        cache: &Rc<RefCell<Cache>>,
        rig: &mut DispatcherRig,
        mass: &ExecutionMassStatus,
        venue_order_id: VenueOrderId,
        trade_ids: [TradeId; 2],
        later_cancel: Option<&LighterOrder>,
    ) {
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let result = manager.reconcile_execution_mass_status(mass, &engine);
        assert!(result.unresolved_positions.is_empty());

        for event in drain_events(&mut rig.rx) {
            let ExecutionEvent::Report(report) = event else {
                panic!("expected a Lighter execution report");
            };

            manager.reconcile_execution_report(&report, &engine);
        }

        if let Some(cancel) = later_cancel {
            {
                let cache = cache.borrow();
                let order = cache
                    .order(cache.client_order_id(&venue_order_id).unwrap())
                    .unwrap();
                assert_eq!(order.status(), OrderStatus::PartiallyFilled);
                assert_eq!(order.filled_qty(), Quantity::from("0.0100"));
            }

            dispatch_reduce_frame(rig, cancel, false);
            replay_startup_execution(rig, &engine, None, trade_ids[1]);
        }

        let cache = cache.borrow();
        let order = cache
            .order(cache.client_order_id(&venue_order_id).unwrap())
            .unwrap();

        let status = if later_cancel.is_some() {
            OrderStatus::Canceled
        } else {
            OrderStatus::Filled
        };

        assert_eq!(order.status(), status);
        assert_eq!(order.filled_qty(), Quantity::from("0.0100"));
        assert_eq!(order.trade_ids(), trade_ids.iter().collect::<Vec<_>>());

        let fills = order
            .events()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.commission),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(fills, vec![Some(Money::from("0.00230568 USDC")); 2]);
        let positions = cache.positions_open_refs(None, Some(&rig.instrument_id), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].signed_decimal_qty(), Decimal::new(-100, 4));
    }

    #[rstest]
    #[case::opening_without_coverage(false, false)]
    #[case::opening_with_stale_position(true, false)]
    #[case::coverage_restored(false, true)]
    #[tokio::test(start_paused = true)]
    async fn mass_status_requires_position_evidence_for_new_rest_fill(
        #[case] covered: bool,
        #[case] restore: bool,
    ) {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("STARTUP-REST");
        let (_, terminal, trade) = startup_sell_fill(&rig);
        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(&mut client, ts_fill);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);
        let dispatch = client.dispatch.clone();

        let server = startup_fill_server(
            &mut client,
            vec![terminal],
            vec![trade.clone()],
            move || {
                if !covered {
                    dispatch.invalidate_position_snapshot();
                }

                if restore {
                    let dispatch = dispatch.clone();

                    tokio::spawn(async move {
                        tokio::time::sleep(TERMINAL_FILL_DELAY / 2).await;

                        let position = PositionStatusReport::new(
                            account_id(),
                            instrument_id,
                            PositionSide::Short,
                            Quantity::from("0.0050"),
                            ts_fill,
                            ts_fill,
                            None,
                            None,
                            Some(trade.price),
                        );

                        dispatch.replace_position_snapshot(&[position], &[], &[]);
                    });
                }
            },
        )
        .await;

        let mass = if restore {
            client.generate_mass_status(Some(60)).await
        } else {
            tokio::time::resume();
            tokio::time::timeout(
                Duration::from_secs(60),
                client.generate_mass_status(Some(60)),
            )
            .await
            .expect("startup mass status did not complete")
        };

        server.abort();
        let _ = server.await;

        if restore {
            let mass = mass.unwrap().unwrap();
            assert_eq!(mass.fill_reports()[&venue_order_id][0].trade_id, trade_id);
            assert_eq!(
                mass.position_reports()[&instrument_id][0].signed_decimal_qty,
                Decimal::new(-50, 4)
            );
        } else {
            assert_eq!(
                mass.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                )
            );
        }
    }

    fn startup_unfilled_cancel(rig: &DispatcherRig) -> LighterOrder {
        let (_, mut order, _) = startup_sell_fill(rig);
        order.status = LighterOrderStatus::Canceled;
        order.remaining_base_amount = order.initial_base_amount;
        order.filled_base_amount = Decimal::ZERO;
        order.filled_quote_amount = Decimal::ZERO;
        order
    }

    fn startup_long_position(
        instrument_id: InstrumentId,
        qty: &str,
        ts_event: UnixNanos,
    ) -> PositionStatusReport {
        PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Long,
            Quantity::from(qty),
            ts_event,
            ts_event,
            None,
            None,
            Some(Decimal::new(236_131, 2)),
        )
    }

    fn register_startup_sibling(
        client: &LighterExecutionClient,
        cache: &Rc<RefCell<Cache>>,
        instrument_id: InstrumentId,
    ) -> InstrumentId {
        let sibling_id =
            client
                .registry
                .insert(TEST_MARKET_INDEX + 1, "BTC", LighterProductType::Perp);

        let Some(InstrumentAny::CryptoPerpetual(mut sibling)) =
            cache.borrow().instrument(&instrument_id).cloned()
        else {
            panic!("expected a perpetual test instrument");
        };

        sibling.id = sibling_id;
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(sibling))
            .unwrap();
        sibling_id
    }

    fn empty_fill_sweep() -> FillSweep {
        FillSweep {
            reports: Vec::new(),
            trade_metadata: AHashMap::new(),
            covers_window: true,
            oldest_served: None,
            withheld_instruments: AHashSet::new(),
        }
    }

    fn mass_status_position_qty(
        mass: &ExecutionMassStatus,
        instrument_id: InstrumentId,
    ) -> Option<Decimal> {
        let reports = mass.position_reports();

        let [report] = reports.get(&instrument_id)?.as_slice() else {
            panic!("expected one position report for {instrument_id}");
        };

        Some(report.signed_decimal_qty)
    }

    #[rstest]
    #[case::reconnect(false, None, Decimal::new(2, 1))]
    #[case::skipped_row(true, Some(Decimal::new(3, 1)), Decimal::new(3, 1))]
    #[tokio::test]
    async fn mass_status_withholds_position_without_current_evidence(
        #[case] skipped_row: bool,
        #[case] sibling_reported: Option<Decimal>,
        #[case] sibling_cached: Decimal,
    ) {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let sibling_id = register_startup_sibling(&client, &cache, instrument_id);
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();

        let rig = dispatcher_rig("STARTUP-STALE-POSITION");
        let order = startup_unfilled_cancel(&rig);
        let ts_event = UnixNanos::from_millis(order.updated_at as u64);
        set_startup_test_clock(&mut client, ts_event);
        let server = startup_fill_server(&mut client, vec![order], Vec::new(), || {}).await;

        let opening = [
            startup_long_position(instrument_id, "1.0000", ts_event),
            startup_long_position(sibling_id, "0.2000", ts_event),
        ];

        client
            .dispatch
            .replace_position_snapshot(&opening, &[], &[]);
        let opened = client
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();

        // The retained row differs from the cached position, so publishing it would change exposure
        let retained = startup_long_position(instrument_id, "1.5000", ts_event);
        client.dispatch.replace_position_snapshot(
            &[
                retained,
                startup_long_position(sibling_id, "0.2000", ts_event),
            ],
            &[],
            &[],
        );
        let current_sibling = startup_long_position(sibling_id, "0.3000", ts_event);

        let removed_unverified = if skipped_row {
            client.dispatch.replace_position_snapshot(
                std::slice::from_ref(&current_sibling),
                &[instrument_id],
                &[TEST_MARKET_INDEX],
            )
        } else {
            client.dispatch.invalidate_position_snapshot();
            Vec::new()
        };

        let unverified = client
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();

        let position_command = |id| {
            GeneratePositionStatusReports::new(
                UUID4::new(),
                ts_event,
                Some(id),
                None,
                None,
                None,
                None,
                None,
            )
        };

        let targeted = client
            .generate_position_status_reports(&position_command(instrument_id))
            .await;
        let targeted_sibling = client
            .generate_position_status_reports(&position_command(sibling_id))
            .await;

        let streamed = startup_long_position(instrument_id, "0.7000", ts_event);
        client.dispatch.replace_position_snapshot(
            &[streamed.clone(), current_sibling.clone()],
            &[],
            &[],
        );
        let replaced = client
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();

        let removed_covered =
            client
                .dispatch
                .replace_position_snapshot(&[current_sibling], &[], &[]);
        let flat = client
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();
        server.abort();
        let _ = server.await;

        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();

        let mut reconcile = |mass: &ExecutionMassStatus| {
            let result = manager.reconcile_execution_mass_status(mass, &engine);
            assert!(result.unresolved_positions.is_empty());
            let cache = cache.borrow();
            let exposure = |id: InstrumentId| -> Decimal {
                cache
                    .positions_open_refs(None, Some(&id), None, None, None)
                    .into_iter()
                    .map(|position| position.signed_decimal_qty())
                    .sum()
            };

            (exposure(instrument_id), exposure(sibling_id))
        };

        assert_eq!(reconcile(&opened), (Decimal::ONE, Decimal::new(2, 1)));

        assert!(!unverified.reports_complete());
        assert_eq!(mass_status_position_qty(&unverified, instrument_id), None);
        assert_eq!(
            mass_status_position_qty(&unverified, sibling_id),
            sibling_reported
        );
        assert!(removed_unverified.is_empty());
        assert!(targeted.is_err());
        assert_eq!(
            targeted_sibling
                .ok()
                .map(|reports| reports[0].signed_decimal_qty),
            sibling_reported,
        );
        assert_eq!(reconcile(&unverified), (Decimal::ONE, sibling_cached));

        // A streamed report is only compared, so the next mass status makes the correction
        engine.borrow_mut().reconcile_position_report(&streamed);
        assert_eq!(
            cache
                .borrow()
                .positions_open_refs(None, Some(&instrument_id), None, None, None)
                .into_iter()
                .map(|position| position.signed_decimal_qty())
                .collect::<Vec<_>>(),
            [Decimal::ONE]
        );

        assert!(replaced.reports_complete());
        assert_eq!(
            mass_status_position_qty(&replaced, instrument_id),
            Some(Decimal::new(7, 1))
        );
        assert_eq!(
            reconcile(&replaced),
            (Decimal::new(7, 1), Decimal::new(3, 1))
        );

        assert_eq!(removed_covered, [instrument_id]);
        assert!(flat.reports_complete());
        assert_eq!(
            mass_status_position_qty(&flat, instrument_id),
            Some(Decimal::ZERO)
        );
        assert_eq!(reconcile(&flat), (Decimal::ZERO, Decimal::new(3, 1)));
    }

    #[rstest]
    #[case::reconnect(false, None, Vec::new())]
    #[case::skipped_row(true, None, vec![Decimal::new(3, 1)])]
    #[case::skipped_row_out_of_scope(true, Some("BTC-PERP.LIGHTER"), vec![Decimal::new(3, 1)])]
    fn startup_omits_uncovered_positions_without_waiting(
        #[case] skipped_row: bool,
        #[case] scope: Option<&str>,
        #[case] expected: Vec<Decimal>,
    ) {
        let (client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let sibling_id = register_startup_sibling(&client, &cache, instrument_id);
        let ts_init = client.clock.get_time_ns();
        let retained = startup_long_position(instrument_id, "1.5000", ts_init);
        let sibling = startup_long_position(sibling_id, "0.3000", ts_init);
        client
            .dispatch
            .replace_position_snapshot(&[retained, sibling.clone()], &[], &[]);

        if skipped_row {
            client.dispatch.replace_position_snapshot(
                &[sibling],
                &[instrument_id],
                &[TEST_MARKET_INDEX],
            );
        } else {
            client.dispatch.invalidate_position_snapshot();
        }

        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            ts_init,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let scope: AHashSet<_> = scope.map(InstrumentId::from).into_iter().collect();
        let (reports, _, coverage) = client.cached_position_reports(&command).unwrap();
        let initial = (reports, coverage);
        let (positions, complete, _) = client
            .startup_positions(
                &command,
                &initial,
                None,
                &scope,
                &mut Vec::new(),
                &mut empty_fill_sweep(),
            )
            .now_or_never()
            .expect("startup waited for position coverage")
            .unwrap();

        assert!(!complete);
        assert_eq!(
            positions
                .iter()
                .map(|report| report.signed_decimal_qty)
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[rstest]
    fn startup_reports_incomplete_when_it_omits_a_renamed_market() {
        let (client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let ts_init = client.clock.get_time_ns();
        client.dispatch.replace_position_snapshot(
            &[startup_long_position(instrument_id, "1.5000", ts_init)],
            &[],
            &[],
        );
        client
            .registry
            .insert(TEST_MARKET_INDEX, "RENAMED", LighterProductType::Perp);

        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            ts_init,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let (reports, initial_complete, coverage) =
            client.cached_position_reports(&command).unwrap();
        let initial = (reports, coverage);
        let (positions, complete, _) = client
            .startup_positions(
                &command,
                &initial,
                None,
                &AHashSet::new(),
                &mut Vec::new(),
                &mut empty_fill_sweep(),
            )
            .now_or_never()
            .expect("startup waited for position coverage")
            .unwrap();

        assert!(initial_complete);
        assert_eq!(initial.0.len(), 1);
        assert!(positions.is_empty());
        assert!(!complete);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn mass_status_with_current_coverage_does_not_wait() {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("STARTUP-COVERED");
        let order = startup_unfilled_cancel(&rig);
        let ts_event = UnixNanos::from_millis(order.updated_at as u64);
        set_startup_test_clock(&mut client, ts_event);
        client.dispatch.replace_position_snapshot(
            &[startup_long_position(instrument_id, "1.5000", ts_event)],
            &[],
            &[],
        );
        let server = startup_fill_server(&mut client, vec![order], Vec::new(), || {}).await;

        // The held clock never advances, so any timed wait would block startup
        let (mass, elapsed) = with_clock_hold("covered startup", async {
            let start = tokio::time::Instant::now();
            let mass = client.generate_mass_status(Some(60)).await;
            (mass, start.elapsed())
        })
        .await;
        server.abort();
        let _ = server.await;

        let mass = mass.unwrap().unwrap();
        assert_eq!(elapsed, Duration::ZERO);
        assert!(mass.reports_complete());
        assert_eq!(
            mass_status_position_qty(&mass, instrument_id),
            Some(Decimal::new(15, 1))
        );
    }

    #[rstest]
    #[case::perpetual_omitted(false, None)]
    #[case::binary_option_kept(true, Some(Decimal::ONE))]
    #[tokio::test]
    async fn mass_status_opening_position_after_coverage_is_lost(
        #[case] binary_option: bool,
        #[case] expected: Option<Decimal>,
    ) {
        let rig = dispatcher_rig("STARTUP-OPENING-RECONNECT");
        let (_, mut terminal, mut trade) = startup_sell_fill(&rig);
        trade.taker_position_size_before = Some(Decimal::ONE);
        let (mut client, cache, _) = create_execution_client();
        let mut instrument_id = register_test_instrument(&client, &cache);
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(&mut client, ts_fill);

        if binary_option {
            client.config.binary_options = Some(LighterBinaryOptionsConfig::default());
            let (instrument, _) = binary_option_fixture_instrument(
                LighterMarketStatus::Active,
                false,
                trade.timestamp - 60_000,
                trade.timestamp + 86_400_000,
                "1000000.000000",
                None,
                ts_fill,
            );
            let InstrumentAny::BinaryOption(mut instrument) = instrument else {
                panic!("expected a binary option");
            };
            let market_id = 17_816;

            for registry in [&client.registry, &rig.registry] {
                instrument_id =
                    registry.insert(market_id, "OPENING", LighterProductType::BinaryOptions);
            }
            instrument.id = instrument_id;
            let instrument = InstrumentAny::BinaryOption(instrument);
            LIGHTER_INSTRUMENT_CACHE.insert(instrument_id, instrument.clone());
            cache.borrow_mut().add_instrument(instrument).unwrap();
            trade.price = Decimal::new(5, 1);
            trade.usd_amount = trade.size * trade.price;
            trade.market_id = market_id;
            terminal.price = trade.price;
            terminal.filled_quote_amount = trade.usd_amount;
            terminal.market_index = market_id;
        }

        let opening = [startup_long_position(instrument_id, "1.0000", ts_fill)];
        client.dispatch.replace_position_snapshot(
            if binary_option { &[] } else { &opening },
            &[],
            &[],
        );

        if binary_option {
            client
                .dispatch
                .replace_bo_position_snapshot(&opening, &[], &[]);
        }

        dispatch_reduce_frame(&rig, &terminal, false);
        replay_startup_trade(
            &trade,
            None,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            ts_fill,
        );

        let dispatch = rig.dispatch.clone();
        let server = startup_fill_server(&mut client, vec![terminal], Vec::new(), move || {
            dispatch.invalidate_position_snapshot();
        })
        .await;

        let mass = client.generate_mass_status(Some(60)).await;
        server.abort();
        let _ = server.await;

        let mass = mass.unwrap().unwrap();
        assert_eq!(mass_status_position_qty(&mass, instrument_id), expected);
        assert!(!mass.reports_complete());
    }

    #[rstest]
    #[case::perpetual(false)]
    #[case::binary_option_discovered_during_queries(true)]
    #[tokio::test(start_paused = true)]
    async fn mass_status_rejects_unexplained_position_change_during_queries(
        #[case] binary_option: bool,
    ) {
        let (mut client, cache, _) = create_execution_client();
        client.config.binary_options = binary_option.then(LighterBinaryOptionsConfig::default);
        let instrument_id = register_test_instrument(&client, &cache);
        let ts_event = client.clock.get_time_ns();
        let retained: Vec<_> = (!binary_option)
            .then(|| startup_long_position(instrument_id, "1.5000", ts_event))
            .into_iter()
            .collect();
        client
            .dispatch
            .replace_position_snapshot(&retained, &[], &[]);
        client.dispatch.invalidate_position_snapshot();
        let server = startup_fill_server(&mut client, Vec::new(), Vec::new(), || {}).await;

        let (changed_id, mass) = with_clock_hold("position change", async {
            let mut startup = std::pin::pin!(client.generate_mass_status(Some(60)));
            assert!(futures_util::poll!(startup.as_mut()).is_pending());

            let changed_id = if binary_option {
                let id = client
                    .registry
                    .insert(5, "EVENT-5", LighterProductType::BinaryOptions);
                client.dispatch.replace_bo_position_snapshot(
                    &[startup_long_position(id, "1", ts_event)],
                    &[],
                    &[],
                );
                client.dispatch.replace_position_snapshot(&[], &[], &[]);
                id
            } else {
                client.dispatch.replace_position_snapshot(
                    &[startup_long_position(instrument_id, "2.0000", ts_event)],
                    &[],
                    &[],
                );
                instrument_id
            };

            tokio::time::resume();
            (changed_id, startup.await)
        })
        .await;
        server.abort();
        let _ = server.await;

        assert_eq!(
            mass.unwrap_err().to_string(),
            format!(
                "Lighter startup requires matching position and trade evidence for {changed_id}"
            )
        );
    }

    #[rstest]
    #[case::excluded_market_failure(false)]
    #[case::active_order_retry(true)]
    #[tokio::test]
    async fn startup_mass_status_scopes_order_requests(#[case] retry_active: bool) {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("STARTUP-ORDER-SCOPE");
        let (_, terminal, trade) = startup_sell_fill(&rig);
        let market = terminal.market_index;
        let excluded_market = market + 1;
        client
            .registry
            .insert(excluded_market, "BTC", LighterProductType::Perp);
        client.dispatch.note_active_market(market);
        client.dispatch.note_active_market(excluded_market);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);
        set_startup_test_clock(&mut client, UnixNanos::from_millis(trade.timestamp as u64));

        let requests = Arc::new(Mutex::new(Vec::new()));

        let app =
            Router::new()
                .route(
                    "/api/v1/trades",
                    get(|| async { axum::Json(serde_json::json!({"code": 200, "trades": []})) }),
                )
                .route(
                    "/api/v1/accountActiveOrders",
                    get({
                        let requests = requests.clone();
                        move |Query(query): Query<AHashMap<String, i64>>| {
                            let requested = query["market_id"];
                            let mut requests = requests.lock();
                            let first = requests.is_empty();
                            requests.push(("active", requested));

                            async move {
                                if requested != market || first && retry_active {
                                    axum::http::StatusCode::BAD_REQUEST.into_response()
                                } else {
                                    axum::Json(serde_json::json!({"code": 200, "orders": []}))
                                        .into_response()
                                }
                            }
                        }
                    }),
                )
                .route(
                    "/api/v1/accountInactiveOrders",
                    get({
                        let requests = requests.clone();
                        move |Query(query): Query<AHashMap<String, String>>| {
                            requests
                                .lock()
                                .push(("inactive", query["market_id"].parse().unwrap()));
                            let terminal = terminal.clone();

                            async move {
                                axum::Json(serde_json::json!({"code": 200, "orders": [terminal]}))
                            }
                        }
                    }),
                );

        let server = serve_child_reports(&mut client, app).await;
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            client.generate_startup_mass_status(Some(60), &[instrument_id]),
        )
        .await
        .expect("scoped startup mass status did not complete");
        server.abort();
        let _ = server.await;

        if retry_active {
            assert!(!result.unwrap().unwrap().reports_complete());
            assert_eq!(*requests.lock(), [("active", market), ("active", market)]);
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Lighter startup requires matching position and trade evidence for {instrument_id}"
                ),
            );
            assert_eq!(*requests.lock(), [("active", market), ("inactive", market)]);
        }
    }

    #[rstest]
    #[case::pre_trade_snapshot("1.0000", true)]
    #[case::post_trade_snapshot("0.9950", false)]
    fn startup_rest_fill_uses_venue_exposure_across_receipt_times(
        #[case] opening: &str,
        #[case] expected: bool,
    ) {
        let rig = dispatcher_rig("STARTUP-REST-LATE-RECEIPT");
        let (_, _, trade) = startup_sell_fill(&rig);
        let instrument = LIGHTER_INSTRUMENT_CACHE.get(&rig.instrument_id).unwrap();
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        let ts_receipt = UnixNanos::from_millis(ts_fill.as_millis() + 1_000);
        let fill = parse_ws_fill_report(
            &trade,
            TEST_ACCOUNT_INDEX_I64,
            instrument.value(),
            account_id(),
            ts_receipt,
        )
        .unwrap()
        .unwrap();

        let initial = PositionStatusReport::new(
            account_id(),
            rig.instrument_id,
            PositionSide::Long,
            Quantity::from(opening),
            ts_receipt,
            ts_receipt,
            None,
            None,
            Some(trade.price),
        );

        let current = Decimal::new(9950, 4);

        let mut fills = [(&fill, Some(Decimal::ONE))];
        let matched = position_change_fills(&mut fills, initial.signed_decimal_qty, current);
        let relevant = matched.is_some_and(|trades| trades.contains(&fill.trade_id));

        assert_eq!(relevant, expected);
    }

    #[rstest]
    fn startup_rest_position_change_matches_only_latest_trade_sequence() {
        let rig = dispatcher_rig("STARTUP-REPEATED-EXPOSURE");
        let venue_order_id = VenueOrderId::new("440");

        let observed = [
            ("1", OrderSide::Sell, "0.2", Decimal::ONE),
            ("2", OrderSide::Sell, "0.2", Decimal::new(8, 1)),
            ("3", OrderSide::Buy, "0.4", Decimal::new(6, 1)),
            ("4", OrderSide::Sell, "0.2", Decimal::ONE),
            ("5", OrderSide::Sell, "0.2", Decimal::new(8, 1)),
        ];

        let reports: Vec<_> = observed
            .into_iter()
            .enumerate()
            .map(|(index, (trade_id, side, qty, before))| {
                let mut fill =
                    reconciliation_fill_report(rig.instrument_id, 0, venue_order_id, trade_id);
                fill.ts_event = UnixNanos::from_millis(index as u64);
                fill.order_side = side;
                fill.last_qty = Quantity::from(qty);
                (fill, before)
            })
            .collect();

        let mut history: Vec<_> = reports
            .iter()
            .map(|(fill, before)| (fill, Some(*before)))
            .collect();

        let matched = position_change_fills(&mut history, Decimal::ONE, Decimal::new(6, 1));

        assert_eq!(
            matched,
            Some(AHashSet::from_iter([TradeId::new("4"), TradeId::new("5")]))
        );
    }

    #[rstest]
    #[case::recent_offsetting_trades(true, Some(Decimal::new(-50, 4)))]
    #[case::older_trades_with_uncovered_position(false, None)]
    fn startup_rest_trade_order_evidence_is_independent_of_the_position_delta(
        #[case] covered: bool,
        #[case] expected_delta: Option<Decimal>,
    ) {
        let (client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("STARTUP-ORDER-EVIDENCE");
        let (_, terminal, trade) = startup_sell_fill(&rig);
        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);

        let snapshot = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Short,
            Quantity::from("1.0000"),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trade.price),
        );

        let initial = (
            vec![snapshot.clone()],
            PositionSnapshotCoverage {
                perp: covered.then(AHashSet::new),
                bo: None,
            },
        );

        let mut current = snapshot;
        if covered {
            current.quantity = Quantity::from("1.0050");
            current.signed_decimal_qty = Decimal::new(-10050, 4);
        }

        let order = parse_http_order_to_report(
            &terminal,
            &client.registry,
            account_id(),
            ts_fill,
            &client.dispatch,
        )
        .unwrap();

        let mut fills = FillSweep {
            reports: Vec::new(),
            trade_metadata: AHashMap::new(),
            covers_window: true,
            oldest_served: None,
            withheld_instruments: AHashSet::new(),
        };

        let trades = [
            (
                "1",
                VenueOrderId::new("401"),
                OrderSide::Buy,
                Decimal::NEGATIVE_ONE,
            ),
            (
                "2",
                VenueOrderId::new("402"),
                OrderSide::Sell,
                Decimal::new(-9950, 4),
            ),
            ("3", venue_order_id, OrderSide::Sell, Decimal::NEGATIVE_ONE),
        ];

        for (index, (id, order_id, side, before)) in trades.into_iter().enumerate() {
            let mut fill = reconciliation_fill_report(instrument_id, 0, order_id, id);
            fill.ts_event = UnixNanos::from_millis(ts_fill.as_millis() + index as u64);
            fill.order_side = side;
            fill.last_qty = Quantity::from("0.0050");

            let metadata = RestTradeMetadata {
                order_version: None,
                position_before: Some(before),
            };

            fills.trade_metadata.insert(fill.trade_id, metadata);
            fills.reports.push(fill);
        }

        let ts_start = if covered {
            ts_fill
        } else {
            UnixNanos::from_millis(ts_fill.as_millis() + 3)
        };

        let (delta, unmatched) = client.startup_rest_executions(
            ts_start,
            &initial,
            &[current],
            &[order],
            &fills,
            &AHashMap::new(),
            &AHashMap::new(),
        );

        assert_eq!(unmatched, covered.then_some(instrument_id));
        assert_eq!(delta.get(&instrument_id).copied(), expected_delta);
    }

    #[rstest]
    fn startup_order_status_revision_breaks_partial_ties_by_cumulative_fill() {
        let rig = dispatcher_rig("STARTUP-PARTIAL-TIE");
        let (_, terminal, trade) = startup_sell_fill(&rig);
        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        let instrument = LIGHTER_INSTRUMENT_CACHE.get(&rig.instrument_id).unwrap();
        let mut earlier =
            parse_ws_order_status_report(&terminal, instrument.value(), account_id(), ts_fill)
                .unwrap();
        earlier.order_status = OrderStatus::PartiallyFilled;
        earlier.filled_qty = Quantity::from("0.0020");
        let mut later = earlier.clone();
        later.filled_qty = Quantity::from("0.0040");

        assert!(startup_status_revision(&later) > startup_status_revision(&earlier));
    }

    #[rstest]
    #[case::rest_first(false, false)]
    #[case::websocket_first(true, false)]
    #[case::websocket_during_wait(true, true)]
    #[tokio::test(start_paused = true)]
    async fn mass_status_reconciles_tracked_fill_once(
        #[case] websocket_first: bool,
        #[case] delayed: bool,
    ) {
        let (mut rig, cache, mut engine, open) = reduce_order_replay();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        dispatch_reduce_frame(&rig, &open, false);
        consume_reduce_events(&mut rig, &mut engine);

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = open.order_index;
        trade.bid_id_str = Some(open.order_id.clone());
        trade.size = open.initial_base_amount;
        trade.usd_amount = trade.size * trade.price;
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let mut terminal = open.clone();
        terminal.status = LighterOrderStatus::Filled;
        terminal.remaining_base_amount = Decimal::ZERO;
        terminal.filled_base_amount = trade.size;
        terminal.filled_quote_amount = trade.usd_amount;
        terminal.updated_at = trade.timestamp;

        let mut client = create_execution_client_with_cache(cache.clone());
        client.registry = rig.registry.clone();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        client.dispatch.replace_position_snapshot(&[], &[], &[]);

        let ts_fill = UnixNanos::from_millis(trade.timestamp as u64);
        set_startup_test_clock(&mut client, ts_fill);

        let position = PositionStatusReport::new(
            account_id(),
            rig.instrument_id,
            PositionSide::Long,
            Quantity::from("0.0027"),
            ts_fill,
            ts_fill,
            None,
            None,
            Some(trade.price),
        );

        let dispatch = rig.dispatch.clone();
        let registry = rig.registry.clone();
        let emitter = rig.emitter.clone();

        let server = startup_fill_server(
            &mut client,
            vec![terminal],
            vec![trade.clone()],
            move || {
                let dispatch = dispatch.clone();
                let emitter = emitter.clone();
                let registry = registry.clone();
                let position = position.clone();
                let trade = trade.clone();

                let update = move || {
                    dispatch.replace_position_snapshot(std::slice::from_ref(&position), &[], &[]);

                    if websocket_first {
                        dispatch_lighter_trade(
                            &trade,
                            &dispatch,
                            &emitter,
                            &registry,
                            account_id(),
                            trader_id(),
                            Some(TEST_ACCOUNT_INDEX_I64),
                            ts_fill,
                        );
                    }
                };

                if delayed {
                    tokio::spawn(async move {
                        tokio::time::sleep(TERMINAL_FILL_DELAY / 2).await;
                        update();
                    });
                } else {
                    update();
                }
            },
        )
        .await;

        let mass = if delayed {
            client.generate_mass_status(None).await
        } else {
            with_clock_hold("startup mass status", client.generate_mass_status(None)).await
        }
        .unwrap()
        .unwrap();

        server.abort();
        let _ = server.await;

        if websocket_first {
            assert!(!mass.reports_complete());
            assert!(mass.position_reports().is_empty());
            assert!(mass.order_reports().is_empty());
            assert!(mass.fill_reports().is_empty());
            let events = consume_reduce_events(&mut rig, &mut engine);
            assert!(matches!(events.as_slice(), [OrderEventAny::Filled(_)]));
        } else {
            let venue_order_id = VenueOrderId::new(&open.order_id);
            assert_eq!(mass.fill_reports()[&venue_order_id][0].trade_id, trade_id);
            assert_eq!(
                mass.position_reports()[&rig.instrument_id][0].signed_decimal_qty,
                Decimal::new(27, 4),
            );

            engine.register_client(Box::new(client)).unwrap();
            let engine = RefCell::new(engine);
            let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
            let mut manager =
                ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default())
                    .unwrap();
            let result = manager.reconcile_execution_mass_status(&mass, &engine);
            assert!(result.unresolved_positions.is_empty());
        }

        let cache = cache.borrow();
        let order = cache.order(&rig.cloid).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.trade_ids(), vec![&trade_id]);
        let positions = cache.positions_open_refs(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].signed_decimal_qty(), Decimal::new(27, 4));
    }

    #[rstest]
    #[tokio::test]
    async fn mass_status_fill_sweep_ignores_unselected_trade_markets() {
        let (mut client, cache, _) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("SCOPED-FILLS");
        let included = dispatcher_test_trade(&rig, false);
        let expected = parse_lighter_trade_id(&included).unwrap();
        let mut excluded = included.clone();
        excluded.market_id = TEST_MARKET_INDEX + 1;

        let app = Router::new().route(
            "/api/v1/trades",
            get(move || {
                let trades = [included.clone(), excluded.clone()];
                async move { axum::Json(serde_json::json!({"code": 200, "trades": trades})) }
            }),
        );

        let server = serve_child_reports(&mut client, app).await;

        let cmd = GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let scope = AHashSet::from_iter([instrument_id]);
        let sweep = client
            .paginate_fill_reports(&cmd, Some(&scope))
            .await
            .unwrap();
        server.abort();
        let _ = server.await;

        let trade_ids: Vec<_> = sweep.reports.iter().map(|report| report.trade_id).collect();
        assert_eq!(trade_ids, [expected]);
        assert!(sweep.covers_window);
    }

    fn cache_startup_resting_order(
        rig: &mut DispatcherRig,
        cache: &RefCell<Cache>,
        engine: &RefCell<ExecutionEngine>,
        open: &LighterOrder,
        venue_order_id: VenueOrderId,
    ) -> ClientOrderId {
        dispatch_reduce_frame(rig, open, false);

        for event in drain_events(&mut rig.rx) {
            let ExecutionEvent::Report(report) = event else {
                panic!("expected startup order report");
            };

            engine.borrow_mut().reconcile_execution_report(&report);
        }

        let cache = cache.borrow();
        let cloid = *cache.client_order_id(&venue_order_id).unwrap();
        assert_eq!(cache.order(&cloid).unwrap().status(), OrderStatus::Accepted);
        cloid
    }

    fn set_startup_test_clock(client: &mut LighterExecutionClient, ts_fill: UnixNanos) {
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from_millis(ts_fill.as_millis() - 1),
        )));
    }

    async fn startup_fill_server(
        client: &mut LighterExecutionClient,
        terminals: Vec<LighterOrder>,
        trades: Vec<LighterTrade>,
        during_order_query: impl Fn() + Clone + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        for order in &terminals {
            client.dispatch.note_active_market(order.market_index);
        }

        let app = Router::new()
            .route(
                "/api/v1/trades",
                get(move || {
                    let trades = trades.clone();
                    async move { axum::Json(serde_json::json!({"code": 200, "trades": trades})) }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code": 200, "orders": []})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    during_order_query();
                    let terminals = terminals.clone();
                    async move { axum::Json(serde_json::json!({"code": 200, "orders": terminals})) }
                }),
            );

        serve_child_reports(client, app).await
    }
}
