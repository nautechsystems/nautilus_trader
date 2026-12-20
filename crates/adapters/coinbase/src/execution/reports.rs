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

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::messages::execution::{
    GenerateFillReports, GenerateFillReportsBuilder, GenerateOrderStatusReport,
    GenerateOrderStatusReports, GenerateOrderStatusReportsBuilder, GeneratePositionStatusReports,
    GeneratePositionStatusReportsBuilder,
};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_model::{
    identifiers::{InstrumentId, Symbol},
    instruments::InstrumentAny,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
};
use ustr::Ustr;

use super::CoinbaseExecutionClient;
use crate::{
    common::{consts::COINBASE_VENUE, enums::CoinbaseProductType},
    http::{
        error::Error as CoinbaseHttpError,
        models::{CfmPosition, Order as CoinbaseOrder},
        parse::{
            CoinbaseFillCommissionError, parse_cfm_position_status_report, parse_fill_report,
            parse_order_status_report,
        },
        query::{FillListQuery, OrderListQuery},
    },
};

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
        startup_scope: Option<&AHashSet<InstrumentId>>,
    ) -> anyhow::Result<(Vec<OrderStatusReport>, bool)> {
        if self.skip_report_target(cmd.instrument_id, "order") {
            return Ok((Vec::new(), true));
        }

        let query = OrderListQuery {
            product_id: cmd.instrument_id.map(|id| id.symbol.to_string()),
            open_only: cmd.open_only,
            start: cmd.start.map(|ts| ts.to_datetime_utc()),
            end: cmd.end.map(|ts| ts.to_datetime_utc()),
            ..Default::default()
        };

        let orders = self
            .http_client
            .inner
            .fetch_all_orders(&query)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch orders: {e}"))?;
        let instruments = self.instruments_cache.load();
        let ts_init = self.clock.get_time_ns();
        let mut reports = Vec::with_capacity(orders.len());
        let mut complete = true;

        for order in &orders {
            match self.order_report(order, &instruments, ts_init, startup_scope) {
                Ok(Some(report)) => reports.push(report),
                Ok(None) => (),
                Err(e) if order.status.is_terminal() => {
                    log::warn!("{e:#}");
                    complete = false;
                }
                Err(e) => return Err(e),
            }
        }

        Ok((reports, complete))
    }

    pub(super) async fn collect_fill_reports(
        &self,
        cmd: &GenerateFillReports,
        startup_scope: Option<&AHashSet<InstrumentId>>,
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

        let fills = self
            .http_client
            .inner
            .fetch_fills_by_product_type(&query, Some(self.report_product_type()))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch fills: {e}"))?;
        let instruments = self.instruments_cache.load();
        let ts_init = self.clock.get_time_ns();
        let mut reports = Vec::with_capacity(fills.len());
        let mut complete = true;

        for fill in &fills {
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

            let Some(instrument) = instrument else {
                log::warn!("Coinbase fill instrument {} is not loaded", fill.product_id);
                complete = false;
                continue;
            };

            match parse_fill_report(fill, instrument, self.core.account_id, ts_init) {
                Ok(report) => reports.push(report),
                Err(e) if e.is::<CoinbaseFillCommissionError>() => {
                    let context = format!(
                        "Failed to report Coinbase fill {} for {}: {e:#}",
                        fill.trade_id, fill.product_id,
                    );
                    return Err(e.context(context));
                }
                Err(e) => {
                    log::warn!(
                        "Failed to parse Coinbase fill {} for {}: {e}",
                        fill.trade_id,
                        fill.product_id
                    );
                    complete = false;
                }
            }
        }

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

        let ((order_reports, orders_complete), (fill_reports, fills_complete), position_reports) =
            tokio::try_join!(
                self.collect_order_status_reports(&order_cmd, startup_scope),
                self.collect_fill_reports(&fill_cmd, startup_scope),
                self.collect_position_status_reports(&position_cmd, startup_scope),
            )?;

        log::info!("Received {} OrderStatusReports", order_reports.len());
        log::info!("Received {} FillReports", fill_reports.len());
        log::info!("Received {} PositionReports", position_reports.len());

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            *COINBASE_VENUE,
            ts_now,
            None,
        );

        // The order query bounds creation time, which cannot certify a complete report window
        if !orders_complete || !fills_complete {
            mass_status.set_report_window(start, false);
        }

        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);

        Ok(Some(mass_status))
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
    ) -> anyhow::Result<Option<OrderStatusReport>> {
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

        let report = parse_order_status_report(order, instrument, self.core.account_id, ts_init)
            .with_context(|| {
                format!(
                    "Failed to parse Coinbase order {} for {}",
                    order.order_id, order.product_id
                )
            })?;

        Ok(Some(report))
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
