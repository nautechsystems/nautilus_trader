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

//! Report collection for the Interactive Brokers execution client.
//!
//! Collection owns everything it uses and never touches the live cache, so it can run on a
//! runtime worker as an `ExecutionReportTask` and inline through the same code.

use ibapi::{
    client::Client,
    orders::{CommissionAndFeesReport, Order as IBOrder, OrderData},
};
use indexmap::IndexMap;
use nautilus_live::execution::reports::retain_order_status_reports;
use nautilus_model::enums::AvgPxReconciliation;

use super::{
    account::{
        positions_read_error, positions_unended_error, request_timeout_error,
        within_request_timeout,
    },
    core::*,
    fill_matcher::{Fill, is_pending},
    parse::{
        FillEvidence, align_fill_instruments_to_orders, completed_order_time,
        link_order_contingencies, order_reference, parse_order_data_to_report, read_execution_ts,
    },
};
use crate::common::symbology::is_canonical_occ_option_symbol;

type ComboOrders = AHashMap<(Ustr, i64), (ClientOrderId, InstrumentId)>;

/// Inputs for turning IB report data into reports, with no venue access.
#[derive(Clone)]
pub(super) struct IbReportContext {
    instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    account_id: AccountId,
    order_instruments: Arc<AHashMap<OrderReference, InstrumentId>>,
    combo_orders: Arc<ComboOrders>,
    position_instruments: Arc<AHashSet<InstrumentId>>,
    order_references: OrderReferences,
    order_tracker: Option<OrderTracker>,
}

impl IbReportContext {
    pub(super) fn new(
        instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
        account_id: AccountId,
        order_instruments: AHashMap<OrderReference, InstrumentId>,
        position_instruments: AHashSet<InstrumentId>,
    ) -> Self {
        Self {
            instrument_provider,
            account_id,
            order_instruments: Arc::new(order_instruments),
            combo_orders: Arc::default(),
            position_instruments: Arc::new(position_instruments),
            order_references: OrderReferences::default(),
            order_tracker: None,
        }
    }

    // Returns the reports of one read under the client order IDs their order references identify
    fn identify_reports(
        &self,
        orders: Vec<Unidentified<OrderStatusReport>>,
        fills: FillEvidence<Unidentified<FillReport>>,
    ) -> (Vec<OrderStatusReport>, FillEvidence) {
        let fill_count = fills.reports.len();
        let unidentified = fills
            .reports
            .into_iter()
            .chain(fills.combo_leg_reports)
            .collect();
        let tracked = self
            .order_tracker
            .as_ref()
            .map(|tracker| tracker.state.lock());
        let (orders, mut identified) =
            self.order_references
                .identify(tracked.as_deref(), orders, unidentified);
        let combo_leg_reports = identified.split_off(fill_count);
        let fills = FillEvidence {
            reports: identified,
            combo_leg_reports,
            missing_all: fills.missing_all,
            missing_instruments: fills.missing_instruments,
            missing_commission_orders: fills.missing_commission_orders,
            exercise_venue_order_ids: fills.exercise_venue_order_ids,
            execution_ids: fills.execution_ids,
        };
        (orders, fills)
    }

    pub(super) fn identify_fills(
        &self,
        fills: FillEvidence<Unidentified<FillReport>>,
    ) -> FillEvidence {
        self.identify_reports(Vec::new(), fills).1
    }

    pub(super) fn with_order_tracker(mut self, order_tracker: OrderTracker) -> Self {
        self.order_tracker = Some(order_tracker);
        self
    }

    pub(super) fn with_combo_orders(mut self, combo_orders: ComboOrders) -> Self {
        self.combo_orders = Arc::new(combo_orders);
        self
    }

    pub(super) fn with_order_references(mut self, order_references: OrderReferences) -> Self {
        self.order_references = order_references;
        self
    }

    fn attribute_shared_position(
        &self,
        instrument: InstrumentAny,
        contract: &Contract,
        requested: Option<InstrumentId>,
    ) -> InstrumentAny {
        let mut routes = self.instrument_provider.routes(&instrument.id());
        routes.retain(|(id, _)| self.instrument_provider.has_position_report_coverage(*id));
        if routes.len() < 2 {
            return instrument;
        }

        let held: Vec<InstrumentId> = routes
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| self.position_instruments.contains(id))
            .collect();
        let named = if held.is_empty() {
            routes
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| {
                    self.order_instruments
                        .values()
                        .any(|order_id| order_id == id)
                })
                .collect()
        } else {
            held
        };
        // Moving a requested OCC position to another route would report the requested ID flat.
        let requested_occ_listing = requested == Some(instrument.id())
            && matches!(&instrument, InstrumentAny::OptionContract(_))
            && is_canonical_occ_option_symbol(instrument.id().symbol.as_str());
        let attributed = match named.as_slice() {
            [id] => Some(*id),
            _ if requested_occ_listing
                || self
                    .instrument_provider
                    .has_qualified_occ_listing(instrument.id()) =>
            {
                None
            }
            _ => self
                .preferred_legacy_occ_listing(instrument.id(), contract)
                .or_else(|| {
                    routes
                        .iter()
                        .find(|(_, exchange)| exchange.as_str() == "SMART")
                        .map(|(id, _)| *id)
                }),
        };

        attributed
            .filter(|id| *id != instrument.id())
            .and_then(|id| self.instrument_provider.find(&id))
            .unwrap_or(instrument)
    }

    // Returns an error for an execution whose time cannot be parsed
    fn command_excludes(
        cmd: &GenerateFillReports,
        exec_data: &ExecutionData,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<bool> {
        if cmd
            .instrument_id
            .is_some_and(|filter_id| instrument_id != filter_id)
        {
            return Ok(true);
        }

        if cmd.venue_order_id.is_some_and(|filter_venue_order_id| {
            ib_venue_order_id(exec_data.execution.order_id, exec_data.execution.perm_id)
                != filter_venue_order_id
                && parse::fill_venue_order_id(&exec_data.execution) != filter_venue_order_id
        }) {
            return Ok(true);
        }

        if cmd.start.is_none() && cmd.end.is_none() {
            return Ok(false);
        }
        // The time of a fill in an unknown time zone is unknown, so no window excludes it
        let Some(ts) = read_execution_ts(&exec_data.execution)? else {
            return Ok(false);
        };
        Ok(cmd.start.is_some_and(|start| ts < start) || cmd.end.is_some_and(|end| ts > end))
    }

    fn build_historical_fill_report(
        &self,
        exec_data: &ExecutionData,
        instrument_id: InstrumentId,
        commission: f64,
        commission_currency: &str,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Unidentified<FillReport>> {
        parse_execution_to_unidentified_fill_report(
            &exec_data.execution,
            &exec_data.contract,
            commission,
            commission_currency,
            instrument_id,
            self.account_id,
            &self.instrument_provider,
            ts_init,
            None, // avg_px (not available in historical fills)
        )
    }

    fn resolve_historical_execution_instrument_id(
        &self,
        exec_data: &ExecutionData,
    ) -> anyhow::Result<InstrumentId> {
        self.resolve_order_ref_instrument_id(
            &exec_data.execution.order_ref,
            &exec_data.contract,
            ContractSource::Execution,
        )
    }

    // An `exchange` order param, or a direct-routed ID sharing the contract ID, makes IB echo
    // an exchange another loaded ID may route to, so the instrument of the cached order the
    // order reference names comes first when the contract identifies it
    fn resolve_order_ref_instrument_id(
        &self,
        order_ref: &str,
        contract: &Contract,
        source: ContractSource,
    ) -> anyhow::Result<InstrumentId> {
        if let Some(instrument_id) =
            order_reference(order_ref).and_then(|reference| self.order_instruments.get(&reference))
            && !self
                .instrument_provider
                .has_conflicting_occ_listing_owner(*instrument_id)
            && self.instrument_provider.contract_identifies_instrument(
                contract,
                *instrument_id,
                source,
            )?
        {
            return Ok(*instrument_id);
        }

        let instrument_id = self.resolve_report_contract_instrument_id(contract, source)?;
        Ok(self
            .preferred_legacy_occ_listing(instrument_id, contract)
            .unwrap_or(instrument_id))
    }

    fn preferred_legacy_occ_listing(
        &self,
        instrument_id: InstrumentId,
        contract: &Contract,
    ) -> Option<InstrumentId> {
        if contract.security_type != Some(SecurityType::Option)
            || contract.contract_id == 0
            || !is_canonical_occ_option_symbol(instrument_id.symbol.as_str())
            || self
                .instrument_provider
                .instrument_id_to_ib_contract(&instrument_id)
                .is_none_or(|cached| {
                    cached.contract_id != contract.contract_id
                        || cached.security_type != Some(SecurityType::Option)
                })
            || self
                .instrument_provider
                .has_qualified_occ_listing(instrument_id)
        {
            return None;
        }

        let mut routes = self.instrument_provider.routes(&instrument_id);
        routes.retain(|(id, _)| id.symbol == instrument_id.symbol);
        if routes.len() < 2 {
            return None;
        }

        let mut held = routes
            .iter()
            .map(|(id, _)| id)
            .filter(|id| self.position_instruments.contains(id));

        match (held.next(), held.next()) {
            (None, _) => self.instrument_provider.consolidated_listing(&routes),
            (Some(id), None) => Some(*id),
            // A single position report cannot represent both cached listings.
            (Some(_), Some(_)) => None,
        }
    }

    pub(super) fn resolve_report_contract_instrument_id(
        &self,
        contract: &Contract,
        source: ContractSource,
    ) -> anyhow::Result<InstrumentId> {
        self.instrument_provider
            .resolve_instrument_id_for_contract(contract, source)
            .context("Failed to resolve IBKR report contract to instrument ID")
    }

    pub(super) fn resolve_order_report_identity(
        &self,
        data: &OrderData,
    ) -> anyhow::Result<(InstrumentId, Option<ClientOrderId>)> {
        if data.contract.security_type == Some(ibapi::contracts::SecurityType::Spread)
            && let Some(&(client_order_id, instrument_id)) = self
                .combo_orders
                .get(&(Ustr::from(data.order.account.as_str()), data.order.perm_id))
        {
            return Ok((instrument_id, Some(client_order_id)));
        }

        let instrument_id = self.resolve_order_ref_instrument_id(
            &data.order.order_ref,
            &data.contract,
            ContractSource::OrderEcho,
        )?;
        Ok((instrument_id, None))
    }

    /// IB's average cost is a price in the contract's currency times the multiplier.
    pub(super) fn position_avg_px_open(
        instrument: &InstrumentAny,
        average_cost: f64,
    ) -> Option<Decimal> {
        if average_cost <= 0.0 {
            return None;
        }

        let multiplier = instrument.multiplier().as_f64();
        let converted_avg_cost = average_cost / multiplier;
        Decimal::from_f64_retain(converted_avg_cost)
            .map(|price| price.round_dp(instrument.price_precision() as u32))
    }

    pub(super) fn warn_historical_fill_report_parse_error(
        exec_data: &ExecutionData,
        error: &anyhow::Error,
    ) {
        let contract = &exec_data.contract;
        let execution = &exec_data.execution;
        log::warn!(
            "Failed to parse IBKR historical fill report: {error:#} (symbol={}, sec_type={:?}, \
             exchange={}, primary_exchange={}, local_symbol={}, con_id={}, order_id={}, \
             order_ref={}, execution_id={})",
            contract.symbol.as_str(),
            contract.security_type,
            contract.exchange.as_str(),
            contract.primary_exchange.as_str(),
            contract.local_symbol,
            contract.contract_id,
            execution.order_id,
            execution.order_ref,
            execution.execution_id,
        );
    }
}

#[derive(Clone, Copy)]
enum OrderReportMode<'a> {
    Bulk,
    Startup,
    Targeted(&'a GenerateOrderStatusReport),
}

pub(super) struct OrderEvidence<R = OrderStatusReport> {
    pub(super) reports: Vec<R>,
    open_order_ids: AHashSet<VenueOrderId>,
    terminal_completed_order_ids: AHashSet<VenueOrderId>,
    pub(super) orders_skipped_in_window: bool,
}

impl OrderEvidence {
    pub(super) fn check_startup_commissions(
        &self,
        missing_commission_orders: &AHashSet<VenueOrderId>,
        cached_order_is_terminal: impl Fn(&VenueOrderId) -> bool,
    ) -> anyhow::Result<()> {
        for venue_order_id in missing_commission_orders {
            if self.terminal_completed_order_ids.contains(venue_order_id) {
                continue;
            }

            anyhow::ensure!(
                !self.open_order_ids.contains(venue_order_id),
                "Cannot reconcile working IB order {venue_order_id} with a missing commission report",
            );

            if let Some(report) = self
                .reports
                .iter()
                .find(|report| &report.venue_order_id == venue_order_id)
            {
                anyhow::ensure!(
                    report.order_status.is_closed(),
                    "Cannot reconcile working IB order {venue_order_id} with a missing commission report",
                );
            } else {
                anyhow::ensure!(
                    cached_order_is_terminal(venue_order_id),
                    "Cannot confirm IB order {venue_order_id} with a missing commission report is terminal",
                );
            }
        }

        Ok(())
    }
}

// The engine names an external order that IB gives no client order ID by its venue order ID, which
// it keeps when a later read finds a reference that identifies the order
fn names_order(
    id: ClientOrderId,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
) -> bool {
    client_order_id == Some(id) || id.as_str() == venue_order_id.as_str()
}

// Links the reports of one read of the order lists, under the client order IDs they end with
fn link_order_evidence(
    evidence: &mut OrderEvidence,
    ib_orders: &[IBOrder],
    cmd: &GenerateOrderStatusReports,
) {
    link_order_contingencies(&mut evidence.reports, ib_orders);

    if !cmd.open_only {
        retain_order_status_reports(&mut evidence.reports, cmd);
    }
}

/// Owned Interactive Brokers report collection.
pub(super) struct IbReportClient {
    client: Arc<Client>,
    context: IbReportContext,
    ib_account: Ustr,
    request_timeout: Duration,
    fetch_all_open_orders: bool,
}

impl IbReportClient {
    pub(super) fn new(
        client: Arc<Client>,
        context: IbReportContext,
        ib_account: Ustr,
        request_timeout: Duration,
        fetch_all_open_orders: bool,
    ) -> Self {
        Self {
            client,
            context,
            ib_account,
            request_timeout,
            fetch_all_open_orders,
        }
    }

    pub(super) async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let plural_cmd = GenerateOrderStatusReports {
            command_id: cmd.command_id,
            ts_init: cmd.ts_init,
            open_only: false,
            instrument_id: cmd.instrument_id,
            start: None,
            end: None,
            params: cmd.params.clone(),
            log_receipt_level: LogLevel::Info,
            correlation_id: cmd.correlation_id,
            causation_id: cmd.causation_id,
        };

        let evidence = self
            .generate_order_evidence(&plural_cmd, OrderReportMode::Targeted(cmd))
            .await?;

        // Filter by client_order_id and venue_order_id
        let report = evidence.reports.into_iter().find(|r| {
            let matches_client = cmd
                .client_order_id
                .is_none_or(|id| names_order(id, r.client_order_id, r.venue_order_id));

            let matches_venue = if let Some(filter_venue_id) = cmd.venue_order_id {
                r.venue_order_id == filter_venue_id
            } else {
                true
            };

            matches_client && matches_venue
        });

        Ok(report)
    }

    pub(super) async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let evidence = self
            .generate_order_evidence(cmd, OrderReportMode::Bulk)
            .await?;
        Ok(evidence.reports)
    }

    /// Reads the order lists and then the executions of a mass status, and identifies their
    /// reports together, as the executions can show an order reference to be shared that the
    /// order lists carry once.
    pub(super) async fn generate_mass_evidence(
        &self,
        order_cmd: &GenerateOrderStatusReports,
        fill_cmd: GenerateFillReports,
    ) -> anyhow::Result<(OrderEvidence, FillEvidence)> {
        let (orders, ib_orders) = self
            .read_order_evidence(order_cmd, OrderReportMode::Startup)
            .await?;
        let fills = self.read_fill_evidence(fill_cmd).await?;
        let (mut orders, fills) = self.identify_evidence(orders, fills);
        link_order_evidence(&mut orders, &ib_orders, order_cmd);
        Ok((orders, fills))
    }

    // Gives the reports of one read the client order IDs their order references identify
    fn identify_evidence(
        &self,
        orders: OrderEvidence<Unidentified<OrderStatusReport>>,
        fills: FillEvidence<Unidentified<FillReport>>,
    ) -> (OrderEvidence, FillEvidence) {
        let (reports, fills) = self.context.identify_reports(orders.reports, fills);
        let orders = OrderEvidence {
            reports,
            open_order_ids: orders.open_order_ids,
            terminal_completed_order_ids: orders.terminal_completed_order_ids,
            orders_skipped_in_window: orders.orders_skipped_in_window,
        };
        (orders, fills)
    }

    async fn generate_order_evidence(
        &self,
        cmd: &GenerateOrderStatusReports,
        mode: OrderReportMode<'_>,
    ) -> anyhow::Result<OrderEvidence> {
        let (evidence, ib_orders) = self.read_order_evidence(cmd, mode).await?;
        let (mut evidence, _) = self.identify_evidence(evidence, FillEvidence::default());
        link_order_evidence(&mut evidence, &ib_orders, cmd);
        Ok(evidence)
    }

    // Reads the order lists. The reports are unlinked, and name orders by their references
    async fn read_order_evidence(
        &self,
        cmd: &GenerateOrderStatusReports,
        mode: OrderReportMode<'_>,
    ) -> anyhow::Result<(OrderEvidence<Unidentified<OrderStatusReport>>, Vec<IBOrder>)> {
        let client = self.client.as_ref();

        let timeout_dur = self.request_timeout;
        let mut open_orders = self
            .retry_snapshot("open orders", || async {
                let subscription = tokio::time::timeout(
                    timeout_dur,
                    request_open_orders(client, self.fetch_all_open_orders),
                )
                .await
                .context("Timeout requesting open orders")??;
                Ok(collect_order_data(subscription, timeout_dur).await?)
            })
            .await?;

        if matches!(mode, OrderReportMode::Startup) {
            open_orders.retain(|data| self.startup_order_in_scope(data));
        }
        self.context
            .instrument_provider
            .load_reported_contracts(
                client,
                open_orders.iter().map(|data| &data.contract),
                timeout_dur,
            )
            .await;
        let mut reports = Vec::new();
        let mut ib_orders = Vec::new();
        let ts_init = get_atomic_clock_realtime().get_time_ns();
        let ib_account = self.ib_account;

        let mut orders_skipped_in_window = false;
        let mut open_order_ids = AHashSet::new();
        let mut unresolved_open_orders = Vec::new();

        for data in open_orders {
            if !data.order.account.is_empty() && data.order.account != ib_account {
                continue;
            }

            let identity = match self.order_report_identity(&data, mode, false) {
                Ok(identity) => identity,
                Err(e) if matches!(mode, OrderReportMode::Startup) => {
                    unresolved_open_orders.push((self.permanent_order_id_in_account(&data), e));
                    None
                }
                Err(e) => return Err(e),
            };
            let Some((instrument_id, cached_order_id)) = identity else {
                orders_skipped_in_window = true;
                continue;
            };

            // Filter by instrument_id if specified
            if let Some(filter_id) = cmd.instrument_id
                && instrument_id != filter_id
            {
                continue;
            }

            // Paper Gateway 226 omits OrderState::average_price from captured open orders
            let mut report = parse_order_data_to_report(
                &data,
                false,
                instrument_id,
                self.context.account_id,
                &self.context.instrument_provider,
                ts_init,
            )
            .with_context(|| format!("Failed to parse IB order {}", data.order.order_id))?;

            if let Some(client_order_id) = cached_order_id {
                report.set_reference(Some(client_order_id.into()));
            }

            if matches!(mode, OrderReportMode::Startup) && open_order_may_be_working(&data) {
                open_order_ids.insert(report.report().venue_order_id);
            }
            reports.push(report);
            ib_orders.push(data.order);
        }

        let terminal_completed_order_ids = if cmd.open_only {
            AHashSet::new()
        } else {
            let (skipped, terminal_ids) = self
                .collect_completed_orders(cmd, mode, &mut reports, &mut ib_orders, ts_init)
                .await?;
            orders_skipped_in_window |= skipped;
            terminal_ids
        };

        // Only the newer venue reply can supersede an unresolved working listing.
        for (id, e) in unresolved_open_orders {
            if id.is_none_or(|id| !terminal_completed_order_ids.contains(&id)) {
                return Err(e);
            }
            log::warn!("Skipping unresolved IB open-order row confirmed terminal: {e:#}");
        }

        let evidence = OrderEvidence {
            reports,
            open_order_ids,
            terminal_completed_order_ids,
            orders_skipped_in_window,
        };
        Ok((evidence, ib_orders))
    }

    async fn collect_completed_orders(
        &self,
        cmd: &GenerateOrderStatusReports,
        mode: OrderReportMode<'_>,
        reports: &mut Vec<Unidentified<OrderStatusReport>>,
        ib_orders: &mut Vec<IBOrder>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<(bool, AHashSet<VenueOrderId>)> {
        let client = self.client.as_ref();
        let timeout_dur = self.request_timeout;
        let ib_account = self.ib_account;
        let mut completed = self
            .retry_snapshot("completed orders", || async {
                let subscription = tokio::time::timeout(
                    timeout_dur,
                    client.completed_orders(ibapi::orders::ApiOnly::No),
                )
                .await
                .context("Timeout requesting completed orders")??;
                Ok(collect_completed_order_data(subscription, timeout_dur).await?)
            })
            .await?;

        if matches!(mode, OrderReportMode::Startup) {
            completed.retain(|data| self.startup_order_in_scope(data));
        }
        self.context
            .instrument_provider
            .load_reported_contracts(
                client,
                completed.iter().map(|data| &data.contract),
                timeout_dur,
            )
            .await;

        let mut skipped_in_window = false;
        let mut terminal_ids = AHashSet::new();

        for mut data in completed {
            if !data.order.account.is_empty() && data.order.account != ib_account {
                continue;
            }

            let permanent_id = match mode {
                OrderReportMode::Startup => self.permanent_order_id_in_account(&data),
                _ => None,
            };

            if let Some(id) = permanent_id
                && !open_order_may_be_working(&data)
            {
                terminal_ids.insert(id);
            }

            // An OCA group that reduces its members on a fill cancels an unfilled member
            // by reducing its quantity to zero, leaving nothing to reconcile
            if data.order.total_quantity == 0.0 && data.order.filled_quantity == 0.0 {
                log::debug!(
                    "Skipping completed IB order {} with zero quantity",
                    data.order.perm_id
                );
                continue;
            }

            let Some((instrument_id, cached_order_id)) =
                self.order_report_identity(&data, mode, true)?
            else {
                skipped_in_window |= completed_order_time(&data).ok().is_none_or(|ts| {
                    cmd.start.is_none_or(|start| ts >= start) && cmd.end.is_none_or(|end| ts <= end)
                });
                continue;
            };

            if cmd
                .instrument_id
                .is_some_and(|filter_id| instrument_id != filter_id)
            {
                continue;
            }

            let mut report = parse_order_data_to_report(
                &data,
                true,
                instrument_id,
                self.context.account_id,
                &self.context.instrument_provider,
                ts_init,
            )
            .context("Failed to parse completed IB order")?;

            if let Some(client_order_id) = cached_order_id {
                report.set_reference(Some(client_order_id.into()));
            }

            if let Some(id) = permanent_id
                && report.report().order_status.is_closed()
            {
                terminal_ids.insert(id);
            }

            if let Some(index) = ib_orders.iter().position(|order| {
                order.perm_id > 0
                    && order.perm_id == data.order.perm_id
                    && order.account == data.order.account
            }) {
                if data.order.order_id == 0 {
                    data.order.order_id = ib_orders[index].order_id;
                    data.order.client_id = ib_orders[index].client_id;
                    report.set_route(Some((data.order.client_id, data.order.order_id)));
                }
                report.report_mut().report_id = reports[index].report().report_id;
                reports[index] = report;
                ib_orders[index] = data.order;
            } else if !reports
                .iter()
                .any(|existing| existing.report().venue_order_id == report.report().venue_order_id)
            {
                reports.push(report);
                ib_orders.push(data.order);
            }
        }

        Ok((skipped_in_window, terminal_ids))
    }

    fn startup_order_in_scope(&self, data: &OrderData) -> bool {
        if !data.order.account.is_empty() && data.order.account != self.ib_account {
            return false;
        }

        if let Some(security_type) = &data.contract.security_type {
            let security_type = security_type.to_string();

            if self
                .context
                .instrument_provider
                .is_filtered_sec_type(&security_type)
            {
                log::warn!(
                    "Skipping IB order {} (perm ID {}): security type {security_type} excluded by filter_sec_types",
                    data.order.order_id,
                    data.order.perm_id
                );
                return false;
            }
        }

        true
    }

    fn permanent_order_id_in_account(&self, data: &OrderData) -> Option<VenueOrderId> {
        (data.order.perm_id > 0 && data.order.account == self.ib_account)
            .then(|| ib_venue_order_id(data.order.order_id, data.order.perm_id))
    }

    fn order_report_identity(
        &self,
        data: &OrderData,
        mode: OrderReportMode<'_>,
        completed: bool,
    ) -> anyhow::Result<Option<(InstrumentId, Option<ClientOrderId>)>> {
        let e = match self.context.resolve_order_report_identity(data) {
            Ok(identity) => return Ok(Some(identity)),
            Err(e) => e,
        };

        let required = match mode {
            OrderReportMode::Bulk => false,
            OrderReportMode::Startup => !completed && open_order_may_be_working(data),
            OrderReportMode::Targeted(cmd) => {
                let reference = order_reference(&data.order.order_ref);
                let venue_order_id = ib_venue_order_id(data.order.order_id, data.order.perm_id);
                cmd.client_order_id.is_none_or(|id| {
                    reference.is_some_and(|reference| reference.names(id))
                        || names_order(id, None, venue_order_id)
                }) && cmd.venue_order_id.is_none_or(|id| id == venue_order_id)
            }
        };

        if required {
            return Err(e).with_context(|| {
                if completed {
                    format!(
                        "Failed to resolve completed IB order contract ID {} ({:?})",
                        data.contract.contract_id, data.contract.security_type
                    )
                } else {
                    format!(
                        "Failed to resolve IB order {} contract ID {} ({:?})",
                        data.order.order_id, data.contract.contract_id, data.contract.security_type
                    )
                }
            });
        }

        log::warn!(
            "Skipping IB order {} (perm ID {}): cannot resolve contract ID {} ({:?}): {e:#}",
            data.order.order_id,
            data.order.perm_id,
            data.contract.contract_id,
            data.contract.security_type
        );
        Ok(None)
    }

    pub(super) async fn generate_fill_reports(
        &self,
        mut cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let instrument_id = cmd.instrument_id.take();
        let ts_init = cmd.ts_init;
        let mut fills = self.generate_fill_evidence(cmd).await?.reports;

        // A fill whose instrument shares its contract with another loaded route takes the
        // instrument its order is reported under, which only the order lists name
        if fills.iter().any(|fill| {
            self.context
                .instrument_provider
                .routes(&fill.instrument_id)
                .len()
                > 1
        }) {
            let orders_cmd = GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init,
                open_only: false,
                instrument_id: None,
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Debug,
                correlation_id: None,
                causation_id: None,
            };

            match self.generate_order_status_reports(&orders_cmd).await {
                Ok(orders) => align_fill_instruments_to_orders(
                    &orders,
                    &mut fills,
                    &self.context.instrument_provider,
                ),
                Err(e) => log::warn!(
                    "Failed to read IB orders to name fills by their orders' instruments; fills of a contract loaded under several routed IDs keep the SMART-routed ID: {e:#}"
                ),
            }
        }

        if let Some(instrument_id) = instrument_id {
            fills.retain(|fill| fill.instrument_id == instrument_id);
        }
        Ok(fills)
    }

    /// Returns the fill reports with the evidence an entry price rebuild needs: the combo leg
    /// executions they drop and the executions the adapter could not parse.
    pub(super) async fn generate_fill_evidence(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<FillEvidence> {
        let evidence = self.read_fill_evidence(cmd).await?;
        Ok(self.context.identify_fills(evidence))
    }

    /// Returns [`Self::generate_fill_evidence`] of executions read already. A second read for
    /// missing commission reports covers the current day.
    pub(super) async fn generate_fill_evidence_of(
        &self,
        rows: Vec<Executions>,
        cmd: GenerateFillReports,
    ) -> FillEvidence {
        let deadline = tokio::time::Instant::now() + self.request_timeout;
        let filter = self.execution_filter(None);
        let evidence = self.fill_evidence_of(rows, &cmd, deadline, &filter).await;
        self.context.identify_fills(evidence)
    }

    /// Returns the execution IDs IB lists since `start`, or of the current day when `start` is
    /// `None`.
    pub(super) async fn read_execution_ids(
        &self,
        start: Option<UnixNanos>,
    ) -> anyhow::Result<AHashSet<String>> {
        let mut rows = self.read_execution_rows(start).await;

        if self.execution_filter(start).last_n_days > 0 {
            rows = rows.context(
                "TWS did not list the executions of earlier days, which a lookback needs; a start \
                 without a lookback reads the current day only",
            );
        }
        Ok(execution_ids(&rows?))
    }

    /// Returns the executions and commission reports IB lists since `start`, or of the current day
    /// when `start` is `None`.
    pub(super) async fn read_execution_rows(
        &self,
        start: Option<UnixNanos>,
    ) -> anyhow::Result<Vec<Executions>> {
        let filter = self.execution_filter(start);
        self.retry_snapshot("executions", || self.read_executions(&filter))
            .await
    }

    fn execution_filter(&self, start: Option<UnixNanos>) -> ExecutionFilter {
        InteractiveBrokersExecutionClient::execution_filter(
            self.ib_account,
            start,
            get_atomic_clock_realtime().get_time_ns(),
        )
    }

    async fn read_executions(&self, filter: &ExecutionFilter) -> anyhow::Result<Vec<Executions>> {
        let timeout_dur = self.request_timeout;
        let mut subscription =
            tokio::time::timeout(timeout_dur, self.client.executions(filter.clone()))
                .await
                .context("Timeout requesting executions")??;
        subscription
            .collect_to_end_within(timeout_dur)
            .await
            .map_err(|e| match e {
                ibapi::Error::Timeout => request_timeout_error("executions", timeout_dur),
                e => anyhow::Error::from(e).context("Failed to read executions"),
            })
    }

    async fn read_fill_evidence(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<FillEvidence<Unidentified<FillReport>>> {
        let filter = self.execution_filter(cmd.start);
        let deadline = tokio::time::Instant::now() + self.request_timeout;
        let rows = self.read_execution_rows(cmd.start).await?;
        Ok(self.fill_evidence_of(rows, &cmd, deadline, &filter).await)
    }

    async fn fill_evidence_of(
        &self,
        mut rows: Vec<Executions>,
        cmd: &GenerateFillReports,
        deadline: tokio::time::Instant,
        reread: &ExecutionFilter,
    ) -> FillEvidence<Unidentified<FillReport>> {
        let client = self.client.as_ref();
        let timeout_dur = self.request_timeout;
        let read = || self.read_executions(reread);
        load_execution_contracts(
            &self.context.instrument_provider,
            client,
            &rows,
            timeout_dur,
        )
        .await;
        reread_execution_commissions(&mut rows, deadline, read, |data| {
            self.context
                .resolve_historical_execution_instrument_id(data)
                .is_ok_and(|id| {
                    matches!(IbReportContext::command_excludes(cmd, data, id), Ok(false))
                })
        })
        .await;
        let ts_init = get_atomic_clock_realtime().get_time_ns();
        let mut collector = FillReportCollector::new(&self.context, cmd, ts_init);
        let listed = execution_ids(&rows);

        for exec_result in rows {
            collector.push(Ok(exec_result));
        }

        let mut evidence = collector.finish();
        evidence.execution_ids = listed;
        evidence
    }

    /// Inserts `report`, replacing an earlier report for the same account, instrument, and
    /// venue position, and returns whether a report was replaced.
    ///
    /// IB holds one position per account and contract but resends the whole set while the
    /// positions subscription is open (for example after a `2100` account-data notice), so a
    /// later report supersedes the earlier one instead of counting the quantity twice.
    pub(super) fn upsert_position_report(
        reports: &mut Vec<PositionStatusReport>,
        report: PositionStatusReport,
    ) -> bool {
        if let Some(existing) = reports.iter_mut().find(|existing| {
            existing.account_id == report.account_id
                && existing.instrument_id == report.instrument_id
                && existing.venue_position_id == report.venue_position_id
        }) {
            *existing = report;
            return true;
        }

        reports.push(report);
        false
    }

    pub(super) async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        self.retry_snapshot("positions", || async {
            self.read_position_status_reports(cmd).await
        })
        .await
    }

    async fn read_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let client = self.client.as_ref();

        let timeout_dur = self.request_timeout;
        let mut subscription = tokio::time::timeout(timeout_dur, client.positions())
            .await
            .context("Timeout requesting positions")??;
        let mut reports = Vec::new();
        let ts_init = get_atomic_clock_realtime().get_time_ns();
        let ib_account = self.ib_account;

        // Process positions until the End update; return empty list when none (reconciliation parity:
        // never return None/missing for "no positions").
        let read = async {
            while let Some(position_result) = subscription.next().await {
                match position_result {
                    Ok(SubscriptionItem::Data(PositionUpdate::Position(position))) => {
                        if position.account != ib_account {
                            continue;
                        }

                        // TWS's `CASH` rows are its virtual FX positions, which need not match the
                        // account's cash or executions. The currencies held are account balances
                        if position.contract.security_type == Some(SecurityType::ForexPair) {
                            continue;
                        }

                        // A position the provider cannot build has no instrument a strategy could
                        // hold, so it is omitted rather than failing the other positions. One whose
                        // lookup failed or timed out fails the report, as the engine would read its
                        // absence as flat. TWS can leave a details request unanswered for ever.
                        let resolved = tokio::time::timeout(
                            timeout_dur,
                            self.context
                                .instrument_provider
                                .get_position_instrument(client, &position.contract),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            Err(anyhow::Error::from(ibapi::Error::Timeout)
                                .context("Timeout requesting contract details"))
                        });
                        let instrument = match resolved {
                            Ok(Some(instrument)) => instrument,
                            Ok(None) | Err(_) if position.position == 0.0 => {
                                log::debug!(
                                    "Skipping flat IB position in unresolvable contract ID {} ({:?})",
                                    position.contract.contract_id,
                                    position.contract.security_type
                                );
                                continue;
                            }
                            Ok(None) => {
                                log::error!(
                                    "Omitting IB position of {} in contract ID {} ({:?} {} {}): no instrument can be built for it",
                                    position.position,
                                    position.contract.contract_id,
                                    position.contract.security_type,
                                    position.contract.symbol,
                                    position.contract.local_symbol
                                );
                                continue;
                            }
                            Err(e) if contract_is_unsupported(&e) => {
                                log::error!(
                                    "Omitting IB position of {} in contract ID {} ({:?} {} {}): {e:#}",
                                    position.position,
                                    position.contract.contract_id,
                                    position.contract.security_type,
                                    position.contract.symbol,
                                    position.contract.local_symbol
                                );
                                continue;
                            }
                            Err(e) => {
                                return Err(e.context(format!(
                                    "Failed to resolve the instrument of IB position of {} in contract ID {}",
                                    position.position, position.contract.contract_id
                                )));
                            }
                        };

                        let instrument = self.context.attribute_shared_position(
                            instrument,
                            &position.contract,
                            cmd.instrument_id,
                        );
                        let instrument_id = instrument.id();

                        // Filter by instrument_id if specified
                        if let Some(filter_id) = cmd.instrument_id
                            && instrument_id != filter_id
                        {
                            continue;
                        }

                        let position_side = if position.position == 0.0 {
                            PositionSide::Flat
                        } else if position.position > 0.0 {
                            PositionSide::Long
                        } else {
                            PositionSide::Short
                        };

                        let quantity =
                            Quantity::new(position.position.abs(), instrument.size_precision());

                        // Convert IB avg_cost to a Nautilus Price by removing the multiplier
                        let avg_px_open = IbReportContext::position_avg_px_open(
                            &instrument,
                            position.average_cost,
                        );

                        let report = PositionStatusReport::new(
                            self.context.account_id,
                            instrument_id,
                            position_side,
                            quantity,
                            ts_init, // ts_last
                            ts_init, // ts_init
                            None,    // report_id: auto-generated
                            None,    // venue_position_id
                            avg_px_open,
                        )
                        // IB's average cost includes commissions, so it is not comparable with the
                        // fill prices until `fill_position_avg_px_from_fills` replaces it
                        .with_avg_px_open_precision(instrument.price_precision())
                        .with_avg_px_open_reconciliation(AvgPxReconciliation::OpeningOnly);

                        if Self::upsert_position_report(&mut reports, report) {
                            log::debug!(
                                "Superseded duplicate IB position report for {instrument_id}"
                            );
                        }
                    }
                    Ok(SubscriptionItem::Data(PositionUpdate::End)) => return Ok(()),
                    Ok(SubscriptionItem::Notice(notice)) => {
                        log::warn!("IB notice on positions subscription: {notice}");
                    }
                    Ok(SubscriptionItem::Gap(gap)) => {
                        return Err(positions_read_error(ibapi::Error::Gap(gap)));
                    }
                    Err(e) => return Err(positions_read_error(e)),
                }
            }
            Err::<_, anyhow::Error>(positions_unended_error())
        };
        within_request_timeout(read, "positions", timeout_dur).await??;

        if reports.is_empty()
            && let Some(instrument_id) = cmd.instrument_id
            && self
                .context
                .instrument_provider
                .has_position_report_coverage(instrument_id)
        {
            let precision = self
                .context
                .instrument_provider
                .find(&instrument_id)
                .map_or(0, |instrument| instrument.size_precision());
            reports.push(PositionStatusReport::new(
                self.context.account_id,
                instrument_id,
                PositionSide::Flat,
                Quantity::zero(precision),
                ts_init,
                ts_init,
                None,
                None,
                None,
            ));
        }

        Ok(reports)
    }

    async fn retry_snapshot<T, F>(&self, request: &str, read: impl Fn() -> F) -> anyhow::Result<T>
    where
        F: std::future::Future<Output = anyhow::Result<T>>,
    {
        let deadline = tokio::time::Instant::now() + self.request_timeout;
        let mut result = read().await;

        for _ in 1..3 {
            let Err(e) = &result else {
                break;
            };
            let interrupted = e.downcast_ref::<ibapi::Error>();

            if !matches!(
                interrupted,
                Some(
                    ibapi::Error::Gap(_)
                        | ibapi::Error::UnexpectedEndOfStream
                        | ibapi::Error::ConnectionReset
                )
            ) || tokio::time::Instant::now() >= deadline
            {
                break;
            }

            if matches!(interrupted, Some(ibapi::Error::ConnectionReset))
                && !matches!(
                    tokio::time::timeout_at(deadline, self.client.wait_connected()).await,
                    Ok(Ok(()))
                )
            {
                break;
            }

            log::warn!("Retrying incomplete IB {request} snapshot: {e:#}");
            result = tokio::time::timeout_at(deadline, read())
                .await
                .map_err(|_| request_timeout_error(request, self.request_timeout))?;
        }
        result
    }
}

/// Brings `rows` up to date with `latest`, whose executions and commission reports replace those
/// of the same execution.
pub(super) fn merge_executions(rows: &mut Vec<Executions>, latest: Vec<Executions>) {
    let executions = execution_ids(&latest);
    let commissions: AHashSet<_> = latest
        .iter()
        .filter_map(|row| match row {
            Executions::CommissionAndFeesReport(report) => Some(report.execution_id.clone()),
            _ => None,
        })
        .collect();
    rows.retain(|row| match row {
        Executions::ExecutionData(data) => !executions.contains(&data.execution.execution_id),
        Executions::CommissionAndFeesReport(report) => !commissions.contains(&report.execution_id),
    });
    rows.extend(latest);
}

pub(super) fn execution_ids(rows: &[Executions]) -> AHashSet<String> {
    rows.iter()
        .filter_map(|row| match row {
            Executions::ExecutionData(data) => Some(data.execution.execution_id.clone()),
            _ => None,
        })
        .collect()
}

// Loads the contracts the executions of `rows` name that the provider does not hold, so their
// fills can be built
pub(super) async fn load_execution_contracts(
    provider: &InteractiveBrokersInstrumentProvider,
    client: &Client,
    rows: &[Executions],
    timeout: Duration,
) {
    provider
        .load_reported_contracts(
            client,
            rows.iter().filter_map(|row| match row {
                Executions::ExecutionData(data) => Some(&data.contract),
                Executions::CommissionAndFeesReport(_) => None,
            }),
            timeout,
        )
        .await;
}

// The executions of `rows` IB expects a commission report for and sent none
pub(super) fn unreported_executions(rows: &[Executions]) -> Vec<ExecutionData> {
    let (_, unpaired) = parse::fill_matcher().pair_executions(rows.iter().cloned());
    unpaired
        .executions
        .into_iter()
        .filter(parse::expects_commission_report)
        .collect()
}

// Leaves `executions` and their commission reports out of `rows`
pub(super) fn remove_executions(rows: &mut Vec<Executions>, executions: &[ExecutionData]) {
    let ids: AHashSet<_> = executions
        .iter()
        .map(|data| &data.execution.execution_id)
        .collect();
    rows.retain(|row| match row {
        Executions::ExecutionData(data) => !ids.contains(&data.execution.execution_id),
        Executions::CommissionAndFeesReport(fee) => !ids.contains(&fee.execution_id),
    });
}

const EXECUTION_COMMISSION_RETRY_DELAY: Duration = Duration::from_millis(100);

// Re-read once to fill fees that raced the first snapshot. Keep the original executions
// because the order and position snapshots may predate executions in the second reply.
pub(super) async fn reread_execution_commissions<F, E>(
    rows: &mut Vec<Executions>,
    deadline: tokio::time::Instant,
    read: impl FnOnce() -> F,
    in_scope: impl Fn(&ExecutionData) -> bool,
) where
    F: std::future::Future<Output = Result<Vec<Executions>, E>>,
{
    let (_, unpaired) = parse::fill_matcher().pair_executions(rows.iter().cloned());
    let missing: AHashSet<_> = unpaired
        .executions
        .iter()
        .chain(unpaired.fills.iter().flat_map(|fill| {
            std::iter::once(fill)
                .chain(&fill.legs)
                .filter(|part| part.commission.is_none())
                .map(|part| &part.execution)
        }))
        .filter(|data| parse::expects_commission_report(data) && in_scope(data))
        .map(|data| data.execution.execution_id.as_str())
        .collect();

    if missing.is_empty()
        || tokio::time::Instant::now() + EXECUTION_COMMISSION_RETRY_DELAY >= deadline
    {
        return;
    }

    let retry = async {
        tokio::time::sleep(EXECUTION_COMMISSION_RETRY_DELAY).await;
        read().await
    };

    if let Ok(Ok(reports)) = tokio::time::timeout_at(deadline, retry).await {
        rows.extend(reports.into_iter().filter(|row| {
            matches!(
                row,
                Executions::CommissionAndFeesReport(report)
                    if missing.contains(report.execution_id.as_str()) && !is_pending(report)
            )
        }));
    }
}

/// Pairs IB executions with their commission reports into fill reports.
///
/// It records each execution it cannot turn into a fill report, since the fills it returns are
/// then incomplete for that instrument, or for every instrument when the execution's instrument
/// is unknown.
pub(super) struct FillReportCollector<'a> {
    context: &'a IbReportContext,
    cmd: &'a GenerateFillReports,
    ts_init: UnixNanos,
    evidence: FillEvidence<Unidentified<FillReport>>,
    rows: Vec<Executions>,
    executions_unloaded: IndexMap<InstrumentId, usize>,
}

impl<'a> FillReportCollector<'a> {
    pub(super) fn new(
        context: &'a IbReportContext,
        cmd: &'a GenerateFillReports,
        ts_init: UnixNanos,
    ) -> Self {
        Self {
            context,
            cmd,
            ts_init,
            evidence: FillEvidence::default(),
            rows: Vec::new(),
            executions_unloaded: IndexMap::new(),
        }
    }

    pub(super) fn push(&mut self, item: Result<Executions, ibapi::Error>) {
        match item {
            Ok(row) => self.rows.push(row),
            Err(e) => {
                log::warn!("Error receiving execution data: {e}");
                self.evidence.missing_all = true;
            }
        }
    }

    /// Returns the fill evidence.
    ///
    /// A combo fill becomes the spread order's fill, at the combo's net price with zero
    /// commission as on the live path, and its leg fills go to the evidence's combo leg reports:
    /// they share the combo's order IDs, so they would fill the spread order at leg prices.
    pub(super) fn finish(mut self) -> FillEvidence<Unidentified<FillReport>> {
        let (fills, unpaired) =
            parse::fill_matcher().pair_executions(std::mem::take(&mut self.rows));

        for fill in fills {
            self.add_fill(fill);
        }

        // An execution without its report is most often a fill so recent that IB had not sent
        // the report, which then reaches only the live stream. Reporting it as a fill, with
        // zero commission, keeps reconciliation from inferring a fill for the order that the
        // live fill with the same trade ID would then repeat
        for execution in unpaired.executions {
            self.add_fill(Fill {
                execution,
                commission: None,
                legs: Vec::new(),
            });
        }

        for fill in unpaired.fills {
            self.add_fill(fill);
        }

        for report in &unpaired.pending {
            log::debug!(
                "Ignoring IB commissionReport for execution {} with the pending fee value",
                report.execution_id
            );
        }

        // A commission report without its execution means an execution never arrived
        if !unpaired.reports.is_empty() {
            self.evidence.missing_all = true;
        }

        for (instrument_id, count) in &self.executions_unloaded {
            log::warn!(
                "Skipping {count} IB execution(s) of {instrument_id}: instrument not loaded"
            );
        }

        self.evidence
    }

    fn add_fill(&mut self, fill: Fill) {
        if parse::is_combo_execution(&fill.execution) {
            self.add_combo_fill(&fill);
            return;
        }

        let Fill {
            execution,
            commission,
            ..
        } = fill;

        if parse::is_option_exercise_execution(&execution.execution) {
            self.evidence
                .exercise_venue_order_ids
                .insert(parse::ib_venue_order_id(
                    execution.execution.order_id,
                    execution.execution.perm_id,
                ));
        }

        if let Some(report) = self.fill_report(&execution, commission.as_ref()) {
            self.evidence.reports.push(report);
        }
    }

    fn add_combo_fill(&mut self, fill: &Fill) {
        let combo = &fill.execution;
        let account = Ustr::from(&combo.execution.account);
        let cached_order = self
            .context
            .combo_orders
            .get(&(account, combo.execution.perm_id));
        let contract = parse::combo_contract(fill);
        // A leg IB cannot name, such as an expired option, leaves only the fills of this
        // order's instruments incomplete
        let mut scope: Vec<InstrumentId> = contract
            .combo_legs
            .iter()
            .filter_map(|leg| {
                self.context
                    .instrument_provider
                    .get_instrument_id_by_contract_id(leg.contract_id)
            })
            .collect();
        let mut legs_complete = true;

        for leg in &fill.legs {
            if let Err(e) = self
                .context
                .resolve_historical_execution_instrument_id(&leg.execution)
            {
                IbReportContext::warn_historical_fill_report_parse_error(&leg.execution, &e);
                legs_complete = false;
                continue;
            }

            if let Some(report) = self.fill_report(&leg.execution, leg.commission.as_ref()) {
                self.evidence.combo_leg_reports.push(report);
            }
        }

        // The order the combo execution names knows its spread, which the legs that arrived may
        // not name
        let named_instrument_id = cached_order
            .map(|(_, instrument_id)| *instrument_id)
            .or_else(|| {
                order_reference(&combo.execution.order_ref)
                    .and_then(|reference| self.context.order_instruments.get(&reference))
                    .copied()
            });
        let resolved = named_instrument_id.map_or_else(
            || {
                self.context
                    .resolve_report_contract_instrument_id(&contract, ContractSource::Execution)
            },
            Ok,
        );
        let instrument_id = match resolved {
            Ok(instrument_id) => instrument_id,
            Err(e) => {
                IbReportContext::warn_historical_fill_report_parse_error(combo, &e);
                self.evidence.missing_instruments.extend(scope);
                return;
            }
        };

        if !legs_complete {
            scope.push(instrument_id);
            self.evidence.missing_instruments.extend(scope);
        }

        let report = IbReportContext::command_excludes(self.cmd, combo, instrument_id).and_then(
            |excluded| {
                if excluded {
                    return Ok(None);
                }
                self.context
                    .build_historical_fill_report(
                        combo,
                        instrument_id,
                        0.0,
                        combo.contract.currency.as_str(),
                        self.ts_init,
                    )
                    .map(Some)
            },
        );

        match report {
            Ok(Some(mut report)) => {
                if let Some((client_order_id, _)) = cached_order {
                    report.set_reference(Some((*client_order_id).into()));
                }
                self.evidence.reports.push(report);
            }
            Ok(None) => {}
            Err(e) => {
                IbReportContext::warn_historical_fill_report_parse_error(combo, &e);
                self.evidence.missing_instruments.insert(instrument_id);
            }
        }
    }

    // A missing commission is zero, and when IB sends a report for the execution, its unknown
    // commission leaves the fills of its instrument incomplete
    fn fill_report(
        &mut self,
        exec_data: &ExecutionData,
        commission: Option<&CommissionAndFeesReport>,
    ) -> Option<Unidentified<FillReport>> {
        let instrument_id = match self
            .context
            .resolve_historical_execution_instrument_id(exec_data)
        {
            Ok(instrument_id) => instrument_id,
            Err(e) => {
                IbReportContext::warn_historical_fill_report_parse_error(exec_data, &e);
                self.evidence.missing_all = true;
                return None;
            }
        };

        match IbReportContext::command_excludes(self.cmd, exec_data, instrument_id) {
            Ok(false) => {}
            Ok(true) => return None,
            Err(e) => {
                IbReportContext::warn_historical_fill_report_parse_error(exec_data, &e);
                self.evidence.missing_instruments.insert(instrument_id);
                return None;
            }
        }

        // Reconciliation skips reports of instruments the cache does not hold, so an execution
        // of an instrument the node never loaded is counted for one warning per instrument
        if self
            .context
            .instrument_provider
            .find(&instrument_id)
            .is_none()
        {
            *self.executions_unloaded.entry(instrument_id).or_default() += 1;
            self.evidence.missing_instruments.insert(instrument_id);
            return None;
        }

        let (commission, commission_currency) = match commission {
            Some(report) => (report.commission_and_fees, report.currency.as_str()),
            None => {
                if parse::expects_commission_report(exec_data) {
                    log::warn!(
                        "IB has not sent the commission report for execution {} of {instrument_id}; reporting it with zero commission",
                        exec_data.execution.execution_id
                    );
                    self.evidence.missing_instruments.insert(instrument_id);

                    // Startup asks for proof that the order behind a missing commission is
                    // terminal, and an expired option has no order to prove it with
                    if !parse::is_expired_option_settlement(exec_data) {
                        self.evidence
                            .missing_commission_orders
                            .insert(ib_venue_order_id(
                                exec_data.execution.order_id,
                                exec_data.execution.perm_id,
                            ));
                    }
                }
                (0.0, exec_data.contract.currency.as_str())
            }
        };

        match self.context.build_historical_fill_report(
            exec_data,
            instrument_id,
            commission,
            commission_currency,
            self.ts_init,
        ) {
            Ok(report) => Some(report),
            Err(e) => {
                IbReportContext::warn_historical_fill_report_parse_error(exec_data, &e);
                self.evidence.missing_instruments.insert(instrument_id);
                None
            }
        }
    }
}

fn open_order_may_be_working(data: &OrderData) -> bool {
    // Inactive can also be a locate hold. Only a definitive terminal status rules out exposure.
    !matches!(
        data.order_state.status,
        OrderStatusKind::Cancelled | OrderStatusKind::Filled
    )
}

// TWS answering with a request error (codes below 1100 and from 10000), such as 200 for no
// security definition, or an answer the adapter cannot build an instrument from, settles that
// the contract is unsupported. A transport failure, timeout, or system or farm notice (codes in
// [1100, 10000)) leaves it unknown.
fn contract_is_unsupported(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<ibapi::Error>() {
        None => true,
        Some(ibapi::Error::Notice(notice)) => !(1100..10_000).contains(&notice.code),
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use nautilus_common::messages::{DataEvent, execution::GenerateOrderStatusReportBuilder};
    use nautilus_model::{
        data::Data,
        enums::ContingencyType,
        instruments::stubs::{audusd_sim, equity_aapl},
        types::Money,
    };
    use rstest::rstest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::{
        config::InteractiveBrokersInstrumentProviderConfig,
        execution::parse::parse_execution_time,
        stubs::{
            IbExchange, accept_fake_tws, error_frame, frame_message_id, proto_bytes_field,
            proto_double_field, proto_frame, proto_varint_field, proto_varint_value,
            serve_ib_exchanges, serve_unanswering_venue,
        },
    };

    #[rstest]
    #[case::no_security_definition(Some(200), None, true)]
    #[case::order_range_notice(Some(10_089), None, true)]
    #[case::connectivity_lost(Some(1100), None, false)]
    #[case::farm_broken(Some(2158), None, false)]
    #[case::timeout(None, Some(ibapi::Error::Timeout), false)]
    #[case::connection_reset(None, Some(ibapi::Error::ConnectionReset), false)]
    #[case::lagged(None, Some(ibapi::Error::Gap(ibapi::subscriptions::Gap::Lagged { skipped: 3 })), false)]
    #[case::not_buildable(None, None, true)]
    fn test_contract_is_unsupported(
        #[case] notice_code: Option<i32>,
        #[case] transport: Option<ibapi::Error>,
        #[case] expected: bool,
    ) {
        let error = match (notice_code, transport) {
            (Some(code), _) => anyhow::Error::from(ibapi::Error::Notice(ibapi::notices::Notice {
                request_id: Some(9),
                code,
                message: String::from("notice"),
                error_time: None,
                advanced_order_reject_json: None,
            })),
            (None, Some(error)) => anyhow::Error::from(error),
            (None, None) => anyhow::anyhow!("Failed to parse contract details"),
        }
        .context("Failed to fetch contract details from IB");

        assert_eq!(contract_is_unsupported(&error), expected);
    }

    // 34 EUR.USD executions of one run on a node that never loaded EUR.USD
    #[rstest]
    #[case::unfiltered(None, Some(3))]
    #[case::filtered_out(Some("AAPL.NASDAQ"), None)]
    fn test_fill_report_collector_counts_executions_of_unloaded_instrument(
        #[case] instrument_filter: Option<&str>,
        #[case] expected_count: Option<usize>,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider
            .insert_test_contract_lookup(12_087_792, Some(InstrumentId::from("EUR/USD.IDEALPRO")));
        let context = IbReportContext::new(
            Arc::new(provider),
            AccountId::from("IB-DU123"),
            AHashMap::new(),
            AHashSet::new(),
        );
        let cmd = GenerateFillReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .instrument_id(instrument_filter.map(InstrumentId::from))
            .build()
            .unwrap();
        let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());
        let execution = |execution_id: &str| ExecutionData {
            contract: Contract {
                contract_id: 12_087_792,
                symbol: ibapi::contracts::Symbol::from("EUR"),
                security_type: Some(ibapi::contracts::SecurityType::ForexPair),
                exchange: ibapi::contracts::Exchange::from("IDEALPRO"),
                currency: ibapi::contracts::Currency::from("USD"),
                local_symbol: String::from("EUR.USD"),
                ..Default::default()
            },
            execution: ibapi::orders::Execution {
                execution_id: execution_id.to_string(),
                shares: 20_000.0,
                price: 1.1525,
                ..Default::default()
            },
            ..Default::default()
        };

        for execution_id in ["exec-eur-1", "exec-eur-2", "exec-eur-3"] {
            let commission = CommissionAndFeesReport {
                execution_id: execution_id.to_string(),
                commission_and_fees: 2.0,
                currency: String::from("USD"),
                ..Default::default()
            };
            let report = collector.fill_report(&execution(execution_id), Some(&commission));
            assert!(report.is_none());
        }

        let instrument_id = InstrumentId::from("EUR/USD.IDEALPRO");
        assert_eq!(
            collector.executions_unloaded.get(&instrument_id).copied(),
            expected_count
        );
        assert_eq!(
            collector.executions_unloaded.len(),
            usize::from(expected_count.is_some())
        );
        assert_eq!(
            collector
                .evidence
                .missing_instruments
                .contains(&instrument_id),
            expected_count.is_some()
        );
        assert!(!collector.evidence.missing_all);
    }

    // An execution the command filters out must not leave its instrument incomplete when its
    // commission report has not arrived
    #[rstest]
    #[case::unfiltered(None, None, true)]
    #[case::other_instrument(Some("MSFT.NASDAQ"), None, false)]
    #[case::other_order(None, Some("999"), false)]
    fn test_fill_report_filters_before_pending_commission(
        #[case] instrument_filter: Option<&str>,
        #[case] venue_order_filter: Option<&str>,
        #[case] expect_report: bool,
    ) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let instrument_id = equity_aapl().id;
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        let context = IbReportContext::new(
            Arc::new(provider),
            AccountId::from("IB-DU123"),
            AHashMap::new(),
            AHashSet::new(),
        );
        let cmd = GenerateFillReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .instrument_id(instrument_filter.map(InstrumentId::from))
            .venue_order_id(venue_order_filter.map(VenueOrderId::from))
            .build()
            .unwrap();
        let mut collector = FillReportCollector::new(&context, &cmd, UnixNanos::default());
        let execution = ExecutionData {
            contract: Contract {
                contract_id: 265_598,
                symbol: ibapi::contracts::Symbol::from("AAPL"),
                security_type: Some(ibapi::contracts::SecurityType::Stock),
                exchange: ibapi::contracts::Exchange::from("NASDAQ"),
                currency: ibapi::contracts::Currency::from("USD"),
                local_symbol: String::from("AAPL"),
                ..Default::default()
            },
            execution: ibapi::orders::Execution {
                execution_id: String::from("exec-aapl-1"),
                order_id: 7,
                time: String::from("20260924 12:02:04 UTC"),
                side: ibapi::orders::ExecutionSide::Bought,
                shares: 1.0,
                price: 230.5,
                ..Default::default()
            },
            ..Default::default()
        };

        let report = collector.fill_report(&execution, None);

        assert_eq!(report.is_some(), expect_report);
        if let Some(report) = report {
            let report = report.report();
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.venue_order_id, VenueOrderId::from("7"));
            assert_eq!(report.trade_id, TradeId::from("exec-aapl-1"));
            assert_eq!(report.last_qty, Quantity::from(1));
            assert_eq!(report.commission, Money::from("0 USD"));
        }
        assert_eq!(
            collector
                .evidence
                .missing_instruments
                .contains(&instrument_id),
            expect_report
        );
        assert!(collector.executions_unloaded.is_empty());
        assert!(!collector.evidence.missing_all);
    }

    #[rstest]
    #[case::before_bound("20260924 12:02:05 UTC", false)]
    #[case::at_bound("20260924 12:02:04 UTC", false)]
    #[case::after_bound("20260924 12:02:03 UTC", true)]
    fn test_fill_report_end_filter_accepts_dashed_utc_time(
        #[case] end: &str,
        #[case] excluded: bool,
    ) {
        let instrument_id = equity_aapl().id;
        let cmd = GenerateFillReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .end(Some(parse_execution_time(end).unwrap()))
            .build()
            .unwrap();
        let execution = ExecutionData {
            execution: ibapi::orders::Execution {
                time: String::from("20260924-12:02:04Z"),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            IbReportContext::command_excludes(&cmd, &execution, instrument_id).unwrap(),
            excluded
        );
    }

    #[rstest]
    #[case::unbounded(None, None, false, true, false, true)]
    #[case::before_start(Some("20260924 12:02:05 UTC"), None, false, false, false, true)]
    #[case::after_end(None, Some("20260924 12:02:03 UTC"), false, false, false, true)]
    #[case::at_start(Some("20260924 12:02:04 UTC"), None, false, true, false, true)]
    #[case::at_end(None, Some("20260924 12:02:04 UTC"), false, true, false, true)]
    #[case::open_only(Some("20260924 12:02:05 UTC"), None, true, false, false, true)]
    #[case::open_only_terminal(Some("20260924 12:02:05 UTC"), None, true, false, true, true)]
    // Without fetch_all_open_orders the client lists only its own open orders
    #[case::own_open_orders(Some("20260924 12:02:05 UTC"), None, true, false, false, false)]
    #[tokio::test]
    async fn test_order_status_reports_filter_completed_orders(
        #[case] start: Option<&str>,
        #[case] end: Option<&str>,
        #[case] open_only: bool,
        #[case] includes_entry: bool,
        #[case] terminal_report: bool,
        #[case] fetch_all_open_orders: bool,
    ) {
        let mut exchanges = report_exchanges();

        // reqOpenOrders instead of reqAllOpenOrders, both proto-framed
        if !fetch_all_open_orders {
            exchanges[1].request = 205;
        }

        // Simulate a stale terminal response in the open-order stream
        if terminal_report {
            replace_frame_bytes(&mut exchanges[1].responses[0], b"Submitted", b"Cancelled");
        }

        exchanges.truncate(if open_only { 2 } else { 3 });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_ib_exchanges(listener, exchanges, done_rx));

        let config = InteractiveBrokersInstrumentProviderConfig::default();
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let provider = Arc::new(provider);
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        let command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .open_only(open_only)
            .start(start.map(|value| parse_execution_time(value).unwrap()))
            .end(end.map(|value| parse_execution_time(value).unwrap()))
            .build()
            .unwrap();

        let reports = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let context = IbReportContext::new(
                provider,
                AccountId::from("IB-DU123"),
                AHashMap::new(),
                AHashSet::new(),
            );

            let report_client = IbReportClient::new(
                Arc::clone(&client),
                context,
                Ustr::from("DU123"),
                Duration::from_secs(2),
                fetch_all_open_orders,
            );
            let reports = report_client
                .generate_order_status_reports(&command)
                .await
                .unwrap();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            reports
        })
        .await
        .unwrap();

        let venue_order_ids = reports
            .iter()
            .map(|report| report.venue_order_id)
            .collect::<Vec<_>>();
        let mut expected_ids = vec![VenueOrderId::from("PERM-11"), VenueOrderId::from("PERM-12")];
        if includes_entry {
            expected_ids.push(VenueOrderId::from("PERM-10"));
        }

        assert_eq!(venue_order_ids, expected_ids);

        for (report, client_id, sibling) in [
            (&reports[0], "O-STOP", "O-TAKE"),
            (&reports[1], "O-TAKE", "O-STOP"),
        ] {
            assert_eq!(report.client_order_id, Some(ClientOrderId::from(client_id)));
            assert_eq!(
                report.parent_order_id,
                (!open_only).then(|| ClientOrderId::from("O-ENTRY"))
            );
            assert_eq!(report.contingency_type, Some(ContingencyType::Ouo));
            assert_eq!(
                report.linked_order_ids,
                Some(vec![ClientOrderId::from(sibling)])
            );

            let expected_status = if terminal_report && client_id == "O-STOP" {
                OrderStatus::Canceled
            } else {
                OrderStatus::Accepted
            };

            assert_eq!(report.order_status, expected_status);
            assert_eq!(report.quantity, Quantity::from(1));
            assert_eq!(report.filled_qty, Quantity::from(0));
            assert_eq!(report.ts_last, report.ts_init);
        }

        if includes_entry {
            assert_eq!(reports[2].order_status, OrderStatus::Filled);
            assert_eq!(
                reports[2].ts_last,
                parse_execution_time("20260924 12:02:04 UTC").unwrap()
            );
        }
    }

    #[rstest]
    #[case::foreign_account(CompletedOrderCase::ForeignAccount, &[])]
    #[case::instrument_mismatch(CompletedOrderCase::InstrumentMismatch, &[])]
    #[case::duplicate_venue_id(CompletedOrderCase::DuplicateVenueId, &["PERM-10"])]
    #[case::zero_quantity(CompletedOrderCase::ZeroQuantity, &[])]
    #[case::unresolved_contract(CompletedOrderCase::UnresolvedContract, &[])]
    #[tokio::test]
    async fn test_completed_order_reports_filtering(
        #[case] case: CompletedOrderCase,
        #[case] expected_ids: &[&str],
    ) {
        let mut exchanges = report_exchanges();
        exchanges.remove(1);
        let completed = &mut exchanges[1].responses[0];
        let mut command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(7))
            .open_only(false)
            .build()
            .unwrap();

        match case {
            CompletedOrderCase::ForeignAccount => {
                replace_frame_bytes(completed, b"DU123", b"DU999");
            }
            CompletedOrderCase::InstrumentMismatch => {
                command.instrument_id = Some(InstrumentId::from("MSFT.XNAS"));
            }
            CompletedOrderCase::DuplicateVenueId => {}
            CompletedOrderCase::ZeroQuantity => {
                replace_frame_bytes(completed, b"\x9a\x07\x01\x31", b"\x9a\x07\x01\x30");
            }
            // A BAG order on a spread the provider never loaded
            CompletedOrderCase::UnresolvedContract => {
                replace_frame_bytes(completed, b"STK", b"BAG");
            }
        }

        exchanges.push(IbExchange {
            request_body: None,
            request: exchanges[1].request,
            responses: exchanges[1].responses.clone(),
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_ib_exchanges(listener, exchanges, done_rx));
        let config = InteractiveBrokersInstrumentProviderConfig::default();
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        let instrument = equity_aapl();
        let instrument_id = instrument.id;
        if !matches!(case, CompletedOrderCase::UnresolvedContract) {
            provider.insert_test_instrument(instrument.into(), 265_598, 1);
        }
        let context = IbReportContext::new(
            Arc::new(provider),
            AccountId::from("IB-DU123"),
            AHashMap::new(),
            AHashSet::new(),
        );

        let (reports_first, orders_first, reports_second, orders_second) =
            tokio::time::timeout(Duration::from_secs(10), async {
                let client = Client::connect(&address.to_string(), 7).await.unwrap();
                let client = Arc::new(client);

                let report_client = IbReportClient::new(
                    Arc::clone(&client),
                    context,
                    Ustr::from("DU123"),
                    Duration::from_secs(2),
                    true,
                );
                let mut reports = Vec::new();
                let mut orders = Vec::new();
                report_client
                    .collect_completed_orders(
                        &command,
                        OrderReportMode::Bulk,
                        &mut reports,
                        &mut orders,
                        command.ts_init,
                    )
                    .await
                    .unwrap();
                let reports_first = reports.clone();
                let orders_first = orders.clone();
                report_client
                    .collect_completed_orders(
                        &command,
                        OrderReportMode::Bulk,
                        &mut reports,
                        &mut orders,
                        command.ts_init,
                    )
                    .await
                    .unwrap();
                client.disconnect().await;
                done_tx.send(()).unwrap();
                server.await.unwrap();
                (reports_first, orders_first, reports, orders)
            })
            .await
            .unwrap();

        let identify = |reports| {
            OrderReferences::default()
                .identify(None, reports, Vec::new())
                .0
        };
        let reports_first = identify(reports_first);
        let reports_second = identify(reports_second);
        let venue_ids = reports_first
            .iter()
            .map(|report| report.venue_order_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(venue_ids, expected_ids);
        assert_eq!(orders_first.len(), expected_ids.len());
        assert_eq!(reports_second, reports_first);
        assert_eq!(orders_second, orders_first);

        if let Some(report) = reports_first.first() {
            assert_eq!(report.account_id, AccountId::from("IB-DU123"));
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.client_order_id, Some(ClientOrderId::from("O-ENTRY")));
            assert_eq!(report.order_status, OrderStatus::Filled);
            assert_eq!(report.quantity, Quantity::from(1));
            assert_eq!(report.filled_qty, Quantity::from(1));
            assert_eq!(report.ts_init, command.ts_init);
            assert_eq!(
                report.ts_last,
                parse_execution_time("20260924 12:02:04 UTC").unwrap()
            );
        }
    }

    // A reply without its end marker may be missing orders, so it fails the read rather than
    // reporting the orders that arrived
    #[rstest]
    #[tokio::test]
    async fn test_completed_order_reports_fail_without_end_marker() {
        let mut exchanges = report_exchanges();
        exchanges.remove(1);
        exchanges[1].responses.truncate(1);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_report_exchanges(listener, exchanges, done_rx));
        let config = InteractiveBrokersInstrumentProviderConfig::default();
        let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        let context = IbReportContext::new(
            Arc::new(provider),
            AccountId::from("IB-DU123"),
            AHashMap::new(),
            AHashSet::new(),
        );
        let command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(7))
            .open_only(false)
            .build()
            .unwrap();

        let (result, reports, orders) = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let report_client = IbReportClient::new(
                Arc::clone(&client),
                context,
                Ustr::from("DU123"),
                Duration::from_millis(200),
                true,
            );
            let mut reports = Vec::new();
            let mut orders = Vec::new();
            let result = report_client
                .collect_completed_orders(
                    &command,
                    OrderReportMode::Bulk,
                    &mut reports,
                    &mut orders,
                    command.ts_init,
                )
                .await;
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            (result, reports, orders)
        })
        .await
        .unwrap();

        let error = result.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<ibapi::Error>(),
                Some(ibapi::Error::Timeout)
            ),
            "unexpected error: {error:#}"
        );
        assert!(reports.is_empty());
        assert!(orders.is_empty());
    }

    // IB reports a stock order routed by SMART, open or completed, on SMART with no primary
    // exchange. With no loaded instrument holding its contract ID, the reports look its listing
    // up by contract ID once, and a contract ID IB refuses is asked once and skipped.
    #[rstest]
    #[case::listed(Some("NASDAQ"), &["PERM-11", "PERM-12", "PERM-10"])]
    #[case::refused(None, &[])]
    #[tokio::test]
    async fn test_order_status_reports_look_up_listing_of_smart_stock(
        #[case] primary_exchange: Option<&'static str>,
        #[case] expected_ids: &[&str],
    ) {
        let exchanges = report_exchanges();
        let open_orders = exchanges[1]
            .responses
            .iter()
            .map(|frame| strip_primary_exchange(frame))
            .collect();
        let completed_orders = exchanges[2]
            .responses
            .iter()
            .map(|frame| strip_primary_exchange(frame))
            .collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(serve_listing_venue(
            listener,
            ListingReplies {
                open_orders,
                completed_orders,
                primary_exchange,
                ..Default::default()
            },
            done_rx,
        ));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let (data_sender, mut data_receiver) = tokio::sync::mpsc::unbounded_channel();
        provider.set_reported_instrument_sender(data_sender.into());
        let command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .open_only(false)
            .build()
            .unwrap();

        let (first, second, details_requests) =
            tokio::time::timeout(Duration::from_secs(10), async {
                let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
                let report_client = IbReportClient::new(
                    Arc::clone(&client),
                    IbReportContext::new(
                        provider,
                        AccountId::from("IB-DU123"),
                        AHashMap::new(),
                        AHashSet::new(),
                    ),
                    Ustr::from("DU123"),
                    Duration::from_secs(2),
                    true,
                );
                let first = report_client
                    .generate_order_evidence(&command, OrderReportMode::Bulk)
                    .await
                    .unwrap();
                let second = report_client
                    .generate_order_status_reports(&command)
                    .await
                    .unwrap();
                client.disconnect().await;
                done_tx.send(()).unwrap();
                (first, second, server.await.unwrap())
            })
            .await
            .unwrap();

        let observed = |reports: &[OrderStatusReport]| -> Vec<_> {
            reports
                .iter()
                .map(|report| {
                    (
                        report.venue_order_id.as_str().to_string(),
                        report.instrument_id,
                    )
                })
                .collect()
        };
        let expected: Vec<_> = expected_ids
            .iter()
            .map(|id| (id.to_string(), InstrumentId::from("AAPL.XNAS")))
            .collect();
        let mut published = Vec::new();

        while let Ok(event) = data_receiver.try_recv() {
            if let DataEvent::Data(Data::Instrument(instrument)) = event {
                published.push(instrument.id());
            }
        }
        let expected_published = if expected_ids.is_empty() {
            vec![]
        } else {
            vec![InstrumentId::from("AAPL.XNAS")]
        };
        assert_eq!(observed(&first.reports), expected);
        assert_eq!(first.orders_skipped_in_window, primary_exchange.is_none());
        assert_eq!(observed(&second), expected);
        assert_eq!(details_requests, 1);
        assert_eq!(published, expected_published);
    }

    // An execution of a stock routed by SMART, such as the stock side of an option exercise,
    // names SMART and no primary exchange. The node never loaded the stock, so its instrument is
    // loaded by contract ID under its listing and the fill reported; with no commission report
    // yet, only that instrument's fills are incomplete.
    #[rstest]
    #[tokio::test]
    async fn test_fill_evidence_looks_up_listing_of_smart_stock_execution() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(serve_listing_venue(
            listener,
            ListingReplies {
                primary_exchange: Some("NASDAQ"),
                ..Default::default()
            },
            done_rx,
        ));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let command = GenerateFillReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .build()
            .unwrap();

        let (evidence, details_requests) = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let report_client = IbReportClient::new(
                Arc::clone(&client),
                IbReportContext::new(
                    provider,
                    AccountId::from("IB-DU123"),
                    AHashMap::new(),
                    AHashSet::new(),
                ),
                Ustr::from("DU123"),
                Duration::from_secs(2),
                true,
            );
            let evidence = report_client.generate_fill_evidence(command).await.unwrap();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            (evidence, server.await.unwrap())
        })
        .await
        .unwrap();

        let reports: Vec<_> = evidence
            .reports
            .iter()
            .map(|report| (report.instrument_id, report.last_qty, report.last_px))
            .collect();
        assert_eq!(
            reports,
            vec![(
                InstrumentId::from("AAPL.XNAS"),
                Quantity::from(1),
                Price::from("150.25")
            )]
        );
        assert!(!evidence.missing_all);
        assert_eq!(
            evidence
                .missing_instruments
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![InstrumentId::from("AAPL.XNAS")]
        );
        assert_eq!(details_requests, 1);
    }

    // The `CASH` row IB reports for a currency traded on IDEALPRO is no position, so its
    // contract is not looked up either
    #[rstest]
    #[tokio::test]
    async fn test_position_reports_skip_forex_rows() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let mut eur_usd = Vec::new();
        proto_varint_field(&mut eur_usd, 1, 12_087_792);
        proto_bytes_field(&mut eur_usd, 2, b"EUR");
        proto_bytes_field(&mut eur_usd, 3, b"CASH");
        proto_bytes_field(&mut eur_usd, 8, b"IDEALPRO");
        proto_bytes_field(&mut eur_usd, 10, b"USD");
        proto_bytes_field(&mut eur_usd, 11, b"EUR.USD");

        let server = tokio::spawn(serve_listing_venue(
            listener,
            ListingReplies {
                primary_exchange: Some("NASDAQ"),
                positions: vec![eur_usd, smart_stock_contract()],
                ..Default::default()
            },
            done_rx,
        ));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        // Without the skip the row resolves to this pair and is reported
        provider.insert_test_instrument(audusd_sim().into(), 12_087_792, 1);
        let command = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .build()
            .unwrap();

        let (reports, details_requests) = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let report_client = IbReportClient::new(
                Arc::clone(&client),
                IbReportContext::new(
                    provider,
                    AccountId::from("IB-DU123"),
                    AHashMap::new(),
                    AHashSet::new(),
                ),
                Ustr::from("DU123"),
                Duration::from_secs(2),
                true,
            );
            let reports = report_client
                .generate_position_status_reports(&command)
                .await
                .unwrap();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            (reports, server.await.unwrap())
        })
        .await
        .unwrap();

        let observed: Vec<InstrumentId> =
            reports.iter().map(|report| report.instrument_id).collect();
        assert_eq!(observed, vec![InstrumentId::from("AAPL.XNAS")]);
        assert_eq!(details_requests, 1);
    }

    // A stock position on SMART without a primary exchange loads its instrument from the
    // contract details, which name the listing
    #[rstest]
    #[tokio::test]
    async fn test_position_reports_load_listing_of_smart_stock() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(serve_listing_venue(
            listener,
            ListingReplies {
                primary_exchange: Some("NASDAQ"),
                positions: vec![smart_stock_contract()],
                ..Default::default()
            },
            done_rx,
        ));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let command = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .build()
            .unwrap();

        let reports = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let report_client = IbReportClient::new(
                Arc::clone(&client),
                IbReportContext::new(
                    provider,
                    AccountId::from("IB-DU123"),
                    AHashMap::new(),
                    AHashSet::new(),
                ),
                Ustr::from("DU123"),
                Duration::from_secs(2),
                true,
            );
            let reports = report_client
                .generate_position_status_reports(&command)
                .await
                .unwrap();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            reports
        })
        .await
        .unwrap();

        let observed: Vec<_> = reports
            .iter()
            .map(|report| (report.instrument_id, report.position_side, report.quantity))
            .collect();
        assert_eq!(
            observed,
            vec![(
                InstrumentId::from("AAPL.XNAS"),
                PositionSide::Long,
                Quantity::from(100)
            )]
        );
    }

    #[derive(Default)]
    struct ListingReplies {
        open_orders: Vec<Vec<u8>>,
        completed_orders: Vec<Vec<u8>>,
        positions: Vec<Vec<u8>>,
        // The primary exchange the contract details name, or a refusal when `None`
        primary_exchange: Option<&'static str>,
    }

    // AAPL as IB reports a stock order routed by SMART: on SMART with no primary exchange
    fn smart_stock_contract() -> Vec<u8> {
        let mut contract = Vec::new();
        proto_varint_field(&mut contract, 1, 265_598);
        proto_bytes_field(&mut contract, 2, b"AAPL");
        proto_bytes_field(&mut contract, 3, b"STK");
        proto_bytes_field(&mut contract, 8, b"SMART");
        proto_bytes_field(&mut contract, 10, b"USD");
        proto_bytes_field(&mut contract, 11, b"AAPL");
        contract
    }

    // Leaves a frame without the primary exchange, such as an end marker, as it is
    fn strip_primary_exchange(frame: &[u8]) -> Vec<u8> {
        let field = b"J\x06NASDAQ";
        let Some(offset) = frame.windows(field.len()).position(|bytes| bytes == field) else {
            return frame.to_vec();
        };
        let mut stripped = [&frame[..offset], &frame[offset + field.len()..]].concat();
        let length = u32::from_be_bytes(stripped[..4].try_into().unwrap()) - field.len() as u32;
        stripped[..4].copy_from_slice(&length.to_be_bytes());
        // The contract opens with its contract ID 265598, after its length
        let contract = stripped
            .windows(4)
            .position(|bytes| bytes == b"\x08\xfe\x9a\x10")
            .unwrap();
        stripped[contract - 1] -= field.len() as u8;
        stripped
    }

    // Answers open and completed orders, executions with one AAPL execution on SMART,
    // positions, and AAPL contract details, and returns how many contract details requests it
    // answered
    async fn serve_listing_venue(
        listener: tokio::net::TcpListener,
        replies: ListingReplies,
        done: tokio::sync::oneshot::Receiver<()>,
    ) -> usize {
        let mut socket = accept_fake_tws(&listener).await;
        let mut details_requests = 0;
        let mut done = done;

        loop {
            let frame = tokio::select! {
                _ = &mut done => return details_requests,
                frame = crate::stubs::read_ib_frame(&mut socket) => frame,
            };
            let Some(frame) = frame else {
                let _ = done.await;
                return details_requests;
            };
            let responses = match frame_message_id(&frame) {
                216 => replies.open_orders.clone(),
                299 => replies.completed_orders.clone(),
                207 => {
                    let request_id = proto_varint_value(&frame[5..]) as u64;
                    let mut execution = Vec::new();
                    proto_varint_field(&mut execution, 1, 1);
                    proto_bytes_field(&mut execution, 2, b"0000e1a7.0001.01");
                    proto_bytes_field(&mut execution, 3, b"20260924 12:02:04 UTC");
                    proto_bytes_field(&mut execution, 4, b"DU123");
                    proto_bytes_field(&mut execution, 5, b"SMART");
                    proto_bytes_field(&mut execution, 6, b"BOT");
                    proto_bytes_field(&mut execution, 7, b"1");
                    proto_double_field(&mut execution, 8, 150.25);
                    proto_varint_field(&mut execution, 9, 10);
                    proto_varint_field(&mut execution, 10, 7);
                    let mut data = Vec::new();
                    proto_varint_field(&mut data, 1, request_id);
                    proto_bytes_field(&mut data, 2, &smart_stock_contract());
                    proto_bytes_field(&mut data, 3, &execution);
                    let mut end = Vec::new();
                    proto_varint_field(&mut end, 1, request_id);
                    vec![proto_frame(211, &data), proto_frame(255, &end)]
                }
                261 => {
                    let mut responses = Vec::new();
                    for contract in &replies.positions {
                        let mut position = Vec::new();
                        proto_bytes_field(&mut position, 1, b"DU123");
                        proto_bytes_field(&mut position, 2, contract);
                        proto_bytes_field(&mut position, 3, b"100");
                        proto_double_field(&mut position, 4, 150.0);
                        responses.push(proto_frame(261, &position));
                    }
                    responses.push(proto_frame(262, &[]));
                    responses
                }
                209 => {
                    details_requests += 1;
                    let request_id = proto_varint_value(&frame[5..]);

                    match replies.primary_exchange {
                        Some(primary_exchange) => {
                            let mut contract = smart_stock_contract();
                            proto_bytes_field(&mut contract, 9, primary_exchange.as_bytes());
                            proto_bytes_field(&mut contract, 12, b"NMS");
                            let mut details = Vec::new();
                            proto_bytes_field(&mut details, 1, b"NMS");
                            proto_bytes_field(&mut details, 2, b"0.01");
                            proto_bytes_field(&mut details, 3, b"LMT,MKT");
                            proto_bytes_field(&mut details, 4, b"SMART,NASDAQ");
                            proto_varint_field(&mut details, 5, 1);
                            proto_bytes_field(&mut details, 7, b"APPLE INC");
                            proto_bytes_field(&mut details, 12, b"US/Eastern");
                            proto_bytes_field(&mut details, 24, b"1");
                            proto_bytes_field(&mut details, 25, b"1");
                            let mut data = Vec::new();
                            proto_varint_field(&mut data, 1, request_id as u64);
                            proto_bytes_field(&mut data, 2, &contract);
                            proto_bytes_field(&mut data, 3, &details);
                            let mut end = Vec::new();
                            proto_varint_field(&mut end, 1, request_id as u64);
                            vec![proto_frame(210, &data), proto_frame(252, &end)]
                        }
                        None => vec![error_frame(
                            request_id,
                            200,
                            "No security definition has been found for the request",
                        )],
                    }
                }
                _ => Vec::new(),
            };

            for response in responses {
                socket.write_all(&response).await.unwrap();
            }
        }
    }

    #[rstest]
    #[case::qualified_by_id(true, "OPRA", true)]
    #[case::non_owner_alias(true, "XCBO", false)]
    #[case::loaded_by_contract(false, "XCBO", true)]
    #[tokio::test]
    async fn test_position_attribution_after_another_option_listing_is_published(
        #[case] qualified_by_id: bool,
        #[case] position_venue: &str,
        #[case] covered: bool,
    ) {
        let mut contract_bytes = smart_stock_contract();
        replace_frame_bytes(&mut contract_bytes, b"STK", b"OPT");
        let mut position = Vec::new();
        proto_bytes_field(&mut position, 1, b"DU123");
        proto_bytes_field(&mut position, 2, &contract_bytes);
        proto_bytes_field(&mut position, 3, b"3");
        proto_double_field(&mut position, 4, 150.0);
        let mut exchanges = report_exchanges();
        exchanges.truncate(1);
        exchanges.push(IbExchange {
            request: 261,
            request_body: None,
            responses: vec![proto_frame(261, &position), proto_frame(262, &[])],
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(crate::stubs::serve_ib_exchanges(
            listener, exchanges, done_rx,
        ));

        let config = InteractiveBrokersInstrumentProviderConfig::default();
        let provider = Arc::new(InteractiveBrokersInstrumentProvider::new(config).unwrap());
        let mut loaded = nautilus_model::instruments::stubs::option_contract_appl();
        loaded.id = InstrumentId::from("AAPL  211217C00150000.OPRA");
        let position_id = InstrumentId::new(loaded.id.symbol, Venue::from(position_venue));
        let owner = loaded.id;
        provider.insert_test_instrument(loaded.into(), 265_598, 1);

        let contract = Contract {
            contract_id: 265_598,
            security_type: Some(SecurityType::Option),
            local_symbol: owner.symbol.to_string(),
            ..Default::default()
        };
        provider.insert_test_contract(owner, contract.clone());
        let mut published = nautilus_model::instruments::stubs::option_contract_appl();
        published.id = InstrumentId::from("AAPL  211217C00150000.XCBO");
        let mut info = [
            (
                "contract".to_string(),
                crate::common::contracts::contract_to_json_value(&contract),
            ),
            ("priceMagnifier".to_string(), serde_json::Value::from(1)),
        ]
        .into_iter()
        .collect::<indexmap::IndexMap<_, _>>();

        if qualified_by_id {
            info.insert(
                crate::providers::instruments::OCC_LISTING_BY_ID.to_string(),
                serde_json::Value::Bool(true),
            );
        }

        published.info = Some(nautilus_core::Params::new(info));
        provider.update_cached_instrument(published.into());

        let mut command = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .build()
            .unwrap();
        command.instrument_id = Some(position_id);

        let reports = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let context = IbReportContext::new(
                provider,
                AccountId::from("IB-DU123"),
                AHashMap::new(),
                AHashSet::new(),
            );

            let report_client = IbReportClient::new(
                client.clone(),
                context,
                Ustr::from("DU123"),
                Duration::from_secs(2),
                true,
            );

            let reports = report_client
                .generate_position_status_reports(&command)
                .await
                .unwrap();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            reports
        })
        .await
        .unwrap();

        if !covered {
            assert!(reports.is_empty());
            return;
        }

        let [report] = reports.as_slice() else {
            panic!("expected one IB position report");
        };

        assert_eq!(report.instrument_id, position_id);
        assert_eq!(report.position_side, PositionSide::Long);
        assert_eq!(report.signed_decimal_qty, Decimal::from(3));
    }

    #[rstest]
    #[case::matching_leg_ids(false)]
    #[case::conflicting_leg_ids(true)]
    #[tokio::test]
    async fn test_mass_order_evidence_resolves_cached_open_bag(#[case] conflicting_alias: bool) {
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        let mut long = nautilus_model::instruments::stubs::option_contract_appl();
        long.id = InstrumentId::from("AAPL  270115C00150000.XCBO");
        let long_id = long.id;
        let mut short = long.clone();
        short.id = InstrumentId::from("AAPL  270115C00155000.XCBO");
        let mut spread = nautilus_model::instruments::stubs::option_spread();
        spread.id =
            crate::common::spreads::create_spread_instrument_id(&[(long.id, 1), (short.id, -2)])
                .unwrap();
        let spread_id = spread.id;
        let mut alias = long.clone();
        alias.id = InstrumentId::new(long_id.symbol, "OPRA".into());
        provider.insert_test_instrument(long.into(), 1001, 1);
        provider.insert_test_instrument(short.into(), 1002, 1);
        if conflicting_alias {
            provider.insert_test_instrument(alias.into(), 1001, 1);
        }
        provider.insert_test_instrument(spread.into(), 0, 1);

        let mut exchanges = report_exchanges();
        exchanges.truncate(2);
        exchanges[1].responses.remove(1);
        let frame = &mut exchanges[1].responses[0];
        make_unresolved_bag(frame);
        // The first length-delimited field is the contract, which takes two combo legs.
        let legs = b"\xa2\x01\x11\x08\xea\x07\x10\x02\x1a\x04SELL\x22\x04CBOE\
                     \xa2\x01\x10\x08\xe9\x07\x10\x01\x1a\x03BUY\x22\x04CBOE";
        assert_eq!(&frame[8..12], &[8, 2, 18, 35]);
        let end = 12 + usize::from(frame[11]);
        frame.splice(end..end, legs.iter().copied());
        frame[11] += u8::try_from(legs.len()).unwrap();
        let body_len = u32::try_from(frame.len() - 4).unwrap();
        frame[..4].copy_from_slice(&body_len.to_be_bytes());

        let command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .open_only(true)
            .build()
            .unwrap();
        let context = IbReportContext::new(
            Arc::new(provider),
            AccountId::from("IB-DU123"),
            AHashMap::new(),
            AHashSet::new(),
        );
        let evidence = crate::stubs::with_ib_replay(exchanges, async move |client| {
            IbReportClient::new(
                client,
                context,
                Ustr::from("DU123"),
                Duration::from_secs(2),
                true,
            )
            .generate_order_evidence(&command, OrderReportMode::Startup)
            .await
        })
        .await;

        if conflicting_alias {
            assert_eq!(
                format!("{:#}", evidence.err().unwrap()),
                "Failed to resolve IB order 2 contract ID 265599 (Some(Spread)): Failed to resolve IBKR report contract to instrument ID: Cannot reconcile IB BAG (1)AAPL  270115C00150000___((2))AAPL  270115C00155000.XCBO: AAPL  270115C00150000.XCBO has contract ID 1001, reported under AAPL  270115C00150000.OPRA"
            );
        } else {
            let evidence = evidence.unwrap();
            assert_eq!(evidence.reports.len(), 1);
            assert_eq!(evidence.reports[0].instrument_id, spread_id);
            assert_eq!(
                evidence.reports[0].venue_order_id,
                VenueOrderId::from("PERM-11")
            );
            assert!(!evidence.orders_skipped_in_window);
        }
    }

    #[rstest]
    #[case::at_start("20260924 12:02:04 UTC", true, true)]
    #[case::before_start("20260924 12:02:05 UTC", true, false)]
    #[case::unknown_completion("20260924 12:02:05 UTC", false, true)]
    #[tokio::test]
    async fn test_mass_order_evidence_skips_unresolved_completed_bag(
        #[case] start: &str,
        #[case] known_completion: bool,
        #[case] skipped_in_window: bool,
    ) {
        let mut exchanges = report_exchanges();
        let completed = &mut exchanges[2].responses;
        let mut resolved = completed[0].clone();
        replace_frame_bytes(&mut resolved, &[0x18, 10], &[0x18, 13]);
        replace_frame_bytes(
            &mut resolved,
            b"20260924 12:02:04 UTC",
            b"20260924 12:02:06 UTC",
        );
        completed.insert(1, resolved);
        make_unresolved_bag(&mut completed[0]);

        if !known_completion {
            replace_frame_bytes(
                &mut completed[0],
                b"20260924 12:02:04 UTC",
                b"00000000 00:00:00 UTC",
            );
        }

        let command = GenerateOrderStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .open_only(false)
            .start(Some(parse_execution_time(start).unwrap()))
            .build()
            .unwrap();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        let context = IbReportContext::new(
            Arc::new(provider),
            AccountId::from("IB-DU123"),
            AHashMap::new(),
            AHashSet::new(),
        );
        let evidence = crate::stubs::with_ib_replay(exchanges, async move |client| {
            let report_client = IbReportClient::new(
                client,
                context,
                Ustr::from("DU123"),
                Duration::from_secs(2),
                true,
            );
            report_client
                .generate_order_evidence(&command, OrderReportMode::Startup)
                .await
        })
        .await
        .unwrap();

        let ids: Vec<_> = evidence
            .reports
            .iter()
            .map(|report| report.venue_order_id.as_str())
            .collect();
        assert_eq!(ids, ["PERM-11", "PERM-12", "PERM-13"]);
        assert_eq!(evidence.orders_skipped_in_window, skipped_in_window);
    }

    #[rstest]
    #[case::matching(
        "O-ENTRY",
        "PERM-10",
        Some("Failed to resolve completed IB order contract ID 265599 (Some(Spread))")
    )]
    #[case::venue_id_as_client_id(
        "PERM-10",
        "PERM-10",
        Some("Failed to resolve completed IB order contract ID 265599 (Some(Spread))")
    )]
    #[case::unrelated("O-STOP", "PERM-11", None)]
    #[tokio::test]
    async fn test_targeted_order_report_fails_on_unresolved_completed_bag(
        #[case] order_ref: &str,
        #[case] venue_order_id: &str,
        #[case] error: Option<&str>,
    ) {
        let mut exchanges = report_exchanges();
        make_unresolved_bag(&mut exchanges[2].responses[0]);
        let command = GenerateOrderStatusReportBuilder::default()
            .client_order_id(Some(ClientOrderId::from(order_ref)))
            .venue_order_id(Some(VenueOrderId::from(venue_order_id)))
            .ts_init(UnixNanos::new(1))
            .build()
            .unwrap();

        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(equity_aapl().into(), 265_598, 1);
        let context = IbReportContext::new(
            Arc::new(provider),
            AccountId::from("IB-DU123"),
            AHashMap::new(),
            AHashSet::new(),
        );
        let result = crate::stubs::with_ib_replay(exchanges, async move |client| {
            let report_client = IbReportClient::new(
                client,
                context,
                Ustr::from("DU123"),
                Duration::from_secs(2),
                true,
            );
            report_client.generate_order_status_report(&command).await
        })
        .await;

        if let Some(error) = error {
            assert_eq!(result.unwrap_err().to_string(), error);
        } else {
            let report = result.unwrap().unwrap();
            assert_eq!(report.venue_order_id, VenueOrderId::from("PERM-11"));
            assert_eq!(report.client_order_id, Some(ClientOrderId::from("O-STOP")));
        }
    }

    fn make_unresolved_bag(frame: &mut [u8]) {
        replace_frame_bytes(frame, b"\x08\xfe\x9a\x10", b"\x08\xff\x9a\x10");
        replace_frame_bytes(frame, b"\x1a\x03STK", b"\x1a\x03BAG");
    }

    #[derive(Debug, Clone, Copy)]
    enum CompletedOrderCase {
        ForeignAccount,
        InstrumentMismatch,
        DuplicateVenueId,
        ZeroQuantity,
        UnresolvedContract,
    }

    #[rstest]
    #[case::confirmed(500, Some(1.25))]
    #[case::deadline_before_retry(50, None)]
    #[tokio::test(start_paused = true)]
    async fn test_execution_commission_reread_waits_within_deadline(
        #[case] budget_ms: u64,
        #[case] expected_fee: Option<f64>,
    ) {
        let execution_id = "missing-fee";
        let execution = ExecutionData {
            execution: ibapi::orders::Execution {
                execution_id: execution_id.to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut rows = vec![Executions::ExecutionData(execution)];
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_millis(budget_ms);
        let read_at = std::cell::Cell::new(None);
        let report = |id: &str, fee| {
            Executions::CommissionAndFeesReport(CommissionAndFeesReport {
                execution_id: id.to_string(),
                commission_and_fees: fee,
                ..Default::default()
            })
        };

        reread_execution_commissions(
            &mut rows,
            deadline,
            || async {
                read_at.set(Some(tokio::time::Instant::now()));
                Ok::<_, ibapi::Error>(vec![
                    report(execution_id, -1.0),
                    report(execution_id, 1.25),
                    report("new-execution", 2.0),
                ])
            },
            |_| true,
        )
        .await;

        assert_eq!(
            read_at.get(),
            expected_fee.map(|_| start + Duration::from_millis(100))
        );
        let fees = rows
            .iter()
            .filter_map(|row| match row {
                Executions::CommissionAndFeesReport(report) => {
                    Some((report.execution_id.as_str(), report.commission_and_fees))
                }
                Executions::ExecutionData(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            fees,
            expected_fee
                .map(|fee| (execution_id, fee))
                .into_iter()
                .collect::<Vec<_>>()
        );
    }

    fn report_exchanges() -> Vec<IbExchange> {
        serde_json::from_str(include_str!("../../test_data/order_report_responses.json")).unwrap()
    }

    fn replace_frame_bytes(frame: &mut [u8], original: &[u8], replacement: &[u8]) {
        assert_eq!(original.len(), replacement.len());
        let offset = frame
            .windows(original.len())
            .position(|bytes| bytes == original)
            .unwrap();
        frame[offset..offset + original.len()].copy_from_slice(replacement);
    }

    // Answers the handshake, then a positions request with a position of another account every
    // 100 ms and never its end
    async fn serve_endless_positions(
        listener: tokio::net::TcpListener,
        done: tokio::sync::oneshot::Receiver<()>,
    ) {
        let mut socket = accept_fake_tws(&listener).await;
        let mut done = done;
        let mut positions: Option<tokio::time::Interval> = None;

        loop {
            let tick = async {
                match positions.as_mut() {
                    Some(interval) => interval.tick().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = &mut done => return,
                _ = tick => {
                    let mut position = Vec::new();
                    proto_bytes_field(&mut position, 1, b"DU999");
                    proto_bytes_field(&mut position, 2, &smart_stock_contract());
                    proto_bytes_field(&mut position, 3, b"100");
                    proto_double_field(&mut position, 4, 150.0);
                    socket.write_all(&proto_frame(261, &position)).await.unwrap();
                }
                frame = crate::stubs::read_ib_frame(&mut socket) => match frame {
                    Some(frame) if frame_message_id(&frame) == 261 => {
                        positions = Some(tokio::time::interval(Duration::from_millis(100)));
                    }
                    Some(_) => {}
                    None => {
                        let _ = done.await;
                        return;
                    }
                },
            }
        }
    }

    // A positions read that keeps receiving positions but never its end fails at the request
    // timeout as a whole
    #[rstest]
    #[tokio::test]
    async fn test_position_reports_fail_when_positions_never_end_while_trickling() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_endless_positions(listener, done_rx));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let timeout = Duration::from_millis(500);
        let cmd = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .build()
            .unwrap();

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let report_client = IbReportClient::new(
                Arc::clone(&client),
                IbReportContext::new(
                    provider,
                    AccountId::from("IB-DU123"),
                    AHashMap::new(),
                    AHashSet::new(),
                ),
                Ustr::from("DU123"),
                timeout,
                true,
            );
            let error = report_client
                .generate_position_status_reports(&cmd)
                .await
                .map(|_| ())
                .unwrap_err();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            error
        })
        .await
        .expect("the report must end at its timeout");

        assert_eq!(
            error.to_string(),
            format!("IB did not end the positions request within {timeout:?}")
        );
    }

    // A positions or executions request TWS never ends fails the report at the request timeout
    #[rstest]
    #[case::positions("positions")]
    #[case::executions("executions")]
    #[tokio::test]
    async fn test_reports_fail_when_tws_never_ends_the_request(#[case] read: &str) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_unanswering_venue(listener, done_rx, None));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let timeout = Duration::from_millis(300);

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let report_client = IbReportClient::new(
                Arc::clone(&client),
                IbReportContext::new(
                    provider,
                    AccountId::from("IB-DU123"),
                    AHashMap::new(),
                    AHashSet::new(),
                ),
                Ustr::from("DU123"),
                timeout,
                true,
            );
            let error = if read == "positions" {
                let cmd = GeneratePositionStatusReportsBuilder::default()
                    .ts_init(UnixNanos::new(1))
                    .build()
                    .unwrap();
                report_client
                    .generate_position_status_reports(&cmd)
                    .await
                    .map(|_| ())
                    .unwrap_err()
            } else {
                let cmd = GenerateFillReportsBuilder::default()
                    .ts_init(UnixNanos::new(1))
                    .build()
                    .unwrap();
                report_client
                    .generate_fill_evidence(cmd)
                    .await
                    .map(|_| ())
                    .unwrap_err()
            };
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            error
        })
        .await
        .expect("the report must end at its timeout");

        assert_eq!(
            error.to_string(),
            format!("IB did not end the {read} request within {timeout:?}")
        );
    }

    // TWS answers a positions request sent during an internet outage with a 2151 of no request
    // and nothing more, which fails the report at once instead of returning no positions
    #[rstest]
    #[tokio::test]
    async fn test_position_reports_fail_when_positions_are_unavailable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let notice = error_frame(-1, 2151, "Positions info is not available yet.");
        let server = tokio::spawn(serve_unanswering_venue(listener, done_rx, Some(notice)));
        let provider = Arc::new(
            InteractiveBrokersInstrumentProvider::new(
                InteractiveBrokersInstrumentProviderConfig::default(),
            )
            .unwrap(),
        );
        let cmd = GeneratePositionStatusReportsBuilder::default()
            .ts_init(UnixNanos::new(1))
            .build()
            .unwrap();

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            let client = Arc::new(Client::connect(&address.to_string(), 7).await.unwrap());
            let report_client = IbReportClient::new(
                Arc::clone(&client),
                IbReportContext::new(
                    provider,
                    AccountId::from("IB-DU123"),
                    AHashMap::new(),
                    AHashSet::new(),
                ),
                Ustr::from("DU123"),
                Duration::from_secs(5),
                true,
            );
            let error = report_client
                .generate_position_status_reports(&cmd)
                .await
                .map(|_| ())
                .unwrap_err();
            client.disconnect().await;
            done_tx.send(()).unwrap();
            server.await.unwrap();
            error
        })
        .await
        .expect("the report must fail before its timeout");

        assert_eq!(
            error.to_string(),
            "IB positions are unavailable: TWS answered the positions request with [2151] Positions info is not available yet."
        );
    }

    async fn serve_report_exchanges(
        listener: tokio::net::TcpListener,
        exchanges: Vec<IbExchange>,
        done: tokio::sync::oneshot::Receiver<()>,
    ) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut magic = [0_u8; 4];
        socket.read_exact(&mut magic).await.unwrap();
        assert_eq!(magic, *b"API\0");
        let _version = read_ib_frame(&mut socket).await;
        let handshake = b"213\x0020260924 12:03:00 UTC\0";
        socket.write_u32(handshake.len() as u32).await.unwrap();
        socket.write_all(handshake).await.unwrap();
        for exchange in exchanges {
            let request = read_ib_frame(&mut socket).await;
            let message_id = i32::from_be_bytes(request[..4].try_into().unwrap());
            assert_eq!(message_id, exchange.request);

            for response in exchange.responses {
                socket.write_all(&response).await.unwrap();
            }
        }

        done.await.unwrap();
    }

    async fn read_ib_frame(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let length = socket.read_u32().await.unwrap();
        let mut frame = vec![0; length as usize];
        socket.read_exact(&mut frame).await.unwrap();
        frame
    }
}
