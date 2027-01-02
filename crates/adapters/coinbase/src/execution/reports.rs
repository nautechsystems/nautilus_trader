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

use std::collections::hash_map::Entry;

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use futures_util::future::try_join_all;
use nautilus_common::{
    logging::map_log_level_to_filter,
    messages::execution::{
        GenerateFillReports, GenerateFillReportsBuilder, GenerateOrderStatusReport,
        GenerateOrderStatusReports, GenerateOrderStatusReportsBuilder,
        GeneratePositionStatusReports, GeneratePositionStatusReportsBuilder,
    },
};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_model::{
    identifiers::{InstrumentId, Symbol, VenueOrderId},
    instruments::InstrumentAny,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::Quantity,
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::CoinbaseExecutionClient;
use crate::{
    common::{
        consts::COINBASE_VENUE,
        enums::{CoinbaseOrderStatus, CoinbaseProductType},
    },
    http::{
        error::{Error as CoinbaseHttpError, FillPageError},
        models::{CfmPosition, Fill as CoinbaseFill, Order as CoinbaseOrder},
        parse::{
            CoinbaseFillCommissionError, parse_cfm_position_status_report, parse_fill_report,
            parse_order_status_report_with_times, parse_rfc3339_timestamp,
        },
        query::{FillListQuery, OrderListQuery},
    },
};

const ORDER_STATUSES_ACTIVE: [CoinbaseOrderStatus; 5] = [
    CoinbaseOrderStatus::Open,
    CoinbaseOrderStatus::Pending,
    CoinbaseOrderStatus::Queued,
    CoinbaseOrderStatus::CancelQueued,
    CoinbaseOrderStatus::EditQueued,
];

impl CoinbaseExecutionClient {
    pub(super) fn report_product_type(&self) -> CoinbaseProductType {
        if self.is_margin() {
            CoinbaseProductType::Future
        } else {
            CoinbaseProductType::Spot
        }
    }

    pub(super) fn report_target_in_scope(&self, instrument_id: InstrumentId) -> bool {
        instrument_id.venue == *COINBASE_VENUE
            && self.report_product_in_scope(
                instrument_id.symbol.inner(),
                CoinbaseProductType::Unknown,
                self.instruments_cache
                    .load()
                    .contains_key(instrument_id.symbol.as_str()),
            )
    }

    pub(super) async fn collect_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        if self.skip_report_target(cmd.instrument_id, "order") {
            return Ok(None);
        }

        if let Some(venue_order_id) = cmd.venue_order_id {
            let order = match self.http_client.fetch_order(venue_order_id).await {
                Ok(order) => order,
                Err(e)
                    if matches!(
                        e.downcast_ref::<CoinbaseHttpError>(),
                        Some(CoinbaseHttpError::Http { status: 404, .. })
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };

            return self.targeted_order_report(&order);
        }

        let client_order_id = cmd
            .client_order_id
            .context("Either client_order_id or venue_order_id is required")?;

        for order in self
            .http_client
            .fetch_orders_by_client_id(client_order_id)
            .await?
        {
            if let Some(report) = self.targeted_order_report(&order)? {
                return Ok(Some(report));
            }
        }

        Ok(None)
    }

    pub(super) async fn collect_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        if self.skip_report_target(cmd.instrument_id, "order") {
            return Ok(Vec::new());
        }

        let orders = self.fetch_orders_for_reports(cmd, false).await?;
        let (reports, _) = self.order_status_reports(cmd, orders, None, None).await?;
        Ok(reports)
    }

    async fn order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
        (orders, history_count, mut complete): (Vec<CoinbaseOrder>, usize, bool),
        startup_scope: Option<&AHashSet<InstrumentId>>,
        fills: Option<&mut Vec<FillReport>>,
    ) -> anyhow::Result<(Vec<OrderStatusReport>, bool)> {
        let instruments = self.instruments_cache.load();
        let ts_init = self.clock.get_time_ns();
        let mut reports = Vec::with_capacity(orders.len());
        let mut report_indices = AHashMap::new();

        for (index, order) in orders.iter().enumerate() {
            if cmd
                .instrument_id
                .is_some_and(|id| id.symbol.inner() != order.product_id)
            {
                continue;
            }

            let within_window = order_within_report_window(order, cmd, index < history_count);

            let (report, ts_fill, edited) =
                match self.order_report(order, &instruments, ts_init, startup_scope) {
                    Ok(Some(_)) if order.status == CoinbaseOrderStatus::Unknown => {
                        anyhow::bail!("Coinbase order {} has unknown status", order.order_id);
                    }
                    Ok(Some((report, ts_fill, edited))) => (Some(report), Some(ts_fill), edited),
                    Ok(None) => continue,
                    Err(e) if order.status.is_terminal() => {
                        if within_window {
                            log::warn!("{e:#}");
                            complete = false;
                        }

                        (None, None, false)
                    }
                    Err(e) => return Err(e),
                };

            merge_order_report(
                &mut reports,
                &mut report_indices,
                order.order_id.as_str(),
                OrderReportEntry {
                    report,
                    ts_fill,
                    edited,
                    include_closed: within_window,
                    fills_required: order.number_of_fills,
                    fill_qty_remaining: None,
                },
            );
        }

        if let Some(fills) = fills {
            self.collect_fill_order_reports(fills, &mut reports, &mut report_indices, cmd)
                .await?;
            complete &= retain_bounded_fills(fills, &mut reports, &report_indices);
        }

        let reports: Vec<_> = reports
            .into_iter()
            .filter_map(|entry| {
                let OrderReportEntry {
                    report,
                    include_closed,
                    ..
                } = entry;
                complete &= report.is_some() || !include_closed;
                let report = report?;
                let include = if cmd.open_only {
                    report.order_status.is_open() || report.order_status.is_inflight()
                } else {
                    !report.order_status.is_closed() || include_closed
                };

                include.then_some(report)
            })
            .collect();

        if let Some(level) = map_log_level_to_filter(cmd.log_receipt_level).to_level() {
            log::log!(level, "Received {} OrderStatusReports", reports.len());
        }

        Ok((reports, complete))
    }

    async fn fetch_orders_for_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
        allow_partial_history: bool,
    ) -> anyhow::Result<(Vec<CoinbaseOrder>, usize, bool)> {
        let history_query = OrderListQuery {
            product_id: cmd.instrument_id.map(|id| id.symbol.to_string()),
            start: cmd.start.map(|ts| ts.to_datetime_utc()),
            end: cmd.end.map(|ts| ts.to_datetime_utc()),
            ..Default::default()
        };

        let http = &self.http_client.inner;
        let mut orders = Vec::new();

        let history = async {
            let result = http
                .collect_order_pages(&history_query, None, true, &mut orders)
                .await;
            history_source_complete("orders", result, allow_partial_history)
        };

        if !cmd.open_only && cmd.start.is_none() && cmd.end.is_none() {
            let complete = history.await?;
            let history_count = orders.len();
            return Ok((orders, history_count, complete));
        }

        // Creation-time bounds would exclude older working orders, and Coinbase rejects
        // combinations of active selectors. Each active status gets a date-free query.
        let active_query = OrderListQuery {
            product_id: history_query.product_id.clone(),
            ..Default::default()
        };

        let active =
            async {
                try_join_all(ORDER_STATUSES_ACTIVE.into_iter().map(|status| {
                    http.fetch_orders_for_reconciliation(&active_query, Some(status))
                }))
                .await
                .map_err(|e| anyhow::anyhow!("Failed to fetch orders: {e}"))
            };

        if cmd.open_only {
            let orders = active.await?.into_iter().flatten().collect();
            return Ok((orders, 0, true));
        }

        let (complete, active_orders) = tokio::try_join!(history, active)?;
        let history_count = orders.len();
        orders.extend(active_orders.into_iter().flatten());
        Ok((orders, history_count, complete))
    }

    pub(super) async fn collect_fill_reports(
        &self,
        cmd: &GenerateFillReports,
        startup_scope: Option<&AHashSet<InstrumentId>>,
        allow_partial_history: bool,
    ) -> anyhow::Result<(Vec<FillReport>, bool)> {
        if self.skip_report_target(cmd.instrument_id, "fill") {
            return Ok((Vec::new(), true));
        }

        let query = FillListQuery {
            product_id: cmd.instrument_id.map(|id| id.symbol.to_string()),
            venue_order_id: cmd.venue_order_id.map(|id| id.to_string()),
            start: cmd.start.map(|ts| ts.to_datetime_utc()),
            end: cmd.end.map(|ts| ts.to_datetime_utc()),
            ..Default::default()
        };

        let mut fills = Vec::new();
        let result = self
            .http_client
            .inner
            .collect_fill_pages(
                &query,
                Some(self.report_product_type()),
                None,
                allow_partial_history,
                &mut fills,
            )
            .await;

        let (result, unreported_fills) = match result {
            Ok(()) => (Ok(()), Vec::new()),
            Err(FillPageError::Source(source_error)) => (Err(source_error), Vec::new()),
            Err(FillPageError::Malformed { error, fills }) => {
                (Err(CoinbaseHttpError::Serde(error)), fills)
            }
            Err(error @ FillPageError::Commission(_)) => return Err(error.into()),
        };

        let mut complete = history_source_complete("fills", result, allow_partial_history)?;
        let instruments = self.instruments_cache.load();
        let ts_init = self.clock.get_time_ns();
        let mut reports: Vec<FillReport> = Vec::with_capacity(fills.len());
        let bounded_start = cmd.start.filter(|_| allow_partial_history);
        let mut execution_indices = AHashMap::new();
        let mut report_count = 0;

        // Validate decodable rows from a failed page without adding them to the result.
        let fill_rows = fills
            .iter()
            .map(|fill| (fill, true))
            .chain(unreported_fills.iter().map(|fill| (fill, false)));

        for (fill, reportable) in fill_rows {
            let instrument = instruments.get(fill.product_id.as_str());

            if self.skip_report_product(
                fill.product_id,
                CoinbaseProductType::Unknown,
                instrument.is_some(),
                "fill",
                startup_scope,
            ) {
                continue;
            }

            if bounded_start.is_some_and(|start| {
                parse_rfc3339_timestamp(&fill.trade_time).is_ok_and(|trade_time| trade_time < start)
            }) {
                continue;
            }

            let Some(instrument) = instrument else {
                log::warn!("Coinbase fill instrument {} is not loaded", fill.product_id);
                complete = false;
                continue;
            };

            let mut report =
                match parse_fill_report(fill, instrument, self.core.account_id, ts_init) {
                    Ok(report) => report,
                    Err(e) if e.is::<CoinbaseFillCommissionError>() => {
                        let context = format!(
                            "Failed to report Coinbase fill {} for {}: {e:#}",
                            fill.trade_id, fill.product_id,
                        );
                        return Err(e.context(context));
                    }
                    Err(e) if reportable => {
                        log::warn!(
                            "Failed to parse Coinbase fill {} for {}: {e}",
                            fill.trade_id,
                            fill.product_id
                        );
                        complete = false;
                        continue;
                    }
                    Err(_) => continue,
                };

            if bounded_start.is_some() {
                match execution_indices.entry((report.venue_order_id, report.trade_id)) {
                    Entry::Vacant(entry) => {
                        entry.insert((reports.len(), fill, None));
                    }
                    Entry::Occupied(entry) => {
                        let (index, previous_fill, size_in_other_unit) = entry.into_mut();
                        let previous = &reports[*index];
                        report.report_id = previous.report_id;
                        report.ts_init = previous.ts_init;
                        anyhow::ensure!(
                            report == *previous
                                && fill_amounts_match(fill, previous_fill, size_in_other_unit)?,
                            "Conflicting Coinbase fill {} for order {}",
                            report.trade_id,
                            report.venue_order_id,
                        );
                        continue;
                    }
                }
            }

            reports.push(report);
            report_count += usize::from(reportable);
        }

        reports.truncate(report_count);
        Ok((reports, complete))
    }

    pub(super) async fn collect_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
        startup_scope: Option<&AHashSet<InstrumentId>>,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        if !self.is_margin() {
            if let Some(id) = cmd.instrument_id {
                log::debug!(
                    "Skipping Coinbase position report for {id}: Cash client has no positions"
                );
            }

            return Ok(Vec::new());
        }

        if self.skip_report_target(cmd.instrument_id, "position") {
            return Ok(Vec::new());
        }

        if let Some(instrument_id) = cmd.instrument_id {
            let response = self
                .http_client
                .inner
                .get_cfm_position(instrument_id.symbol.as_str())
                .await
                .with_context(|| format!("Failed to request CFM position for {instrument_id}"))?;
            let report = self.position_report(
                &response.position,
                &self.instruments_cache.load(),
                self.clock.get_time_ns(),
                startup_scope,
            )?;
            return Ok(report.into_iter().collect());
        }

        let response = self
            .http_client
            .inner
            .get_cfm_positions()
            .await
            .context("Failed to request CFM positions")?;
        let instruments = self.instruments_cache.load();
        let ts_init = self.clock.get_time_ns();
        let mut reports = Vec::with_capacity(response.positions.len());

        for position in &response.positions {
            if let Some(report) =
                self.position_report(position, &instruments, ts_init, startup_scope)?
            {
                reports.push(report);
            }
        }

        Ok(reports)
    }

    pub(super) async fn collect_mass_status(
        &self,
        lookback_mins: Option<u64>,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        log::info!("Generating ExecutionMassStatus (lookback_mins={lookback_mins:?})");

        let ts_now = self.clock.get_time_ns();
        let start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| ts_now.saturating_sub(lookback));

        let order_cmd = GenerateOrderStatusReportsBuilder::default()
            .ts_init(ts_now)
            .open_only(false)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let fill_cmd = GenerateFillReportsBuilder::default()
            .ts_init(ts_now)
            .start(start)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let position_cmd = GeneratePositionStatusReportsBuilder::default()
            .ts_init(ts_now)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let startup_scope: Option<AHashSet<_>> =
            (!instrument_ids.is_empty()).then(|| instrument_ids.iter().copied().collect());
        let startup_scope = startup_scope.as_ref();

        let bounded = start.is_some();
        let (orders, (mut fill_reports, fills_complete), position_reports) = tokio::try_join!(
            self.fetch_orders_for_reports(&order_cmd, bounded),
            self.collect_fill_reports(&fill_cmd, startup_scope, bounded),
            self.collect_position_status_reports(&position_cmd, startup_scope),
        )?;

        let companion_fills = bounded.then_some(&mut fill_reports);
        let (order_reports, orders_complete) = self
            .order_status_reports(&order_cmd, orders, startup_scope, companion_fills)
            .await?;

        log::info!("Received {} FillReports", fill_reports.len());
        log::info!("Received {} PositionReports", position_reports.len());

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            *COINBASE_VENUE,
            ts_now,
            None,
        );

        let complete = orders_complete && fills_complete;
        if bounded || !complete {
            mass_status.set_report_window(start, complete);
        }

        if self.fills_start.is_some() {
            let mut lifecycle = self.lifecycle.lock();
            for report in &order_reports {
                lifecycle.record_open(report);
            }
        }

        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        Ok(Some(mass_status))
    }

    async fn collect_fill_order_reports(
        &self,
        fills: &[FillReport],
        reports: &mut Vec<OrderReportEntry>,
        indices: &mut AHashMap<&str, usize>,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<()> {
        let mut requested = AHashSet::new();
        let instruments = self.instruments_cache.load();
        let fill_products: AHashSet<_> = fills
            .iter()
            .map(|fill| (fill.venue_order_id, fill.instrument_id.symbol.inner()))
            .collect();

        for fill in fills {
            let order_id = fill.venue_order_id;
            let id = order_id.inner().as_str();
            let listed = indices.get(id).map(|index| &reports[*index]);
            let listed_report = listed.and_then(|entry| entry.report.as_ref());
            if listed_report.is_some_and(|report| {
                report.order_side.is_some() || report.instrument_id != fill.instrument_id
            }) || !requested.insert(order_id)
            {
                continue;
            }

            let terminal_seen = listed.is_some_and(|entry| {
                entry
                    .report
                    .as_ref()
                    .is_none_or(|report| report.order_status.is_closed())
            });

            let listed_product = listed_report.map(|report| report.instrument_id.symbol.inner());

            let Some(companion) = self
                .fetch_fill_order_report(
                    order_id,
                    &fill_products,
                    listed_product,
                    terminal_seen,
                    &instruments,
                    cmd,
                )
                .await?
            else {
                continue;
            };

            merge_fill_order_report(reports, indices, id, companion);
        }

        Ok(())
    }

    async fn fetch_fill_order_report(
        &self,
        order_id: VenueOrderId,
        fill_products: &AHashSet<(VenueOrderId, Ustr)>,
        listed_product: Option<Ustr>,
        terminal_seen: bool,
        instruments: &AHashMap<String, InstrumentAny>,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Option<OrderReportEntry>> {
        let order = match self.http_client.fetch_order(order_id).await {
            Ok(order) => order,
            Err(e) => {
                log::warn!("Failed to fetch Coinbase order {order_id} for a reported fill: {e:#}");
                return Ok(None);
            }
        };

        if listed_product.is_some_and(|product| product != order.product_id)
            || !fill_products.contains(&(order_id, order.product_id))
        {
            log::warn!("Coinbase Get Order response product mismatch for order {order_id}");
            return Ok(None);
        }

        if order.status == CoinbaseOrderStatus::Unknown {
            log::warn!("Coinbase Get Order response for {order_id} has unknown status");
            return Ok(None);
        }

        if terminal_seen && listed_product.is_none() && !order.status.is_terminal() {
            return Ok(None);
        }

        let report = match self.order_report(&order, instruments, self.clock.get_time_ns(), None) {
            Err(e) if terminal_seen || order.status.is_terminal() => {
                log::warn!("{e:#}");
                return Ok(None);
            }
            report => report?,
        };

        let within_window = order_within_report_window(&order, cmd, false);
        Ok(report.map(|(report, ts_fill, edited)| OrderReportEntry {
            include_closed: within_window,
            fills_required: order.number_of_fills,
            fill_qty_remaining: None,
            report: Some(report),
            ts_fill: Some(ts_fill),
            edited,
        }))
    }

    fn targeted_order_report(
        &self,
        order: &CoinbaseOrder,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.order_report(
            order,
            &self.instruments_cache.load(),
            self.clock.get_time_ns(),
            None,
        )
        .map(|report| report.map(|(report, _, _)| report))
        .inspect_err(|e| {
            if order.status.is_terminal() {
                log::warn!("{e:#}");
            }
        })
    }

    fn order_report(
        &self,
        order: &CoinbaseOrder,
        instruments: &AHashMap<String, InstrumentAny>,
        ts_init: UnixNanos,
        startup_scope: Option<&AHashSet<InstrumentId>>,
    ) -> anyhow::Result<Option<(OrderStatusReport, UnixNanos, bool)>> {
        let instrument = instruments.get(order.product_id.as_str());

        if self.skip_report_product(
            order.product_id,
            order.product_type,
            instrument.is_some(),
            "order",
            startup_scope,
        ) {
            return Ok(None);
        }

        let instrument = instrument.with_context(|| {
            format!(
                "Coinbase order instrument {} is not loaded",
                order.product_id
            )
        })?;

        let (report, ts_fill, ts_update) =
            parse_order_status_report_with_times(order, instrument, self.core.account_id, ts_init)
                .with_context(|| {
                    format!(
                        "Failed to parse Coinbase order {} for {}",
                        order.order_id, order.product_id
                    )
                })?;

        Ok(Some((report, ts_fill, ts_update.ts_edit.is_some())))
    }

    fn position_report(
        &self,
        position: &CfmPosition,
        instruments: &AHashMap<String, InstrumentAny>,
        ts_init: UnixNanos,
        startup_scope: Option<&AHashSet<InstrumentId>>,
    ) -> anyhow::Result<Option<PositionStatusReport>> {
        let instrument = instruments.get(position.product_id.as_str());

        if self.skip_report_product(
            position.product_id,
            CoinbaseProductType::Unknown,
            instrument.is_some(),
            "position",
            startup_scope,
        ) {
            return Ok(None);
        }

        let instrument = instrument.with_context(|| {
            format!(
                "Coinbase position instrument {} is not loaded",
                position.product_id
            )
        })?;

        let report =
            parse_cfm_position_status_report(position, instrument, self.core.account_id, ts_init)
                .with_context(|| {
                format!(
                    "Failed to parse Coinbase position for {}",
                    position.product_id
                )
            })?;

        Ok(Some(report))
    }

    pub(super) fn report_product_in_scope(
        &self,
        product_id: Ustr,
        product_type: CoinbaseProductType,
        loaded: bool,
    ) -> bool {
        if self.unsupported_futures.contains(&product_id) {
            return false;
        }

        let scope = self.report_product_type();
        let product_type = match product_type {
            CoinbaseProductType::Unknown if loaded => scope,
            CoinbaseProductType::Unknown => product_type_from_id(product_id),
            known => known,
        };

        product_type == CoinbaseProductType::Unknown || product_type == scope
    }

    fn skip_report_product(
        &self,
        product_id: Ustr,
        product_type: CoinbaseProductType,
        loaded: bool,
        kind: &str,
        startup_scope: Option<&AHashSet<InstrumentId>>,
    ) -> bool {
        let in_startup_scope = startup_scope.is_none_or(|ids| {
            ids.contains(&InstrumentId::new(Symbol::new(product_id), *COINBASE_VENUE))
        });

        if in_startup_scope && self.report_product_in_scope(product_id, product_type, loaded) {
            return false;
        }

        log::debug!(
            "Skipping Coinbase {kind} report for {product_id}: outside reconciliation scope for {}",
            self.core.account_type
        );
        true
    }

    fn skip_report_target(&self, instrument_id: Option<InstrumentId>, kind: &str) -> bool {
        let Some(id) = instrument_id.filter(|id| !self.report_target_in_scope(*id)) else {
            return false;
        };

        log::debug!(
            "Skipping Coinbase {kind} report for {id}: outside {} scope",
            self.core.account_type
        );
        true
    }
}

struct OrderReportEntry {
    report: Option<OrderStatusReport>,
    ts_fill: Option<UnixNanos>,
    edited: bool,
    include_closed: bool,
    fills_required: u64,
    fill_qty_remaining: Option<Decimal>,
}

fn fill_amounts_match<'a>(
    fill: &'a CoinbaseFill,
    previous: &CoinbaseFill,
    size_in_other_unit: &mut Option<&'a str>,
) -> anyhow::Result<bool> {
    let previous_size = if fill.size_in_quote == previous.size_in_quote {
        previous.size.as_str()
    } else {
        *size_in_other_unit.get_or_insert(fill.size.as_str())
    };

    Ok(fill.commission == previous.commission
        && (fill.price == previous.price
            || fill.price.parse::<Decimal>()? == previous.price.parse::<Decimal>()?)
        && (fill.size == previous_size
            || fill.size.parse::<Decimal>()? == previous_size.parse::<Decimal>()?))
}

fn history_source_complete(
    kind: &str,
    result: Result<(), CoinbaseHttpError>,
    allow_partial_history: bool,
) -> anyhow::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if allow_partial_history => {
            log::warn!("Failed to fetch Coinbase historical {kind}: {e}");
            Ok(false)
        }
        Err(e) => anyhow::bail!("Failed to fetch {kind}: {e}"),
    }
}

fn order_within_report_window(
    order: &CoinbaseOrder,
    cmd: &GenerateOrderStatusReports,
    history_filtered: bool,
) -> bool {
    // Only the history query can establish the order's age when creation time is absent.
    !cmd.open_only
        && (cmd.start.is_none() && cmd.end.is_none()
            || parse_rfc3339_timestamp(&order.created_time).map_or(history_filtered, |created| {
                cmd.start.is_none_or(|start| created >= start)
                    && cmd.end.is_none_or(|end| created < end)
            }))
}

fn merge_order_report<'a>(
    reports: &mut Vec<OrderReportEntry>,
    indices: &mut AHashMap<&'a str, usize>,
    order_id: &'a str,
    incoming: OrderReportEntry,
) {
    match indices.entry(order_id) {
        Entry::Occupied(entry) => {
            let previous = &mut reports[*entry.get()];
            previous.include_closed |= incoming.include_closed;
            previous.fills_required = previous.fills_required.max(incoming.fills_required);

            // An absent report records a decoded terminal status whose row could not map.
            let replace = match (previous.report.as_ref(), incoming.report.as_ref()) {
                (Some(current), Some(report)) => {
                    order_report_progress(report, incoming.ts_fill, incoming.edited)
                        > order_report_progress(current, previous.ts_fill, previous.edited)
                }
                (Some(previous), None) => !previous.order_status.is_closed(),
                (None, Some(report)) => report.order_status.is_closed(),
                (None, None) => false,
            };

            if replace {
                previous.report = incoming.report;
                previous.ts_fill = incoming.ts_fill;
                previous.edited = incoming.edited;
            }
        }
        Entry::Vacant(entry) => {
            entry.insert(reports.len());
            reports.push(incoming);
        }
    }
}

fn merge_fill_order_report<'a>(
    reports: &mut Vec<OrderReportEntry>,
    indices: &mut AHashMap<&'a str, usize>,
    order_id: &'a str,
    companion: OrderReportEntry,
) {
    let side = companion
        .report
        .as_ref()
        .and_then(|report| report.order_side);
    merge_order_report(reports, indices, order_id, companion);

    if let Some(report) = &mut reports[indices[order_id]].report {
        report.order_side = report.order_side.or(side);
    }
}

fn retain_bounded_fills(
    fills: &mut Vec<FillReport>,
    reports: &mut [OrderReportEntry],
    indices: &AHashMap<&str, usize>,
) -> bool {
    // Before linking fills, inclusion records whether a snapshot places creation inside the window.
    for entry in reports.iter_mut() {
        if !entry.include_closed {
            entry.fills_required = 0;
        } else if entry.fills_required > 0
            && let Some(report) = &entry.report
            && report.order_status.is_closed()
        {
            entry.fill_qty_remaining = Some(report.filled_qty.as_decimal());
        }
    }

    let mut complete = true;
    fills.retain(|fill| {
        let entry = indices
            .get(fill.venue_order_id.as_str())
            .map(|index| &mut reports[*index]);

        if entry
            .as_ref()
            .and_then(|entry| entry.report.as_ref())
            .is_some_and(|report| {
                report.instrument_id != fill.instrument_id
                    || report
                        .order_side
                        .is_some_and(|side| side != fill.order_side)
            })
        {
            log::warn!(
                "Coinbase fill {} does not match order {}",
                fill.trade_id,
                fill.venue_order_id
            );
            complete = false;
            return false;
        }

        let Some(entry) = entry else {
            complete = false;
            return true;
        };

        let has_side = entry
            .report
            .as_ref()
            .is_some_and(|report| report.order_side.is_some());
        let usable = !fill.last_qty.is_zero() && has_side;
        if usable {
            entry.fills_required = entry.fills_required.saturating_sub(1);
            entry.fill_qty_remaining = entry
                .fill_qty_remaining
                .map(|remaining| (remaining - fill.last_qty.as_decimal()).max(Decimal::ZERO));
        }

        entry.include_closed |= has_side;
        complete &= usable;
        true
    });

    complete
        && reports.iter().all(|entry| {
            entry.fills_required == 0 && entry.fill_qty_remaining.is_none_or(|qty| qty.is_zero())
        })
}

fn order_report_progress(
    report: &OrderStatusReport,
    ts_fill: Option<UnixNanos>,
    edited: bool,
) -> (bool, Quantity, Option<UnixNanos>, Option<UnixNanos>, bool) {
    // A confirmed terminal status supersedes working snapshots even when Coinbase omits
    // last_fill_time. An accepted edit can predate ts_accepted when creation falls back to ts_init.
    let last_update = (edited || report.ts_last > report.ts_accepted).then_some(report.ts_last);

    (
        report.order_status.is_closed(),
        report.filled_qty,
        last_update,
        ts_fill.filter(|ts| *ts > report.ts_accepted),
        report.order_status.is_inflight(),
    )
}

fn product_type_from_id(product_id: Ustr) -> CoinbaseProductType {
    let product_id = product_id.as_str();
    if product_id.ends_with("-CDE") {
        CoinbaseProductType::Future
    } else if product_id
        .split_once('-')
        .is_some_and(|(base, quote)| !base.is_empty() && !quote.is_empty() && !quote.contains('-'))
    {
        CoinbaseProductType::Spot
    } else {
        CoinbaseProductType::Unknown
    }
}
